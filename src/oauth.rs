//! OAuth 2.1 for HTTP GraphQL endpoints, following the same discovery rules as the MCP
//! authorization spec (which are plain OAuth RFCs):
//!
//! * Protected Resource Metadata (RFC 9728) and Authorization Server Metadata
//!   (RFC 8414 / OpenID Connect discovery)
//! * Dynamic Client Registration (RFC 7591), as client `gqlcli` (never another app's client id)
//! * Authorization Code + PKCE (S256) with a loopback redirect, or the Device
//!   Authorization Grant (RFC 8628) for headless machines
//! * Resource Indicators (RFC 8707), refresh tokens, and re-login on demand

use crate::config::{self, OAuthEntry};
use crate::creds::Store;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

/// The name we register under. gqlcli always identifies as itself.
pub const CLIENT_NAME: &str = "gqlcli";
const CLIENT_URI: &str = "https://github.com/galachad/gqlcli";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// How long we wait for the browser to come back to the loopback redirect.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
/// Refresh tokens that expire within this many seconds.
const EXPIRY_SKEW_SECS: u64 = 30;

/// Everything needed to find, use and update the credentials of one GraphQL endpoint.
pub struct Ctx {
    /// The GraphQL endpoint URL as the user gave it.
    pub server_url: String,
    /// Credential profile (tokens for the same URL are stored separately per profile).
    pub profile: String,
    pub oauth: OAuthEntry,
    pub store_path: PathBuf,
    /// Use the device authorization grant instead of the browser redirect.
    pub device: bool,
}

impl Ctx {
    fn key_profile(&self) -> &str {
        if self.profile.is_empty() { crate::creds::DEFAULT_PROFILE } else { &self.profile }
    }
}

/// An error response from the authorization server (RFC 6749 §5.2).
#[derive(Debug)]
pub struct OAuthError {
    pub code: String,
    pub description: Option<String>,
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "authorization server error '{}'", self.code)?;
        if let Some(d) = &self.description {
            write!(f, ": {d}")?;
        }
        Ok(())
    }
}

impl std::error::Error for OAuthError {}

// ---------------------------------------------------------------------------
// small pure helpers
// ---------------------------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `true` when `expires_at` is in the past (or about to be). Unknown expiry is never "expired".
pub fn is_expired(expires_at: Option<u64>, now: u64) -> bool {
    expires_at.is_some_and(|t| t <= now + EXPIRY_SKEW_SECS)
}

/// PKCE S256 code challenge (RFC 7636 §4.2).
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_token(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| anyhow!("cannot get secure random bytes: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// OAuth endpoints must use HTTPS, except for loopback hosts (local development).
pub fn require_secure(url: &str) -> Result<()> {
    let u = Url::parse(url).with_context(|| format!("invalid URL '{url}'"))?;
    match u.scheme() {
        "https" => Ok(()),
        "http" => {
            let loopback = match u.host() {
                Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if loopback { Ok(()) } else { bail!("refusing to use insecure (non-HTTPS) URL {url}") }
        }
        other => bail!("unsupported URL scheme '{other}' in {url}"),
    }
}

/// The fields of a `WWW-Authenticate: Bearer ...` challenge we care about.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Challenge {
    pub resource_metadata: Option<String>,
    pub scope: Option<String>,
}

/// Parse `key="value"` / `key=value` parameters out of a `WWW-Authenticate` header value.
pub fn parse_www_authenticate(header: &str) -> HashMap<String, String> {
    let chars: Vec<char> = header.chars().collect();
    let mut out = HashMap::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '=' && chars[i] != ',' {
            i += 1;
        }
        let key: String = chars[start..i].iter().collect();
        if i < chars.len() && chars[i] == '=' {
            i += 1;
            let mut value = String::new();
            if i < chars.len() && chars[i] == '"' {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    value.push(chars[i]);
                    i += 1;
                }
                i += 1; // closing quote
            } else {
                while i < chars.len() && chars[i] != ',' && !chars[i].is_whitespace() {
                    value.push(chars[i]);
                    i += 1;
                }
            }
            if !key.is_empty() {
                out.insert(key.to_ascii_lowercase(), value);
            }
        }
    }
    out
}

impl Challenge {
    pub fn parse(header: &str) -> Self {
        let p = parse_www_authenticate(header);
        Challenge {
            resource_metadata: p.get("resource_metadata").cloned(),
            scope: p.get("scope").cloned().filter(|s| !s.is_empty()),
        }
    }
}

/// Well-known URLs for Protected Resource Metadata (RFC 9728 §3.1), most specific first.
pub fn prm_urls(server: &Url) -> Vec<String> {
    let origin = server.origin().ascii_serialization();
    let path = server.path().trim_end_matches('/');
    let mut urls = Vec::new();
    if !path.is_empty() {
        urls.push(format!("{origin}/.well-known/oauth-protected-resource{path}"));
    }
    urls.push(format!("{origin}/.well-known/oauth-protected-resource"));
    urls
}

/// Discovery URLs for Authorization Server Metadata, in the order the MCP spec prescribes.
pub fn as_metadata_urls(issuer: &Url) -> Vec<String> {
    let origin = issuer.origin().ascii_serialization();
    let path = issuer.path().trim_end_matches('/');
    if path.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
            format!("{origin}/.well-known/openid-configuration{path}"),
            format!("{origin}{path}/.well-known/openid-configuration"),
        ]
    }
}

/// Canonical resource identifier for RFC 8707: no fragment, no bare trailing slash.
pub fn canonical_resource(server_url: &str) -> Result<String> {
    let mut u = Url::parse(server_url).with_context(|| format!("invalid server URL '{server_url}'"))?;
    u.set_fragment(None);
    let mut s = u.to_string();
    if u.path() == "/" && u.query().is_none() {
        s.pop();
    }
    Ok(s)
}

/// Scope selection (MCP spec): configured scopes, else the challenge's `scope`,
/// else the resource metadata's `scopes_supported`, else none.
pub fn choose_scopes(
    configured: &[String],
    challenge: Option<&str>,
    prm_scopes: &[String],
) -> Option<String> {
    if !configured.is_empty() {
        return Some(configured.join(" "));
    }
    if let Some(s) = challenge.filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if !prm_scopes.is_empty() {
        return Some(prm_scopes.join(" "));
    }
    None
}

pub fn build_authorize_url(
    endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    resource: &str,
    scope: Option<&str>,
) -> Result<Url> {
    let mut url =
        Url::parse(endpoint).with_context(|| format!("invalid authorization endpoint '{endpoint}'"))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("resource", resource);
        if let Some(s) = scope {
            q.append_pair("scope", s);
        }
    }
    Ok(url)
}

/// Pick the token endpoint client authentication method.
pub fn pick_auth_method(supported: Option<&[String]>, has_secret: bool) -> &'static str {
    if !has_secret {
        return "none";
    }
    match supported {
        None => "client_secret_basic",
        Some(m) if m.iter().any(|x| x == "client_secret_basic") => "client_secret_basic",
        Some(m) if m.iter().any(|x| x == "client_secret_post") => "client_secret_post",
        Some(_) => "client_secret_basic",
    }
}

#[derive(Debug, PartialEq)]
pub struct TokenResp {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
    pub scope: Option<String>,
}

pub fn parse_token_response(v: &Value) -> Result<TokenResp> {
    let access_token = v
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("token response has no access_token"))?
        .to_string();
    if let Some(tt) = v.get("token_type").and_then(Value::as_str) {
        if !tt.eq_ignore_ascii_case("bearer") {
            bail!("unsupported token_type '{tt}' (expected Bearer)");
        }
    }
    let expires_in = v.get("expires_in").and_then(|e| {
        e.as_u64()
            .or_else(|| e.as_f64().map(|f| f.max(0.0) as u64))
            .or_else(|| e.as_str().and_then(|s| s.parse().ok()))
    });
    Ok(TokenResp {
        access_token,
        refresh_token: v.get("refresh_token").and_then(Value::as_str).map(String::from),
        expires_in,
        scope: v.get("scope").and_then(Value::as_str).map(String::from),
    })
}

/// What a request to the loopback redirect URI turned out to be.
#[derive(Debug, PartialEq)]
pub enum Callback {
    Code(String),
    /// The authorization server reported an error (e.g. `access_denied`).
    Denied(String),
    BadState,
    /// Not our callback path (favicon etc.).
    Other,
    /// Our path, but neither `code` nor `error`.
    Incomplete,
}

pub fn parse_callback(target: &str, expected_state: &str) -> Callback {
    let Ok(u) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Callback::Other;
    };
    if u.path() != "/callback" {
        return Callback::Other;
    }
    let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
    if q.get("state").map(String::as_str) != Some(expected_state) {
        return Callback::BadState;
    }
    if let Some(err) = q.get("error") {
        let desc = q.get("error_description").map(|d| format!(": {d}")).unwrap_or_default();
        return Callback::Denied(format!("{err}{desc}"));
    }
    match q.get("code") {
        Some(c) if !c.is_empty() => Callback::Code(c.clone()),
        _ => Callback::Incomplete,
    }
}

// ---------------------------------------------------------------------------
// authorization server metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AsMeta {
    pub issuer: String,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub device_authorization_endpoint: Option<String>,
    pub code_challenge_methods: Option<Vec<String>>,
    pub token_auth_methods: Option<Vec<String>>,
    /// RFC 7009 token revocation endpoint, if advertised.
    pub revocation_endpoint: Option<String>,
}

fn str_list(v: &Value, key: &str) -> Option<Vec<String>> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
}

impl AsMeta {
    fn from_json(v: &Value, issuer: &str) -> Result<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        Ok(AsMeta {
            issuer: s("issuer").unwrap_or_else(|| issuer.to_string()),
            authorization_endpoint: s("authorization_endpoint"),
            token_endpoint: s("token_endpoint")
                .ok_or_else(|| anyhow!("authorization server metadata has no token_endpoint"))?,
            registration_endpoint: s("registration_endpoint"),
            device_authorization_endpoint: s("device_authorization_endpoint"),
            code_challenge_methods: str_list(v, "code_challenge_methods_supported"),
            token_auth_methods: str_list(v, "token_endpoint_auth_methods_supported"),
            revocation_endpoint: s("revocation_endpoint"),
        })
    }

    /// Default endpoints for servers without metadata (/authorize, /token, /register at the origin).
    fn legacy(origin: &str) -> Self {
        AsMeta {
            issuer: origin.to_string(),
            authorization_endpoint: Some(format!("{origin}/authorize")),
            token_endpoint: format!("{origin}/token"),
            registration_endpoint: Some(format!("{origin}/register")),
            device_authorization_endpoint: None,
            code_challenge_methods: Some(vec!["S256".into()]),
            token_auth_methods: None,
            revocation_endpoint: None,
        }
    }

    fn supports_s256(&self) -> bool {
        self.code_challenge_methods.as_ref().is_some_and(|m| m.iter().any(|x| x == "S256"))
    }
}

struct Discovery {
    meta: AsMeta,
    prm_scopes: Vec<String>,
}

fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("gqlcli/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()?)
}

async fn get_json(http: &reqwest::Client, url: &str) -> Result<Value> {
    require_secure(url)?;
    let resp = http
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .with_context(|| format!("GET {url} failed"))?;
    if !resp.status().is_success() {
        bail!("GET {url} returned HTTP {}", resp.status());
    }
    resp.json::<Value>().await.with_context(|| format!("GET {url}: invalid JSON"))
}

/// Send a minimal GraphQL query (`{ __typename }`) to see whether the endpoint wants auth.
/// Returns the `WWW-Authenticate` value (possibly empty) on 401, `None` if no auth is needed.
async fn probe(http: &reqwest::Client, url: &str) -> Result<Option<String>> {
    let body = json!({ "query": "{ __typename }" });
    let resp = http
        .post(url)
        .header("Accept", "application/graphql-response+json, application/json")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("cannot reach {url}"))?;
    let status = resp.status();
    if status.as_u16() == 401 {
        let h = resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        return Ok(Some(h));
    }
    if status.is_success() {
        return Ok(None);
    }
    bail!("{url} answered HTTP {status} while probing for authentication")
}

async fn discover(ctx: &Ctx, http: &reqwest::Client, challenge: &Challenge) -> Result<Discovery> {
    let server =
        Url::parse(&ctx.server_url).with_context(|| format!("invalid server URL '{}'", ctx.server_url))?;
    let resource = canonical_resource(&ctx.server_url)?;

    // 1. Protected Resource Metadata (RFC 9728).
    let mut prm_candidates: Vec<String> = Vec::new();
    if let Some(u) = &challenge.resource_metadata {
        prm_candidates.push(u.clone());
    }
    prm_candidates.extend(prm_urls(&server));
    let mut prm: Option<Value> = None;
    for u in &prm_candidates {
        if let Ok(v) = get_json(http, u).await {
            if v.get("authorization_servers").is_some() {
                prm = Some(v);
                break;
            }
        }
    }
    if let Some(declared) = prm.as_ref().and_then(|v| v.get("resource")).and_then(Value::as_str) {
        if declared.trim_end_matches('/') != resource.trim_end_matches('/') {
            eprintln!(
                "warning: resource metadata declares resource '{declared}', but the server URL is '{resource}'"
            );
        }
    }
    let prm_scopes = prm.as_ref().and_then(|v| str_list(v, "scopes_supported")).unwrap_or_default();

    // 2. Which authorization server? The configured one, else each one the resource
    //    metadata lists, in order, until one has usable metadata.
    let configured =
        ctx.oauth.auth_server.as_deref().map(config::expand_env).transpose().context("oauth.auth_server")?;
    let prm_issuers: Vec<String> =
        prm.as_ref().and_then(|v| str_list(v, "authorization_servers")).unwrap_or_default();
    let (candidates, from_prm_or_config) = match configured {
        Some(c) => (vec![c], true),
        None if !prm_issuers.is_empty() => (prm_issuers, true),
        // No metadata at all: the spec says to try the server's own origin.
        None => (vec![server.origin().ascii_serialization()], false),
    };
    let mut failures: Vec<String> = Vec::new();
    for issuer in &candidates {
        if let Err(e) = require_secure(issuer) {
            failures.push(format!("{issuer}: {e}"));
            continue;
        }
        let Ok(issuer_url) = Url::parse(issuer) else {
            failures.push(format!("{issuer}: invalid URL"));
            continue;
        };
        // 3. Authorization Server Metadata (RFC 8414, then OIDC discovery).
        for u in as_metadata_urls(&issuer_url) {
            if let Ok(v) = get_json(http, &u).await {
                if let Ok(meta) = AsMeta::from_json(&v, issuer) {
                    if issuer != &candidates[0] {
                        eprintln!("note: using authorization server {issuer}");
                    }
                    return Ok(Discovery { meta, prm_scopes });
                }
            }
        }
        failures.push(format!("{issuer}: no usable authorization server metadata"));
    }
    if from_prm_or_config {
        if candidates.len() == 1 {
            bail!("could not fetch authorization server metadata for {}", candidates[0]);
        }
        bail!(
            "none of the authorization servers worked:\n  {}\n  hint: pick one with `oauth = {{ auth_server = \"...\" }}` in endpoints.toml",
            failures.join("\n  ")
        );
    }
    let issuer = &candidates[0];
    require_secure(issuer)?;
    Ok(Discovery { meta: AsMeta::legacy(issuer.trim_end_matches('/')), prm_scopes })
}

// ---------------------------------------------------------------------------
// token endpoint
// ---------------------------------------------------------------------------

struct ClientCfg {
    id: String,
    secret: Option<String>,
}

fn oauth_error_from(body: &str, status: reqwest::StatusCode) -> anyhow::Error {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(code) = v.get("error").and_then(Value::as_str) {
            return OAuthError {
                code: code.to_string(),
                description: v.get("error_description").and_then(Value::as_str).map(String::from),
            }
            .into();
        }
    }
    let snippet: String = body.chars().take(300).collect();
    anyhow!("authorization server answered HTTP {status}: {snippet}")
}

async fn post_form(
    http: &reqwest::Client,
    endpoint: &str,
    mut params: Vec<(&str, String)>,
    client: &ClientCfg,
    method: &str,
) -> Result<Value> {
    require_secure(endpoint)?;
    let mut req = http.post(endpoint).header("Accept", "application/json");
    match method {
        "client_secret_basic" => {
            req = req.basic_auth(&client.id, client.secret.as_deref());
        }
        "client_secret_post" => {
            params.push(("client_id", client.id.clone()));
            if let Some(s) = &client.secret {
                params.push(("client_secret", s.clone()));
            }
        }
        _ => params.push(("client_id", client.id.clone())),
    }
    let resp = req.form(&params).send().await.with_context(|| format!("POST {endpoint} failed"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(oauth_error_from(&body, status));
    }
    serde_json::from_str(&body).with_context(|| format!("POST {endpoint}: invalid JSON response"))
}

// ---------------------------------------------------------------------------
// client registration (RFC 7591)
// ---------------------------------------------------------------------------

async fn register_client(
    http: &reqwest::Client,
    meta: &AsMeta,
    redirect_uri: Option<&str>,
) -> Result<(String, Option<String>, Option<String>)> {
    let endpoint = meta.registration_endpoint.as_deref().ok_or_else(|| {
        anyhow!(
            "the authorization server does not support Dynamic Client Registration; \
             register a client yourself and set `oauth = {{ client_id = \"…\" }}` in endpoints.toml"
        )
    })?;
    require_secure(endpoint)?;
    let body = match redirect_uri {
        Some(r) => json!({
            "client_name": CLIENT_NAME,
            "client_uri": CLIENT_URI,
            "redirect_uris": [r],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }),
        None => json!({
            "client_name": CLIENT_NAME,
            "client_uri": CLIENT_URI,
            "grant_types": [DEVICE_GRANT, "refresh_token"],
            "token_endpoint_auth_method": "none",
        }),
    };
    let resp = http
        .post(endpoint)
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {endpoint} failed"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let snippet: String = text.chars().take(300).collect();
        bail!("client registration failed (HTTP {status}): {snippet}");
    }
    let v: Value = serde_json::from_str(&text).context("client registration: invalid JSON")?;
    let id = v
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("client registration response has no client_id"))?
        .to_string();
    let secret = v.get("client_secret").and_then(Value::as_str).map(String::from);
    let method = v.get("token_endpoint_auth_method").and_then(Value::as_str).map(String::from);
    Ok((id, secret, method))
}

// ---------------------------------------------------------------------------
// browser + loopback redirect
// ---------------------------------------------------------------------------

/// Try to open `url` in a browser. Honors `GQLCLI_BROWSER` / `BROWSER`
/// (a command; the URL is appended as the last argument).
pub(crate) fn open_browser(url: &str) -> bool {
    let custom = std::env::var("GQLCLI_BROWSER")
        .ok()
        .or_else(|| std::env::var("BROWSER").ok())
        .filter(|s| !s.trim().is_empty());
    let (program, mut args): (String, Vec<String>) = match custom {
        Some(cmd) => match shell_words::split(&cmd) {
            Ok(mut parts) if !parts.is_empty() => {
                let p = parts.remove(0);
                (p, parts)
            }
            _ => return false,
        },
        None if cfg!(target_os = "macos") => ("open".into(), vec![]),
        None if cfg!(target_os = "windows") => ("cmd".into(), vec!["/C".into(), "start".into(), "".into()]),
        None => ("xdg-open".into(), vec![]),
    };
    args.push(url.to_string());
    match std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Bind 127.0.0.1 on `fixed` (hard requirement), else on `preferred` (best effort), else a random port.
async fn bind_loopback(fixed: Option<u16>, preferred: Option<u16>) -> Result<(TcpListener, u16)> {
    let try_bind = |port: u16| async move { TcpListener::bind(("127.0.0.1", port)).await };
    let listener = match (fixed, preferred) {
        (Some(p), _) => try_bind(p)
            .await
            .with_context(|| format!("cannot listen on 127.0.0.1:{p} (oauth.redirect_port)"))?,
        (None, Some(p)) => match try_bind(p).await {
            Ok(l) => l,
            Err(_) => try_bind(0).await.context("cannot open a loopback port")?,
        },
        (None, None) => try_bind(0).await.context("cannot open a loopback port")?,
    };
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

async fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut tmp)).await.ok()?.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    (method == "GET").then(|| target.to_string())
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(msg.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn wait_for_callback(listener: TcpListener, state: &str) -> Result<String> {
    let wait = async {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let Some(target) = read_request_target(&mut stream).await else {
                continue;
            };
            match parse_callback(&target, state) {
                Callback::Code(code) => {
                    respond(
                        &mut stream,
                        "200 OK",
                        "<html><body><h3>gqlcli: signed in.</h3>You can close this tab.</body></html>",
                    )
                    .await;
                    return Ok::<String, anyhow::Error>(code);
                }
                Callback::Denied(why) => {
                    respond(
                        &mut stream,
                        "400 Bad Request",
                        "<html><body><h3>gqlcli: sign-in was not completed.</h3>You can close this tab.</body></html>",
                    )
                    .await;
                    bail!("authorization failed: {why}");
                }
                Callback::BadState => {
                    respond(&mut stream, "400 Bad Request", "state mismatch").await;
                }
                Callback::Other => respond(&mut stream, "404 Not Found", "not found").await,
                Callback::Incomplete => {
                    respond(&mut stream, "400 Bad Request", "missing authorization code").await;
                }
            }
        }
    };
    tokio::time::timeout(LOGIN_TIMEOUT, wait).await.map_err(|_| {
        anyhow!("timed out after {}s waiting for the browser sign-in", LOGIN_TIMEOUT.as_secs())
    })?
}

// ---------------------------------------------------------------------------
// the two grants
// ---------------------------------------------------------------------------

struct FlowInput<'a> {
    http: &'a reqwest::Client,
    meta: &'a AsMeta,
    client: &'a ClientCfg,
    method: &'a str,
    resource: &'a str,
    scope: Option<&'a str>,
    server_url: &'a str,
}

async fn code_flow(f: &FlowInput<'_>, listener: TcpListener, redirect_uri: &str) -> Result<TokenResp> {
    let endpoint = f
        .meta
        .authorization_endpoint
        .as_deref()
        .ok_or_else(|| anyhow!("authorization server metadata has no authorization_endpoint"))?;
    require_secure(endpoint)?;
    let verifier = random_token(32)?;
    let state = random_token(16)?;
    let url = build_authorize_url(
        endpoint,
        &f.client.id,
        redirect_uri,
        &pkce_challenge(&verifier),
        &state,
        f.resource,
        f.scope,
    )?;
    eprintln!("Opening your browser to sign in to {}.", f.server_url);
    eprintln!("If it does not open, visit this URL:\n  {url}");
    if !open_browser(url.as_str()) {
        eprintln!(
            "(could not launch a browser; open the URL above on this machine, or use `--device` on a headless one)"
        );
    }
    let code = wait_for_callback(listener, &state).await?;
    let v = post_form(
        f.http,
        &f.meta.token_endpoint,
        vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code),
            ("redirect_uri", redirect_uri.to_string()),
            ("code_verifier", verifier),
            ("resource", f.resource.to_string()),
        ],
        f.client,
        f.method,
    )
    .await
    .context("token request failed")?;
    parse_token_response(&v)
}

async fn device_flow(f: &FlowInput<'_>) -> Result<TokenResp> {
    let endpoint = f.meta.device_authorization_endpoint.as_deref().ok_or_else(|| {
        anyhow!("the authorization server does not advertise a device_authorization_endpoint; use the browser flow (omit --device)")
    })?;
    let mut params = vec![("resource", f.resource.to_string())];
    if let Some(s) = f.scope {
        params.push(("scope", s.to_string()));
    }
    // The device authorization request authenticates the client like a token request.
    let start = post_form(f.http, endpoint, params, f.client, f.method)
        .await
        .context("device authorization request failed")?;
    let s = |k: &str| start.get(k).and_then(Value::as_str).map(String::from);
    let device_code = s("device_code").ok_or_else(|| anyhow!("device response has no device_code"))?;
    let user_code = s("user_code").ok_or_else(|| anyhow!("device response has no user_code"))?;
    let verification = s("verification_uri")
        .or_else(|| s("verification_url"))
        .ok_or_else(|| anyhow!("device response has no verification_uri"))?;
    let expires_in = start.get("expires_in").and_then(Value::as_u64).unwrap_or(600);
    let mut interval = start.get("interval").and_then(Value::as_u64).unwrap_or(5).max(1);

    eprintln!("To sign in to {}:", f.server_url);
    eprintln!("  1. Open {verification}");
    eprintln!("  2. Enter the code: {user_code}");
    if let Some(complete) = s("verification_uri_complete") {
        eprintln!("(or open {complete} directly)");
    }
    eprintln!("Waiting for authorization...");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(expires_in);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if tokio::time::Instant::now() >= deadline {
            bail!("the device code expired before authorization completed");
        }
        let res = post_form(
            f.http,
            &f.meta.token_endpoint,
            vec![
                ("grant_type", DEVICE_GRANT.to_string()),
                ("device_code", device_code.clone()),
                ("resource", f.resource.to_string()),
            ],
            f.client,
            f.method,
        )
        .await;
        match res {
            Ok(v) => return parse_token_response(&v),
            Err(e) => match e.downcast_ref::<OAuthError>().map(|o| o.code.as_str()) {
                Some("authorization_pending") => continue,
                Some("slow_down") => interval += 5,
                Some("access_denied") => bail!("authorization was denied"),
                Some("expired_token") => {
                    bail!("the device code expired before authorization completed")
                }
                _ => return Err(e.context("device token request failed")),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// public API
// ---------------------------------------------------------------------------

fn expand_opt(v: &Option<String>, what: &str) -> Result<Option<String>> {
    v.as_deref().map(config::expand_env).transpose().with_context(|| format!("oauth.{what}"))
}

fn port_of(uri: &str) -> Option<u16> {
    Url::parse(uri).ok().and_then(|u| u.port())
}

/// Run an interactive login (browser or device grant) and store the result.
/// `challenge`: the parsed `WWW-Authenticate` from a 401, or `None` to probe the server first.
/// Returns the new access token.
pub async fn login(ctx: &Ctx, challenge: Option<Challenge>) -> Result<String> {
    let http = http_client()?;
    let challenge = match challenge {
        Some(c) => c,
        None => match probe(&http, &ctx.server_url).await? {
            Some(h) => Challenge::parse(&h),
            None if ctx.oauth != OAuthEntry::default() => Challenge::default(),
            None => bail!(
                "{} did not ask for authentication (no HTTP 401), so there is nothing to log in to. \
                 Set `oauth = {{ ... }}` for this endpoint in endpoints.toml to force a login",
                ctx.server_url
            ),
        },
    };
    let Discovery { meta, prm_scopes } = discover(ctx, &http, &challenge).await?;
    let resource = canonical_resource(&ctx.server_url)?;
    let scope = choose_scopes(&ctx.oauth.scopes, challenge.scope.as_deref(), &prm_scopes);

    if ctx.device {
        if meta.device_authorization_endpoint.is_none() {
            bail!(
                "{} does not advertise a device_authorization_endpoint, so --device cannot be used",
                meta.issuer
            );
        }
    } else if !meta.supports_s256() {
        bail!(
            "the authorization server {} does not advertise PKCE S256 support \
             (code_challenge_methods_supported); OAuth 2.1 requires refusing to continue",
            meta.issuer
        );
    }

    let mut store = Store::load(&ctx.store_path)?;
    let existing = store.get_for(ctx.key_profile(), &ctx.server_url).cloned();
    let flow_name = if ctx.device { "device" } else { "code" };
    let reusable = existing.as_ref().filter(|c| {
        c.client_registered
            && c.client_id.is_some()
            && c.issuer.as_deref() == Some(meta.issuer.as_str())
            && c.client_flow.as_deref() == Some(flow_name)
    });

    // The loopback listener comes first: the registered redirect URI must include its port.
    let redirect = if ctx.device {
        None
    } else {
        let preferred = reusable.and_then(|c| c.redirect_uri.as_deref()).and_then(port_of);
        let (listener, port) = bind_loopback(ctx.oauth.redirect_port, preferred).await?;
        Some((listener, format!("http://127.0.0.1:{port}/callback")))
    };
    let redirect_uri: Option<String> = redirect.as_ref().map(|(_, u)| u.clone());
    let redirect_uri = redirect_uri.as_deref();

    // Which client are we?
    let (client, registered, mut method_hint) =
        if let Some(id) = expand_opt(&ctx.oauth.client_id, "client_id")? {
            let secret = expand_opt(&ctx.oauth.client_secret, "client_secret")?;
            (ClientCfg { id, secret }, false, None)
        } else if let Some(c) = reusable.filter(|c| ctx.device || c.redirect_uri.as_deref() == redirect_uri) {
            (
                ClientCfg { id: c.client_id.clone().unwrap_or_default(), secret: c.client_secret.clone() },
                true,
                c.token_auth_method.clone(),
            )
        } else {
            let (id, secret, method) = register_client(&http, &meta, redirect_uri).await?;
            (ClientCfg { id, secret }, true, method)
        };
    let method = match method_hint.take() {
        Some(m) if client.secret.is_some() || m == "none" => m,
        _ => pick_auth_method(meta.token_auth_methods.as_deref(), client.secret.is_some()).to_string(),
    };

    let input = FlowInput {
        http: &http,
        meta: &meta,
        client: &client,
        method: &method,
        resource: &resource,
        scope: scope.as_deref(),
        server_url: &ctx.server_url,
    };
    let tokens = match redirect {
        Some((listener, uri)) => code_flow(&input, listener, &uri).await?,
        None => device_flow(&input).await?,
    };

    let rec = store.entry_for(ctx.key_profile(), &ctx.server_url);
    rec.issuer = Some(meta.issuer.clone());
    rec.token_endpoint = Some(meta.token_endpoint.clone());
    rec.revocation_endpoint = meta.revocation_endpoint.clone();
    rec.token_auth_method = Some(method.clone());
    rec.resource = Some(resource);
    rec.client_id = Some(client.id.clone());
    rec.client_registered = registered;
    // Secrets from endpoints.toml stay there; only DCR-issued secrets are stored.
    rec.client_secret = if registered { client.secret.clone() } else { None };
    rec.client_flow = Some(flow_name.to_string());
    rec.redirect_uri = redirect_uri.map(String::from);
    rec.access_token = Some(tokens.access_token.clone());
    rec.refresh_token = tokens.refresh_token.clone();
    rec.expires_at = tokens.expires_in.map(|e| now_secs() + e);
    rec.scope = tokens.scope.clone().or(scope);
    store.save()?;
    if crate::creds::is_default_profile(ctx.key_profile()) {
        eprintln!("Logged in to {}.", ctx.server_url);
    } else {
        eprintln!("Logged in to {} (profile {}).", ctx.server_url, ctx.key_profile());
    }
    Ok(tokens.access_token)
}

/// A usable access token from the store, refreshing it if it has expired.
///
/// `Ok(None)` means: no token, or it could not be refreshed (a login is needed).
/// `force_refresh` refreshes even if the stored token looks valid (e.g. after a 401).
pub async fn token_for(ctx: &Ctx, force_refresh: bool) -> Result<Option<String>> {
    let mut store = Store::load(&ctx.store_path)?;
    let Some(rec) = store.get_for(ctx.key_profile(), &ctx.server_url).cloned() else {
        return Ok(None);
    };
    if let Some(at) = &rec.access_token {
        if !force_refresh && !is_expired(rec.expires_at, now_secs()) {
            return Ok(Some(at.clone()));
        }
    }
    let (Some(refresh), Some(endpoint)) = (rec.refresh_token.clone(), rec.token_endpoint.clone()) else {
        return Ok(None);
    };
    // Client credentials: endpoints.toml wins over what we stored.
    let client_id = expand_opt(&ctx.oauth.client_id, "client_id")?.or(rec.client_id.clone());
    let Some(client_id) = client_id else {
        return Ok(None);
    };
    let secret = if ctx.oauth.client_id.is_some() {
        expand_opt(&ctx.oauth.client_secret, "client_secret")?
    } else {
        rec.client_secret.clone()
    };
    let method =
        rec.token_auth_method.clone().unwrap_or_else(|| pick_auth_method(None, secret.is_some()).to_string());
    let method = if secret.is_none() { "none".to_string() } else { method };
    let client = ClientCfg { id: client_id, secret };
    let http = http_client()?;
    let mut params = vec![("grant_type", "refresh_token".to_string()), ("refresh_token", refresh.clone())];
    if let Some(r) = &rec.resource {
        params.push(("resource", r.clone()));
    }
    match post_form(&http, &endpoint, params, &client, &method).await {
        Ok(v) => {
            let t = parse_token_response(&v)?;
            let entry = store.entry_for(ctx.key_profile(), &ctx.server_url);
            entry.access_token = Some(t.access_token.clone());
            // Servers may rotate refresh tokens; keep the old one if none is returned.
            entry.refresh_token = t.refresh_token.or(Some(refresh));
            entry.expires_at = t.expires_in.map(|e| now_secs() + e);
            if t.scope.is_some() {
                entry.scope = t.scope;
            }
            store.save()?;
            Ok(Some(t.access_token))
        }
        Err(e) if e.downcast_ref::<OAuthError>().is_some() => {
            // The refresh token is no longer valid: forget the tokens, keep the client.
            store.entry_for(ctx.key_profile(), &ctx.server_url).clear_tokens();
            store.save()?;
            Ok(None)
        }
        Err(e) => Err(e.context("refreshing the access token failed")),
    }
}

/// Union of scope lists (space-separated strings or lists), keeping first-seen order.
pub fn union_scopes<'a>(parts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        for s in p.split_whitespace() {
            if !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// The scopes granted to the stored token, if known.
pub fn granted_scope(ctx: &Ctx) -> Option<String> {
    Store::load(&ctx.store_path).ok()?.get_for(ctx.key_profile(), &ctx.server_url)?.scope.clone()
}

/// Step-up authorization: log in again requesting the configured, previously granted and
/// newly required scopes together.
pub async fn step_up(ctx: &Ctx, required: Option<&str>, www_authenticate: &str) -> Result<String> {
    let granted = granted_scope(ctx);
    let configured = ctx.oauth.scopes.join(" ");
    let scopes =
        union_scopes([configured.as_str(), granted.as_deref().unwrap_or(""), required.unwrap_or("")]);
    let mut challenge = Challenge::parse(www_authenticate);
    challenge.scope = Some(scopes.join(" ")).filter(|s| !s.is_empty());
    let ctx2 = Ctx {
        server_url: ctx.server_url.clone(),
        profile: ctx.profile.clone(),
        oauth: OAuthEntry { scopes, ..ctx.oauth.clone() },
        store_path: ctx.store_path.clone(),
        device: ctx.device,
    };
    login(&ctx2, Some(challenge)).await
}

/// RFC 7009: revoke the stored refresh and access tokens. Returns the endpoint used, or
/// `Ok(None)` when the authorization server advertises none.
pub async fn revoke(rec: &crate::creds::ServerCreds, oauth: &OAuthEntry) -> Result<Option<String>> {
    if rec.access_token.is_none() && rec.refresh_token.is_none() {
        return Ok(None);
    }
    let http = http_client()?;
    let endpoint = match &rec.revocation_endpoint {
        Some(e) => Some(e.clone()),
        // Tokens stored by older versions: look the endpoint up again.
        None => match rec.issuer.as_deref().and_then(|i| Url::parse(i).ok()) {
            Some(issuer) => {
                let mut found = None;
                for u in as_metadata_urls(&issuer) {
                    if let Ok(v) = get_json(&http, &u).await {
                        found = v.get("revocation_endpoint").and_then(Value::as_str).map(String::from);
                        break;
                    }
                }
                found
            }
            None => None,
        },
    };
    let Some(endpoint) = endpoint else {
        return Ok(None);
    };
    let client_id = expand_opt(&oauth.client_id, "client_id")?
        .or(rec.client_id.clone())
        .context("no client id stored for this endpoint")?;
    let secret = if oauth.client_id.is_some() {
        expand_opt(&oauth.client_secret, "client_secret")?
    } else {
        rec.client_secret.clone()
    };
    let method = match (&secret, rec.token_auth_method.as_deref()) {
        (None, _) => "none".to_string(),
        (Some(_), Some(m)) if m != "none" => m.to_string(),
        (Some(_), _) => "client_secret_basic".to_string(),
    };
    let client = ClientCfg { id: client_id, secret };
    let mut errors = Vec::new();
    for (token, hint) in [(&rec.refresh_token, "refresh_token"), (&rec.access_token, "access_token")] {
        let Some(t) = token else { continue };
        let params = vec![("token", t.clone()), ("token_type_hint", hint.to_string())];
        // RFC 7009 §2.2: success is HTTP 200 with any (often empty) body.
        if let Err(e) = post_revoke(&http, &endpoint, params, &client, &method).await {
            errors.push(format!("{hint}: {e:#}"));
        }
    }
    if errors.is_empty() {
        Ok(Some(endpoint))
    } else {
        bail!("revocation at {endpoint} failed ({})", errors.join("; "))
    }
}

async fn post_revoke(
    http: &reqwest::Client,
    endpoint: &str,
    mut params: Vec<(&str, String)>,
    client: &ClientCfg,
    method: &str,
) -> Result<()> {
    require_secure(endpoint)?;
    let mut req = http.post(endpoint);
    match method {
        "client_secret_basic" => req = req.basic_auth(&client.id, client.secret.as_deref()),
        "client_secret_post" => {
            params.push(("client_id", client.id.clone()));
            if let Some(s) = &client.secret {
                params.push(("client_secret", s.clone()));
            }
        }
        _ => params.push(("client_id", client.id.clone())),
    }
    let resp = req.form(&params).send().await.with_context(|| format!("POST {endpoint} failed"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    Err(oauth_error_from(&body, status))
}

/// Machine-readable status of the stored credentials for one server.
pub fn status_value(store: &Store, profile: &str, server_url: &str, now: u64) -> Value {
    let profile = if profile.is_empty() { crate::creds::DEFAULT_PROFILE } else { profile };
    let Some(rec) = store.get_for(profile, server_url) else {
        return json!({
            "server": server_url,
            "profile": profile,
            "authenticated": false,
            "credentials_file": store.path().display().to_string(),
        });
    };
    let expired = rec.access_token.is_some() && is_expired(rec.expires_at, now);
    json!({
        "server": server_url,
        "profile": profile,
        "authenticated": rec.access_token.is_some() && !expired,
        "has_access_token": rec.access_token.is_some(),
        "has_refresh_token": rec.refresh_token.is_some(),
        "expired": expired,
        "expires_at": rec.expires_at,
        "expires_in_secs": rec.expires_at.map(|t| t as i64 - now as i64),
        "issuer": rec.issuer,
        "client_id": rec.client_id,
        "client_registered": rec.client_registered,
        "scope": rec.scope,
        "resource": rec.resource,
        "credentials_file": store.path().display().to_string(),
    })
}

pub fn render_status(v: &Value) -> String {
    let s = |k: &str| v.get(k).and_then(Value::as_str);
    let mut out = format!("{}\n", s("server").unwrap_or("?"));
    if let Some(p) = s("profile") {
        out.push_str(&format!("  profile: {p}\n"));
    }
    let state = if v.get("authenticated") == Some(&Value::Bool(true)) {
        "logged in"
    } else if v.get("has_refresh_token") == Some(&Value::Bool(true)) {
        "access token expired (will refresh automatically)"
    } else if v.get("has_access_token") == Some(&Value::Bool(true)) {
        "access token expired, no refresh token (login needed)"
    } else {
        "not logged in"
    };
    out.push_str(&format!("  status:  {state}\n"));
    if let Some(secs) = v.get("expires_in_secs").and_then(Value::as_i64) {
        if secs >= 0 {
            out.push_str(&format!("  expires: in {}\n", human_duration(secs as u64)));
        } else {
            out.push_str(&format!("  expires: {} ago\n", human_duration((-secs) as u64)));
        }
    }
    for (label, key) in [("issuer", "issuer"), ("client", "client_id"), ("scope", "scope")] {
        if let Some(x) = s(key) {
            out.push_str(&format!("  {label}: {}{x}\n", " ".repeat(8usize.saturating_sub(label.len() + 1))));
        }
    }
    if let Some(f) = s("credentials_file") {
        out.push_str(&format!("  file:    {f}\n"));
    }
    out
}

fn human_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}d", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_urlsafe_and_distinct() {
        let a = random_token(32).unwrap();
        let b = random_token(32).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn parses_www_authenticate() {
        let p = parse_www_authenticate(
            r#"Bearer realm="mcp", resource_metadata="https://x/.well-known/oauth-protected-resource/mcp", scope="read write", error=invalid_token"#,
        );
        assert_eq!(p["realm"], "mcp");
        assert_eq!(p["resource_metadata"], "https://x/.well-known/oauth-protected-resource/mcp");
        assert_eq!(p["scope"], "read write");
        assert_eq!(p["error"], "invalid_token");
        let c = Challenge::parse(r#"Bearer resource_metadata="https://x/prm""#);
        assert_eq!(c.resource_metadata.as_deref(), Some("https://x/prm"));
        assert_eq!(c.scope, None);
        assert_eq!(Challenge::parse(""), Challenge::default());
        assert_eq!(Challenge::parse("Bearer"), Challenge::default());
        // escaped quote inside a quoted value
        let p = parse_www_authenticate(r#"Bearer error_description="say \"hi\"""#);
        assert_eq!(p["error_description"], r#"say "hi""#);
    }

    #[test]
    fn well_known_urls() {
        let s = Url::parse("https://mcp.example.com/api/mcp").unwrap();
        assert_eq!(
            prm_urls(&s),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/api/mcp",
                "https://mcp.example.com/.well-known/oauth-protected-resource"
            ]
        );
        let root = Url::parse("https://mcp.example.com/").unwrap();
        assert_eq!(prm_urls(&root), ["https://mcp.example.com/.well-known/oauth-protected-resource"]);
        let i = Url::parse("https://auth.example.com").unwrap();
        assert_eq!(
            as_metadata_urls(&i),
            [
                "https://auth.example.com/.well-known/oauth-authorization-server",
                "https://auth.example.com/.well-known/openid-configuration"
            ]
        );
        let i = Url::parse("https://auth.example.com/tenant1").unwrap();
        assert_eq!(
            as_metadata_urls(&i),
            [
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example.com/.well-known/openid-configuration/tenant1",
                "https://auth.example.com/tenant1/.well-known/openid-configuration"
            ]
        );
        let local = Url::parse("http://127.0.0.1:8080/mcp").unwrap();
        assert_eq!(prm_urls(&local)[0], "http://127.0.0.1:8080/.well-known/oauth-protected-resource/mcp");
    }

    #[test]
    fn https_is_required_except_loopback() {
        assert!(require_secure("https://example.com/x").is_ok());
        assert!(require_secure("http://127.0.0.1:1234/x").is_ok());
        assert!(require_secure("http://localhost/x").is_ok());
        assert!(require_secure("http://[::1]:9/x").is_ok());
        assert!(require_secure("http://example.com/x").is_err());
        assert!(require_secure("ftp://example.com/x").is_err());
        assert!(require_secure("not a url").is_err());
    }

    #[test]
    fn canonical_resource_strips_fragment_and_root_slash() {
        assert_eq!(canonical_resource("https://Example.com/").unwrap(), "https://example.com");
        assert_eq!(canonical_resource("https://example.com/mcp#frag").unwrap(), "https://example.com/mcp");
        assert_eq!(canonical_resource("https://example.com/a/b/").unwrap(), "https://example.com/a/b/");
    }

    #[test]
    fn scope_precedence() {
        let cfg = vec!["a".to_string(), "b".to_string()];
        let prm = vec!["p".to_string()];
        assert_eq!(choose_scopes(&cfg, Some("c"), &prm).as_deref(), Some("a b"));
        assert_eq!(choose_scopes(&[], Some("c d"), &prm).as_deref(), Some("c d"));
        assert_eq!(choose_scopes(&[], None, &prm).as_deref(), Some("p"));
        assert_eq!(choose_scopes(&[], Some(""), &[]), None);
    }

    #[test]
    fn authorize_url_has_pkce_resource_and_state() {
        let u = build_authorize_url(
            "https://auth.example.com/authorize?tenant=t1",
            "cid",
            "http://127.0.0.1:4000/callback",
            "CHAL",
            "ST",
            "https://mcp.example.com/mcp",
            Some("read write"),
        )
        .unwrap();
        let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
        assert_eq!(q["tenant"], "t1");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "cid");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:4000/callback");
        assert_eq!(q["code_challenge"], "CHAL");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "ST");
        assert_eq!(q["resource"], "https://mcp.example.com/mcp");
        assert_eq!(q["scope"], "read write");
        let u = build_authorize_url("https://a/authorize", "c", "r", "x", "s", "res", None).unwrap();
        assert!(!u.query().unwrap().contains("scope="));
    }

    #[test]
    fn token_response_parsing() {
        let t = parse_token_response(&json!({
            "access_token": "at", "token_type": "Bearer", "expires_in": 3600,
            "refresh_token": "rt", "scope": "a b"
        }))
        .unwrap();
        assert_eq!(
            t,
            TokenResp {
                access_token: "at".into(),
                refresh_token: Some("rt".into()),
                expires_in: Some(3600),
                scope: Some("a b".into())
            }
        );
        let t =
            parse_token_response(&json!({"access_token": "x", "token_type": "bearer", "expires_in": "60"}))
                .unwrap();
        assert_eq!(t.expires_in, Some(60));
        assert!(parse_token_response(&json!({"token_type": "Bearer"})).is_err());
        assert!(parse_token_response(&json!({"access_token": "x", "token_type": "mac"})).is_err());
    }

    #[test]
    fn callback_parsing() {
        assert_eq!(parse_callback("/callback?code=abc&state=S", "S"), Callback::Code("abc".into()));
        assert_eq!(parse_callback("/callback?code=abc&state=BAD", "S"), Callback::BadState);
        assert_eq!(parse_callback("/callback?code=abc", "S"), Callback::BadState);
        assert_eq!(parse_callback("/favicon.ico", "S"), Callback::Other);
        assert_eq!(parse_callback("/callback?state=S", "S"), Callback::Incomplete);
        assert_eq!(
            parse_callback("/callback?error=access_denied&error_description=nope&state=S", "S"),
            Callback::Denied("access_denied: nope".into())
        );
    }

    #[test]
    fn auth_method_selection() {
        let basic = vec!["client_secret_basic".to_string(), "none".to_string()];
        let post = vec!["client_secret_post".to_string()];
        assert_eq!(pick_auth_method(None, false), "none");
        assert_eq!(pick_auth_method(None, true), "client_secret_basic");
        assert_eq!(pick_auth_method(Some(&basic), true), "client_secret_basic");
        assert_eq!(pick_auth_method(Some(&post), true), "client_secret_post");
    }

    #[test]
    fn expiry_logic() {
        assert!(!is_expired(None, 1000));
        assert!(!is_expired(Some(2000), 1000));
        assert!(is_expired(Some(1000), 1000));
        assert!(is_expired(Some(1020), 1000)); // inside the skew window
        assert!(is_expired(Some(10), 1000));
    }

    #[test]
    fn as_metadata_parsing_and_legacy_defaults() {
        let m = AsMeta::from_json(
            &json!({
                "issuer": "https://auth.example.com",
                "authorization_endpoint": "https://auth.example.com/a",
                "token_endpoint": "https://auth.example.com/t",
                "registration_endpoint": "https://auth.example.com/r",
                "code_challenge_methods_supported": ["plain", "S256"]
            }),
            "fallback",
        )
        .unwrap();
        assert!(m.supports_s256());
        assert_eq!(m.registration_endpoint.as_deref(), Some("https://auth.example.com/r"));
        assert!(m.device_authorization_endpoint.is_none());
        assert!(AsMeta::from_json(&json!({"issuer": "x"}), "x").is_err());
        let no_pkce = AsMeta::from_json(&json!({"token_endpoint": "https://t"}), "https://i").unwrap();
        assert!(!no_pkce.supports_s256());
        assert_eq!(no_pkce.issuer, "https://i");
        let l = AsMeta::legacy("https://mcp.example.com");
        assert_eq!(l.token_endpoint, "https://mcp.example.com/token");
        assert!(l.supports_s256());
    }

    #[test]
    fn status_rendering() {
        let dir = std::env::temp_dir().join(format!("gqlcli-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Store::load(&dir.join("c.toml")).unwrap();
        let none = status_value(&s, "default", "https://x/mcp", 1000);
        assert_eq!(none["authenticated"], false);
        assert_eq!(none["profile"], "default");
        assert!(render_status(&none).contains("not logged in"));
        assert!(render_status(&none).contains("profile: default"));
        {
            let e = s.entry("https://x/mcp");
            e.access_token = Some("secret-at".into());
            e.refresh_token = Some("secret-rt".into());
            e.expires_at = Some(1000 + 7200);
            e.issuer = Some("https://auth".into());
            e.client_id = Some("cid".into());
        }
        let v = status_value(&s, "default", "https://x/mcp", 1000);
        assert_eq!(v["authenticated"], true);
        let text = render_status(&v);
        assert!(text.contains("logged in") && text.contains("in 2h 0m"), "{text}");
        assert!(!text.contains("secret-at") && !text.contains("secret-rt"));
        assert!(!v.to_string().contains("secret-"));
        let v = status_value(&s, "default", "https://x/mcp", 1000 + 8000);
        assert_eq!(v["expired"], true);
        assert!(render_status(&v).contains("will refresh automatically"));
    }
}
