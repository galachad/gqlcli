//! The schema as a directed graph: named types are nodes; fields, arguments, input fields,
//! union members and interface implementations are edges. Used for neighbors, relations,
//! shortest/all paths between types, field-path checking, and exports.

use crate::shape::Kind;
use anyhow::{Result, bail};
use apollo_compiler::Schema;
use apollo_compiler::ast::OperationType;
use apollo_compiler::schema::{ExtendedType, Type};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// Object/interface field returning the target type.
    Field,
    /// Field argument of the target (input) type.
    Argument,
    /// Input object field of the target type.
    InputField,
    /// Object/interface implements the target interface.
    Implements,
    /// Union has the target as a member.
    Member,
    /// Interface is implemented by the target type.
    Implementation,
}

impl EdgeKind {
    /// Edges that a query can follow (selecting a field or narrowing with `... on`).
    pub fn is_selection(self) -> bool {
        matches!(self, EdgeKind::Field | EdgeKind::Member | EdgeKind::Implementation)
    }
    pub fn is_narrowing(self) -> bool {
        matches!(self, EdgeKind::Member | EdgeKind::Implementation)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    pub name: String,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    /// Field (or input field) name, for field/argument/input_field edges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Argument name, for argument edges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arg: Option<String>,
    /// Full type reference, e.g. `[Order!]!` (field/argument/input_field edges).
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub list: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub non_null: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deprecated: bool,
}

impl Edge {
    /// Short label: `orders`, `user(id)`, `... on Product`, `implements Node`.
    pub fn label(&self) -> String {
        match self.kind {
            EdgeKind::Field | EdgeKind::InputField => self.field.clone().unwrap_or_default(),
            EdgeKind::Argument => {
                format!("{}({})", self.field.as_deref().unwrap_or(""), self.arg.as_deref().unwrap_or(""))
            }
            EdgeKind::Implements => format!("implements {}", self.to),
            EdgeKind::Member | EdgeKind::Implementation => format!("... on {}", self.to),
        }
    }
    /// `User.orders: [Order!]!` style description of this edge.
    pub fn describe(&self) -> String {
        match self.kind {
            EdgeKind::Field | EdgeKind::InputField => format!(
                "{}.{}: {}",
                self.from,
                self.field.as_deref().unwrap_or(""),
                self.ty.as_deref().unwrap_or(&self.to)
            ),
            EdgeKind::Argument => format!(
                "{}.{}({}: {})",
                self.from,
                self.field.as_deref().unwrap_or(""),
                self.arg.as_deref().unwrap_or(""),
                self.ty.as_deref().unwrap_or(&self.to)
            ),
            EdgeKind::Implements => format!("{} implements {}", self.from, self.to),
            EdgeKind::Member => format!("{} = ... | {}", self.from, self.to),
            EdgeKind::Implementation => format!("{} <- implemented by {}", self.from, self.to),
        }
    }
}

pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    index: HashMap<String, usize>,
    out: Vec<Vec<usize>>,
    inn: Vec<Vec<usize>>,
    /// Required arguments per `Type.field`, for selection skeletons.
    required_args: HashMap<(String, String), Vec<(String, String)>>,
    has_id: HashMap<String, bool>,
}

fn full_type(ty: &Type) -> String {
    ty.to_string()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BuildOpts {
    /// Include built-in scalars (String, Int, ...) as nodes.
    pub builtin_scalars: bool,
}

impl Graph {
    pub fn build(s: &Schema, opts: BuildOpts) -> Graph {
        let roots: HashMap<String, &'static str> = [
            (OperationType::Query, "query"),
            (OperationType::Mutation, "mutation"),
            (OperationType::Subscription, "subscription"),
        ]
        .into_iter()
        .filter_map(|(op, k)| s.root_operation(op).map(|n| (n.to_string(), k)))
        .collect();
        let keep = |name: &str, t: &ExtendedType| -> bool {
            if name.starts_with("__") {
                return false;
            }
            !t.is_built_in() || (opts.builtin_scalars && matches!(t, ExtendedType::Scalar(_)))
        };
        let mut g = Graph {
            nodes: Vec::new(),
            edges: Vec::new(),
            index: HashMap::new(),
            out: Vec::new(),
            inn: Vec::new(),
            required_args: HashMap::new(),
            has_id: HashMap::new(),
        };
        for (n, t) in &s.types {
            if !keep(n, t) {
                continue;
            }
            g.index.insert(n.to_string(), g.nodes.len());
            g.nodes.push(Node {
                name: n.to_string(),
                kind: Kind::of(t),
                description: t
                    .description()
                    .map(|d| d.lines().next().unwrap_or("").trim().to_string())
                    .filter(|d| !d.is_empty()),
                root: roots.get(n.as_str()).copied(),
            });
        }
        let mut edges: Vec<Edge> = Vec::new();
        let target_ok = |ty: &Type| {
            let n = ty.inner_named_type();
            s.types.get(n).is_some_and(|t| keep(n, t))
        };
        let field_edge = |from: &str, fname: &str, ty: &Type, kind: EdgeKind, dep: bool| Edge {
            from: from.to_string(),
            to: ty.inner_named_type().to_string(),
            kind,
            field: Some(fname.to_string()),
            arg: None,
            ty: Some(full_type(ty)),
            list: ty.is_list() || matches!(ty, Type::NonNullList(_) | Type::List(_)),
            non_null: ty.is_non_null(),
            deprecated: dep,
        };
        for (n, t) in &s.types {
            if !keep(n, t) {
                continue;
            }
            let from = n.as_str();
            match t {
                ExtendedType::Object(_) | ExtendedType::Interface(_) => {
                    let (fields, imps) = match t {
                        ExtendedType::Object(o) => (&o.fields, &o.implements_interfaces),
                        ExtendedType::Interface(o) => (&o.fields, &o.implements_interfaces),
                        _ => unreachable!(),
                    };
                    g.has_id.insert(from.to_string(), fields.contains_key("id"));
                    for f in fields.values() {
                        let dep = f.directives.get("deprecated").is_some();
                        if target_ok(&f.ty) {
                            edges.push(field_edge(from, &f.name, &f.ty, EdgeKind::Field, dep));
                        }
                        let mut req = Vec::new();
                        for a in &f.arguments {
                            if a.ty.is_non_null() && a.default_value.is_none() {
                                req.push((a.name.to_string(), full_type(&a.ty)));
                            }
                            if target_ok(&a.ty) {
                                let mut e = field_edge(from, &f.name, &a.ty, EdgeKind::Argument, dep);
                                e.arg = Some(a.name.to_string());
                                edges.push(e);
                            }
                        }
                        if !req.is_empty() {
                            g.required_args.insert((from.to_string(), f.name.to_string()), req);
                        }
                    }
                    for i in imps {
                        if g.index.contains_key(i.name.as_str()) {
                            edges.push(Edge {
                                from: from.to_string(),
                                to: i.name.to_string(),
                                kind: EdgeKind::Implements,
                                field: None,
                                arg: None,
                                ty: None,
                                list: false,
                                non_null: false,
                                deprecated: false,
                            });
                            edges.push(Edge {
                                from: i.name.to_string(),
                                to: from.to_string(),
                                kind: EdgeKind::Implementation,
                                field: None,
                                arg: None,
                                ty: None,
                                list: false,
                                non_null: false,
                                deprecated: false,
                            });
                        }
                    }
                }
                ExtendedType::Union(u) => {
                    for m in &u.members {
                        if g.index.contains_key(m.name.as_str()) {
                            edges.push(Edge {
                                from: from.to_string(),
                                to: m.name.to_string(),
                                kind: EdgeKind::Member,
                                field: None,
                                arg: None,
                                ty: None,
                                list: false,
                                non_null: false,
                                deprecated: false,
                            });
                        }
                    }
                }
                ExtendedType::InputObject(io) => {
                    for f in io.fields.values() {
                        if target_ok(&f.ty) {
                            let dep = f.directives.get("deprecated").is_some();
                            edges.push(field_edge(from, &f.name, &f.ty, EdgeKind::InputField, dep));
                        }
                    }
                }
                _ => {}
            }
        }
        g.out = vec![Vec::new(); g.nodes.len()];
        g.inn = vec![Vec::new(); g.nodes.len()];
        for (i, e) in edges.iter().enumerate() {
            if let (Some(&a), Some(&b)) = (g.index.get(&e.from), g.index.get(&e.to)) {
                g.out[a].push(i);
                g.inn[b].push(i);
            }
        }
        g.edges = edges;
        g
    }

    /// Resolve a type name (exact, then case-insensitive).
    pub fn find(&self, name: &str) -> Result<usize> {
        if let Some(&i) = self.index.get(name) {
            return Ok(i);
        }
        if let Some(n) = self.nodes.iter().position(|n| n.name.eq_ignore_ascii_case(name)) {
            return Ok(n);
        }
        let sugg = suggest(name, self.nodes.iter().map(|n| n.name.as_str()));
        bail!(
            "type '{name}' is not in the schema{}",
            if sugg.is_empty() { String::new() } else { format!(" (did you mean {}?)", sugg.join(", ")) }
        )
    }

    pub fn node(&self, i: usize) -> &Node {
        &self.nodes[i]
    }

    pub fn root(&self, kind: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.root == Some(kind))
    }

    /// Edges touching `i` within `depth` hops, filtered by direction and kinds.
    pub fn neighbors(
        &self,
        start: usize,
        depth: usize,
        dir: Direction,
        kinds: &[EdgeKind],
    ) -> Vec<(usize, &Edge)> {
        let mut seen = vec![false; self.nodes.len()];
        let mut out = Vec::new();
        let mut q = VecDeque::from([(start, 0usize)]);
        seen[start] = true;
        let ok = |k: EdgeKind| kinds.is_empty() || kinds.contains(&k);
        while let Some((n, d)) = q.pop_front() {
            if d >= depth {
                continue;
            }
            let mut visit = |eidx: usize, other: &str| {
                let e = &self.edges[eidx];
                if !ok(e.kind) {
                    return;
                }
                out.push((d + 1, e));
                if let Some(&o) = self.index.get(other) {
                    if !seen[o] {
                        seen[o] = true;
                        q.push_back((o, d + 1));
                    }
                }
            };
            if matches!(dir, Direction::Out | Direction::Both) {
                for &e in &self.out[n] {
                    visit(e, &self.edges[e].to);
                }
            }
            if matches!(dir, Direction::In | Direction::Both) {
                for &e in &self.inn[n] {
                    visit(e, &self.edges[e].from);
                }
            }
        }
        out
    }

    fn allowed(&self, e: &Edge, f: &PathFilter) -> bool {
        match e.kind {
            EdgeKind::Field | EdgeKind::Member | EdgeKind::Implementation => {}
            EdgeKind::Argument | EdgeKind::InputField => {
                if !f.via_args {
                    return false;
                }
            }
            EdgeKind::Implements => {
                if !f.via_interfaces {
                    return false;
                }
            }
        }
        !(f.skip_deprecated && e.deprecated || f.avoid.iter().any(|a| a == &e.to || a == &e.from))
    }

    /// Hops from every node to `to` over allowed edges (reverse BFS).
    fn dist_to(&self, to: usize, f: &PathFilter) -> Vec<usize> {
        let mut dist = vec![usize::MAX; self.nodes.len()];
        dist[to] = 0;
        let mut q = VecDeque::from([to]);
        while let Some(n) = q.pop_front() {
            for &ei in &self.inn[n] {
                let e = &self.edges[ei];
                if !self.allowed(e, f) {
                    continue;
                }
                let p = self.index[&e.from];
                if dist[p] == usize::MAX {
                    dist[p] = dist[n] + 1;
                    q.push_back(p);
                }
            }
        }
        dist
    }

    /// Up to `limit` simple paths from `from` to `to`, shortest first, at most `max_depth` hops.
    pub fn paths(
        &self,
        from: usize,
        to: usize,
        f: &PathFilter,
        max_depth: usize,
        limit: usize,
    ) -> Vec<Vec<&Edge>> {
        let dist = self.dist_to(to, f);
        let mut found: Vec<Vec<&Edge>> = Vec::new();
        if dist[from] == usize::MAX || from == to {
            return found;
        }
        let mut budget_steps: usize = 2_000_000;
        for len in dist[from]..=max_depth.max(dist[from]) {
            if len > max_depth {
                break;
            }
            let mut stack: Vec<&Edge> = Vec::new();
            let mut on_path = vec![false; self.nodes.len()];
            on_path[from] = true;
            self.dfs(from, to, len, f, &dist, &mut stack, &mut on_path, &mut found, limit, &mut budget_steps);
            if found.len() >= limit || budget_steps == 0 {
                break;
            }
        }
        found
    }

    #[allow(clippy::too_many_arguments)]
    fn dfs<'a>(
        &'a self,
        n: usize,
        to: usize,
        len: usize,
        f: &PathFilter,
        dist: &[usize],
        stack: &mut Vec<&'a Edge>,
        on_path: &mut [bool],
        found: &mut Vec<Vec<&'a Edge>>,
        limit: usize,
        budget: &mut usize,
    ) {
        if found.len() >= limit || *budget == 0 {
            return;
        }
        *budget -= 1;
        if n == to {
            if stack.len() == len {
                found.push(stack.clone());
            }
            return;
        }
        for &ei in &self.out[n] {
            let e = &self.edges[ei];
            if !self.allowed(e, f) {
                continue;
            }
            let m = self.index[&e.to];
            if on_path[m] || dist[m] == usize::MAX || stack.len() + 1 + dist[m] > len {
                continue;
            }
            // Avoid narrowing straight back (union -> member -> ...) loops are already excluded.
            on_path[m] = true;
            stack.push(e);
            self.dfs(m, to, len, f, dist, stack, on_path, found, limit, budget);
            stack.pop();
            on_path[m] = false;
            if found.len() >= limit {
                return;
            }
        }
    }

    pub fn required_args(&self, ty: &str, field: &str) -> &[(String, String)] {
        self.required_args.get(&(ty.to_string(), field.to_string())).map(Vec::as_slice).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Direction {
    Out,
    In,
    Both,
}

#[derive(Debug, Clone, Default)]
pub struct PathFilter {
    pub via_args: bool,
    pub via_interfaces: bool,
    pub skip_deprecated: bool,
    pub avoid: Vec<String>,
}

/// `Query.user -> User.orders -> Order`
pub fn path_text(path: &[&Edge]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for e in path {
        match e.kind {
            EdgeKind::Field | EdgeKind::InputField => {
                parts.push(format!("{}.{}", e.from, e.field.as_deref().unwrap_or("")))
            }
            EdgeKind::Argument => parts.push(format!(
                "{}.{}({})",
                e.from,
                e.field.as_deref().unwrap_or(""),
                e.arg.as_deref().unwrap_or("")
            )),
            EdgeKind::Member | EdgeKind::Implementation => parts.push(format!("{} ... on {}", e.from, e.to)),
            EdgeKind::Implements => parts.push(format!("{} as {}", e.from, e.to)),
        }
    }
    if let Some(last) = path.last() {
        parts.push(last.to.clone());
    }
    parts.join(" -> ")
}

/// A GraphQL selection skeleton following a path of selection edges, e.g.
/// `query { user(id: $id) { orders { __typename } } }`. `None` if the path uses
/// non-selection edges (arguments, input fields).
pub fn selection(g: &Graph, path: &[&Edge]) -> Option<String> {
    let first = path.first()?;
    if path.iter().any(|e| !e.kind.is_selection()) {
        return None;
    }
    let op = g.index.get(&first.from).and_then(|&i| g.nodes[i].root).unwrap_or("fragment");
    let mut vars: Vec<String> = Vec::new();
    let mut open = String::new();
    let mut depth = 0;
    for e in path {
        if e.kind.is_narrowing() {
            let _ = write!(open, "... on {} {{ ", e.to);
        } else {
            let field = e.field.as_deref().unwrap_or("");
            let req = g.required_args(&e.from, field);
            if req.is_empty() {
                let _ = write!(open, "{field} {{ ");
            } else {
                let args: Vec<String> = req
                    .iter()
                    .map(|(a, t)| {
                        let mut v = a.clone();
                        let mut k = 2;
                        while vars.iter().any(|x| x.starts_with(&format!("${v}:"))) {
                            v = format!("{a}{k}");
                            k += 1;
                        }
                        vars.push(format!("${v}: {t}"));
                        format!("{a}: ${v}")
                    })
                    .collect();
                let _ = write!(open, "{field}({}) {{ ", args.join(", "));
            }
        }
        depth += 1;
    }
    let last = path.last()?;
    let leaf = match g.index.get(&last.to).map(|&i| g.nodes[i].kind) {
        Some(Kind::Object | Kind::Interface) => {
            if g.has_id.get(&last.to).copied().unwrap_or(false) {
                "id"
            } else {
                "__typename"
            }
        }
        Some(Kind::Union) => "__typename",
        _ => "",
    };
    // A leaf target (scalar/enum) is the last field itself: no braces.
    let mut s = open;
    if leaf.is_empty() {
        let cut = s.rfind(" { ").unwrap_or(s.len());
        s.truncate(cut);
        s.push(' ');
        depth -= 1;
    } else {
        s.push_str(leaf);
        s.push(' ');
    }
    for _ in 0..depth {
        s.push_str("} ");
    }
    let header = if op == "fragment" {
        format!("fragment F on {} {{ ", first.from)
    } else if vars.is_empty() {
        format!("{op} {{ ")
    } else {
        format!("{op}({}) {{ ", vars.join(", "))
    };
    Some(format!("{header}{}}}", s))
}

pub fn path_json(g: &Graph, path: &[&Edge]) -> Value {
    json!({
        "length": path.len(),
        "path": path_text(path),
        "steps": path.iter().map(|e| serde_json::to_value(e).unwrap_or(Value::Null)).collect::<Vec<_>>(),
        "selection": selection(g, path),
    })
}

/// Close names by edit distance (for "did you mean").
pub fn suggest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Vec<String> {
    let lname = name.to_ascii_lowercase();
    let mut scored: Vec<(usize, &str)> = candidates
        .map(|c| (levenshtein(&lname, &c.to_ascii_lowercase()), c))
        .filter(|(d, c)| *d <= (name.len() / 3).max(2) || c.to_ascii_lowercase().contains(&lname))
        .collect();
    scored.sort();
    scored.into_iter().take(3).map(|(_, c)| c.to_string()).collect()
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// One resolved step of a field path.
#[derive(Debug, Serialize)]
pub struct Step {
    pub on: String,
    pub segment: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(rename = "type")]
    pub ty: String,
    pub target: String,
    pub target_kind: Kind,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required_args: Vec<String>,
}

/// Check a dotted field path such as `User.orders.items.product` or
/// `Query.search<Product>.price` (or `search<Product>.price`, starting at `Query`).
pub fn check_path(s: &Schema, path: &str) -> std::result::Result<Vec<Step>, (Vec<Step>, String)> {
    let mut segs: Vec<String> = Vec::new();
    for raw in path.split('.') {
        // `field<Type>` splits into `field` and `<Type>`
        let raw = raw.trim();
        if let Some(i) = raw.find('<') {
            if i > 0 {
                segs.push(raw[..i].to_string());
            }
            segs.push(raw[i..].to_string());
        } else {
            segs.push(raw.to_string());
        }
    }
    let mut steps: Vec<Step> = Vec::new();
    if segs.is_empty() || segs[0].is_empty() {
        return Err((steps, "empty path".into()));
    }
    let mut cur: String = if s.types.contains_key(segs[0].as_str()) {
        segs.remove(0)
    } else if let Some(q) = s.root_operation(OperationType::Query) {
        q.to_string()
    } else {
        return Err((steps, format!("'{}' is not a type", segs[0])));
    };
    for seg in segs {
        let Some(t) = s.types.get(cur.as_str()) else {
            return Err((steps, format!("type '{cur}' is not in the schema")));
        };
        if let Some(inner) = seg.strip_prefix('<').and_then(|x| x.strip_suffix('>')) {
            let inner = inner.trim().trim_start_matches("...").trim().trim_start_matches("on ").trim();
            if inner == cur || s.is_subtype(&cur, inner) {
                let target = s.types.get(inner).map(Kind::of).unwrap_or(Kind::Object);
                steps.push(Step {
                    on: cur.clone(),
                    segment: format!("... on {inner}"),
                    field: None,
                    ty: inner.to_string(),
                    target: inner.to_string(),
                    target_kind: target,
                    required_args: vec![],
                });
                cur = inner.to_string();
                continue;
            }
            return Err((
                steps,
                format!("'{inner}' is not a possible type of '{cur}' (cannot use ... on {inner})"),
            ));
        }
        let fields = match t {
            ExtendedType::Object(o) => &o.fields,
            ExtendedType::Interface(o) => &o.fields,
            ExtendedType::Union(u) => {
                let members: Vec<&str> = u.members.iter().map(|m| m.name.as_str()).collect();
                return Err((
                    steps,
                    format!(
                        "'{cur}' is a union: narrow it first, e.g. {cur}<{}>.{seg} (members: {})",
                        members.first().copied().unwrap_or("Type"),
                        members.join(", ")
                    ),
                ));
            }
            _ => {
                return Err((steps, format!("'{cur}' is a {} and has no fields", Kind::of(t).as_str())));
            }
        };
        let Some(f) = fields.get(seg.as_str()) else {
            let sugg = suggest(&seg, fields.keys().map(|k| k.as_str()));
            return Err((
                steps,
                format!(
                    "type '{cur}' has no field '{seg}'{}",
                    if sugg.is_empty() {
                        String::new()
                    } else {
                        format!(" (did you mean {}?)", sugg.join(", "))
                    }
                ),
            ));
        };
        let target = f.ty.inner_named_type().to_string();
        let tk = s.types.get(target.as_str()).map(Kind::of).unwrap_or(Kind::Scalar);
        steps.push(Step {
            on: cur.clone(),
            segment: seg.clone(),
            field: Some(seg.clone()),
            ty: f.ty.to_string(),
            target: target.clone(),
            target_kind: tk,
            required_args: f
                .arguments
                .iter()
                .filter(|a| a.ty.is_non_null() && a.default_value.is_none())
                .map(|a| format!("{}: {}", a.name, a.ty))
                .collect(),
        });
        cur = target;
    }
    Ok(steps)
}

pub fn to_dot(g: &Graph, edges: &[&Edge]) -> String {
    let mut s =
        String::from("digraph schema {\n  rankdir=LR;\n  node [shape=box, fontname=\"Helvetica\"];\n");
    for n in &g.nodes {
        let shape = match n.kind {
            Kind::Object => "box",
            Kind::Interface => "box, style=dashed",
            Kind::Union => "hexagon",
            Kind::Enum => "folder",
            Kind::Input => "box, style=rounded",
            _ => "ellipse",
        };
        let _ = writeln!(s, "  \"{}\" [shape={shape}];", n.name);
    }
    for e in edges {
        let style = match e.kind {
            EdgeKind::Field => "",
            EdgeKind::Member | EdgeKind::Implementation => ", style=dashed",
            _ => ", style=dotted",
        };
        let _ = writeln!(
            s,
            "  \"{}\" -> \"{}\" [label=\"{}{}\"{style}];",
            e.from,
            e.to,
            e.label().replace('"', "'"),
            if e.list { " []" } else { "" }
        );
    }
    s.push_str("}\n");
    s
}

pub fn to_mermaid(g: &Graph, edges: &[&Edge]) -> String {
    let mut s = String::from("flowchart LR\n");
    for n in &g.nodes {
        let shape = match n.kind {
            Kind::Union => format!("{{{{{}}}}}", n.name),
            Kind::Enum | Kind::Scalar => format!("([{}])", n.name),
            Kind::Interface => format!("[/{}/]", n.name),
            _ => format!("[{}]", n.name),
        };
        let _ = writeln!(s, "  {}{}", n.name, shape);
    }
    for e in edges {
        let arrow = if e.kind.is_narrowing() || e.kind == EdgeKind::Implements { "-.->" } else { "-->" };
        let _ = writeln!(s, "  {} {arrow}|{}| {}", e.from, e.label().replace('|', "/"), e.to);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDL: &str = r#"
type Query { user(id: ID!): User  search(term: String!): [SearchResult!]!  node(id: ID!): Node }
interface Node { id: ID! }
type User implements Node { id: ID! orders(first: Int): [Order!]! friends: [User!]! }
type Order implements Node { id: ID! items: [Item!]! status: Status }
type Item { product: Product! qty: Int! }
type Product implements Node { id: ID! name: String! reviews: [Review!]! }
type Review { rating: Int! author: User }
union SearchResult = User | Product
enum Status { OPEN CLOSED }
"#;

    fn g() -> (Schema, Graph) {
        let s = Schema::parse_and_validate(SDL, "x").unwrap().into_inner();
        let g = Graph::build(&s, BuildOpts::default());
        (s, g)
    }

    #[test]
    fn shortest_and_all_paths() {
        let (_, g) = g();
        let q = g.find("Query").unwrap();
        let p = g.find("product").unwrap();
        let paths = g.paths(q, p, &PathFilter::default(), 6, 10);
        assert!(!paths.is_empty());
        let first = path_text(&paths[0]);
        assert_eq!(paths[0].len(), 2, "{first}");
        let texts: Vec<String> = paths.iter().map(|p| path_text(p)).collect();
        assert!(
            texts.contains(&"Query.search -> SearchResult ... on Product -> Product".to_string()),
            "{texts:?}"
        );
        assert!(texts.contains(&"Query.node -> Node ... on Product -> Product".to_string()));
        assert!(
            texts.iter().any(|t| t == "Query.user -> User.orders -> Order.items -> Item.product -> Product")
        );
        // shortest first
        assert!(paths.windows(2).all(|w| w[0].len() <= w[1].len()));
        let sel = selection(&g, &paths[0]).unwrap();
        assert!(sel.starts_with("query("), "{sel}");
        let long = paths.iter().find(|p| p.len() == 4).unwrap();
        assert_eq!(
            selection(&g, long).unwrap(),
            "query($id: ID!) { user(id: $id) { orders { items { product { id } } } } }"
        );
    }

    #[test]
    fn leaf_selection_and_limits() {
        let (_, g) = g();
        let q = g.find("Query").unwrap();
        let st = g.find("Status").unwrap();
        let paths = g.paths(q, st, &PathFilter::default(), 5, 1);
        assert_eq!(paths.len(), 1);
        let sel = selection(&g, &paths[0]).unwrap();
        assert!(sel.ends_with("status } }") || sel.contains("status }"), "{sel}");
        let none = g.paths(g.find("Status").unwrap(), q, &PathFilter::default(), 5, 5);
        assert!(none.is_empty());
    }

    #[test]
    fn neighbors_and_find() {
        let (_, g) = g();
        let u = g.find("User").unwrap();
        let out = g.neighbors(u, 1, Direction::Out, &[EdgeKind::Field]);
        let labels: Vec<String> = out.iter().map(|(_, e)| e.describe()).collect();
        assert!(labels.contains(&"User.orders: [Order!]!".to_string()));
        let inn = g.neighbors(u, 1, Direction::In, &[]);
        assert!(inn.iter().any(|(_, e)| e.kind == EdgeKind::Member));
        let err = g.find("Usr").unwrap_err().to_string();
        assert!(err.contains("did you mean User"), "{err}");
    }

    #[test]
    fn field_path_checks() {
        let (s, _) = g();
        let ok = check_path(&s, "User.orders.items.product.name").unwrap();
        assert_eq!(ok.last().unwrap().target, "String");
        let ok2 = check_path(&s, "search<Product>.reviews.author").unwrap();
        assert_eq!(ok2[0].on, "Query");
        assert_eq!(ok2[0].required_args, vec!["term: String!"]);
        assert_eq!(ok2.last().unwrap().target, "User");
        let (_, e) = check_path(&s, "User.order").unwrap_err();
        assert!(e.contains("did you mean orders"), "{e}");
        let (_, e) = check_path(&s, "Query.search.name").unwrap_err();
        assert!(e.contains("is a union"), "{e}");
        let (_, e) = check_path(&s, "Query.node<Review>").unwrap_err();
        assert!(e.contains("not a possible type"), "{e}");
    }

    #[test]
    fn exports() {
        let (_, g) = g();
        let edges: Vec<&Edge> = g.edges.iter().collect();
        assert!(to_dot(&g, &edges).contains("\"User\" -> \"Order\" [label=\"orders []\"]"));
        assert!(to_mermaid(&g, &edges).contains("User -->|orders| Order"));
    }
}
