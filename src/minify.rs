//! Compact one-line-per-type schema notation (inspired by Apollo MCP Server's minified
//! introspection), extended with scalars, root operations and default values.
//!
//! ```text
//! T=type,I=input,E=enum,U=union,F=interface,S=scalar,R=roots;s=String,i=Int,f=Float,b=Boolean,d=ID;
//! !=non-null,[]=list,<>=implements,=x default,@D=deprecated,"…"=description
//! ```

use apollo_compiler::ast::{DirectiveList, FieldDefinition, InputValueDefinition, OperationType};
use apollo_compiler::schema::{Component, ExtendedType, Type};
use apollo_compiler::{Name, Node, Schema};
use std::fmt::Write;

pub const LEGEND: &str = "T=type,I=input,E=enum,U=union,F=interface,S=scalar,R=roots;s=String,i=Int,f=Float,b=Boolean,d=ID;!=non-null,[]=list,<>=implements,=x default,@D=deprecated,\"...\"=description";

fn short(name: &str) -> &str {
    match name {
        "String" => "s",
        "Int" => "i",
        "Float" => "f",
        "Boolean" => "b",
        "ID" => "d",
        _ => name,
    }
}

pub fn type_str(ty: &Type) -> String {
    match ty {
        Type::Named(n) => short(n).to_string(),
        Type::NonNullNamed(n) => format!("{}!", short(n)),
        Type::List(i) => format!("[{}]", type_str(i)),
        Type::NonNullList(i) => format!("[{}]!", type_str(i)),
    }
}

fn norm(d: &str) -> String {
    d.split_whitespace().collect::<Vec<_>>().join(" ").replace('"', "'")
}

fn desc(d: &Option<Node<str>>, with: bool) -> String {
    match d {
        Some(d) if with && !d.trim().is_empty() => format!("\"{}\"", norm(d)),
        _ => String::new(),
    }
}

fn dep(d: &DirectiveList) -> String {
    let Some(dir) = d.get("deprecated") else {
        return String::new();
    };
    match dir.arguments.iter().find(|a| a.name == "reason").and_then(|a| a.value.as_str()) {
        Some(r) if r != "No longer supported" => format!("@D(\"{}\")", norm(r)),
        _ => "@D".into(),
    }
}

fn input_value(a: &InputValueDefinition, with_desc: bool) -> String {
    let mut s = desc(&a.description, with_desc);
    let _ = write!(s, "{}:{}", a.name, type_str(&a.ty));
    if let Some(v) = &a.default_value {
        let _ = write!(s, "={}", v.to_string().replace('\n', " "));
    }
    s.push_str(&dep(&a.directives));
    s
}

fn fields(
    f: &apollo_compiler::collections::IndexMap<Name, Component<FieldDefinition>>,
    with_desc: bool,
) -> String {
    f.values()
        .map(|f| {
            let mut s = desc(&f.description, with_desc);
            s.push_str(&f.name);
            if !f.arguments.is_empty() {
                let args: Vec<String> = f.arguments.iter().map(|a| input_value(a, with_desc)).collect();
                let _ = write!(s, "({})", args.join(","));
            }
            let _ = write!(s, ":{}{}", type_str(&f.ty), dep(&f.directives));
            s
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn ifaces(i: &apollo_compiler::collections::IndexSet<apollo_compiler::schema::ComponentName>) -> String {
    if i.is_empty() {
        String::new()
    } else {
        format!("<{}>", i.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(","))
    }
}

/// One type in minified notation.
pub fn minify_type(t: &ExtendedType, with_desc: bool) -> String {
    match t {
        ExtendedType::Scalar(x) => format!("S:{}{}", desc(&x.description, with_desc), x.name),
        ExtendedType::Object(x) => format!(
            "T:{}{}{}:{}",
            desc(&x.description, with_desc),
            x.name,
            ifaces(&x.implements_interfaces),
            fields(&x.fields, with_desc)
        ),
        ExtendedType::Interface(x) => format!(
            "F:{}{}{}:{}",
            desc(&x.description, with_desc),
            x.name,
            ifaces(&x.implements_interfaces),
            fields(&x.fields, with_desc)
        ),
        ExtendedType::Union(x) => format!(
            "U:{}{}:{}",
            desc(&x.description, with_desc),
            x.name,
            x.members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(",")
        ),
        ExtendedType::Enum(x) => format!(
            "E:{}{}:{}",
            desc(&x.description, with_desc),
            x.name,
            x.values
                .values()
                .map(|v| format!("{}{}{}", desc(&v.description, with_desc), v.value, dep(&v.directives)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        ExtendedType::InputObject(x) => format!(
            "I:{}{}:{}",
            desc(&x.description, with_desc),
            x.name,
            x.fields.values().map(|f| input_value(f, with_desc)).collect::<Vec<_>>().join(",")
        ),
    }
}

/// The whole schema: an optional legend comment, a roots line, then one line per type.
pub fn minify_schema(s: &Schema, with_desc: bool, legend: bool) -> String {
    let mut out = String::new();
    if legend {
        let _ = writeln!(out, "# {LEGEND}");
    }
    let roots: Vec<String> = [
        (OperationType::Query, "query"),
        (OperationType::Mutation, "mutation"),
        (OperationType::Subscription, "subscription"),
    ]
    .into_iter()
    .filter_map(|(op, k)| s.root_operation(op).map(|n| format!("{k}={n}")))
    .collect();
    if !roots.is_empty() {
        let _ = writeln!(out, "R:{}", roots.join(","));
    }
    for t in s.types.values().filter(|t| !t.is_built_in()) {
        out.push_str(&minify_type(t, with_desc));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minifies_every_kind() {
        let s = Schema::parse_and_validate(
            r#"
"Root" type Query { "Find a user" user(id: ID!, n: Int = 3): User  old: String @deprecated(reason: "use  user") }
interface Node { id: ID! }
type User implements Node { id: ID! tags: [String!]! score: Float ok: Boolean }
union R = User
enum Color { RED GREEN @deprecated }
input F { c: Color = RED }
scalar DateTime
"#,
            "x",
        )
        .unwrap();
        let m = minify_schema(&s, true, true);
        let lines: Vec<&str> = m.lines().collect();
        assert!(lines[0].starts_with("# T=type"));
        assert_eq!(lines[1], "R:query=Query");
        assert!(
            m.contains(r#"T:"Root"Query:"Find a user"user(id:d!,n:i=3):User,old:s@D("use user")"#),
            "{m}"
        );
        assert!(m.contains("T:User<Node>:id:d!,tags:[s!]!,score:f,ok:b"));
        assert!(m.contains("F:Node:id:d!"));
        assert!(m.contains("U:R:User"));
        assert!(m.contains("E:Color:RED,GREEN@D"));
        assert!(m.contains("I:F:c:Color=RED"));
        assert!(m.contains("S:DateTime"));
        let plain = minify_schema(&s, false, false);
        assert!(!plain.contains("Root") && !plain.starts_with('#'));
    }
}
