//! English meaning lookup over stored JMdict glosses (never notes or references).
//!
//! Each gloss is one row in a contentless FTS5 index, so a query matches whole tokens
//! or a contiguous token phrase inside a single gloss: `wait` matches "to wait (for)"
//! but not "waiter". Matching is case-insensitive; diacritics are kept significant.

use crate::{Entry, Sense, SENSE_SQL};
use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;

pub const SCHEMA: &str = "
CREATE TABLE gloss (
  id INTEGER PRIMARY KEY,
  form_id INTEGER NOT NULL REFERENCES form(id),
  sense_no INTEGER NOT NULL,
  gloss_no INTEGER NOT NULL
);
CREATE VIRTUAL TABLE gloss_fts USING fts5(
  gloss, content = '', columnsize = 0, tokenize = 'unicode61 remove_diacritics 0'
);";

/// Derives the gloss index from `sense.glosses`; run after JMdict import.
pub fn import(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(
        "INSERT INTO gloss (form_id, sense_no, gloss_no)
           SELECT s.form_id, s.sense_no, j.key FROM sense s, json_each(s.glosses) j
           ORDER BY s.form_id, s.sense_no, j.key;
         INSERT INTO gloss_fts (rowid, gloss)
           SELECT g.id, json_extract(s.glosses, '$[' || g.gloss_no || ']')
           FROM gloss g JOIN sense s ON s.form_id = g.form_id AND s.sense_no = g.sense_no;",
    )?;
    Ok(())
}

pub const MATCH_SQL: &str = "
SELECT g.form_id, g.sense_no, g.gloss_no, json_extract(s.glosses, '$[' || g.gloss_no || ']')
FROM gloss_fts
JOIN gloss g ON g.id = gloss_fts.rowid
JOIN sense s ON s.form_id = g.form_id AND s.sense_no = g.sense_no
WHERE gloss_fts MATCH ?1";

const FORM_SQL: &str = "
SELECT f.seq, f.spelling, f.reading, coalesce(j.rank, k.rank), r.ruby
FROM form f
LEFT JOIN jpdb_rank j ON j.spelling = f.spelling AND j.reading = f.reading
LEFT JOIN spelling_rank k
  ON k.seq = f.seq AND k.reading = f.reading AND k.spelling = f.spelling AND k.kana_evidence = 1
LEFT JOIN furigana r ON r.spelling = f.spelling AND r.reading = f.reading
WHERE f.id = ?1 AND (?2 IS NULL OR f.reading = ?2)";

/// Lowercased gloss without parentheticals, trailing `!?.`, or a leading
/// "to"/"a"/"an"/"the", so "to wait (for)" and "wait!" both reduce to "wait".
pub fn gloss_base(gloss: &str) -> String {
    let mut s = String::new();
    let mut depth = 0u32;
    for c in gloss.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => s.extend(c.to_lowercase()),
            _ => {}
        }
    }
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s = s.trim_end_matches(['!', '?', '.']).trim_end();
    for article in ["to ", "a ", "an ", "the "] {
        if let Some(rest) = s.strip_prefix(article) {
            return rest.to_string();
        }
    }
    s.to_string()
}

/// FTS5 phrase for `query`, or `None` if it holds no word characters to match.
fn fts_phrase(query: &str) -> Option<String> {
    query
        .chars()
        .any(char::is_alphanumeric)
        .then(|| format!("\"{}\"", query.replace('"', "\"\"")))
}

/// Words with a gloss matching `query`, best match per form tiered: gloss reducing
/// exactly to the query (see [`gloss_base`]) in sense 1, in a later sense, then
/// phrase-in-gloss in sense 1, later sense. Within a tier: JPDB rank ascending,
/// unranked last, spelling, reading, sequence — the word shortlist's tie-breaks.
/// A meaning match: the full entry plus the best-matching gloss for the shortlist.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub entry: Entry,
    pub gloss: String,
}

/// Shortlist line like [`crate::format_choice`], but showing the matched gloss.
pub fn format_choice(n: usize, e: &Entry, gloss: &str) -> String {
    let rank = e.jpdb_rank.map_or("unranked".to_string(), |r| format!("rank {}", crate::group_digits(r)));
    format!("{n}. {}【{}】 {rank} — {gloss}", e.spelling, e.reading)
}

pub fn search(conn: &Connection, query: &str, reading: Option<&str>) -> Result<Vec<Hit>> {
    let Some(phrase) = fts_phrase(query) else { return Ok(Vec::new()) };
    let want = gloss_base(query);
    // Per form, the best (tier, sense, gloss position) match; ties go to the earliest gloss.
    let mut best: HashMap<i64, (u8, i64, i64, String)> = HashMap::new();
    let mut stmt = conn.prepare_cached(MATCH_SQL)?;
    let mut rows = stmt.query([phrase])?;
    while let Some(r) = rows.next()? {
        let (form_id, sense_no, gloss_no, gloss): (i64, i64, i64, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let tier = 2 * u8::from(gloss_base(&gloss) != want) + u8::from(sense_no != 1);
        let cand = (tier, sense_no, gloss_no, gloss);
        match best.get(&form_id) {
            Some(cur) if *cur <= cand => {}
            _ => {
                best.insert(form_id, cand);
            }
        }
    }
    let mut form = conn.prepare_cached(FORM_SQL)?;
    let mut senses = conn.prepare_cached(SENSE_SQL)?;
    let mut out = Vec::new();
    for (id, (tier, _, _, gloss)) in best {
        let mut q = form.query(params![id, reading])?;
        let Some(r) = q.next()? else { continue };
        let mut e = Entry {
            seq: r.get(0)?,
            spelling: r.get(1)?,
            reading: r.get(2)?,
            jpdb_rank: r.get(3)?,
            ruby: r.get(4)?,
            senses: Vec::new(),
        };
        let mut sq = senses.query([id])?;
        while let Some(s) = sq.next()? {
            let glosses: String = s.get(2)?;
            e.senses.push(Sense { no: s.get(0)?, tags: s.get(1)?, glosses: serde_json::from_str(&glosses)? });
        }
        out.push((tier, Hit { entry: e, gloss }));
    }
    out.sort_by(|(ta, Hit { entry: a, .. }), (tb, Hit { entry: b, .. })| {
        (ta, a.jpdb_rank.is_none(), a.jpdb_rank, &a.spelling, &a.reading, a.seq)
            .cmp(&(tb, b.jpdb_rank.is_none(), b.jpdb_rank, &b.spelling, &b.reading, b.seq))
    });
    Ok(out.into_iter().map(|(_, h)| h).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gloss_bases() {
        assert_eq!(gloss_base("to wait (for)"), "wait");
        assert_eq!(gloss_base("Wait!"), "wait");
        assert_eq!(gloss_base("to wait and see"), "wait and see");
        assert_eq!(gloss_base("wait tile"), "wait tile");
        assert_eq!(fts_phrase("say \"hi\""), Some("\"say \"\"hi\"\"\"".into()));
        assert_eq!(fts_phrase("?!"), None);
    }
}
