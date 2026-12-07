//! On-disk schema cache: one SDL file plus a small metadata file per (endpoint URL, profile).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default time a fetched schema is reused.
pub const DEFAULT_TTL: Duration = Duration::from_secs(24 * 3600);

pub fn cache_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("GQLCLI_CACHE_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(x).join("gqlcli"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("cannot determine a cache directory; set GQLCLI_CACHE_DIR")?;
    Ok(PathBuf::from(home).join(".cache/gqlcli"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub url: String,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub fetched_at: u64,
    pub sha256: String,
    pub types: usize,
    pub bytes: usize,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn key(url: &str, profile: &str) -> String {
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    h.update([0]);
    h.update(profile.as_bytes());
    h.finalize().iter().take(10).map(|b| format!("{b:02x}")).collect()
}

fn paths(dir: &Path, key: &str) -> (PathBuf, PathBuf) {
    (dir.join(format!("{key}.graphql")), dir.join(format!("{key}.json")))
}

pub fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// A cached schema if present and younger than `ttl` (`None` ttl: any age).
pub fn get(url: &str, profile: &str, ttl: Option<Duration>) -> Option<(String, Meta)> {
    let dir = cache_dir().ok()?;
    let (sdl_p, meta_p) = paths(&dir, &key(url, profile));
    let meta: Meta = serde_json::from_str(&std::fs::read_to_string(meta_p).ok()?).ok()?;
    if meta.url != url || meta.profile != profile {
        return None;
    }
    if let Some(ttl) = ttl {
        if now().saturating_sub(meta.fetched_at) >= ttl.as_secs() {
            return None;
        }
    }
    let sdl = std::fs::read_to_string(sdl_p).ok()?;
    Some((sdl, meta))
}

pub fn put(url: &str, profile: &str, endpoint: Option<&str>, sdl: &str, types: usize) -> Result<Meta> {
    let dir = cache_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let (sdl_p, meta_p) = paths(&dir, &key(url, profile));
    let meta = Meta {
        url: url.to_string(),
        profile: profile.to_string(),
        endpoint: endpoint.map(String::from),
        fetched_at: now(),
        sha256: sha256_hex(sdl),
        types,
        bytes: sdl.len(),
    };
    std::fs::write(&sdl_p, sdl)?;
    std::fs::write(&meta_p, serde_json::to_string_pretty(&meta)?)?;
    Ok(meta)
}

pub fn list() -> Result<Vec<(PathBuf, Meta)>> {
    let dir = cache_dir()?;
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(out);
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json") {
            if let Ok(m) = std::fs::read_to_string(&p)
                .map_err(anyhow::Error::from)
                .and_then(|t| Ok(serde_json::from_str::<Meta>(&t)?))
            {
                out.push((p.with_extension("graphql"), m));
            }
        }
    }
    out.sort_by(|a, b| a.1.url.cmp(&b.1.url).then(a.1.profile.cmp(&b.1.profile)));
    Ok(out)
}

/// Remove cached schemas, optionally only those for `url` (any profile when `profile` is None).
pub fn clear(url: Option<&str>, profile: Option<&str>) -> Result<usize> {
    let mut n = 0;
    for (sdl, m) in list()? {
        if url.is_some_and(|u| u != m.url) || profile.is_some_and(|p| p != m.profile) {
            continue;
        }
        let _ = std::fs::remove_file(&sdl);
        let _ = std::fs::remove_file(sdl.with_extension("json"));
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_ttl_and_clear() {
        let dir = std::env::temp_dir().join(format!("gqlcli-cache-test-{}", std::process::id()));
        unsafe { std::env::set_var("GQLCLI_CACHE_DIR", &dir) };
        put("https://a/graphql", "default", Some("a"), "type Query { a: Int }", 1).unwrap();
        put("https://a/graphql", "work", None, "type Query { b: Int }", 1).unwrap();
        let (sdl, m) = get("https://a/graphql", "default", Some(Duration::from_secs(60))).unwrap();
        assert!(sdl.contains("a: Int"));
        assert_eq!(m.endpoint.as_deref(), Some("a"));
        assert!(get("https://a/graphql", "default", Some(Duration::ZERO)).is_none());
        assert_eq!(list().unwrap().len(), 2);
        assert_eq!(clear(Some("https://a/graphql"), Some("work")).unwrap(), 1);
        assert_eq!(clear(None, None).unwrap(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
