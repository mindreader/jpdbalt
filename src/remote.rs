//! `lookup --server URL`: the same lookup through a running server's `GET /v1/lookup`,
//! rendered by the CLI formatters. Transport is the packaged curl (see
//! [`crate::fetch::curl_program`]), run without user config, proxies or redirects
//! and with bounded time and response size. Everything the server sends is untrusted:
//! every string is stripped of terminal controls before it can reach the terminal.

pub mod keywords;

use crate::inflected::Via;
use crate::kanji::{Component, Host, KanjiCard, KanjiDic, ReadingShare};
use crate::query::{EntryView, Error, Matches, Mode, Outcome, Prefix, FLAG_MISUSE};
use crate::shares::{GroupWord, Share};
use crate::shortlist::Group;
use crate::{Entry, Sense};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::ffi::OsString;
use std::io::Read;
use std::process::{Command, Stdio};

/// Largest accepted response body.
pub const MAX_RESPONSE: usize = 16 << 20;
const CONNECT_TIMEOUT_SECS: &str = "5";
const TOTAL_TIMEOUT_SECS: &str = "60";

/// A remote lookup result plus fields the API sends instead of local data.
#[derive(Debug)]
pub struct Remote {
    pub outcome: Outcome,
    /// Kanji cards: the server's shown vocabulary, total and frequency band.
    pub card: Option<CardExtras>,
}

#[derive(Debug)]
pub struct CardExtras {
    pub shown: Vec<GroupWord>,
    pub total: usize,
    pub band: Option<(String, i64)>,
}

/// Drops C0/C1 controls (including ESC, CR, LF, TAB, DEL) and bidi/format controls
/// that could reorder or hide terminal text.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !(c.is_control()
                || matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

fn sanitize_tree(v: &mut Value) {
    match v {
        Value::String(s) => *s = sanitize(s),
        Value::Array(a) => a.iter_mut().for_each(sanitize_tree),
        Value::Object(o) => {
            let old = std::mem::take(o);
            for (k, mut x) in old {
                sanitize_tree(&mut x);
                o.insert(sanitize(&k), x);
            }
        }
        _ => {}
    }
}

/// Checks a server base URL: `http://` or `https://`, a host, optional path, and
/// nothing curl could reinterpret (userinfo, query, fragment, whitespace, controls,
/// non-ASCII). Returns it without trailing slashes.
pub fn validate_base(url: &str) -> Result<String> {
    let bad = || anyhow!("--server/JPDBALT_URL must look like http://127.0.0.1:7457 (http or https, no user, query or fragment)");
    if !url.bytes().all(|b| b.is_ascii_graphic()) || url.contains(['@', '?', '#', '\\']) {
        return Err(bad());
    }
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")).ok_or_else(bad)?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return Err(bad());
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// RFC 3986 unreserved bytes pass; every other byte is `%XX`.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Auto => "auto",
        Mode::Meaning => "meaning",
        Mode::Kanji => "kanji",
        Mode::Vocabulary => "vocabulary",
        Mode::UsedInKanji => "used-in-kanji",
    }
}

pub fn lookup_url(base: &str, q: &str, mode: Mode, reading: Option<&str>, pick: Option<usize>, kanji_reading: Option<&str>) -> String {
    let mut url = format!("{base}/v1/lookup?q={}&mode={}", encode(q), mode_name(mode));
    if let Some(r) = reading {
        url.push_str(&format!("&reading={}", encode(r)));
    }
    if let Some(p) = pick {
        url.push_str(&format!("&pick={p}"));
    }
    if let Some(k) = kanji_reading {
        url.push_str(&format!("&kanji_reading={}", encode(k)));
    }
    url
}

/// `-q` must be first (no `.curlrc`). No `--location`, so redirects are never followed;
/// `--globoff` keeps `[]{}` literal; `--noproxy '*'` ignores proxy settings. The
/// status code is appended after the body on its own line.
pub fn curl_args(url: &str) -> Vec<OsString> {
    let mut a: Vec<OsString> = [
        "-q", "--globoff", "--noproxy", "*", "--silent", "--proto", "=http,https", "--tlsv1.2",
        "--connect-timeout", CONNECT_TIMEOUT_SECS, "--max-time", TOTAL_TIMEOUT_SECS,
        "--header", "Accept: application/json", "--write-out", "\n%{http_code}",
    ]
    .iter()
    .map(Into::into)
    .collect();
    a.push("--max-filesize".into());
    a.push(MAX_RESPONSE.to_string().into());
    a.extend(crate::fetch::ca_args());
    a.push("--url".into());
    a.push(url.into());
    a
}

/// Static description of a curl failure; curl's own stderr is never shown.
pub(crate) fn curl_failure(code: Option<i32>) -> &'static str {
    match code {
        Some(6) => "could not resolve the server host",
        Some(7) => "could not connect to the server (is jpdbalt-server running?)",
        Some(28) => "the server did not answer in time",
        Some(35) | Some(51) | Some(53) | Some(54) | Some(58) | Some(59) | Some(60) | Some(77) | Some(80) | Some(83)
        | Some(90) | Some(91) => "TLS connection or certificate verification failed",
        Some(52) => "the server closed the connection without a reply",
        Some(56) => "the connection failed while receiving the reply",
        Some(63) => "the response was too large",
        _ => "the HTTP request failed",
    }
}

/// Runs curl and returns (HTTP status, body), reading at most [`MAX_RESPONSE`] bytes.
fn http_get(url: &str) -> Result<(u16, Vec<u8>)> {
    let curl = crate::fetch::curl_program();
    let mut cmd = Command::new(curl);
    cmd.args(curl_args(url)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    for v in ["http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "no_proxy", "NO_PROXY"] {
        cmd.env_remove(v);
    }
    let mut child = cmd.spawn().with_context(|| format!("running {curl} (is curl installed?)"))?;
    let mut out = Vec::new();
    let read = child.stdout.take().expect("piped").take(MAX_RESPONSE as u64 + 8).read_to_end(&mut out);
    if out.len() > MAX_RESPONSE + 4 {
        let _ = child.kill();
        let _ = child.wait();
        bail!("the server response exceeded {MAX_RESPONSE} bytes");
    }
    let status = child.wait()?;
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

/// Maps a response to the local lookup result or error. Shared by tests.
pub fn interpret(status: u16, body: &[u8]) -> Result<Remote, Error> {
    let mut v: Value = serde_json::from_slice(body)
        .map_err(|_| Error::Internal(anyhow!("the server did not return JSON (HTTP {status})")))?;
    sanitize_tree(&mut v);
    let message = || v.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    match status {
        200 => parse_outcome(&v).map_err(|e| Error::Internal(anyhow!("unexpected response from server: {e}"))),
        400 => Err(Error::BadRequest(message())),
        // The server's unknown-route reply means a wrong URL, not a dictionary miss.
        404 if v.get("error").and_then(Value::as_str) == Some("not_found") && message() != "no such route" => {
            Err(Error::NotFound(message()))
        }
        300..=399 => Err(Error::Internal(anyhow!("the server answered HTTP {status}; redirects are not followed"))),
        _ => Err(Error::Internal(anyhow!("the server answered HTTP {status}: {}", message()))),
    }
}

pub fn lookup(
    base: &str,
    q: &str,
    mode: Mode,
    reading: Option<&str>,
    pick: Option<usize>,
    kanji_reading: Option<&str>,
) -> Result<Remote, Error> {
    if kanji_reading.is_some() && mode != Mode::Kanji {
        return Err(Error::BadRequest(format!("--kanji-reading needs --kanji; this mode {FLAG_MISUSE} it")));
    }
    let inputs = [Some(q), reading, kanji_reading];
    if inputs.iter().flatten().any(|s| s.chars().any(char::is_control)) {
        return Err(Error::BadRequest("query text must not contain control characters".into()));
    }
    let (status, body) = http_get(&lookup_url(base, q, mode, reading, pick, kanji_reading))?;
    interpret(status, &body)
}

// ---- JSON → the CLI's typed results ----

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a Value> {
    v.get(k).ok_or_else(|| anyhow!("missing {k}"))
}
fn string(v: &Value, k: &str) -> Result<String> {
    field(v, k)?.as_str().map(str::to_string).ok_or_else(|| anyhow!("{k} is not a string"))
}
fn opt_string(v: &Value, k: &str) -> Result<Option<String>> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x.as_str().map(|s| Some(s.to_string())).ok_or_else(|| anyhow!("{k} is not a string")),
    }
}
fn int(v: &Value, k: &str) -> Result<i64> {
    field(v, k)?.as_i64().ok_or_else(|| anyhow!("{k} is not an integer"))
}
fn opt_int(v: &Value, k: &str) -> Result<Option<i64>> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x.as_i64().map(Some).ok_or_else(|| anyhow!("{k} is not an integer")),
    }
}
fn opt_float(v: &Value, k: &str) -> Result<Option<f64>> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(x) => x.as_f64().map(Some).ok_or_else(|| anyhow!("{k} is not a number")),
    }
}
fn boolean(v: &Value, k: &str) -> Result<bool> {
    field(v, k)?.as_bool().ok_or_else(|| anyhow!("{k} is not a boolean"))
}
fn array<'a>(v: &'a Value, k: &str) -> Result<&'a [Value]> {
    field(v, k)?.as_array().map(Vec::as_slice).ok_or_else(|| anyhow!("{k} is not an array"))
}
fn strings(v: &Value, k: &str) -> Result<Vec<String>> {
    array(v, k)?.iter().map(|x| x.as_str().map(str::to_string).ok_or_else(|| anyhow!("{k} has a non-string"))).collect()
}
fn one_char(v: &Value, k: &str) -> Result<char> {
    let s = string(v, k)?;
    let mut it = s.chars();
    match (it.next(), it.next()) {
        (Some(c), None) => Ok(c),
        _ => bail!("{k} is not one character"),
    }
}

/// (seq, spelling, reading) of an `id` object.
fn id(v: &Value) -> Result<(i64, String, String)> {
    let id = field(v, "id")?;
    Ok((int(id, "seq")?, string(id, "spelling")?, string(id, "reading")?))
}

fn via(v: &Value) -> Result<Option<Via>> {
    match v.get("inflection") {
        None | Some(Value::Null) => Ok(None),
        Some(x) => {
            // Via labels are static in local lookups; a one-shot CLI can leak these few.
            let labels = strings(x, "labels")?.into_iter().map(|s| &*Box::leak(s.into_boxed_str())).collect();
            Ok(Some(Via { base: string(x, "base")?, labels }))
        }
    }
}

fn prefix(v: &Value) -> Result<Option<Prefix>> {
    match opt_string(v, "matched_surface")? {
        Some(matched_surface) => Ok(Some(Prefix { matched_surface, remainder: string(v, "remainder")? })),
        None => Ok(None),
    }
}

fn group_word(v: &Value) -> Result<GroupWord> {
    let (seq, spelling, reading) = id(v)?;
    Ok(GroupWord { seq, spelling, reading, word_rank: opt_int(v, "word_rank")?, gloss: opt_string(v, "gloss")?, ruby: opt_string(v, "ruby")? })
}

fn shortlist(v: &Value) -> Result<Outcome> {
    let word = string(v, "matched_by")? == "word";
    let (mut entries, mut vias, mut groups) = (Vec::new(), Vec::new(), Vec::new());
    for g in array(v, "groups")? {
        let (seq, spelling, reading) = id(g)?;
        // The server sends the finished row gloss; a one-gloss sense reproduces it.
        let senses = opt_string(g, "gloss")?.map(|gl| vec![Sense { no: 1, tags: String::new(), glosses: vec![gl] }]);
        let primary = entries.len();
        entries.push(Entry { seq, spelling, reading, jpdb_rank: opt_int(g, "rank")?, ruby: None, senses: senses.unwrap_or_default() });
        vias.push(via(g)?);
        let mut alternates = Vec::new();
        for a in array(g, "alternates")? {
            let (seq, spelling, reading) = id(a)?;
            alternates.push(entries.len());
            entries.push(Entry { seq, spelling, reading, jpdb_rank: opt_int(a, "rank")?, ruby: None, senses: Vec::new() });
            vias.push(None);
        }
        groups.push(Group { primary, alternates });
    }
    Ok(Outcome::Shortlist(Matches { entries, vias: word.then_some(vias), matched: None, groups, prefix: prefix(v)? }))
}

fn entry(v: &Value) -> Result<Outcome> {
    let (seq, spelling, reading) = id(v)?;
    let mut senses = Vec::new();
    for s in array(v, "senses")? {
        senses.push(Sense { no: int(s, "no")?, tags: strings(s, "tags")?.join(" "), glosses: strings(s, "glosses")? });
    }
    let mut shares = Vec::new();
    for s in array(v, "spelling_shares")? {
        shares.push(Share {
            spelling: string(s, "spelling")?,
            rank: opt_int(s, "rank")?,
            percent: opt_float(s, "percent")?,
            kana_evidence: boolean(s, "kana_evidence")?,
        });
    }
    let vocabulary = match field(v, "vocabulary")? {
        Value::Null => None,
        _ => Some(array(v, "vocabulary")?.iter().map(group_word).collect::<Result<_>>()?),
    };
    let mut composed_of = Vec::new();
    for p in array(v, "composed_of")? {
        let (seq, spelling, reading) = id(p)?;
        composed_of.push(crate::compose::Part { seq, spelling, reading, gloss: string(p, "gloss")? });
    }
    Ok(Outcome::Entry(Box::new(EntryView {
        entry: Entry { seq, spelling, reading, jpdb_rank: opt_int(v, "rank")?, ruby: opt_string(v, "ruby")?, senses },
        via: via(v)?,
        shares,
        vocabulary,
        prefix: prefix(v)?,
        composed_of,
        display_form: match v.get("display_form") {
            None | Some(Value::Null) => None,
            Some(d) => Some(crate::query::DisplayForm { spelling: string(d, "spelling")?, rank: opt_int(d, "rank")? }),
        },
    })))
}

fn kanji(v: &Value) -> Result<(Outcome, CardExtras)> {
    let kanjidic = if boolean(v, "in_kanjidic")? {
        Some(KanjiDic {
            onyomi: strings(v, "onyomi")?.join(" "),
            kunyomi: strings(v, "kunyomi")?.join(" "),
            tags: strings(v, "tags")?.join(" "),
            meanings: strings(v, "meanings")?,
            strokes: opt_int(v, "strokes")?,
            grade: opt_int(v, "grade")?,
            jlpt: opt_int(v, "jlpt")?,
            freq: opt_int(v, "newspaper_rank")?,
        })
    } else {
        None
    };
    let band = match field(v, "estimated_frequency")? {
        Value::Null => None,
        f => Some((string(f, "band")?, int(f, "rank")?)),
    };
    let mix = field(v, "reading_mix")?;
    let mut reading_mix = Vec::new();
    for m in array(mix, "major")? {
        let ex = field(m, "example")?;
        let share = opt_float(m, "share")?.ok_or_else(|| anyhow!("missing share"))?;
        // Major rows are rendered as major whatever the local threshold says.
        reading_mix.push(ReadingShare {
            kana: string(m, "kana")?,
            share: share.max(crate::kanji::MAJOR_SHARE),
            example_spelling: string(ex, "spelling")?,
            example_reading: string(ex, "reading")?,
        });
    }
    for kana in strings(mix, "rare")? {
        reading_mix.push(ReadingShare { kana, share: 0.0, example_spelling: String::new(), example_reading: String::new() });
    }
    let mut components = Vec::new();
    for c in array(v, "components")? {
        components.push(Component { element: string(c, "element")?, meaning: opt_string(c, "meaning")? });
    }
    let shown: Vec<GroupWord> = array(v, "vocabulary")?.iter().map(group_word).collect::<Result<_>>()?;
    let total = usize::try_from(int(v, "vocabulary_total")?).context("vocabulary_total")?;
    let card = KanjiCard {
        ch: one_char(v, "character")?,
        kanjidic,
        keyword: opt_string(v, "keyword")?,
        study_rank: band.as_ref().map(|b| b.1),
        reading_mix,
        components,
        kanji_reading: opt_string(v, "kanji_reading")?,
        vocabulary: shown.clone(),
        // Only fallback cards carry the marker; servers without it show no section.
        component_of: match v.get("component_only") {
            None => None,
            Some(Value::Bool(true)) => Some(hosts(v, "used_in_kanji")?),
            Some(_) => bail!("component_only must be true when present"),
        },
    };
    Ok((Outcome::Kanji(Box::new(card)), CardExtras { shown, total, band }))
}

fn hosts(v: &Value, k: &str) -> Result<Vec<Host>> {
    let mut hosts = Vec::new();
    for h in array(v, k)? {
        hosts.push(Host {
            ch: string(h, "character")?,
            direct: boolean(h, "direct")?,
            meaning: opt_string(h, "meaning")?,
            freq: opt_int(h, "newspaper_rank")?,
        });
    }
    Ok(hosts)
}

fn used_in(v: &Value) -> Result<Outcome> {
    Ok(Outcome::UsedInKanji { ch: one_char(v, "character")?, hosts: hosts(v, "hosts")? })
}

fn parse_outcome(v: &Value) -> Result<Remote> {
    let plain = |outcome| Remote { outcome, card: None };
    match string(v, "kind")?.as_str() {
        "shortlist" => shortlist(v).map(plain),
        "entry" => entry(v).map(plain),
        "used_in_kanji" => used_in(v).map(plain),
        "kanji" => kanji(v).map(|(outcome, extras)| Remote { outcome, card: Some(extras) }),
        k => bail!("unknown kind {k:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(v: Value) -> Remote {
        interpret(200, v.to_string().as_bytes()).map_err(|e| e.to_string()).unwrap()
    }

    #[test]
    fn base_urls_are_restricted() {
        assert_eq!(validate_base("http://127.0.0.1:7457/").unwrap(), "http://127.0.0.1:7457");
        assert_eq!(validate_base("https://localhost:8443/jpdbalt").unwrap(), "https://localhost:8443/jpdbalt");
        assert_eq!(validate_base("http://[::1]:7457").unwrap(), "http://[::1]:7457");
        for bad in [
            "", "127.0.0.1:7457", "ftp://h/", "file:///etc/passwd", "HTTP://h", "http://", "http:///x", "http://:7457",
            "http://user:pw@h/", "http://h/?x=1", "http://h/#f", "http://h /", "http://h\u{1b}[31m", "http://hé/",
            "-K/etc/passwd", "http://h\\x",
        ] {
            assert!(validate_base(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn query_is_percent_encoded_and_glob_safe() {
        let u = lookup_url("http://h:1", "a[1-2]{x,y} *&=?#%+ 小", Mode::Kanji, Some("つく"), Some(2), Some("toki"));
        assert_eq!(
            u,
            "http://h:1/v1/lookup?q=a%5B1-2%5D%7Bx%2Cy%7D%20%2A%26%3D%3F%23%25%2B%20%E5%B0%8F&mode=kanji\
             &reading=%E3%81%A4%E3%81%8F&pick=2&kanji_reading=toki"
        );
    }

    #[test]
    fn curl_is_locked_down() {
        let a: Vec<String> = curl_args("http://h:1/v1/lookup?q=x").into_iter().map(|s| s.into_string().unwrap()).collect();
        assert_eq!(a[0], "-q");
        for flag in ["--globoff", "--silent"] {
            assert!(a.iter().any(|x| x == flag), "{flag}");
        }
        let pair = |k: &str, v: &str| a.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(pair("--noproxy", "*") && pair("--proto", "=http,https"));
        assert!(pair("--connect-timeout", CONNECT_TIMEOUT_SECS) && pair("--max-time", TOTAL_TIMEOUT_SECS));
        assert!(pair("--max-filesize", &MAX_RESPONSE.to_string()));
        for absent in ["--location", "-L", "--retry", "--show-error", "--fail", "--proxy"] {
            assert!(!a.iter().any(|x| x == absent), "{absent}");
        }
        assert_eq!(&a[a.len() - 2..], ["--url", "http://h:1/v1/lookup?q=x"]);
    }

    #[test]
    fn terminal_controls_are_stripped_everywhere() {
        assert_eq!(sanitize("a\u{1b}[2Jb\u{9b}c\u{7}\r\n\td\u{7f}\u{85}\u{202e}e"), "a[2Jbcde");
        let err = interpret(404, br#"{"error":"not_found","message":"no match for \u001b]0;pwned\u0007x\u009b1m"}"#).unwrap_err();
        assert!(matches!(&err, Error::NotFound(m) if m == "no match for ]0;pwnedx1m"), "{err:?}");
        let err = interpret(500, br#"{"error":"internal","message":"boom\u001b[31m"}"#).unwrap_err();
        assert_eq!(err.to_string(), "the server answered HTTP 500: boom[31m");
        let r = ok(json!({"kind": "used_in_kanji", "character": "小", "hosts": [
            {"character": "少\u{1b}[8m", "direct": true, "meaning": "few\u{1b}]8;;http://x\u{7}", "newspaper_rank": 287}]}));
        let Outcome::UsedInKanji { hosts, .. } = r.outcome else { panic!() };
        assert_eq!((hosts[0].ch.as_str(), hosts[0].meaning.as_deref()), ("少[8m", Some("few]8;;http://x")));
    }

    #[test]
    fn status_mapping() {
        assert!(matches!(interpret(404, br#"{"error":"not_found","message":"no match"}"#), Err(Error::NotFound(_))));
        assert!(matches!(interpret(404, br#"{"error":"not_found","message":"no such route"}"#), Err(Error::Internal(_))));
        assert!(matches!(interpret(400, br#"{"error":"bad_request","message":"pick out of range"}"#), Err(Error::BadRequest(m)) if m == "pick out of range"));
        assert!(matches!(interpret(302, b"{}"), Err(Error::Internal(_))));
        assert!(matches!(interpret(200, b"<html>"), Err(Error::Internal(_))));
        assert!(matches!(interpret(200, br#"{"kind":"entry"}"#), Err(Error::Internal(_))));
        assert!(matches!(interpret(200, br#"{"kind":"mystery"}"#), Err(Error::Internal(_))));
    }

    #[test]
    fn kanji_card_uses_server_keyword_band_and_totals() {
        let r = ok(json!({
            "kind": "kanji", "character": "時", "codepoint": "U+6642", "in_kanjidic": true,
            "keyword": "SYNTHETIC-KEYWORD", "onyomi": ["ジ"], "kunyomi": ["とき"], "meanings": ["time", "hour"],
            "strokes": 10, "grade": 2, "jlpt": 4, "newspaper_rank": 16, "tags": [],
            "estimated_frequency": {"band": "server-band", "rank": 42},
            "reading_mix": {"major": [{"kana": "じ", "share": 0.6, "example": {"spelling": "時間", "reading": "じかん"}}], "rare": ["どき"]},
            "components": [{"element": "日", "meaning": "day"}], "kanji_reading": null,
            "vocabulary": [{"id": {"seq": 1, "spelling": "時間", "reading": "じかん"}, "word_rank": 100, "gloss": "time", "ruby": null}],
            "vocabulary_total": 321, "used_in_kanji": []
        }));
        let (Outcome::Kanji(card), Some(x)) = (&r.outcome, &r.card) else { panic!() };
        let text = crate::kanji::format_card_parts(card, &x.shown, x.total, x.band.as_ref().map(|(b, r)| (b.as_str(), *r)));
        assert!(text.contains("\n  Keyword: SYNTHETIC-KEYWORD\n  Frequency: server-band\n  On: ジ  Kun: とき\n"), "{text}");
        assert!(!text.contains("#42") && !text.contains("strokes"), "{text}");
        assert!(text.contains("\n\nVocabulary (1 of 321):") && text.contains("~60% じ") && text.contains("Rare: どき"), "{text}");
    }

    #[test]
    fn component_only_marker_drives_component_of_section() {
        let card = |marker: Option<Value>| {
            let mut v = json!({
                "kind": "kanji", "character": "堇", "in_kanjidic": false, "keyword": null,
                "onyomi": [], "kunyomi": [], "meanings": [], "strokes": null, "grade": null, "jlpt": null,
                "newspaper_rank": null, "tags": [], "estimated_frequency": null,
                "reading_mix": {"major": [], "rare": []}, "components": [], "kanji_reading": null,
                "vocabulary": [], "vocabulary_total": 0,
                "used_in_kanji": [{"character": "謹", "direct": true, "meaning": "discreet", "newspaper_rank": 2068},
                                  {"character": "饉", "direct": true, "meaning": null, "newspaper_rank": null}]
            });
            if let Some(m) = marker {
                v["component_only"] = m;
            }
            interpret(200, v.to_string().as_bytes())
        };
        let text = |r: Remote| {
            let (Outcome::Kanji(c), Some(x)) = (&r.outcome, &r.card) else { panic!() };
            crate::kanji::format_card_parts(c, &x.shown, x.total, None)
        };
        let with = text(card(Some(json!(true))).unwrap());
        assert!(with.contains("none recorded\n\nComponent of (no KanjiVG drawing of its own): 2 glyphs\n  謹  direct  rank 2,068 — discreet\n  饉  direct  unranked — (not in KANJIDIC)\n\nVocabulary"), "{with}");
        // Older servers (no marker): same card without the section.
        let without = text(card(None).unwrap());
        assert!(!without.contains("Component of") && without.contains("none recorded\n\nVocabulary"), "{without}");
        assert!(matches!(card(Some(json!(false))), Err(Error::Internal(_))));
    }

    #[test]
    fn server_keyword_shows_outside_kanjidic() {
        let card = |keyword: Value| {
            let r = ok(json!({
                "kind": "kanji", "character": "\u{2E80}", "in_kanjidic": false, "keyword": keyword,
                "onyomi": [], "kunyomi": [], "meanings": [], "strokes": null, "grade": null, "jlpt": null,
                "newspaper_rank": null, "tags": [], "estimated_frequency": null,
                "reading_mix": {"major": [], "rare": []}, "components": [], "kanji_reading": null,
                "vocabulary": [], "vocabulary_total": 0, "used_in_kanji": []
            }));
            let (Outcome::Kanji(c), Some(x)) = (&r.outcome, &r.card) else { panic!() };
            crate::kanji::format_card_parts(c, &x.shown, x.total, None)
        };
        let lines = |t: String| t.lines().take(4).map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            lines(card(json!("SYNTHETIC-LABEL"))),
            ["\u{2E80}  U+2E80", "  Keyword: SYNTHETIC-LABEL", "  Frequency: unknown", "  (not in KANJIDIC)"]
        );
        assert_eq!(lines(card(Value::Null))[..3], ["\u{2E80}  U+2E80", "  Frequency: unknown", "  (not in KANJIDIC)"]);
    }

    #[test]
    fn shortlist_and_entry_round_trip_to_cli_layout() {
        let r = ok(json!({"kind": "shortlist", "matched_by": "word", "groups": [
            {"pick": 1, "id": {"seq": 1, "spelling": "着く", "reading": "つく"}, "rank": 1030, "gloss": "to arrive at; to reach",
             "inflection": null, "alternates": []},
            {"pick": 2, "id": {"seq": 2, "spelling": "付く", "reading": "つく"}, "rank": 1619, "gloss": "to be attached",
             "inflection": {"base": "付く", "labels": ["te-form", "いる"]},
             "alternates": [{"id": {"seq": 2, "spelling": "附く", "reading": "つく"}, "rank": null}]}]}));
        let Outcome::Shortlist(m) = r.outcome else { panic!() };
        let labels: Vec<Option<String>> = m.vias.as_ref().unwrap().iter().map(|v| v.as_ref().map(|v| v.label())).collect();
        let lines = crate::shortlist::format(&m.entries, &m.groups, None, Some(&labels));
        assert!(lines[0].starts_with("1. 着く【つく】  rank 1,030") && lines[0].ends_with("— to arrive at; to reach"), "{lines:?}");
        assert!(lines[1].contains("← te-form + いる") && lines[1].contains("also 附く (unranked)"), "{lines:?}");

        let r = ok(json!({"kind": "entry", "id": {"seq": 1347870, "spelling": "小学校", "reading": "しょうがっこう"},
            "rank": 2883, "ruby": "小[しょう] 学[がっ] 校[こう]",
            "senses": [{"no": 1, "tags": ["n"], "glosses": ["primary school", "elementary school"]}],
            "inflection": null, "spelling_shares": [], "vocabulary": null, "kanji_keywords": {}, "composed_of": [],
            "matched_surface": "小学校", "remainder": "か"}));
        let Outcome::Entry(v) = r.outcome else { panic!() };
        assert_eq!(
            crate::format_entry(&v.entry),
            "小学校【しょうがっこう】 JMdict 1347870  JPDB rank 2,883  ruby 小[しょう] 学[がっ] 校[こう]\n  1. (n) primary school; elementary school"
        );
        assert_eq!(v.prefix.unwrap().remainder, "か");
        assert!(v.display_form.is_none(), "older payloads without the field still parse");
    }

    #[test]
    fn display_form_round_trips_to_cli_heading() {
        let r = ok(json!({"kind": "entry", "id": {"seq": 1602550, "spelling": "膨れる", "reading": "ふくれる"},
            "rank": 8942, "ruby": "膨[ふく] れる", "senses": [{"no": 1, "tags": ["v1"], "glosses": ["to swell"]}],
            "inflection": null, "spelling_shares": [], "vocabulary": null, "kanji_keywords": {}, "composed_of": [],
            "display_form": {"spelling": "ふくれる", "rank": 19585}}));
        let Outcome::Entry(v) = r.outcome else { panic!() };
        let d = v.display_form.as_ref().unwrap();
        assert_eq!(crate::format_display_form(d, &v.entry), "ふくれる  JPDB rank 19,585  (written form of 膨れる【ふくれる】)");
        assert_eq!((v.entry.spelling.as_str(), v.entry.jpdb_rank, v.entry.ruby.as_deref()), ("膨れる", Some(8942), Some("膨[ふく] れる")));
    }
}
