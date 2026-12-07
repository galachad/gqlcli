//! `gqlcli creds ...`: write-only storage of HTTP headers per endpoint and profile.
//!
//! Nothing here prints a stored value. Values come from a hidden prompt, stdin or an
//! environment variable, never from the command line (shell history, `ps`).

use crate::app::App;
use crate::cache::now;
use crate::creds;
use crate::format::{OutputFormat, emit};
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::io::Read;

#[derive(Args, Debug, Clone)]
pub struct ValueArgs {
    /// Read the value from stdin (trailing newline stripped) instead of prompting
    #[arg(long, conflicts_with = "from_env")]
    stdin: bool,
    /// Read the value from this environment variable
    #[arg(long, value_name = "VAR")]
    from_env: Option<String>,
    /// Overwrite a value already stored for this endpoint/profile
    #[arg(long)]
    force: bool,
    /// Refused: values on the command line leak into shell history and `ps`
    #[arg(long, hide = true, value_name = "VALUE")]
    value: Option<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CredsCmd {
    /// Store an HTTP header sent with every request to the endpoint (write-only)
    SetHeader {
        /// Header name, e.g. X-Api-Key (matched case-insensitively)
        name: String,
        #[command(flatten)]
        value: ValueArgs,
    },
    /// Store `Authorization: Bearer <token>` (shorthand for set-header Authorization)
    SetBearer {
        #[command(flatten)]
        value: ValueArgs,
    },
    /// List stored headers: names, profile, timestamps and a fingerprint, never values
    #[command(visible_alias = "ls")]
    List,
    /// Delete one stored header
    UnsetHeader { name: String },
    /// Delete every stored header of the endpoint/profile
    Rm {
        /// All profiles of the endpoint instead of just the selected one
        #[arg(long)]
        all_profiles: bool,
    },
}

struct Scope {
    key: String,
    profile: String,
}

fn scope(app: &App, strict: bool) -> Result<Scope> {
    if let Some(url) = app.opts.url.clone().or_else(|| {
        app.opts.endpoint.clone().filter(|e| e.starts_with("http://") || e.starts_with("https://"))
    }) {
        return Ok(Scope { key: url, profile: app.profile_for(None)? });
    }
    if let Some((name, entry)) = app.selected_entry() {
        return Ok(Scope { key: name, profile: app.profile_for(Some(entry))? });
    }
    match &app.opts.endpoint {
        Some(name) if !strict => Ok(Scope {
            key: name.clone(),
            profile: app.explicit_profile()?.unwrap_or_else(|| creds::DEFAULT_PROFILE.into()),
        }),
        Some(name) => bail!("no endpoint '{name}' in the config file"),
        None => bail!("choose an endpoint with -e NAME or --url URL"),
    }
}

fn clean(mut s: String) -> String {
    while s.ends_with('\n') || s.ends_with('\r') {
        s.pop();
    }
    s
}

fn refuse_value() -> Result<()> {
    bail!(
        "refusing to take a secret from the command line: it would end up in your shell history and in `ps`. \
         Omit it to be prompted (hidden), or use --stdin or --from-env VAR"
    )
}

fn read_value(app: &App, label: &str, v: &ValueArgs) -> Result<String> {
    if v.value.is_some() {
        refuse_value()?;
    }
    let raw = if let Some(var) = &v.from_env {
        match std::env::var(var) {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => bail!("environment variable {var} is empty"),
            Err(_) => bail!("environment variable {var} is not set (or not valid UTF-8)"),
        }
    } else if v.stdin {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).context("cannot read the value from stdin")?;
        clean(s)
    } else {
        if !app.interactive(app.cfg.as_ref().and_then(|c| c.interactive)) {
            bail!(
                "not interactive, so not prompting for {label}: pipe the value with --stdin or use --from-env VAR"
            );
        }
        eprint!("Value for {label} (input hidden): ");
        clean(rpassword::read_password().context("cannot read the value from the terminal")?)
    };
    if raw.is_empty() {
        bail!("the value is empty; nothing stored");
    }
    Ok(raw)
}

fn profile_label(p: &str) -> String {
    if creds::is_default_profile(p) { "default profile".into() } else { format!("profile {p}") }
}

pub fn run(app: &App, action: &CredsCmd, format: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let path = app.credentials_path()?;
    match action {
        CredsCmd::SetHeader { name, value } => set(app, &path, name.trim(), false, value, format, jq),
        CredsCmd::SetBearer { value } => set(app, &path, "Authorization", true, value, format, jq),
        CredsCmd::List => list(app, &path, format, jq),
        CredsCmd::UnsetHeader { name } => {
            let sc = scope(app, false)?;
            let mut store = creds::Store::load(&path)?;
            let removed = store.unset_header(&sc.key, &sc.profile, name.trim());
            if removed {
                store.save()?;
            }
            let out =
                json!({"endpoint": sc.key, "profile": sc.profile, "name": name.trim(), "removed": removed});
            emit(format, jq, &out, || {
                if removed {
                    format!(
                        "removed header {} for {} ({})\n",
                        name.trim(),
                        sc.key,
                        profile_label(&sc.profile)
                    )
                } else {
                    format!(
                        "no stored header {} for {} ({})\n",
                        name.trim(),
                        sc.key,
                        profile_label(&sc.profile)
                    )
                }
            })?;
            Ok(u8::from(!removed))
        }
        CredsCmd::Rm { all_profiles } => {
            let sc = scope(app, false)?;
            let mut store = creds::Store::load(&path)?;
            let n = store.remove_static(&sc.key, if *all_profiles { None } else { Some(&sc.profile) });
            if n > 0 {
                store.save()?;
            }
            let out = json!({"endpoint": sc.key, "profile": if *all_profiles { Value::Null } else { json!(sc.profile) }, "removed": n});
            emit(format, jq, &out, || format!("removed {n} stored header(s) for {}\n", sc.key))?;
            Ok(0)
        }
    }
}

fn set(
    app: &App,
    path: &std::path::Path,
    name: &str,
    bearer: bool,
    v: &ValueArgs,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    if v.value.is_some() {
        refuse_value()?;
    }
    let sc = scope(app, true)?;
    reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("'{name}' is not a valid HTTP header name"))?;
    let mut store = creds::Store::load(path)?;
    // Fail on an existing value before prompting, so nobody types a secret in vain.
    if !v.force
        && store
            .static_for(&sc.key, &sc.profile)
            .is_some_and(|c| c.headers.contains_key(&name.to_ascii_lowercase()))
    {
        bail!(
            "header '{name}' is already stored for '{}' ({}); pass --force to overwrite it",
            sc.key,
            profile_label(&sc.profile)
        );
    }
    let label = if bearer {
        format!("the bearer token of {}", sc.key)
    } else {
        format!("header {name} of {}", sc.key)
    };
    let mut value = read_value(app, &label, v)?.trim().to_string();
    if bearer && !value.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("bearer ")) {
        value = format!("Bearer {value}");
    }
    if reqwest::header::HeaderValue::from_str(&value).is_err() {
        bail!("the value is not a valid HTTP header value (visible ASCII only, no newlines)");
    }
    let outcome = store.set_header(&sc.key, &sc.profile, name, &value, v.force, now())?;
    store.save()?;
    let fp = store
        .static_for(&sc.key, &sc.profile)
        .and_then(|c| c.headers.get(&name.to_ascii_lowercase()))
        .map(|s| s.fingerprint())
        .unwrap_or_default();
    let action = if outcome == creds::SetOutcome::Created { "stored" } else { "replaced" };
    let out =
        json!({"endpoint": sc.key, "profile": sc.profile, "name": name, "action": action, "fingerprint": fp});
    emit(format, jq, &out, || {
        format!("{action} header {name} for {} ({}); fingerprint {fp}\n", sc.key, profile_label(&sc.profile))
    })?;
    if name.eq_ignore_ascii_case("authorization") {
        eprintln!(
            "note: a stored Authorization header takes precedence over OAuth for this endpoint/profile"
        );
    }
    Ok(0)
}

pub fn rows(store: &creds::Store, key: Option<&str>, profile: Option<&str>) -> Vec<Value> {
    store
        .static_entries()
        .filter(|(k, p, _)| key.is_none_or(|x| x == *k) && profile.is_none_or(|x| x == *p))
        .flat_map(|(k, p, c)| {
            c.headers.values().map(move |sv| {
                json!({
                    "endpoint": k, "profile": p, "name": sv.name,
                    "created_at": sv.created_at, "updated_at": sv.updated_at,
                    "fingerprint": sv.fingerprint(),
                })
            })
        })
        .collect()
}

fn list(app: &App, path: &std::path::Path, format: OutputFormat, jq: Option<&str>) -> Result<u8> {
    let store = creds::Store::load(path)?;
    let (key, profile) = if app.has_target() {
        match scope(app, false) {
            Ok(sc) => (Some(sc.key), app.explicit_profile()?),
            Err(_) => (None, app.explicit_profile()?),
        }
    } else {
        (None, app.explicit_profile()?)
    };
    let rows = rows(&store, key.as_deref(), profile.as_deref());
    let out = json!(rows);
    emit(format, jq, &out, || {
        if rows.is_empty() {
            return "no stored headers\n".into();
        }
        rows.iter()
            .map(|r| {
                format!(
                    "{}  {}  {}  fingerprint {}\n",
                    r["endpoint"].as_str().unwrap_or(""),
                    r["profile"].as_str().unwrap_or(""),
                    r["name"].as_str().unwrap_or(""),
                    r["fingerprint"].as_str().unwrap_or("")
                )
            })
            .collect()
    })?;
    Ok(0)
}
