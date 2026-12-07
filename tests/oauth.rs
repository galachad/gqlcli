//! End-to-end OAuth tests: the real `gqlcli` binary against an in-process mock
//! authorization server and mock GraphQL endpoint (RFC 9728/8414 metadata, RFC 7591 DCR,
//! PKCE code flow with a simulated browser redirect, refresh, and the device grant).

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

// ---------------------------------------------------------------------------
// tiny HTTP server
// ---------------------------------------------------------------------------

struct Req {
    method: String,
    path: String, // including query
    headers: HashMap<String, String>,
    body: String,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn json(status: u16, v: Value) -> Resp {
        Resp {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: v.to_string(),
        }
    }
    fn status(status: u16) -> Resp {
        Resp { status, headers: vec![], body: String::new() }
    }
    fn redirect(to: &str) -> Resp {
        Resp { status: 302, headers: vec![("Location".into(), to.into())], body: String::new() }
    }
    fn oauth_err(code: &str) -> Resp {
        Resp::json(400, json!({"error": code, "error_description": format!("mock says {code}")}))
    }
}

fn read_req(stream: &TcpStream) -> Option<Req> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut l = String::new();
        reader.read_line(&mut l).ok()?;
        let l = l.trim_end().to_string();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some(Req { method, path, headers, body: String::from_utf8_lossy(&body).into_owned() })
}

fn serve(listener: TcpListener, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) {
    let handler = Arc::new(handler);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let handler = handler.clone();
            thread::spawn(move || {
                let Some(req) = read_req(&stream) else { return };
                let resp = handler(req);
                let reason = match resp.status {
                    200 => "OK",
                    201 => "Created",
                    202 => "Accepted",
                    302 => "Found",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    _ => "Other",
                };
                let mut out = format!("HTTP/1.1 {} {reason}\r\n", resp.status);
                for (k, v) in &resp.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.body.len(),
                    resp.body
                ));
                let _ = stream.write_all(out.as_bytes());
            });
        }
    });
}

fn form(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes()).into_owned().collect()
}

fn query(path: &str) -> HashMap<String, String> {
    url::Url::parse(&format!("http://x{path}")).unwrap().query_pairs().into_owned().collect()
}

// ---------------------------------------------------------------------------
// mock authorization server + GraphQL endpoint
// ---------------------------------------------------------------------------

struct CodeInfo {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    resource: String,
    scope: String,
}

struct State {
    // behaviour switches
    dcr: bool,
    s256: bool,
    device_endpoint: bool,
    prm_header: bool,
    deny: bool,
    revocation: bool,
    revoke_fail: bool,
    /// Listed before the real authorization server in the resource metadata.
    extra_as: Option<String>,
    // server state
    counter: u32,
    codes: HashMap<String, CodeInfo>,
    access: HashMap<String, String>,  // access token -> resource
    refresh: HashMap<String, String>, // refresh token -> client id
    clients: HashMap<String, Value>,
    scopes: HashMap<String, String>, // access or refresh token -> granted scope
    device_polls: HashMap<String, u32>,
    // observations
    registrations: Vec<Value>,
    authorizes: Vec<HashMap<String, String>>,
    token_requests: Vec<HashMap<String, String>>,
    token_basic_auth: Vec<Option<String>>,
    mcp_auth_seen: Vec<Option<String>>,
    revocations: Vec<HashMap<String, String>>,
}

type Shared = Arc<Mutex<State>>;

struct Mock {
    mcp_url: String,
    as_url: String,
    state: Shared,
    dir: PathBuf,
}

static DIR_ID: AtomicU32 = AtomicU32::new(0);

fn start() -> Mock {
    let mcp_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let as_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let mcp_base = format!("http://{}", mcp_l.local_addr().unwrap());
    let as_url = format!("http://{}", as_l.local_addr().unwrap());
    let mcp_url = format!("{mcp_base}/graphql");
    let state: Shared = Arc::new(Mutex::new(State {
        dcr: true,
        s256: true,
        device_endpoint: true,
        prm_header: true,
        deny: false,
        revocation: true,
        revoke_fail: false,
        extra_as: None,
        counter: 0,
        codes: HashMap::new(),
        access: HashMap::new(),
        refresh: HashMap::new(),
        clients: HashMap::new(),
        scopes: HashMap::new(),
        device_polls: HashMap::new(),
        registrations: vec![],
        authorizes: vec![],
        token_requests: vec![],
        token_basic_auth: vec![],
        mcp_auth_seen: vec![],
        revocations: vec![],
    }));

    {
        let (st, mcp_url, as_url) = (state.clone(), mcp_url.clone(), as_url.clone());
        let mcp_base = mcp_base.clone();
        serve(mcp_l, move |req| gql_handler(&st, &mcp_base, &mcp_url, &as_url, req));
    }
    {
        let (st, mcp_url, as_url) = (state.clone(), mcp_url.clone(), as_url.clone());
        serve(as_l, move |req| as_handler(&st, &mcp_url, &as_url, req));
    }

    let dir = std::env::temp_dir().join(format!(
        "gqlcli-oauth-e2e-{}-{}",
        std::process::id(),
        DIR_ID.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("endpoints.toml"), "").unwrap();
    Mock { mcp_url, as_url, state, dir }
}

fn gql_handler(st: &Shared, base: &str, gql_url: &str, as_url: &str, req: Req) -> Resp {
    if req.method == "GET" && req.path == "/.well-known/oauth-protected-resource/graphql" {
        let mut servers = vec![json!(as_url)];
        if let Some(extra) = st.lock().unwrap().extra_as.clone() {
            servers.insert(0, json!(extra));
        }
        return Resp::json(
            200,
            json!({
                "resource": gql_url,
                "authorization_servers": servers,
                "scopes_supported": ["gql:read", "gql:write"],
            }),
        );
    }
    if req.method != "POST" || req.path != "/graphql" {
        return Resp::status(404);
    }
    let auth = req.headers.get("authorization").cloned();
    let granted;
    {
        let mut s = st.lock().unwrap();
        s.mcp_auth_seen.push(auth.clone());
        let valid = auth
            .as_deref()
            .and_then(|a| a.strip_prefix("Bearer "))
            .and_then(|t| s.access.get(t))
            .is_some_and(|res| res == gql_url);
        if !valid {
            let mut r = Resp { status: 401, headers: vec![], body: "unauthorized".into() };
            if s.prm_header {
                r.headers.push((
                    "WWW-Authenticate".into(),
                    format!(
                        "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/graphql\""
                    ),
                ));
            }
            return r;
        }
        let token = auth.as_deref().unwrap_or("").trim_start_matches("Bearer ");
        granted = s.scopes.get(token).cloned().unwrap_or_default();
    }
    let msg: Value = serde_json::from_str(&req.body).unwrap_or_default();
    let q = msg["query"].as_str().unwrap_or("");
    if q.contains("admin") {
        if !granted.split(' ').any(|s| s == "gql:admin") {
            return Resp {
                status: 403,
                headers: vec![(
                    "WWW-Authenticate".into(),
                    format!(
                        "Bearer error=\"insufficient_scope\", scope=\"gql:read gql:write gql:admin\", resource_metadata=\"{base}/.well-known/oauth-protected-resource/graphql\", error_description=\"admin needs gql:admin\""
                    ),
                )],
                body: "forbidden".into(),
            };
        }
        return Resp::json(200, json!({"data": {"admin": format!("admin ok ({granted})")}}));
    }
    if q.contains("whoami") {
        return Resp::json(200, json!({"data": {"whoami": "hello"}}));
    }
    Resp::json(200, json!({"data": {"__typename": "Query"}}))
}

fn next_id(s: &mut State) -> u32 {
    s.counter += 1;
    s.counter
}

fn issue_tokens(s: &mut State, client_id: &str, resource: &str) -> Value {
    issue_scoped(s, client_id, resource, "gql:read gql:write")
}

fn issue_scoped(s: &mut State, client_id: &str, resource: &str, scope: &str) -> Value {
    let scope = if scope.is_empty() { "gql:read gql:write" } else { scope };
    let n = next_id(s);
    let (at, rt) = (format!("at-{n}"), format!("rt-{n}"));
    s.access.insert(at.clone(), resource.to_string());
    s.refresh.insert(rt.clone(), client_id.to_string());
    s.scopes.insert(at.clone(), scope.to_string());
    s.scopes.insert(rt.clone(), scope.to_string());
    json!({"access_token": at, "token_type": "Bearer", "expires_in": 3600, "refresh_token": rt, "scope": scope})
}

fn as_handler(st: &Shared, mcp_url: &str, as_url: &str, req: Req) -> Resp {
    let path_only = req.path.split('?').next().unwrap_or("").to_string();
    let mut s = st.lock().unwrap();
    match (req.method.as_str(), path_only.as_str()) {
        ("GET", "/.well-known/oauth-authorization-server") => {
            let mut m = json!({
                "issuer": as_url,
                "authorization_endpoint": format!("{as_url}/authorize"),
                "token_endpoint": format!("{as_url}/token"),
                "token_endpoint_auth_methods_supported": ["none", "client_secret_basic"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
            });
            if s.s256 {
                m["code_challenge_methods_supported"] = json!(["S256"]);
            }
            if s.dcr {
                m["registration_endpoint"] = json!(format!("{as_url}/register"));
            }
            if s.device_endpoint {
                m["device_authorization_endpoint"] = json!(format!("{as_url}/device"));
            }
            if s.revocation {
                m["revocation_endpoint"] = json!(format!("{as_url}/revoke"));
            }
            Resp::json(200, m)
        }
        ("POST", "/register") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or_default();
            let n = next_id(&mut s);
            let client_id = format!("client-{n}");
            s.registrations.push(body.clone());
            s.clients.insert(client_id.clone(), body.clone());
            let mut out = body;
            out["client_id"] = json!(client_id);
            Resp::json(201, out)
        }
        ("GET", "/authorize") => {
            let q = query(&req.path);
            s.authorizes.push(q.clone());
            let client_id = q.get("client_id").cloned().unwrap_or_default();
            let redirect = q.get("redirect_uri").cloned().unwrap_or_default();
            let known = match s.clients.get(&client_id) {
                Some(reg) => reg["redirect_uris"][0] == json!(redirect),
                None => client_id == "conf-client",
            };
            if !known
                || q.get("response_type").map(String::as_str) != Some("code")
                || q.get("code_challenge_method").map(String::as_str) != Some("S256")
            {
                return Resp::oauth_err("invalid_request");
            }
            let state = q.get("state").cloned().unwrap_or_default();
            if s.deny {
                return Resp::redirect(&format!(
                    "{redirect}?error=access_denied&error_description=user+said+no&state={state}"
                ));
            }
            let n = next_id(&mut s);
            let code = format!("code-{n}");
            s.codes.insert(
                code.clone(),
                CodeInfo {
                    client_id,
                    redirect_uri: redirect.clone(),
                    challenge: q.get("code_challenge").cloned().unwrap_or_default(),
                    resource: q.get("resource").cloned().unwrap_or_default(),
                    scope: q.get("scope").cloned().unwrap_or_default(),
                },
            );
            Resp::redirect(&format!("{redirect}?code={code}&state={state}"))
        }
        ("POST", "/device") => {
            let f = form(&req.body);
            if !s.clients.contains_key(f.get("client_id").map(String::as_str).unwrap_or("")) {
                return Resp::oauth_err("invalid_client");
            }
            let n = next_id(&mut s);
            let device_code = format!("dev-{n}");
            s.device_polls.insert(device_code.clone(), 0);
            s.token_requests.push(f); // keep the request for assertions
            s.token_basic_auth.push(None);
            Resp::json(
                200,
                json!({
                    "device_code": device_code,
                    "user_code": "WDJB-MJHT",
                    "verification_uri": format!("{as_url}/activate"),
                    "expires_in": 60,
                    "interval": 1
                }),
            )
        }
        ("POST", "/token") => {
            let f = form(&req.body);
            let basic = req
                .headers
                .get("authorization")
                .and_then(|a| a.strip_prefix("Basic "))
                .and_then(|b| STANDARD.decode(b).ok())
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            s.token_requests.push(f.clone());
            s.token_basic_auth.push(basic.clone());
            let client_id = f
                .get("client_id")
                .cloned()
                .or_else(|| basic.as_ref().and_then(|b| b.split(':').next().map(String::from)))
                .unwrap_or_default();
            if client_id == "conf-client" && basic.as_deref() != Some("conf-client:s3cret") {
                return Resp::json(401, json!({"error": "invalid_client"}));
            }
            match f.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    let Some(info) = s.codes.remove(f.get("code").map(String::as_str).unwrap_or("")) else {
                        return Resp::oauth_err("invalid_grant");
                    };
                    let verifier = f.get("code_verifier").cloned().unwrap_or_default();
                    let pkce_ok =
                        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == info.challenge;
                    if info.client_id != client_id
                        || f.get("redirect_uri") != Some(&info.redirect_uri)
                        || !pkce_ok
                        || f.get("resource") != Some(&info.resource)
                    {
                        return Resp::oauth_err("invalid_grant");
                    }
                    let (resource, scope) = (info.resource.clone(), info.scope.clone());
                    Resp::json(200, issue_scoped(&mut s, &client_id, &resource, &scope))
                }
                Some("refresh_token") => {
                    let rt = f.get("refresh_token").cloned().unwrap_or_default();
                    if s.refresh.remove(&rt).as_deref() != Some(client_id.as_str()) {
                        return Resp::oauth_err("invalid_grant");
                    }
                    let scope = s.scopes.get(&rt).cloned().unwrap_or_default();
                    Resp::json(200, issue_scoped(&mut s, &client_id, mcp_url, &scope))
                }
                Some("urn:ietf:params:oauth:grant-type:device_code") => {
                    let dc = f.get("device_code").cloned().unwrap_or_default();
                    let Some(polls) = s.device_polls.get_mut(&dc) else {
                        return Resp::oauth_err("invalid_grant");
                    };
                    *polls += 1;
                    if *polls < 2 {
                        return Resp::oauth_err("authorization_pending");
                    }
                    Resp::json(200, issue_tokens(&mut s, &client_id, mcp_url))
                }
                _ => Resp::oauth_err("unsupported_grant_type"),
            }
        }
        ("POST", "/revoke") => {
            let f = form(&req.body);
            s.revocations.push(f.clone());
            if s.revoke_fail {
                return Resp::status(503);
            }
            let t = f.get("token").cloned().unwrap_or_default();
            s.access.remove(&t);
            s.refresh.remove(&t);
            Resp::status(200)
        }
        _ => Resp::status(404),
    }
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

impl Mock {
    fn creds(&self) -> PathBuf {
        self.dir.join("credentials.toml")
    }
    fn cfg(&self) -> PathBuf {
        self.dir.join("endpoints.toml")
    }
    fn write_cfg(&self, text: &str) {
        std::fs::write(self.cfg(), text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_gqlcli"));
        c.arg("--config")
            .arg(self.cfg())
            .args(args)
            .env("GQLCLI_CREDENTIALS", self.creds())
            .env("GQLCLI_BROWSER", fake_browser())
            .env("GQLCLI_INTERACTIVE", "1")
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("xdg"))
            .env_remove("BROWSER");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = self.command(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    }

    fn st<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    fn creds_toml(&self) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(self.creds()).unwrap()).unwrap()
    }

    fn rec(&self, key: &str) -> toml::Value {
        self.creds_toml()["servers"][key].clone()
    }

    /// Make the stored access token look expired.
    fn expire_stored_token(&self) {
        let mut v = self.creds_toml();
        v["servers"][self.mcp_url.as_str()]["expires_at"] = toml::Value::Integer(1);
        std::fs::write(self.creds(), toml::to_string(&v).unwrap()).unwrap();
    }
}

fn fake_browser() -> String {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_gqlcli"));
    let p =
        bin.parent().unwrap().join("examples").join(format!("fake_browser{}", std::env::consts::EXE_SUFFIX));
    assert!(p.exists(), "fake browser example not built at {}", p.display());
    format!("\"{}\"", p.display())
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}
fn ok(o: &Output) {
    assert!(o.status.success(), "exit {:?}\nstdout: {}\nstderr: {}", o.status.code(), out(o), err(o));
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

fn whoami(m: &Mock, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args: Vec<&str> = extra.to_vec();
    args.extend(["--url", &m.mcp_url, "query", "--no-validate", "{ whoami }"]);
    m.run_env(&args, env)
}

const NONINTERACTIVE: &[(&str, &str)] = &[("GQLCLI_INTERACTIVE", "0")];

#[test]
fn login_with_discovery_dcr_and_pkce_then_use_token() {
    let m = start();
    let o = m.run(&["--url", &m.mcp_url, "auth", "login"]);
    ok(&o);
    assert!(err(&o).contains("Logged in"), "{}", err(&o));
    assert!(err(&o).contains(&format!("{}/authorize?", m.as_url)), "{}", err(&o));

    m.st(|s| {
        assert_eq!(s.registrations.len(), 1);
        let reg = &s.registrations[0];
        assert_eq!(reg["client_name"], "gqlcli");
        let redirect = reg["redirect_uris"][0].as_str().unwrap();
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"), "{redirect}");
        assert_eq!(reg["token_endpoint_auth_method"], "none");
        let a = &s.authorizes[0];
        assert_eq!(a["code_challenge_method"], "S256");
        assert_eq!(a["resource"], m.mcp_url);
        assert_eq!(a["scope"], "gql:read gql:write");
        let t = &s.token_requests[0];
        assert_eq!(t["grant_type"], "authorization_code");
        assert!(t["code_verifier"].len() >= 43);
        assert_eq!(t["resource"], m.mcp_url);
    });

    let rec = m.rec(&m.mcp_url);
    assert_eq!(rec["client_id"].as_str(), Some("client-1"));
    assert!(rec["access_token"].as_str().is_some() && rec["refresh_token"].as_str().is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(m.creds()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // status never prints tokens
    let o = m.run(&["--url", &m.mcp_url, "auth", "status", "--json"]);
    ok(&o);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v[0]["authenticated"], true, "{v}");
    assert_eq!(v[0]["scope"], "gql:read gql:write");
    assert!(!out(&o).contains("at-") && !out(&o).contains("rt-"), "{}", out(&o));

    // queries now use the stored token without logging in again
    let o = whoami(&m, &[], NONINTERACTIVE);
    ok(&o);
    assert!(out(&o).contains("hello"), "{}", out(&o));
    m.st(|s| {
        assert_eq!(s.authorizes.len(), 1);
        assert!(s.mcp_auth_seen.last().unwrap().as_deref().unwrap().starts_with("Bearer at-"));
    });
}

#[test]
fn on_demand_login_when_interactive_and_hint_when_not() {
    let m = start();
    let o = whoami(&m, &[], NONINTERACTIVE);
    assert!(!o.status.success());
    let e = err(&o);
    assert!(e.contains("401") && e.contains("auth login"), "{e}");
    m.st(|s| assert!(s.authorizes.is_empty() && s.registrations.is_empty()));

    let o = whoami(&m, &["--no-login"], &[]);
    assert!(!o.status.success());
    m.st(|s| assert!(s.authorizes.is_empty()));

    let o = whoami(&m, &[], &[]);
    ok(&o);
    assert!(out(&o).contains("hello"), "{}", out(&o));
    m.st(|s| assert_eq!(s.authorizes.len(), 1));

    let o = whoami(&m, &[], &[]);
    ok(&o);
    m.st(|s| assert_eq!(s.authorizes.len(), 1));
}

#[test]
fn discovery_falls_back_to_well_known_without_challenge_header() {
    let m = start();
    m.st(|s| s.prm_header = false);
    let o = whoami(&m, &[], &[]);
    ok(&o);
    assert!(out(&o).contains("hello"));
}

#[test]
fn expired_token_is_refreshed_and_rotated() {
    let m = start();
    ok(&m.run(&["--url", &m.mcp_url, "auth", "login"]));
    let old_rt = m.rec(&m.mcp_url)["refresh_token"].as_str().unwrap().to_string();
    m.expire_stored_token();
    let o = whoami(&m, &[], NONINTERACTIVE);
    ok(&o);
    m.st(|s| {
        let t = s.token_requests.last().unwrap();
        assert_eq!(t["grant_type"], "refresh_token");
        assert_eq!(t["refresh_token"], old_rt);
        assert_eq!(s.authorizes.len(), 1, "must not log in again");
    });
    assert_ne!(m.rec(&m.mcp_url)["refresh_token"].as_str().unwrap(), old_rt);
}

#[test]
fn token_rejected_by_server_triggers_refresh() {
    let m = start();
    ok(&m.run(&["--url", &m.mcp_url, "auth", "login"]));
    m.st(|s| s.access.clear());
    let o = whoami(&m, &[], NONINTERACTIVE);
    ok(&o);
    m.st(|s| {
        assert_eq!(s.token_requests.last().unwrap()["grant_type"], "refresh_token");
        assert_eq!(s.authorizes.len(), 1);
    });
}

#[test]
fn device_authorization_grant() {
    let m = start();
    let o = m.run_env(
        &["--url", &m.mcp_url, "auth", "login", "--device"],
        &[("GQLCLI_BROWSER", "/nonexistent/should-not-be-used")],
    );
    ok(&o);
    let e = err(&o);
    assert!(e.contains("WDJB-MJHT") && e.contains("/activate"), "{e}");
    m.st(|s| {
        assert!(s.authorizes.is_empty(), "no browser flow");
        assert_eq!(
            s.token_requests.last().unwrap()["grant_type"],
            "urn:ietf:params:oauth:grant-type:device_code"
        );
    });
    let o = whoami(&m, &[], NONINTERACTIVE);
    ok(&o);
    assert!(out(&o).contains("hello"));
}

#[test]
fn named_endpoint_with_preregistered_client_and_scopes() {
    let m = start();
    m.write_cfg(&format!(
        r#"
[endpoints.shop]
url = "{url}"
oauth = {{ client_id = "conf-client", client_secret = "$(echo s3cret)", scopes = ["custom:scope", "other"] }}
"#,
        url = m.mcp_url
    ));
    let o = m.run(&["-e", "shop", "auth", "login"]);
    ok(&o);
    m.st(|s| {
        assert!(s.registrations.is_empty(), "pre-registered client: no DCR");
        assert_eq!(s.authorizes[0]["client_id"], "conf-client");
        assert_eq!(s.authorizes[0]["scope"], "custom:scope other");
        assert_eq!(s.token_basic_auth.last().unwrap().as_deref(), Some("conf-client:s3cret"));
    });
    let raw = std::fs::read_to_string(m.creds()).unwrap();
    assert!(!raw.contains("s3cret"), "configured secrets are not copied into the credentials file");
    let o = m.run_env(&["-e", "shop", "query", "--no-validate", "{ whoami }"], NONINTERACTIVE);
    ok(&o);
    // tokens are stored under the endpoint URL; refresh authenticates with the configured secret
    m.expire_stored_token();
    ok(&m.run_env(&["-e", "shop", "query", "--no-validate", "{ whoami }"], NONINTERACTIVE));
    m.st(|s| {
        assert_eq!(s.token_requests.last().unwrap()["grant_type"], "refresh_token");
        assert_eq!(s.token_basic_auth.last().unwrap().as_deref(), Some("conf-client:s3cret"));
    });
}

#[test]
fn explicit_authorization_header_overrides_oauth() {
    let m = start();
    ok(&m.run(&["--url", &m.mcp_url, "auth", "login"]));
    let o = whoami(&m, &["-H", "Authorization: Bearer nope"], NONINTERACTIVE);
    assert!(!o.status.success(), "explicit header wins and is rejected");
    m.st(|s| assert_eq!(s.mcp_auth_seen.last().unwrap().as_deref(), Some("Bearer nope")));
}

#[test]
fn logout_revokes_tokens() {
    let m = start();
    ok(&m.run(&["--url", &m.mcp_url, "auth", "login"]));
    let o = m.run(&["--url", &m.mcp_url, "auth", "logout"]);
    ok(&o);
    m.st(|s| assert!(!s.revocations.is_empty()));
    let o = m.run(&["--url", &m.mcp_url, "auth", "status", "--json"]);
    let v: Value = serde_json::from_str(&out(&o)).unwrap_or_default();
    assert_ne!(v[0]["authenticated"], true, "{}", out(&o));
}

#[test]
fn two_profiles_hold_independent_tokens() {
    let m = start();
    ok(&m.run(&["--url", &m.mcp_url, "--profile", "work", "auth", "login"]));
    let o = whoami(&m, &["--profile", "work"], NONINTERACTIVE);
    ok(&o);
    let o = whoami(&m, &["--profile", "home"], NONINTERACTIVE);
    assert!(!o.status.success(), "the home profile has no token yet");
    assert!(err(&o).contains("--profile home"), "{}", err(&o));
}

#[test]
fn insufficient_scope_steps_up_interactively() {
    let m = start();
    ok(&m.run(&["--url", &m.mcp_url, "auth", "login"]));
    let o = m.run_env(&["--url", &m.mcp_url, "query", "--no-validate", "{ admin }"], NONINTERACTIVE);
    assert!(!o.status.success());
    assert!(err(&o).contains("gql:admin"), "{}", err(&o));
    let o = m.run(&["--url", &m.mcp_url, "query", "--no-validate", "{ admin }"]);
    ok(&o);
    assert!(out(&o).contains("admin ok"), "{}", out(&o));
    m.st(|s| assert!(s.authorizes.last().unwrap()["scope"].contains("gql:admin")));
}

#[test]
fn server_that_does_not_need_auth_says_so() {
    let open = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/graphql", open.local_addr().unwrap());
    serve(open, |_req| Resp::json(200, json!({"data": {"__typename": "Query"}})));
    let m = start();
    let o = m.run(&["--url", &url, "auth", "login"]);
    let all = format!("{}{}", out(&o), err(&o));
    assert!(all.contains("did not ask for authentication"), "{all}");
}
