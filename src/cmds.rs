//! Larger subcommands: schema, graph, query, viz, meta, auth.

use crate::app::App;
use crate::cli::{AuthCmd, ExportFormat, GraphCmd, MetaCmd, SchemaCmd, ShapeArgs};
use crate::format::{OutputFormat, emit};
use crate::graph::{self, BuildOpts, EdgeKind, Graph, PathFilter};
use crate::shape::{self, Kind};
use crate::{cache, config, creds, explore, meta, minify, oauth, ops, source, viz};
use crate::{read_input, write_or_print};
use anyhow::{Context, Result, bail};
use apollo_compiler::ast::OperationType;
use serde_json::{Value, json};
use std::io::Read;
use std::path::PathBuf;

fn kind_counts(s: &apollo_compiler::Schema) -> Value {
    let mut m = serde_json::Map::new();
    for (_, t) in explore::user_types(s) {
        let k = Kind::of(t).as_str();
        let n = m.get(k).and_then(Value::as_u64).unwrap_or(0);
        m.insert(k.into(), json!(n + 1));
    }
    Value::Object(m)
}

fn roots_json(s: &apollo_compiler::Schema) -> Value {
    let mut m = serde_json::Map::new();
    for (op, n) in shape::root_names(s) {
        let k = match op {
            OperationType::Query => "query",
            OperationType::Mutation => "mutation",
            OperationType::Subscription => "subscription",
        };
        m.insert(k.into(), json!(n.as_str()));
    }
    Value::Object(m)
}

pub async fn schema(app: &App, c: SchemaCmd, fmt: OutputFormat, jq: Option<&str>) -> Result<u8> {
    match c {
        SchemaCmd::Fetch => {
            let conn = app.conn()?;
            let mut lo = app.load_opts(&conn);
            lo.refresh = true;
            let l = source::load(&conn, &lo).await?;
            let v = json!({
                "endpoint": conn.target.label(),
                "origin": l.origin.to_value(),
                "types": explore::user_types(&l.schema).count(),
                "kinds": kind_counts(&l.schema),
                "roots": roots_json(&l.schema),
                "sdl_bytes": l.sdl.len(),
                "problems": l.problems.len(),
            });
            emit(fmt, jq, &v, || {
                format!(
                    "{}: {} types (from {}), {} bytes of SDL{}\n",
                    v["endpoint"].as_str().unwrap_or(""),
                    v["types"],
                    v["origin"]["source"].as_str().unwrap_or(""),
                    v["sdl_bytes"],
                    if l.problems.is_empty() {
                        String::new()
                    } else {
                        format!(", {} validation problem(s) (see `schema validate`)", l.problems.len())
                    }
                )
            })?;
            Ok(0)
        }
        SchemaCmd::Show { minify: m, no_legend, around, depth, out, shape: sa } => {
            let (_, l) = app.schema().await?;
            let mut sh = sa.shape()?;
            sh.around = around;
            sh.depth = depth;
            let s = shape::apply(&l.schema, &sh)?;
            let text = if m {
                minify::minify_schema(&s, !sa.no_descriptions, !no_legend)
            } else if sh.is_noop() {
                l.sdl.clone()
            } else {
                s.to_string()
            };
            if out.is_some() || (fmt == OutputFormat::Text && jq.is_none()) {
                write_or_print(out.as_ref(), &text)?;
            } else {
                let v = json!({
                    "format": if m { "minified" } else { "sdl" },
                    "types": explore::user_types(&s).count(),
                    "schema": text,
                });
                emit(fmt, jq, &v, || text.clone())?;
            }
            Ok(0)
        }
        SchemaCmd::Validate { file } => {
            let (problems, label) = match file {
                Some(p) => {
                    let text = std::fs::read_to_string(&p)
                        .with_context(|| format!("cannot read {}", p.display()))?;
                    let label = p.display().to_string();
                    match source::parse(&text, &label) {
                        Ok((_, _, _, problems)) => (problems, label),
                        Err(e) => (vec![json!({"message": format!("{e:#}")})], label),
                    }
                }
                None => {
                    let (conn, l) = app.schema().await?;
                    (l.problems, conn.target.label())
                }
            };
            let v = json!({"schema": label, "valid": problems.is_empty(), "errors": problems});
            emit(fmt, jq, &v, || {
                let mut o = format!("{}: {}\n", label, if problems.is_empty() { "valid" } else { "invalid" });
                for p in &problems {
                    let loc = p["locations"]
                        .get(0)
                        .map(|l| format!("{}:{}: ", l["line"], l["column"]))
                        .unwrap_or_default();
                    o.push_str(&format!("  {loc}{}\n", p["message"].as_str().unwrap_or("")));
                }
                o
            })?;
            Ok(u8::from(!problems.is_empty()))
        }
        SchemaCmd::Stats => {
            let (conn, l) = app.schema().await?;
            let min = minify::minify_schema(&l.schema, true, false);
            let min_nodesc = minify::minify_schema(&l.schema, false, false);
            let fields: usize = explore::user_types(&l.schema)
                .map(|(_, t)| match t {
                    apollo_compiler::schema::ExtendedType::Object(o) => o.fields.len(),
                    apollo_compiler::schema::ExtendedType::Interface(o) => o.fields.len(),
                    apollo_compiler::schema::ExtendedType::InputObject(o) => o.fields.len(),
                    _ => 0,
                })
                .sum();
            let v = json!({
                "endpoint": conn.target.label(),
                "origin": l.origin.to_value(),
                "types": explore::user_types(&l.schema).count(),
                "fields": fields,
                "kinds": kind_counts(&l.schema),
                "roots": roots_json(&l.schema),
                "bytes": {"sdl": l.sdl.len(), "minified": min.len(), "minified_no_descriptions": min_nodesc.len()},
                "problems": l.problems.len(),
            });
            emit(fmt, jq, &v, || {
                let kinds: Vec<String> = v["kinds"]
                    .as_object()
                    .map(|m| m.iter().map(|(k, n)| format!("{k}={n}")).collect())
                    .unwrap_or_default();
                let roots: Vec<String> = v["roots"]
                    .as_object()
                    .map(|m| m.iter().map(|(k, n)| format!("{k}={}", n.as_str().unwrap_or(""))).collect())
                    .unwrap_or_default();
                format!(
                    "{}: {} types, {} fields\n  roots: {}\n  kinds: {}\n  size: SDL {} B, minified {} B, minified without descriptions {} B\n",
                    v["endpoint"].as_str().unwrap_or(""),
                    v["types"],
                    fields,
                    roots.join(", "),
                    kinds.join(", "),
                    l.sdl.len(),
                    min.len(),
                    min_nodesc.len()
                )
            })?;
            Ok(0)
        }
    }
}

fn kind_name(k: EdgeKind) -> String {
    serde_json::to_value(k).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

pub async fn graph(app: &App, c: GraphCmd, fmt: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let (_, l) = app.schema().await?;
    match c {
        GraphCmd::Neighbors { name, depth, direction, edges } => {
            let g = Graph::build(&l.schema, BuildOpts::default());
            let i = g.find(&name)?;
            let ns = g.neighbors(i, depth.max(1), direction, &edges);
            let rows: Vec<Value> = ns
                .iter()
                .map(|(d, e)| {
                    let mut v = serde_json::to_value(e).unwrap_or(Value::Null);
                    v["hop"] = json!(d);
                    v
                })
                .collect();
            emit(fmt, jq, &json!(rows), || {
                if ns.is_empty() {
                    return "(no edges)\n".into();
                }
                ns.iter()
                    .map(|(d, e)| {
                        format!(
                            "{}{}  [{}]\n",
                            "  ".repeat(d.saturating_sub(1)),
                            e.describe(),
                            kind_name(e.kind)
                        )
                    })
                    .collect()
            })?;
            Ok(0)
        }
        GraphCmd::Path {
            from,
            to,
            all,
            limit,
            max_depth,
            via_args,
            via_interfaces,
            skip_deprecated,
            avoid,
        } => {
            let g = Graph::build(&l.schema, BuildOpts::default());
            let a = g.find(&from)?;
            let b = g.find(&to)?;
            let f = PathFilter { via_args, via_interfaces, skip_deprecated, avoid };
            let paths = g.paths(
                a,
                b,
                &f,
                max_depth,
                match (all, limit) {
                    (_, Some(k)) => k.max(1),
                    (true, None) => 10,
                    (false, None) => 1,
                },
            );
            let rows: Vec<Value> = paths.iter().map(|p| graph::path_json(&g, p)).collect();
            let v = json!({"from": g.node(a).name, "to": g.node(b).name, "found": !rows.is_empty(), "paths": rows});
            emit(fmt, jq, &v, || {
                if paths.is_empty() {
                    return format!(
                        "no path from {} to {} within {max_depth} hops{}\n",
                        g.node(a).name,
                        g.node(b).name,
                        if via_args { "" } else { " (input types are only reachable with --via-args)" }
                    );
                }
                let mut o = String::new();
                for p in &paths {
                    o.push_str(&format!("{}  ({} hops)\n", graph::path_text(p), p.len()));
                    if let Some(sel) = graph::selection(&g, p) {
                        o.push_str(&format!("  {sel}\n"));
                    }
                }
                o
            })?;
            Ok(u8::from(paths.is_empty()))
        }
        GraphCmd::Relation { a, b } => {
            let g = Graph::build(&l.schema, BuildOpts::default());
            let ia = g.find(&a)?;
            let ib = g.find(&b)?;
            let (na, nb) = (g.node(ia).name.clone(), g.node(ib).name.clone());
            let direct = |x: &str, y: &str| -> Vec<Value> {
                g.edges
                    .iter()
                    .filter(|e| e.from == x && e.to == y)
                    .map(|e| json!({"kind": e.kind, "edge": e.describe()}))
                    .collect()
            };
            let f = PathFilter::default();
            let ab = g.paths(ia, ib, &f, 8, 1);
            let ba = g.paths(ib, ia, &f, 8, 1);
            let v = json!({
                "a": na, "b": nb,
                "direct_a_to_b": direct(&na, &nb),
                "direct_b_to_a": direct(&nb, &na),
                "shortest_a_to_b": ab.first().map(|p| graph::path_json(&g, p)),
                "shortest_b_to_a": ba.first().map(|p| graph::path_json(&g, p)),
                "related": !ab.is_empty() || !ba.is_empty(),
            });
            emit(fmt, jq, &v, || {
                let mut o = String::new();
                for (k, label) in
                    [("direct_a_to_b", format!("{na} -> {nb}")), ("direct_b_to_a", format!("{nb} -> {na}"))]
                {
                    let arr = v[k].as_array().cloned().unwrap_or_default();
                    if arr.is_empty() {
                        o.push_str(&format!("{label}: no direct edge\n"));
                    }
                    for e in arr {
                        o.push_str(&format!("{label}: {}\n", e["edge"].as_str().unwrap_or("")));
                    }
                }
                for (k, label) in [
                    ("shortest_a_to_b", format!("path {na} -> {nb}")),
                    ("shortest_b_to_a", format!("path {nb} -> {na}")),
                ] {
                    o.push_str(&format!("{label}: {}\n", v[k]["path"].as_str().unwrap_or("none")));
                }
                o
            })?;
            Ok(u8::from(v["related"] != true))
        }
        GraphCmd::Check { path } => {
            let (ok, steps, err) = match graph::check_path(&l.schema, &path) {
                Ok(s) => (true, s, None),
                Err((s, e)) => (false, s, Some(e)),
            };
            let v = json!({"path": path, "valid": ok, "type": steps.last().map(|s| s.ty.clone()), "steps": steps, "error": err});
            emit(fmt, jq, &v, || {
                let mut o = String::new();
                for s in &steps {
                    let sep = if s.segment.starts_with("...") { " " } else { "." };
                    o.push_str(&format!(
                        "{}{sep}{}: {}{}\n",
                        s.on,
                        s.segment,
                        s.ty,
                        if s.required_args.is_empty() {
                            String::new()
                        } else {
                            format!("  (requires {})", s.required_args.join(", "))
                        }
                    ));
                }
                match &err {
                    None => o.push_str(&format!(
                        "valid -> {}\n",
                        steps.last().map(|s| s.ty.as_str()).unwrap_or("")
                    )),
                    Some(e) => o.push_str(&format!("invalid: {e}\n")),
                }
                o
            })?;
            Ok(u8::from(!ok))
        }
        GraphCmd::Export { format: ef, with_args, out, shape: sa } => {
            let s = shape::apply(&l.schema, &sa.shape()?)?;
            let g = Graph::build(&s, BuildOpts::default());
            let edges: Vec<&graph::Edge> = g
                .edges
                .iter()
                .filter(|e| {
                    with_args
                        || !matches!(e.kind, EdgeKind::Argument | EdgeKind::InputField | EdgeKind::Implements)
                })
                .collect();
            let text = match ef {
                ExportFormat::Dot => graph::to_dot(&g, &edges),
                ExportFormat::Mermaid => graph::to_mermaid(&g, &edges),
                ExportFormat::Json => {
                    let v = json!({"nodes": g.nodes, "edges": edges});
                    if out.is_none() {
                        emit(fmt, jq, &v, || serde_json::to_string_pretty(&v).unwrap_or_default())?;
                        return Ok(0);
                    }
                    serde_json::to_string_pretty(&v)?
                }
            };
            write_or_print(out.as_ref(), &text)?;
            Ok(0)
        }
    }
}

pub struct QueryArgs {
    pub file: Option<PathBuf>,
    pub query: Option<String>,
    pub vars: Vec<String>,
    pub variables: Option<String>,
    pub operation: Option<String>,
    pub allow_mutations: bool,
    pub no_validate: bool,
    pub data_only: bool,
}

pub async fn query(app: &App, a: QueryArgs, fmt: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let (src, path) = read_input(a.file.as_ref(), a.query.as_deref(), "operation")?;
    let picked = ops::pick(&src, a.operation.as_deref())?;
    let conn = app.conn()?;
    match picked.kind {
        OperationType::Mutation if !(a.allow_mutations || conn.target.allow_mutations) => bail!(
            "refusing to run a mutation: pass --allow-mutations (or set allow_mutations = true for the endpoint)"
        ),
        OperationType::Subscription => {
            bail!("subscriptions are not supported (gqlcli sends plain HTTP POST requests)")
        }
        _ => {}
    }
    if !a.no_validate {
        let l = source::load(&conn, &app.load_opts(&conn))
            .await
            .context("could not load the schema to validate the operation (use --no-validate to skip)")?;
        let v = ops::validate(&l.valid(), &src, &path);
        if v["valid"] != true {
            eprint!("{}", ops::render_validation(&v));
            bail!("the operation is not valid against the schema (use --no-validate to send it anyway)");
        }
    }
    let base = match a.variables.as_deref() {
        None => None,
        Some("-") => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Some(serde_json::from_str(&s).context("--variables from stdin: invalid JSON")?)
        }
        Some(x) if x.starts_with('@') => Some(
            serde_json::from_str(
                &std::fs::read_to_string(&x[1..]).with_context(|| format!("cannot read {}", &x[1..]))?,
            )
            .context("--variables file: invalid JSON")?,
        ),
        Some(x) => Some(serde_json::from_str(x).context("--variables: invalid JSON")?),
    };
    let vars = ops::coerce_vars(&a.vars, &picked.variables, base)?;
    let resp = conn.query(&src, vars.as_ref(), a.operation.as_deref()).await?;
    let has_errors = resp.get("errors").and_then(Value::as_array).is_some_and(|e| !e.is_empty());
    let shown = if a.data_only {
        if has_errors {
            eprintln!("errors: {}", resp["errors"]);
        }
        resp.get("data").cloned().unwrap_or(Value::Null)
    } else {
        resp
    };
    emit(fmt, jq, &shown, || serde_json::to_string_pretty(&shown).unwrap_or_default())?;
    Ok(u8::from(has_errors))
}

#[allow(clippy::too_many_arguments)]
pub async fn viz(
    app: &App,
    out: Option<PathBuf>,
    title: Option<String>,
    focus: Option<String>,
    highlight: Option<String>,
    sa: &ShapeArgs,
    fmt: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    let (conn, l) = app.schema().await?;
    let s = shape::apply(&l.schema, &sa.shape()?)?;
    let label = conn.target.label();
    // A file path is noisy as a title; keep only its file name.
    let short = if label.contains("://") {
        label.clone()
    } else {
        std::path::Path::new(&label)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or(label.clone())
    };
    let title = title.unwrap_or_else(|| format!("{short} — GraphQL schema"));
    let html = viz::render(&s, &title, focus.as_deref(), highlight.as_deref());
    let out = out.unwrap_or_else(|| {
        let stem: String = conn
            .target
            .name
            .clone()
            .unwrap_or_else(|| "schema".into())
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        PathBuf::from(format!("{stem}-schema.html"))
    });
    std::fs::write(&out, &html).with_context(|| format!("cannot write {}", out.display()))?;
    let n = explore::user_types(&s).count();
    let v = json!({"file": out.display().to_string(), "bytes": html.len(), "types": n});
    emit(fmt, jq, &v, || {
        format!("wrote {} ({} types, {} bytes); open it in a browser\n", out.display(), n, html.len())
    })?;
    Ok(0)
}

pub async fn meta(app: &App, c: MetaCmd, fmt: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let (target, _) = app.target(config::ResolveMode::Probe)?;
    match c {
        MetaCmd::List => {
            let rows: Vec<Value> = target
                .metadata
                .iter()
                .map(|(n, m)| {
                    json!({"name": n, "description": m.description, "method": m.method.clone().unwrap_or_else(|| "GET".into()), "url": m.url})
                })
                .collect();
            emit(fmt, jq, &json!(rows), || {
                if rows.is_empty() {
                    return format!(
                        "no metadata sources for {} (add [endpoints.NAME.metadata.SOURCE] to the config)\n",
                        target.label()
                    );
                }
                rows.iter()
                    .map(|r| {
                        format!(
                            "{}  {}\n",
                            r["name"].as_str().unwrap_or(""),
                            r["description"].as_str().unwrap_or(r["url"].as_str().unwrap_or(""))
                        )
                    })
                    .collect()
            })?;
            Ok(0)
        }
        MetaCmd::Search { source, query, limit } => {
            if target.metadata.is_empty() {
                bail!(
                    "no metadata sources for {} (add [endpoints.NAME.metadata.SOURCE] to the config)",
                    target.label()
                );
            }
            for s in &source {
                if !target.metadata.contains_key(s) {
                    bail!(
                        "no metadata source '{s}' for {} (available: {})",
                        target.label(),
                        target.metadata.keys().cloned().collect::<Vec<_>>().join(", ")
                    );
                }
            }
            let names: Vec<String> =
                if source.is_empty() { target.metadata.keys().cloned().collect() } else { source };
            // Source headers: literals or store-then-env sources (same store key as the endpoint).
            let store = creds::Store::load(&app.credentials_path()?)?;
            let empty = creds::StaticCreds::default();
            let sc = target.store_key().and_then(|k| store.static_for(&k, &target.profile)).unwrap_or(&empty);
            let lookup = config::store_header_lookup(sc);
            let none = |_: &str| None;
            let env = |k: &str| std::env::var(k).ok();
            let mut endpoint_auth: Option<Vec<(String, String)>> = None;
            let mut outs = Vec::new();
            for name in &names {
                let entry = &target.metadata[name];
                let (mut headers, _) = config::resolve_map(
                    &entry.headers,
                    config::PairKind::Header,
                    &target.label(),
                    &target.profile,
                    &config::Lookups { store_header: &lookup, store_env: &none, env: &env },
                    config::ResolveMode::Strict,
                )?;
                if entry.use_endpoint_auth {
                    if endpoint_auth.is_none() {
                        endpoint_auth = Some(endpoint_auth_headers(app).await?);
                    }
                    headers = config::merge_pairs(endpoint_auth.clone().unwrap_or_default(), headers, true);
                }
                outs.push(meta::search(name, entry, &headers, &query, limit, app.timeout(&target)).await?);
            }
            let v = if outs.len() == 1 { outs.remove(0) } else { Value::Array(outs) };
            emit(fmt, jq, &v, || {
                let list = match &v {
                    Value::Array(a) => a.clone(),
                    one => vec![one.clone()],
                };
                let mut o = String::new();
                for r in &list {
                    if list.len() > 1 {
                        o.push_str(&format!("== {}\n", r["source"].as_str().unwrap_or("")));
                    }
                    match r["results"].as_array() {
                        Some(a) if a.is_empty() => o.push_str("(no results)\n"),
                        Some(a) => {
                            for x in a {
                                o.push_str(&match x {
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                });
                                o.push('\n');
                            }
                        }
                        None => {
                            o.push_str(&serde_json::to_string_pretty(&r["results"]).unwrap_or_default());
                            o.push('\n');
                        }
                    }
                    if r["truncated"] == true {
                        o.push_str(&format!("(first {limit} results; raise --limit for more)\n"));
                    }
                }
                o
            })?;
            Ok(0)
        }
    }
}

/// The endpoint's own auth headers (configured/stored headers, else a stored OAuth token).
async fn endpoint_auth_headers(app: &App) -> Result<Vec<(String, String)>> {
    let (full, _) = app.target(config::ResolveMode::Strict)?;
    let mut h = full.headers.clone();
    if !config::has_authorization(&h) {
        if let Some(url) = &full.url {
            let ctx = oauth::Ctx {
                server_url: url.clone(),
                profile: full.profile.clone(),
                oauth: full.oauth.clone(),
                store_path: app.credentials_path()?,
                device: false,
            };
            if let Some(tok) = oauth::token_for(&ctx, false).await? {
                h.push(("Authorization".into(), format!("Bearer {tok}")));
            }
        }
    }
    Ok(h)
}

pub async fn auth(app: &App, c: AuthCmd, fmt: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let store_path = app.credentials_path()?;
    match c {
        AuthCmd::Login { device, scopes } => {
            let (t, _) = app.target(config::ResolveMode::Probe)?;
            let Some(url) = t.url.clone() else { bail!("the selected endpoint has no url") };
            if config::has_authorization(&t.headers) {
                eprintln!(
                    "warning: an Authorization header is set for this endpoint (--header, config, or `creds set-bearer`) and overrides the OAuth token"
                );
            }
            let mut ctx = oauth::Ctx {
                server_url: url,
                profile: t.profile.clone(),
                oauth: t.oauth.clone(),
                store_path,
                device,
            };
            if !scopes.is_empty() {
                let granted = oauth::granted_scope(&ctx).unwrap_or_default();
                let configured = ctx.oauth.scopes.join(" ");
                let extra = scopes.join(" ");
                ctx.oauth.scopes =
                    oauth::union_scopes([configured.as_str(), granted.as_str(), extra.as_str()]);
            }
            oauth::login(&ctx, None).await?;
            Ok(0)
        }
        AuthCmd::Status => {
            let store = creds::Store::load(&store_path)?;
            let now = cache::now();
            let mut rows: Vec<Value> = if app.has_target() {
                let (t, sources) = app.target(config::ResolveMode::Probe)?;
                let mut v = match &t.url {
                    Some(u) => oauth::status_value(&store, &t.profile, u, now),
                    None => json!({"server": t.label(), "profile": t.profile, "authenticated": false}),
                };
                if let Some(k) = t.store_key() {
                    let names: Vec<String> = store
                        .static_for(&k, &t.profile)
                        .map(|c| c.headers.values().map(|v| v.name.clone()).collect())
                        .unwrap_or_default();
                    if !names.is_empty() {
                        v["stored_headers"] = json!(names);
                    }
                }
                if !sources.is_empty() {
                    v["credential_sources"] = json!(sources.iter().map(|s| s.to_value()).collect::<Vec<_>>());
                }
                vec![v]
            } else {
                store.iter_entries().map(|(p, u, _)| oauth::status_value(&store, p, u, now)).collect()
            };
            if let Some(p) = app.explicit_profile()? {
                rows.retain(|v| v["profile"].as_str() == Some(p.as_str()));
            }
            emit(fmt, jq, &json!(rows), || {
                if rows.is_empty() {
                    return "no stored sign-ins\n".into();
                }
                rows.iter()
                    .map(|v| {
                        let mut s = oauth::render_status(v);
                        if let Some(h) = v["stored_headers"].as_array() {
                            s.push_str(&format!(
                                "  stored headers: {}\n",
                                h.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
                            ));
                        }
                        for src in v["credential_sources"].as_array().into_iter().flatten() {
                            s.push_str(&format!(
                                "  {} {}: {}{}\n",
                                src["type"].as_str().unwrap_or(""),
                                src["name"].as_str().unwrap_or(""),
                                src["source"].as_str().unwrap_or(""),
                                src["env"].as_str().map(|e| format!(" (${e})")).unwrap_or_default()
                            ));
                        }
                        s
                    })
                    .collect()
            })?;
            Ok(0)
        }
        AuthCmd::Logout { all } => {
            let mut store = creds::Store::load(&store_path)?;
            let prof = app.explicit_profile()?;
            let (keys, oauth_cfg): (Vec<(String, String)>, config::OAuthEntry) = if all {
                (
                    store
                        .iter_entries()
                        .filter(|(p, _, _)| prof.as_deref().is_none_or(|w| *p == w))
                        .map(|(p, u, _)| (p.to_string(), u.to_string()))
                        .collect(),
                    config::OAuthEntry::default(),
                )
            } else {
                let (t, _) = app.target(config::ResolveMode::Probe)?;
                let Some(url) = t.url.clone() else { bail!("the selected endpoint has no url") };
                (vec![(t.profile.clone(), url)], t.oauth.clone())
            };
            let mut removed = 0;
            for (p, u) in &keys {
                if let Some(rec) = store.get_for(p, u).cloned() {
                    match oauth::revoke(&rec, &oauth_cfg).await {
                        Ok(Some(ep)) => eprintln!("Revoked the tokens at {ep}."),
                        Ok(None) => {}
                        Err(e) => eprintln!("warning: {e:#}; the tokens are forgotten locally anyway"),
                    }
                }
                if store.remove_for(p, u).is_some() {
                    removed += 1;
                }
            }
            if removed > 0 {
                store.save()?;
            }
            emit(fmt, jq, &json!({"logged_out": removed}), || {
                if removed > 0 {
                    format!("logged out of {removed} sign-in(s)\n")
                } else {
                    "nothing stored for the selection\n".into()
                }
            })?;
            Ok(0)
        }
    }
}
