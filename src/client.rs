//! GraphQL over HTTP with stored credentials and OAuth (refresh, on-demand login, step-up).

use crate::config::{self, Target};
use crate::oauth;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

/// HTTP 401 from the endpoint.
#[derive(Debug, Clone)]
pub struct AuthRequired {
    pub www_authenticate: Option<String>,
}

impl std::fmt::Display for AuthRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the endpoint requires authentication (HTTP 401)")
    }
}
impl std::error::Error for AuthRequired {}

/// HTTP 403 with `error="insufficient_scope"`.
#[derive(Debug, Clone)]
pub struct InsufficientScope {
    pub scope: Option<String>,
    pub www_authenticate: String,
}

impl std::fmt::Display for InsufficientScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the endpoint requires more permissions (insufficient_scope")?;
        if let Some(s) = &self.scope {
            write!(f, ", scope \"{s}\"")?;
        }
        write!(f, ")")
    }
}
impl std::error::Error for InsufficientScope {}

pub struct Conn {
    pub target: Target,
    pub store_path: PathBuf,
    pub interactive: bool,
    pub timeout: Duration,
    /// How to tell the user to log in (e.g. `gqlcli -e shop auth login`).
    pub login_hint: String,
}

pub fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("gqlcli/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()?)
}

/// POST `body` to `url` with `headers`. Returns the parsed JSON body (GraphQL responses
/// may come with 4xx statuses under the GraphQL-over-HTTP spec).
pub async fn post_raw(
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    let http = http_client(timeout)?;
    let mut req = http
        .post(url)
        .header("Accept", "application/graphql-response+json, application/json;q=0.9")
        .json(body);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.with_context(|| format!("cannot reach {url}"))?;
    let status = resp.status();
    let www =
        resp.headers().get(reqwest::header::WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()).map(String::from);
    if status.as_u16() == 401 {
        return Err(AuthRequired { www_authenticate: www }.into());
    }
    if status.as_u16() == 403 {
        if let Some(w) = &www {
            let p = oauth::parse_www_authenticate(w);
            if p.get("error").map(String::as_str) == Some("insufficient_scope") {
                return Err(InsufficientScope {
                    scope: p.get("scope").cloned(),
                    www_authenticate: w.clone(),
                }
                .into());
            }
        }
    }
    let text = resp.text().await.context("reading the response failed")?;
    match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.get("data").is_some() || v.get("errors").is_some() => Ok(v),
        Ok(v) if status.is_success() => Ok(v),
        _ => {
            let snippet: String = text.chars().take(300).collect();
            bail!("{url} answered HTTP {status}: {}", snippet.trim())
        }
    }
}

impl Conn {
    fn url(&self) -> Result<&str> {
        self.target.url.as_deref().ok_or_else(|| anyhow!("endpoint '{}' has no url", self.target.label()))
    }

    fn ctx(&self) -> Result<oauth::Ctx> {
        Ok(oauth::Ctx {
            server_url: self.url()?.to_string(),
            profile: self.target.profile.clone(),
            oauth: self.target.oauth.clone(),
            store_path: self.store_path.clone(),
            device: false,
        })
    }

    fn with_bearer(&self, tok: Option<&str>) -> Vec<(String, String)> {
        let mut h = self.target.headers.clone();
        if let Some(t) = tok {
            h.push(("Authorization".into(), format!("Bearer {t}")));
        }
        h
    }

    /// Send a GraphQL request (`{query, variables, operationName}`), handling auth.
    pub async fn post(&self, body: &Value) -> Result<Value> {
        let url = self.url()?.to_string();
        if config::has_authorization(&self.target.headers) {
            return post_raw(&url, &self.target.headers, body, self.timeout).await;
        }
        let ctx = self.ctx()?;
        let stored = oauth::token_for(&ctx, false).await?;
        let err = match post_raw(&url, &self.with_bearer(stored.as_deref()), body, self.timeout).await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if let Some(is) = err.downcast_ref::<InsufficientScope>().cloned() {
            if !self.interactive {
                bail!(
                    "{is}\n  hint: run `{} --scope \"{}\"`",
                    self.login_hint,
                    is.scope.as_deref().unwrap_or("SCOPE")
                );
            }
            eprintln!("The endpoint asks for more permissions; logging in again.");
            let tok = oauth::step_up(&ctx, is.scope.as_deref(), &is.www_authenticate).await?;
            return post_raw(&url, &self.with_bearer(Some(&tok)), body, self.timeout).await;
        }
        let Some(auth) = err.downcast_ref::<AuthRequired>().cloned() else {
            return Err(err);
        };
        if stored.is_some() {
            if let Some(tok) = oauth::token_for(&ctx, true).await? {
                match post_raw(&url, &self.with_bearer(Some(&tok)), body, self.timeout).await {
                    Ok(v) => return Ok(v),
                    Err(e) if e.downcast_ref::<AuthRequired>().is_some() => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if !self.interactive {
            bail!(
                "{auth}\n  hint: not interactive, so no login was started; run `{}` (add --device on a headless machine), or store a token with `gqlcli creds set-bearer`",
                self.login_hint
            );
        }
        eprintln!("The endpoint requires authentication.");
        let challenge = oauth::Challenge::parse(auth.www_authenticate.as_deref().unwrap_or(""));
        let tok = oauth::login(&ctx, Some(challenge)).await?;
        post_raw(&url, &self.with_bearer(Some(&tok)), body, self.timeout).await
    }

    pub async fn query(&self, query: &str, variables: Option<&Value>, op: Option<&str>) -> Result<Value> {
        let mut body = json!({ "query": query });
        if let Some(v) = variables {
            body["variables"] = v.clone();
        }
        if let Some(o) = op {
            body["operationName"] = json!(o);
        }
        self.post(&body).await
    }
}
