//! gqlcli: explore GraphQL endpoints from the command line. Built for agents: compact,
//! deterministic output (text, JSON, TOON, jq), schema slicing, a type graph with paths,
//! validation, and a Voyager-style HTML visualization.
// Small text renderers build strings with map(format!).collect(); readability wins here.
#![allow(clippy::format_collect)]

mod app;
mod cache;
mod cli;
mod client;
mod cmds;
mod config;
mod credcmd;
mod creds;
mod doctor;
mod explore;
mod format;
mod graph;
mod introspect;
mod meta;
mod minify;
mod oauth;
mod ops;
mod shape;
mod source;
mod tls;
mod viz;

use anyhow::{Context, Result, bail};
use app::App;
use clap::Parser;
use cli::{CacheCmd, Cli, Cmd, EnumCmd};
use format::emit;
use graph::{BuildOpts, Graph};
use serde_json::{Value, json};
use shape::Shape;
use std::io::Read;
use std::path::PathBuf;

pub fn read_input(file: Option<&PathBuf>, inline: Option<&str>, what: &str) -> Result<(String, String)> {
    if let Some(q) = inline {
        return Ok((q.to_string(), "operation.graphql".into()));
    }
    match file {
        Some(p) if p.as_os_str() == "-" => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok((s, "stdin".into()))
        }
        // An inline operation passed where a file was expected (common for agents).
        Some(p) if !p.exists() && p.to_string_lossy().contains('{') => {
            Ok((p.to_string_lossy().into_owned(), "operation.graphql".into()))
        }
        Some(p) => Ok((
            std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))?,
            p.display().to_string(),
        )),
        None => bail!("give the {what} inline, as a file argument, - for stdin, or with -q"),
    }
}

pub fn write_or_print(out: Option<&PathBuf>, text: &str) -> Result<()> {
    match out {
        Some(p) => {
            std::fs::write(p, text).with_context(|| format!("cannot write {}", p.display()))?;
            eprintln!("wrote {} ({} bytes)", p.display(), text.len());
        }
        None => {
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
        }
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<u8> {
    tls::configure_global(&cli.opts.ca_cert);
    let app = App::new(cli.opts)?;
    let (fmt, jq) = app.format()?;
    let jq = jq.as_deref();
    match cli.command {
        Cmd::Schema(c) => cmds::schema(&app, c, fmt, jq).await,
        Cmd::Graph(c) => cmds::graph(&app, c, fmt, jq).await,
        Cmd::Meta(c) => cmds::meta(&app, c, fmt, jq).await,
        Cmd::Auth(c) => cmds::auth(&app, c, fmt, jq).await,
        Cmd::Query { file, query, vars, variables, operation, allow_mutations, no_validate, data_only } => {
            cmds::query(
                &app,
                cmds::QueryArgs {
                    file,
                    query,
                    vars,
                    variables,
                    operation,
                    allow_mutations,
                    no_validate,
                    data_only,
                },
                fmt,
                jq,
            )
            .await
        }
        Cmd::Viz { out, title, focus, highlight, shape } => {
            cmds::viz(&app, out, title, focus, highlight, &shape, fmt, jq).await
        }
        Cmd::Creds(c) => credcmd::run(&app, &c, fmt, jq),
        Cmd::Doctor => doctor::run(&app, fmt, jq).await,
        Cmd::Types { kinds, filter, shape } => {
            let (_, l) = app.schema().await?;
            let s = shape::apply(&l.schema, &shape.shape()?)?;
            let mut rows = explore::list_types(&s, &kinds);
            if let Some(f) = filter {
                let p = shape::Pattern::new(&f)?;
                rows.retain(|r| p.matches(r["name"].as_str().unwrap_or("")));
            }
            emit(fmt, jq, &json!(rows), || explore::render_types(&rows))?;
            Ok(0)
        }
        Cmd::Search { terms, kinds, limit, names_only, no_descriptions, no_paths, minify, sdl } => {
            let (_, l) = app.schema().await?;
            let g = Graph::build(&l.schema, BuildOpts::default());
            let rows = explore::search(
                &l.schema,
                &g,
                &terms,
                &explore::SearchOpts {
                    kinds,
                    limit,
                    fields: !names_only,
                    descriptions: !no_descriptions && !names_only,
                    with_paths: !no_paths,
                    minify,
                    sdl,
                },
            );
            emit(fmt, jq, &json!(rows), || explore::render_search(&rows))?;
            Ok(u8::from(rows.is_empty()))
        }
        Cmd::Type { name, depth, minify, no_descriptions } => {
            let (_, l) = app.schema().await?;
            let g = Graph::build(&l.schema, BuildOpts::default());
            let mut v = explore::describe(&l.schema, &g, &name)?;
            let real = v["name"].as_str().unwrap_or(&name).to_string();
            let sub = shape::apply(
                &l.schema,
                &Shape { around: vec![real.clone()], depth, no_descriptions, ..Default::default() },
            )?;
            let mut order: Vec<&apollo_compiler::Name> = explore::user_types(&sub).map(|(n, _)| n).collect();
            order.sort_by_key(|n| n.as_str() != real);
            let text: String = if minify {
                order
                    .iter()
                    .filter_map(|n| sub.types.get(*n))
                    .map(|t| minify::minify_type(t, !no_descriptions) + "\n")
                    .collect()
            } else {
                order.iter().map(|n| explore::type_sdl(&sub, n)).collect::<Vec<_>>().join("\n")
            };
            if depth > 0 {
                v["related"] =
                    json!(order.iter().map(|n| n.as_str()).filter(|n| *n != real).collect::<Vec<_>>());
            }
            emit(fmt, jq, &v, || {
                let mut head = String::new();
                if let Some(p) = v["path"].as_str() {
                    head.push_str(&format!("# reach: {p}\n"));
                }
                if let Some(r) = v["referenced_by"].as_array().filter(|a| !a.is_empty()) {
                    let list: Vec<&str> = r.iter().filter_map(Value::as_str).take(12).collect();
                    head.push_str(&format!(
                        "# referenced by: {}{}\n",
                        list.join(", "),
                        if r.len() > 12 { ", ..." } else { "" }
                    ));
                }
                head + &text
            })?;
            Ok(0)
        }
        Cmd::Enum(c) => {
            let (_, l) = app.schema().await?;
            match c {
                EnumCmd::Search { query, enums, limit } => {
                    let pats = shape::patterns(&enums)?;
                    let rows = explore::enum_search(&l.schema, &query, &pats, limit);
                    emit(fmt, jq, &json!(rows), || explore::render_enum_rows(&rows))?;
                    Ok(u8::from(rows.is_empty()))
                }
                EnumCmd::Values { name } => {
                    let g = Graph::build(&l.schema, BuildOpts::default());
                    let v = explore::describe(&l.schema, &g, &name)?;
                    let Some(vals) = v.get("values").and_then(Value::as_array) else {
                        bail!(
                            "'{}' is a {}, not an enum",
                            v["name"].as_str().unwrap_or(&name),
                            v["kind"].as_str().unwrap_or("?")
                        );
                    };
                    let rows: Vec<Value> = vals
                        .iter()
                        .map(|x| {
                            let mut r = json!({"enum": v["name"], "value": x["name"]});
                            for k in ["description", "deprecated"] {
                                if let Some(d) = x.get(k) {
                                    r[k] = d.clone();
                                }
                            }
                            r
                        })
                        .collect();
                    emit(fmt, jq, &json!(rows), || explore::render_enum_rows(&rows))?;
                    Ok(0)
                }
            }
        }
        Cmd::Validate { file, query } => {
            let (src, path) = read_input(file.as_ref(), query.as_deref(), "operation")?;
            let (_, l) = app.schema().await?;
            let v = ops::validate(&l.valid(), &src, &path);
            emit(fmt, jq, &v, || ops::render_validation(&v))?;
            Ok(u8::from(v["valid"] != true))
        }
        Cmd::Cache(c) => {
            match c {
                CacheCmd::Status => {
                    let rows: Vec<Value> = cache::list()?
                        .into_iter()
                        .map(|(p, m)| {
                            json!({"url": m.url, "profile": m.profile, "endpoint": m.endpoint, "types": m.types, "bytes": m.bytes,
                                   "age_secs": cache::now().saturating_sub(m.fetched_at), "file": p.display().to_string()})
                        })
                        .collect();
                    emit(fmt, jq, &json!(rows), || {
                        if rows.is_empty() {
                            return "cache is empty\n".into();
                        }
                        rows.iter()
                            .map(|r| {
                                format!(
                                    "{} [{}]  {} types  {}s old\n",
                                    r["url"].as_str().unwrap_or(""),
                                    r["profile"].as_str().unwrap_or(""),
                                    r["types"],
                                    r["age_secs"]
                                )
                            })
                            .collect()
                    })?;
                }
                CacheCmd::Clear { all } => {
                    let n = if all {
                        cache::clear(None, None)?
                    } else {
                        let (t, _) = app.target(config::ResolveMode::Probe)?;
                        let Some(url) = t.url else { bail!("the selected endpoint has no url; use --all") };
                        cache::clear(Some(&url), app.explicit_profile()?.as_deref())?
                    };
                    emit(fmt, jq, &json!({"removed": n}), || format!("removed {n} cached schema(s)\n"))?;
                }
            }
            Ok(0)
        }
        Cmd::Endpoints => {
            let default = app.cfg.as_ref().and_then(|c| c.default_endpoint.clone());
            let rows: Vec<Value> = app
                .cfg
                .iter()
                .flat_map(|c| c.endpoints.iter())
                .map(|(n, e)| {
                    json!({"name": n, "url": e.url, "schema": e.schema, "profiles": e.profiles.keys().collect::<Vec<_>>(),
                           "metadata": e.metadata.keys().collect::<Vec<_>>(), "allow_mutations": e.allow_mutations,
                           "default": default.as_deref() == Some(n.as_str())})
                })
                .collect();
            emit(fmt, jq, &json!(rows), || {
                if rows.is_empty() {
                    return format!(
                        "no endpoints configured{}\n",
                        app.cfg_path
                            .as_ref()
                            .map(|p| format!(" (config: {})", p.display()))
                            .unwrap_or_default()
                    );
                }
                rows.iter()
                    .map(|r| {
                        format!(
                            "{}{}  {}\n",
                            r["name"].as_str().unwrap_or(""),
                            if r["default"] == true { " (default)" } else { "" },
                            r["url"].as_str().or(r["schema"].as_str()).unwrap_or("")
                        )
                    })
                    .collect()
            })?;
            Ok(0)
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    let code = match rt.block_on(run(cli)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            let chain = format!("{e:#}").to_lowercase();
            if !chain.contains("ca certificate")
                && (chain.contains("unknownissuer")
                    || chain.contains("invalid peer certificate")
                    || chain.contains("certificate verify failed"))
            {
                eprintln!(
                    "hint: the server's TLS certificate is not trusted. If it is signed by an internal/corporate CA, pass that CA with --ca-cert FILE (or $GQLCLI_CA_CERT, or `ca_cert = \"FILE\"` for the endpoint), or install it in the OS trust store"
                );
            }
            1
        }
    };
    std::process::exit(i32::from(code));
}
