//! Getting a schema: from a local SDL / introspection JSON file, the cache, or by introspecting
//! the endpoint. Also parsing/validation helpers shared by the commands.

use crate::cache;
use crate::client::Conn;
use crate::introspect;
use anyhow::{Context, Result, bail};
use apollo_compiler::Schema;
use apollo_compiler::validation::{DiagnosticList, Valid};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Origin {
    File(String),
    Cache { age_secs: u64 },
    Introspection,
}

impl Origin {
    pub fn to_value(&self) -> Value {
        match self {
            Origin::File(p) => json!({"source": "file", "path": p}),
            Origin::Cache { age_secs } => json!({"source": "cache", "age_secs": age_secs}),
            Origin::Introspection => json!({"source": "introspection"}),
        }
    }
}

pub struct Loaded {
    pub sdl: String,
    pub schema: Schema,
    pub origin: Origin,
    /// Validation problems of the schema itself (parsing is lenient).
    pub problems: Vec<Value>,
    pub valid: Option<Valid<Schema>>,
}

impl Loaded {
    /// A validated schema for operation validation, even if the schema has problems.
    pub fn valid(&self) -> Valid<Schema> {
        match &self.valid {
            Some(v) => v.clone(),
            None => Valid::assume_valid(self.schema.clone()),
        }
    }
}

/// Diagnostics as GraphQL-style errors: `{message, locations:[{line,column}]}`.
pub fn diagnostics(list: &DiagnosticList) -> Vec<Value> {
    list.iter()
        .map(|d| {
            let j = d.to_json();
            let mut v = json!({ "message": j.message });
            if !j.locations.is_empty() {
                v["locations"] =
                    j.locations.iter().map(|l| json!({"line": l.line, "column": l.column})).collect();
            }
            v
        })
        .collect()
}

/// Parse SDL or introspection JSON leniently and validate it.
/// SDL text, the (possibly invalid) schema, its validated form when valid, and diagnostics.
pub type Parsed = (String, Schema, Option<Valid<Schema>>, Vec<Value>);

pub fn parse(text: &str, path: &str) -> Result<Parsed> {
    let sdl = if text.trim_start().starts_with('{') {
        let v: Value = serde_json::from_str(text).with_context(|| format!("{path}: invalid JSON"))?;
        introspect::to_sdl(&v).with_context(|| format!("{path}: not an introspection result"))?
    } else {
        text.to_string()
    };
    let (schema, mut problems) =
        match Schema::builder().adopt_orphan_extensions().parse(sdl.clone(), path).build() {
            Ok(s) => (s, Vec::new()),
            Err(e) => (e.partial, diagnostics(&e.errors)),
        };
    if schema.types.values().filter(|t| !t.is_built_in()).count() == 0 {
        let first =
            problems.first().and_then(|p| p["message"].as_str()).unwrap_or("no types defined").to_string();
        bail!("{path}: no usable schema ({first})");
    }
    let valid = match schema.clone().validate() {
        Ok(v) => Some(v),
        Err(e) => {
            problems.extend(diagnostics(&e.errors));
            None
        }
    };
    Ok((sdl, schema, valid, problems))
}

pub struct LoadOpts {
    pub refresh: bool,
    pub no_cache: bool,
    pub ttl: Duration,
}

/// Run introspection against the endpoint, falling back to the pre-2021 query.
pub async fn introspect_sdl(conn: &Conn) -> Result<String> {
    let mut resp = conn.query(&introspect::query(true), None, None).await?;
    if introspect::schema_object(&resp).is_none() {
        if let Some(errs) = resp.get("errors").filter(|e| introspect::wants_legacy(e)) {
            let _ = errs;
            resp = conn.query(&introspect::query(false), None, None).await?;
        }
    }
    if introspect::schema_object(&resp).is_none() {
        let msg = resp
            .get("errors")
            .and_then(|e| e.get(0))
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("no __schema in the response");
        bail!(
            "introspection failed: {msg}\n  hint: if introspection is disabled on this endpoint, point `schema = \"file.graphql\"` (or --schema-file) at an SDL or introspection JSON file"
        );
    }
    introspect::to_sdl(&resp)
}

/// Load the schema for `conn.target` (file > cache > introspection).
pub async fn load(conn: &Conn, opts: &LoadOpts) -> Result<Loaded> {
    let t = &conn.target;
    if let Some(p) = &t.schema_file {
        let text =
            std::fs::read_to_string(p).with_context(|| format!("cannot read schema file {}", p.display()))?;
        let label = p.display().to_string();
        let (sdl, schema, valid, problems) = parse(&text, &label)?;
        return Ok(Loaded { sdl, schema, origin: Origin::File(label), problems, valid });
    }
    let Some(url) = t.url.as_deref() else {
        bail!("no endpoint selected: use -e NAME, --url URL or --schema-file FILE");
    };
    if !opts.refresh && !opts.no_cache {
        if let Some((sdl, meta)) = cache::get(url, &t.profile, Some(opts.ttl)) {
            if let Ok((sdl, schema, valid, problems)) = parse(&sdl, url) {
                return Ok(Loaded {
                    sdl,
                    schema,
                    origin: Origin::Cache { age_secs: cache::now().saturating_sub(meta.fetched_at) },
                    problems,
                    valid,
                });
            }
        }
    }
    let sdl = introspect_sdl(conn).await?;
    let (sdl, schema, valid, problems) = parse(&sdl, url)?;
    if !opts.no_cache && !opts.ttl.is_zero() {
        let n = schema.types.values().filter(|t| !t.is_built_in()).count();
        if let Err(e) = cache::put(url, &t.profile, t.name.as_deref(), &sdl, n) {
            eprintln!("warning: could not cache the schema: {e:#}");
        }
    }
    Ok(Loaded { sdl, schema, origin: Origin::Introspection, problems, valid })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sdl_and_reports_problems() {
        let (_, s, v, p) = parse("type Query { a: Int }", "x").unwrap();
        assert!(v.is_some() && p.is_empty());
        assert!(s.types.contains_key("Query"));
        let (_, _, v, p) = parse("type Query { a: Missing }", "x").unwrap();
        assert!(v.is_none());
        assert!(p[0]["message"].as_str().unwrap().contains("Missing"), "{p:?}");
        assert!(p[0]["locations"][0]["line"].as_u64().is_some());
        assert!(parse("", "x").is_err());
    }

    #[test]
    fn parses_introspection_json() {
        let j = r#"{"data":{"__schema":{"queryType":{"name":"Query"},"types":[{"kind":"OBJECT","name":"Query","fields":[{"name":"a","args":[],"type":{"kind":"SCALAR","name":"Int"}}],"interfaces":[]}],"directives":[]}}}"#;
        let (sdl, _, v, _) = parse(j, "x.json").unwrap();
        assert!(v.is_some());
        assert!(sdl.contains("type Query"));
    }
}
