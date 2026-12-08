//! TLS trust: a local HTTPS GraphQL server whose certificate is signed by a throwaway CA.
//! Without that CA the connection must fail; with `--ca-cert`, `$GQLCLI_CA_CERT`, the endpoint's
//! `ca_cert`, or (Linux) `SSL_CERT_FILE` it must succeed.

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, SanType};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

static DIR_ID: AtomicU32 = AtomicU32::new(0);

struct Pki {
    dir: PathBuf,
    ca_pem: String,
    server: Arc<rustls::ServerConfig>,
}

fn pki() -> Pki {
    let dir = std::env::temp_dir().join(format!(
        "gqlcli-tls-e2e-{}-{}",
        std::process::id(),
        DIR_ID.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(rcgen::DnType::CommonName, "gqlcli test internal CA");
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.clone().self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let mut p = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    p.subject_alt_names.push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let key = KeyPair::generate().unwrap();
    let cert = p.signed_by(&key, &issuer).unwrap();

    let chain = vec![rustls::pki_types::CertificateDer::from(cert.der().to_vec())];
    let pk = rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into());
    let server = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(chain, pk).unwrap();
    let ca_pem = ca.pem();
    std::fs::write(dir.join("ca.pem"), &ca_pem).unwrap();
    std::fs::write(dir.join("endpoints.toml"), "").unwrap();
    Pki { dir, ca_pem, server: Arc::new(server) }
}

/// HTTPS server answering every request with a GraphQL JSON body.
fn start_https(cfg: Arc<rustls::ServerConfig>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/graphql", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(tcp) = stream else { break };
            let cfg = cfg.clone();
            std::thread::spawn(move || {
                let Ok(conn) = rustls::ServerConnection::new(cfg) else { return };
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut reader = BufReader::new(&mut tls);
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let l = line.trim_end();
                    if l.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let resp_body = r#"{"data":{"__typename":"Query"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = tls.write_all(resp.as_bytes());
                let _ = tls.flush();
            });
        }
    });
    url
}

fn cmd(p: &Pki, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_gqlcli"));
    c.args(args)
        .env("HOME", &p.dir)
        .env("USERPROFILE", &p.dir)
        .env("XDG_CONFIG_HOME", p.dir.join("xdg"))
        .env("GQLCLI_CONFIG", p.dir.join("endpoints.toml"))
        .env("GQLCLI_CREDENTIALS", p.dir.join("credentials.toml"))
        .env("GQLCLI_CACHE_DIR", p.dir.join("cache"))
        .env("GQLCLI_INTERACTIVE", "0")
        .env_remove("GQLCLI_CA_CERT")
        .env_remove("GQLCLI_ENDPOINT")
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR");
    c
}

fn run(p: &Pki, args: &[&str]) -> Output {
    cmd(p, args).output().unwrap()
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn probe(p: &Pki, url: &str, extra: &[&str]) -> Output {
    let mut args: Vec<&str> = extra.to_vec();
    args.extend(["--url", url, "query", "--no-validate", "{ __typename }"]);
    run(p, &args)
}

#[test]
fn internal_ca_needs_ca_cert_flag_env_or_config() {
    let p = pki();
    let url = start_https(p.server.clone());
    let ca = p.dir.join("ca.pem");
    let ca_s = ca.to_str().unwrap();

    // Without the CA: TLS failure with a hint.
    let o = probe(&p, &url, &[]);
    assert!(!o.status.success(), "{}", text(&o));
    let t = text(&o).to_lowercase();
    assert!(t.contains("certificate"), "{t}");
    assert!(t.contains("--ca-cert"), "hint expected: {t}");

    // --ca-cert
    let o = probe(&p, &url, &["--ca-cert", ca_s]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("__typename"));

    // $GQLCLI_CA_CERT
    let o = cmd(&p, &["--url", &url, "query", "--no-validate", "{ __typename }"])
        .env("GQLCLI_CA_CERT", &ca)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));

    // per-endpoint ca_cert
    std::fs::write(
        p.dir.join("endpoints.toml"),
        format!("[endpoints.internal]\nurl = \"{url}\"\nca_cert = \"{}\"\n", ca_s.replace('\\', "/")),
    )
    .unwrap();
    let o = run(&p, &["-e", "internal", "query", "--no-validate", "{ __typename }"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run(&p, &["-e", "internal", "doctor"]);
    let t = text(&o);
    assert!(t.contains("tls roots") && t.contains("extra CA") && t.contains("config ca_cert"), "{t}");
}

#[cfg(target_os = "linux")]
#[test]
fn ssl_cert_file_is_honoured() {
    let p = pki();
    let url = start_https(p.server.clone());
    let ca = p.dir.join("ca.pem");
    let o = cmd(&p, &["--url", &url, "query", "--no-validate", "{ __typename }"])
        .env("SSL_CERT_FILE", &ca)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));

    // OS trust store + bundled roots are both reported by doctor.
    let o = cmd(&p, &["doctor"]).env("SSL_CERT_FILE", &ca).output().unwrap();
    assert!(text(&o).contains("OS trust store"), "{}", text(&o));
    let _ = &p.ca_pem;
}

#[test]
fn bad_ca_files_are_clear_errors() {
    let p = pki();
    let url = start_https(p.server.clone());
    let o = probe(&p, &url, &["--ca-cert", p.dir.join("missing.pem").to_str().unwrap()]);
    assert!(!o.status.success());
    assert!(text(&o).contains("cannot read CA certificate file"), "{}", text(&o));

    let empty = p.dir.join("empty.pem");
    std::fs::write(&empty, "not a certificate\n").unwrap();
    let o = probe(&p, &url, &["--ca-cert", empty.to_str().unwrap()]);
    assert!(!o.status.success());
    let t = text(&o);
    assert!(t.contains("does not contain a valid CA certificate"), "{t}");
    assert!(!t.contains("hint: the server's TLS certificate"), "no misleading server hint: {t}");
    let _ = &p.ca_pem;
}
