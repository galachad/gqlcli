//! The introspection query, and conversion of an introspection result to SDL.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::fmt::Write;

const TYPE_REF: &str = "kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name } } } } } } }";

/// Build the introspection query. `modern` adds `specifiedByURL`, `isRepeatable`, input
/// deprecation and the schema description (GraphQL October 2021+); some servers reject those.
pub fn query(modern: bool) -> String {
    let (spec, rep, schema_desc, input_dep, inc) = if modern {
        (
            " specifiedByURL",
            " isRepeatable",
            " description",
            " isDeprecated deprecationReason",
            "(includeDeprecated: true)",
        )
    } else {
        ("", "", "", "", "")
    };
    format!(
        "query IntrospectionQuery {{ __schema {{{schema_desc} queryType {{ name }} mutationType {{ name }} subscriptionType {{ name }} \
types {{ ...FullType }} directives {{ name description{rep} locations args{inc} {{ ...InputValue }} }} }} }} \
fragment FullType on __Type {{ kind name description{spec} \
fields(includeDeprecated: true) {{ name description args{inc} {{ ...InputValue }} type {{ ...TypeRef }} isDeprecated deprecationReason }} \
inputFields{inc} {{ ...InputValue }} interfaces {{ ...TypeRef }} enumValues(includeDeprecated: true) {{ name description isDeprecated deprecationReason }} \
possibleTypes {{ ...TypeRef }} }} \
fragment InputValue on __InputValue {{ name description type {{ ...TypeRef }} defaultValue{input_dep} }} \
fragment TypeRef on __Type {{ {TYPE_REF} }}"
    )
}

const BUILTIN_SCALARS: [&str; 5] = ["String", "Int", "Float", "Boolean", "ID"];
const BUILTIN_DIRECTIVES: [&str; 5] = ["skip", "include", "deprecated", "specifiedBy", "oneOf"];
const DEFAULT_DEPRECATION: &str = "No longer supported";

/// Find the `__schema` object in a full response, a `data` object, or the bare schema.
pub fn schema_object(v: &Value) -> Option<&Value> {
    if let Some(s) = v.get("__schema") {
        return Some(s);
    }
    if let Some(d) = v.get("data") {
        return d.get("__schema");
    }
    None
}

fn type_ref(t: &Value) -> Result<String> {
    let kind = t.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "NON_NULL" => {
            Ok(format!("{}!", type_ref(t.get("ofType").ok_or_else(|| anyhow!("NON_NULL without ofType"))?)?))
        }
        "LIST" => {
            Ok(format!("[{}]", type_ref(t.get("ofType").ok_or_else(|| anyhow!("LIST without ofType"))?)?))
        }
        _ => t
            .get("name")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| anyhow!("type reference without a name")),
    }
}

fn string_literal(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn description(out: &mut String, d: Option<&Value>, indent: &str) {
    let Some(d) = d.and_then(Value::as_str).filter(|d| !d.trim().is_empty()) else {
        return;
    };
    if d.contains('\n') || d.contains('"') || d.contains('\\') {
        let body = d.replace("\"\"\"", "\\\"\"\"");
        let _ = writeln!(out, "{indent}\"\"\"");
        for line in body.lines() {
            if line.is_empty() {
                out.push('\n');
            } else {
                let _ = writeln!(out, "{indent}{line}");
            }
        }
        let _ = writeln!(out, "{indent}\"\"\"");
    } else {
        let _ = writeln!(out, "{indent}\"{d}\"");
    }
}

fn deprecated(v: &Value) -> String {
    if !v.get("isDeprecated").and_then(Value::as_bool).unwrap_or(false) {
        return String::new();
    }
    match v.get("deprecationReason").and_then(Value::as_str) {
        Some(r) if r != DEFAULT_DEPRECATION && !r.is_empty() => {
            format!(" @deprecated(reason: {})", string_literal(r))
        }
        _ => " @deprecated".into(),
    }
}

fn input_value(v: &Value) -> Result<String> {
    let name = v.get("name").and_then(Value::as_str).unwrap_or("");
    let mut s = format!("{name}: {}", type_ref(&v["type"])?);
    if let Some(d) = v.get("defaultValue").and_then(Value::as_str) {
        let _ = write!(s, " = {d}");
    }
    s.push_str(&deprecated(v));
    Ok(s)
}

fn has_desc(v: &Value) -> bool {
    v.get("description").and_then(Value::as_str).is_some_and(|d| !d.trim().is_empty())
}

fn args(out: &mut String, list: Option<&Value>, indent: &str) -> Result<()> {
    let Some(arr) = list.and_then(Value::as_array).filter(|a| !a.is_empty()) else {
        return Ok(());
    };
    if arr.iter().any(has_desc) {
        out.push_str("(\n");
        let inner = format!("{indent}  ");
        for a in arr {
            description(out, a.get("description"), &inner);
            let _ = writeln!(out, "{inner}{}", input_value(a)?);
        }
        let _ = write!(out, "{indent})");
    } else {
        let parts = arr.iter().map(input_value).collect::<Result<Vec<_>>>()?;
        let _ = write!(out, "({})", parts.join(", "));
    }
    Ok(())
}

fn names(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from)).collect())
        .unwrap_or_default()
}

/// Convert an introspection result (`{"data":{"__schema":…}}`, `{"__schema":…}`) to SDL.
pub fn to_sdl(v: &Value) -> Result<String> {
    let schema = schema_object(v).context("no __schema object in the introspection result")?;
    let types = schema.get("types").and_then(Value::as_array).context("__schema.types is missing")?;
    let mut out = String::new();

    let root = |k: &str| schema.get(k).and_then(|t| t.get("name")).and_then(Value::as_str).map(String::from);
    let q = root("queryType");
    let m = root("mutationType");
    let s = root("subscriptionType");
    let standard = q.as_deref().is_none_or(|n| n == "Query")
        && m.as_deref().is_none_or(|n| n == "Mutation")
        && s.as_deref().is_none_or(|n| n == "Subscription");
    // A root type named like a standard root but used for another operation also needs it.
    let has_type = |n: &str| types.iter().any(|t| t["name"] == n);
    let implicit_clash = (m.is_none() && has_type("Mutation"))
        || (s.is_none() && has_type("Subscription"))
        || (q.is_none() && has_type("Query"));
    if !standard || implicit_clash || has_desc(schema) {
        description(&mut out, schema.get("description"), "");
        out.push_str("schema {\n");
        for (k, n) in [("query", &q), ("mutation", &m), ("subscription", &s)] {
            if let Some(n) = n {
                let _ = writeln!(out, "  {k}: {n}");
            }
        }
        out.push_str("}\n\n");
    }

    if let Some(dirs) = schema.get("directives").and_then(Value::as_array) {
        for d in dirs {
            let name = d.get("name").and_then(Value::as_str).unwrap_or("");
            if BUILTIN_DIRECTIVES.contains(&name) || name.is_empty() {
                continue;
            }
            description(&mut out, d.get("description"), "");
            let _ = write!(out, "directive @{name}");
            args(&mut out, d.get("args"), "")?;
            if d.get("isRepeatable").and_then(Value::as_bool).unwrap_or(false) {
                out.push_str(" repeatable");
            }
            let locs: Vec<&str> = d
                .get("locations")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if locs.is_empty() {
                bail!("directive @{name} has no locations");
            }
            let _ = writeln!(out, " on {}\n", locs.join(" | "));
        }
    }

    for t in types {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        if name.starts_with("__") || BUILTIN_SCALARS.contains(&name) || name.is_empty() {
            continue;
        }
        let kind = t.get("kind").and_then(Value::as_str).unwrap_or("");
        description(&mut out, t.get("description"), "");
        match kind {
            "SCALAR" => {
                let _ = write!(out, "scalar {name}");
                if let Some(u) = t.get("specifiedByURL").and_then(Value::as_str) {
                    let _ = write!(out, " @specifiedBy(url: {})", string_literal(u));
                }
                out.push('\n');
            }
            "OBJECT" | "INTERFACE" => {
                let kw = if kind == "OBJECT" { "type" } else { "interface" };
                let _ = write!(out, "{kw} {name}");
                let ifaces = names(t.get("interfaces"));
                if !ifaces.is_empty() {
                    let _ = write!(out, " implements {}", ifaces.join(" & "));
                }
                let fields = t.get("fields").and_then(Value::as_array);
                match fields.filter(|f| !f.is_empty()) {
                    None => out.push('\n'),
                    Some(fields) => {
                        out.push_str(" {\n");
                        for f in fields {
                            description(&mut out, f.get("description"), "  ");
                            let fname = f.get("name").and_then(Value::as_str).unwrap_or("");
                            let _ = write!(out, "  {fname}");
                            args(&mut out, f.get("args"), "  ")?;
                            let _ = writeln!(out, ": {}{}", type_ref(&f["type"])?, deprecated(f));
                        }
                        out.push_str("}\n");
                    }
                }
            }
            "UNION" => {
                let members = names(t.get("possibleTypes"));
                if members.is_empty() {
                    let _ = writeln!(out, "union {name}");
                } else {
                    let _ = writeln!(out, "union {name} = {}", members.join(" | "));
                }
            }
            "ENUM" => {
                let _ = writeln!(out, "enum {name} {{");
                for v in t.get("enumValues").and_then(Value::as_array).into_iter().flatten() {
                    description(&mut out, v.get("description"), "  ");
                    let vname = v.get("name").and_then(Value::as_str).unwrap_or("");
                    let _ = writeln!(out, "  {vname}{}", deprecated(v));
                }
                out.push_str("}\n");
            }
            "INPUT_OBJECT" => {
                let one_of = t.get("isOneOf").and_then(Value::as_bool).unwrap_or(false);
                let _ = writeln!(out, "input {name}{} {{", if one_of { " @oneOf" } else { "" });
                for f in t.get("inputFields").and_then(Value::as_array).into_iter().flatten() {
                    description(&mut out, f.get("description"), "  ");
                    let _ = writeln!(out, "  {}", input_value(f)?);
                }
                out.push_str("}\n");
            }
            other => bail!("type {name} has unknown kind '{other}'"),
        }
        out.push('\n');
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    Ok(out)
}

/// True when the GraphQL errors look like the server does not know the newer
/// introspection fields, so the legacy query should be tried.
pub fn wants_legacy(errors: &Value) -> bool {
    let s = errors.to_string();
    ["specifiedByURL", "isRepeatable", "includeDeprecated", "isDeprecated", "description"]
        .iter()
        .any(|k| s.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_all_kinds() {
        let v = json!({"data":{"__schema":{
        "queryType":{"name":"Root"},"mutationType":null,"subscriptionType":null,
        "directives":[{"name":"auth","description":null,"isRepeatable":true,"locations":["FIELD_DEFINITION","OBJECT"],"args":[{"name":"role","description":null,"type":{"kind":"SCALAR","name":"String"},"defaultValue":"\"user\""}]},
                      {"name":"skip","locations":["FIELD"],"args":[]}],
        "types":[
            {"kind":"OBJECT","name":"Root","description":"Entry \"point\"","fields":[
                {"name":"node","description":null,"args":[{"name":"id","description":"The id","type":{"kind":"NON_NULL","ofType":{"kind":"SCALAR","name":"ID"}},"defaultValue":null}],
                 "type":{"kind":"INTERFACE","name":"Node"},"isDeprecated":false,"deprecationReason":null},
                {"name":"old","args":[],"type":{"kind":"LIST","ofType":{"kind":"NON_NULL","ofType":{"kind":"ENUM","name":"Color"}}},"isDeprecated":true,"deprecationReason":"use new"}],
             "interfaces":[]},
            {"kind":"INTERFACE","name":"Node","fields":[{"name":"id","args":[],"type":{"kind":"NON_NULL","ofType":{"kind":"SCALAR","name":"ID"}},"isDeprecated":false}],"possibleTypes":[{"kind":"OBJECT","name":"Thing"}]},
            {"kind":"OBJECT","name":"Thing","fields":[{"name":"id","args":[],"type":{"kind":"NON_NULL","ofType":{"kind":"SCALAR","name":"ID"}},"isDeprecated":false}],"interfaces":[{"kind":"INTERFACE","name":"Node"}]},
            {"kind":"UNION","name":"Any","possibleTypes":[{"kind":"OBJECT","name":"Thing"}]},
            {"kind":"ENUM","name":"Color","enumValues":[{"name":"RED","isDeprecated":false},{"name":"BLUE","isDeprecated":true,"deprecationReason":"No longer supported"}]},
            {"kind":"INPUT_OBJECT","name":"Filter","inputFields":[{"name":"color","type":{"kind":"ENUM","name":"Color"},"defaultValue":"RED"}]},
            {"kind":"SCALAR","name":"DateTime","specifiedByURL":"https://scalars.graphql.org/andimarek/date-time"},
            {"kind":"SCALAR","name":"String"},
            {"kind":"OBJECT","name":"__Type","fields":[]}
        ]}}});
        let sdl = to_sdl(&v).unwrap();
        assert!(sdl.contains("schema {\n  query: Root\n}"), "{sdl}");
        assert!(
            sdl.contains("directive @auth(role: String = \"user\") repeatable on FIELD_DEFINITION | OBJECT")
        );
        assert!(!sdl.contains("@skip"));
        assert!(sdl.contains("type Thing implements Node"));
        assert!(sdl.contains("old: [Color!] @deprecated(reason: \"use new\")"));
        assert!(sdl.contains("BLUE @deprecated\n"));
        assert!(sdl.contains("union Any = Thing"));
        assert!(sdl.contains("color: Color = RED"));
        assert!(sdl.contains("\"\"\"\nEntry \"point\"\n\"\"\""));
        assert!(sdl.contains("@specifiedBy(url: \"https://scalars.graphql.org/andimarek/date-time\")"));
        assert!(!sdl.contains("__Type") && !sdl.contains("scalar String"));
        let parsed = apollo_compiler::Schema::parse_and_validate(&sdl, "x.graphql");
        assert!(parsed.is_ok(), "{sdl}\n{:?}", parsed.err().map(|e| e.errors.to_string()));
    }

    #[test]
    fn query_variants() {
        assert!(query(true).contains("specifiedByURL"));
        assert!(!query(false).contains("specifiedByURL"));
        assert!(wants_legacy(&json!([{"message":"Cannot query field \"specifiedByURL\""}])));
    }
}
