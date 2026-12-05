use anyhow::{bail, Result};
use jpdbalt::query::{self, Mode, Outcome};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "usage:
  jpdbalt sources fetch --sources DIR
  jpdbalt import --sources DIR --db PATH
  jpdbalt lookup (--db PATH | --server URL) [--reading READING] [--pick N] [--vocabulary | --meaning] QUERY
  jpdbalt lookup (--db PATH | --server URL) --kanji CHARACTER [--kanji-reading KANA]
  jpdbalt lookup (--db PATH | --server URL) --used-in-kanji CHARACTER
  jpdbalt keywords (--db STORE | --server URL) (get GLYPH | set GLYPH LABEL | reset GLYPH)
  jpdbalt keywords --db STORE (seed TSV | backup NEW_PATH)
import uses --db, else $JPDBALT_DB. lookup uses --db or --server (not both), else a
non-empty $JPDBALT_URL, else $JPDBALT_DB. --server queries a running jpdbalt-server.
keywords edits the personal keyword store read by jpdbalt-server (never the lexicon DB);
seed and backup create a new store and never replace an existing file. keywords uses
--db or --server (not both), else a non-empty $JPDBALT_URL (never $JPDBALT_DB); remote
edits need $JPDBALT_KEYWORD_TOKEN_FILE and https:// or http:// to a loopback address.";

fn take_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    match args.next() {
        Some(v) => Ok(v),
        None => bail!("{flag} needs a value\n{USAGE}"),
    }
}

enum Backend {
    Db(PathBuf),
    Server(String),
}

/// Explicit `--db`/`--server` (mutually exclusive), then a non-empty `JPDBALT_URL`,
/// then the `JPDBALT_DB` rules of [`resolve_db`].
fn resolve_backend(
    db: Option<PathBuf>,
    server: Option<String>,
    env_url: Option<OsString>,
    env_db: Option<OsString>,
) -> Result<Backend> {
    let url = match (db, server, env_url) {
        (Some(_), Some(_), _) => bail!("--db and --server are mutually exclusive\n{USAGE}"),
        (Some(db), None, _) => return Ok(Backend::Db(db)),
        (None, Some(url), _) => url,
        (None, None, Some(env)) if !env.is_empty() => {
            env.into_string().map_err(|_| anyhow::anyhow!("JPDBALT_URL is not valid UTF-8"))?
        }
        (None, None, _) => return Ok(Backend::Db(resolve_db(None, env_db)?)),
    };
    Ok(Backend::Server(jpdbalt::remote::validate_base(&url)?))
}

/// `--db` wins; otherwise a non-empty `JPDBALT_DB`, kept as raw OS bytes.
fn resolve_db(flag: Option<PathBuf>, env: Option<OsString>) -> Result<PathBuf> {
    match (flag, env) {
        (Some(db), _) => Ok(db),
        (None, Some(env)) if !env.is_empty() => Ok(PathBuf::from(env)),
        (None, Some(_)) => bail!("JPDBALT_DB is set but empty; set it to the database path or pass --db PATH\n{USAGE}"),
        (None, None) => bail!("--db is required (or set JPDBALT_DB to the database path)\n{USAGE}"),
    }
}

fn run() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    if cmd == "sources" {
        return sources_fetch(args);
    }
    if cmd == "keywords" {
        return keywords(args);
    }
    let (mut sources, mut db, mut reading, mut word, mut pick) = (None, None, None, None, None);
    let mut server = None;
    let mut kanji_reading = None;
    let (mut vocabulary, mut meaning, mut kanji, mut used_in) = (false, false, false, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--sources" => sources = Some(PathBuf::from(take_value(&mut args, &a)?)),
            "--db" => db = Some(PathBuf::from(take_value(&mut args, &a)?)),
            "--server" => server = Some(take_value(&mut args, &a)?),
            "--reading" => reading = Some(take_value(&mut args, &a)?),
            "--kanji-reading" => kanji_reading = Some(take_value(&mut args, &a)?),
            "--pick" => match take_value(&mut args, &a)?.parse::<usize>() {
                Ok(n) if n >= 1 => pick = Some(n),
                _ => bail!("--pick needs a positive number\n{USAGE}"),
            },
            "--vocabulary" => vocabulary = true,
            "--meaning" => meaning = true,
            "--kanji" => kanji = true,
            "--used-in-kanji" => used_in = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            _ if a.starts_with("--") => bail!("unknown option {a}\n{USAGE}"),
            _ if word.is_none() => word = Some(a),
            _ => bail!("unexpected argument {a}\n{USAGE}"),
        }
    }
    match cmd.as_str() {
        "import" => {
            if server.is_some() {
                bail!("import is always local; --server applies to lookup only\n{USAGE}");
            }
            let db = resolve_db(db, std::env::var_os("JPDBALT_DB"))?;
            let Some(sources) = sources else { bail!("--sources is required\n{USAGE}") };
            let t = Instant::now();
            let st = jpdbalt::import(&sources, &db)?;
            eprintln!("built {} in {:.2?}: {st:?}", db.display(), t.elapsed());
            Ok(ExitCode::SUCCESS)
        }
        "lookup" => {
            let Some(word) = word else { bail!("SPELLING_OR_READING is required\n{USAGE}") };
            let backend =
                resolve_backend(db, server, std::env::var_os("JPDBALT_URL"), std::env::var_os("JPDBALT_DB"))?;
            let conn = match &backend {
                Backend::Db(db) => Some(jpdbalt::open_readonly(db)?),
                Backend::Server(_) => None,
            };
            if [vocabulary, meaning, kanji, used_in].iter().filter(|&&f| f).count() > 1 {
                bail!("--vocabulary, --meaning, --kanji and --used-in-kanji are mutually exclusive\n{USAGE}");
            }
            let mode = if used_in {
                Mode::UsedInKanji
            } else if kanji {
                Mode::Kanji
            } else if meaning {
                Mode::Meaning
            } else if vocabulary {
                Mode::Vocabulary
            } else {
                Mode::Auto
            };
            let (reading, kanji_reading) = (reading.as_deref(), kanji_reading.as_deref());
            let result = match (&backend, &conn) {
                (Backend::Server(url), _) => jpdbalt::remote::lookup(url, &word, mode, reading, pick, kanji_reading)
                    .map(|r| (r.outcome, r.card)),
                (Backend::Db(_), Some(conn)) => {
                    query::lookup(conn, &word, mode, reading, pick, kanji_reading).map(|o| (o, None))
                }
                (Backend::Db(_), None) => unreachable!(),
            };
            let (outcome, card) = match result {
                Ok(o) => o,
                Err(query::Error::NotFound(msg)) => {
                    eprintln!("{msg}");
                    return Ok(ExitCode::from(1));
                }
                Err(query::Error::BadRequest(msg)) if msg.contains(query::FLAG_MISUSE) => bail!("{msg}\n{USAGE}"),
                Err(query::Error::BadRequest(msg)) => bail!("{msg}"),
                Err(query::Error::Internal(e)) => return Err(e),
            };
            match (&outcome, card) {
                (Outcome::Kanji(c), Some(x)) => println!(
                    "{}",
                    jpdbalt::kanji::format_card_parts(c, &x.shown, x.total, x.band.as_ref().map(|(b, r)| (b.as_str(), *r)))
                ),
                _ => print_outcome(&word, &outcome),
            }
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("unknown command {cmd:?}\n{USAGE}"),
    }
}

enum KeywordBackend {
    Local(PathBuf),
    Remote(jpdbalt::remote::keywords::Base),
}

/// Explicit `--db`/`--server` (mutually exclusive), else a non-empty `JPDBALT_URL`.
/// `JPDBALT_DB` names the lexicon, never a keyword store, so it is not consulted.
fn resolve_keyword_backend(
    db: Option<PathBuf>,
    server: Option<String>,
    env_url: Option<OsString>,
) -> Result<KeywordBackend> {
    use jpdbalt::remote::keywords::validate_keyword_base;
    match (db, server, env_url) {
        (Some(_), Some(_), _) => bail!("--db and --server are mutually exclusive\n{USAGE}"),
        (Some(db), None, _) => Ok(KeywordBackend::Local(db)),
        (None, Some(url), _) => Ok(KeywordBackend::Remote(validate_keyword_base(&url)?)),
        (None, None, Some(env)) if !env.is_empty() => {
            let url = env.into_string().map_err(|_| anyhow::anyhow!("JPDBALT_URL is not valid UTF-8"))?;
            Ok(KeywordBackend::Remote(validate_keyword_base(&url)?))
        }
        (None, None, _) => bail!("keywords needs --db STORE or --server URL (or a non-empty JPDBALT_URL)\n{USAGE}"),
    }
}

/// Personal keyword commands: a local store (`--db`) or a server's `/v1/keywords`.
fn keywords(mut args: impl Iterator<Item = String>) -> Result<ExitCode> {
    use jpdbalt::keywords as kw;
    use jpdbalt::remote::keywords::{self as rk, Op};
    let (mut db, mut server) = (None, None);
    let mut rest = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" if db.is_none() && rest.is_empty() => db = Some(PathBuf::from(take_value(&mut args, &a)?)),
            "--server" if server.is_none() && rest.is_empty() => server = Some(take_value(&mut args, &a)?),
            _ => {
                rest.push(a);
                rest.extend(args.by_ref());
            }
        }
    }
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let backend = resolve_keyword_backend(db, server, std::env::var_os("JPDBALT_URL"))?;
    let store = match backend {
        KeywordBackend::Local(store) => store,
        KeywordBackend::Remote(base) => {
            let (glyph, op) = match rest.as_slice() {
                ["get", glyph] => (*glyph, Op::Get),
                ["set", glyph, label] => (*glyph, Op::Set(label.to_string())),
                ["reset", glyph] => (*glyph, Op::Reset),
                ["seed" | "backup", ..] => bail!("seed and backup are local only; use --db STORE\n{USAGE}"),
                _ => bail!("unexpected keywords arguments\n{USAGE}"),
            };
            // Validate arguments before touching the token file.
            kw::validate_glyph(glyph)?;
            if let Op::Set(l) = &op {
                kw::validate_label(l)?;
            }
            let token = rk::token_from_env()?;
            let get = op == Op::Get;
            let label = rk::call(&base, &token, glyph, op)?;
            if get {
                match label {
                    Some(label) => println!("{label}"),
                    None => {
                        eprintln!("no personal keyword for {glyph}");
                        return Ok(ExitCode::from(1));
                    }
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
    };
    match rest.as_slice() {
        ["get", glyph] => match kw::get(&store, glyph)? {
            Some(label) => println!("{label}"),
            None => {
                eprintln!("no personal keyword for {glyph}");
                return Ok(ExitCode::from(1));
            }
        },
        ["set", glyph, label] => kw::set(&store, glyph, label)?,
        ["reset", glyph] => {
            if !kw::reset(&store, glyph)? {
                eprintln!("no personal keyword for {glyph}; nothing changed");
            }
        }
        ["seed", tsv] => eprintln!("created {} with {} keywords", store.display(), kw::seed(&store, std::path::Path::new(tsv))?),
        ["backup", dest] => eprintln!("wrote {dest} with {} keywords", kw::backup(&store, std::path::Path::new(dest))?),
        _ => bail!("unexpected keywords arguments\n{USAGE}"),
    }
    Ok(ExitCode::SUCCESS)
}

/// The only networked command: downloads missing pinned archives, verifying all six.
fn sources_fetch(mut args: impl Iterator<Item = String>) -> Result<ExitCode> {
    if args.next().as_deref() != Some("fetch") {
        bail!("expected `sources fetch`\n{USAGE}");
    }
    let mut dir = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--sources" if dir.is_none() => dir = Some(PathBuf::from(take_value(&mut args, &a)?)),
            _ => bail!("unexpected argument {a}\n{USAGE}"),
        }
    }
    let Some(dir) = dir else { bail!("--sources is required\n{USAGE}") };
    jpdbalt::fetch::fetch(&dir, &mut |name, outcome| match outcome {
        jpdbalt::fetch::Outcome::Present => eprintln!("ok       {name} (sha256 matches, kept)"),
        jpdbalt::fetch::Outcome::Fetched => eprintln!("fetched  {name} (sha256 verified)"),
    })?;
    eprintln!("{} holds all six pinned archives", dir.display());
    Ok(ExitCode::SUCCESS)
}

/// Readable line for an auto-mode prefix match; texts are printed verbatim.
fn print_prefix(p: &Option<query::Prefix>) {
    if let Some(p) = p {
        println!("matched 「{}」 remainder 「{}」", p.matched_surface, p.remainder);
    }
}

fn print_outcome(word: &str, outcome: &Outcome) {
    match outcome {
        Outcome::UsedInKanji { ch, hosts } => println!("{}", jpdbalt::kanji::format_used_in(*ch, hosts)),
        Outcome::Kanji(card) => println!("{}", jpdbalt::kanji::format_card(card)),
        Outcome::Shortlist(m) => {
            print_prefix(&m.prefix);
            let labels: Option<Vec<Option<String>>> =
                m.vias.as_ref().map(|v| v.iter().map(|x| x.as_ref().map(|x| x.label())).collect());
            for line in jpdbalt::shortlist::format(&m.entries, &m.groups, m.matched.as_deref(), labels.as_deref()) {
                println!("{line}");
            }
        }
        Outcome::Entry(v) => {
            let e = &v.entry;
            print_prefix(&v.prefix);
            let surface = v.prefix.as_ref().map_or(word, |p| p.matched_surface.as_str());
            if let Some(via) = &v.via {
                println!("{surface} ← {} ({})", via.base, via.label());
            }
            if let Some(d) = &v.display_form {
                println!("{}", jpdbalt::format_display_form(d, e));
            }
            println!("{}", jpdbalt::format_entry(e));
            if !v.composed_of.is_empty() {
                let parts: Vec<_> =
                    v.composed_of.iter().map(|p| format!("{}【{}】 {}", p.spelling, p.reading, p.gloss)).collect();
                println!("\nComposed of: {}", parts.join(" + "));
            }
            if !v.shares.is_empty() {
                println!("\n{}", jpdbalt::shares::format_shares(&v.shares));
            }
            if let Some(vocab) = &v.vocabulary {
                println!("\nVocabulary containing {}【{}】: {}", e.spelling, e.reading, vocab.len());
                for w in vocab {
                    println!("{}", jpdbalt::format_vocab(w));
                }
            }
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_flag_wins_then_env() {
        let p = |s: &str| Some(PathBuf::from(s));
        let e = |s: &str| Some(OsString::from(s));
        assert_eq!(resolve_db(p("/flag.sqlite"), e("/env.sqlite")).unwrap(), PathBuf::from("/flag.sqlite"));
        assert_eq!(resolve_db(p("/flag.sqlite"), e("")).unwrap(), PathBuf::from("/flag.sqlite"));
        assert_eq!(resolve_db(None, e("/env.sqlite")).unwrap(), PathBuf::from("/env.sqlite"));
        assert!(format!("{:#}", resolve_db(None, e("")).unwrap_err()).contains("JPDBALT_DB is set but empty"));
        assert!(format!("{:#}", resolve_db(None, None).unwrap_err()).contains("--db is required"));
    }

    #[test]
    fn backend_precedence() {
        let e = |s: &str| Some(OsString::from(s));
        let url = "http://127.0.0.1:7457";
        let server = |r: Result<Backend>| match r.unwrap() {
            Backend::Server(u) => u,
            Backend::Db(p) => panic!("db {p:?}"),
        };
        let db = |r: Result<Backend>| match r.unwrap() {
            Backend::Db(p) => p,
            Backend::Server(u) => panic!("server {u}"),
        };
        let both = resolve_backend(Some("/a".into()), Some(url.into()), None, None);
        assert!(format!("{:#}", both.err().unwrap()).contains("mutually exclusive"));
        // Explicit flags beat both variables, even invalid ones.
        assert_eq!(server(resolve_backend(None, Some(url.into()), e("ftp://x"), e("/env.db"))), url);
        assert_eq!(db(resolve_backend(Some("/a".into()), None, e("ftp://x"), e(""))), PathBuf::from("/a"));
        // Then a non-empty JPDBALT_URL, then JPDBALT_DB.
        assert_eq!(server(resolve_backend(None, None, e("http://localhost:9/"), e("/env.db"))), "http://localhost:9");
        assert_eq!(db(resolve_backend(None, None, e(""), e("/env.db"))), PathBuf::from("/env.db"));
        assert_eq!(db(resolve_backend(None, None, None, e("/env.db"))), PathBuf::from("/env.db"));
        assert!(resolve_backend(None, None, e("file:///etc/passwd"), e("/env.db")).is_err());
        assert!(resolve_backend(None, Some("http://u:p@h/".into()), None, None).is_err());
        assert!(format!("{:#}", resolve_backend(None, None, None, None).err().unwrap()).contains("--db is required"));
    }

    #[test]
    fn keyword_backend_precedence() {
        let e = |s: &str| Some(OsString::from(s));
        let remote = |r: Result<KeywordBackend>| match r.unwrap() {
            KeywordBackend::Remote(b) => b.url,
            KeywordBackend::Local(p) => panic!("local {p:?}"),
        };
        let err = |r: Result<KeywordBackend>| format!("{:#}", r.err().unwrap());
        let url = "http://127.0.0.1:7457";
        assert!(err(resolve_keyword_backend(Some("/s".into()), Some(url.into()), None)).contains("mutually exclusive"));
        // Explicit --db is local even with a (bad) JPDBALT_URL; explicit --server beats the env.
        assert!(matches!(resolve_keyword_backend(Some("/s".into()), None, e("ftp://x")).unwrap(), KeywordBackend::Local(p) if p.as_path() == std::path::Path::new("/s")));
        assert_eq!(remote(resolve_keyword_backend(None, Some(url.into()), e("https://other"))), url);
        assert_eq!(remote(resolve_keyword_backend(None, None, e("https://kw.example/"))), "https://kw.example");
        // No JPDBALT_DB or other fallback.
        assert!(err(resolve_keyword_backend(None, None, None)).contains("--db STORE or --server URL"));
        assert!(err(resolve_keyword_backend(None, None, e(""))).contains("--db STORE or --server URL"));
        for insecure in ["http://localhost:7457", "http://example.com", "https://u:p@h/", "file:///x"] {
            assert!(resolve_keyword_backend(None, Some(insecure.into()), None).is_err(), "{insecure}");
            assert!(resolve_keyword_backend(None, None, e(insecure)).is_err(), "{insecure}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn env_path_keeps_non_utf8_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let raw = OsString::from_vec(b"/tmp/db-\xff.sqlite".to_vec());
        assert_eq!(resolve_db(None, Some(raw)).unwrap().as_os_str().as_bytes(), b"/tmp/db-\xff.sqlite");
    }
}
