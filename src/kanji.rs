//! Kanji cards: KANJIDIC (Yomitan kanji banks) + KanjiVG component trees, joined at
//! lookup time with JPDB-ranked vocabulary from the lexicon's `form`/`sense`/`jpdb_rank`.

use anyhow::{anyhow, ensure, Context, Result};
use quick_xml::events::{BytesStart, Event};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::Path;
use unicode_width::UnicodeWidthStr;

pub const KANJIDIC_ZIP: &str = "KANJIDIC_english.zip";
pub const KANJIVG_GZ: &str = "kanjivg-20260714.xml.gz";
/// Vocabulary lines printed per card; the total match count is always shown.
pub const VOCAB_LIMIT: i64 = 10;

const SCHEMA: &str = "
-- One row per KANJIDIC character. meanings: JSON array of strings.
CREATE TABLE kanji (
  ch TEXT PRIMARY KEY,
  onyomi TEXT NOT NULL,
  kunyomi TEXT NOT NULL,
  tags TEXT NOT NULL,
  meanings TEXT NOT NULL,
  strokes INTEGER,
  grade INTEGER,
  jlpt INTEGER,
  freq INTEGER
) WITHOUT ROWID;
-- KanjiVG <g> elements in document order. ord 0 / depth 0 is the root group (the
-- character itself, parent NULL); a component is a named group with no named
-- ancestor below the root (see `first_named`).
CREATE TABLE kanjivg_group (
  ch TEXT NOT NULL,
  ord INTEGER NOT NULL,
  parent INTEGER,
  depth INTEGER NOT NULL,
  element TEXT,
  original TEXT,
  position TEXT,
  radical TEXT,
  phon TEXT,
  part TEXT,
  variant INTEGER NOT NULL,
  PRIMARY KEY (ch, ord)
) WITHOUT ROWID;
";

/// Approximate study frequency per written Han glyph, derived from `jpdb_rank`.
/// score = Σ 1/(best_rank + 100) over distinct ranked spellings containing the glyph
/// (best_rank = min rank over the spelling's readings); score_rank 1 = highest score.
const STUDY_SCHEMA: &str = "
CREATE TABLE kanji_freq (
  ch TEXT PRIMARY KEY,
  score REAL NOT NULL,
  spellings INTEGER NOT NULL,
  best_rank INTEGER NOT NULL,
  score_rank INTEGER NOT NULL UNIQUE
) WITHOUT ROWID;
";

/// Damps the head so a single very frequent word (rank 1 vs 50) does not dominate.
const RANK_OFFSET: f64 = 100.0;

/// Fixed score_rank tiers: (last rank in tier, label).
pub const STUDY_BANDS: [(i64, &str); 5] = [
    (500, "very common"),
    (1000, "common"),
    (2000, "moderate"),
    (3000, "uncommon"),
    (i64::MAX, "rare"),
];

pub fn study_band(score_rank: i64) -> &'static str {
    STUDY_BANDS
        .iter()
        .find(|(last, _)| score_rank <= *last)
        .map_or("rare", |b| b.1)
}

/// CJK ideographs: unified, extension A, compatibility, and supplementary-plane blocks.
pub fn is_han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{323AF}')
}

/// Builds `kanji_freq` from the already-filled `jpdb_rank` table inside the caller's
/// transaction. Returns the number of scored glyphs.
pub fn import_study_freq(conn: &Connection) -> Result<u64> {
    conn.execute_batch(STUDY_SCHEMA)?;
    let mut acc: std::collections::HashMap<char, (f64, i64, i64)> = Default::default();
    {
        // Fixed spelling order keeps float summation, and therefore ties, reproducible.
        let mut stmt = conn.prepare(
            "SELECT spelling, min(rank) FROM jpdb_rank GROUP BY spelling ORDER BY spelling",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let spelling: String = r.get(0)?;
            let rank: i64 = r.get(1)?;
            let mut seen: Vec<char> = spelling.chars().filter(|&c| is_han(c)).collect();
            seen.sort_unstable();
            seen.dedup();
            for c in seen {
                let e = acc.entry(c).or_insert((0.0, 0, i64::MAX));
                e.0 += 1.0 / (rank as f64 + RANK_OFFSET);
                e.1 += 1;
                e.2 = e.2.min(rank);
            }
        }
    }
    let mut scored: Vec<_> = acc.into_iter().collect();
    scored.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then(a.0.cmp(&b.0)));
    let mut ins = conn.prepare(
        "INSERT INTO kanji_freq (ch, score, spellings, best_rank, score_rank) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (i, (c, (score, n, best))) in scored.iter().enumerate() {
        ins.execute(params![c.to_string(), score, n, best, i as i64 + 1])?;
    }
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('count.kanji_freq', ?1)",
        [scored.len().to_string()],
    )?;
    Ok(scored.len() as u64)
}

/// Reading evidence per (glyph, aligned kana): distinct (spelling, reading) pairs with
/// an exact JPDB rank whose JmdictFurigana spans give that glyph alone that kana.
const READING_SCHEMA: &str = "
CREATE TABLE kanji_reading (
  ch TEXT NOT NULL,
  kana TEXT NOT NULL,
  score REAL NOT NULL,
  pairs INTEGER NOT NULL,
  best_spelling TEXT NOT NULL,
  best_reading TEXT NOT NULL,
  best_rank INTEGER NOT NULL,
  PRIMARY KEY (ch, kana)
) WITHOUT ROWID;
";

/// Readings below this raw share (before rounding) go to the Rare line.
pub const MAJOR_SHARE: f64 = 0.02;

/// Builds `kanji_reading` from raw JmdictFurigana rows (`[{text, reading, furigana}]`)
/// and the already-filled `jpdb_rank`. Only spans whose base is exactly one Han
/// character with an `rt` count; multi-character spans and unaligned glyphs are skipped.
/// Each (spelling, reading, glyph, kana) votes once with 1/(rank + 100).
pub fn import_reading_mix(conn: &Connection, rows: &Value) -> Result<u64> {
    use std::collections::{HashMap, HashSet};
    conn.execute_batch(READING_SCHEMA)?;
    let mut rank_of =
        conn.prepare("SELECT rank FROM jpdb_rank WHERE spelling = ?1 AND reading = ?2")?;
    let mut seen: HashSet<(String, String, char, String)> = HashSet::new();
    // (glyph, kana) -> (score, pairs, best (rank, spelling, reading))
    type Evidence = (f64, i64, (i64, String, String));
    let mut acc: HashMap<(char, String), Evidence> = HashMap::new();
    for row in rows
        .as_array()
        .ok_or_else(|| anyhow!("furigana is not an array"))?
    {
        let (Some(text), Some(reading)) = (
            row.get("text").and_then(Value::as_str),
            row.get("reading").and_then(Value::as_str),
        ) else {
            continue;
        };
        let Some(spans) = row.get("furigana").and_then(Value::as_array) else {
            continue;
        };
        let Some(rank) = rank_of
            .query_row([text, reading], |r| r.get::<_, i64>(0))
            .optional()?
        else {
            continue;
        };
        for span in spans {
            let (Some(base), Some(kana)) = (
                span.get("ruby").and_then(Value::as_str),
                span.get("rt").and_then(Value::as_str),
            ) else {
                continue;
            };
            let Some(c) = single_char(base).filter(|&c| is_han(c)) else {
                continue;
            };
            if kana.is_empty() || !seen.insert((text.into(), reading.into(), c, kana.into())) {
                continue;
            }
            let best = (rank, text.to_string(), reading.to_string());
            let e = acc
                .entry((c, kana.to_string()))
                .or_insert((0.0, 0, best.clone()));
            e.0 += 1.0 / (rank as f64 + RANK_OFFSET);
            e.1 += 1;
            if best < e.2 {
                e.2 = best;
            }
        }
    }
    let mut ins = conn.prepare(
        "INSERT INTO kanji_reading (ch, kana, score, pairs, best_spelling, best_reading, best_rank)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for ((c, kana), (score, pairs, (rank, sp, rd))) in &acc {
        ins.execute(params![c.to_string(), kana, score, pairs, sp, rd, rank])?;
    }
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('count.kanji_reading', ?1)",
        [acc.len().to_string()],
    )?;
    Ok(acc.len() as u64)
}

/// Weighted aligned-reading evidence for `ch`, highest score first (ties by kana).
fn reading_mix(conn: &Connection, ch: &str) -> Result<Vec<ReadingShare>> {
    let rows = conn
        .prepare_cached(
            "SELECT kana, score, best_spelling, best_reading FROM kanji_reading
             WHERE ch = ?1 ORDER BY score DESC, kana",
        )?
        .query_map([ch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total: f64 = rows.iter().map(|r| r.1).sum();
    Ok(rows
        .into_iter()
        .map(|(kana, score, example_spelling, example_reading)| ReadingShare {
            kana,
            share: score / total,
            example_spelling,
            example_reading,
        })
        .collect())
}

fn format_reading_mix(mix: &[ReadingShare], s: &mut String) {
    s.push_str("\n  Reading mix:");
    if mix.is_empty() {
        s.push_str(" Unknown — no ranked word aligns a reading to it");
        return;
    }
    let mut rare = Vec::new();
    let mut major = Vec::new();
    for r in mix {
        if r.is_major() {
            major.push((format!("~{:.0}%", r.share * 100.0), r.kana.as_str(), &r.example_spelling, &r.example_reading));
        } else {
            rare.push(r.kana.as_str());
        }
    }
    // Percent right-aligned, reading padded by display width, like the vocabulary table.
    let pct_w = major.iter().map(|m| m.0.len()).max().unwrap_or(0);
    let kana_w = major.iter().map(|m| m.1.width()).max().unwrap_or(0);
    for (pct, kana, sp, rd) in major {
        let pad = " ".repeat(kana_w - kana.width());
        let _ = write!(s, "\n    {pct:>pct_w$} {kana}{pad}  e.g. {sp}【{rd}】");
    }
    if !rare.is_empty() {
        let _ = write!(s, "\n    Rare: {}", rare.join("・"));
    }
}

/// JMdict forms whose spelling contains `?1`, with their attributable spelling rank;
/// `shares::collapse` turns them into one row per (sequence, reading).
const VOCAB_SQL: &str = "
SELECT f.id, f.seq, f.spelling, f.reading, k.rank, r.ruby
FROM form f
LEFT JOIN spelling_rank k ON k.seq = f.seq AND k.reading = f.reading AND k.spelling = f.spelling
LEFT JOIN furigana r ON r.spelling = f.spelling AND r.reading = f.reading
WHERE instr(f.spelling, ?1) > 0";

#[derive(Debug, Default, Clone, PartialEq)]
pub struct KanjiStats {
    pub kanji: u64,
    pub kanjivg_chars: u64,
    pub kanjivg_groups: u64,
}

/// Creates the kanji tables inside the caller's transaction and fills them from
/// `sources`. Expects the lexicon's `meta` table to exist; adds `kanjidic.*`,
/// `kanjivg.*` and `count.kanji*` keys (plain INSERT, so a second import fails).
pub fn import(conn: &Connection, sources: &Path) -> Result<()> {
    let kd_path = sources.join(KANJIDIC_ZIP);
    let kd_bytes = fs::read(&kd_path).with_context(|| format!("reading {}", kd_path.display()))?;
    let kv_path = sources.join(KANJIVG_GZ);
    let kv_bytes = fs::read(&kv_path).with_context(|| format!("reading {}", kv_path.display()))?;
    let mut zip = zip::ZipArchive::new(Cursor::new(&kd_bytes[..]))
        .with_context(|| format!("opening zip {}", kd_path.display()))?;

    conn.execute_batch(SCHEMA)?;
    let mut st = KanjiStats::default();
    let revision = kanjidic_revision(&mut zip)?;
    let mut banks: Vec<(u32, String)> = zip
        .file_names()
        .filter_map(|n| {
            Some((
                n.strip_prefix("kanji_bank_")?
                    .strip_suffix(".json")?
                    .parse()
                    .ok()?,
                n.to_string(),
            ))
        })
        .collect();
    banks.sort();
    ensure!(!banks.is_empty(), "{KANJIDIC_ZIP} has no kanji banks");
    for (_, bank) in banks {
        let rows = zip_json(&mut zip, &bank)?;
        st.kanji +=
            import_kanjidic_bank(conn, &rows).with_context(|| format!("{KANJIDIC_ZIP}:{bank}"))?;
    }
    let gz = flate2::read::GzDecoder::new(&kv_bytes[..]);
    let (chars, groups) = import_kanjivg(conn, BufReader::new(gz))
        .with_context(|| format!("parsing {KANJIVG_GZ}"))?;
    st.kanjivg_chars = chars;
    st.kanjivg_groups = groups;

    let mut ins = conn.prepare("INSERT INTO meta (key, value) VALUES (?1, ?2)")?;
    for (k, v) in [
        ("kanjidic.file", KANJIDIC_ZIP.to_string()),
        (
            "kanjidic.sha256",
            format!("{:x}", Sha256::digest(&kd_bytes)),
        ),
        ("kanjidic.revision", revision),
        ("kanjivg.file", KANJIVG_GZ.to_string()),
        ("kanjivg.sha256", format!("{:x}", Sha256::digest(&kv_bytes))),
        ("count.kanji", st.kanji.to_string()),
        ("count.kanjivg_chars", st.kanjivg_chars.to_string()),
        ("count.kanjivg_groups", st.kanjivg_groups.to_string()),
    ] {
        ins.execute(params![k, v])
            .with_context(|| format!("meta {k}"))?;
    }
    Ok(())
}

fn zip_json(zip: &mut zip::ZipArchive<Cursor<&[u8]>>, member: &str) -> Result<Value> {
    let mut f = zip
        .by_name(member)
        .with_context(|| format!("{KANJIDIC_ZIP} missing {member}"))?;
    let mut buf = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut buf)?;
    let text = std::str::from_utf8(&buf)?;
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
        .with_context(|| format!("parsing {KANJIDIC_ZIP}:{member}"))
}

fn kanjidic_revision(zip: &mut zip::ZipArchive<Cursor<&[u8]>>) -> Result<String> {
    zip_json(zip, "index.json")?
        .get("revision")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{KANJIDIC_ZIP} index.json has no revision"))
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    let c = it.next()?;
    it.next().is_none().then_some(c)
}

/// Yomitan kanji rows: [char, onyomi, kunyomi, tags, [meanings], {stats}].
fn import_kanjidic_bank(conn: &Connection, rows: &Value) -> Result<u64> {
    let mut ins = conn.prepare_cached(
        "INSERT INTO kanji (ch, onyomi, kunyomi, tags, meanings, strokes, grade, jlpt, freq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    let mut n = 0;
    for row in rows
        .as_array()
        .ok_or_else(|| anyhow!("bank is not an array"))?
    {
        let r = row
            .as_array()
            .filter(|r| r.len() == 6)
            .ok_or_else(|| anyhow!("bad row {row}"))?;
        let s = |i: usize| {
            r[i].as_str()
                .ok_or_else(|| anyhow!("bad field {i} in {row}"))
        };
        let ch = s(0)?;
        ensure!(single_char(ch).is_some(), "not one character: {ch:?}");
        let meanings: Vec<&str> = r[4]
            .as_array()
            .ok_or_else(|| anyhow!("bad meanings in {row}"))?
            .iter()
            .map(|m| m.as_str().ok_or_else(|| anyhow!("bad meaning in {row}")))
            .collect::<Result<_>>()?;
        let stat = |k: &str| {
            r[5].get(k)
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<i64>().ok())
        };
        ins.execute(params![
            ch,
            s(1)?,
            s(2)?,
            s(3)?,
            serde_json::to_string(&meanings)?,
            stat("strokes"),
            stat("grade"),
            stat("jlpt"),
            stat("freq")
        ])
        .with_context(|| format!("kanji {ch}"))?;
        n += 1;
    }
    Ok(n)
}

fn attr(e: &BytesStart, name: &[u8]) -> Result<Option<String>> {
    for a in e.attributes() {
        let a = a?;
        if a.key.as_ref() == name {
            return Ok(Some(a.unescape_value()?.into_owned()));
        }
    }
    Ok(None)
}

/// Streams KanjiVG, storing every `<g>` per `<kanji id="kvg:kanji_XXXXX">`.
/// Variant drawings (ids with a `-Suffix`) are skipped; the base drawing is canonical.
fn import_kanjivg(conn: &Connection, input: impl BufRead) -> Result<(u64, u64)> {
    let mut ins = conn.prepare_cached(
        "INSERT INTO kanjivg_group (ch, ord, parent, depth, element, original, position, radical, phon, part, variant)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    let mut reader = quick_xml::Reader::from_reader(input);
    let mut buf = Vec::new();
    let (mut chars, mut groups) = (0u64, 0u64);
    let mut current: Option<String> = None;
    // Open <g> stack of ords; the root group is ord 0.
    let mut stack: Vec<i64> = Vec::new();
    let mut next_ord = 0i64;
    loop {
        let ev = reader.read_event_into(&mut buf)?;
        let (e, empty) = match &ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::End(e) => {
                match e.name().as_ref() {
                    b"g" => {
                        stack.pop();
                    }
                    b"kanji" => current = None,
                    _ => {}
                }
                buf.clear();
                continue;
            }
            Event::Eof => break,
            _ => {
                buf.clear();
                continue;
            }
        };
        match e.name().as_ref() {
            b"kanji" if !empty => {
                let id = attr(e, b"id")?.ok_or_else(|| anyhow!("<kanji> without id"))?;
                let hex = id
                    .strip_prefix("kvg:kanji_")
                    .ok_or_else(|| anyhow!("odd kanji id {id}"))?;
                current = if hex.contains('-') {
                    None
                } else {
                    let cp =
                        u32::from_str_radix(hex, 16).with_context(|| format!("kanji id {id}"))?;
                    let c = char::from_u32(cp).ok_or_else(|| anyhow!("kanji id {id}"))?;
                    chars += 1;
                    Some(c.to_string())
                };
                stack.clear();
                next_ord = 0;
            }
            b"g" if current.is_some() => {
                let ch = current.as_deref().unwrap();
                let ord = next_ord;
                next_ord += 1;
                {
                    let a = |n: &[u8]| attr(e, n);
                    ins.execute(params![
                        ch,
                        ord,
                        stack.last(),
                        stack.len() as i64,
                        a(b"kvg:element")?,
                        a(b"kvg:original")?,
                        a(b"kvg:position")?,
                        a(b"kvg:radical")?,
                        a(b"kvg:phon")?,
                        a(b"kvg:part")?,
                        a(b"kvg:variant")?.as_deref() == Some("true"),
                    ])
                    .with_context(|| format!("group {ord} of {ch}"))?;
                    groups += 1;
                }
                if !empty {
                    stack.push(ord);
                }
            }
            _ => {}
        }
        buf.clear();
    }
    ensure!(chars > 0, "no <kanji> entries");
    Ok((chars, groups))
}

struct Group {
    ord: i64,
    parent: Option<i64>,
    depth: i64,
    element: Option<String>,
    /// KANJIDIC meanings JSON for exactly `element`; no `kvg:original` fallback.
    meanings: Option<String>,
}

/// Per group (same order): named, below the root, and with no named ancestor other
/// than the root. Groups arrive in document order, so parents precede children.
fn first_named(groups: &[Group]) -> Vec<bool> {
    let mut covered: std::collections::HashMap<i64, bool> = Default::default();
    groups
        .iter()
        .map(|g| {
            let named = g.depth > 0 && g.element.is_some();
            let under_named = g.parent.and_then(|p| covered.get(&p).copied()).unwrap_or(false);
            covered.insert(g.ord, named || under_named);
            named && !under_named
        })
        .collect()
}

/// Provisional keyword: the first KANJIDIC meaning of the exact glyph, if any.
fn first_meaning(meanings: &str) -> Result<Option<String>> {
    Ok(serde_json::from_str::<Vec<String>>(meanings)?
        .into_iter()
        .next())
}

/// Provisional keyword of the exact glyph: its first KANJIDIC meaning, if nonempty.
/// Shared by cards and entry `kanji_keywords`; never falls back to variant glyphs.
fn keyword_of(meanings: &str) -> Result<Option<String>> {
    Ok(first_meaning(meanings)?.filter(|k| !k.is_empty()))
}

/// Keywords for the distinct Han glyphs written in `spelling` (one indexed query),
/// keyed by glyph. Glyphs without a KANJIDIC keyword are omitted.
pub fn keywords(conn: &Connection, spelling: &str) -> Result<serde_json::Map<String, Value>> {
    let mut glyphs: Vec<String> = Vec::new();
    for c in spelling.chars().filter(|&c| is_han(c)) {
        let g = c.to_string();
        if !glyphs.contains(&g) {
            glyphs.push(g);
        }
    }
    let mut out = serde_json::Map::new();
    if glyphs.is_empty() {
        return Ok(out);
    }
    let mut stmt =
        conn.prepare_cached("SELECT ch, meanings FROM kanji WHERE ch IN (SELECT value FROM json_each(?1))")?;
    let mut rows = stmt.query([serde_json::to_string(&glyphs)?])?;
    while let Some(r) = rows.next()? {
        if let Some(k) = keyword_of(&r.get::<_, String>(1)?)? {
            out.insert(r.get(0)?, Value::String(k));
        }
    }
    Ok(out)
}

/// KANJIDIC fields for one character, as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct KanjiDic {
    /// Space-separated, as in KANJIDIC.
    pub onyomi: String,
    pub kunyomi: String,
    pub tags: String,
    pub meanings: Vec<String>,
    pub strokes: Option<i64>,
    pub grade: Option<i64>,
    pub jlpt: Option<i64>,
    /// KANJIDIC newspaper rank.
    pub freq: Option<i64>,
}

/// One aligned reading of the character in the reading-mix estimate.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadingShare {
    pub kana: String,
    /// Fraction of the character's weighted evidence (0..=1).
    pub share: f64,
    /// Best-ranked word giving this reading.
    pub example_spelling: String,
    pub example_reading: String,
}

impl ReadingShare {
    /// Shown with a percentage (else listed as Rare).
    pub fn is_major(&self) -> bool {
        self.share >= MAJOR_SHARE
    }
}

/// A labeled immediate KanjiVG component with its own first KANJIDIC meaning.
#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    pub element: String,
    pub meaning: Option<String>,
}

/// Structured kanji card; [`format_card`] renders the CLI text.
#[derive(Debug, Clone, PartialEq)]
pub struct KanjiCard {
    pub ch: char,
    pub kanjidic: Option<KanjiDic>,
    /// Provisional keyword: first KANJIDIC meaning.
    pub keyword: Option<String>,
    /// Study-frequency score rank (`study_band` gives the label).
    pub study_rank: Option<i64>,
    pub reading_mix: Vec<ReadingShare>,
    pub components: Vec<Component>,
    /// Hiragana reading the vocabulary was filtered by, if any.
    pub kanji_reading: Option<String>,
    /// All matching vocabulary groups, by estimated word rank.
    pub vocabulary: Vec<crate::shares::GroupWord>,
    /// Some only on a component-only card: the glyph has neither a KANJIDIC entry nor
    /// its own KanjiVG drawing but is a literal named component of other glyphs
    /// (e.g. 堇). Lists those hosts that are single Han glyphs (the API's
    /// `used_in_kanji`; JSON marks such cards `component_only: true`).
    pub component_of: Option<Vec<Host>>,
}

impl KanjiCard {
    /// Rows the card shows: everything when filtered by reading, else the first
    /// [`VOCAB_LIMIT`].
    pub fn shown_vocabulary(&self) -> &[crate::shares::GroupWord] {
        let n = if self.kanji_reading.is_some() { self.vocabulary.len() } else { self.vocabulary.len().min(VOCAB_LIMIT as usize) };
        &self.vocabulary[..n]
    }
}

/// Formats the kanji card for `ch`, or None when neither KANJIDIC nor KanjiVG has it.
pub fn lookup(conn: &Connection, ch: char) -> Result<Option<String>> {
    Ok(card(conn, ch, None)?.map(|c| format_card(&c)))
}

/// The card for `ch`. With `kanji_reading` (hiragana), vocabulary keeps only words
/// where some single-character ruby span of `ch` reads exactly that, with ruby that
/// reproduces spelling and reading; grouped spans and missing ruby never match.
pub fn card(conn: &Connection, ch: char, kanji_reading: Option<&str>) -> Result<Option<KanjiCard>> {
    let key = ch.to_string();
    let kd = conn
        .query_row(
            "SELECT onyomi, kunyomi, tags, meanings, strokes, grade, jlpt, freq FROM kanji WHERE ch = ?1",
            [&key],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()?;
    let groups = conn
        .prepare_cached(
            "SELECT g.ord, g.parent, g.depth, g.element, k.meanings
             FROM kanjivg_group g LEFT JOIN kanji k ON k.ch = g.element
             WHERE g.ch = ?1 ORDER BY g.ord",
        )?
        .query_map([&key], |r| {
            Ok(Group {
                ord: r.get(0)?,
                parent: r.get(1)?,
                depth: r.get(2)?,
                element: r.get(3)?,
                meanings: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Without KANJIDIC or a drawing, only a literal `kvg:element` (never a
    // `kvg:original` alias) in another glyph makes the character card-worthy.
    let component_only = kd.is_none() && groups.is_empty();
    if component_only
        && !conn
            .prepare_cached("SELECT 1 FROM kanjivg_group WHERE element = ?1 AND depth > 0 AND ch <> ?1")?
            .exists([&key])?
    {
        return Ok(None);
    }
    let (kanjidic, keyword) = match kd {
        Some((onyomi, kunyomi, tags, meanings, strokes, grade, jlpt, freq)) => {
            let keyword = keyword_of(&meanings)?;
            let meanings: Vec<String> = serde_json::from_str(&meanings)?;
            (Some(KanjiDic { onyomi, kunyomi, tags, meanings, strokes, grade, jlpt, freq }), keyword)
        }
        None => (None, None),
    };
    let study_rank = conn
        .query_row("SELECT score_rank FROM kanji_freq WHERE ch = ?1", [&key], |r| r.get::<_, i64>(0))
        .optional()?;
    // First named group on each branch below the root, in document order; unnamed
    // wrappers are traversed, groups below a named one are not shown.
    let mut components = Vec::new();
    for (g, first) in groups.iter().zip(first_named(&groups)) {
        let (true, Some(element)) = (first, g.element.clone()) else { continue };
        let meaning = g.meanings.as_deref().map(first_meaning).transpose()?.flatten();
        components.push(Component { element, meaning });
    }
    let mut stmt = conn.prepare_cached(VOCAB_SQL)?;
    let mut cands = Vec::new();
    let mut rows = stmt.query([&key])?;
    while let Some(r) = rows.next()? {
        let (spelling, reading, ruby): (String, String, Option<String>) = (r.get(2)?, r.get(3)?, r.get(5)?);
        if let Some(kana) = kanji_reading {
            if !crate::contains_aligned(&spelling, &reading, ruby.as_deref(), &key, kana) {
                continue;
            }
        }
        let ruby = crate::valid_ruby(&spelling, &reading, ruby);
        cands.push(crate::shares::Candidate {
            form_id: r.get(0)?,
            seq: r.get(1)?,
            spelling,
            reading,
            spelling_rank: r.get(4)?,
            ruby,
        });
    }
    let vocabulary = crate::shares::collapse(conn, cands)?;
    Ok(Some(KanjiCard {
        ch,
        kanjidic,
        keyword,
        study_rank,
        reading_mix: reading_mix(conn, &key)?,
        components,
        kanji_reading: kanji_reading.map(str::to_string),
        vocabulary,
        component_of: if component_only { Some(navigable_hosts(conn, ch)?) } else { None },
    }))
}

pub fn format_card(c: &KanjiCard) -> String {
    format_card_parts(c, c.shown_vocabulary(), c.vocabulary.len(), c.study_rank.map(|r| (study_band(r), r)))
}

/// [`format_card`] with the shown vocabulary, its total and the frequency band given
/// explicitly, for cards received over the API (which sends only the shown rows and
/// its own band label).
pub fn format_card_parts(
    c: &KanjiCard,
    words: &[crate::shares::GroupWord],
    total: usize,
    band: Option<(&str, i64)>,
) -> String {
    let mut s = format!("{}  U+{:04X}", c.ch, c.ch as u32);
    // Local keywords come from KANJIDIC; a server may also label non-KANJIDIC glyphs.
    if let Some(k) = &c.keyword {
        let _ = write!(s, "\n  Keyword: {k}");
    }
    // Band only; the rank and method are in the README and the API.
    let _ = write!(s, "\n  Frequency: {}", band.map_or("unknown", |b| b.0));
    match &c.kanjidic {
        Some(kd) => {
            let dash = |v: &str| if v.is_empty() { "-".to_string() } else { v.to_string() };
            let _ = write!(
                s,
                "\n  On: {}  Kun: {}\n  Meanings: {}",
                dash(&kd.onyomi),
                dash(&kd.kunyomi),
                dash(&kd.meanings.join("; "))
            );
        }
        None => s.push_str("\n  (not in KANJIDIC)"),
    }
    s.push('\n');
    format_reading_mix(&c.reading_mix, &mut s);

    s.push_str("\n\nComponents (KanjiVG):");
    if c.components.is_empty() {
        s.push_str(" none recorded");
    }
    for comp in &c.components {
        let _ = write!(s, "\n  {}", comp.element);
        if let Some(m) = &comp.meaning {
            let _ = write!(s, "  {m}");
        }
    }
    if let Some(hosts) = &c.component_of {
        let _ = write!(s, "\n\nComponent of (no KanjiVG drawing of its own): {} glyphs", hosts.len());
        for h in hosts {
            s.push_str(&host_row(h));
        }
    }

    let shown = words.len();
    match &c.kanji_reading {
        Some(kana) => {
            let _ = write!(s, "\n\nVocabulary reading {}【{kana}】 ({shown} of {total}):", c.ch);
        }
        None => {
            let _ = write!(s, "\n\nVocabulary ({shown} of {total}):");
        }
    }
    // Columns are padded by terminal display width (CJK cells count 2), so the rank
    // and gloss columns line up on screen.
    let rows: Vec<_> = words
        .iter()
        .map(|w| (format!("{}【{}】", w.spelling, w.reading), w.word_rank.map(crate::group_digits), &w.gloss))
        .collect();
    let n_w = shown.to_string().len();
    let word_w = rows.iter().map(|r| r.0.width()).max().unwrap_or(0);
    let digits_w = rows.iter().filter_map(|r| r.1.as_ref().map(String::len)).max().unwrap_or(0);
    let rank_w = if rows.iter().any(|r| r.1.is_none()) {
        ("word rank ".len() + digits_w).max("no word rank".len())
    } else {
        "word rank ".len() + digits_w
    };
    for (i, (word, rank, gloss)) in rows.iter().enumerate() {
        let pad = " ".repeat(word_w - word.width());
        let rank = match rank {
            Some(d) => format!("word rank {d:>digits_w$}"),
            None => "no word rank".to_string(),
        };
        let _ = match gloss {
            Some(g) => write!(s, "\n  {:>n_w$}. {word}{pad}  {rank:<rank_w$} — {g}", i + 1),
            None => write!(s, "\n  {:>n_w$}. {word}{pad}  {rank}", i + 1),
        };
    }
    s
}

/// Glyphs whose KanjiVG tree has a non-root group with literal `kvg:element = ?1`
/// (`kvg:original` aliases ignored), one row per host. direct = some occurrence has
/// no named ancestor below the root (the card's component boundary), else nested.
/// Ordered by KANJIDIC newspaper rank, unranked last, then code point. The element
/// filter scans `kanjivg_group` (~49k rows, a few ms); ancestor walks use the
/// (ch, ord) primary key.
pub const USED_IN_SQL: &str = "
WITH RECURSIVE up(ch, ord, anc) AS (
  SELECT ch, ord, parent FROM kanjivg_group WHERE element = ?1 AND depth > 0 AND ch <> ?1
  UNION ALL
  SELECT u.ch, u.ord, a.parent FROM up u JOIN kanjivg_group a ON a.ch = u.ch AND a.ord = u.anc
  WHERE a.parent IS NOT NULL
),
occ AS (
  SELECT u.ch, max(a.depth > 0 AND a.element IS NOT NULL) AS nested
  FROM up u JOIN kanjivg_group a ON a.ch = u.ch AND a.ord = u.anc
  GROUP BY u.ch, u.ord
)
SELECT o.ch, min(o.nested) = 0, k.meanings, k.freq
FROM occ o LEFT JOIN kanji k ON k.ch = o.ch
GROUP BY o.ch
ORDER BY k.freq IS NULL, k.freq, o.ch";

#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    pub ch: String,
    pub direct: bool,
    /// First KANJIDIC meaning; None when the glyph is not in KANJIDIC or has none.
    pub meaning: Option<String>,
    pub freq: Option<i64>,
}

pub fn used_in(conn: &Connection, ch: char) -> Result<Vec<Host>> {
    let mut stmt = conn.prepare_cached(USED_IN_SQL)?;
    let rows = stmt
        .query_map([ch.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(ch, direct, meanings, freq)| {
            let meaning = match meanings {
                Some(m) => serde_json::from_str::<Vec<String>>(&m)?.into_iter().next(),
                None => None,
            };
            Ok(Host {
                ch,
                direct,
                meaning,
                freq,
            })
        })
        .collect()
}

pub fn format_used_in(ch: char, hosts: &[Host]) -> String {
    let direct = hosts.iter().filter(|h| h.direct).count();
    let mut s = format!(
        "{ch} as a KanjiVG component: {} glyphs ({direct} direct, {} nested), by KANJIDIC newspaper rank",
        hosts.len(),
        hosts.len() - direct
    );
    for h in hosts {
        s.push_str(&host_row(h));
    }
    s
}

/// Reverse-component hosts that can open a card: single Han glyphs only (KanjiVG
/// hosts always have a drawing, so each is card evidence). Order as `used_in`.
pub fn navigable_hosts(conn: &Connection, ch: char) -> Result<Vec<Host>> {
    let mut hosts = used_in(conn, ch)?;
    hosts.retain(|h| {
        let mut it = h.ch.chars();
        matches!((it.next(), it.next()), (Some(c), None) if is_han(c))
    });
    Ok(hosts)
}

fn host_row(h: &Host) -> String {
    let rank = h.freq.map_or("unranked".to_string(), |f| format!("rank {}", crate::group_digits(f)));
    let kind = if h.direct { "direct" } else { "nested" };
    let meaning = h.meaning.as_deref().unwrap_or("(not in KANJIDIC)");
    format!("\n  {}  {kind}  {rank} — {meaning}", h.ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LEXICON_FIXTURE: &str = "
        CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE form (id INTEGER PRIMARY KEY, seq INTEGER NOT NULL, spelling TEXT NOT NULL, reading TEXT NOT NULL);
        CREATE TABLE sense (form_id INTEGER NOT NULL, sense_no INTEGER NOT NULL, tags TEXT NOT NULL,
          glosses TEXT NOT NULL, PRIMARY KEY (form_id, sense_no)) WITHOUT ROWID;
        CREATE TABLE jpdb_rank (spelling TEXT NOT NULL, reading TEXT NOT NULL, rank INTEGER NOT NULL,
          PRIMARY KEY (spelling, reading)) WITHOUT ROWID;
        CREATE TABLE furigana (spelling TEXT NOT NULL, reading TEXT NOT NULL, ruby TEXT NOT NULL,
          PRIMARY KEY (spelling, reading)) WITHOUT ROWID;
        INSERT INTO form VALUES (1, 1430190, '待つ', 'まつ'), (2, 1220540, '期待', 'きたい'),
          (3, 1, '待遇', 'たいぐう'), (4, 2, '招待', 'しょうたい');
        INSERT INTO sense VALUES (1, 1, 'v5t', '[\"to wait\",\"to await\"]'), (1, 2, '', '[\"to depend on\"]'),
          (2, 1, 'n', '[\"expectation\"]'), (3, 1, 'n', '[\"treatment\"]');
        INSERT INTO jpdb_rank VALUES ('待つ', 'まつ', 102), ('期待', 'きたい', 428),
          ('待遇', 'たいぐう', 7805), ('招待', 'しょうたい', 4712), ('待ち人', 'まちびと', 50);";

    // Verbatim structure of the 待 entry in kanjivg-20260714.xml (paths trimmed).
    const KANJIVG_FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<kanjivg xmlns:kvg='http://kanjivg.tagaini.net'>
<kanji id="kvg:kanji_05f85">
<g id="kvg:05f85" kvg:element="待">
	<g id="kvg:05f85-g1" kvg:element="彳" kvg:position="left" kvg:radical="general">
		<path id="kvg:05f85-s1" d="M0,0"/>
		<g id="kvg:05f85-g2" kvg:element="亻" kvg:variant="true" kvg:original="人">
			<path id="kvg:05f85-s2" d="M0,0"/>
		</g>
	</g>
	<g id="kvg:05f85-g3" kvg:element="寺" kvg:position="right" kvg:phon="寺">
		<g id="kvg:05f85-g4" kvg:element="土" kvg:position="top"><path d="M0,0"/></g>
		<g id="kvg:05f85-g5" kvg:element="寸" kvg:position="bottom"><path d="M0,0"/></g>
	</g>
</g>
</kanji>
<kanji id="kvg:kanji_05f85-Kaisho">
<g id="kvg:05f85-Kaisho" kvg:element="待"><g kvg:element="X"/></g>
</kanji>
<kanji id="kvg:kanji_04e00">
<g id="kvg:04e00" kvg:element="一"><path d="M0,0"/></g>
</kanji>
<kanji id="kvg:kanji_09593">
<g id="kvg:09593" kvg:element="間">
	<g kvg:position="kamae"><g kvg:element="門" kvg:radical="general"/></g>
	<g kvg:element="日"/>
</g>
</kanji>
</kanjivg>"#;

    /// Lexicon fixture plus derived ranks: every keyed rank with a form is attributable.
    fn load_lexicon(conn: &Connection) {
        conn.execute_batch(LEXICON_FIXTURE).unwrap();
        conn.execute_batch(crate::shares::SCHEMA).unwrap();
        derive_ranks(conn);
    }

    fn derive_ranks(conn: &Connection) {
        conn.execute_batch(
            "DELETE FROM spelling_rank; DROP TABLE IF EXISTS word_rank;
             INSERT INTO spelling_rank SELECT f.seq, f.reading, f.spelling, j.rank, 0
               FROM form f JOIN jpdb_rank j ON j.spelling = f.spelling AND j.reading = f.reading;",
        )
        .unwrap();
        crate::shares::import_word_rank(conn).unwrap();
    }

    fn fixture_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        import_study_freq(&conn).unwrap();
        import_reading_mix(&conn, &json!([])).unwrap();
        let bank = json!([["待", "タイ", "ま.つ -ま.ち", "jouyou", ["wait", "depend on"],
            {"freq": "391", "grade": "3", "jlpt": "3", "strokes": "9", "skip": "1-3-6"}],
            ["寺", "ジ", "てら", "jouyou", ["Buddhist temple"], {}]]);
        assert_eq!(import_kanjidic_bank(&conn, &bank).unwrap(), 2);
        assert_eq!(
            import_kanjivg(&conn, KANJIVG_FIXTURE.as_bytes()).unwrap(),
            (3, 11)
        );
        conn
    }

    #[test]
    fn card_for_wait() {
        let conn = fixture_db();
        let card = lookup(&conn, '待').unwrap().unwrap();
        let expected = "待  U+5F85
  Keyword: wait
  Frequency: very common
  On: タイ  Kun: ま.つ -ま.ち
  Meanings: wait; depend on

  Reading mix: Unknown — no ranked word aligns a reading to it

Components (KanjiVG):
  彳
  寺  Buddhist temple

Vocabulary (4 of 4):
  1. 待つ【まつ】        word rank 1 — to wait
  2. 期待【きたい】      word rank 2 — expectation
  3. 招待【しょうたい】  word rank 3
  4. 待遇【たいぐう】    word rank 4 — treatment";
        assert_eq!(card, expected);
    }

    #[test]
    fn kanji_reading_filters_by_single_character_ruby() {
        let conn = fixture_db();
        // 待つ aligns 待[ま]; 期待 aligns 待[たい]; 待遇 has a grouped span; 招待 no ruby.
        conn.execute_batch(
            "INSERT INTO furigana VALUES ('待つ', 'まつ', '待[ま] つ'), ('期待', 'きたい', '期[き] 待[たい]'),
                                         ('待遇', 'たいぐう', '待遇[たいぐう]'), ('待合', 'まちあい', '待[まち] 合[あい]'),
                                         ('招待', 'しょうたい', '招[しょう] 待[だい]');
             INSERT INTO form VALUES (5, 3, '待合', 'まちあい');",
        )
        .unwrap();
        let words = |kana: &str| -> Vec<String> {
            card(&conn, '待', Some(kana)).unwrap().unwrap().vocabulary.into_iter().map(|w| w.spelling).collect()
        };
        assert_eq!(words("ま"), ["待つ"]);
        assert_eq!(words("たい"), ["期待"], "grouped 待遇 and mis-read 招待 (ruby does not round-trip) excluded");
        assert!(words("たいぐう").is_empty());
        let c = card(&conn, '待', Some("ま")).unwrap().unwrap();
        assert!(format_card(&c).ends_with("Vocabulary reading 待【ま】 (1 of 1):\n  1. 待つ【まつ】  word rank 1 — to wait"), "{}", format_card(&c));
        // Unfiltered card shows all four ranked words (待合 is unranked, so 5 groups).
        assert_eq!(card(&conn, '待', None).unwrap().unwrap().vocabulary.len(), 5);
    }

    #[test]
    fn unscored_vocab_rows_say_no_word_rank() {
        let conn = fixture_db();
        // 待合/まちあい is an exact key shared by two sequences: no attributable rank.
        conn.execute_batch(
            "INSERT INTO form VALUES (5, 50, '待合', 'まちあい'), (6, 51, '待合', 'まちあい');
             INSERT INTO sense VALUES (5, 1, 'n', '[\"waiting room\"]');
             INSERT INTO jpdb_rank VALUES ('待合', 'まちあい', 3);
             DELETE FROM spelling_rank; DROP TABLE word_rank;
             INSERT INTO spelling_rank SELECT f.seq, f.reading, f.spelling, j.rank, 0
               FROM form f JOIN jpdb_rank j ON j.spelling = f.spelling AND j.reading = f.reading
               WHERE f.spelling <> '待合';",
        )
        .unwrap();
        crate::shares::import_word_rank(&conn).unwrap();
        let card = lookup(&conn, '待').unwrap().unwrap();
        assert!(
            card.ends_with(
                "Vocabulary (5 of 5):
  1. 待つ【まつ】        word rank 1  — to wait
  2. 期待【きたい】      word rank 2  — expectation
  3. 招待【しょうたい】  word rank 3
  4. 待遇【たいぐう】    word rank 4  — treatment
  5. 待合【まちあい】    no word rank — waiting room"
            ),
            "{card}"
        );
    }

    #[test]
    fn first_named_groups_and_missing_chars() {
        let conn = fixture_db();
        let card = lookup(&conn, '間').unwrap().unwrap();
        assert!(card.contains("(not in KANJIDIC)"), "{card}");
        assert!(!card.contains("Keyword"), "{card}");
        assert!(
            card.contains("Components (KanjiVG):\n  門\n  日\n\nVocabulary"),
            "{card}"
        );
        assert!(
            card.ends_with("Vocabulary (0 of 0):"),
            "{card}"
        );
        assert_eq!(lookup(&conn, 'あ').unwrap(), None);
        let card = lookup(&conn, '一').unwrap().unwrap();
        assert!(
            card.contains("Components (KanjiVG): none recorded\n"),
            "{card}"
        );
    }

    #[test]
    fn vocab_limit_and_stable_order() {
        let conn = fixture_db();
        // Mixed digit lengths and a narrow-Latin spelling; ABC待ち ties 待00 at rank 1
        // and sorts first by spelling. 待05 is 11th and hidden.
        for (i, rank) in [1, 22, 333, 4444, 123456, 999999].into_iter().enumerate() {
            let sp = format!("待{i:02}");
            conn.execute(
                "INSERT INTO form (seq, spelling, reading) VALUES (?1, ?2, 'x')",
                params![100 + i as i64, sp],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jpdb_rank VALUES (?1, 'x', ?2)",
                params![sp, rank],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO form (seq, spelling, reading) VALUES (999, 'ABC待ち', 'えーびーしーまち');
             INSERT INTO sense VALUES (last_insert_rowid(), 1, '', '[\"abc wait\"]');
             INSERT INTO jpdb_rank VALUES ('ABC待ち', 'えーびーしーまち', 1);",
        )
        .unwrap();
        derive_ranks(&conn);
        let card = lookup(&conn, '待').unwrap().unwrap();
        // Equal scores (待00 and ABC待ち, both rank 1) tie-break by sequence.
        let table = "Vocabulary (10 of 11):
   1. 待00【x】                    word rank  1
   2. ABC待ち【えーびーしーまち】  word rank  2 — abc wait
   3. 待01【x】                    word rank  3
   4. 待つ【まつ】                 word rank  4 — to wait
   5. 待02【x】                    word rank  5
   6. 期待【きたい】               word rank  6 — expectation
   7. 待03【x】                    word rank  7
   8. 招待【しょうたい】           word rank  8
   9. 待遇【たいぐう】             word rank  9 — treatment
  10. 待04【x】                    word rank 10";
        assert!(card.ends_with(table), "{card}");
        let rows: Vec<&str> = table.lines().skip(1).collect();
        let col = |r: &str, pat: &str| r[..r.find(pat).unwrap()].width();
        assert!(
            rows.iter()
                .all(|r| col(r, " rank ") == col(rows[0], " rank ")),
            "{card}"
        );
        let glossed: Vec<_> = rows.iter().filter(|r| r.contains(" — ")).collect();
        assert!(
            glossed.iter().all(|r| col(r, " — ") == col(glossed[0], " — ")),
            "{card}"
        );
    }

    // Shapes from the real file: 少 direct; 京 under an unlabeled group (direct); 原
    // under a labeled CDP group (nested); 光 only via kvg:original; 小 itself as root.
    const USED_IN_FIXTURE: &str = r#"<kanjivg xmlns:kvg='http://kanjivg.tagaini.net'>
<kanji id="kvg:kanji_05c0f"><g kvg:element="小"><path d="M0,0"/></g></kanji>
<kanji id="kvg:kanji_05c11"><g kvg:element="少"><g kvg:element="小" kvg:position="top"/><g kvg:element="丿"/></g></kanji>
<kanji id="kvg:kanji_04eac"><g kvg:element="京"><g kvg:element="亠"/><g kvg:position="bottom"><g kvg:element="口"/><g kvg:element="小"/></g></g></kanji>
<kanji id="kvg:kanji_0539f"><g kvg:element="原"><g kvg:element="厂"/><g kvg:element="CDP-8BC4"><g kvg:element="白"/><g kvg:element="小"/></g></g></kanji>
<kanji id="kvg:kanji_05149"><g kvg:element="光"><g kvg:element="⺌" kvg:original="小"/><g kvg:element="儿"/></g></kanji>
<kanji id="kvg:kanji_06b73"><g kvg:element="歳"><g kvg:element="止"/><g kvg:element="小"/><g><g kvg:element="小"/></g></g></kanji>
<kanji id="kvg:kanji_05c16"><g kvg:element="尖"><g kvg:element="小"/><g kvg:element="大"/></g></kanji>
<kanji id="kvg:kanji_05c13"><g kvg:element="尓"><g kvg:element="小"/></g></kanji>
</kanjivg>"#;

    #[test]
    fn used_in_literal_direct_nested_and_order() {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        let bank = json!([
            ["京", "", "", "", ["capital", "10**16"], {"freq": "74"}],
            ["原", "", "", "", ["meadow"], {"freq": "172"}],
            ["歳", "", "", "", ["year-end"], {"freq": "269"}],
            ["少", "", "", "", ["few", "little"], {"freq": "287"}],
            ["尖", "", "", "", ["be pointed"], {}],
            ["光", "", "", "", ["ray"], {"freq": "1"}]
        ]);
        import_kanjidic_bank(&conn, &bank).unwrap();
        import_kanjivg(&conn, USED_IN_FIXTURE.as_bytes()).unwrap();
        let hosts = used_in(&conn, '小').unwrap();
        let got: Vec<_> = hosts
            .iter()
            .map(|h| (h.ch.as_str(), h.direct, h.freq))
            .collect();
        assert_eq!(
            got,
            [
                ("京", true, Some(74)),
                ("原", false, Some(172)),
                ("歳", true, Some(269)),
                ("少", true, Some(287)),
                ("尓", true, None),
                ("尖", true, None)
            ]
        );
        assert_eq!(
            format_used_in('小', &hosts),
            "小 as a KanjiVG component: 6 glyphs (5 direct, 1 nested), by KANJIDIC newspaper rank
  京  direct  rank 74 — capital
  原  nested  rank 172 — meadow
  歳  direct  rank 269 — year-end
  少  direct  rank 287 — few
  尓  direct  unranked — (not in KANJIDIC)
  尖  direct  unranked — be pointed"
        );
        assert!(used_in(&conn, '⺌').unwrap().iter().all(|h| h.ch != "小"));
        assert!(
            used_in(&conn, '京').unwrap().is_empty(),
            "roots are not components"
        );
    }

    #[test]
    fn component_meanings_use_exact_glyph_only() {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        import_study_freq(&conn).unwrap();
        import_reading_mix(&conn, &json!([])).unwrap();
        let bank = json!([
            ["小", "", "", "", ["little", "small"], {}],
            ["少", "", "", "", ["few"], {}],
            ["光", "", "", "", ["ray"], {}]
        ]);
        import_kanjidic_bank(&conn, &bank).unwrap();
        import_kanjivg(&conn, USED_IN_FIXTURE.as_bytes()).unwrap();
        let card = lookup(&conn, '少').unwrap().unwrap();
        assert!(card.contains("\n  Keyword: few\n"), "{card}");
        assert!(
            card.contains("Components (KanjiVG):\n  小  little\n  丿\n\nVocabulary"),
            "{card}"
        );
        // ⺌ has kvg:original="小" but no KANJIDIC row of its own: shown bare.
        let card = lookup(&conn, '光').unwrap().unwrap();
        assert!(
            card.contains("Components (KanjiVG):\n  ⺌\n  儿\n\nVocabulary"),
            "{card}"
        );
        assert!(!card.contains("little"), "{card}");
        // In KanjiVG but not KANJIDIC: no keyword line.
        let card = lookup(&conn, '尖').unwrap().unwrap();
        assert!(
            !card.contains("Keyword") && card.contains("\n  小  little\n  大\n"),
            "{card}"
        );
    }

    #[test]
    fn study_freq_weighting_unique_spellings_and_written_glyphs_only() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE jpdb_rank (spelling TEXT NOT NULL, reading TEXT NOT NULL, rank INTEGER NOT NULL,
               PRIMARY KEY (spelling, reading)) WITHOUT ROWID;
             -- 日本: two readings → one vote at the best rank 0. 日々: 日 counted once, 々 is not Han.
             -- 本: one spelling. 人 only via a kana reading of 人: never (readings are ignored).
             INSERT INTO jpdb_rank VALUES ('日本', 'にほん', 0), ('日本', 'にっぽん', 900),
               ('日々', 'ひび', 100), ('本', 'ほん', 300), ('ひと', 'ひと', 5), ('𠮟る', 'しかる', 1900);",
        )
        .unwrap();
        assert_eq!(import_study_freq(&conn).unwrap(), 3);
        import_reading_mix(&conn, &json!([])).unwrap();
        let rows: Vec<(String, f64, i64, i64, i64)> = conn
            .prepare("SELECT ch, score, spellings, best_rank, score_rank FROM kanji_freq ORDER BY score_rank")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
        assert_eq!(
            (rows[0].0.as_str(), rows[0].2, rows[0].3, rows[0].4),
            ("日", 2, 0, 1)
        );
        assert!(close(rows[0].1, 1.0 / 100.0 + 1.0 / 200.0), "{rows:?}");
        assert_eq!((rows[1].0.as_str(), rows[1].2, rows[1].4), ("本", 2, 2));
        assert!(close(rows[1].1, 1.0 / 100.0 + 1.0 / 400.0), "{rows:?}");
        assert_eq!((rows[2].0.as_str(), rows[2].2), ("𠮟", 1));
        assert!(close(rows[2].1, 1.0 / 2000.0));
        assert_eq!(study_band(1), "very common");
        assert_eq!(study_band(500), "very common");
        assert_eq!(study_band(501), "common");
        assert_eq!(study_band(3000), "uncommon");
        assert_eq!(study_band(3001), "rare");

        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE form (id INTEGER PRIMARY KEY, seq INTEGER, spelling TEXT, reading TEXT);
             CREATE TABLE sense (form_id INTEGER, sense_no INTEGER, tags TEXT, glosses TEXT);
             CREATE TABLE furigana (spelling TEXT, reading TEXT, ruby TEXT);",
        )
        .unwrap();
        conn.execute_batch(crate::shares::SCHEMA).unwrap();
        crate::shares::import_word_rank(&conn).unwrap();
        let bank = json!([["人", "ジン", "ひと", "", ["person"], {"freq": "5"}]]);
        import_kanjidic_bank(&conn, &bank).unwrap();
        let card = lookup(&conn, '人').unwrap().unwrap();
        assert!(!card.contains("newspaper"), "{card}");
        assert!(
            card.contains("\n  Frequency: unknown\n"),
            "{card}"
        );
    }

    #[test]
    fn reading_mix_alignment_dedup_threshold_and_unknown() {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        import_study_freq(&conn).unwrap();
        // まち's raw share is just under 2% but rounds to 2%: it must stay Rare.
        conn.execute_batch(
            "DELETE FROM jpdb_rank;
             INSERT INTO jpdb_rank VALUES ('待つ', 'まつ', 100), ('待て', 'まて', 100),
               ('期待', 'きたい', 300), ('招待', 'しょうたい', 300), ('待ち人', 'まちびと', 3545),
               ('待合', 'まちあい', 1000000), ('待待', 'まま', 500), ('待って', 'まって', 1200);",
        )
        .unwrap();
        let rows = json!([
            // 待つ appears twice (as if from two senses/sequences): one vote.
            {"text": "待つ", "reading": "まつ", "furigana": [{"ruby": "待", "rt": "ま"}, {"ruby": "つ"}]},
            {"text": "待つ", "reading": "まつ", "furigana": [{"ruby": "待", "rt": "ま"}, {"ruby": "つ"}]},
            // Same rank as 待つ; ties go to the lower (spelling, reading), so 待つ stays.
            {"text": "待て", "reading": "まて", "furigana": [{"ruby": "待", "rt": "ま"}, {"ruby": "て"}]},
            {"text": "期待", "reading": "きたい", "furigana": [{"ruby": "期", "rt": "き"}, {"ruby": "待", "rt": "たい"}]},
            // Multi-character span: no evidence for 招 or 待.
            {"text": "招待", "reading": "しょうたい", "furigana": [{"ruby": "招待", "rt": "しょうたい"}]},
            {"text": "待ち人", "reading": "まちびと", "furigana": [{"ruby": "待", "rt": "まち"}, {"ruby": "人", "rt": "びと"}]},
            // Unaligned glyph (no rt) and an unranked pair: skipped.
            {"text": "待合", "reading": "まちあい", "furigana": [{"ruby": "待"}, {"ruby": "合", "rt": "あい"}]},
            {"text": "待機", "reading": "たいき", "furigana": [{"ruby": "待", "rt": "たい"}, {"ruby": "機", "rt": "き"}]},
            // Single-digit share, to check percent right-alignment.
            {"text": "待って", "reading": "まって", "furigana": [{"ruby": "待", "rt": "まっ"}, {"ruby": "って"}]},
            // Same glyph twice with the same kana in one pair: one vote.
            {"text": "待待", "reading": "まま", "furigana": [{"ruby": "待", "rt": "ま"}, {"ruby": "待", "rt": "ま"}]}
        ]);
        import_reading_mix(&conn, &rows).unwrap();
        let pairs: i64 = conn
            .query_row(
                "SELECT pairs FROM kanji_reading WHERE ch = '待' AND kana = 'ま'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pairs, 3, "待つ, 待て, 待待 once each");
        let none: i64 = conn
            .query_row("SELECT count(*) FROM kanji_reading WHERE ch = '招' OR kana IN ('しょうたい', 'まちあい')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(none, 0);
        let mut s = String::new();
        format_reading_mix(&reading_mix(&conn, "待").unwrap(), &mut s);
        // ま = 2/200 + 1/600, たい = 1/400, まっ = 1/1300, まち = 1/3645 (raw ≈1.8%).
        let (ma, tai, mat, machi) = (
            2.0 / 200.0 + 1.0 / 600.0,
            1.0 / 400.0,
            1.0 / 1300.0,
            1.0 / 3645.0,
        );
        let total = ma + tai + mat + machi;
        assert!(machi / total < MAJOR_SHARE && (machi / total * 100.0).round() == 2.0);
        let shares = [ma, tai, mat].map(|x| (x / total * 100.0).round());
        assert_eq!(shares, [77.0, 16.0, 5.0]);
        let want = "
    ~77% ま    e.g. 待つ【まつ】
    ~16% たい  e.g. 期待【きたい】
     ~5% まっ  e.g. 待って【まって】
    Rare: まち";
        assert!(s.ends_with(&want), "{s}\nwant {want}");
        let mut s = String::new();
        format_reading_mix(&reading_mix(&conn, "寺").unwrap(), &mut s);
        assert!(
            s.ends_with(": Unknown — no ranked word aligns a reading to it"),
            "{s}"
        );
    }

    #[test]
    fn entry_keywords_match_cards_exact_glyph_distinct() {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        import_study_freq(&conn).unwrap();
        import_reading_mix(&conn, &json!([])).unwrap();
        let bank = json!([
            ["小", "", "", "", ["little", "small"], {}],
            ["少", "", "", "", ["few"], {}],
            ["空", "", "", "", ["", "sky"], {}]
        ]);
        import_kanjidic_bank(&conn, &bank).unwrap();
        import_kanjivg(&conn, USED_IN_FIXTURE.as_bytes()).unwrap();
        // Repeated 小 once; ⺌ (kvg:original 小) and unknown 尖 absent; kana and 々 ignored.
        let k = keywords(&conn, "小少々小⺌尖さ").unwrap();
        assert_eq!(Value::Object(k.clone()), json!({"小": "little", "少": "few"}));
        for (g, kw) in &k {
            let c = card(&conn, g.chars().next().unwrap(), None).unwrap().unwrap();
            assert_eq!(c.keyword.as_deref(), kw.as_str(), "{g}");
        }
        // Empty first meaning: no keyword in either place.
        assert!(keywords(&conn, "空").unwrap().is_empty());
        assert_eq!(card(&conn, '空', None).unwrap().unwrap().keyword, None);
        assert!(keywords(&conn, "ひらがな").unwrap().is_empty());
    }

    #[test]
    fn components_are_first_named_per_branch_and_match_reverse_direct() {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        import_study_freq(&conn).unwrap();
        import_reading_mix(&conn, &json!([])).unwrap();
        // 墾: two unnamed levels over 豸 and 艮 (艮 has a named child 日), then 土.
        // 待: named 彳 with nested 亻, named 寺 with nested 土 and 寸.
        let xml = r#"<kanjivg xmlns:kvg='http://kanjivg.tagaini.net'>
<kanji id="kvg:kanji_058be"><g kvg:element="墾"><g><g><g kvg:element="豸"/><g kvg:element="艮"><g kvg:element="日"/></g></g></g><g kvg:element="土"/></g></kanji>
<kanji id="kvg:kanji_05f85"><g kvg:element="待"><g kvg:element="彳"><g kvg:element="亻"/></g><g kvg:element="寺"><g kvg:element="土"/><g kvg:element="寸"/></g></g></kanji>
</kanjivg>"#;
        import_kanjivg(&conn, xml.as_bytes()).unwrap();
        let comps = |c: char| -> Vec<String> {
            card(&conn, c, None).unwrap().unwrap().components.into_iter().map(|x| x.element).collect()
        };
        assert_eq!(comps('墾'), ["豸", "艮", "土"]);
        assert_eq!(comps('待'), ["彳", "寺"]);
        // Reverse: direct exactly when the element is one of the host's card components.
        for (el, host, direct) in [('豸', "墾", true), ('日', "墾", false), ('土', "墾", true), ('土', "待", false), ('亻', "待", false)] {
            let h = used_in(&conn, el).unwrap();
            let h = h.iter().find(|h| h.ch == host).unwrap_or_else(|| panic!("{el} in {host}"));
            assert_eq!(h.direct, direct, "{el} in {host}");
            assert_eq!(comps(host.chars().next().unwrap()).contains(&el.to_string()), direct);
        }
    }

    #[test]
    fn component_only_glyph_gets_minimal_card() {
        let conn = Connection::open_in_memory().unwrap();
        load_lexicon(&conn);
        conn.execute_batch(SCHEMA).unwrap();
        import_study_freq(&conn).unwrap();
        import_reading_mix(&conn, &json!([])).unwrap();
        import_kanjidic_bank(&conn, &json!([["謹", "キン", "つつし.む", "", ["discreet"], {"freq": "2068"}]])).unwrap();
        // 堇: literal component only. 吅: only a kvg:original alias. 言: own drawing.
        let xml = r#"<kanjivg xmlns:kvg='http://kanjivg.tagaini.net'>
<kanji id="kvg:kanji_08b39"><g kvg:element="謹"><g kvg:element="言"/><g kvg:element="堇"/></g></kanji>
<kanji id="kvg:kanji_09949"><g kvg:element="饉"><g><g kvg:element="⻞" kvg:original="吅"/></g><g kvg:element="堇"/></g></kanji>
<kanji id="kvg:kanji_08a00"><g kvg:element="言"><path d="M0,0"/></g></kanji>
</kanjivg>"#;
        import_kanjivg(&conn, xml.as_bytes()).unwrap();
        let c = card(&conn, '堇', None).unwrap().unwrap();
        assert!(c.kanjidic.is_none() && c.keyword.is_none() && c.components.is_empty() && c.reading_mix.is_empty());
        let hosts: Vec<_> = c.component_of.as_ref().unwrap().iter().map(|h| (h.ch.as_str(), h.direct)).collect();
        assert_eq!(hosts, [("謹", true), ("饉", true)]);
        let text = format_card(&c);
        assert!(text.starts_with("堇  U+5807\n  Frequency: unknown\n  (not in KANJIDIC)\n"), "{text}");
        assert!(text.contains("Components (KanjiVG): none recorded\n\nComponent of (no KanjiVG drawing of its own): 2 glyphs\n  謹  direct  rank 2,068 — discreet\n  饉  direct  unranked — (not in KANJIDIC)\n\nVocabulary (0 of 0):"), "{text}");
        assert!(!text.contains("Keyword") && !text.contains("Meanings"), "{text}");
        // Alias-only and unattested glyphs stay unknown; glyphs with a drawing keep the old card.
        assert_eq!(card(&conn, '吅', None).unwrap(), None);
        assert_eq!(card(&conn, '堽', None).unwrap(), None);
        assert_eq!(card(&conn, '言', None).unwrap().unwrap().component_of, None);
        assert_eq!(card(&conn, '謹', None).unwrap().unwrap().component_of, None);

        // API: the normal kanji shape; the exact-glyph keyword overlay applies as usual.
        let mut v = crate::query::lookup_json(&conn, "堇", "kanji", None, None, None).unwrap();
        assert_eq!((v["kind"].as_str(), v["in_kanjidic"].as_bool(), v["keyword"].is_null()), (Some("kanji"), Some(false), true));
        assert_eq!(v["used_in_kanji"].as_array().unwrap().len(), 2);
        assert_eq!(crate::query::lookup_json(&conn, "堇", "auto", None, None, None).unwrap(), v);
        assert_eq!(v["component_only"], true);
        let kin = crate::query::lookup_json(&conn, "謹", "kanji", None, None, None).unwrap();
        assert!(kin.get("component_only").is_none(), "marker only on fallback cards");
        // Remote CLI renders the same card from the JSON.
        let r = crate::remote::interpret(200, v.to_string().as_bytes()).unwrap();
        let (crate::query::Outcome::Kanji(rc), Some(x)) = (&r.outcome, &r.card) else { panic!() };
        assert_eq!(format_card_parts(rc, &x.shown, x.total, None), text);
        let dir = std::env::temp_dir().join(format!("jpdbalt-a55-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join(crate::keywords::DEFAULT_NAME);
        crate::keywords::set(&store, "堇", "clay").unwrap();
        crate::keywords::apply(&store, &mut v).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(v["keyword"], "clay");
    }
}
