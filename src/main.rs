use anyhow::{bail, Result};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "usage:
  jpdbalt import --sources DIR --db PATH
  jpdbalt lookup --db PATH [--reading READING] [--pick N] [--vocabulary | --meaning] QUERY
  jpdbalt lookup --db PATH --kanji CHARACTER
  jpdbalt lookup --db PATH --used-in-kanji CHARACTER";

/// CJK ideograph blocks (unified, extensions, compatibility), for the kanji-card fallback.
fn is_han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{323AF}')
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    it.next().filter(|_| it.next().is_none())
}

fn take_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    match args.next() {
        Some(v) => Ok(v),
        None => bail!("{flag} needs a value\n{USAGE}"),
    }
}

fn run() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let (mut sources, mut db, mut reading, mut word, mut pick) = (None, None, None, None, None);
    let (mut vocabulary, mut meaning, mut kanji, mut used_in) = (false, false, false, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--sources" => sources = Some(PathBuf::from(take_value(&mut args, &a)?)),
            "--db" => db = Some(PathBuf::from(take_value(&mut args, &a)?)),
            "--reading" => reading = Some(take_value(&mut args, &a)?),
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
    let Some(db) = db else { bail!("--db is required\n{USAGE}") };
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
            if used_in {
                if reading.is_some() || pick.is_some() {
                    bail!("--used-in-kanji does not take --reading or --pick\n{USAGE}");
                }
                let Some(ch) = single_char(&word) else {
                    bail!("--used-in-kanji needs a single character, got {word:?}")
                };
                let hosts = jpdbalt::kanji::used_in(&conn, ch)?;
                if hosts.is_empty() {
                    eprintln!("no KanjiVG glyph has {ch} as a labeled component");
                    return Ok(ExitCode::from(1));
                }
                println!("{}", jpdbalt::kanji::format_used_in(ch, &hosts));
                return Ok(ExitCode::SUCCESS);
            }
            if kanji {
                if reading.is_some() || pick.is_some() {
                    bail!("--kanji does not take --reading or --pick\n{USAGE}");
                }
                let Some(ch) = single_char(&word) else { bail!("--kanji needs a single character, got {word:?}") };
                return match jpdbalt::kanji::lookup(&conn, ch)? {
                    Some(card) => {
                        println!("{card}");
                        Ok(ExitCode::SUCCESS)
                    }
                    None => {
                        eprintln!("no kanji card for {ch}");
                        Ok(ExitCode::from(1))
                    }
                };
            }
            // Word-first: exact spelling/reading (romaji converted); only on a miss fall
            // back to a kanji card for a lone Han character, then to English meanings.
            // Meaning hits carry the matched gloss for the shortlist; word hits don't.
            let mut matched: Option<Vec<String>> = None;
            let mut by_meaning = |conn: &rusqlite::Connection| -> Result<Vec<jpdbalt::Entry>> {
                let hits = jpdbalt::meaning::search(conn, &word, reading.as_deref())?;
                let (entries, glosses) = hits.into_iter().map(|h| (h.entry, h.gloss)).unzip();
                matched = Some(glosses);
                Ok(entries)
            };
            let entries = if meaning {
                by_meaning(&conn)?
            } else {
                let mut entries = jpdbalt::lookup(&conn, &jpdbalt::normalize_query(&word), reading.as_deref())?;
                if entries.is_empty() && !vocabulary {
                    if let Some(ch) = single_char(&word).filter(|&c| is_han(c) && reading.is_none() && pick.is_none()) {
                        if let Some(card) = jpdbalt::kanji::lookup(&conn, ch)? {
                            println!("{card}");
                            return Ok(ExitCode::SUCCESS);
                        }
                    }
                    entries = by_meaning(&conn)?;
                }
                entries
            };
            if entries.is_empty() {
                eprintln!("no exact entry for {word}");
                return Ok(ExitCode::from(1));
            }
            let selected = match (pick, entries.len()) {
                (Some(n), len) if n > len => bail!("--pick {n} is out of range; {word} has {len} matches"),
                (Some(n), _) => &entries[n - 1],
                (None, 1) => &entries[0],
                (None, _) => {
                    for (i, e) in entries.iter().enumerate() {
                        match &matched {
                            Some(g) => println!("{}", jpdbalt::meaning::format_choice(i + 1, e, &g[i])),
                            None => println!("{}", jpdbalt::format_choice(i + 1, e)),
                        }
                    }
                    return Ok(ExitCode::SUCCESS);
                }
            };
            println!("{}", jpdbalt::format_entry(selected));
            let shares = jpdbalt::shares::spelling_shares(&conn, selected.seq, &selected.reading)?;
            if !shares.is_empty() {
                println!("\n{}", jpdbalt::shares::format_shares(&shares));
            }
            if vocabulary {
                let vocab = jpdbalt::vocabulary(&conn, &selected.spelling, &selected.reading)?;
                println!("\nVocabulary containing {}【{}】: {}", selected.spelling, selected.reading, vocab.len());
                for v in &vocab {
                    println!("{}", jpdbalt::format_vocab(v));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("unknown command {cmd:?}\n{USAGE}"),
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
