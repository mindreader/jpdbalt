use anyhow::{bail, Result};
use jpdbalt::query::{self, Mode, Outcome};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "usage:
  jpdbalt sources fetch --sources DIR
  jpdbalt import --sources DIR --db PATH
  jpdbalt lookup --db PATH [--reading READING] [--pick N] [--vocabulary | --meaning] QUERY
  jpdbalt lookup --db PATH --kanji CHARACTER [--kanji-reading KANA]
  jpdbalt lookup --db PATH --used-in-kanji CHARACTER
--db defaults to $JPDBALT_DB for import and lookup; an explicit --db wins.";

fn take_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    match args.next() {
        Some(v) => Ok(v),
        None => bail!("{flag} needs a value\n{USAGE}"),
    }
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
    let (mut sources, mut db, mut reading, mut word, mut pick) = (None, None, None, None, None);
    let mut kanji_reading = None;
    let (mut vocabulary, mut meaning, mut kanji, mut used_in) = (false, false, false, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--sources" => sources = Some(PathBuf::from(take_value(&mut args, &a)?)),
            "--db" => db = Some(PathBuf::from(take_value(&mut args, &a)?)),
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
    let db = resolve_db(db, std::env::var_os("JPDBALT_DB"))?;
    match cmd.as_str() {
        "import" => {
            let Some(sources) = sources else { bail!("--sources is required\n{USAGE}") };
            let t = Instant::now();
            let st = jpdbalt::import(&sources, &db)?;
            eprintln!("built {} in {:.2?}: {st:?}", db.display(), t.elapsed());
            Ok(ExitCode::SUCCESS)
        }
        "lookup" => {
            let Some(word) = word else { bail!("SPELLING_OR_READING is required\n{USAGE}") };
            let conn = jpdbalt::open_readonly(&db)?;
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
            let outcome = match query::lookup(&conn, &word, mode, reading.as_deref(), pick, kanji_reading.as_deref()) {
                Ok(o) => o,
                Err(query::Error::NotFound(msg)) => {
                    eprintln!("{msg}");
                    return Ok(ExitCode::from(1));
                }
                Err(query::Error::BadRequest(msg)) if msg.contains(query::FLAG_MISUSE) => bail!("{msg}\n{USAGE}"),
                Err(query::Error::BadRequest(msg)) => bail!("{msg}"),
                Err(query::Error::Internal(e)) => return Err(e),
            };
            print_outcome(&word, &outcome);
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("unknown command {cmd:?}\n{USAGE}"),
    }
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

    #[cfg(unix)]
    #[test]
    fn env_path_keeps_non_utf8_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let raw = OsString::from_vec(b"/tmp/db-\xff.sqlite".to_vec());
        assert_eq!(resolve_db(None, Some(raw)).unwrap().as_os_str().as_bytes(), b"/tmp/db-\xff.sqlite");
    }
}
