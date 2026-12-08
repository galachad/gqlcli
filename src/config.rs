//! Named GraphQL endpoint definitions loaded from `endpoints.toml`.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long a `$(...)` substitution in the config may run.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Default output format (`text`, `json`, or `toon`) when `-o` / `--json` are not given.
    pub output: Option<String>,
    /// Where OAuth tokens and stored headers live
    /// (default: `credentials.toml` next to the config file, or `$GQLCLI_CREDENTIALS`).
    pub credentials: Option<String>,
    /// When `false`, never start an on-demand OAuth login. Default: follow the terminal.
    pub interactive: Option<bool>,
    /// How long fetched schemas are cached (e.g. "1h"; 0 disables). Default: 24h.
    pub cache_ttl: Option<Ttl>,
    /// Endpoint used when neither `-e`, `--url` nor `--schema-file` is given.
    pub default_endpoint: Option<String>,
    #[serde(default)]
    pub endpoints: BTreeMap<String, EndpointEntry>,
}

/// A duration in the config: `"10m"`, `"90s"`, `"0"`, or a number of seconds.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum Ttl {
    Secs(u64),
    Text(String),
}

impl Ttl {
    pub fn duration(&self) -> Result<Duration> {
        match self {
            Ttl::Secs(n) => Ok(Duration::from_secs(*n)),
            Ttl::Text(t) => parse_duration(t).context("cache_ttl"),
        }
    }
}

/// `30s`, `15m`, `12h`, `7d`, `2w`, or a bare number of seconds.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (num, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let n: u64 = num.parse().with_context(|| format!("invalid duration '{s}' (try 30s, 15m, 12h, 7d)"))?;
    let mult = match unit.trim() {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 7 * 86_400,
        other => bail!("invalid duration unit '{other}' in '{s}' (use s, m, h, d or w)"),
    };
    Ok(Duration::from_secs(n.saturating_mul(mult)))
}

/// Optional per-endpoint OAuth overrides. Values may use `${VAR}` and `$(command)`;
/// they are expanded only when OAuth is actually needed.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OAuthEntry {
    /// Pre-registered client id (skips Dynamic Client Registration).
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// Scopes to request (overrides the server's `scope` hint / `scopes_supported`).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Authorization server issuer URL (overrides Protected Resource Metadata).
    pub auth_server: Option<String>,
    /// Fixed loopback port for the redirect URI (default: random).
    pub redirect_port: Option<u16>,
}

impl OAuthEntry {
    /// Overlay `over` on `self`: set fields in `over` win, empty `scopes` means "keep".
    pub fn merged_with(&self, over: &OAuthEntry) -> OAuthEntry {
        OAuthEntry {
            client_id: over.client_id.clone().or_else(|| self.client_id.clone()),
            client_secret: over.client_secret.clone().or_else(|| self.client_secret.clone()),
            scopes: if over.scopes.is_empty() { self.scopes.clone() } else { over.scopes.clone() },
            auth_server: over.auth_server.clone().or_else(|| self.auth_server.clone()),
            redirect_port: over.redirect_port.or(self.redirect_port),
        }
    }
}

/// A header or env value in `endpoints.toml`: a literal string, or a source that
/// reads the internal credentials store first and then falls back to the environment.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ValueSpec {
    /// A literal, expanded with `${VAR}` / `$(command)` like other config strings.
    Literal(String),
    /// Store first, then env var(s), then `default`; error or omit if nothing is found.
    Sourced(SourceSpec),
}

fn default_true() -> bool {
    true
}

/// `Authorization = { credential = "Authorization", env = "REMOTE_TOKEN", format = "Bearer {}" }`
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    /// Name in the credentials store. Defaults to the header or env var name.
    pub credential: Option<String>,
    /// Fallback environment variable, or a list tried in order.
    #[serde(default, deserialize_with = "string_or_list")]
    pub env: Vec<String>,
    /// Optional template with a `{}` placeholder, e.g. `"Bearer {}"`. Applied to the
    /// raw value from the store, an env var, or `default`.
    pub format: Option<String>,
    /// Last-resort literal (expanded like other config strings) if the store and env are empty.
    pub default: Option<String>,
    /// When nothing is found: error (the default) or omit this header/env (`required = false`).
    #[serde(default = "default_true")]
    pub required: bool,
}

impl Default for SourceSpec {
    fn default() -> Self {
        Self { credential: None, env: Vec::new(), format: None, default: None, required: true }
    }
}

fn string_or_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string or a list of strings")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(if v.is_empty() { Vec::new() } else { vec![v.to_string()] })
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(s) = seq.next_element()? {
                out.push(s);
            }
            Ok(out)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(V)
}

/// How a sourced header or env var was resolved (never includes the value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    /// `"header"` or `"env"`.
    pub kind: &'static str,
    pub name: String,
    /// Store key that was consulted (defaults to `name`).
    pub credential: String,
    /// `"store"`, `"env"`, `"default"`, or `"missing"`.
    pub source: &'static str,
    /// The environment variable that supplied the value, when `source == "env"`.
    pub env: Option<String>,
    pub required: bool,
    /// True when a `format` template was applied.
    pub formatted: bool,
}

impl ResolvedSource {
    pub fn to_value(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("type".into(), self.kind.into());
        m.insert("name".into(), self.name.clone().into());
        m.insert("credential".into(), self.credential.clone().into());
        m.insert("source".into(), self.source.into());
        if let Some(e) = &self.env {
            m.insert("env".into(), e.clone().into());
        }
        m.insert("required".into(), self.required.into());
        m.insert("formatted".into(), self.formatted.into());
        serde_json::Value::Object(m)
    }
}

/// `"header"` or `"env"`: used in error messages and [`ResolvedSource::kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairKind {
    Header,
    /// Environment-variable sources (shared resolver; gqlcli itself only resolves headers).
    #[allow(dead_code)]
    Env,
}

impl PairKind {
    fn as_str(self) -> &'static str {
        match self {
            PairKind::Header => "header",
            PairKind::Env => "env",
        }
    }
    fn store_label(self) -> &'static str {
        match self {
            PairKind::Header => "stored header",
            PairKind::Env => "stored environment variable",
        }
    }
}

/// When `true`, missing required values become `source = "missing"` instead of an error
/// (for `creds list` / `auth status`, which must not fail a lookup).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveMode {
    Strict,
    Probe,
}

/// Store and environment lookups used while resolving sourced credentials.
/// Pairs to send, plus a source row for every sourced config entry (never values).
pub type ResolvedPairs = (Vec<(String, String)>, Vec<ResolvedSource>);

pub struct Lookups<'a> {
    pub store_header: &'a dyn Fn(&str) -> Option<String>,
    pub store_env: &'a dyn Fn(&str) -> Option<String>,
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

#[cfg(test)]
impl Lookups<'static> {
    /// No stored secrets; process environment only (used by tests and probes).
    pub fn env_only() -> Self {
        Lookups { store_header: &none_store, store_env: &none_store, env: &os_env }
    }
}

#[cfg(test)]
fn none_store(_: &str) -> Option<String> {
    None
}

#[cfg(test)]
fn os_env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

fn cred_name(spec: &SourceSpec, name: &str) -> String {
    spec.credential.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(name).to_string()
}

fn apply_format(fmt: &str, raw: &str) -> Result<String> {
    if !fmt.contains("{}") {
        bail!("`format` must contain {{}} as the placeholder for the value");
    }
    Ok(fmt.replacen("{}", raw, 1))
}

fn looks_double_bearer(s: &str) -> bool {
    let t = s.trim_start();
    t.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
        && t.get(7..)
            .map(str::trim_start)
            .is_some_and(|r| r.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("bearer ")))
}

fn env_fallback(names: &[String], get: &dyn Fn(&str) -> Option<String>) -> Option<(String, String)> {
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            continue;
        }
        if let Some(v) = get(n) {
            if !v.is_empty() {
                return Some((n.to_string(), v));
            }
        }
    }
    None
}

fn missing_message(
    kind: PairKind,
    name: &str,
    server: &str,
    profile: &str,
    cred: &str,
    envs: &[String],
) -> String {
    let prof = if crate::creds::is_default_profile(profile) {
        "default profile".to_string()
    } else {
        format!("profile {profile}")
    };
    let env_part = {
        let names: Vec<&str> = envs.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
        match names.as_slice() {
            [] => String::new(),
            [one] => format!(", and environment variable '{one}' is not set"),
            many => format!(
                ", and environment variables {} are not set",
                many.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ")
            ),
        }
    };
    format!(
        "no value for {} '{name}' of endpoint '{server}' ({prof}): nothing stored as {label} '{cred}'{env_part}",
        kind.as_str(),
        label = kind.store_label(),
    )
}

/// Resolve a map of header or env specs. Omitted optional entries appear in `sources`
/// with `source = "missing"` but are left out of the returned pairs.
///
/// Values never appear in errors. `store_get` looks up a raw stored secret by credential
/// name; `env_get` looks up a process environment variable.
pub fn resolve_map(
    specs: &BTreeMap<String, ValueSpec>,
    kind: PairKind,
    server: &str,
    profile: &str,
    lookups: &Lookups<'_>,
    mode: ResolveMode,
) -> Result<ResolvedPairs> {
    let mut pairs = Vec::new();
    let mut sources = Vec::new();
    for (name, spec) in specs {
        match spec {
            ValueSpec::Literal(raw) => match expand_env(raw) {
                Ok(value) => pairs.push((name.clone(), value)),
                Err(_) if mode == ResolveMode::Probe => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("{} '{name}'", kind.as_str()));
                }
            },
            ValueSpec::Sourced(src) => {
                let (value, row) = resolve_sourced(name, src, kind, server, profile, lookups, mode)?;
                if row.source != "missing" {
                    let value = if kind == PairKind::Header { value.trim().to_string() } else { value };
                    pairs.push((name.clone(), value));
                }
                sources.push(row);
            }
        }
    }
    Ok((pairs, sources))
}

fn resolve_sourced(
    name: &str,
    src: &SourceSpec,
    kind: PairKind,
    server: &str,
    profile: &str,
    lookups: &Lookups<'_>,
    mode: ResolveMode,
) -> Result<(String, ResolvedSource)> {
    let store_get = match kind {
        PairKind::Header => lookups.store_header,
        PairKind::Env => lookups.store_env,
    };
    let cred = cred_name(src, name);
    let picked = if let Some(v) = store_get(&cred).filter(|v| !v.is_empty()) {
        Some(("store", v, None))
    } else if let Some((e, v)) = env_fallback(&src.env, lookups.env) {
        Some(("env", v, Some(e)))
    } else if let Some(d) = src.default.as_deref() {
        match expand_env(d) {
            Ok(v) if !v.is_empty() => Some(("default", v, None)),
            Ok(_) => None,
            Err(_) if mode == ResolveMode::Probe => None,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("default for {} '{name}' of endpoint '{server}'", kind.as_str())
                });
            }
        }
    } else {
        None
    };

    let meta = |source: &'static str, env: Option<String>, formatted: bool| ResolvedSource {
        kind: kind.as_str(),
        name: name.to_string(),
        credential: cred.clone(),
        source,
        env,
        required: src.required,
        formatted,
    };

    let Some((source, raw, env_used)) = picked else {
        if mode == ResolveMode::Probe || !src.required {
            return Ok((String::new(), meta("missing", None, false)));
        }
        bail!("{}", missing_message(kind, name, server, profile, &cred, &src.env));
    };

    let formatted = src.format.is_some();
    let value = if let Some(fmt) = src.format.as_deref() {
        apply_format(fmt, &raw)
            .with_context(|| format!("format for {} '{name}' of endpoint '{server}'", kind.as_str()))?
    } else {
        raw
    };
    if formatted && looks_double_bearer(&value) {
        eprintln!(
            "warning: {} '{name}' of endpoint '{server}' looks like 'Bearer' was applied twice; store the raw token (not `creds set-bearer`) when the config uses format = \"Bearer {{}}\"",
            kind.as_str()
        );
    }
    if kind == PairKind::Header {
        if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
            bail!("'{name}' is not a valid HTTP header name");
        }
        if reqwest::header::HeaderValue::from_str(&value).is_err() {
            bail!(
                "header '{name}' of endpoint '{server}' is not a valid HTTP header value (visible ASCII only, no newlines)"
            );
        }
    }
    Ok((value, meta(source, env_used, formatted)))
}

/// Overlay `over` on `base`. Header names match case-insensitively; env names exactly.
pub fn merge_specs(
    mut base: BTreeMap<String, ValueSpec>,
    over: BTreeMap<String, ValueSpec>,
    case_insensitive: bool,
) -> BTreeMap<String, ValueSpec> {
    for (k, v) in over {
        if case_insensitive {
            let drop: Vec<String> = base.keys().filter(|b| b.eq_ignore_ascii_case(&k)).cloned().collect();
            for d in drop {
                base.remove(&d);
            }
        }
        base.insert(k, v);
    }
    base
}
/// Decide whether on-demand OAuth login is allowed.
///
/// Precedence: `--non-interactive` / `--no-login`, then `$GQLCLI_INTERACTIVE`,
/// then config `interactive`, then whether a terminal is attached (the default
/// is interactive when stdin and stderr are terminals).
pub fn resolve_interactive(
    non_interactive: bool,
    env: Option<&str>,
    config: Option<bool>,
    tty: bool,
) -> bool {
    if non_interactive {
        return false;
    }
    match env.map(str::trim) {
        Some("1" | "true" | "yes") => return true,
        Some("0" | "false" | "no") => return false,
        _ => {}
    }
    if let Some(v) = config {
        return v;
    }
    tty
}

pub fn default_path() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(x).join("gqlcli/endpoints.toml"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".config/gqlcli/endpoints.toml"))
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid config file {}", path.display()))
}

pub fn parse(text: &str) -> Result<Config> {
    Ok(toml::from_str(text)?)
}

/// Expand `${VAR}` and `$(command)` in a config value.
///
/// * `${VAR}` is taken from the process environment; an unset variable is an error.
/// * `$(command)` is run with `sh -c` (timeout [`COMMAND_TIMEOUT`]); trailing newlines are stripped.
/// * `\$` produces a literal `$`, so `\$(...)` is not executed.
///
/// Command-line `--header` / `--env` values are not passed through this function.
pub fn expand_env(input: &str) -> Result<String> {
    expand(input, |k| std::env::var(k).ok(), COMMAND_TIMEOUT)
}

fn expand(input: &str, lookup: impl Fn(&str) -> Option<String>, timeout: Duration) -> Result<String> {
    let mut out = String::new();
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('\\') {
            if let Some(after_dollar) = after.strip_prefix('$') {
                out.push('$');
                rest = after_dollar;
                continue;
            }
            if let Some(after_bs) = after.strip_prefix('\\') {
                out.push('\\');
                rest = after_bs;
                continue;
            }
            out.push('\\');
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix("${") {
            let end = after.find('}').ok_or_else(|| anyhow!("unterminated ${{ in '{input}'"))?;
            let name = &after[..end];
            let val = lookup(name).ok_or_else(|| anyhow!("environment variable '{name}' is not set"))?;
            out.push_str(&val);
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("$(") {
            let (cmd, leftover) = split_command(after, input)?;
            out.push_str(&run_command(cmd, timeout)?);
            rest = leftover;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    Ok(out)
}

/// Given the text after `$(`, return the command and the remaining input after the matching `)`.
fn split_command<'a>(after_open: &'a str, full: &str) -> Result<(&'a str, &'a str)> {
    let bytes = after_open.as_bytes();
    let mut depth = 1usize;
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escape = false;
    while i < bytes.len() {
        let c = bytes[i];
        if quote.is_some() {
            if escape {
                escape = false;
            } else if c == b'\\' && quote == Some(b'"') {
                escape = true;
            } else if Some(c) == quote {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => quote = Some(c),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok((&after_open[..i], &after_open[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    bail!("unterminated $( in '{full}'")
}

fn spawn_sh(cmd: &str) -> Result<std::process::Child> {
    let mut command = Command::new("sh");
    command.arg("-c").arg(cmd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Own process group so a timeout can kill the command and its children.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().with_context(|| format!("failed to start `sh -c` for $({cmd})"))
}

fn kill_command(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("kill").arg("-KILL").arg(format!("-{pid}")).status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_command(cmd: &str, timeout: Duration) -> Result<String> {
    let mut child = spawn_sh(cmd)?;

    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout_pipe.read_to_end(&mut buf).ok();
        buf
    });
    let stderr_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stderr_pipe.read_to_end(&mut buf).ok();
        buf
    });

    let status = wait_with_timeout(&mut child, timeout)?;
    // Kill before joining the pipe readers; otherwise a timed-out command
    // would hold those threads (and us) until it finally exits.
    if status.is_none() {
        kill_command(&mut child);
    }
    let stdout = stdout_h.join().unwrap_or_default();
    let stderr = stderr_h.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr);
    let stderr_text = stderr_text.trim();

    let Some(status) = status else {
        let secs = timeout.as_secs_f64();
        let dur = if secs >= 1.0 && secs.fract() == 0.0 { format!("{secs:.0}s") } else { format!("{secs}s") };
        let mut msg = format!("command $({cmd}) timed out after {dur}");
        if !stderr_text.is_empty() {
            msg.push_str(": ");
            msg.push_str(stderr_text);
        }
        bail!("{msg}");
    };

    if !status.success() {
        let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
        let mut msg = format!("command $({cmd}) exited with status {code}");
        if !stderr_text.is_empty() {
            msg.push_str(": ");
            msg.push_str(stderr_text);
        }
        bail!("{msg}");
    }

    let mut out = String::from_utf8(stdout).context("command substitution produced non-UTF-8 output")?;
    while out.ends_with('\n') || out.ends_with('\r') {
        out.pop();
    }
    Ok(out)
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<Option<std::process::ExitStatus>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(now)));
    }
}

/// Look up a stored HTTP header (case-insensitive) or env var (exact name).
pub fn store_header_lookup(store: &crate::creds::StaticCreds) -> impl Fn(&str) -> Option<String> + '_ {
    |name| store.headers.get(&name.to_ascii_lowercase()).map(|v| v.value.clone())
}

/// Filter auto-applied stored credentials so names already declared as sourced
/// in the config are not sent twice (and so a `format` is not overwritten).
pub fn without_sourced(
    stored: Vec<(String, String)>,
    sources: &[ResolvedSource],
    kind: PairKind,
) -> Vec<(String, String)> {
    let ci = kind == PairKind::Header;
    stored
        .into_iter()
        .filter(|(n, _)| {
            !sources.iter().any(|s| {
                s.kind == kind.as_str() && if ci { s.name.eq_ignore_ascii_case(n) } else { s.name == *n }
            })
        })
        .collect()
}

/// Overlay `over` on `base`: entries in `over` replace same-named ones (headers match
/// case-insensitively, env vars exactly); the rest keep their order.
pub fn merge_pairs(
    base: Vec<(String, String)>,
    over: Vec<(String, String)>,
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let same = |a: &str, b: &str| {
        if case_insensitive { a.eq_ignore_ascii_case(b) } else { a == b }
    };
    let mut out: Vec<(String, String)> =
        base.into_iter().filter(|(k, _)| !over.iter().any(|(o, _)| same(o, k))).collect();
    out.extend(over);
    out
}

/// Parse `K:V` / `K=V` header and env pairs from the command line (no `$(...)` substitution).
/// Errors never echo the argument: it may be a secret that was typed without its name.
pub fn parse_header(s: &str) -> Result<(String, String)> {
    let (k, v) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("--header must look like 'Name: value' (value not shown)"))?;
    Ok((k.trim().to_string(), v.trim().to_string()))
}

/// Per-profile overrides of an endpoint's `oauth` and `headers`.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfileEntry {
    pub oauth: Option<OAuthEntry>,
    #[serde(default)]
    pub headers: BTreeMap<String, ValueSpec>,
    /// Override the endpoint URL for this profile (e.g. staging vs. production).
    pub url: Option<String>,
}

/// `[endpoints.NAME.metadata.SOURCE]`: an extra HTTP endpoint searched by `gqlcli meta search`
/// for data that is not in the GraphQL schema (enum catalogs, docs, IDs, ...).
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MetaEntry {
    /// URL template. `{query}` is replaced by the URL-encoded search text, `{limit}` by the limit.
    pub url: String,
    /// `GET` (default) or `POST`.
    pub method: Option<String>,
    /// Request body template for POST (`{query}` is JSON-string-escaped, `{limit}` a number).
    pub body: Option<String>,
    /// Extra headers; values are literals or store-then-env sources like endpoint headers.
    #[serde(default)]
    pub headers: BTreeMap<String, ValueSpec>,
    /// Send the endpoint's own headers and OAuth token too (default: false).
    #[serde(default)]
    pub use_endpoint_auth: bool,
    /// jq expression applied to the JSON response to extract the result list.
    pub jq: Option<String>,
    /// One-line description shown by `meta list` (helps agents choose a source).
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct EndpointEntry {
    /// GraphQL endpoint URL (HTTP POST).
    pub url: Option<String>,
    /// Local SDL or introspection JSON file used instead of (or before) introspecting `url`.
    pub schema: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, ValueSpec>,
    /// Per-endpoint output format, overriding the top-level `output`.
    pub output: Option<String>,
    pub oauth: Option<OAuthEntry>,
    /// Default credential profile when `--profile` / `$GQLCLI_PROFILE` are unset.
    pub profile: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileEntry>,
    pub interactive: Option<bool>,
    /// Overrides the top-level `cache_ttl` for this endpoint.
    pub cache_ttl: Option<Ttl>,
    /// Allow `query` to run mutations against this endpoint (default: false).
    #[serde(default)]
    pub allow_mutations: bool,
    /// Request timeout in seconds (default 60).
    pub timeout: Option<u64>,
    /// Extra metadata search sources.
    #[serde(default)]
    pub metadata: BTreeMap<String, MetaEntry>,
    /// Extra CA certificate file(s) (PEM) to trust for this endpoint, e.g. an internal company CA.
    #[serde(default, deserialize_with = "string_or_list")]
    pub ca_cert: Vec<String>,
}

/// An endpoint fully resolved for one profile (headers expanded, sources resolved).
#[derive(Debug, Clone, Default)]
pub struct Target {
    /// Config name, if the endpoint came from the config file.
    pub name: Option<String>,
    pub url: Option<String>,
    pub schema_file: Option<PathBuf>,
    pub headers: Vec<(String, String)>,
    pub oauth: OAuthEntry,
    pub profile: String,
    pub interactive: Option<bool>,
    pub cache_ttl: Option<Duration>,
    pub allow_mutations: bool,
    pub timeout: Option<u64>,
    pub metadata: BTreeMap<String, MetaEntry>,
    /// Extra CA certificate files (from `ca_cert`).
    pub ca_cert: Vec<PathBuf>,
}

impl Target {
    /// Key used for stored static credentials: the config name, else the URL.
    pub fn store_key(&self) -> Option<String> {
        self.name.clone().or_else(|| self.url.clone())
    }
    /// Human label: name, URL or schema file.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.url.clone())
            .or_else(|| self.schema_file.as_ref().map(|p| p.display().to_string()))
            .unwrap_or_else(|| "?".into())
    }
}

impl EndpointEntry {
    /// Headers after applying `[profiles.<profile>]` (profile keys replace, case-insensitive).
    pub fn header_specs(&self, profile: &str) -> BTreeMap<String, ValueSpec> {
        let over = self.profiles.get(profile).map(|p| p.headers.clone()).unwrap_or_default();
        merge_specs(self.headers.clone(), over, true)
    }

    /// Resolve this endpoint for `profile`, including sourced credentials (store then env).
    pub fn resolve(
        &self,
        name: &str,
        profile: &str,
        file_interactive: Option<bool>,
        lookups: Lookups<'_>,
        mode: ResolveMode,
    ) -> Result<(Target, Vec<ResolvedSource>)> {
        let overlay = self.profiles.get(profile);
        let url = overlay
            .and_then(|p| p.url.as_ref())
            .or(self.url.as_ref())
            .map(|u| expand_env(u).context("url"))
            .transpose()?;
        if url.is_none() && self.schema.is_none() {
            bail!("endpoint '{name}' needs `url` or `schema`");
        }
        let mut oauth = self.oauth.clone().unwrap_or_default();
        if let Some(over) = overlay.and_then(|p| p.oauth.as_ref()) {
            oauth = oauth.merged_with(over);
        }
        let (headers, sources) =
            resolve_map(&self.header_specs(profile), PairKind::Header, name, profile, &lookups, mode)?;
        let schema_file = self
            .schema
            .as_ref()
            .map(|s| expand_env(s).map(|s| expand_home(&s)))
            .transpose()
            .context("schema")?;
        Ok((
            Target {
                name: Some(name.to_string()),
                url,
                schema_file,
                headers,
                oauth,
                profile: profile.to_string(),
                interactive: self.interactive.or(file_interactive),
                cache_ttl: None,
                allow_mutations: self.allow_mutations,
                timeout: self.timeout,
                metadata: self.metadata.clone(),
                ca_cert: self
                    .ca_cert
                    .iter()
                    .map(|c| expand_env(c).map(|c| expand_home(&c)))
                    .collect::<Result<Vec<_>>>()
                    .context("ca_cert")?,
            },
            sources,
        ))
    }
}

/// Expand a leading `~/`.
pub fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(h).join(rest);
        }
    }
    PathBuf::from(p)
}

/// True if any header is `Authorization` (case-insensitive): explicit auth beats OAuth.
pub fn has_authorization(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_endpoints_profiles_and_metadata() {
        let c = parse(
            r#"
output = "toon"
cache_ttl = "1h"
[endpoints.shop]
url = "https://shop.example/graphql"
headers = { "X-Tenant" = "acme", Authorization = { env = "SHOP_TOKEN", format = "Bearer {}" } }
allow_mutations = true
[endpoints.shop.profiles.staging]
url = "https://staging.shop.example/graphql"
[endpoints.shop.metadata.products]
url = "https://search.example/p?q={query}"
jq = ".items"
description = "Product catalog"
[endpoints.local]
schema = "schema.graphql"
"#,
        )
        .unwrap();
        assert_eq!(c.cache_ttl.unwrap().duration().unwrap().as_secs(), 3600);
        let shop = &c.endpoints["shop"];
        assert!(shop.allow_mutations);
        assert_eq!(shop.metadata["products"].jq.as_deref(), Some(".items"));
        let env = |k: &str| (k == "SHOP_TOKEN").then(|| "t0k".to_string());
        let none = |_: &str| None;
        let lk = Lookups { store_header: &none, store_env: &none, env: &env };
        let (t, src) = shop.resolve("shop", "staging", None, lk, ResolveMode::Strict).unwrap();
        assert_eq!(t.url.as_deref(), Some("https://staging.shop.example/graphql"));
        assert!(t.headers.contains(&("Authorization".into(), "Bearer t0k".into())));
        assert_eq!(src[0].source, "env");
        assert!(
            c.endpoints["local"]
                .resolve("local", "default", None, Lookups::env_only(), ResolveMode::Strict)
                .unwrap()
                .0
                .url
                .is_none()
        );
    }

    #[test]
    fn store_wins_over_env_and_missing_errors_hide_values() {
        let c = parse(
            r#"[endpoints.x]
url = "https://x/graphql"
headers = { Authorization = { credential = "token", env = "X_TOKEN", format = "Bearer {}" } }
"#,
        )
        .unwrap();
        let store = |k: &str| (k == "token").then(|| "stored".to_string());
        let env = |_: &str| Some("fromenv".to_string());
        let none = |_: &str| None;
        let (t, _) = c.endpoints["x"]
            .resolve(
                "x",
                "default",
                None,
                Lookups { store_header: &store, store_env: &none, env: &env },
                ResolveMode::Strict,
            )
            .unwrap();
        assert_eq!(t.headers[0].1, "Bearer stored");
        let err = c.endpoints["x"]
            .resolve(
                "x",
                "default",
                None,
                Lookups { store_header: &none, store_env: &none, env: &none },
                ResolveMode::Strict,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("X_TOKEN") && err.contains("token"), "{err}");
    }

    #[test]
    fn expansion_rules() {
        unsafe { std::env::set_var("GQLCLI_TEST_V", "abc") };
        assert_eq!(expand_env("x${GQLCLI_TEST_V}y").unwrap(), "xabcy");
        assert!(expand_env("${GQLCLI_TEST_UNSET_ZZ}").is_err());
        assert_eq!(expand_env(r"\$(echo hi)").unwrap(), "$(echo hi)");
        #[cfg(unix)]
        assert_eq!(expand_env("$(echo hi)").unwrap(), "hi");
        assert_eq!(parse_duration("15m").unwrap().as_secs(), 900);
        assert!(parse_duration("3y").is_err());
    }

    #[test]
    fn interactive_precedence() {
        assert!(!resolve_interactive(true, Some("1"), Some(true), true));
        assert!(resolve_interactive(false, Some("yes"), Some(false), false));
        assert!(!resolve_interactive(false, None, Some(false), true));
        assert!(resolve_interactive(false, None, None, true));
    }
}
