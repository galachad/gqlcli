//! Type listing, search, type descriptions and enum value search.

use crate::graph::{self, Graph, PathFilter, levenshtein};
use crate::minify::minify_type;
use crate::shape::Kind;
use apollo_compiler::Schema;
use apollo_compiler::ast::{DirectiveList, InputValueDefinition};
use apollo_compiler::schema::ExtendedType;
use serde_json::{Value, json};
use std::fmt::Write;

fn first_line(d: Option<&str>) -> Option<String> {
    d.map(|d| d.trim().lines().next().unwrap_or("").trim().to_string()).filter(|s| !s.is_empty())
}

fn deprecation(d: &DirectiveList) -> Option<String> {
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

fn field_count(t: &ExtendedType) -> usize {
    match t {
        ExtendedType::Object(o) => o.fields.len(),
        ExtendedType::Interface(o) => o.fields.len(),
        ExtendedType::InputObject(o) => o.fields.len(),
        ExtendedType::Enum(e) => e.values.len(),
        ExtendedType::Union(u) => u.members.len(),
        ExtendedType::Scalar(_) => 0,
    }
}

pub fn user_types(s: &Schema) -> impl Iterator<Item = (&apollo_compiler::Name, &ExtendedType)> {
    s.types.iter().filter(|(_, t)| !t.is_built_in())
}

/// `types`: one row per type.
pub fn list_types(s: &Schema, kinds: &[Kind]) -> Vec<Value> {
    user_types(s)
        .filter(|(_, t)| kinds.is_empty() || kinds.contains(&Kind::of(t)))
        .map(|(n, t)| {
            let mut v = json!({"name": n.as_str(), "kind": Kind::of(t).as_str(), "size": field_count(t)});
            if let Some(d) = first_line(t.description().map(|d| d.as_str())) {
                v["description"] = json!(d);
            }
            v
        })
        .collect()
}

pub fn render_types(rows: &[Value]) -> String {
    let mut out = String::new();
    for r in rows {
        let _ = write!(
            out,
            "{:<12} {} ({})",
            r["kind"].as_str().unwrap_or(""),
            r["name"].as_str().unwrap_or(""),
            r["size"]
        );
        if let Some(d) = r["description"].as_str() {
            let _ = write!(out, "  # {d}");
        }
        out.push('\n');
    }
    if rows.is_empty() {
        out.push_str("(no types)\n");
    }
    out
}

fn term_hits(term: &str, name: &str) -> Option<(u32, &'static str)> {
    let t = term.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    if n == t {
        Some((100, "exact"))
    } else if n.starts_with(&t) {
        Some((60, "prefix"))
    } else if n.contains(&t) {
        Some((40, "contains"))
    } else if t.len() >= 4 && levenshtein(&t, &n) <= if t.len() >= 7 { 2 } else { 1 } {
        Some((25, "fuzzy"))
    } else {
        None
    }
}

pub struct SearchOpts {
    pub kinds: Vec<Kind>,
    pub limit: usize,
    pub fields: bool,
    pub descriptions: bool,
    pub with_paths: bool,
    pub minify: bool,
    pub sdl: bool,
}

/// Score every type against all `terms` (a type must match at least one term).
pub fn search(s: &Schema, g: &Graph, terms: &[String], o: &SearchOpts) -> Vec<Value> {
    let mut hits: Vec<(u32, Value)> = Vec::new();
    for (name, t) in user_types(s) {
        if !o.kinds.is_empty() && !o.kinds.contains(&Kind::of(t)) {
            continue;
        }
        let mut score = 0u32;
        let mut matched: Vec<String> = Vec::new();
        for term in terms {
            let tl = term.to_ascii_lowercase();
            let mut best = 0u32;
            let mut why = String::new();
            if let Some((sc, w)) = term_hits(term, name) {
                best = sc;
                why = format!("name:{w}");
            }
            if o.fields {
                let mut check = |fname: &str, label: &str| {
                    if let Some((sc, _)) = term_hits(term, fname) {
                        let sc = sc * 3 / 10;
                        if sc > best {
                            best = sc;
                            why = format!("{label}:{fname}");
                        }
                    }
                };
                match t {
                    ExtendedType::Object(x) => x.fields.keys().for_each(|f| check(f, "field")),
                    ExtendedType::Interface(x) => x.fields.keys().for_each(|f| check(f, "field")),
                    ExtendedType::InputObject(x) => x.fields.keys().for_each(|f| check(f, "field")),
                    ExtendedType::Enum(x) => x.values.keys().for_each(|f| check(f, "value")),
                    _ => {}
                }
            }
            if o.descriptions && best < 5 {
                let desc_match = t.description().is_some_and(|d| d.to_ascii_lowercase().contains(&tl))
                    || match t {
                        ExtendedType::Object(x) => x.fields.values().any(|f| {
                            f.description.as_ref().is_some_and(|d| d.to_ascii_lowercase().contains(&tl))
                        }),
                        ExtendedType::Interface(x) => x.fields.values().any(|f| {
                            f.description.as_ref().is_some_and(|d| d.to_ascii_lowercase().contains(&tl))
                        }),
                        _ => false,
                    };
                if desc_match {
                    best = 5;
                    why = "description".into();
                }
            }
            if best > 0 {
                score += best;
                matched.push(format!("{term}={why}"));
            }
        }
        if score == 0 {
            continue;
        }
        let mut v = json!({
            "name": name.as_str(),
            "kind": Kind::of(t).as_str(),
            "score": score,
            "matches": matched,
        });
        if let Some(d) = first_line(t.description().map(|d| d.as_str())) {
            v["description"] = json!(d);
        }
        hits.push((score, v));
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str())));
    hits.truncate(o.limit);
    let mut out: Vec<Value> = hits.into_iter().map(|(_, v)| v).collect();
    for v in out.iter_mut() {
        let name = v["name"].as_str().unwrap_or("").to_string();
        if o.with_paths {
            if let Some(p) = root_path(g, &name) {
                v["path"] = json!(p);
            }
        }
        if o.minify || o.sdl {
            if let Some(t) = s.types.get(name.as_str()) {
                v["definition"] = json!(if o.minify { minify_type(t, true) } else { type_sdl(s, &name) });
            }
        }
    }
    out
}

/// Shortest selection path from any root (query first) to `name`, as text.
pub fn root_path(g: &Graph, name: &str) -> Option<String> {
    let to = g.find(name).ok()?;
    for r in ["query", "mutation", "subscription"] {
        let Some(from) = g.root(r) else { continue };
        if from == to {
            return Some(g.node(to).name.clone());
        }
        let p = g.paths(from, to, &PathFilter::default(), 12, 1);
        if let Some(p) = p.first() {
            return Some(graph::path_text(p));
        }
    }
    None
}

pub fn render_search(rows: &[Value]) -> String {
    let mut out = String::new();
    for r in rows {
        let _ = write!(
            out,
            "{} ({}) score={}  [{}]",
            r["name"].as_str().unwrap_or(""),
            r["kind"].as_str().unwrap_or(""),
            r["score"],
            r["matches"]
                .as_array()
                .map(|m| m.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        );
        if let Some(d) = r["description"].as_str() {
            let _ = write!(out, "  # {d}");
        }
        out.push('\n');
        if let Some(p) = r["path"].as_str().filter(|p| *p != r["name"].as_str().unwrap_or("")) {
            let _ = writeln!(out, "  via {p}");
        }
        if let Some(d) = r["definition"].as_str() {
            for l in d.trim_end().lines() {
                let _ = writeln!(out, "  {l}");
            }
        }
    }
    if rows.is_empty() {
        out.push_str("(no matches)\n");
    }
    out
}

/// SDL of one type (as printed by apollo-compiler).
pub fn type_sdl(s: &Schema, name: &str) -> String {
    let shape = crate::shape::Shape { around: vec![name.to_string()], depth: 0, ..Default::default() };
    match crate::shape::apply(s, &shape) {
        Ok(one) => {
            let mut out = one.to_string();
            // Root schema definitions are not part of a type's description.
            if let Some(i) = out.find("schema {") {
                if let Some(end) = out[i..].find('}') {
                    out.replace_range(i..i + end + 1, "");
                }
            }
            out.trim().to_string() + "\n"
        }
        Err(_) => String::new(),
    }
}

fn args_json(args: &[apollo_compiler::Node<InputValueDefinition>]) -> Vec<Value> {
    args.iter()
        .map(|a| {
            let mut v = json!({"name": a.name.as_str(), "type": a.ty.to_string()});
            if let Some(d) = &a.default_value {
                v["default"] = json!(d.to_string());
            }
            if let Some(d) = first_line(a.description.as_deref()) {
                v["description"] = json!(d);
            }
            if let Some(r) = deprecation(&a.directives) {
                v["deprecated"] = json!(r);
            }
            v
        })
        .collect()
}

/// Structured description of one type, with incoming references.
pub fn describe(s: &Schema, g: &Graph, name: &str) -> anyhow::Result<Value> {
    let idx = g.find(name)?;
    let name = g.node(idx).name.clone();
    let t = &s.types[name.as_str()];
    let mut v = json!({"name": name, "kind": Kind::of(t).as_str()});
    if let Some(d) = t.description() {
        v["description"] = json!(d.trim());
    }
    let fields_json = |fields: &apollo_compiler::collections::IndexMap<
        apollo_compiler::Name,
        apollo_compiler::schema::Component<apollo_compiler::ast::FieldDefinition>,
    >| {
        fields
            .values()
            .map(|f| {
                let mut x = json!({"name": f.name.as_str(), "type": f.ty.to_string()});
                if !f.arguments.is_empty() {
                    x["args"] = json!(args_json(&f.arguments));
                }
                if let Some(d) = first_line(f.description.as_deref()) {
                    x["description"] = json!(d);
                }
                if let Some(r) = deprecation(&f.directives) {
                    x["deprecated"] = json!(r);
                }
                x
            })
            .collect::<Vec<_>>()
    };
    match t {
        ExtendedType::Object(o) => {
            v["fields"] = json!(fields_json(&o.fields));
            v["interfaces"] =
                json!(o.implements_interfaces.iter().map(|i| i.name.as_str()).collect::<Vec<_>>());
        }
        ExtendedType::Interface(o) => {
            v["fields"] = json!(fields_json(&o.fields));
            v["interfaces"] =
                json!(o.implements_interfaces.iter().map(|i| i.name.as_str()).collect::<Vec<_>>());
            let imps: Vec<String> = g
                .edges
                .iter()
                .filter(|e| e.kind == graph::EdgeKind::Implementation && e.from == name)
                .map(|e| e.to.clone())
                .collect();
            v["implementations"] = json!(imps);
        }
        ExtendedType::Union(u) => {
            v["members"] = json!(u.members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>());
        }
        ExtendedType::Enum(e) => {
            v["values"] = json!(
                e.values
                    .values()
                    .map(|x| {
                        let mut y = json!({"name": x.value.as_str()});
                        if let Some(d) = first_line(x.description.as_deref()) {
                            y["description"] = json!(d);
                        }
                        if let Some(r) = deprecation(&x.directives) {
                            y["deprecated"] = json!(r);
                        }
                        y
                    })
                    .collect::<Vec<_>>()
            );
        }
        ExtendedType::InputObject(io) => {
            v["fields"] = json!(
                io.fields
                    .values()
                    .map(|f| {
                        let mut x = json!({"name": f.name.as_str(), "type": f.ty.to_string()});
                        if let Some(d) = &f.default_value {
                            x["default"] = json!(d.to_string());
                        }
                        if let Some(d) = first_line(f.description.as_deref()) {
                            x["description"] = json!(d);
                        }
                        x
                    })
                    .collect::<Vec<_>>()
            );
        }
        ExtendedType::Scalar(sc) => {
            if let Some(d) = sc.directives.get("specifiedBy") {
                if let Some(u) = d.arguments.first().and_then(|a| a.value.as_str()) {
                    v["specified_by"] = json!(u);
                }
            }
        }
    }
    let refs: Vec<String> = g
        .edges
        .iter()
        .filter(|e| {
            e.to == name
                && matches!(
                    e.kind,
                    graph::EdgeKind::Field | graph::EdgeKind::Argument | graph::EdgeKind::InputField
                )
        })
        .map(|e| e.describe())
        .collect();
    v["referenced_by"] = json!(refs);
    if let Some(p) = root_path(g, &name) {
        v["path"] = json!(p);
    }
    Ok(v)
}

/// Enum values matching `query` (name or description; case-insensitive, fuzzy on names).
pub fn enum_search(s: &Schema, query: &str, enums: &[crate::shape::Pattern], limit: usize) -> Vec<Value> {
    let q = query.to_ascii_lowercase();
    let mut rows: Vec<(u32, Value)> = Vec::new();
    for (n, t) in user_types(s) {
        let ExtendedType::Enum(e) = t else { continue };
        if !enums.is_empty() && !enums.iter().any(|p| p.matches(n)) {
            continue;
        }
        for v in e.values.values() {
            let name = v.value.as_str();
            let score = if q.is_empty() {
                1
            } else if let Some((sc, _)) = term_hits(query, name) {
                sc
            } else if v.description.as_ref().is_some_and(|d| d.to_ascii_lowercase().contains(&q)) {
                10
            } else if n.as_str().to_ascii_lowercase().contains(&q) {
                5
            } else {
                0
            };
            if score == 0 {
                continue;
            }
            let mut row = json!({"enum": n.as_str(), "value": name});
            if let Some(d) = first_line(v.description.as_deref()) {
                row["description"] = json!(d);
            }
            if let Some(r) = deprecation(&v.directives) {
                row["deprecated"] = json!(r);
            }
            rows.push((score, row));
        }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter().take(limit).map(|(_, v)| v).collect()
}

pub fn render_enum_rows(rows: &[Value]) -> String {
    let mut out = String::new();
    for r in rows {
        let _ = write!(out, "{}.{}", r["enum"].as_str().unwrap_or(""), r["value"].as_str().unwrap_or(""));
        if r.get("deprecated").is_some() {
            out.push_str(" (deprecated)");
        }
        if let Some(d) = r["description"].as_str() {
            let _ = write!(out, "  # {d}");
        }
        out.push('\n');
    }
    if rows.is_empty() {
        out.push_str("(no matches)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::BuildOpts;

    const SDL: &str = r#"
type Query { products(first: Int): [Product!]! order(id: ID!): Order }
"A sellable item" type Product { id: ID! name: String! price: Money status: ProductStatus }
type Order { id: ID! lines: [OrderLine!]! }
type OrderLine { product: Product! quantity: Int! }
type Money { amount: Float! currency: Currency! }
enum Currency { "Euro" EUR USD CHF }
enum ProductStatus { ACTIVE "Not sold anymore" ARCHIVED @deprecated }
"#;

    #[test]
    fn search_ranks_names_fields_and_paths() {
        let s = Schema::parse_and_validate(SDL, "x").unwrap().into_inner();
        let g = Graph::build(&s, BuildOpts::default());
        let o = SearchOpts {
            kinds: vec![],
            limit: 5,
            fields: true,
            descriptions: true,
            with_paths: true,
            minify: true,
            sdl: false,
        };
        let r = search(&s, &g, &["product".into()], &o);
        assert_eq!(r[0]["name"], "Product");
        assert_eq!(r[0]["path"], "Query.products -> Product");
        assert!(r[0]["definition"].as_str().unwrap().starts_with("T:\"A sellable item\"Product"));
        assert!(r.iter().any(|v| v["name"] == "OrderLine"));
        let r = search(&s, &g, &["sellable".into()], &o);
        assert_eq!(r[0]["name"], "Product");
        let r = search(&s, &g, &["curency".into()], &o);
        assert_eq!(r[0]["name"], "Currency");
    }

    #[test]
    fn describe_and_enums() {
        let s = Schema::parse_and_validate(SDL, "x").unwrap().into_inner();
        let g = Graph::build(&s, BuildOpts::default());
        let d = describe(&s, &g, "product").unwrap();
        assert_eq!(d["name"], "Product");
        assert!(d["referenced_by"].as_array().unwrap().iter().any(|v| v == "OrderLine.product: Product!"));
        assert_eq!(d["path"], "Query.products -> Product");
        let e = enum_search(&s, "eur", &[], 10);
        assert_eq!(e[0]["value"], "EUR");
        let e = enum_search(&s, "sold", &[], 10);
        assert_eq!(e[0]["value"], "ARCHIVED");
        assert!(e[0]["deprecated"].is_string());
        assert!(type_sdl(&s, "Money").starts_with("type Money"));
    }
}
