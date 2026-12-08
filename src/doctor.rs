//! `gqlcli doctor`: explain what works and what does not, without printing secrets.

use crate::app::App;
use crate::client::{AuthRequired, post_raw};
use crate::config::{self, ResolveMode};
use crate::format::{OutputFormat, emit};
use crate::{cache, creds, meta, oauth, source};
use anyhow::Result;
use serde_json::{Value, json};
use std::time::Instant;

struct Report(Vec<Value>);

impl Report {
    fn add(&mut self, check: &str, level: &str, detail: impl Into<String>, hint: Option<String>) {
        let mut v = json!({"check": check, "level": level, "detail": detail.into()});
        if let Some(h) = hint {
            v["hint"] = json!(h);
        }
        self.0.push(v);
    }
}

fn short(e: &anyhow::Error) -> String {
    format!("{e:#}").lines().next().unwrap_or("").to_string()
}

pub async fn run(app: &App, format: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let mut r = Report(Vec::new());
    match (&app.cfg_path, &app.cfg) {
        (Some(p), Some(c)) => {
            r.add("config", "ok", format!("{} ({} endpoint(s))", p.display(), c.endpoints.len()), None)
        }
        (Some(p), None) => r.add(
            "config",
            "warn",
            format!("{} not found", p.display()),
            Some("create it to name endpoints (see README); --url and --schema-file work without it".into()),
        ),
        _ => r.add("config", "warn", "no config path", None),
    }
    let cpath = app.credentials_path()?;
    if cpath.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cpath).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
            if mode & 0o077 != 0 {
                r.add(
                    "credentials",
                    "warn",
                    format!("{} is readable by others (mode {mode:o})", cpath.display()),
                    Some(format!("chmod 600 {}", cpath.display())),
                );
            } else {
                r.add("credentials", "ok", cpath.display().to_string(), None);
            }
        }
        #[cfg(not(unix))]
        r.add("credentials", "ok", cpath.display().to_string(), None);
        if let Err(e) = creds::Store::load(&cpath) {
            r.add("credentials", "fail", short(&e), None);
        }
    } else {
        r.add("credentials", "ok", format!("{} (not created yet)", cpath.display()), None);
    }

    if !app.has_target() {
        tls_checks(&mut r);
        r.add(
            "endpoint",
            "warn",
            "no endpoint selected",
            Some("pass -e NAME, --url URL or --schema-file FILE".into()),
        );
        return finish(r, format, jq);
    }
    let (target, sources) = match app.target(ResolveMode::Probe) {
        Ok(x) => x,
        Err(e) => {
            r.add("endpoint", "fail", short(&e), None);
            return finish(r, format, jq);
        }
    };
    r.add(
        "endpoint",
        "ok",
        format!(
            "{} (profile {}){}",
            target.label(),
            target.profile,
            target.url.as_ref().map(|u| format!(" -> {u}")).unwrap_or_default()
        ),
        None,
    );
    for s in &sources {
        let lvl = if s.source == "missing" && s.required {
            "fail"
        } else if s.source == "missing" {
            "warn"
        } else {
            "ok"
        };
        let from = match (s.source, &s.env) {
            ("env", Some(e)) => format!("env ${e}"),
            ("store", _) => format!("stored credential '{}'", s.credential),
            (other, _) => other.to_string(),
        };
        r.add(
            "credential source",
            lvl,
            format!("{} {}: {from}", s.kind, s.name),
            (lvl != "ok").then(|| {
                format!(
                    "store it: gqlcli -e {} creds set-header {} (or export one of the env vars)",
                    target.name.clone().unwrap_or_default(),
                    s.name
                )
            }),
        );
    }
    let stored = target
        .store_key()
        .and_then(|k| {
            creds::Store::load(&cpath).ok().and_then(|s| {
                s.static_for(&k, &target.profile)
                    .map(|c| c.headers.values().map(|v| v.name.clone()).collect::<Vec<_>>())
            })
        })
        .unwrap_or_default();
    if !stored.is_empty() {
        r.add("stored headers", "ok", stored.join(", "), None);
    }
    if let Some(url) = &target.url {
        if !config::has_authorization(&target.headers) {
            if let Ok(store) = creds::Store::load(&cpath) {
                let st = oauth::status_value(&store, &target.profile, url, cache::now());
                if st["has_access_token"].as_bool() == Some(true) {
                    let lvl = if st["expired"].as_bool() == Some(true)
                        && st["has_refresh_token"].as_bool() != Some(true)
                    {
                        "warn"
                    } else {
                        "ok"
                    };
                    r.add(
                        "oauth",
                        lvl,
                        format!(
                            "signed in{}",
                            if st["expired"].as_bool() == Some(true) {
                                " (token expired; will refresh)"
                            } else {
                                ""
                            }
                        ),
                        None,
                    );
                }
            }
        }
        tls_checks(&mut r);
        let t0 = Instant::now();
        let timeout = app.timeout(&target);
        let mut headers = target.headers.clone();
        if !config::has_authorization(&headers) {
            let ctx = oauth::Ctx {
                server_url: url.clone(),
                profile: target.profile.clone(),
                oauth: target.oauth.clone(),
                store_path: cpath.clone(),
                device: false,
            };
            if let Ok(Some(tok)) = oauth::token_for(&ctx, false).await {
                headers.push(("Authorization".into(), format!("Bearer {tok}")));
            }
        }
        match post_raw(url, &headers, &json!({"query": "{ __typename }"}), timeout).await {
            Ok(v) if v.get("data").is_some() => r.add(
                "connection",
                "ok",
                format!(
                    "{} ms, root type {}",
                    t0.elapsed().as_millis(),
                    v["data"]["__typename"].as_str().unwrap_or("?")
                ),
                None,
            ),
            Ok(v) => r.add(
                "connection",
                "warn",
                format!(
                    "reachable but answered: {}",
                    v.get("errors")
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| v.to_string())
                        .chars()
                        .take(200)
                        .collect::<String>()
                ),
                None,
            ),
            Err(e) if e.downcast_ref::<AuthRequired>().is_some() => r.add(
                "connection",
                "fail",
                "HTTP 401: authentication required",
                Some(format!("{} (or store a token: gqlcli creds set-bearer)", app.login_hint(&target))),
            ),
            Err(e) => r.add("connection", "fail", short(&e), None),
        }
        if let Some((_, m)) = cache::get(url, &target.profile, None) {
            let age = cache::now().saturating_sub(m.fetched_at);
            let ttl = target.cache_ttl.unwrap_or(cache::DEFAULT_TTL).as_secs();
            r.add(
                "cache",
                if age < ttl { "ok" } else { "warn" },
                format!("{} types cached {}s ago (ttl {}s)", m.types, age, ttl),
                (age >= ttl)
                    .then(|| "stale: the next command re-fetches it (or run `gqlcli schema fetch`)".into()),
            );
        }
    }
    let mut conn = app.conn_for(target.clone())?;
    conn.interactive = false;
    match source::load(&conn, &source::LoadOpts { refresh: false, no_cache: true, ttl: cache::DEFAULT_TTL })
        .await
    {
        Ok(l) => {
            let n = l.schema.types.values().filter(|t| !t.is_built_in()).count();
            r.add(
                "schema",
                "ok",
                format!("{n} types from {}", l.origin.to_value()["source"].as_str().unwrap_or("?")),
                None,
            );
            if l.problems.is_empty() {
                r.add("schema validation", "ok", "valid", None);
            } else {
                r.add(
                    "schema validation",
                    "warn",
                    format!(
                        "{} problem(s), first: {}",
                        l.problems.len(),
                        l.problems[0]["message"].as_str().unwrap_or("")
                    ),
                    Some("gqlcli schema validate".into()),
                );
            }
        }
        Err(e) => r.add("schema", "fail", short(&e), None),
    }
    for (name, m) in &target.metadata {
        match meta::build_url(&m.url, "test", 1) {
            Ok(_) => r.add(
                "metadata source",
                "ok",
                format!("{name}: {}", m.description.clone().unwrap_or_else(|| m.url.clone())),
                None,
            ),
            Err(e) => r.add("metadata source", "fail", format!("{name}: {}", short(&e)), None),
        }
    }
    finish(r, format, jq)
}

fn tls_checks(r: &mut Report) {
    for (level, detail, hint) in crate::tls::doctor_summary() {
        r.add("tls roots", level, detail, hint);
    }
}

fn finish(r: Report, format: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let failed = r.0.iter().any(|c| c["level"] == "fail");
    let v = json!({"ok": !failed, "checks": r.0});
    emit(format, jq, &v, || {
        let mut out = String::new();
        for c in v["checks"].as_array().into_iter().flatten() {
            let mark = match c["level"].as_str() {
                Some("ok") => "ok  ",
                Some("warn") => "warn",
                _ => "FAIL",
            };
            out.push_str(&format!(
                "[{mark}] {:<18} {}\n",
                c["check"].as_str().unwrap_or(""),
                c["detail"].as_str().unwrap_or("")
            ));
            if let Some(h) = c["hint"].as_str() {
                out.push_str(&format!("       hint: {h}\n"));
            }
        }
        out
    })?;
    Ok(u8::from(failed))
}
