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

const USAGE: &str = "usage: jpdbalt-server --sources DIR --cache-dir DIR [--port N] [--keywords-db PATH] [--keyword-token-file PATH]\n\
--keywords-db: optional personal keyword store, read per response (default CACHE_DIR/keywords.sqlite)\n\
--keyword-token-file: enables bearer-authenticated /v1/keywords editing (off by default)";
const DEFAULT_PORT: u16 = 7457;
const MAX_HEAD: usize = 8 * 1024;
const MAX_TARGET: usize = 2048;
const MAX_HEADERS: usize = 32;
const MAX_PARAMS: usize = 8;
const WORKERS: usize = 4;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Whole-head deadline, so a client trickling bytes cannot hold a worker indefinitely.
const HEAD_DEADLINE: Duration = Duration::from_secs(10);

/// Largest accepted `PUT /v1/keywords` body.
const MAX_LABEL_BODY: usize = 512;
/// Whole-body deadline after the head, like [`HEAD_DEADLINE`].
const BODY_DEADLINE: Duration = Duration::from_secs(10);
const MIN_TOKEN_CHARS: usize = 32;
const MAX_TOKEN_FILE: u64 = 1024;
const KEYWORDS_ALLOW: &str = "GET, PUT, DELETE";

const MODES: [&str; 5] = ["auto", "meaning", "kanji", "vocabulary", "used-in-kanji"];

#[derive(Debug, PartialEq)]
struct Reply {
    status: u16,
    body: Value,
    /// `Allow` value sent with 405.
    allow: &'static str,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Reply { status: 200, body, allow: "GET" }
    }
    fn err(status: u16, message: impl Into<String>) -> Self {
        let code = match status {
            400 => "bad_request",
            404 => "not_found",
            401 => "unauthorized",
            405 => "method_not_allowed",
            _ => "internal",
        };
        Reply { status, body: json!({ "error": code, "message": message.into() }), allow: "GET" }
    }
}

/// SHA-256 of the configured bearer token. Presented tokens are hashed and compared
/// in constant time, so neither content nor length leaks through timing.
struct Token([u8; 32]);

fn digest(b: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(b).into()
}

/// The token file holds exactly one base64url token (at least 32 characters, no
/// padding), optionally followed by one LF. Anything else fails startup; the error
/// never echoes file contents.
fn load_token(path: &Path) -> Result<Token> {
    let bad = || anyhow::anyhow!("{} must hold one base64url token of at least {MIN_TOKEN_CHARS} characters", path.display());
    let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut raw = Vec::new();
    f.take(MAX_TOKEN_FILE + 1).read_to_end(&mut raw).with_context(|| format!("reading {}", path.display()))?;
    if raw.len() as u64 > MAX_TOKEN_FILE {
        return Err(bad());
    }
    let t = raw.strip_suffix(b"\n").unwrap_or(&raw);
    if t.len() < MIN_TOKEN_CHARS || !t.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_') {
        return Err(bad());
    }
    Ok(Token(digest(t)))
}

/// Exactly one `Authorization: Bearer <token>` header carrying the configured token.
fn bearer_ok(headers: &[httparse::Header], token: &Token) -> bool {
    let mut auth = headers.iter().filter(|h| h.name.eq_ignore_ascii_case("authorization"));
    let (Some(h), None) = (auth.next(), auth.next()) else { return false };
    let v = h.value;
    if v.len() < 7 || !v[..7].eq_ignore_ascii_case(b"bearer ") {
        return false;
    }
    let presented = digest(&v[7..]);
    presented.iter().zip(token.0.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[derive(Debug, PartialEq)]
enum Call {
    Health,
    Lookup { q: String, mode: String, reading: Option<String>, pick: Option<usize>, kanji_reading: Option<String> },
    Entry { seq: i64, spelling: String, reading: String, vocabulary: bool },
    KeywordGet { glyph: String },
    /// The label body (`len` bytes) is read after parsing.
    KeywordPut { glyph: String, len: usize },
    KeywordDelete { glyph: String },
}

/// Request head and the bytes already read past it (the start of a body).
type Head = (Vec<u8>, Vec<u8>);

/// Reads up to the blank line ending the head. `None` means drop the connection silently
/// (timeout, EOF, or I/O error); oversized heads get a 400.
fn read_head(r: &mut impl Read, deadline: Instant) -> Option<Result<Head, Reply>> {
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
            let rest = buf.split_off(scan_from + i + 4);
            // The limit applies to the head itself, even when its end arrives in one chunk.
            if buf.len() > MAX_HEAD {
                return Some(Err(Reply::err(400, "request head too large")));
            }
            return Some(Ok((buf, rest)));
        }
        if buf.len() > MAX_HEAD {
            return Some(Err(Reply::err(400, "request head too large")));
        }
    }
}

fn host_ok(value: &[u8], port: u16) -> bool {
    let Ok(v) = std::str::from_utf8(value) else { return false };
    let Some((host, p)) = v.trim().rsplit_once(':') else { return false };
    (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")) && p == port.to_string()
}

/// Reads exactly `len` body bytes, starting with `rest` (bytes already read past the
/// head). More bytes than declared, a short body or a missed deadline is a 400. The
/// deadline is checked between reads and once complete; a single blocked read is
/// bounded by the socket timeout.
fn read_body(r: &mut impl Read, mut rest: Vec<u8>, len: usize, deadline: Instant) -> Result<Vec<u8>, Reply> {
    if rest.len() > len {
        return Err(Reply::err(400, "request has more bytes than Content-Length"));
    }
    let have = rest.len();
    rest.resize(len, 0);
    let mut have = have;
    while have < len {
        if Instant::now() > deadline {
            return Err(Reply::err(400, "request body timed out"));
        }
        match r.read(&mut rest[have..]) {
            Ok(0) | Err(_) => return Err(Reply::err(400, "request body shorter than Content-Length")),
            Ok(n) => have += n,
        }
    }
    if Instant::now() > deadline {
        return Err(Reply::err(400, "request body timed out"));
    }
    Ok(rest)
}

/// `text/plain`, optionally with `charset=utf-8` (case-insensitive).
fn plain_text(v: &[u8]) -> bool {
    let Ok(v) = std::str::from_utf8(v) else { return false };
    let mut parts = v.split(';').map(str::trim);
    if !parts.next().is_some_and(|t| t.eq_ignore_ascii_case("text/plain")) {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, _) => true,
        (Some(p), None) => p.eq_ignore_ascii_case("charset=utf-8"),
        _ => false,
    }
}

/// `/v1/keywords`: 404 unless enabled, then method, bearer, framing and parameters,
/// in that order; nothing is read or written before all of them pass.
fn parse_keywords(req: &httparse::Request, token: Option<&Token>) -> Result<Call, Reply> {
    let Some(token) = token else { return Err(Reply::err(404, "no such route")) };
    let method = req.method.unwrap_or_default();
    if !matches!(method, "GET" | "PUT" | "DELETE") {
        let mut r = Reply::err(405, "only GET, PUT and DELETE are allowed");
        r.allow = KEYWORDS_ALLOW;
        return Err(r);
    }
    if !bearer_ok(req.headers, token) {
        return Err(Reply::err(401, "a valid bearer token is required"));
    }
    let named = |n: &'static str| req.headers.iter().filter(move |h| h.name.eq_ignore_ascii_case(n));
    if named("transfer-encoding").next().is_some() {
        return Err(Reply::err(400, "Transfer-Encoding is not accepted"));
    }
    let lengths: Vec<&[u8]> = named("content-length").map(|h| h.value).collect();
    let len = if method == "PUT" {
        let [v] = lengths[..] else { return Err(Reply::err(400, "PUT needs exactly one Content-Length")) };
        let n = std::str::from_utf8(v)
            .ok()
            .filter(|s| s.len() <= 6)
            .and_then(parse_digits::<usize>)
            .ok_or_else(|| Reply::err(400, "Content-Length must be a decimal number"))?;
        if n > MAX_LABEL_BODY {
            return Err(Reply::err(400, format!("label body longer than {MAX_LABEL_BODY} bytes")));
        }
        let mut types = named("content-type");
        match (types.next(), types.next()) {
            (Some(t), None) if plain_text(t.value) => {}
            _ => return Err(Reply::err(400, "Content-Type must be text/plain; charset=utf-8")),
        }
        n
    } else {
        if lengths.len() > 1 || lengths.iter().any(|v| *v != b"0") {
            return Err(Reply::err(400, "request bodies are not accepted"));
        }
        0
    };
    let target = req.path.unwrap_or_default();
    if target.len() > MAX_TARGET || target.contains('#') {
        return Err(Reply::err(400, "request target must be an origin-form path"));
    }
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let mut p = parse_query(query, &["glyph"])?;
    let glyph = p.remove("glyph").ok_or_else(|| Reply::err(400, "glyph is required"))?;
    if jpdbalt::keywords::validate_glyph(&glyph).is_err() {
        return Err(Reply::err(400, "glyph must be one kanji or radical"));
    }
    Ok(match method {
        "GET" => Call::KeywordGet { glyph },
        "PUT" => Call::KeywordPut { glyph, len },
        _ => Call::KeywordDelete { glyph },
    })
}

fn parse_request(head: &[u8], port: u16, token: Option<&Token>) -> Result<Call, Reply> {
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
    if req.path.is_some_and(|t| t.split('?').next() == Some("/v1/keywords")) {
        return parse_keywords(&req, token);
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
        Call::Health | Call::KeywordGet { .. } | Call::KeywordPut { .. } | Call::KeywordDelete { .. } => unreachable!(),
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

/// Keyword calls, after authentication and validation. `label` is the validated
/// (trimmed) PUT body. Store errors are logged without request content.
fn execute_keyword(call: Call, label: Option<String>, store: &Path) -> Reply {
    use jpdbalt::keywords as kw;
    let res = match call {
        Call::KeywordGet { glyph } => kw::get(store, &glyph).map(|l| (glyph, l)),
        Call::KeywordPut { glyph, .. } => {
            let label = label.expect("validated PUT label");
            kw::set(store, &glyph, &label).map(|()| (glyph, Some(label)))
        }
        // Idempotent: an absent store already has no label.
        Call::KeywordDelete { glyph } => {
            kw::present(store).and_then(|p| if p { kw::reset(store, &glyph).map(|_| ()) } else { Ok(()) }).map(|()| (glyph, None))
        }
        _ => unreachable!(),
    };
    match res {
        Ok((glyph, label)) => Reply::ok(json!({ "glyph": glyph, "label": label })),
        Err(e) => {
            eprintln!("keyword store error: {e:#}");
            Reply::err(500, "keyword store unavailable")
        }
    }
}

fn write_reply(w: &mut impl Write, reply: &Reply) -> std::io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let body = serde_json::to_vec(&reply.body)?;
    let allow = match reply.status {
        405 => format!("Allow: {}\r\n", reply.allow),
        401 => "WWW-Authenticate: Bearer\r\n".to_string(),
        _ => String::new(),
    };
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

fn serve_one(mut stream: TcpStream, port: u16, conn: &Mutex<Connection>, keywords: &Path, token: Option<&Token>) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let reply = match read_head(&mut stream, Instant::now() + HEAD_DEADLINE) {
        None => return,
        Some(Err(r)) => r,
        Some(Ok((head, rest))) => match parse_request(&head, port, token) {
            Ok(Call::KeywordPut { glyph, len }) => {
                match read_body(&mut stream, rest, len, Instant::now() + BODY_DEADLINE).and_then(|b| put_label(&b)) {
                    Ok(label) => execute_keyword(Call::KeywordPut { glyph, len }, Some(label), keywords),
                    Err(r) => r,
                }
            }
            Ok(call @ (Call::KeywordGet { .. } | Call::KeywordDelete { .. })) => execute_keyword(call, None, keywords),
            Ok(call) => execute(call, conn, keywords),
            Err(r) => r,
        },
    };
    let _ = write_reply(&mut stream, &reply);
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// A PUT body as a store label: UTF-8, then the store's label rules (static messages).
fn put_label(body: &[u8]) -> Result<String, Reply> {
    let text = std::str::from_utf8(body).map_err(|_| Reply::err(400, "label must be UTF-8 text"))?;
    jpdbalt::keywords::validate_label(text).map_err(|e| Reply::err(400, e.to_string()))
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let (mut sources, mut cache_dir, mut port, mut keywords) = (None, None, DEFAULT_PORT, None);
    let mut token_file = None;
    while let Some(a) = args.next() {
        let mut value = || args.next().with_context(|| format!("{a} needs a value\n{USAGE}"));
        match a.as_str() {
            "--sources" => sources = Some(PathBuf::from(value()?)),
            "--cache-dir" => cache_dir = Some(PathBuf::from(value()?)),
            "--keywords-db" => keywords = Some(PathBuf::from(value()?)),
            "--keyword-token-file" => token_file = Some(PathBuf::from(value()?)),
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
    // Validated before the cache is touched, so a bad token file fails closed early.
    let token = Arc::new(token_file.as_deref().map(load_token).transpose()?);
    let cache = jpdbalt::cache::open(&sources, &cache_dir)?;
    let state = if cache.reused { "reused" } else { "rebuilt" };
    let conn = Arc::new(Mutex::new(cache.conn));
    // Fixed IPv4 loopback; there is deliberately no option to bind anything else.
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("binding 127.0.0.1:{port}"))?;
    let editing = if token.is_some() { "editing enabled" } else { "editing disabled" };
    eprintln!(
        "jpdbalt-server: cache {state}; keywords from {} ({editing}); listening on http://127.0.0.1:{port}",
        keywords.display()
    );
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (listener, conn, keywords, token) =
                (listener.try_clone()?, Arc::clone(&conn), Arc::clone(&keywords), Arc::clone(&token));
            Ok(std::thread::spawn(move || loop {
                if let Ok((stream, _)) = listener.accept() {
                    serve_one(stream, port, &conn, &keywords, token.as_ref().as_ref());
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
        parse_request(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n\r\n").as_bytes(), PORT, None)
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
            let r = parse_request(format!("{m} /healthz HTTP/1.1\r\nHost: localhost:{PORT}\r\n\r\n").as_bytes(), PORT, None);
            assert_eq!(status(r), 405, "{m}");
        }
        let body = format!("GET /healthz HTTP/1.1\r\nHost: localhost:{PORT}\r\nContent-Length: 3\r\n\r\n");
        assert_eq!(status(parse_request(body.as_bytes(), PORT, None)), 400);
        let chunked = format!("GET /healthz HTTP/1.1\r\nHost: localhost:{PORT}\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert_eq!(status(parse_request(chunked.as_bytes(), PORT, None)), 400);
        assert_eq!(status(parse_request(b"garbage\r\n\r\n", PORT, None)), 400);
    }

    #[test]
    fn host_must_be_loopback_on_bound_port() {
        let with = |hosts: &str| parse_request(format!("GET /healthz HTTP/1.1\r\n{hosts}\r\n").as_bytes(), PORT, None);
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
        let post = parse_request(b"POST /healthz HTTP/1.1\r\nHost: evil.example:7457\r\n\r\n", PORT, None);
        assert_eq!(status(post), 400);
    }

    #[test]
    fn head_reading_is_bounded() {
        let far = Instant::now() + Duration::from_secs(60);
        let ok = b"GET /healthz HTTP/1.1\r\nHost: localhost:7457\r\n\r\ntrailing";
        let (head, rest) = read_head(&mut &ok[..], far).unwrap().unwrap();
        assert!(head.ends_with(b"\r\n\r\n") && rest == b"trailing");
        let huge = [b'a'; MAX_HEAD * 4];
        assert_eq!(read_head(&mut &huge[..], far).unwrap().unwrap_err().status, 400);
        // A delimiter in the same chunk that crosses the limit does not admit the head.
        let pad = |n: usize| {
            let mut v = b"GET /healthz HTTP/1.1\r\nHost: localhost:7457\r\nX: ".to_vec();
            v.resize(n - 4, b'a');
            v.extend_from_slice(b"\r\n\r\n");
            v
        };
        let mut at_limit = &pad(MAX_HEAD)[..];
        assert_eq!(read_head(&mut at_limit, far).unwrap().unwrap().0.len(), MAX_HEAD);
        // 1000-byte reads: 8000 bytes are under the limit, and the next read carries the
        // delimiter of an 8500-byte head.
        struct Capped<'a>(&'a [u8]);
        impl Read for Capped<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(b.len()).min(1000);
                b[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        assert_eq!(read_head(&mut Capped(&pad(8500)), far).unwrap().unwrap_err().status, 400);
        assert_eq!(read_head(&mut Capped(&pad(MAX_HEAD)), far).unwrap().unwrap().0.len(), MAX_HEAD);
        assert!(read_head(&mut &b"GET / HTTP/1.1\r\n"[..], far).is_none(), "EOF before head end");
        assert!(read_head(&mut &ok[..], Instant::now() - Duration::from_secs(1)).is_none());
        let many: String = (0..MAX_HEADERS + 1).map(|i| format!("X-{i}: y\r\n")).collect();
        let r = parse_request(format!("GET /healthz HTTP/1.1\r\nHost: localhost:7457\r\n{many}\r\n").as_bytes(), PORT, None);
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

    const TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUvWxYz012345-_";

    fn kw(method: &str, target: &str, extra: &str, token: Option<&Token>) -> Result<Call, Reply> {
        let head = format!("{method} {target} HTTP/1.1\r\nHost: localhost:{PORT}\r\n{extra}\r\n");
        parse_request(head.as_bytes(), PORT, token)
    }

    fn bearer() -> String {
        format!("Authorization: Bearer {TOKEN}\r\n")
    }

    #[test]
    fn token_file_is_strict() {
        let dir = std::env::temp_dir().join(format!("jpdbalt-token-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t");
        let load = |bytes: &[u8]| {
            std::fs::write(&f, bytes).unwrap();
            load_token(&f)
        };
        assert!(load(TOKEN.as_bytes()).is_ok() && load(format!("{TOKEN}\n").as_bytes()).is_ok());
        for bad in [
            &b""[..], b"\n", &TOKEN.as_bytes()[..31], format!("{TOKEN}\n\n").as_bytes(), format!("{TOKEN}\r\n").as_bytes(),
            format!(" {TOKEN}").as_bytes(), format!("{TOKEN}=").as_bytes(), format!("{TOKEN}+/").as_bytes(),
            format!("{TOKEN}\n{TOKEN}").as_bytes(), &[b'a'; 2000][..],
        ] {
            let e = load(bad).err().expect("must fail");
            assert!(!format!("{e:#}").contains("AbCd"), "error must not echo the token");
        }
        assert!(load_token(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keywords_route_auth_and_framing() {
        let t = Token(digest(TOKEN.as_bytes()));
        let tok = Some(&t);
        let b = bearer();
        let put = |extra: &str| kw("PUT", "/v1/keywords?glyph=%E6%99%82", extra, tok);
        // Disabled: indistinguishable from an unknown route, for every method.
        for m in ["GET", "PUT", "DELETE", "POST"] {
            assert_eq!(status(kw(m, "/v1/keywords?glyph=%E6%99%82", &b, None)), 404, "{m}");
        }
        assert_eq!(kw("GET", "/v1/keywords?glyph=%E6%99%82", &b, tok).unwrap(), Call::KeywordGet { glyph: "時".into() });
        assert_eq!(kw("DELETE", "/v1/keywords?glyph=%E6%99%82", &b, tok).unwrap(), Call::KeywordDelete { glyph: "時".into() });
        let ok = format!("{b}Content-Type: text/plain; charset=UTF-8\r\nContent-Length: 5\r\n");
        assert_eq!(put(&ok).unwrap(), Call::KeywordPut { glyph: "時".into(), len: 5 });
        assert_eq!(put(&format!("{b}Content-Type: text/plain\r\nContent-Length: 0\r\n")).unwrap(), Call::KeywordPut { glyph: "時".into(), len: 0 });
        // Bearer: exactly one header, exact token, Bearer scheme; no cookie or query auth.
        for auth in [
            String::new(),
            format!("Authorization: Bearer {TOKEN}x\r\n"),
            format!("Authorization: Bearer {}\r\n", &TOKEN[..33]),
            format!("Authorization: Basic {TOKEN}\r\n"),
            format!("Authorization: Bearer  {TOKEN}\r\n"),
            format!("{b}{b}"),
            format!("Cookie: token={TOKEN}\r\n"),
        ] {
            assert_eq!(status(kw("GET", "/v1/keywords?glyph=%E6%99%82", &auth, tok)), 401, "{auth:?}");
            assert_eq!(status(put(&format!("{auth}Content-Type: text/plain\r\nContent-Length: 1\r\n"))), 401, "{auth:?}");
        }
        assert_eq!(status(kw("GET", &format!("/v1/keywords?glyph=%E6%99%82&token={TOKEN}"), "", tok)), 401);
        assert_eq!(status(kw("GET", "/v1/keywords?glyph=%E6%99%82", &format!("authorization: bearer {TOKEN}\r\n"), tok)), 200);
        // Methods.
        for m in ["POST", "HEAD", "OPTIONS", "PATCH"] {
            let r = kw(m, "/v1/keywords?glyph=%E6%99%82", &b, tok).unwrap_err();
            assert_eq!((r.status, r.allow), (405, KEYWORDS_ALLOW), "{m}");
        }
        // Framing.
        for bad in [
            format!("{b}Content-Type: text/plain\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: 5\r\nContent-Length: 5\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: +5\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: 5 \r\nX: y\r\n").replace("5 ", "5,5"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: 0x5\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: 513\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: 99999999999999999999\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n"),
            format!("{b}Content-Type: text/plain\r\nTransfer-Encoding: chunked\r\n"),
            format!("{b}Content-Type: text/plain\r\nTransfer-Encoding: identity\r\n"),
            format!("{b}Content-Length: 5\r\n"),
            format!("{b}Content-Type: application/json\r\nContent-Length: 5\r\n"),
            format!("{b}Content-Type: text/plain; charset=latin1\r\nContent-Length: 5\r\n"),
            format!("{b}Content-Type: text/plain\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n"),
        ] {
            assert_eq!(status(put(&bad)), 400, "{bad:?}");
        }
        for m in ["GET", "DELETE"] {
            assert_eq!(status(kw(m, "/v1/keywords?glyph=%E6%99%82", &format!("{b}Content-Length: 0\r\n"), tok)), 200);
            let twice = format!("{b}Content-Length: 0\r\nContent-Length: 0\r\n");
            assert_eq!(status(kw(m, "/v1/keywords?glyph=%E6%99%82", &twice, tok)), 400, "{m} repeated Content-Length");
            assert_eq!(status(kw(m, "/v1/keywords?glyph=%E6%99%82", &format!("{b}Content-Length: 3\r\n"), tok)), 400);
            assert_eq!(status(kw(m, "/v1/keywords?glyph=%E6%99%82", &format!("{b}Transfer-Encoding: chunked\r\n"), tok)), 400);
        }
        // Parameters.
        for q in ["", "?glyph=", "?glyph=ab", "?glyph=%E3%81%95", "?glyph=%E6%99%82&glyph=%E6%99%82", "?glyph=%E6%99%82&x=1", "?g=%E6%99%82", "?glyph=%E6%99%82#f"] {
            assert_eq!(status(kw("GET", &format!("/v1/keywords{q}"), &b, tok)), 400, "{q}");
        }
        // Other routes keep their GET-only, bodiless rules even when editing is enabled.
        assert_eq!(status(kw("PUT", "/v1/lookup?q=a", &b, tok)), 405);
        assert_eq!(status(kw("GET", "/v1/lookup?q=a", &format!("{b}Content-Length: 2\r\n"), tok)), 400);
        // Host is still checked first.
        let evil = format!("GET /v1/keywords?glyph=%E6%99%82 HTTP/1.1\r\nHost: evil.example:{PORT}\r\n{b}\r\n");
        assert_eq!(status(parse_request(evil.as_bytes(), PORT, tok)), 400);
    }

    #[test]
    fn body_uses_buffered_bytes_and_exact_length() {
        let far = Instant::now() + Duration::from_secs(60);
        let raw = b"PUT /v1/keywords?glyph=x HTTP/1.1\r\nHost: localhost:7457\r\n\r\nhel";
        let (_, rest) = read_head(&mut &raw[..], far).unwrap().unwrap();
        assert_eq!(rest, b"hel");
        assert_eq!(read_body(&mut &b"lo"[..], rest.clone(), 5, far).unwrap(), b"hello");
        // Only declared bytes are consumed; later bytes stay unread.
        let mut tail = &b"lo-extra"[..];
        assert_eq!(read_body(&mut tail, rest.clone(), 5, far).unwrap(), b"hello");
        assert_eq!(tail, b"-extra");
        assert_eq!(read_body(&mut &b""[..], b"hello!".to_vec(), 5, far).unwrap_err().status, 400);
        assert_eq!(read_body(&mut &b"l"[..], rest.clone(), 5, far).unwrap_err().status, 400);
        assert_eq!(read_body(&mut &b"lo"[..], rest.clone(), 5, Instant::now() - Duration::from_secs(1)).unwrap_err().status, 400);
        // Completing the body after the deadline still fails, even from buffered bytes.
        assert_eq!(read_body(&mut &b""[..], b"hello".to_vec(), 5, Instant::now() - Duration::from_secs(1)).unwrap_err().status, 400);
        struct Slow<'a>(&'a [u8]);
        impl Read for Slow<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(50));
                let n = self.0.len().min(b.len());
                b[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let soon = Instant::now() + Duration::from_millis(10);
        assert_eq!(read_body(&mut Slow(b"lo"), rest, 5, soon).unwrap_err().status, 400, "last read ends after the deadline");
        assert_eq!(put_label(b"  o'clock \n").unwrap(), "o'clock");
        for bad in [&b"\xff"[..], b"", b"  ", b"MISSING", b"???", b"a\x1bb"] {
            assert_eq!(put_label(bad).unwrap_err().status, 400);
        }
        let mut out = Vec::new();
        write_reply(&mut out, &Reply::err(401, "a valid bearer token is required")).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 401 Unauthorized\r\n") && text.contains("WWW-Authenticate: Bearer\r\n"));
        assert!(text.contains("Cache-Control: no-store"));
    }

    #[test]
    fn keyword_store_lifecycle() {
        let dir = std::env::temp_dir().join(format!("jpdbalt-kwapi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("keywords.sqlite");
        let g = || "時".to_string();
        let run = |call, label: Option<&str>| execute_keyword(call, label.map(str::to_string), &store);
        let body = |r: Reply| (r.status, r.body);
        // Missing store: GET and DELETE are null, and DELETE creates nothing.
        assert_eq!(body(run(Call::KeywordGet { glyph: g() }, None)), (200, json!({"glyph": "時", "label": null})));
        assert_eq!(body(run(Call::KeywordDelete { glyph: g() }, None)), (200, json!({"glyph": "時", "label": null})));
        assert!(!store.exists());
        // First PUT creates the store; later PUTs edit it.
        assert_eq!(body(run(Call::KeywordPut { glyph: g(), len: 1 }, Some("hour"))), (200, json!({"glyph": "時", "label": "hour"})));
        assert_eq!(body(run(Call::KeywordPut { glyph: g(), len: 1 }, Some("o'clock"))).1["label"], "o'clock");
        assert_eq!(jpdbalt::keywords::get(&store, "時").unwrap().as_deref(), Some("o'clock"));
        assert_eq!(body(run(Call::KeywordDelete { glyph: g() }, None)).1["label"], Value::Null);
        assert_eq!(body(run(Call::KeywordDelete { glyph: g() }, None)).0, 200, "idempotent");
        assert_eq!(jpdbalt::keywords::get(&store, "時").unwrap(), None);
        // A present but invalid store fails with a static 500 and is left as is.
        let bad = dir.join("bad.sqlite");
        std::fs::write(&bad, b"garbage").unwrap();
        for call in [Call::KeywordGet { glyph: g() }, Call::KeywordPut { glyph: g(), len: 1 }, Call::KeywordDelete { glyph: g() }] {
            let r = execute_keyword(call, Some("x".into()), &bad);
            assert_eq!((r.status, r.body), (500, json!({"error": "internal", "message": "keyword store unavailable"})));
        }
        assert_eq!(std::fs::read(&bad).unwrap(), b"garbage");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
