//! Output formats (text, JSON, TOON) and built-in jq filtering.

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::{Map, Number, Value};

/// How to print a command's result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Human-readable text (the default).
    #[default]
    Text,
    /// Pretty or compact JSON.
    Json,
    /// [Token-Oriented Object Notation](https://github.com/toon-format/toon).
    Toon,
}

impl OutputFormat {
    pub fn parse_name(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            "toon" => Ok(Self::Toon),
            other => bail!("unknown output format '{other}' (expected text, json, or toon)"),
        }
    }
}

/// Run a jq expression (via the embedded jaq engine) on `input`.
/// Each result in the output stream becomes one `Value`. An empty stream is ok.
pub fn jq_filter(filter: &str, input: &Value) -> Result<Vec<Value>> {
    use jaq_core::load::{Arena, File, Loader};
    use jaq_core::{Compiler, Ctx, Vars, data, unwrap_valr};
    use jaq_json::Val;

    let program = File { code: filter, path: () };
    let defs = jaq_core::defs().chain(jaq_std::defs()).chain(jaq_json::defs());
    let funs = jaq_core::funs().chain(jaq_std::funs()).chain(jaq_json::funs());
    let loader = Loader::new(defs);
    let arena = Arena::default();
    let modules = loader
        .load(&arena, program)
        .map_err(format_load_errors)
        .with_context(|| format!("invalid jq filter '{filter}'"))?;
    let compiled = Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(format_compile_errors)
        .with_context(|| format!("invalid jq filter '{filter}'"))?;

    let input: Val =
        serde_json::from_value(input.clone()).context("internal error: cannot convert JSON for jq")?;
    let ctx = Ctx::<data::JustLut<Val>>::new(&compiled.lut, Vars::new([]));
    let mut out = Vec::new();
    for item in compiled.id.run((ctx, input)).map(unwrap_valr) {
        match item {
            Ok(v) => out.push(val_to_json(&v)?),
            Err(e) => bail!("jq filter '{filter}' failed: {e}"),
        }
    }
    Ok(out)
}

fn format_load_errors(errs: jaq_core::load::Errors<&str, ()>) -> anyhow::Error {
    let mut msgs = Vec::new();
    for (_file, err) in errs {
        match err {
            jaq_core::load::Error::Io(es) => {
                for (s, e) in es {
                    msgs.push(format!("{s}: {e}"));
                }
            }
            jaq_core::load::Error::Lex(_) => {
                msgs.push("syntax error".into());
            }
            jaq_core::load::Error::Parse(es) => {
                for (expect, found) in es {
                    msgs.push(format!("expected {}, found {found:?}", expect.as_str()));
                }
            }
        }
    }
    if msgs.is_empty() { anyhow!("parse error") } else { anyhow!("{}", msgs.join("; ")) }
}

fn format_compile_errors(errs: jaq_core::compile::Errors<&str, ()>) -> anyhow::Error {
    let mut msgs = Vec::new();
    for (_file, es) in errs {
        for (name, undef) in es {
            msgs.push(format!("{undef:?} {name}"));
        }
    }
    if msgs.is_empty() { anyhow!("compile error") } else { anyhow!("{}", msgs.join("; ")) }
}

fn val_to_json(v: &jaq_json::Val) -> Result<Value> {
    use jaq_json::Val;
    match v {
        Val::Null => Ok(Value::Null),
        Val::Bool(b) => Ok(Value::Bool(*b)),
        Val::Num(n) => num_to_json(n),
        Val::TStr(b) | Val::BStr(b) => Ok(Value::String(String::from_utf8_lossy(b).into_owned())),
        Val::Arr(a) => Ok(Value::Array(a.iter().map(val_to_json).collect::<Result<Vec<_>>>()?)),
        Val::Obj(m) => {
            let mut map = Map::new();
            for (k, val) in m.iter() {
                let key = match k {
                    Val::TStr(b) | Val::BStr(b) => String::from_utf8_lossy(b).into_owned(),
                    other => other.to_string(),
                };
                map.insert(key, val_to_json(val)?);
            }
            Ok(Value::Object(map))
        }
    }
}

fn num_to_json(n: &jaq_json::Num) -> Result<Value> {
    use jaq_json::Num;
    match n {
        Num::Int(i) => Ok(Value::from(*i as i64)),
        Num::BigInt(i) => serde_json::from_str(&i.to_string())
            .with_context(|| format!("jq produced an integer that is not valid JSON: {i}")),
        Num::Float(f) => {
            Number::from_f64(*f).map(Value::Number).ok_or_else(|| anyhow!("jq produced a non-finite number"))
        }
        Num::Dec(s) => serde_json::from_str(s).or_else(|_| {
            s.parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .map(Value::Number)
                .ok_or_else(|| anyhow!("jq produced a decimal that is not valid JSON: {s}"))
        }),
    }
}

/// Encode a JSON value as TOON.
pub fn to_toon(v: &Value) -> Result<String> {
    toon_format::encode_default(v).context("failed to encode value as TOON")
}

/// Render `value` (after an optional jq filter) in `format`.
///
/// When `jq` is `None` and `format` is [`OutputFormat::Text`], `text` is used as-is.
/// After a filter, strings are printed raw in text mode (like `jq -r`),
/// and each result is written on its own line (JSON) or as its own TOON document
/// (blank-line separated if a document is multi-line).
pub fn render(
    format: OutputFormat,
    jq: Option<&str>,
    value: &Value,
    text: impl FnOnce() -> String,
) -> Result<String> {
    if jq.is_none() && format == OutputFormat::Text {
        return Ok(text());
    }
    let values = match jq {
        Some(filter) => jq_filter(filter, value)?,
        None => vec![value.clone()],
    };
    let compact = jq.is_some() || values.len() > 1;
    let mut out = String::new();
    for (i, v) in values.iter().enumerate() {
        let chunk = match format {
            OutputFormat::Text => text_value(v),
            OutputFormat::Json if compact => serde_json::to_string(v)?,
            OutputFormat::Json => serde_json::to_string_pretty(v)?,
            OutputFormat::Toon => to_toon(v)?,
        };
        if i > 0 {
            if format == OutputFormat::Toon && (out.contains('\n') || chunk.contains('\n')) {
                out.push('\n');
            }
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str(&chunk);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn text_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Print [`render`] output, preserving a missing trailing newline only for
/// unfiltered text fallbacks that already include one (or are empty).
pub fn emit(
    format: OutputFormat,
    jq: Option<&str>,
    value: &Value,
    text: impl FnOnce() -> String,
) -> Result<()> {
    let s = render(format, jq, value, text)?;
    if s.is_empty() {
        return Ok(());
    }
    print!("{s}");
    if !s.ends_with('\n') {
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jq_basic_and_stream() {
        let v = json!({"name": "ada", "xs": [1, 2, 3]});
        assert_eq!(jq_filter(".name", &v).unwrap(), vec![json!("ada")]);
        assert_eq!(jq_filter(".xs[]", &v).unwrap(), vec![json!(1), json!(2), json!(3)]);
        assert_eq!(jq_filter(".xs[] | select(. > 2)", &v).unwrap(), vec![json!(3)]);
        assert!(jq_filter(".missing", &v).unwrap()[0].is_null());
        assert!(jq_filter("empty", &v).unwrap().is_empty());
    }

    #[test]
    fn jq_invalid_filter_is_error() {
        let err = jq_filter("[[", &json!({})).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("invalid jq filter"), "{msg}");
    }

    #[test]
    fn jq_runtime_error_is_error() {
        let err = jq_filter(".foo.bar", &json!("not-an-object")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("jq filter") && msg.contains("failed"), "{msg}");
    }

    #[test]
    fn render_json_pretty_and_ndjson() {
        let v = json!({"a": 1, "b": 2});
        let pretty = render(OutputFormat::Json, None, &v, String::new).unwrap();
        assert!(pretty.contains("\n  "), "{pretty}");
        let lines = render(OutputFormat::Json, Some(".a, .b"), &v, String::new).unwrap();
        assert_eq!(lines, "1\n2\n");
    }

    #[test]
    fn render_text_raw_strings_one_per_line() {
        let v = json!([{"name": "echo"}, {"name": "add"}]);
        let s = render(OutputFormat::Text, Some(".[].name"), &v, || "UNUSED".into()).unwrap();
        assert_eq!(s, "echo\nadd\n");
        // Without --jq, the text fallback is used.
        let s = render(OutputFormat::Text, None, &v, || "human\n".into()).unwrap();
        assert_eq!(s, "human\n");
    }

    #[test]
    fn render_toon_tabular_and_with_jq() {
        let v = json!({
            "users": [
                {"id": 1, "name": "Alice"},
                {"id": 2, "name": "Bob"}
            ]
        });
        let s = render(OutputFormat::Toon, None, &v, String::new).unwrap();
        assert!(s.contains("users[2]{id,name}:") || s.contains("users[2]{name,id}:"), "{s}");
        assert!(s.contains("Alice") && s.contains("Bob"), "{s}");

        let s = render(OutputFormat::Toon, Some(".users[] | .name"), &v, String::new).unwrap();
        assert_eq!(s.trim(), "Alice\nBob");
    }

    #[test]
    fn parse_format_name() {
        assert_eq!(OutputFormat::parse_name("TOON").unwrap(), OutputFormat::Toon);
        assert!(OutputFormat::parse_name("yaml").is_err());
    }
}
