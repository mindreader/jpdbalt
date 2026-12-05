//! Rebuildable local lexicon: imports pinned Yomitan-format archives into SQLite
//! and answers exact spelling (+ optional reading) lookups.

pub mod cache;
pub mod compose;
pub mod deinflect;
pub mod fetch;
pub mod inflected;
pub mod kanji;
pub mod keywords;
pub mod meaning;
pub mod query;
pub mod remote;
pub mod shares;
pub mod shortlist;

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: &str = "8";
pub const JMDICT_ZIP: &str = "JMdict_english.zip";
pub const JPDB_ZIP: &str = "JPDB_v2.2_Frequency_2024-10-13.zip";
pub const FURIGANA_ZIP: &str = "JmdictFurigana.json.zip";
const JPDB_REVISION: &str = "JPDB v2.2 Frequency 2024-10-13";
pub const JPDB_KANA_ZIP: &str = "JPDB_v2.2_Frequency_Kana_2024-10-13.zip";
const JPDB_KANA_REVISION: &str = "JPDB v2.2 Frequency Kana 2024-10-13";

const SCHEMA: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
-- One row per (JMdict sequence, spelling, reading); sequences are never merged.
CREATE TABLE form (
  id INTEGER PRIMARY KEY,
  seq INTEGER NOT NULL,
  spelling TEXT NOT NULL,
  reading TEXT NOT NULL
);
-- glosses: JSON array of strings, from glossary blocks of numbered sense rows only.
CREATE TABLE sense (
  form_id INTEGER NOT NULL REFERENCES form(id),
  sense_no INTEGER NOT NULL,
  tags TEXT NOT NULL,
  glosses TEXT NOT NULL,
  PRIMARY KEY (form_id, sense_no)
) WITHOUT ROWID;
-- Only (spelling, reading) keys that occur exactly once in the exact JPDB bank.
CREATE TABLE jpdb_rank (
  spelling TEXT NOT NULL,
  reading TEXT NOT NULL,
  rank INTEGER NOT NULL,
  PRIMARY KEY (spelling, reading)
) WITHOUT ROWID;
CREATE TABLE furigana (
  spelling TEXT NOT NULL,
  reading TEXT NOT NULL,
  ruby TEXT NOT NULL,
  PRIMARY KEY (spelling, reading)
) WITHOUT ROWID;
";

/// Exact match on spelling OR stored reading; `?2` NULL means any reading. The UNION
/// of two indexed id probes (`form_key`, `form_reading`) yields each form row once.
/// Rank: exact keyed JPDB rank, else attributed kana evidence for this exact kana
/// form (`shares`). Order: rank ascending, unranked last, spelling, reading, sequence.
pub const LOOKUP_SQL: &str = "
SELECT f.id, f.seq, f.spelling, f.reading, coalesce(j.rank, k.rank) AS best_rank, r.ruby
FROM form f
LEFT JOIN jpdb_rank j ON j.spelling = f.spelling AND j.reading = f.reading
LEFT JOIN spelling_rank k
  ON k.seq = f.seq AND k.reading = f.reading AND k.spelling = f.spelling AND k.kana_evidence = 1
LEFT JOIN furigana r ON r.spelling = f.spelling AND r.reading = f.reading
WHERE f.id IN (SELECT id FROM form WHERE spelling = ?1
               UNION SELECT id FROM form WHERE reading = ?1)
  AND (?2 IS NULL OR f.reading = ?2)
ORDER BY best_rank IS NULL, best_rank, f.spelling, f.reading, f.seq";

pub const SENSE_SQL: &str =
    "SELECT sense_no, tags, glosses FROM sense WHERE form_id = ?1 ORDER BY sense_no";

#[derive(Debug, Default, Clone)]
pub struct ImportStats {
    pub forms: u64,
    pub senses: u64,
    pub senses_without_gloss: u64,
    pub skipped_redirect_rows: u64,
    pub jpdb_keyed_rows: u64,
    pub jpdb_readingless_rows: u64,
    pub jpdb_ranks: u64,
    pub jpdb_ambiguous_keys: u64,
    pub furigana: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sense {
    pub no: i64,
    pub tags: String,
    pub glosses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub seq: i64,
    pub spelling: String,
    pub reading: String,
    pub jpdb_rank: Option<i64>,
    pub ruby: Option<String>,
    pub senses: Vec<Sense>,
}

struct Source {
    name: &'static str,
    sha256: String,
    archive: zip::ZipArchive<Cursor<Vec<u8>>>,
}

fn open_source(dir: &Path, name: &'static str) -> Result<Source> {
    let path = dir.join(name);
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    let archive = zip::ZipArchive::new(Cursor::new(bytes))
        .with_context(|| format!("opening zip {}", path.display()))?;
    Ok(Source { name, sha256, archive })
}

fn read_json(src: &mut Source, member: &str) -> Result<Value> {
    let mut f = src
        .archive
        .by_name(member)
        .with_context(|| format!("{} missing {member}", src.name))?;
    let mut buf = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut buf)?;
    let text = std::str::from_utf8(&buf)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(text).with_context(|| format!("parsing {}:{member}", src.name))
}

fn members_with_prefix(src: &Source, prefix: &str) -> Vec<String> {
    let mut names: Vec<(u32, String)> = src
        .archive
        .file_names()
        .filter_map(|n| {
            let num = n.strip_prefix(prefix)?.strip_suffix(".json")?.parse().ok()?;
            Some((num, n.to_string()))
        })
        .collect();
    names.sort();
    names.into_iter().map(|(_, n)| n).collect()
}

fn index_revision(src: &mut Source) -> Result<String> {
    let idx = read_json(src, "index.json")?;
    idx.get("revision")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{} index.json has no revision", src.name))
}

fn text_of(node: &Value, out: &mut String) {
    match node {
        Value::String(s) => out.push_str(s),
        Value::Array(a) => a.iter().for_each(|n| text_of(n, out)),
        Value::Object(o) => {
            if let Some(c) = o.get("content") {
                text_of(c, out)
            }
        }
        _ => {}
    }
}

fn collect_li(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Array(a) => a.iter().for_each(|n| collect_li(n, out)),
        Value::Object(o) if o.get("tag").and_then(Value::as_str) == Some("li") => {
            let mut s = String::new();
            text_of(node, &mut s);
            out.push(s);
        }
        Value::Object(o) => {
            if let Some(c) = o.get("content") {
                collect_li(c, out)
            }
        }
        _ => {}
    }
}

/// Gloss strings from a Yomitan structured-content definition list. Only
/// `glossary`/`infoGlossary` blocks count; notes, references and forms tables do not.
pub fn extract_glosses(definitions: &Value) -> Vec<String> {
    fn walk(node: &Value, out: &mut Vec<String>) {
        match node {
            Value::Array(a) => a.iter().for_each(|n| walk(n, out)),
            Value::Object(o) => {
                let kind = o
                    .get("data")
                    .and_then(|d| d.get("content"))
                    .and_then(Value::as_str);
                if matches!(kind, Some("glossary" | "infoGlossary")) {
                    let before = out.len();
                    collect_li(node, out);
                    if out.len() == before {
                        let mut s = String::new();
                        text_of(node, &mut s);
                        out.push(s);
                    }
                } else if let Some(c) = o.get("content") {
                    walk(c, out)
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(definitions, &mut out);
    out.retain(|g| !g.trim().is_empty());
    out
}

/// Splits Yomitan definitionTags like "2 v5r vi" into (sense number, remaining tags).
/// Unnumbered rows are single-sense entries.
fn split_sense_tags(tags: &str) -> (i64, String) {
    let mut it = tags.splitn(2, ' ');
    let first = it.next().unwrap_or("");
    match first.parse::<i64>() {
        Ok(n) => (n, it.next().unwrap_or("").to_string()),
        Err(_) => (1, tags.to_string()),
    }
}

/// Renders JmdictFurigana spans as `小[しょう] 学[がっ] 校[こう]`.
pub fn render_ruby(spans: &Value) -> Result<String> {
    let spans = spans.as_array().ok_or_else(|| anyhow!("furigana is not an array"))?;
    let mut parts = Vec::with_capacity(spans.len());
    for s in spans {
        let base = s.get("ruby").and_then(Value::as_str).ok_or_else(|| anyhow!("span without ruby"))?;
        match s.get("rt").and_then(Value::as_str) {
            Some(rt) => parts.push(format!("{base}[{rt}]")),
            None => parts.push(base.to_string()),
        }
    }
    Ok(parts.join(" "))
}

fn import_jmdict(tx: &Connection, src: &mut Source, st: &mut ImportStats) -> Result<()> {
    let banks = members_with_prefix(src, "term_bank_");
    ensure!(!banks.is_empty(), "{} has no term banks", src.name);
    let mut form_ids: HashMap<(i64, String, String), i64> = HashMap::new();
    let mut ins_form = tx.prepare("INSERT INTO form (id, seq, spelling, reading) VALUES (?1, ?2, ?3, ?4)")?;
    let mut ins_sense =
        tx.prepare("INSERT INTO sense (form_id, sense_no, tags, glosses) VALUES (?1, ?2, ?3, ?4)")?;
    // Rare-kana flags (`r` term tag) feed the spelling-share import; temp, dropped there.
    tx.execute_batch("CREATE TEMP TABLE form_term_tags (form_id INTEGER PRIMARY KEY, rare_kana INTEGER NOT NULL)")?;
    let mut ins_tags = tx.prepare("INSERT INTO form_term_tags VALUES (?1, ?2)")?;
    for bank in banks {
        let rows = read_json(src, &bank)?;
        let rows = rows.as_array().ok_or_else(|| anyhow!("{bank} is not an array"))?;
        for row in rows {
            let r = row.as_array().filter(|r| r.len() >= 8).ok_or_else(|| anyhow!("bad row in {bank}"))?;
            let spelling = r[0].as_str().ok_or_else(|| anyhow!("bad term in {bank}"))?;
            let reading = r[1].as_str().ok_or_else(|| anyhow!("bad reading in {bank}"))?;
            let tags = r[2].as_str().unwrap_or("");
            let seq = r[6].as_i64().ok_or_else(|| anyhow!("bad sequence in {bank}"))?;
            // Reading-less rows are search-only redirects ("⟶ target") with no glosses.
            if reading.is_empty() {
                st.skipped_redirect_rows += 1;
                continue;
            }
            let key = (seq, spelling.to_string(), reading.to_string());
            let form_id = match form_ids.get(&key) {
                Some(&id) => id,
                None => {
                    let id = form_ids.len() as i64 + 1;
                    ins_form.execute(params![id, seq, spelling, reading])?;
                    let rare_kana = r[7].as_str().unwrap_or("").split(' ').any(|t| t == "r");
                    ins_tags.execute(params![id, rare_kana])?;
                    form_ids.insert(key, id);
                    id
                }
            };
            // `forms` rows only list variant spellings; they carry no sense data.
            if tags == "forms" || tags.starts_with("forms ") {
                continue;
            }
            let (sense_no, sense_tags) = split_sense_tags(tags);
            let glosses = extract_glosses(&r[5]);
            if glosses.is_empty() {
                st.senses_without_gloss += 1;
            }
            ins_sense
                .execute(params![form_id, sense_no, sense_tags, serde_json::to_string(&glosses)?])
                .with_context(|| format!("sense {sense_no} of {spelling}/{reading} seq {seq}"))?;
            st.senses += 1;
        }
    }
    st.forms = form_ids.len() as u64;
    Ok(())
}

fn import_jpdb(tx: &Connection, src: &mut Source, st: &mut ImportStats) -> Result<()> {
    let banks = members_with_prefix(src, "term_meta_bank_");
    ensure!(!banks.is_empty(), "{} has no term meta banks", src.name);
    tx.execute_batch(
        "CREATE TEMP TABLE jpdb_raw (spelling TEXT NOT NULL, reading TEXT NOT NULL, rank INTEGER NOT NULL);
         CREATE TEMP TABLE jpdb_readingless (spelling TEXT NOT NULL, rank INTEGER NOT NULL);",
    )?;
    {
        let mut ins = tx.prepare("INSERT INTO jpdb_raw VALUES (?1, ?2, ?3)")?;
        let mut ins_readingless = tx.prepare("INSERT INTO jpdb_readingless VALUES (?1, ?2)")?;
        for bank in banks {
            let rows = read_json(src, &bank)?;
            for row in rows.as_array().ok_or_else(|| anyhow!("{bank} is not an array"))? {
                let r = row.as_array().filter(|r| r.len() == 3).ok_or_else(|| anyhow!("bad row in {bank}"))?;
                ensure!(r[1] == "freq", "non-freq row in {bank}");
                let term = r[0].as_str().ok_or_else(|| anyhow!("bad term in {bank}"))?;
                // Reading-less ranks never enter `jpdb_rank`; only the conservative
                // kana attribution in `shares::import` may use them.
                let Some(reading) = r[2].get("reading").and_then(Value::as_str) else {
                    st.jpdb_readingless_rows += 1;
                    if let Some(rank) = r[2].get("value").and_then(Value::as_i64) {
                        ins_readingless.execute(params![term, rank])?;
                    }
                    continue;
                };
                let rank = r[2]
                    .get("frequency")
                    .and_then(|f| f.get("value"))
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("bad frequency for {term} in {bank}"))?;
                ins.execute(params![term, reading, rank])?;
                st.jpdb_keyed_rows += 1;
            }
        }
    }
    st.jpdb_ranks = tx.execute(
        "INSERT INTO jpdb_rank SELECT spelling, reading, min(rank) FROM jpdb_raw
         GROUP BY spelling, reading HAVING count(*) = 1",
        [],
    )? as u64;
    st.jpdb_ambiguous_keys = tx.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM jpdb_raw GROUP BY spelling, reading HAVING count(*) > 1)",
        [],
        |r| r.get(0),
    )?;
    tx.execute_batch("DROP TABLE jpdb_raw")?;
    Ok(())
}

/// Kana ZIP rows keyed by (spelling, reading) whose display value is `<value>㋕` say
/// "this word written in kana has rank <value>". They go to the temp table
/// `jpdb_kana_link` for `shares::import`; nothing else is taken from this archive.
fn import_jpdb_kana_links(tx: &Connection, src: &mut Source) -> Result<()> {
    let banks = members_with_prefix(src, "term_meta_bank_");
    ensure!(!banks.is_empty(), "{} has no term meta banks", src.name);
    tx.execute_batch("CREATE TEMP TABLE jpdb_kana_link (spelling TEXT NOT NULL, reading TEXT NOT NULL, rank INTEGER NOT NULL)")?;
    let mut ins = tx.prepare("INSERT INTO jpdb_kana_link VALUES (?1, ?2, ?3)")?;
    for bank in banks {
        let rows = read_json(src, &bank)?;
        for row in rows.as_array().ok_or_else(|| anyhow!("{bank} is not an array"))? {
            let r = row.as_array().filter(|r| r.len() == 3).ok_or_else(|| anyhow!("bad row in {bank}"))?;
            let (Some(term), Some(reading), Some(freq)) =
                (r[0].as_str(), r[2].get("reading").and_then(Value::as_str), r[2].get("frequency"))
            else {
                continue;
            };
            let value = freq.get("value").and_then(Value::as_i64);
            let display = freq.get("displayValue").and_then(Value::as_str);
            if let (Some(v), Some(d)) = (value, display) {
                if d == format!("{v}㋕") {
                    ins.execute(params![term, reading, v])?;
                }
            }
        }
    }
    Ok(())
}

fn import_furigana(tx: &Connection, src: &mut Source, st: &mut ImportStats) -> Result<Value> {
    let rows = read_json(src, "JmdictFurigana.json")?;
    let mut ins = tx.prepare("INSERT INTO furigana (spelling, reading, ruby) VALUES (?1, ?2, ?3)")?;
    for row in rows.as_array().ok_or_else(|| anyhow!("furigana is not an array"))? {
        let text = row.get("text").and_then(Value::as_str).ok_or_else(|| anyhow!("furigana row without text"))?;
        let reading = row
            .get("reading")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("furigana row without reading"))?;
        let ruby = render_ruby(row.get("furigana").unwrap_or(&Value::Null))?;
        ins.execute(params![text, reading, ruby])
            .with_context(|| format!("furigana {text}/{reading}"))?;
        st.furigana += 1;
    }
    Ok(rows)
}

fn build(path: &Path, sources: &Path) -> Result<ImportStats> {
    let mut jm = open_source(sources, JMDICT_ZIP)?;
    let mut jp = open_source(sources, JPDB_ZIP)?;
    let mut fu = open_source(sources, FURIGANA_ZIP)?;
    let jm_rev = index_revision(&mut jm)?;
    let jp_rev = index_revision(&mut jp)?;
    ensure!(jp_rev == JPDB_REVISION, "{JPDB_ZIP}: expected revision {JPDB_REVISION:?}, got {jp_rev:?}");
    let mut jk = open_source(sources, JPDB_KANA_ZIP)?;
    let jk_rev = index_revision(&mut jk)?;
    ensure!(jk_rev == JPDB_KANA_REVISION, "{JPDB_KANA_ZIP}: expected revision {JPDB_KANA_REVISION:?}, got {jk_rev:?}");

    let mut conn = Connection::open(path)?;
    // The file is unpublished scratch until the build succeeds, so durability is moot.
    conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA foreign_keys = ON;")?;
    let mut st = ImportStats::default();
    let tx = conn.transaction()?;
    tx.execute_batch(SCHEMA)?;
    import_jmdict(&tx, &mut jm, &mut st)?;
    meaning::import(&tx)?;
    kanji::import(&tx, sources)?;
    import_jpdb(&tx, &mut jp, &mut st)?;
    import_jpdb_kana_links(&tx, &mut jk)?;
    shares::import(&tx)?;
    kanji::import_study_freq(&tx)?;
    let furigana = import_furigana(&tx, &mut fu, &mut st)?;
    kanji::import_reading_mix(&tx, &furigana)?;
    drop(furigana);
    tx.execute_batch(
        "CREATE UNIQUE INDEX form_key ON form (spelling, reading, seq);
         CREATE INDEX form_reading ON form (reading);",
    )?;
    {
        let mut ins = tx.prepare("INSERT INTO meta (key, value) VALUES (?1, ?2)")?;
        let s = &st;
        let meta: Vec<(String, String)> = vec![
            ("schema_version".into(), SCHEMA_VERSION.into()),
            ("jmdict.file".into(), jm.name.into()),
            ("jmdict.sha256".into(), jm.sha256.clone()),
            ("jmdict.revision".into(), jm_rev),
            ("jpdb.file".into(), jp.name.into()),
            ("jpdb.sha256".into(), jp.sha256.clone()),
            ("jpdb.revision".into(), jp_rev),
            ("jpdb_kana.file".into(), jk.name.into()),
            ("jpdb_kana.sha256".into(), jk.sha256.clone()),
            ("jpdb_kana.revision".into(), jk_rev),
            ("furigana.file".into(), fu.name.into()),
            ("furigana.sha256".into(), fu.sha256.clone()),
            ("count.forms".into(), s.forms.to_string()),
            ("count.senses".into(), s.senses.to_string()),
            ("count.senses_without_gloss".into(), s.senses_without_gloss.to_string()),
            ("count.jmdict_skipped_redirect_rows".into(), s.skipped_redirect_rows.to_string()),
            ("count.jpdb_keyed_rows".into(), s.jpdb_keyed_rows.to_string()),
            ("count.jpdb_readingless_rows".into(), s.jpdb_readingless_rows.to_string()),
            ("count.jpdb_ranks".into(), s.jpdb_ranks.to_string()),
            ("count.jpdb_ambiguous_keys".into(), s.jpdb_ambiguous_keys.to_string()),
            ("count.furigana".into(), s.furigana.to_string()),
        ];
        for (k, v) in meta {
            ins.execute(params![k, v])?;
        }
    }
    tx.commit()?;
    conn.execute_batch("ANALYZE; PRAGMA journal_mode = DELETE;")?;
    integrity_check(&conn)?;
    conn.close().map_err(|(_, e)| e)?;
    Ok(st)
}

pub fn integrity_check(conn: &Connection) -> Result<()> {
    let res: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    ensure!(res == "ok", "integrity_check: {res}");
    let fk: Option<i64> = conn.query_row("PRAGMA foreign_key_check", [], |r| r.get(0)).optional()?;
    ensure!(fk.is_none(), "foreign_key_check failed");
    Ok(())
}

/// Builds a fresh database at `db` from the archives in `sources`. Never replaces an
/// existing path: the build happens in a sibling temp file which is then hard-linked
/// into place, and linking fails if `db` appeared meanwhile.
pub fn import(sources: &Path, db: &Path) -> Result<ImportStats> {
    if db.symlink_metadata().is_ok() {
        bail!("{} already exists; refusing to overwrite (remove it to rebuild)", db.display());
    }
    let mut tmp_name = db.file_name().ok_or_else(|| anyhow!("database path has no file name"))?.to_owned();
    tmp_name.push(format!("-building-{}", std::process::id()));
    let tmp: PathBuf = db.with_file_name(tmp_name);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("creating temp database {}", tmp.display()))?;
    let result = build(&tmp, sources).and_then(|st| {
        fs::hard_link(&tmp, db)
            .with_context(|| format!("publishing {} (it must not already exist)", db.display()))?;
        Ok(st)
    });
    let _ = fs::remove_file(&tmp);
    result
}

pub fn open_readonly(db: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", db.display()))?;
    let v: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get(0))
        .optional()
        .with_context(|| format!("{} is not a jpdbalt database", db.display()))?;
    ensure!(v.as_deref() == Some(SCHEMA_VERSION), "{}: unsupported schema {v:?}; rebuild it", db.display());
    Ok(conn)
}

/// Romaji queries (ASCII letters, `'`, `-` only) become hiragana via wana_kana, e.g.
/// `tsuku` → `つく`. Anything else, or romaji that doesn't fully convert, is unchanged.
pub fn normalize_query(query: &str) -> String {
    let romaji = !query.is_empty() && query.chars().all(|c| c.is_ascii_alphabetic() || c == '\'' || c == '-');
    if romaji {
        use wana_kana::{ConvertJapanese, IsJapaneseStr};
        let kana = query.to_ascii_lowercase().as_str().to_hiragana();
        if kana.as_str().is_kana() {
            return kana;
        }
    }
    query.to_string()
}

pub fn lookup(conn: &Connection, query: &str, reading: Option<&str>) -> Result<Vec<Entry>> {
    let mut forms = conn.prepare_cached(LOOKUP_SQL)?;
    let mut senses = conn.prepare_cached(SENSE_SQL)?;
    let rows = forms
        .query_map(params![query, reading], |r| {
            Ok((r.get::<_, i64>(0)?, Entry {
                seq: r.get(1)?,
                spelling: r.get(2)?,
                reading: r.get(3)?,
                jpdb_rank: r.get(4)?,
                ruby: r.get(5)?,
                senses: Vec::new(),
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, mut e) in rows {
        let ss = senses
            .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (no, tags, glosses) in ss {
            e.senses.push(Sense { no, tags, glosses: serde_json::from_str(&glosses)? });
        }
        out.push(e);
    }
    Ok(out)
}

/// Display form of a rank or count: ASCII comma thousands groups (`61812` → `61,812`).
pub fn group_digits(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// One shortlist line: `N. spelling【reading】 rank R — first gloss`.
pub fn format_choice(n: usize, e: &Entry) -> String {
    let mut s = format!("{n}. {}【{}】", e.spelling, e.reading);
    match e.jpdb_rank {
        Some(rank) => s.push_str(&format!(" rank {}", group_digits(rank))),
        None => s.push_str(" unranked"),
    }
    if let Some(g) = e.senses.iter().flat_map(|x| x.glosses.first()).next() {
        s.push_str(&format!(" — {g}"));
    }
    s
}

/// Heading for a typed kana spelling shown in place of the entry's own headword: its
/// own rank, no ruby; the canonical entry follows unchanged.
pub fn format_display_form(d: &query::DisplayForm, e: &Entry) -> String {
    let rank = d.rank.map_or("unranked".to_string(), |r| format!("JPDB rank {}", group_digits(r)));
    format!("{}  {rank}  (written form of {}【{}】)", d.spelling, e.spelling, e.reading)
}

pub fn format_entry(e: &Entry) -> String {
    let mut s = format!("{}【{}】 JMdict {}", e.spelling, e.reading, e.seq);
    if let Some(rank) = e.jpdb_rank {
        s.push_str(&format!("  JPDB rank {}", group_digits(rank)));
    }
    if let Some(ruby) = &e.ruby {
        s.push_str(&format!("  ruby {ruby}"));
    }
    for sense in &e.senses {
        s.push_str(&format!("\n  {}.", sense.no));
        if !sense.tags.is_empty() {
            s.push_str(&format!(" ({})", sense.tags));
        }
        s.push(' ');
        s.push_str(&sense.glosses.join("; "));
    }
    s
}

/// A compound containing the selected form: one (sequence, reading) group shown through
/// its best-ranked eligible spelling (see [`shares::collapse`]).
pub type Vocab = shares::GroupWord;

/// Candidate compound forms: strictly longer spellings containing `?1`. Substring
/// search cannot use an index, so this scans `form` once (~300k short rows).
pub const VOCAB_SQL: &str = "
SELECT f.id, f.seq, f.spelling, f.reading, k.rank, r.ruby
FROM form f
LEFT JOIN spelling_rank k ON k.seq = f.seq AND k.reading = f.reading AND k.spelling = f.spelling
LEFT JOIN furigana r ON r.spelling = f.spelling AND r.reading = f.reading
WHERE instr(f.spelling, ?1) > 0 AND f.spelling <> ?1";

/// Alignment units `(text chars, reading)`: an annotated ruby span is indivisible,
/// unannotated kana aligns char by char. `None` when the stored ruby (or, without
/// ruby, an identical kana spelling) does not reproduce spelling and reading exactly.
pub(crate) fn alignment_units(spelling: &str, reading: &str, ruby: Option<&str>) -> Option<Vec<(Vec<char>, String)>> {
    let mut units = Vec::new();
    match ruby {
        Some(ruby) => {
            for tok in ruby.split(' ') {
                match tok.strip_suffix(']').and_then(|t| t.split_once('[')) {
                    Some((base, rt)) if !base.is_empty() && !rt.is_empty() => {
                        units.push((base.chars().collect(), rt.to_string()))
                    }
                    _ if !tok.is_empty() && !tok.contains(['[', ']']) => {
                        units.extend(tok.chars().map(|c| (vec![c], c.to_string())))
                    }
                    _ => return None,
                }
            }
        }
        None if spelling == reading => units.extend(spelling.chars().map(|c| (vec![c], c.to_string()))),
        None => return None,
    }
    let text: String = units.iter().flat_map(|u| u.0.iter()).collect();
    let read: String = units.iter().map(|u| u.1.as_str()).collect();
    (text == spelling && read == reading).then_some(units)
}

/// True if some occurrence of `part` in the compound starts and ends on alignment-unit
/// boundaries and the covered units read exactly `part_reading`.
/// `ruby` if it reproduces `spelling` and `reading` exactly, else None.
pub(crate) fn valid_ruby(spelling: &str, reading: &str, ruby: Option<String>) -> Option<String> {
    ruby.filter(|r| alignment_units(spelling, reading, Some(r)).is_some())
}

pub fn contains_aligned(spelling: &str, reading: &str, ruby: Option<&str>, part: &str, part_reading: &str) -> bool {
    let Some(units) = alignment_units(spelling, reading, ruby) else { return false };
    let part: Vec<char> = part.chars().collect();
    for start in 0..units.len() {
        let (mut chars, mut read) = (Vec::new(), String::new());
        for u in &units[start..] {
            chars.extend_from_slice(&u.0);
            read.push_str(&u.1);
            if chars.len() >= part.len() {
                break;
            }
        }
        if chars == part && read == part_reading {
            return true;
        }
    }
    false
}

/// Vocabulary containing the selected form's spelling with the same aligned reading.
pub fn vocabulary(conn: &Connection, spelling: &str, reading: &str) -> Result<Vec<Vocab>> {
    let mut cands = conn.prepare_cached(VOCAB_SQL)?;
    let mut eligible = Vec::new();
    let mut rows = cands.query([spelling])?;
    while let Some(r) = rows.next()? {
        let (sp, rd, ruby): (String, String, Option<String>) = (r.get(2)?, r.get(3)?, r.get(5)?);
        if contains_aligned(&sp, &rd, ruby.as_deref(), spelling, reading) {
            let ruby = valid_ruby(&sp, &rd, ruby);
            eligible.push(shares::Candidate {
                form_id: r.get(0)?,
                seq: r.get(1)?,
                spelling: sp,
                reading: rd,
                spelling_rank: r.get(4)?,
                ruby,
            });
        }
    }
    shares::collapse(conn, eligible)
}

pub fn format_vocab(v: &Vocab) -> String {
    let mut s = format!("  {}【{}】", v.spelling, v.reading);
    match v.word_rank {
        Some(rank) => s.push_str(&format!(" word rank {}", group_digits(rank))),
        None => s.push_str(" no word rank"),
    }
    if let Some(g) = &v.gloss {
        s.push_str(&format!(" — {g}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vocabulary_ruby_must_reproduce_the_form() {
        let r = |s: &str| Some(s.to_string());
        assert_eq!(valid_ruby("女の子", "おんなのこ", r("女[おんな] の 子[こ]")), r("女[おんな] の 子[こ]"));
        assert_eq!(valid_ruby("女の子", "おんなのこ", r("女[め] の 子[こ]")), None);
        assert_eq!(valid_ruby("今日", "きょう", r("今日[きょう]")), r("今日[きょう]"), "grouped span kept whole");
        assert_eq!(valid_ruby("女の子", "おんなのこ", None), None);
    }

    #[test]
    fn digit_groups() {
        let got: Vec<_> = [0, 7, 999, 1000, 61812, 123456, 1234567, -4712].map(group_digits).into();
        assert_eq!(got, ["0", "7", "999", "1,000", "61,812", "123,456", "1,234,567", "-4,712"]);
    }

    #[test]
    fn glosses_skip_notes_and_references() {
        let defs = json!([{"type": "structured-content", "content": [
            {"tag": "ul", "data": {"content": "glossary"}, "content": [
                {"tag": "li", "content": "to be ...-ing"}, {"tag": "li", "content": ["a ", {"tag": "span", "content": "b"}]}]},
            {"tag": "ul", "data": {"content": "notes"}, "content": {"tag": "li", "content": "a note"}},
            {"tag": "ul", "data": {"content": "references"}, "content": {"tag": "li", "content": "see: x"}}
        ]}]);
        assert_eq!(extract_glosses(&defs), vec!["to be ...-ing", "a b"]);
    }

    #[test]
    fn romaji_queries_become_hiragana() {
        assert_eq!(normalize_query("tsuku"), "つく");
        assert_eq!(normalize_query("TSUKU"), "つく");
        assert_eq!(normalize_query("gakkou"), "がっこう");
        assert_eq!(normalize_query("kon'ya"), "こんや");
        assert_eq!(normalize_query("付く"), "付く");
        assert_eq!(normalize_query("つく"), "つく");
        assert_eq!(normalize_query("q"), "q");
    }

    #[test]
    fn aligned_containment() {
        let r = Some("気[き] が 付[つ] くと");
        assert!(contains_aligned("気が付くと", "きがつくと", r, "付く", "つく"));
        assert!(!contains_aligned("気が付くと", "きがつくと", r, "付く", "づく"));
        assert!(!contains_aligned("気付く", "きづく", Some("気[き] 付[づ] く"), "付く", "つく"));
        // A grouped ruby span cannot be split.
        assert!(!contains_aligned("五月雨", "さみだれ", Some("五月雨[さみだれ]"), "月", "つき"));
        // Without ruby only identical kana spellings align.
        assert!(contains_aligned("くっつく", "くっつく", None, "つく", "つく"));
        assert!(!contains_aligned("張付く", "はりつく", None, "付く", "つく"));
        // Ruby that doesn't reproduce the reading is treated as unavailable.
        assert!(!contains_aligned("気が付く", "きがつく", Some("気[け] が 付[つ] く"), "付く", "つく"));
    }

    #[test]
    fn sense_tags_and_ruby() {
        assert_eq!(split_sense_tags("2 v5r vi"), (2, "v5r vi".into()));
        assert_eq!(split_sense_tags("n"), (1, "n".into()));
        assert_eq!(split_sense_tags("10"), (10, "".into()));
        let spans = json!([{"ruby": "止", "rt": "と"}, {"ruby": "まる"}]);
        assert_eq!(render_ruby(&spans).unwrap(), "止[と] まる");
    }

    #[test]
    fn import_refuses_existing_path() {
        let dir = std::env::temp_dir().join(format!("jpdbalt-clobber-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("existing.sqlite");
        fs::write(&db, b"keep me").unwrap();
        let err = import(Path::new("/nonexistent-sources"), &db).unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"), "{err:#}");
        assert_eq!(fs::read(&db).unwrap(), b"keep me");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_build_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("jpdbalt-fail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("new.sqlite");
        assert!(import(Path::new("/nonexistent-sources"), &db).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
