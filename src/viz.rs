//! Voyager-style interactive HTML visualization: a single self-contained file with the
//! schema embedded as JSON and a small vanilla-JS renderer (layered layout, pan/zoom,
//! details panel, search, Relay collapsing, path highlighting). No CDN, no network.

use crate::shape::Kind;
use apollo_compiler::Schema;
use apollo_compiler::ast::{InputValueDefinition, OperationType};
use apollo_compiler::schema::ExtendedType;
use serde_json::{Map, Value, json};

const TEMPLATE: &str = include_str!("../assets/viz.html");

fn dep(d: &apollo_compiler::ast::DirectiveList) -> Option<String> {
    let dir = d.get("deprecated")?;
    Some(
        dir.arguments
            .iter()
            .find(|a| a.name == "reason")
            .and_then(|a| a.value.as_str())
            .unwrap_or("No longer supported")
            .to_string(),
    )
}

fn input(a: &InputValueDefinition) -> Value {
    let mut v = json!({"name": a.name.as_str(), "type": a.ty.to_string(), "target": a.ty.inner_named_type().as_str()});
    if let Some(d) = &a.default_value {
        v["default"] = json!(d.to_string());
    }
    if let Some(d) = &a.description {
        v["description"] = json!(d.trim());
    }
    v
}

/// The JSON model embedded in the page.
pub fn model(s: &Schema, title: &str, focus: Option<&str>, highlight: Option<&str>) -> Value {
    let mut roots = Map::new();
    for (op, k) in [
        (OperationType::Query, "query"),
        (OperationType::Mutation, "mutation"),
        (OperationType::Subscription, "subscription"),
    ] {
        if let Some(n) = s.root_operation(op) {
            roots.insert(k.into(), json!(n.as_str()));
        }
    }
    let mut implementers: std::collections::HashMap<String, Vec<String>> = Default::default();
    for (n, t) in &s.types {
        let imps = match t {
            ExtendedType::Object(o) => &o.implements_interfaces,
            ExtendedType::Interface(o) => &o.implements_interfaces,
            _ => continue,
        };
        for i in imps {
            implementers.entry(i.name.to_string()).or_default().push(n.to_string());
        }
    }
    let mut types = Vec::new();
    for (n, t) in &s.types {
        if t.is_built_in() && !matches!(t, ExtendedType::Scalar(_)) || n.starts_with("__") {
            continue;
        }
        let mut v = json!({"name": n.as_str(), "kind": Kind::of(t).as_str()});
        if let Some(d) = t.description() {
            v["description"] = json!(d.trim());
        }
        let fields = |fs: &apollo_compiler::collections::IndexMap<
            apollo_compiler::Name,
            apollo_compiler::schema::Component<apollo_compiler::ast::FieldDefinition>,
        >| {
            fs.values()
                .map(|f| {
                    let mut x = json!({"name": f.name.as_str(), "type": f.ty.to_string(), "target": f.ty.inner_named_type().as_str()});
                    if !f.arguments.is_empty() {
                        x["args"] = json!(f.arguments.iter().map(|a| input(a)).collect::<Vec<_>>());
                    }
                    if let Some(d) = &f.description {
                        x["description"] = json!(d.trim());
                    }
                    if let Some(r) = dep(&f.directives) {
                        x["deprecated"] = json!(r);
                    }
                    x
                })
                .collect::<Vec<_>>()
        };
        match t {
            ExtendedType::Object(o) => {
                v["fields"] = json!(fields(&o.fields));
                v["interfaces"] =
                    json!(o.implements_interfaces.iter().map(|i| i.name.as_str()).collect::<Vec<_>>());
            }
            ExtendedType::Interface(o) => {
                v["fields"] = json!(fields(&o.fields));
                v["interfaces"] =
                    json!(o.implements_interfaces.iter().map(|i| i.name.as_str()).collect::<Vec<_>>());
                v["possibleTypes"] = json!(implementers.get(n.as_str()).cloned().unwrap_or_default());
            }
            ExtendedType::Union(u) => {
                v["possibleTypes"] = json!(u.members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>());
            }
            ExtendedType::Enum(e) => {
                v["values"] = json!(
                    e.values
                        .values()
                        .map(|x| {
                            let mut y = json!({"name": x.value.as_str()});
                            if let Some(d) = &x.description {
                                y["description"] = json!(d.trim());
                            }
                            if let Some(r) = dep(&x.directives) {
                                y["deprecated"] = json!(r);
                            }
                            y
                        })
                        .collect::<Vec<_>>()
                );
            }
            ExtendedType::InputObject(io) => {
                v["inputFields"] = json!(io.fields.values().map(|f| input(f)).collect::<Vec<_>>());
            }
            ExtendedType::Scalar(_) => {}
        }
        types.push(v);
    }
    let mut m = json!({
        "title": title,
        "generated": generated(),
        "roots": roots,
        "userTypes": crate::explore::user_types(s).count(),
        "types": types,
    });
    if let Some(f) = focus {
        m["focus"] = json!(f);
    }
    if let Some(h) = highlight {
        m["highlight"] = json!(h);
    }
    m
}

fn generated() -> String {
    // UTC date-time without extra dependencies.
    let secs = crate::cache::now();
    let days = secs / 86_400;
    let (y, mo, d) = civil(days as i64);
    let rem = secs % 86_400;
    format!("{y:04}-{mo:02}-{d:02} {:02}:{:02} UTC", rem / 3600, (rem % 3600) / 60)
}

fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Render the full HTML document.
pub fn render(s: &Schema, title: &str, focus: Option<&str>, highlight: Option<&str>) -> String {
    let data = model(s, title, focus, highlight).to_string();
    // Keep the JSON inside <script type="application/json"> inert.
    let data = data.replace("</", "<\\/").replace("<!--", "<\\!--");
    TEMPLATE.replacen("__GQLCLI_TITLE__", &html_escape(title), 1).replacen("__GQLCLI_DATA__", &data, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_self_contained_html() {
        let s = Schema::parse_and_validate(
            r#"type Query { user(id: ID!): User search: [R!]! }
               "Has </script> in it" type User implements Node { id: ID! name: String @deprecated }
               interface Node { id: ID! } union R = User enum E { A }"#,
            "x",
        )
        .unwrap();
        let html = render(&s, "Test <schema>", Some("User"), None);
        assert!(html.contains("<title>Test &lt;schema&gt;</title>"));
        assert!(!html.contains("__GQLCLI_DATA__"));
        assert_eq!(html.matches("</script>").count(), 2, "embedded data must not close the script tag");
        assert!(!html.contains("http://cdn") && !html.contains("<script src"));
        let m = model(&s, "t", None, None);
        let node = m["types"].as_array().unwrap().iter().find(|t| t["name"] == "Node").unwrap();
        assert_eq!(node["possibleTypes"][0], "User");
        assert_eq!(m["roots"]["query"], "Query");
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_429), (2025, 12, 7));
    }
}
