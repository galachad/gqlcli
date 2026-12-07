//! Test helper: a "browser" that GETs a plain-HTTP URL and follows redirects.
//! Used by the OAuth end-to-end tests via `GQLCLI_BROWSER`.

use std::io::{Read, Write};
use std::net::TcpStream;

fn get(url: &str) -> Result<(u16, Option<String>), String> {
    let rest = url.strip_prefix("http://").ok_or("only http:// is supported")?;
    let (host, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let mut s = TcpStream::connect(host).map_err(|e| e.to_string())?;
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    let status = buf
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or("bad response")?;
    let location = buf
        .lines()
        .take_while(|l| !l.is_empty())
        .find_map(|l| l.strip_prefix("Location: ").or_else(|| l.strip_prefix("location: ")))
        .map(|l| l.trim().to_string());
    Ok((status, location))
}

fn main() {
    let mut url = std::env::args().nth(1).expect("usage: fake_browser URL");
    for _ in 0..5 {
        match get(&url) {
            Ok((status, Some(next))) if (300..400).contains(&status) => url = next,
            Ok(_) => return,
            Err(e) => {
                eprintln!("fake_browser: {e}");
                std::process::exit(1);
            }
        }
    }
}
