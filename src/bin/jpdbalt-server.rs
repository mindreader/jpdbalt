//! Loopback-only, GET-only JSON API over the dedicated lexicon cache (docs/http-design.md).
//! Requests are bounded before parsing: one request per connection, no bodies.

use anyhow::{bail, Context, Result};
use jpdbalt::query::{self, Error as QueryError};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: jpdbalt-server --sources DIR --cache-dir DIR [--port N] [--keywords-db PATH]\n\
--keywords-db: optional personal keyword store, read per response (default CACHE_DIR/keywords.sqlite)";
const DEFAULT_PORT: u16 = 7457;
const MAX_HEAD: usize = 8 * 1024;
const MAX_TARGET: usize = 2048;
const MAX_HEADERS: usize = 32;
const MAX_PARAMS: usize = 8;
const WORKERS: usize = 4;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Whole-head deadline, so a client trickling bytes cannot hold a worker indefinitely.
const HEAD_DEADLINE: Duration = Duration::from_secs(10);

const MODES: [&str; 5] = ["auto", "meaning", "kanji", "vocabulary", "used-in-kanji"];

#[derive(Debug, PartialEq)]
struct Reply {
    status: u16,
    body: Value,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Reply { status: 200, body }
    }
    fn err(status: u16, message: impl Into<String>) -> Self {
        let code = match status {
            400 => "bad_request",
            404 => "not_found",
            405 => "method_not_allowed",
            _ => "internal",
        };
        Reply { status, body: json!({ "error": code, "message": message.into() }) }
    }
}

#[derive(Debug, PartialEq)]
enum Call {
    Health,
    Lookup { q: String, mode: String, reading: Option<String>, pick: Option<usize>, kanji_reading: Option<String> },
    Entry { seq: i64, spelling: String, reading: String, vocabulary: bool },
}

/// Reads up to the blank line ending the head. `None` means drop the connection silently
/// (timeout, EOF, or I/O error); oversized heads get a 400.
fn read_head(r: &mut impl Read, deadline: Instant) -> Option<Result<Vec<u8>, Reply>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if Instant::now() > deadline {
            return None;
        }
        let n = match r.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => n,
        };
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            buf.truncate(scan_from + i + 4);
            return Some(Ok(buf));
        }
        if buf.len() >= MAX_HEAD {
            return Some(Err(Reply::err(400, "request head too large")));
        }
    }
}

fn host_ok(value: &[u8], port: u16) -> bool {
    let Ok(v) = std::str::from_utf8(value) else { return false };
    let Some((host, p)) = v.trim().rsplit_once(':') else { return false };
    (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")) && p == port.to_string()
}

fn parse_request(head: &[u8], port: u16) -> Result<Call, Reply> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => return Err(Reply::err(400, "malformed request")),
    }
    let mut hosts = req.headers.iter().filter(|h| h.name.eq_ignore_ascii_case("host"));
    match (hosts.next(), hosts.next()) {
        (Some(h), None) if host_ok(h.value, port) => {}
        _ => return Err(Reply::err(400, format!("Host must be 127.0.0.1:{port} or localhost:{port}"))),
    }
    for h in req.headers.iter() {
        let body = h.name.eq_ignore_ascii_case("transfer-encoding")
            || (h.name.eq_ignore_ascii_case("content-length") && h.value != b"0");
        if body {
            return Err(Reply::err(400, "request bodies are not accepted"));
        }
    }
    if req.method != Some("GET") {
        return Err(Reply::err(405, "only GET is allowed"));
    }
    let target = req.path.unwrap_or_default();
    if target.len() > MAX_TARGET {
        return Err(Reply::err(400, format!("request target longer than {MAX_TARGET} bytes")));
    }
    if !target.starts_with('/') || target.contains('#') {
        return Err(Reply::err(400, "request target must be an origin-form path"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let allowed: &[&str] = match path {
        "/healthz" => &[],
        "/v1/lookup" => &["q", "mode", "reading", "pick", "kanji_reading"],
        "/v1/entry" => &["seq", "spelling", "reading", "vocabulary"],
        _ => return Err(Reply::err(404, "no such route")),
    };
    let mut p = parse_query(query, allowed)?;
    match path {
        "/healthz" => Ok(Call::Health),
        "/v1/lookup" => {
            let q = p.remove("q").ok_or_else(|| Reply::err(400, "q is required"))?;
            let mode = p.remove("mode").unwrap_or_else(|| "auto".into());
            if !MODES.contains(&mode.as_str()) {
                return Err(Reply::err(400, format!("mode must be one of {}", MODES.join(", "))));
            }
            let pick = match p.remove("pick") {
                None => None,
                Some(s) => match parse_digits::<usize>(&s) {
                    Some(n) if n >= 1 => Some(n),
                    _ => return Err(Reply::err(400, "pick must be a positive integer")),
                },
            };
            let kanji_reading = p.remove("kanji_reading");
            if kanji_reading.is_some() && mode != "kanji" {
                return Err(Reply::err(400, "kanji_reading is only allowed with mode=kanji"));
            }
            Ok(Call::Lookup { q, mode, reading: p.remove("reading"), pick, kanji_reading })
        }
        _ => {
            let seq = p.remove("seq").ok_or_else(|| Reply::err(400, "seq is required"))?;
            let seq = parse_digits::<i64>(&seq).ok_or_else(|| Reply::err(400, "seq must be a non-negative integer"))?;
            let spelling = p.remove("spelling").ok_or_else(|| Reply::err(400, "spelling is required"))?;
            let reading = p.remove("reading").ok_or_else(|| Reply::err(400, "reading is required"))?;
            let vocabulary = match p.remove("vocabulary").as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(_) => return Err(Reply::err(400, "vocabulary must be true or false")),
            };
            Ok(Call::Entry { seq, spelling, reading, vocabulary })
        }
    }
}

/// Plain ASCII digits only: no sign, whitespace or empty string.
fn parse_digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

fn parse_query(query: &str, allowed: &[&str]) -> Result<HashMap<String, String>, Reply> {
    let mut out = HashMap::new();
    if query.is_empty() {
        return Ok(out);
    }
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            return Err(Reply::err(400, "query parameters must be key=value"));
        };
        let k = percent_decode(k).ok_or_else(|| Reply::err(400, "bad percent-encoding"))?;
        let v = percent_decode(v).ok_or_else(|| Reply::err(400, "bad percent-encoding"))?;
        if !allowed.contains(&k.as_str()) {
            return Err(Reply::err(400, format!("unknown parameter {k:?}")));
        }
        if v.is_empty() || v.chars().any(char::is_control) {
            return Err(Reply::err(400, format!("{k} must be non-empty text")));
        }
        if out.len() >= MAX_PARAMS || out.insert(k.clone(), v).is_some() {
            return Err(Reply::err(400, format!("duplicate parameter {k:?}")));
        }
    }
    Ok(out)
}

/// Strict `application/x-www-form-urlencoded` decoding: `+` is space, `%XX` must be
/// complete hex, and the result must be UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return None;
                }
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn execute(call: Call, conn: &Mutex<Connection>, keywords: &Path) -> Reply {
    if call == Call::Health {
        return Reply::ok(json!({ "status": "ready" }));
    }
    let guard = conn.lock().unwrap_or_else(|e| e.into_inner());
    let conn = &*guard;
    let res = match call {
        Call::Health => unreachable!(),
        Call::Lookup { q, mode, reading, pick, kanji_reading } => {
            query::lookup_json(conn, &q, &mode, reading.as_deref(), pick, kanji_reading.as_deref())
        }
        Call::Entry { seq, spelling, reading, vocabulary } => {
            query::entry_json(conn, seq, &spelling, &reading, vocabulary)
        }
    };
    drop(guard);
    match res {
        // Personal labels are read per response, so edits show without a restart; a
        // present but invalid store fails closed rather than silently falling back.
        Ok(mut v) => match jpdbalt::keywords::apply(keywords, &mut v) {
            Ok(()) => Reply::ok(v),
            Err(e) => {
                eprintln!("keyword store error: {e:#}");
                Reply::err(500, "keyword store unavailable")
            }
        },
        Err(QueryError::BadRequest(m)) => Reply::err(400, m),
        Err(QueryError::NotFound(m)) => Reply::err(404, m),
        Err(QueryError::Internal(e)) => {
            eprintln!("internal error: {e:#}");
            Reply::err(500, "internal error")
        }
    }
}

fn write_reply(w: &mut impl Write, reply: &Reply) -> std::io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let body = serde_json::to_vec(&reply.body)?;
    let allow = if reply.status == 405 { "Allow: GET\r\n" } else { "" };
    let head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{allow}Connection: close\r\n\r\n",
        reply.status,
        body.len()
    );
    w.write_all(head.as_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

fn serve_one(mut stream: TcpStream, port: u16, conn: &Mutex<Connection>, keywords: &Path) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let reply = match read_head(&mut stream, Instant::now() + HEAD_DEADLINE) {
        None => return,
        Some(Err(r)) => r,
        Some(Ok(head)) => match parse_request(&head, port) {
            Ok(call) => execute(call, conn, keywords),
            Err(r) => r,
        },
    };
    let _ = write_reply(&mut stream, &reply);
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let (mut sources, mut cache_dir, mut port, mut keywords) = (None, None, DEFAULT_PORT, None);
    while let Some(a) = args.next() {
        let mut value = || args.next().with_context(|| format!("{a} needs a value\n{USAGE}"));
        match a.as_str() {
            "--sources" => sources = Some(PathBuf::from(value()?)),
            "--cache-dir" => cache_dir = Some(PathBuf::from(value()?)),
            "--keywords-db" => keywords = Some(PathBuf::from(value()?)),
            "--port" => match parse_digits::<u16>(&value()?) {
                Some(p) if p > 0 => port = p,
                _ => bail!("--port needs a number from 1 to 65535\n{USAGE}"),
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => bail!("unexpected argument {a}\n{USAGE}"),
        }
    }
    let (Some(sources), Some(cache_dir)) = (sources, cache_dir) else { bail!("--sources and --cache-dir are required\n{USAGE}") };
    let keywords = Arc::new(keywords.unwrap_or_else(|| cache_dir.join(jpdbalt::keywords::DEFAULT_NAME)));
    let cache = jpdbalt::cache::open(&sources, &cache_dir)?;
    let state = if cache.reused { "reused" } else { "rebuilt" };
    let conn = Arc::new(Mutex::new(cache.conn));
    // Fixed IPv4 loopback; there is deliberately no option to bind anything else.
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("binding 127.0.0.1:{port}"))?;
    eprintln!("jpdbalt-server: cache {state}; keywords from {}; listening on http://127.0.0.1:{port}", keywords.display());
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (listener, conn, keywords) = (listener.try_clone()?, Arc::clone(&conn), Arc::clone(&keywords));
            Ok(std::thread::spawn(move || loop {
                if let Ok((stream, _)) = listener.accept() {
                    serve_one(stream, port, &conn, &keywords);
                }
            }))
        })
        .collect::<std::io::Result<_>>()?;
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jpdbalt-server: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORT: u16 = 7457;

    fn req(target: &str) -> Result<Call, Reply> {
        parse_request(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n\r\n").as_bytes(), PORT)
    }

    fn status(r: Result<Call, Reply>) -> u16 {
        r.err().map_or(200, |r| r.status)
    }

    #[test]
    fn lookup_params_are_typed() {
        assert_eq!(
            req("/v1/lookup?q=%E5%B0%8F&mode=kanji&kanji_reading=%E3%81%97%E3%82%87%E3%81%86").unwrap(),
            Call::Lookup {
                q: "小".into(),
                mode: "kanji".into(),
                reading: None,
                pick: None,
                kanji_reading: Some("しょう".into())
            }
        );
        assert_eq!(
            req("/v1/lookup?q=to+wait&mode=meaning&pick=2").unwrap(),
            Call::Lookup { q: "to wait".into(), mode: "meaning".into(), reading: None, pick: Some(2), kanji_reading: None }
        );
        for bad in [
            "/v1/lookup",
            "/v1/lookup?q=",
            "/v1/lookup?q=a&pick=0",
            "/v1/lookup?q=a&pick=-1",
            "/v1/lookup?q=a&pick=+1",
            "/v1/lookup?q=a&pick=99999999999999999999999",
            "/v1/lookup?q=a&mode=nope",
            "/v1/lookup?q=a&kanji_reading=x",
            "/v1/lookup?q=a&mode=auto&kanji_reading=x",
            "/v1/lookup?q=a&q=b",
            "/v1/lookup?q=a&extra=1",
            "/v1/lookup?q=a&flag",
            "/v1/lookup?q=a&&mode=auto",
            "/v1/lookup?q=%ZZ",
            "/v1/lookup?q=%E5",
            "/v1/lookup?q=%0A",
            "/healthz?x=1",
        ] {
            assert_eq!(status(req(bad)), 400, "{bad}");
        }
    }

    #[test]
    fn entry_params_are_typed() {
        assert_eq!(
            req("/v1/entry?seq=1347870&spelling=%E5%B0%8F&reading=x&vocabulary=true").unwrap(),
            Call::Entry { seq: 1347870, spelling: "小".into(), reading: "x".into(), vocabulary: true }
        );
        for bad in [
            "/v1/entry?seq=1&spelling=a",
            "/v1/entry?seq=x&spelling=a&reading=b",
            "/v1/entry?seq=1&spelling=a&reading=b&vocabulary=1",
            "/v1/entry?seq=1&spelling=a&reading=b&pick=1",
        ] {
            assert_eq!(status(req(bad)), 400, "{bad}");
        }
    }

    #[test]
    fn routes_methods_and_targets() {
        assert_eq!(req("/healthz").unwrap(), Call::Health);
        assert_eq!(status(req("/")), 404);
        assert_eq!(status(req("/v1/lookup/")), 404);
        assert_eq!(status(req("/v1/%6Cookup?q=a")), 404);
        assert_eq!(status(req("http://127.0.0.1:7457/healthz")), 400);
        assert_eq!(status(req(&format!("/v1/lookup?q={}", "a".repeat(MAX_TARGET)))), 400);
        for m in ["POST", "PUT", "DELETE", "HEAD", "OPTIONS"] {
            let r = parse_request(format!("{m} /healthz HTTP/1.1\r\nHost: localhost:{PORT}\r\n\r\n").as_bytes(), PORT);
            assert_eq!(status(r), 405, "{m}");
        }
        let body = format!("GET /healthz HTTP/1.1\r\nHost: localhost:{PORT}\r\nContent-Length: 3\r\n\r\n");
        assert_eq!(status(parse_request(body.as_bytes(), PORT)), 400);
        let chunked = format!("GET /healthz HTTP/1.1\r\nHost: localhost:{PORT}\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert_eq!(status(parse_request(chunked.as_bytes(), PORT)), 400);
        assert_eq!(status(parse_request(b"garbage\r\n\r\n", PORT)), 400);
    }

    #[test]
    fn host_must_be_loopback_on_bound_port() {
        let with = |hosts: &str| parse_request(format!("GET /healthz HTTP/1.1\r\n{hosts}\r\n").as_bytes(), PORT);
        for good in ["Host: 127.0.0.1:7457\r\n", "Host: localhost:7457\r\n", "Host: LocalHost:7457\r\n"] {
            assert_eq!(with(good).unwrap(), Call::Health, "{good}");
        }
        for bad in [
            "",
            "Host: 127.0.0.1\r\n",
            "Host: localhost\r\n",
            "Host: 127.0.0.1:7458\r\n",
            "Host: evil.example:7457\r\n",
            "Host: localhost.evil.example:7457\r\n",
            "Host: [::1]:7457\r\n",
            "Host: 0.0.0.0:7457\r\n",
            "Host: 127.0.0.1:07457\r\n",
            "Host: 127.0.0.1:7457\r\nHost: 127.0.0.1:7457\r\n",
        ] {
            assert_eq!(status(with(bad)), 400, "{bad:?}");
        }
        // Host is checked before the method so rebinding probes learn nothing.
        let post = parse_request(b"POST /healthz HTTP/1.1\r\nHost: evil.example:7457\r\n\r\n", PORT);
        assert_eq!(status(post), 400);
    }

    #[test]
    fn head_reading_is_bounded() {
        let far = Instant::now() + Duration::from_secs(60);
        let ok = b"GET /healthz HTTP/1.1\r\nHost: localhost:7457\r\n\r\ntrailing";
        let head = read_head(&mut &ok[..], far).unwrap().unwrap();
        assert!(head.ends_with(b"\r\n\r\n") && !head.ends_with(b"trailing"));
        let huge = [b'a'; MAX_HEAD * 4];
        assert_eq!(read_head(&mut &huge[..], far).unwrap().unwrap_err().status, 400);
        assert!(read_head(&mut &b"GET / HTTP/1.1\r\n"[..], far).is_none(), "EOF before head end");
        assert!(read_head(&mut &ok[..], Instant::now() - Duration::from_secs(1)).is_none());
        let many: String = (0..MAX_HEADERS + 1).map(|i| format!("X-{i}: y\r\n")).collect();
        let r = parse_request(format!("GET /healthz HTTP/1.1\r\nHost: localhost:7457\r\n{many}\r\n").as_bytes(), PORT);
        assert_eq!(status(r), 400);
    }

    #[test]
    fn replies_are_json_without_cors() {
        let mut out = Vec::new();
        write_reply(&mut out, &Reply::err(405, "only GET is allowed")).unwrap();
        let text = String::from_utf8(out).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        assert!(head.contains("Allow: GET") && head.contains("Content-Type: application/json"));
        assert!(!head.to_ascii_lowercase().contains("access-control"));
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v, json!({"error": "method_not_allowed", "message": "only GET is allowed"}));
    }
}
