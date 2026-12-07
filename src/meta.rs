//! Metadata sources: extra HTTP endpoints, configured per GraphQL endpoint, that hold data
//! the schema does not (enum catalogs, IDs, documentation, ...). `gqlcli meta search`.

use crate::config::MetaEntry;
use crate::format::jq_filter;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Duration;

fn url_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn json_escape_inner(s: &str) -> String {
    let q = serde_json::to_string(s).unwrap_or_default();
    q[1..q.len() - 1].to_string()
}

pub fn build_url(tpl: &str, query: &str, limit: usize) -> Result<String> {
    let u = tpl.replace("{query}", &url_encode(query)).replace("{limit}", &limit.to_string());
    let parsed = url::Url::parse(&u).with_context(|| format!("invalid metadata url '{tpl}'"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("metadata url must be http(s): {tpl}");
    }
    Ok(u)
}

pub fn build_body(tpl: &str, query: &str, limit: usize) -> String {
    tpl.replace("{query}", &json_escape_inner(query)).replace("{limit}", &limit.to_string())
}

/// Query one source and extract results (`jq` from the config, then the limit).
pub async fn search(
    name: &str,
    entry: &MetaEntry,
    headers: &[(String, String)],
    query: &str,
    limit: usize,
    timeout: Duration,
) -> Result<Value> {
    let url = build_url(&entry.url, query, limit)?;
    let http = crate::client::http_client(timeout)?;
    let method = entry.method.as_deref().unwrap_or("GET").to_ascii_uppercase();
    let mut req = match method.as_str() {
        "GET" => http.get(&url),
        "POST" => {
            let body = build_body(
                entry.body.as_deref().unwrap_or("{\"query\": \"{query}\", \"limit\": {limit}}"),
                query,
                limit,
            );
            http.post(&url).header("Content-Type", "application/json").body(body)
        }
        other => bail!("metadata source '{name}': unsupported method {other} (use GET or POST)"),
    };
    req = req.header("Accept", "application/json");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp =
        req.send().await.with_context(|| format!("metadata source '{name}': cannot reach {}", entry.url))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        let snippet: String = text.chars().take(200).collect();
        bail!("metadata source '{name}' answered HTTP {status}: {}", snippet.trim());
    }
    let raw: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    let mut results = match &entry.jq {
        Some(f) => {
            let outs = jq_filter(f, &raw).with_context(|| format!("metadata source '{name}': jq"))?;
            if outs.len() == 1 && outs[0].is_array() {
                outs.into_iter().next().unwrap_or(Value::Null)
            } else {
                Value::Array(outs)
            }
        }
        None => raw,
    };
    let mut truncated = false;
    if let Value::Array(a) = &mut results {
        if a.len() > limit {
            a.truncate(limit);
            truncated = true;
        }
    }
    let count = results.as_array().map(Vec::len);
    let mut out = json!({"source": name, "query": query, "results": results});
    if let Some(c) = count {
        out["count"] = json!(c);
    }
    if truncated {
        out["truncated"] = json!(true);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates() {
        assert_eq!(
            build_url("https://x/s?q={query}&n={limit}", "a b&c", 5).unwrap(),
            "https://x/s?q=a+b%26c&n=5"
        );
        assert!(build_url("file:///etc/passwd?{query}", "x", 1).is_err());
        assert_eq!(
            build_body(r#"{"q":"{query}","n":{limit}}"#, "say \"hi\"", 3),
            r#"{"q":"say \"hi\"","n":3}"#
        );
    }
}
