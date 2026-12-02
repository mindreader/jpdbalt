//! `jpdbalt keywords` CLI against a loopback fixture: backend precedence, exit codes,
//! token handling. Synthetic token and scratch files only.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::Duration;

const TOKEN: &str = "SYNTHETICcliTOKENsynthetic-0123456789_abcdef";

fn scratch(tag: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("kwcli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let tok = d.join("token");
    std::fs::write(&tok, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    d
}

/// One-shot HTTP fixture returning `body` with `status`; yields the request head+body.
fn fixture(status: &str, body: &str) -> (String, mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut req = String::new();
        let mut len = 0;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                len = v.trim().parse().unwrap();
            }
            req.push_str(&line);
        }
        let mut body = vec![0; len];
        r.read_exact(&mut body).unwrap();
        req.push_str(&String::from_utf8(body).unwrap());
        let mut s = s;
        let _ = s.write_all(reply.as_bytes());
        let _ = tx.send(req);
    });
    (url, rx)
}

fn jpdbalt(dir: &Path, env_url: Option<&str>, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_jpdbalt"));
    c.args(args).env_remove("JPDBALT_URL").env("JPDBALT_KEYWORD_TOKEN_FILE", dir.join("token"));
    // A lexicon path must never be used as a keyword store.
    c.env("JPDBALT_DB", dir.join("lexicon-from-env.sqlite"));
    if let Some(u) = env_url {
        c.env("JPDBALT_URL", u);
    }
    c.output().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn remote_keywords_exit_codes_and_precedence() {
    let d = scratch("remote");

    // JPDBALT_URL is used when neither flag is given; successful set is silent.
    let (url, rx) = fixture("200 OK", r#"{"glyph":"時","label":"o'clock"}"#);
    let o = jpdbalt(&d, Some(&url), &["keywords", "set", "時", "o'clock"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(o.stdout.is_empty() && o.stderr.is_empty());
    let req = rx.recv().unwrap();
    assert!(req.starts_with("PUT /v1/keywords?glyph=%E6%99%82 ") && req.ends_with("\r\no'clock"), "{req}");
    assert_eq!(req.matches("Authorization: Bearer ").count(), 1);

    // --server wins over JPDBALT_URL; get prints the label.
    let (url, rx) = fixture("200 OK", r#"{"glyph":"時","label":"o'clock"}"#);
    let o = jpdbalt(&d, Some("http://127.0.0.1:9"), &["keywords", "--server", &url, "get", "時"]);
    assert_eq!((o.status.code(), text(&o.stdout)), (Some(0), "o'clock\n".into()), "{}", text(&o.stderr));
    assert!(rx.recv().unwrap().starts_with("GET "));

    // Unset get exits 1; reset is silent.
    let (url, _rx) = fixture("200 OK", r#"{"glyph":"時","label":null}"#);
    let o = jpdbalt(&d, None, &["keywords", "--server", &url, "get", "時"]);
    assert_eq!(o.status.code(), Some(1));
    let (url, rx) = fixture("200 OK", r#"{"glyph":"時","label":null}"#);
    let o = jpdbalt(&d, None, &["keywords", "--server", &url, "reset", "時"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.is_empty() && o.stderr.is_empty());
    assert!(rx.recv().unwrap().starts_with("DELETE "));

    // Remote failure exits 2 with a static message and no token.
    let (url, _rx) = fixture("401 Unauthorized", r#"{"error":"unauthorized","message":"\u001b[31m"}"#);
    let o = jpdbalt(&d, None, &["keywords", "--server", &url, "get", "時"]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2));
    assert!(err.contains("rejected the keyword token") && !err.contains("SYNTHETIC") && !err.contains('\u{1b}'), "{err}");

    assert!(!d.join("lexicon-from-env.sqlite").exists());
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn refused_paths_never_reach_the_network() {
    let d = scratch("refused");
    // Port 9 on loopback has no fixture; every case must fail before connecting.
    let dead = "http://127.0.0.1:9";
    let cases: &[(&[&str], Option<&str>, &str)] = &[
        (&["keywords", "--server", dead, "seed", "x.tsv"], None, "local only"),
        (&["keywords", "--server", dead, "backup", "x"], None, "local only"),
        (&["keywords", "--server", "http://example.com", "get", "時"], None, "loopback"),
        (&["keywords", "--server", "http://localhost:7457", "get", "時"], None, "loopback"),
        (&["keywords", "--server", "https://u:p@h/", "get", "時"], None, "no user"),
        (&["keywords", "--db", "/x", "--server", dead, "get", "時"], None, "mutually exclusive"),
        (&["keywords", "get", "時"], None, "--db STORE or --server URL"),
        (&["keywords", "get", "時"], Some(""), "--db STORE or --server URL"),
        (&["keywords", "--server", dead, "get", "ab"], None, "exactly one character"),
        (&["keywords", "--server", dead, "set", "時", "null"], None, "placeholder"),
    ];
    for (args, env_url, want) in cases {
        let o = jpdbalt(&d, *env_url, args);
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains(want), "{args:?}: {err}");
    }
    // Token file problems: missing env, loose permissions; the secret never prints.
    let o = Command::new(env!("CARGO_BIN_EXE_jpdbalt"))
        .args(["keywords", "--server", dead, "get", "時"])
        .env_remove("JPDBALT_KEYWORD_TOKEN_FILE")
        .output()
        .unwrap();
    assert!(text(&o.stderr).contains("JPDBALT_KEYWORD_TOKEN_FILE"));
    std::fs::set_permissions(d.join("token"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let o = jpdbalt(&d, None, &["keywords", "--server", dead, "get", "時"]);
    let err = text(&o.stderr);
    assert!(err.contains("chmod 600") && !err.contains("SYNTHETIC"), "{err}");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn explicit_db_stays_local_despite_jpdbalt_url() {
    let d = scratch("local");
    let store = d.join("keywords.sqlite");
    let s = store.to_str().unwrap();
    let dead = Some("http://127.0.0.1:9");
    let o = jpdbalt(&d, dead, &["keywords", "--db", s, "set", "時", "hour"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let o = jpdbalt(&d, dead, &["keywords", "--db", s, "get", "時"]);
    assert_eq!(text(&o.stdout), "hour\n");
    let o = jpdbalt(&d, dead, &["keywords", "--db", s, "reset", "日"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(text(&o.stderr).contains("nothing changed"));
    std::fs::remove_dir_all(&d).unwrap();
}
