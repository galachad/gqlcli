//! Cutting a schema down to what an agent needs: type/kind/field filters, deprecation and
//! description stripping, root-operation selection, reachability pruning, and depth-limited
//! extraction around a type. Removals are followed by a cleanup pass so the result stays a
//! consistent schema (fields pointing at removed types are dropped, empty types removed).

use anyhow::{Result, bail};
use apollo_compiler::ast::OperationType;
use apollo_compiler::schema::{ExtendedType, Type};
use apollo_compiler::{Name, Schema};
use regex::Regex;
use std::collections::{BTreeSet, HashSet, VecDeque};

/// A type-name pattern: a glob (`*`, `?`) or `/regex/`.
#[derive(Debug, Clone)]
pub struct Pattern {
    re: Regex,
}

impl Pattern {
    pub fn new(p: &str) -> Result<Self> {
        let p = p.trim();
        let re = if p.len() > 2 && p.starts_with('/') && p.ends_with('/') {
            Regex::new(&p[1..p.len() - 1])?
        } else {
            let mut s = String::from("^");
            for c in p.chars() {
                match c {
                    '*' => s.push_str(".*"),
                    '?' => s.push('.'),
                    c => s.push_str(&regex::escape(&c.to_string())),
                }
            }
            s.push('$');
            Regex::new(&s)?
        };
        Ok(Pattern { re })
    }
    pub fn matches(&self, s: &str) -> bool {
        self.re.is_match(s)
    }
}

pub fn patterns(list: &[String]) -> Result<Vec<Pattern>> {
    list.iter().flat_map(|s| s.split(',')).filter(|s| !s.trim().is_empty()).map(Pattern::new).collect()
}

fn any_match(ps: &[Pattern], s: &str) -> bool {
    ps.iter().any(|p| p.matches(s))
}

/// Type kinds, as used by `--kind` / `--exclude-kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Kind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    #[value(alias = "input_object", alias = "input-object")]
    Input,
    /// Directive definitions (only meaningful for `--exclude-kind`).
    #[value(alias = "directives")]
    Directive,
}

impl Kind {
    pub fn of(t: &ExtendedType) -> Kind {
        match t {
            ExtendedType::Scalar(_) => Kind::Scalar,
            ExtendedType::Object(_) => Kind::Object,
            ExtendedType::Interface(_) => Kind::Interface,
            ExtendedType::Union(_) => Kind::Union,
            ExtendedType::Enum(_) => Kind::Enum,
            ExtendedType::InputObject(_) => Kind::Input,
        }
    }
    /// Introspection-style name (`INPUT_OBJECT`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Scalar => "SCALAR",
            Kind::Object => "OBJECT",
            Kind::Interface => "INTERFACE",
            Kind::Union => "UNION",
            Kind::Enum => "ENUM",
            Kind::Input => "INPUT_OBJECT",
            Kind::Directive => "DIRECTIVE",
        }
    }
}

/// `query` / `mutation` / `subscription`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Root {
    Query,
    Mutation,
    Subscription,
}

impl Root {
    pub fn op(self) -> OperationType {
        match self {
            Root::Query => OperationType::Query,
            Root::Mutation => OperationType::Mutation,
            Root::Subscription => OperationType::Subscription,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Shape {
    pub include_types: Vec<Pattern>,
    pub exclude_types: Vec<Pattern>,
    /// `Type.field` patterns (globs apply to the whole `Type.field` string).
    pub exclude_fields: Vec<Pattern>,
    pub exclude_kinds: Vec<Kind>,
    pub no_descriptions: bool,
    pub no_deprecated: bool,
    /// Drop custom directive definitions and applied directives (keeps `@deprecated`).
    pub no_directives: bool,
    /// Keep only these root operations (and what they reach).
    pub roots: Vec<Root>,
    /// Keep only types reachable from these types.
    pub reachable_from: Vec<String>,
    /// Drop types not reachable from the root operation types.
    pub prune_unreachable: bool,
    /// Keep only types within `depth` hops of these types (references outside are kept as names).
    pub around: Vec<String>,
    pub depth: usize,
}

impl Shape {
    pub fn is_noop(&self) -> bool {
        self.include_types.is_empty()
            && self.exclude_types.is_empty()
            && self.exclude_fields.is_empty()
            && self.exclude_kinds.is_empty()
            && !self.no_descriptions
            && !self.no_deprecated
            && !self.no_directives
            && self.roots.is_empty()
            && self.reachable_from.is_empty()
            && !self.prune_unreachable
            && self.around.is_empty()
    }
}

fn user_types(schema: &Schema) -> Vec<Name> {
    schema.types.iter().filter(|(_, t)| !t.is_built_in()).map(|(n, _)| n.clone()).collect()
}

fn is_deprecated(d: &apollo_compiler::ast::DirectiveList) -> bool {
    d.get("deprecated").is_some()
}

/// Named types an entry refers to (outgoing edges for reachability).
pub fn references(schema: &Schema, t: &ExtendedType, implementers: bool) -> Vec<Name> {
    let mut out: Vec<Name> = Vec::new();
    let mut push = |ty: &Type| out.push(ty.inner_named_type().clone());
    match t {
        ExtendedType::Object(o) => {
            for f in o.fields.values() {
                push(&f.ty);
                for a in &f.arguments {
                    push(&a.ty);
                }
            }
            out.extend(o.implements_interfaces.iter().map(|i| i.name.clone()));
        }
        ExtendedType::Interface(i) => {
            for f in i.fields.values() {
                push(&f.ty);
                for a in &f.arguments {
                    push(&a.ty);
                }
            }
            out.extend(i.implements_interfaces.iter().map(|i| i.name.clone()));
            if implementers {
                for (n, ty) in &schema.types {
                    let imps = match ty {
                        ExtendedType::Object(o) => &o.implements_interfaces,
                        ExtendedType::Interface(o) => &o.implements_interfaces,
                        _ => continue,
                    };
                    if imps.iter().any(|x| x.name == i.name) {
                        out.push(n.clone());
                    }
                }
            }
        }
        ExtendedType::Union(u) => out.extend(u.members.iter().map(|m| m.name.clone())),
        ExtendedType::InputObject(io) => {
            for f in io.fields.values() {
                push(&f.ty);
            }
        }
        ExtendedType::Scalar(_) | ExtendedType::Enum(_) => {}
    }
    out
}

/// BFS over [`references`] from `starts`, up to `max_depth` hops (`None` = unlimited).
pub fn reachable(schema: &Schema, starts: &[Name], max_depth: Option<usize>) -> HashSet<Name> {
    let mut seen: HashSet<Name> = HashSet::new();
    let mut q: VecDeque<(Name, usize)> = VecDeque::new();
    for s in starts {
        if schema.types.contains_key(s) && seen.insert(s.clone()) {
            q.push_back((s.clone(), 0));
        }
    }
    while let Some((n, d)) = q.pop_front() {
        if max_depth.is_some_and(|m| d >= m) {
            continue;
        }
        let Some(t) = schema.types.get(&n) else {
            continue;
        };
        for r in references(schema, t, true) {
            if schema.types.contains_key(&r) && seen.insert(r.clone()) {
                q.push_back((r, d + 1));
            }
        }
    }
    seen
}

pub fn root_names(schema: &Schema) -> Vec<(OperationType, Name)> {
    [OperationType::Query, OperationType::Mutation, OperationType::Subscription]
        .into_iter()
        .filter_map(|op| schema.root_operation(op).map(|n| (op, n.clone())))
        .collect()
}

fn names_in(schema: &Schema, list: &[String]) -> Result<Vec<Name>> {
    let mut out = Vec::new();
    for n in list {
        let found = schema
            .types
            .keys()
            .find(|k| k.as_str() == n)
            .or_else(|| schema.types.keys().find(|k| k.as_str().eq_ignore_ascii_case(n)));
        match found {
            Some(k) => out.push(k.clone()),
            None => bail!("type '{n}' is not in the schema"),
        }
    }
    Ok(out)
}

/// Apply `shape` to a copy of `schema`.
pub fn apply(schema: &Schema, shape: &Shape) -> Result<Schema> {
    let mut s = schema.clone();
    if shape.is_noop() {
        return Ok(s);
    }

    // 1. Root operation selection.
    if !shape.roots.is_empty() {
        let keep: Vec<OperationType> = shape.roots.iter().map(|r| r.op()).collect();
        let def = s.schema_definition.make_mut();
        for (op, slot) in [
            (OperationType::Query, &mut def.query),
            (OperationType::Mutation, &mut def.mutation),
            (OperationType::Subscription, &mut def.subscription),
        ] {
            if !keep.contains(&op) {
                if let Some(n) = slot.take() {
                    s.types.shift_remove(&n.name);
                }
            }
        }
    }

    // 2. Type and kind filters.
    let mut removed: BTreeSet<Name> = BTreeSet::new();
    for n in user_types(&s) {
        let t = &s.types[&n];
        let kind = Kind::of(t);
        let excluded = shape.exclude_kinds.contains(&kind)
            || any_match(&shape.exclude_types, &n)
            || (!shape.include_types.is_empty()
                && kind != Kind::Scalar
                && !any_match(&shape.include_types, &n));
        if excluded {
            removed.insert(n);
        }
    }
    for n in &removed {
        s.types.shift_remove(n);
    }
    if shape.exclude_kinds.contains(&Kind::Directive) || shape.no_directives {
        s.directive_definitions.retain(|_, d| d.is_built_in());
    }

    // 3. Field filters and deprecations.
    let field_excluded = |t: &str, f: &str| {
        !shape.exclude_fields.is_empty() && any_match(&shape.exclude_fields, &format!("{t}.{f}"))
    };
    let no_dep = shape.no_deprecated;
    for (tn, t) in s.types.iter_mut() {
        if t.is_built_in() {
            continue;
        }
        match t {
            ExtendedType::Object(o) => {
                let o = o.make_mut();
                o.fields.retain(|fname, f| {
                    !(field_excluded(tn, fname) || no_dep && is_deprecated(&f.directives))
                });
                if no_dep {
                    for f in o.fields.values_mut() {
                        f.make_mut().arguments.retain(|a| !is_deprecated(&a.directives));
                    }
                }
            }
            ExtendedType::Interface(o) => {
                let o = o.make_mut();
                o.fields.retain(|fname, f| {
                    !(field_excluded(tn, fname) || no_dep && is_deprecated(&f.directives))
                });
            }
            ExtendedType::InputObject(o) => {
                let o = o.make_mut();
                o.fields.retain(|fname, f| {
                    !(field_excluded(tn, fname) || no_dep && is_deprecated(&f.directives))
                });
            }
            ExtendedType::Enum(e) if no_dep => {
                e.make_mut().values.retain(|_, v| !is_deprecated(&v.directives));
            }
            _ => {}
        }
    }

    // 4. Cleanup dangling references (not for `around`, which is a reading view).
    if shape.around.is_empty() {
        cleanup(&mut s);
    }

    // 5. Reachability.
    let mut starts = names_in(&s, &shape.reachable_from)?;
    if starts.is_empty() && (shape.prune_unreachable || !shape.roots.is_empty()) {
        starts = root_names(&s).into_iter().map(|(_, n)| n).collect();
    }
    if !starts.is_empty() {
        let keep = reachable(&s, &starts, None);
        s.types.retain(|n, t| t.is_built_in() || keep.contains(n));
        cleanup(&mut s);
    }

    // 6. Depth-limited extraction.
    if !shape.around.is_empty() {
        let starts = names_in(&s, &shape.around)?;
        let keep = reachable(&s, &starts, Some(shape.depth));
        s.types.retain(|n, t| t.is_built_in() || keep.contains(n));
        let def = s.schema_definition.make_mut();
        for slot in [&mut def.query, &mut def.mutation, &mut def.subscription] {
            if slot.as_ref().is_some_and(|n| !keep.contains(&n.name)) {
                *slot = None;
            }
        }
    }

    // 7. Descriptions and applied directives.
    if shape.no_descriptions || shape.no_directives {
        strip(&mut s, shape.no_descriptions, shape.no_directives);
    }
    Ok(s)
}

fn keep_directive(name: &str) -> bool {
    matches!(name, "deprecated" | "specifiedBy" | "oneOf")
}

fn strip(s: &mut Schema, descriptions: bool, directives: bool) {
    macro_rules! dir {
        ($d:expr) => {
            if directives {
                $d.retain(|d| keep_directive(&d.name));
            }
        };
    }
    if descriptions {
        s.schema_definition.make_mut().description = None;
        for d in s.directive_definitions.values_mut() {
            if !d.is_built_in() {
                let d = d.make_mut();
                d.description = None;
                for a in d.arguments.iter_mut() {
                    a.make_mut().description = None;
                }
            }
        }
    }
    dir!(s.schema_definition.make_mut().directives);
    for t in s.types.values_mut() {
        if t.is_built_in() {
            continue;
        }
        match t {
            ExtendedType::Scalar(x) => {
                let x = x.make_mut();
                if descriptions {
                    x.description = None;
                }
                dir!(x.directives);
            }
            ExtendedType::Object(x) => {
                let x = x.make_mut();
                if descriptions {
                    x.description = None;
                }
                dir!(x.directives);
                for f in x.fields.values_mut() {
                    let f = f.make_mut();
                    if descriptions {
                        f.description = None;
                    }
                    dir!(f.directives);
                    for a in f.arguments.iter_mut() {
                        let a = a.make_mut();
                        if descriptions {
                            a.description = None;
                        }
                        dir!(a.directives);
                    }
                }
            }
            ExtendedType::Interface(x) => {
                let x = x.make_mut();
                if descriptions {
                    x.description = None;
                }
                dir!(x.directives);
                for f in x.fields.values_mut() {
                    let f = f.make_mut();
                    if descriptions {
                        f.description = None;
                    }
                    dir!(f.directives);
                    for a in f.arguments.iter_mut() {
                        let a = a.make_mut();
                        if descriptions {
                            a.description = None;
                        }
                        dir!(a.directives);
                    }
                }
            }
            ExtendedType::Union(x) => {
                let x = x.make_mut();
                if descriptions {
                    x.description = None;
                }
                dir!(x.directives);
            }
            ExtendedType::Enum(x) => {
                let x = x.make_mut();
                if descriptions {
                    x.description = None;
                }
                dir!(x.directives);
                for v in x.values.values_mut() {
                    let v = v.make_mut();
                    if descriptions {
                        v.description = None;
                    }
                    dir!(v.directives);
                }
            }
            ExtendedType::InputObject(x) => {
                let x = x.make_mut();
                if descriptions {
                    x.description = None;
                }
                dir!(x.directives);
                for f in x.fields.values_mut() {
                    let f = f.make_mut();
                    if descriptions {
                        f.description = None;
                    }
                    dir!(f.directives);
                }
            }
        }
    }
}

/// Remove references to missing types until nothing changes.
pub fn cleanup(s: &mut Schema) {
    loop {
        let present: HashSet<Name> = s.types.keys().cloned().collect();
        let ok = |ty: &Type| present.contains(ty.inner_named_type());
        let mut drop_types: Vec<Name> = Vec::new();
        let mut changed = false;
        for (n, t) in s.types.iter_mut() {
            if t.is_built_in() {
                continue;
            }
            match t {
                ExtendedType::Object(_) | ExtendedType::Interface(_) => {
                    let (fields, imps) = match t {
                        ExtendedType::Object(o) => {
                            let o = o.make_mut();
                            (&mut o.fields, &mut o.implements_interfaces)
                        }
                        ExtendedType::Interface(o) => {
                            let o = o.make_mut();
                            (&mut o.fields, &mut o.implements_interfaces)
                        }
                        _ => unreachable!(),
                    };
                    let before = fields.len() + imps.len();
                    imps.retain(|i| present.contains(&i.name));
                    fields.retain(|_, f| {
                        ok(&f.ty)
                            && f.arguments
                                .iter()
                                .all(|a| ok(&a.ty) || !(a.ty.is_non_null() && a.default_value.is_none()))
                    });
                    for f in fields.values_mut() {
                        if f.arguments.iter().any(|a| !ok(&a.ty)) {
                            f.make_mut().arguments.retain(|a| ok(&a.ty));
                        }
                    }
                    changed |= before != fields.len() + imps.len();
                    if fields.is_empty() {
                        drop_types.push(n.clone());
                    }
                }
                ExtendedType::Union(u) => {
                    let before = u.members.len();
                    u.make_mut().members.retain(|m| present.contains(&m.name));
                    changed |= before != u.members.len();
                    if u.members.is_empty() {
                        drop_types.push(n.clone());
                    }
                }
                ExtendedType::InputObject(io) => {
                    if io
                        .fields
                        .values()
                        .any(|f| !ok(&f.ty) && f.ty.is_non_null() && f.default_value.is_none())
                    {
                        drop_types.push(n.clone());
                        continue;
                    }
                    let before = io.fields.len();
                    io.make_mut().fields.retain(|_, f| ok(&f.ty));
                    changed |= before != io.fields.len();
                    if io.fields.is_empty() {
                        drop_types.push(n.clone());
                    }
                }
                ExtendedType::Enum(e) => {
                    if e.values.is_empty() {
                        drop_types.push(n.clone());
                    }
                }
                ExtendedType::Scalar(_) => {}
            }
        }
        for n in &drop_types {
            s.types.shift_remove(n);
        }
        let def = s.schema_definition.make_mut();
        for slot in [&mut def.query, &mut def.mutation, &mut def.subscription] {
            if slot.as_ref().is_some_and(|n| !has_type_set(&present, &drop_types, &n.name)) {
                *slot = None;
                changed = true;
            }
        }
        let before = s.directive_definitions.len();
        s.directive_definitions.retain(|_, d| {
            d.is_built_in()
                || d.arguments.iter().all(|a| {
                    present.contains(a.ty.inner_named_type()) && !drop_types.contains(a.ty.inner_named_type())
                })
        });
        changed |= before != s.directive_definitions.len();
        if !changed && drop_types.is_empty() {
            break;
        }
    }
}

fn has_type_set(present: &HashSet<Name>, dropped: &[Name], n: &Name) -> bool {
    present.contains(n) && !dropped.contains(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDL: &str = r#"
type Query { user(id: ID!): User  search(term: String!, filter: Filter): [SearchResult!]!  legacy: String @deprecated(reason: "gone") internalStats: Stats }
type Mutation { createUser(input: UserInput!): User }
interface Node { id: ID! }
"A user" type User implements Node { id: ID! name: String orders(status: Status): [Order!]! secret: Secret }
type Order implements Node { id: ID! total: Float status: Status }
type Secret { value: String }
type Stats { count: Int }
union SearchResult = User | Order
enum Status { OPEN CLOSED OLD @deprecated }
input Filter { status: Status }
input UserInput { name: String! secret: SecretInput! }
input SecretInput { value: String }
type Orphan { x: Int }
"#;

    fn schema() -> Schema {
        Schema::parse_and_validate(SDL, "t.graphql").unwrap().into_inner()
    }

    fn names(s: &Schema) -> Vec<String> {
        user_types(s).iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn excluding_a_type_cleans_up_references() {
        let s = apply(
            &schema(),
            &Shape { exclude_types: patterns(&["Secret*".into()]).unwrap(), ..Default::default() },
        )
        .unwrap();
        let n = names(&s);
        assert!(!n.contains(&"Secret".to_string()));
        // UserInput needs a SecretInput!, so it goes; createUser goes; Mutation goes.
        assert!(!n.contains(&"UserInput".to_string()));
        assert!(!n.contains(&"Mutation".to_string()));
        assert!(s.root_operation(OperationType::Mutation).is_none());
        let user = s.get_object("User").unwrap();
        assert!(!user.fields.contains_key("secret"));
        Schema::parse_and_validate(s.to_string(), "x").expect("still valid");
    }

    #[test]
    fn roots_and_reachability() {
        let s = apply(&schema(), &Shape { roots: vec![Root::Query], ..Default::default() }).unwrap();
        let n = names(&s);
        assert!(!n.contains(&"Orphan".to_string()));
        assert!(!n.contains(&"UserInput".to_string()));
        assert!(n.contains(&"Order".to_string()));
        Schema::parse_and_validate(s.to_string(), "x").expect("still valid");
    }

    #[test]
    fn deprecated_descriptions_and_kinds() {
        let s = apply(
            &schema(),
            &Shape {
                no_deprecated: true,
                no_descriptions: true,
                exclude_kinds: vec![Kind::Union],
                exclude_fields: patterns(&["*.internal*".into()]).unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let sdl = s.to_string();
        assert!(!sdl.contains("legacy") && !sdl.contains("OLD") && !sdl.contains("A user"));
        assert!(!sdl.contains("search") && !sdl.contains("internalStats"));
        Schema::parse_and_validate(sdl, "x").expect("still valid");
    }

    #[test]
    fn around_with_depth() {
        let s =
            apply(&schema(), &Shape { around: vec!["user".into()], depth: 1, ..Default::default() }).unwrap();
        let mut n = names(&s);
        n.sort();
        assert_eq!(n, ["Node", "Order", "Secret", "Status", "User"]);
        assert!(apply(&schema(), &Shape { around: vec!["Nope".into()], ..Default::default() }).is_err());
    }

    #[test]
    fn include_keeps_matching_and_scalars() {
        let s = apply(
            &schema(),
            &Shape { include_types: patterns(&["Query,User,Node".into()]).unwrap(), ..Default::default() },
        )
        .unwrap();
        let mut n = names(&s);
        n.sort();
        assert_eq!(n, ["Node", "Query", "User"]);
        assert!(s.get_object("User").unwrap().fields.contains_key("name"));
    }

    #[test]
    fn regex_patterns() {
        let p = Pattern::new("/^Se.*t$/").unwrap();
        assert!(p.matches("Secret") && !p.matches("Search"));
        assert!(Pattern::new("Us?r").unwrap().matches("User"));
    }
}
