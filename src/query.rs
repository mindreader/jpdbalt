//! Shared lookup flow for the CLI and the HTTP API: mode routing, validation,
//! word-first fallbacks, shortlist grouping and `pick`, with typed results and a
//! JSON rendering. The CLI prints the same results as text.

use crate::inflected::Via;
use crate::kanji::{Host, KanjiCard};
use crate::shares::{GroupWord, Share};
use crate::shortlist::Group;
use crate::Entry;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Invalid input, flag combination or pick.
    BadRequest(String),
    /// Nothing matched.
    NotFound(String),
    Internal(anyhow::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadRequest(m) | Error::NotFound(m) => f.write_str(m),
            Error::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Internal(e)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Internal(e.into())
    }
}

/// Phrase used by flag-combination errors (the CLI appends its usage text to these).
pub const FLAG_MISUSE: &str = "does not take";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Meaning,
    Kanji,
    Vocabulary,
    UsedInKanji,
}

impl Mode {
    pub fn parse(s: &str) -> Result<Mode, Error> {
        Ok(match s {
            "auto" => Mode::Auto,
            "meaning" => Mode::Meaning,
            "kanji" => Mode::Kanji,
            "vocabulary" => Mode::Vocabulary,
            "used-in-kanji" => Mode::UsedInKanji,
            _ => return Err(Error::BadRequest(format!("unknown mode {s:?}"))),
        })
    }
}

/// Matching forms in lookup order with grouping. `vias` is set for word lookups,
/// `matched` (winning English gloss per entry) for meaning lookups.
#[derive(Debug, Clone)]
pub struct Matches {
    pub entries: Vec<Entry>,
    pub vias: Option<Vec<Option<Via>>>,
    pub matched: Option<Vec<String>>,
    pub groups: Vec<Group>,
    /// Set when only a leading part of the query matched (auto mode).
    pub prefix: Option<Prefix>,
}

/// Auto-mode prefix match: the query split at a Unicode scalar boundary into the
/// leading text that matched and the untouched rest, both verbatim.
#[derive(Debug, Clone, PartialEq)]
pub struct Prefix {
    pub matched_surface: String,
    pub remainder: String,
}

/// Longest prefix tried, in Unicode scalars; also bounds the number of probes.
pub const MAX_PREFIX_CHARS: usize = 24;

/// Japanese written characters a prefix may consist of: Han, hiragana, katakana and
/// the marks ー 々 〆 ゝ ゞ ヽ ヾ. Punctuation, Latin and digits end the run.
pub fn is_japanese_written(c: char) -> bool {
    crate::kanji::is_han(c)
        || matches!(c, '\u{3041}'..='\u{3096}' | '\u{309D}'..='\u{309E}' | '\u{30A1}'..='\u{30FA}' | '\u{30FC}'..='\u{30FE}' | '々' | '〆')
}

/// Proper prefixes of `q` to probe, longest first: within the initial run of
/// Japanese written characters, at most [`MAX_PREFIX_CHARS`] scalars long.
pub fn prefix_candidates(q: &str) -> Vec<Prefix> {
    let total = q.chars().count();
    let run = q.chars().take_while(|&c| is_japanese_written(c)).count();
    let longest = run.min(total.saturating_sub(1)).min(MAX_PREFIX_CHARS);
    (1..=longest)
        .rev()
        .map(|n| {
            let cut = q.char_indices().nth(n).map_or(q.len(), |(i, _)| i);
            Prefix { matched_surface: q[..cut].to_string(), remainder: q[cut..].to_string() }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct EntryView {
    pub entry: Entry,
    /// How the query reached this form (word lookups only).
    pub via: Option<Via>,
    pub shares: Vec<Share>,
    pub vocabulary: Option<Vec<GroupWord>>,
    pub prefix: Option<Prefix>,
    /// Words found inside the selected form (see [`crate::compose`]).
    pub composed_of: Vec<crate::compose::Part>,
    /// The exact kana the user typed, when it is an attributable written form of this
    /// entry that is not itself a JMdict row (lookup context only; see [`display_form`]).
    pub display_form: Option<DisplayForm>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayForm {
    pub spelling: String,
    /// That spelling's own attributed JPDB rank (kana evidence), not the entry's.
    pub rank: Option<i64>,
}

/// Alias display for a selected entry: `q` exactly as typed (no romaji conversion,
/// prefix, meaning or deinflection), all kana, differing from the entry spelling, not a
/// JMdict row of the same sequence/reading, and recorded as kana evidence for exactly
/// this sequence/reading in `spelling_rank`.
pub fn display_form(conn: &Connection, q: &str, e: &Entry) -> Result<Option<DisplayForm>, Error> {
    use wana_kana::IsJapaneseStr;
    if q.is_empty() || q == e.spelling || !q.is_kana() {
        return Ok(None);
    }
    let row: Option<i64> = conn
        .prepare_cached(
            "SELECT k.rank FROM spelling_rank k
             WHERE k.seq = ?1 AND k.reading = ?2 AND k.spelling = ?3 AND k.kana_evidence = 1
               AND NOT EXISTS (SELECT 1 FROM form f WHERE f.seq = ?1 AND f.reading = ?2 AND f.spelling = ?3)",
        )?
        .query_row(params![e.seq, e.reading, q], |r| r.get(0))
        .optional()?;
    Ok(row.map(|rank| DisplayForm { spelling: q.to_string(), rank: Some(rank) }))
}
#[derive(Debug, Clone)]
pub enum Outcome {
    Shortlist(Matches),
    Entry(Box<EntryView>),
    Kanji(Box<KanjiCard>),
    UsedInKanji { ch: char, hosts: Vec<Host> },
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    it.next().filter(|_| it.next().is_none())
}

/// Kana (either script) or romaji → hiragana; anything else is rejected.
fn kana_reading(s: &str) -> Result<String, Error> {
    use wana_kana::{ConvertJapanese, IsJapaneseStr};
    let n = crate::normalize_query(s);
    if !n.is_empty() && n.as_str().is_kana() {
        Ok(n.as_str().to_hiragana())
    } else {
        Err(Error::BadRequest(format!("--kanji-reading needs kana or romaji, got {s:?}")))
    }
}

/// The routing every caller shares. `reading` is the exact dictionary-reading filter
/// for word modes; `kanji_reading` (kana or romaji) filters kanji-card vocabulary by
/// the character's aligned reading and is valid only in kanji mode.
pub fn lookup(
    conn: &Connection,
    q: &str,
    mode: Mode,
    reading: Option<&str>,
    pick: Option<usize>,
    kanji_reading: Option<&str>,
) -> Result<Outcome, Error> {
    if pick == Some(0) {
        return Err(Error::BadRequest("--pick needs a positive number".into()));
    }
    if kanji_reading.is_some() && mode != Mode::Kanji {
        return Err(Error::BadRequest(format!("--kanji-reading needs --kanji; this mode {FLAG_MISUSE} it")));
    }
    match mode {
        Mode::UsedInKanji => {
            if reading.is_some() || pick.is_some() {
                return Err(Error::BadRequest(format!("--used-in-kanji {FLAG_MISUSE} --reading or --pick")));
            }
            let Some(ch) = single_char(q) else {
                return Err(Error::BadRequest(format!("--used-in-kanji needs a single character, got {q:?}")));
            };
            let hosts = crate::kanji::used_in(conn, ch)?;
            if hosts.is_empty() {
                return Err(Error::NotFound(format!("no KanjiVG glyph has {ch} as a labeled component")));
            }
            Ok(Outcome::UsedInKanji { ch, hosts })
        }
        Mode::Kanji => {
            if reading.is_some() || pick.is_some() {
                return Err(Error::BadRequest(format!("--kanji {FLAG_MISUSE} --reading or --pick")));
            }
            let Some(ch) = single_char(q) else {
                return Err(Error::BadRequest(format!("--kanji needs a single character, got {q:?}")));
            };
            let kr = kanji_reading.map(kana_reading).transpose()?;
            match crate::kanji::card(conn, ch, kr.as_deref())? {
                Some(card) => Ok(Outcome::Kanji(Box::new(card))),
                None => Err(Error::NotFound(format!("no kanji card for {ch}"))),
            }
        }
        Mode::Auto | Mode::Meaning | Mode::Vocabulary => word_lookup(conn, q, mode, reading, pick),
    }
}

fn by_meaning(conn: &Connection, q: &str, reading: Option<&str>) -> Result<Matches, Error> {
    let hits = crate::meaning::search(conn, q, reading)?;
    let (entries, glosses): (Vec<_>, Vec<_>) = hits.into_iter().map(|h| (h.entry, h.gloss)).unzip();
    Ok(Matches { entries, vias: None, matched: Some(glosses), groups: Vec::new(), prefix: None })
}

/// Word-first: exact spelling/reading (romaji converted) plus POS-checked
/// deinflections; only when neither matches, a lone Han character falls back to its
/// kanji card, then the query is tried as English meanings. Vocabulary mode never
/// falls back.
fn word_lookup(conn: &Connection, q: &str, mode: Mode, reading: Option<&str>, pick: Option<usize>) -> Result<Outcome, Error> {
    let mut m = if mode == Mode::Meaning {
        by_meaning(conn, q, reading)?
    } else {
        let words = |text: &str| -> Result<Matches, Error> {
            let found = crate::inflected::lookup_inflected(conn, text, reading)?;
            let (entries, vias): (Vec<_>, Vec<_>) = found.into_iter().map(|f| (f.entry, f.via)).unzip();
            Ok(Matches { entries, vias: Some(vias), matched: None, groups: Vec::new(), prefix: None })
        };
        let mut m = words(&crate::normalize_query(q))?;
        // Whole query first; on a miss, the longest matching leading Japanese run.
        if m.entries.is_empty() && mode == Mode::Auto {
            for p in prefix_candidates(q) {
                let pm = words(&p.matched_surface)?;
                if !pm.entries.is_empty() {
                    m = Matches { prefix: Some(p), ..pm };
                    break;
                }
            }
        }
        if m.entries.is_empty() && mode == Mode::Auto {
            if let Some(ch) = single_char(q).filter(|&c| crate::kanji::is_han(c) && reading.is_none() && pick.is_none()) {
                if let Some(card) = crate::kanji::card(conn, ch, None)? {
                    return Ok(Outcome::Kanji(Box::new(card)));
                }
            }
            m = by_meaning(conn, q, reading)?;
        }
        m
    };
    if m.entries.is_empty() {
        return Err(Error::NotFound(format!("no exact entry for {q}")));
    }
    // Shortlist and pick both count groups (JMdict sequence + reading).
    m.groups = crate::shortlist::group(&m.entries);
    let index = match (pick, m.groups.len()) {
        (Some(n), len) if n > len => {
            return Err(Error::BadRequest(format!("--pick {n} is out of range; {q} has {len} matches")))
        }
        (Some(n), _) => m.groups[n - 1].primary,
        (None, 1) => m.groups[0].primary,
        (None, _) => return Ok(Outcome::Shortlist(m)),
    };
    let via = m.vias.as_mut().and_then(|v| v[index].take());
    let entry = m.entries.swap_remove(index);
    let alias = if m.matched.is_none() && m.prefix.is_none() && via.is_none() {
        display_form(conn, q, &entry)?
    } else {
        None
    };
    let mut v = view(conn, entry, via, mode == Mode::Vocabulary)?;
    v.prefix = m.prefix;
    v.display_form = alias;
    Ok(Outcome::Entry(Box::new(v)))
}

fn view(conn: &Connection, entry: Entry, via: Option<Via>, vocabulary: bool) -> Result<EntryView, Error> {
    let shares = crate::shares::spelling_shares(conn, entry.seq, &entry.reading)?;
    let vocabulary = if vocabulary { Some(crate::vocabulary(conn, &entry.spelling, &entry.reading)?) } else { None };
    let composed_of = crate::compose::compose(conn, &entry.spelling, &entry.reading, entry.ruby.as_deref())?;
    Ok(EntryView { entry, via, shares, vocabulary, prefix: None, composed_of, display_form: None })
}

/// Exact form by its stable ID tuple; no normalization, no inflection.
pub fn entry(conn: &Connection, seq: i64, spelling: &str, reading: &str, vocabulary: bool) -> Result<EntryView, Error> {
    let found = crate::lookup(conn, spelling, Some(reading))?
        .into_iter()
        .find(|e| e.seq == seq && e.spelling == spelling && e.reading == reading);
    match found {
        Some(e) => view(conn, e, None, vocabulary),
        None => Err(Error::NotFound(format!("no entry {seq} {spelling}【{reading}】"))),
    }
}

// ---- JSON ----

fn id(seq: i64, spelling: &str, reading: &str) -> Value {
    json!({"seq": seq, "spelling": spelling, "reading": reading})
}

fn via_json(v: &Option<Via>) -> Value {
    match v {
        Some(v) => json!({"base": v.base, "labels": v.labels}),
        None => Value::Null,
    }
}

fn shortlist_json(m: &Matches) -> Value {
    let glosses = crate::shortlist::row_glosses(&m.entries, &m.groups, m.matched.as_deref());
    let groups: Vec<Value> = m
        .groups
        .iter()
        .zip(glosses)
        .enumerate()
        .map(|(i, (g, gloss))| {
            let e = &m.entries[g.primary];
            let alternates: Vec<Value> = g
                .alternates
                .iter()
                .map(|&a| {
                    let x = &m.entries[a];
                    json!({"id": id(x.seq, &x.spelling, &x.reading), "rank": x.jpdb_rank})
                })
                .collect();
            json!({
                "pick": i + 1,
                "id": id(e.seq, &e.spelling, &e.reading),
                "rank": e.jpdb_rank,
                "gloss": gloss,
                "inflection": m.vias.as_ref().map_or(Value::Null, |v| via_json(&v[g.primary])),
                "alternates": alternates,
            })
        })
        .collect();
    let mut out = json!({
        "kind": "shortlist",
        "matched_by": if m.matched.is_some() { "meaning" } else { "word" },
        "groups": groups,
    });
    add_prefix(&mut out, &m.prefix);
    out
}

/// Prefix fields are present only on prefix matches.
fn add_prefix(out: &mut Value, p: &Option<Prefix>) {
    if let (Some(p), Some(o)) = (p, out.as_object_mut()) {
        o.insert("matched_surface".into(), p.matched_surface.clone().into());
        o.insert("remainder".into(), p.remainder.clone().into());
    }
}

fn vocab_json(w: &GroupWord) -> Value {
    json!({"id": id(w.seq, &w.spelling, &w.reading), "word_rank": w.word_rank, "gloss": w.gloss, "ruby": w.ruby})
}

fn entry_view_json(conn: &Connection, v: &EntryView) -> Result<Value, Error> {
    let e = &v.entry;
    let mut has_form = conn.prepare_cached("SELECT 1 FROM form WHERE seq = ?1 AND spelling = ?2 AND reading = ?3")?;
    let mut shares = Vec::new();
    for s in &v.shares {
        let exists = has_form.query_row(params![e.seq, s.spelling, e.reading], |_| Ok(())).optional()?.is_some();
        shares.push(json!({
            "id": if exists { id(e.seq, &s.spelling, &e.reading) } else { Value::Null },
            "spelling": s.spelling,
            "rank": s.rank,
            "percent": s.percent,
            "kana_evidence": s.kana_evidence,
        }));
    }
    let senses: Vec<Value> = e
        .senses
        .iter()
        .map(|s| json!({"no": s.no, "tags": s.tags.split_whitespace().collect::<Vec<_>>(), "glosses": s.glosses}))
        .collect();
    let mut out = json!({
        "kind": "entry",
        "id": id(e.seq, &e.spelling, &e.reading),
        "rank": e.jpdb_rank,
        "ruby": e.ruby,
        "senses": senses,
        "inflection": via_json(&v.via),
        "spelling_shares": shares,
        "vocabulary": v.vocabulary.as_ref().map(|w| w.iter().map(vocab_json).collect::<Vec<_>>()),
        "kanji_keywords": crate::kanji::keywords(conn, &e.spelling)?,
        "composed_of": v.composed_of.iter().map(|p| json!({"id": id(p.seq, &p.spelling, &p.reading), "gloss": p.gloss})).collect::<Vec<_>>(),
    });
    add_prefix(&mut out, &v.prefix);
    if let (Some(d), Some(o)) = (&v.display_form, out.as_object_mut()) {
        o.insert("display_form".into(), json!({"spelling": d.spelling, "rank": d.rank}));
    }
    Ok(out)
}

fn host_json(h: &Host) -> Value {
    json!({"character": h.ch, "direct": h.direct, "meaning": h.meaning, "newspaper_rank": h.freq})
}

fn kanji_json(conn: &Connection, c: &KanjiCard) -> Result<Value, Error> {
    let hosts = match &c.component_of {
        Some(h) => h.clone(),
        None => crate::kanji::navigable_hosts(conn, c.ch)?,
    };
    let kd = c.kanjidic.as_ref();
    let split = |s: Option<&String>| s.map_or(Vec::new(), |s| s.split_whitespace().map(str::to_string).collect::<Vec<_>>());
    let major: Vec<Value> = c
        .reading_mix
        .iter()
        .filter(|r| r.is_major())
        .map(|r| {
            json!({"kana": r.kana, "share": r.share,
                   "example": {"spelling": r.example_spelling, "reading": r.example_reading}})
        })
        .collect();
    let rare: Vec<&str> = c.reading_mix.iter().filter(|r| !r.is_major()).map(|r| r.kana.as_str()).collect();
    let mut out = json!({
        "kind": "kanji",
        "character": c.ch.to_string(),
        "codepoint": format!("U+{:04X}", c.ch as u32),
        "in_kanjidic": kd.is_some(),
        "keyword": c.keyword,
        "onyomi": split(kd.map(|k| &k.onyomi)),
        "kunyomi": split(kd.map(|k| &k.kunyomi)),
        "meanings": kd.map_or(Vec::new(), |k| k.meanings.clone()),
        "strokes": kd.and_then(|k| k.strokes),
        "grade": kd.and_then(|k| k.grade),
        "jlpt": kd.and_then(|k| k.jlpt),
        "newspaper_rank": kd.and_then(|k| k.freq),
        "tags": split(kd.map(|k| &k.tags)),
        "estimated_frequency": c.study_rank.map(|r| json!({"band": crate::kanji::study_band(r), "rank": r})),
        "reading_mix": {"major": major, "rare": rare},
        "components": c.components.iter().map(|x| json!({"element": x.element, "meaning": x.meaning})).collect::<Vec<_>>(),
        "kanji_reading": c.kanji_reading,
        "vocabulary": c.shown_vocabulary().iter().map(vocab_json).collect::<Vec<_>>(),
        "vocabulary_total": c.vocabulary.len(),
        "used_in_kanji": hosts.iter().map(host_json).collect::<Vec<_>>(),
    });
    // Present only on fallback cards, so older clients and servers are unaffected.
    if c.component_of.is_some() {
        out["component_only"] = Value::Bool(true);
    }
    Ok(out)
}

fn used_in_json(ch: char, hosts: &[Host]) -> Value {
    json!({
        "kind": "used_in_kanji",
        "character": ch.to_string(),
        "hosts": hosts.iter().map(host_json).collect::<Vec<_>>(),
    })
}

pub fn outcome_json(conn: &Connection, o: &Outcome) -> Result<Value, Error> {
    Ok(match o {
        Outcome::Shortlist(m) => shortlist_json(m),
        Outcome::Entry(v) => entry_view_json(conn, v)?,
        Outcome::Kanji(c) => kanji_json(conn, c)?,
        Outcome::UsedInKanji { ch, hosts } => used_in_json(*ch, hosts),
    })
}

pub fn lookup_json(
    conn: &Connection,
    q: &str,
    mode: &str,
    reading: Option<&str>,
    pick: Option<usize>,
    kanji_reading: Option<&str>,
) -> Result<Value, Error> {
    let o = lookup(conn, q, Mode::parse(mode)?, reading, pick, kanji_reading)?;
    outcome_json(conn, &o)
}

pub fn entry_json(conn: &Connection, seq: i64, spelling: &str, reading: &str, vocabulary: bool) -> Result<Value, Error> {
    let v = entry(conn, seq, spelling, reading, vocabulary)?;
    entry_view_json(conn, &v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surfaces(q: &str) -> Vec<(String, String)> {
        prefix_candidates(q).into_iter().map(|p| (p.matched_surface, p.remainder)).collect()
    }

    #[test]
    fn prefixes_stay_in_the_leading_japanese_run() {
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(surfaces("行くか"), [s("行く", "か"), s("行", "くか")]);
        // Punctuation, spaces and Latin end the run; the remainder is kept verbatim.
        assert_eq!(surfaces("食べた！ ok"), [s("食べた", "！ ok"), s("食べ", "た！ ok"), s("食", "べた！ ok")]);
        assert_eq!(surfaces("コーヒー々x"), [s("コーヒー々", "x"), s("コーヒー", "々x"), s("コーヒ", "ー々x"), s("コー", "ヒー々x"), s("コ", "ーヒー々x")]);
        assert!(surfaces("tsukuka").is_empty() && surfaces("wait for").is_empty() && surfaces("「行く」").is_empty());
        assert!(surfaces("行").is_empty(), "single scalar has no proper prefix");
        // Fixed cap on prefix length and probe count.
        let long = "あ".repeat(40);
        let c = prefix_candidates(&long);
        assert_eq!(c.len(), MAX_PREFIX_CHARS);
        assert_eq!(c[0].matched_surface.chars().count(), MAX_PREFIX_CHARS);
        assert_eq!(c[0].remainder.chars().count(), 40 - MAX_PREFIX_CHARS);
    }
}
