//! TLS trust for every HTTP client (queries, introspection, metadata sources, OAuth).
//!
//! Roots come from three places, all combined:
//! 1. the bundled Mozilla (webpki) root list,
//! 2. the OS trust store (via rustls-native-certs: the platform store on Linux, honouring
//!    `SSL_CERT_FILE` / `SSL_CERT_DIR`; the keychain on macOS; the certificate store on Windows),
//! 3. extra PEM files given with `--ca-cert`, `$GQLCLI_CA_CERT` or the endpoint's `ca_cert`.
//!
//! If the OS store cannot be loaded, gqlcli warns once and keeps the bundled roots.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Sources {
    /// `--ca-cert` (repeatable)
    cli: Vec<PathBuf>,
    /// `$GQLCLI_CA_CERT` (platform path-list separator)
    env: Vec<PathBuf>,
    /// `ca_cert` of the selected endpoint
    endpoint: Vec<PathBuf>,
}

fn sources() -> &'static Mutex<Sources> {
    static S: OnceLock<Mutex<Sources>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Sources::default()))
}

/// Record the global sources: `--ca-cert` flags and `$GQLCLI_CA_CERT`.
pub fn configure_global(cli: &[PathBuf]) {
    let env = std::env::var_os("GQLCLI_CA_CERT")
        .filter(|v| !v.is_empty())
        .map(|v| std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect())
        .unwrap_or_default();
    let mut s = sources().lock().unwrap_or_else(|e| e.into_inner());
    s.cli = cli.to_vec();
    s.env = env;
}

/// Record the selected endpoint's `ca_cert` files.
pub fn set_endpoint_ca_certs(paths: Vec<PathBuf>) {
    sources().lock().unwrap_or_else(|e| e.into_inner()).endpoint = paths;
}

/// All extra CA files, in precedence order of where they were declared, without duplicates.
pub fn extra_ca_files() -> Vec<(PathBuf, &'static str)> {
    let s = sources().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
    for (list, origin) in [(s.cli, "--ca-cert"), (s.env, "$GQLCLI_CA_CERT"), (s.endpoint, "config ca_cert")] {
        for p in list {
            if !out.iter().any(|(q, _)| *q == p) {
                out.push((p, origin));
            }
        }
    }
    out
}

/// Load every certificate from one PEM (or DER) file.
pub fn load_ca_file(path: &Path) -> Result<Vec<reqwest::Certificate>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("cannot read CA certificate file {}", path.display()))?;
    let is_pem = bytes.windows(11).any(|w| w == b"-----BEGIN ");
    let certs = if is_pem {
        reqwest::Certificate::from_pem_bundle(&bytes)
            .with_context(|| format!("invalid PEM in CA certificate file {}", path.display()))?
    } else {
        vec![
            reqwest::Certificate::from_der(&bytes)
                .with_context(|| format!("{} is neither a PEM nor a DER certificate", path.display()))?,
        ]
    };
    if certs.is_empty() {
        bail!("no certificates found in CA certificate file {} (expected PEM)", path.display());
    }
    // Reject data that is not a usable certificate now, with a clear message.
    let mut store = rustls::RootCertStore::empty();
    let ders: Vec<rustls::pki_types::CertificateDer<'static>> = if is_pem {
        <rustls::pki_types::CertificateDer<'static> as rustls::pki_types::pem::PemObject>::pem_slice_iter(
            &bytes,
        )
        .collect::<Result<_, _>>()
        .unwrap_or_default()
    } else {
        vec![rustls::pki_types::CertificateDer::from(bytes.clone())]
    };
    for d in ders {
        store
            .add(d)
            .map_err(|e| anyhow::anyhow!("{e}"))
            .with_context(|| format!("{} does not contain a valid CA certificate", path.display()))?;
    }
    Ok(certs)
}

/// Certificates from the OS trust store (and `SSL_CERT_FILE` / `SSL_CERT_DIR`).
pub fn native_roots() -> (Vec<reqwest::Certificate>, Vec<String>) {
    let r = rustls_native_certs::load_native_certs();
    let certs = r.certs.iter().filter_map(|c| reqwest::Certificate::from_der(c.as_ref()).ok()).collect();
    let errors = r.errors.iter().map(|e| e.to_string()).collect();
    (certs, errors)
}

fn warn_once(msg: &str) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::SeqCst) {
        eprintln!("warning: {msg}");
    }
}

/// A reqwest client that trusts bundled roots, the OS store and the configured extra CAs.
pub fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    // Load the OS store ourselves so a failure only drops those roots instead of failing the client.
    let (native, errors) = native_roots();
    if native.is_empty() {
        let why = if errors.is_empty() { "no certificates found".to_string() } else { errors.join("; ") };
        warn_once(&format!(
            "could not load certificates from the OS trust store ({why}); using the bundled roots"
        ));
    }
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("gqlcli/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .tls_built_in_webpki_certs(true)
        .tls_built_in_native_certs(false);
    for c in native {
        builder = builder.add_root_certificate(c);
    }
    for (path, origin) in extra_ca_files() {
        let certs = load_ca_file(&path).with_context(|| format!("CA certificate from {origin}"))?;
        for c in certs {
            builder = builder.add_root_certificate(c);
        }
    }
    builder.build().context("cannot build the HTTP client")
}

/// Summary for `doctor`: (level, detail, hint).
pub fn doctor_summary() -> Vec<(&'static str, String, Option<String>)> {
    let mut rows = Vec::new();
    let (native, errors) = native_roots();
    let env_note = {
        let mut v = Vec::new();
        if let Some(f) = std::env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty()) {
            v.push(format!("SSL_CERT_FILE={}", PathBuf::from(f).display()));
        }
        if let Some(d) = std::env::var_os("SSL_CERT_DIR").filter(|v| !v.is_empty()) {
            v.push(format!("SSL_CERT_DIR={}", PathBuf::from(d).display()));
        }
        if v.is_empty() { String::new() } else { format!(" ({})", v.join(", ")) }
    };
    if native.is_empty() {
        let why = if errors.is_empty() { String::new() } else { format!(": {}", errors.join("; ")) };
        rows.push((
            "warn",
            format!("bundled Mozilla roots; OS trust store not loaded{why}{env_note}"),
            Some(
                "for an internal CA use --ca-cert FILE, $GQLCLI_CA_CERT or ca_cert in the endpoint config"
                    .into(),
            ),
        ));
    } else {
        rows.push((
            "ok",
            format!("bundled Mozilla roots + {} from the OS trust store{env_note}", native.len()),
            None,
        ));
    }
    for (path, origin) in extra_ca_files() {
        match load_ca_file(&path) {
            Ok(certs) => rows.push((
                "ok",
                format!("extra CA: {} ({origin}, {} certificate(s))", path.display(), certs.len()),
                None,
            )),
            Err(e) => rows.push(("fail", format!("extra CA: {} ({origin}): {e:#}", path.display()), None)),
        }
    }
    rows
}
