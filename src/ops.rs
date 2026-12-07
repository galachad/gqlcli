//! Operation validation, variable coercion and mutation guards.

use crate::source::diagnostics;
use anyhow::{Context, Result, bail};
use apollo_compiler::ExecutableDocument;
use apollo_compiler::Schema;
use apollo_compiler::ast::OperationType;
use apollo_compiler::executable::{Selection, SelectionSet};
use apollo_compiler::validation::Valid;
use serde_json::{Map, Value, json};

fn depth(set: &SelectionSet, doc: &ExecutableDocument, guard: usize) -> usize {
    if guard > 64 {
        return guard;
    }
    set.selections
        .iter()
        .map(|s| match s {
            Selection::Field(f) => {
                if f.selection_set.selections.is_empty() {
                    1
                } else {
                    1 + depth(&f.selection_set, doc, guard + 1)
                }
            }
            Selection::InlineFragment(i) => depth(&i.selection_set, doc, guard + 1),
            Selection::FragmentSpread(fs) => doc
                .fragments
                .get(&fs.fragment_name)
                .map(|fr| depth(&fr.selection_set, doc, guard + 1))
                .unwrap_or(0),
        })
        .max()
        .unwrap_or(0)
}

fn op_kind(t: OperationType) -> &'static str {
    match t {
        OperationType::Query => "query",
        OperationType::Mutation => "mutation",
        OperationType::Subscription => "subscription",
    }
}

fn describe_ops(doc: &ExecutableDocument) -> Vec<Value> {
    doc.operations
        .iter()
        .map(|op| {
            json!({
                "name": op.name.as_ref().map(|n| n.as_str()),
                "type": op_kind(op.operation_type),
                "variables": op.variables.iter().map(|v| {
                    let mut x = json!({"name": v.name.as_str(), "type": v.ty.to_string()});
                    if let Some(d) = &v.default_value { x["default"] = json!(d.to_string()); }
                    x
                }).collect::<Vec<_>>(),
                "root_fields": op.selection_set.selections.iter().filter_map(|s| match s {
                    Selection::Field(f) => Some(f.name.as_str()),
                    _ => None,
                }).collect::<Vec<_>>(),
                "depth": depth(&op.selection_set, doc, 0),
            })
        })
        .collect()
}

/// Validate an executable document. Returns `{valid, errors, operations}`.
pub fn validate(schema: &Valid<Schema>, source: &str, path: &str) -> Value {
    match ExecutableDocument::parse_and_validate(schema, source, path) {
        Ok(doc) => json!({"valid": true, "errors": [], "operations": describe_ops(&doc)}),
        Err(e) => json!({
            "valid": false,
            "errors": diagnostics(&e.errors),
            "operations": describe_ops(&e.partial),
        }),
    }
}

pub fn render_validation(v: &Value) -> String {
    let mut out = String::new();
    if v["valid"].as_bool() == Some(true) {
        out.push_str("valid\n");
    } else {
        out.push_str("invalid\n");
        for e in v["errors"].as_array().into_iter().flatten() {
            let loc =
                e["locations"].get(0).map(|l| format!("{}:{}: ", l["line"], l["column"])).unwrap_or_default();
            out.push_str(&format!("  {loc}{}\n", e["message"].as_str().unwrap_or("")));
        }
    }
    for op in v["operations"].as_array().into_iter().flatten() {
        let vars: Vec<String> = op["variables"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|x| format!("${}: {}", x["name"].as_str().unwrap_or(""), x["type"].as_str().unwrap_or("")))
            .collect();
        out.push_str(&format!(
            "  {} {}{} -> {} (depth {})\n",
            op["type"].as_str().unwrap_or(""),
            op["name"].as_str().unwrap_or("(anonymous)"),
            if vars.is_empty() { String::new() } else { format!("({})", vars.join(", ")) },
            op["root_fields"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default(),
            op["depth"]
        ));
    }
    out
}

/// The operation that would run: its type and its variable types (by name).
pub struct Picked {
    pub kind: OperationType,
    pub variables: Vec<(String, apollo_compiler::ast::Type)>,
}

/// Parse (without a schema) and pick the operation named `name` (or the only one).
pub fn pick(source: &str, name: Option<&str>) -> Result<Picked> {
    use apollo_compiler::ast::{Definition, Document};
    let doc = Document::parse(source, "operation.graphql").map_err(|e| {
        anyhow::anyhow!(
            "cannot parse the operation: {}",
            e.errors.iter().map(|d| d.to_json().message).collect::<Vec<_>>().join("; ")
        )
    })?;
    let ops: Vec<_> = doc
        .definitions
        .iter()
        .filter_map(|d| match d {
            Definition::OperationDefinition(o) => Some(o),
            _ => None,
        })
        .collect();
    let op = match name {
        Some(n) => ops
            .iter()
            .find(|o| o.name.as_ref().is_some_and(|x| x == n))
            .with_context(|| format!("no operation named '{n}' in the document"))?,
        None if ops.len() == 1 => &ops[0],
        None if ops.is_empty() => bail!("the document has no operation"),
        None => bail!("the document has {} operations; choose one with --operation NAME", ops.len()),
    };
    Ok(Picked {
        kind: op.operation_type,
        variables: op.variables.iter().map(|v| (v.name.to_string(), (*v.ty).clone())).collect(),
    })
}

/// Turn `name=value` pairs into JSON using the declared variable types.
pub fn coerce_vars(
    pairs: &[String],
    declared: &[(String, apollo_compiler::ast::Type)],
    base: Option<Value>,
) -> Result<Option<Value>> {
    let mut map = match base {
        Some(Value::Object(m)) => m,
        Some(Value::Null) | None => Map::new(),
        Some(_) => bail!("--variables must be a JSON object"),
    };
    for p in pairs {
        let (k, raw) =
            p.split_once('=').with_context(|| format!("--var must look like name=value (got '{p}')"))?;
        let k = k.trim().trim_start_matches('$');
        let ty = declared.iter().find(|(n, _)| n == k).map(|(_, t)| t);
        let Some(ty) = ty else {
            bail!(
                "variable '${k}' is not declared by the operation (declared: {})",
                declared.iter().map(|(n, _)| format!("${n}")).collect::<Vec<_>>().join(", ")
            );
        };
        let v = if ty.is_list() || raw.trim_start().starts_with(['{', '[']) || raw == "null" {
            serde_json::from_str(raw).with_context(|| format!("--var {k}: expected JSON for type {ty}"))?
        } else {
            match ty.inner_named_type().as_str() {
                "Int" => json!(
                    raw.trim().parse::<i64>().with_context(|| format!("--var {k}: '{raw}' is not an Int"))?
                ),
                "Float" => json!(
                    raw.trim()
                        .parse::<f64>()
                        .with_context(|| format!("--var {k}: '{raw}' is not a Float"))?
                ),
                "Boolean" => match raw.trim() {
                    "true" => json!(true),
                    "false" => json!(false),
                    _ => bail!("--var {k}: '{raw}' is not a Boolean"),
                },
                _ => json!(raw),
            }
        };
        map.insert(k.to_string(), v);
    }
    Ok(if map.is_empty() { None } else { Some(Value::Object(map)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Valid<Schema> {
        Schema::parse_and_validate(
            "type Query { user(id: ID!): User } type User { id: ID! name: String friends(first: Int): [User!]! } type Mutation { rename(id: ID!, name: String!): User }",
            "s",
        )
        .unwrap()
    }

    #[test]
    fn validates_with_locations_and_ops() {
        let ok = validate(
            &schema(),
            "query Q($id: ID!) { user(id: $id) { name friends { friends { id } } } }",
            "q",
        );
        assert_eq!(ok["valid"], true);
        assert_eq!(ok["operations"][0]["name"], "Q");
        assert_eq!(ok["operations"][0]["depth"], 4);
        let bad = validate(&schema(), "{ user(id: 1) { nam } }", "q");
        assert_eq!(bad["valid"], false);
        let errs = bad["errors"].as_array().unwrap();
        assert!(errs.iter().any(|e| e["message"].as_str().unwrap().contains("nam")), "{errs:?}");
        assert_eq!(bad["errors"][0]["locations"][0]["line"], 1);
        assert!(render_validation(&bad).contains("1:"));
    }

    #[test]
    fn picks_ops_and_coerces_vars() {
        let p = pick("mutation M($id: ID!, $n: Int, $ok: Boolean, $tags: [String!]) { rename(id: $id, name: \"x\") { id } }", None).unwrap();
        assert_eq!(p.kind, OperationType::Mutation);
        let v = coerce_vars(
            &["id=5".into(), "n=3".into(), "ok=true".into(), "tags=[\"a\"]".into()],
            &p.variables,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(v, json!({"id": "5", "n": 3, "ok": true, "tags": ["a"]}));
        assert!(coerce_vars(&["zzz=1".into()], &p.variables, None).is_err());
        assert!(coerce_vars(&["n=x".into()], &p.variables, None).is_err());
        assert!(pick("query A { a } query B { b }", None).is_err());
        assert_eq!(pick("query A { a } query B { b }", Some("B")).unwrap().kind, OperationType::Query);
    }
}
