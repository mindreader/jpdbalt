//! `keywords --server URL get|set|reset`: the authenticated `/v1/keywords` client.
//!
//! The bearer comes only from the private file named by `JPDBALT_KEYWORD_TOKEN_FILE`
//! and reaches curl only on stdin (`--header @-`), never argv or environment. A `set`
//! label travels in a private 0600 temp file outside the working tree. Only verified
//! HTTPS, or plain HTTP to a literal loopback address, is accepted; redirects, retries,
//! proxies and `.curlrc` are never used. Errors are fixed strings: neither curl's
//! output nor server messages reach the terminal, and the token never appears.

use super::{curl_failure, sanitize, validate_base};
use crate::keywords::{validate_glyph, validate_label};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

pub const TOKEN_ENV: &str = "JPDBALT_KEYWORD_TOKEN_FILE";
pub const MIN_TOKEN_CHARS: usize = 32;
const MAX_TOKEN_CHARS: usize = 1024;
/// Keyword replies are one small JSON object.
pub const MAX_RESPONSE: usize = 64 << 10;
const CONNECT_TIMEOUT_SECS: &str = "5";
const TOTAL_TIMEOUT_SECS: &str = "20";

/// A validated keyword server base URL.
#[derive(Debug, Clone, PartialEq)]
pub struct Base {
    pub url: String,
    https: bool,
}

/// The general `--server` rules plus: HTTPS, or HTTP only to literal 127.0.0.0/8 or
/// `[::1]` (not `localhost`, whose resolution is outside our control).
pub fn validate_keyword_base(url: &str) -> Result<Base> {
    let url = validate_base(url)?;
    if url.starts_with("https://") {
        return Ok(Base { url, https: true });
    }
    let authority = url["http://".len()..].split('/').next().unwrap_or("");
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (h, p) = rest.split_once(']').unwrap_or((rest, "!"));
            (h.parse::<Ipv6Addr>().is_ok_and(|a| a.is_loopback()), p)
        }
        None => {
            let (h, p) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
            (h.parse::<Ipv4Addr>().is_ok_and(|a| a.is_loopback()), p)
        }
    };
    let port_ok = port.is_empty() || port.strip_prefix(':').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    ensure!(
        host && port_ok,
        "keyword editing needs https://, or http:// only to a literal loopback address such as http://127.0.0.1:7457"
    );
    Ok(Base { url, https: false })
}

/// The bearer secret. Debug output is redacted.
pub struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

/// Reads the token file: a regular non-symlink file with no group/other permission
/// bits, holding one base64url token of at least [`MIN_TOKEN_CHARS`] characters and an
/// optional final LF. Errors never include file contents.
pub fn read_token(path: &Path) -> Result<Token> {
    let bad = |why: &str| anyhow!("{TOKEN_ENV} {}: {why}", path.display());
    let md = fs::symlink_metadata(path).map_err(|_| bad("cannot be read"))?;
    ensure!(md.file_type().is_file(), bad("must be a regular file, not a symlink"));
    ensure!(md.mode() & 0o077 == 0, bad("must be private (chmod 600)"));
    let f = File::open(path).map_err(|_| bad("cannot be read"))?;
    let fmd = f.metadata().map_err(|_| bad("cannot be read"))?;
    ensure!((fmd.dev(), fmd.ino()) == (md.dev(), md.ino()), bad("changed while opening"));
    let mut buf = Vec::new();
    f.take(MAX_TOKEN_CHARS as u64 + 2).read_to_end(&mut buf).map_err(|_| bad("cannot be read"))?;
    let tok = buf.strip_suffix(b"\n").unwrap_or(&buf);
    ensure!(
        (MIN_TOKEN_CHARS..=MAX_TOKEN_CHARS).contains(&tok.len())
            && tok.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_'),
        bad("must hold one base64url token of at least 32 characters")
    );
    Ok(Token(String::from_utf8(tok.to_vec()).expect("ASCII")))
}

/// The token from `JPDBALT_KEYWORD_TOKEN_FILE` (required for every remote command).
pub fn token_from_env() -> Result<Token> {
    match std::env::var_os(TOKEN_ENV) {
        Some(p) if !p.is_empty() => read_token(Path::new(&p)),
        _ => bail!("remote keyword commands need {TOKEN_ENV} set to a private token file"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Get,
    Set(String),
    Reset,
}

impl Op {
    fn method(&self) -> &'static str {
        match self {
            Op::Get => "GET",
            Op::Set(_) => "PUT",
            Op::Reset => "DELETE",
        }
    }
}

pub fn keywords_url(base: &Base, glyph: &str) -> String {
    let mut q = String::new();
    for b in glyph.bytes() {
        q.push_str(&format!("%{b:02X}"));
    }
    format!("{}/v1/keywords?glyph={q}", base.url)
}

/// curl argv. No secret is ever in it: the bearer arrives on stdin, the body by file.
pub fn curl_args(base: &Base, url: &str, method: &str, body: Option<&Path>) -> Vec<OsString> {
    let proto = if base.https { "=https" } else { "=http" };
    let mut a: Vec<OsString> = [
        "-q", "--globoff", "--noproxy", "*", "--silent", "--proto", proto, "--tlsv1.2",
        "--connect-timeout", CONNECT_TIMEOUT_SECS, "--max-time", TOTAL_TIMEOUT_SECS,
        "--request", method, "--header", "@-", "--header", "Accept: application/json",
        "--write-out", "\n%{http_code}",
    ]
    .iter()
    .map(Into::into)
    .collect();
    a.push("--max-filesize".into());
    a.push(MAX_RESPONSE.to_string().into());
    if let Some(body) = body {
        for x in ["--header", "Content-Type: text/plain; charset=utf-8", "--header", "Expect:", "--data-binary"] {
            a.push(x.into());
        }
        let mut at = OsString::from("@");
        at.push(body);
        a.push(at);
    }
    a.extend(crate::fetch::ca_args());
    a.push("--url".into());
    a.push(url.into());
    a
}

/// A private, uniquely created temp file holding the label; removed on drop.
struct BodyFile(PathBuf);

impl BodyFile {
    fn create(text: &str) -> Result<BodyFile> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir()
            .join(format!("jpdbalt-label-{}-{nanos}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .context("creating a private temp file for the label")?;
        let b = BodyFile(path);
        f.write_all(text.as_bytes()).context("writing the label temp file")?;
        Ok(b)
    }
}

impl Drop for BodyFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn exchange(base: &Base, token: &Token, glyph: &str, op: &Op) -> Result<(u16, Vec<u8>)> {
    let body = match op {
        Op::Set(label) => Some(BodyFile::create(label)?),
        _ => None,
    };
    let curl = crate::fetch::curl_program();
    let mut cmd = Command::new(curl);
    cmd.args(curl_args(base, &keywords_url(base, glyph), op.method(), body.as_ref().map(|b| b.0.as_path())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for v in ["http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "no_proxy", "NO_PROXY", TOKEN_ENV] {
        cmd.env_remove(v);
    }
    let mut child = cmd.spawn().with_context(|| format!("running {curl} (is curl installed?)"))?;
    {
        let mut stdin = child.stdin.take().expect("piped");
        // Failure here surfaces as a curl failure below.
        let _ = stdin.write_all(format!("Authorization: Bearer {}\n", token.0).as_bytes());
    }
    let mut out = Vec::new();
    let read = child.stdout.take().expect("piped").take(MAX_RESPONSE as u64 + 8).read_to_end(&mut out);
    if out.len() > MAX_RESPONSE + 4 {
        let _ = child.kill();
        let _ = child.wait();
        bail!("the server response was too large");
    }
    let status = child.wait()?;
    drop(body);
    read.context("reading the server response")?;
    if !status.success() {
        bail!("{}", curl_failure(status.code()));
    }
    let cut = out.iter().rposition(|&b| b == b'\n').ok_or_else(|| anyhow!("malformed HTTP response"))?;
    let code = std::str::from_utf8(&out[cut + 1..]).ok().and_then(|s| s.parse::<u16>().ok());
    out.truncate(cut);
    match code {
        Some(c) if c >= 100 => Ok((c, out)),
        _ => bail!("malformed HTTP response"),
    }
}

/// Maps a reply to the label now stored for `glyph`. Server messages are not shown.
pub fn interpret(status: u16, body: &[u8], glyph: &str, op: &Op) -> Result<Option<String>> {
    match status {
        200 => {}
        400 => bail!("the server rejected the glyph or label"),
        401 => bail!("the server rejected the keyword token"),
        404 => bail!("keyword editing is not enabled on this server (or the URL is wrong)"),
        500 => bail!("the server could not access its keyword store"),
        300..=399 => bail!("the server answered HTTP {status}; redirects are not followed"),
        _ => bail!("the server answered HTTP {status}"),
    }
    let unexpected = || anyhow!("unexpected response from server");
    let v: Value = serde_json::from_slice(body).map_err(|_| unexpected())?;
    ensure!(v.get("glyph").and_then(Value::as_str) == Some(glyph), unexpected());
    let label = match v.get("label") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let clean = sanitize(s);
            ensure!(validate_label(&clean).ok().as_deref() == Some(s.as_str()), unexpected());
            Some(clean)
        }
        _ => return Err(unexpected()),
    };
    match op {
        Op::Get => {}
        Op::Set(sent) => ensure!(label.as_deref() == Some(sent.as_str()), unexpected()),
        Op::Reset => ensure!(label.is_none(), unexpected()),
    }
    Ok(label)
}

/// Validates locally, then performs one request. Returns the label after the call:
/// `get` → the override or `None`; `set` → the new label; `reset` → `None`.
pub fn call(base: &Base, token: &Token, glyph: &str, op: Op) -> Result<Option<String>> {
    validate_glyph(glyph)?;
    let op = match op {
        Op::Set(l) => Op::Set(validate_label(&l)?),
        o => o,
    };
    let (status, body) = exchange(base, token, glyph, &op)?;
    interpret(status, &body, glyph, &op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::time::Duration;

    const TOKEN: &str = "SYNTHETICtokenSYNTHETICtoken_0123-456789";

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jpdbalt-kwclient-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn token_file(dir: &Path, text: &str, mode: u32) -> PathBuf {
        let p = dir.join("token");
        let _ = fs::remove_file(&p);
        fs::write(&p, text).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    fn tok() -> Token {
        Token(TOKEN.into())
    }

    #[derive(Debug)]
    struct Seen {
        head: String,
        body: Vec<u8>,
    }

    /// One-shot loopback HTTP fixture: records the request, sends `reply` verbatim.
    fn fixture(reply: Vec<u8>) -> (Base, mpsc::Receiver<Seen>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = validate_keyword_base(&format!("http://{}", l.local_addr().unwrap())).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let len = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ").map(|v| v.trim().parse().unwrap()))
                .unwrap_or(0);
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let mut s: TcpStream = s;
            let _ = s.write_all(&reply);
            let _ = tx.send(Seen { head, body });
        });
        (base, rx)
    }

    fn reply(status: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            .into_bytes()
    }

    fn header_count(head: &str, name: &str) -> usize {
        head.lines().filter(|l| l.to_ascii_lowercase().starts_with(&format!("{}:", name.to_ascii_lowercase()))).count()
    }

    #[test]
    fn base_must_be_https_or_literal_loopback_http() {
        for ok in ["https://kw.example/", "https://h:8443/api", "http://127.0.0.1:7457", "http://127.9.0.1", "http://[::1]:7457/"] {
            assert!(validate_keyword_base(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://localhost:7457", "http://example.com", "http://10.0.0.1", "http://[::2]", "http://127.0.0.1.nip.io",
            "http://127.0.0.1:x", "http://[::1]x", "https://user:pw@h/", "http://u@127.0.0.1", "ftp://127.0.0.1",
            "http://0x7f000001", "http://2130706433",
        ] {
            assert!(validate_keyword_base(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn token_file_rules() {
        let d = scratch("token");
        assert_eq!(read_token(&token_file(&d, TOKEN, 0o600)).unwrap().0, TOKEN);
        assert_eq!(read_token(&token_file(&d, &format!("{TOKEN}\n"), 0o400)).unwrap().0, TOKEN);
        for (text, mode) in [
            (TOKEN, 0o640), (TOKEN, 0o604), (&TOKEN[..31], 0o600), (&format!("{TOKEN}\n\n") as &str, 0o600),
            (&format!("{TOKEN}\r\n"), 0o600), (&format!(" {TOKEN}"), 0o600), (&format!("{TOKEN}=="), 0o600),
            (&format!("{TOKEN}\n{TOKEN}"), 0o600), ("", 0o600),
        ] {
            let e = format!("{:#}", read_token(&token_file(&d, text, mode)).unwrap_err());
            assert!(!e.contains("SYNTHETIC"), "token leaked: {e}");
        }
        let target = token_file(&d, TOKEN, 0o600);
        std::os::unix::fs::symlink(&target, d.join("link")).unwrap();
        assert!(format!("{:#}", read_token(&d.join("link")).unwrap_err()).contains("symlink"));
        assert!(read_token(&d.join("missing")).is_err());
        assert!(format!("{:?}", tok()) == "Token(<redacted>)");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn argv_never_holds_the_token_or_label() {
        let base = validate_keyword_base("https://h").unwrap();
        let a: Vec<String> = curl_args(&base, &keywords_url(&base, "時"), "PUT", Some(Path::new("/tmp/x")))
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect();
        assert_eq!(a[0], "-q");
        let pair = |k: &str, v: &str| a.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(pair("--header", "@-") && pair("--proto", "=https") && pair("--noproxy", "*") && pair("--data-binary", "@/tmp/x"));
        assert!(pair("--max-filesize", &MAX_RESPONSE.to_string()) && pair("--request", "PUT"));
        for absent in ["--location", "-L", "--retry", "--insecure", "-k", "--proxy", "--fail", "--show-error"] {
            assert!(!a.iter().any(|x| x == absent), "{absent}");
        }
        assert!(!a.iter().any(|x| x.contains("Bearer") || x.contains("SYNTHETIC")));
        assert_eq!(&a[a.len() - 2..], ["--url", "https://h/v1/keywords?glyph=%E6%99%82"]);
        let base = validate_keyword_base("http://127.0.0.1:1").unwrap();
        assert!(curl_args(&base, "u", "GET", None).windows(2).any(|w| w[0] == "--proto" && w[1] == "=http"));
    }

    #[test]
    fn get_set_reset_against_loopback_fixture() {
        let (base, rx) = fixture(reply("200 OK", r#"{"glyph":"時","label":"o'clock"}"#));
        assert_eq!(call(&base, &tok(), "時", Op::Get).unwrap().as_deref(), Some("o'clock"));
        let seen = rx.recv().unwrap();
        assert!(seen.head.starts_with("GET /v1/keywords?glyph=%E6%99%82 HTTP/1.1\r\n"), "{}", seen.head);
        assert_eq!(header_count(&seen.head, "authorization"), 1);
        assert!(seen.head.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")));
        assert!(seen.body.is_empty() && header_count(&seen.head, "content-length") == 0);

        let (base, rx) = fixture(reply("200 OK", r#"{"glyph":"時","label":"@hour \"x\""}"#));
        assert_eq!(call(&base, &tok(), "時", Op::Set("  @hour \"x\" ".into())).unwrap().as_deref(), Some("@hour \"x\""));
        let seen = rx.recv().unwrap();
        assert!(seen.head.starts_with("PUT /v1/keywords?glyph=%E6%99%82 HTTP/1.1\r\n"), "{}", seen.head);
        assert_eq!(seen.body, b"@hour \"x\"");
        assert!(seen.head.contains("\r\nContent-Type: text/plain; charset=utf-8\r\n"));
        assert!(header_count(&seen.head, "content-length") == 1 && header_count(&seen.head, "transfer-encoding") == 0);
        assert_eq!(header_count(&seen.head, "expect"), 0);
        assert_eq!(header_count(&seen.head, "authorization"), 1);

        let (base, rx) = fixture(reply("200 OK", r#"{"glyph":"時","label":null}"#));
        assert_eq!(call(&base, &tok(), "時", Op::Reset).unwrap(), None);
        assert!(rx.recv().unwrap().head.starts_with("DELETE /v1/keywords?glyph=%E6%99%82 HTTP/1.1\r\n"));
    }

    #[test]
    fn label_temp_file_is_private_and_removed() {
        let b = BodyFile::create("o'clock").unwrap();
        let path = b.0.clone();
        assert!(path.starts_with(std::env::temp_dir()));
        let md = fs::symlink_metadata(&path).unwrap();
        assert_eq!(md.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&path).unwrap(), b"o'clock");
        drop(b);
        assert!(!path.exists());
    }

    #[test]
    fn failures_are_static_and_bounded() {
        let msg = |status: &str, body: &str, op: Op| {
            let (base, _rx) = fixture(reply(status, body));
            format!("{:#}", call(&base, &tok(), "時", op).unwrap_err())
        };
        assert!(msg("401 Unauthorized", r#"{"error":"x","message":"\u001b[31mevil"}"#, Op::Get).contains("rejected the keyword token"));
        assert!(msg("404 Not Found", "{}", Op::Reset).contains("not enabled"));
        assert!(msg("400 Bad Request", r#"{"message":"label SECRET"}"#, Op::Set("x".into())).contains("rejected the glyph or label"));
        assert!(msg("500 Internal Server Error", "{}", Op::Get).contains("keyword store"));
        assert!(msg("200 OK", r#"{"glyph":"日","label":"day"}"#, Op::Get).contains("unexpected response"));
        assert!(msg("200 OK", r#"{"glyph":"時","label":"a\u001b[2Jb"}"#, Op::Get).contains("unexpected response"));
        assert!(msg("200 OK", r#"{"glyph":"時","label":"other"}"#, Op::Set("x".into())).contains("unexpected response"));
        assert!(msg("200 OK", "<html>", Op::Get).contains("unexpected response"));
        let big = format!(r#"{{"glyph":"時","label":"{}"}}"#, "x".repeat(MAX_RESPONSE));
        assert!(msg("200 OK", &big, Op::Get).contains("too large"));
    }

    #[test]
    fn redirects_are_not_followed() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let loc = format!("http://{}/v1/keywords?glyph=%E6%99%82", target.local_addr().unwrap());
        let (base, _rx) = fixture(
            format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes(),
        );
        let e = format!("{:#}", call(&base, &tok(), "時", Op::Reset).unwrap_err());
        assert!(e.contains("redirects are not followed"), "{e}");
        assert!(target.accept().is_err(), "redirect target was contacted");
    }

    #[test]
    fn https_to_plain_listener_fails_tls_and_local_validation_comes_first() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        let base = validate_keyword_base(&format!("https://{addr}")).unwrap();
        let e = format!("{:#}", call(&base, &tok(), "時", Op::Get).unwrap_err());
        assert!(e.contains("TLS"), "{e}");
        // Invalid glyph/label never reach the network (no listener on port 9).
        let base = validate_keyword_base("http://127.0.0.1:9").unwrap();
        assert!(format!("{:#}", call(&base, &tok(), "ab", Op::Get).unwrap_err()).contains("exactly one character"));
        assert!(format!("{:#}", call(&base, &tok(), "時", Op::Set("null".into())).unwrap_err()).contains("placeholder"));
    }
}
