//! "Composed of": dictionary words found inside a selected form.
//!
//! The selected form is split into its verified furigana alignment units (ruby
//! groups are never split). Every proper contiguous run of units is probed as an
//! exact JMdict (spelling, aligned reading) form; useful hits are then chosen as
//! non-overlapping spans in spelling order. This is a lexical lookup, not a claim
//! about etymology or which sense applies; parts are not decomposed further.

use anyhow::Result;
use rusqlite::{params, Connection};
use std::cmp::Ordering;

/// Forms with more alignment units are not decomposed; bounds probes to
/// MAX_UNITS·(MAX_UNITS+1)/2 − 1.
pub const MAX_UNITS: usize = 16;

/// JMdict part-of-speech tags that never make a fragment worth showing alone.
const FUNCTION_POS: &[&str] = &["prt", "aux", "aux-v", "aux-adj", "cop", "suf", "pref", "n-suf", "n-pref", "ctr"];

/// JMdict name-type tags; a hit whose lexical senses all carry one is a proper name.
const NAME_TAGS: &[&str] = &[
    "company", "organization", "product", "work", "person", "place", "surname", "given", "serv", "ship", "char",
    "creat", "dei", "doc", "ev", "fict", "group", "leg", "myth", "obj", "relig", "unclass",
];

fn is_pos(t: &str) -> bool {
    matches!(t, "n" | "pn" | "exp" | "int" | "num" | "conj" | "adv" | "adv-to" | "vk" | "vz" | "vn" | "vr" | "v-unspec")
        || FUNCTION_POS.contains(&t)
        || ["adj-", "v1", "v2", "v4", "v5", "vs"].iter().any(|p| t.starts_with(p))
}

/// A sense with a part of speech outside particles, auxiliaries and affixes.
fn is_lexical(tags: &str) -> bool {
    tags.split_whitespace().any(|t| is_pos(t) && !FUNCTION_POS.contains(&t))
}

fn is_name(tags: &str) -> bool {
    tags.split_whitespace().any(|t| NAME_TAGS.contains(&t))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub seq: i64,
    pub spelling: String,
    pub reading: String,
    /// First gloss of the first lexical sense (a common-word sense if there is one).
    pub gloss: String,
}

#[derive(Debug, Clone)]
struct Cand {
    part: Part,
    name_only: bool,
    word_rank: Option<i64>,
    spelling_rank: Option<i64>,
}

impl Cand {
    /// Common senses before proper names, then estimated word rank, spelling rank,
    /// sequence; unranked last.
    fn key(&self) -> (bool, bool, Option<i64>, bool, Option<i64>, i64) {
        (
            self.name_only,
            self.word_rank.is_none(),
            self.word_rank,
            self.spelling_rank.is_none(),
            self.spelling_rank,
            self.part.seq,
        )
    }
}

const PROBE_SQL: &str = "
SELECT f.id, f.seq, w.word_rank, k.rank
FROM form f
LEFT JOIN word_rank w ON w.seq = f.seq AND w.reading = f.reading
LEFT JOIN spelling_rank k ON k.seq = f.seq AND k.reading = f.reading AND k.spelling = f.spelling
WHERE f.spelling = ?1 AND f.reading = ?2";

/// Best useful exact form for one span, if any.
fn probe(conn: &Connection, spelling: &str, reading: &str) -> Result<Option<Cand>> {
    let mut forms = conn.prepare_cached(PROBE_SQL)?;
    let mut senses = conn.prepare_cached(crate::SENSE_SQL)?;
    let rows = forms
        .query_map(params![spelling, reading], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut best: Option<Cand> = None;
    for (id, seq, word_rank, spelling_rank) in rows {
        let mut lexical = Vec::new();
        for s in senses.query_map([id], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
            let (tags, glosses) = s?;
            let first = serde_json::from_str::<Vec<String>>(&glosses)?.into_iter().next();
            if let Some(g) = first.filter(|_| is_lexical(&tags)) {
                lexical.push((is_name(&tags), g));
            }
        }
        let Some((name, gloss)) = lexical.iter().find(|x| !x.0).or(lexical.first()).cloned() else { continue };
        let c = Cand {
            part: Part { seq, spelling: spelling.into(), reading: reading.into(), gloss },
            name_only: name,
            word_rank,
            spelling_rank,
        };
        if best.as_ref().is_none_or(|b| c.key() < b.key()) {
            best = Some(c);
        }
    }
    Ok(best)
}

/// Selection score, compared lexicographically: more covered characters, fewer
/// words, fewer proper-name-only parts, fewer unranked parts.
#[derive(Debug, Clone, Default)]
struct Plan {
    covered: usize,
    words: usize,
    names: usize,
    unranked: usize,
    parts: Vec<Part>,
}

impl Plan {
    fn cmp_score(&self, o: &Plan) -> Ordering {
        o.covered
            .cmp(&self.covered)
            .then(self.words.cmp(&o.words))
            .then(self.names.cmp(&o.names))
            .then(self.unranked.cmp(&o.unranked))
    }
}

/// Words composing `spelling`/`reading`; empty when the alignment is missing or
/// untrusted, too long, or no proper part is a useful dictionary word.
pub fn compose(conn: &Connection, spelling: &str, reading: &str, ruby: Option<&str>) -> Result<Vec<Part>> {
    let Some(units) = crate::alignment_units(spelling, reading, ruby) else { return Ok(Vec::new()) };
    let n = units.len();
    if !(2..=MAX_UNITS).contains(&n) {
        return Ok(Vec::new());
    }
    // cands[i][j]: best form for units i..j (proper spans only).
    let mut cands: Vec<Vec<Option<Cand>>> = vec![vec![None; n + 1]; n];
    for i in 0..n {
        for j in i + 1..=n {
            if (i, j) == (0, n) {
                continue;
            }
            let chars: Vec<char> = units[i..j].iter().flat_map(|u| u.0.iter().copied()).collect();
            // One character must be a kanji; skip spans without letters (digits, punctuation).
            if (chars.len() == 1 && !crate::kanji::is_han(chars[0])) || !chars.iter().any(|c| c.is_alphabetic()) {
                continue;
            }
            let text: String = chars.iter().collect();
            let read: String = units[i..j].iter().map(|u| u.1.as_str()).collect();
            cands[i][j] = probe(conn, &text, &read)?;
        }
    }
    // best[i]: best plan for units i..n; longer spans are tried first and only a
    // strictly better plan replaces an earlier one, so ties stay deterministic.
    let mut best: Vec<Plan> = vec![Plan::default(); n + 1];
    for i in (0..n).rev() {
        let mut cur: Option<Plan> = None;
        for j in (i + 1..=n).rev() {
            let Some(c) = &cands[i][j] else { continue };
            let rest = &best[j];
            let mut parts = vec![c.part.clone()];
            parts.extend(rest.parts.iter().cloned());
            let p = Plan {
                covered: rest.covered + units[i..j].iter().map(|u| u.0.len()).sum::<usize>(),
                words: rest.words + 1,
                names: rest.names + usize::from(c.name_only),
                unranked: rest.unranked + usize::from(c.word_rank.is_none()),
                parts,
            };
            if cur.as_ref().is_none_or(|b| p.cmp_score(b) == Ordering::Less) {
                cur = Some(p);
            }
        }
        let skip = best[i + 1].clone();
        best[i] = match cur {
            Some(p) if p.cmp_score(&skip) != Ordering::Greater => p,
            _ => skip,
        };
    }
    Ok(std::mem::take(&mut best[0].parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE form (id INTEGER PRIMARY KEY, seq INTEGER, spelling TEXT, reading TEXT);
             CREATE TABLE sense (form_id INTEGER, sense_no INTEGER, tags TEXT, glosses TEXT);
             CREATE TABLE word_rank (seq INTEGER, reading TEXT, score REAL, word_rank INTEGER);
             CREATE TABLE spelling_rank (seq INTEGER, reading TEXT, spelling TEXT, rank INTEGER, kana_evidence INTEGER);
             INSERT INTO form VALUES (1, 10, '共同', 'きょうどう'), (2, 11, '共同', 'きょうどう'),
               (3, 12, '作業', 'さぎょう'), (4, 13, '気', 'き'), (5, 14, 'が', 'が'), (6, 15, '付く', 'つく'),
               (7, 16, '作', 'さく'), (8, 17, '業', 'ぎょう'), (9, 18, '同', 'どう'), (10, 19, '共同作', 'きょうどうさ');
             INSERT INTO sense VALUES
               (1, 1, 'n company', '[\"Kyodo News (abbr)\"]'),
               (2, 1, 'n vs', '[\"cooperation\",\"collaboration\"]'),
               (3, 1, 'n vs', '[\"work\"]'), (4, 1, 'n', '[\"spirit\"]'), (5, 1, 'prt', '[\"subject marker\"]'),
               (6, 1, 'v5k vi', '[\"to be attached\"]'), (7, 1, 'n', '[\"work (of art)\"]'),
               (8, 1, 'n', '[\"karma\"]'), (9, 1, 'pref', '[\"the same\"]'), (10, 1, 'n', '[]');
             INSERT INTO word_rank VALUES (12, 'さぎょう', 0, 900), (10, 'きょうどう', 0, 5);",
        )
        .unwrap();
        conn
    }

    fn names(parts: &[Part]) -> Vec<(i64, &str, &str)> {
        parts.iter().map(|p| (p.seq, p.spelling.as_str(), p.gloss.as_str())).collect()
    }

    #[test]
    fn longest_cover_common_sense_over_ranked_name() {
        let conn = db();
        // 共同 seq 10 is a ranked company name; seq 11 the common word wins.
        let p = compose(&conn, "共同作業", "きょうどうさぎょう", Some("共[きょう] 同[どう] 作[さ] 業[ぎょう]")).unwrap();
        assert_eq!(names(&p), [(11, "共同", "cooperation"), (12, "作業", "work")]);
    }

    #[test]
    fn particles_and_gaps_are_skipped() {
        let conn = db();
        let p = compose(&conn, "気が付く", "きがつく", Some("気[き] が 付[つ] く")).unwrap();
        assert_eq!(names(&p), [(13, "気", "spirit"), (15, "付く", "to be attached")]);
        // Uncovered middle: 同 is prefix-only, so only the covered parts remain.
        let p = compose(&conn, "気同作業", "きどうさぎょう", Some("気[き] 同[どう] 作[さ] 業[ぎょう]")).unwrap();
        assert_eq!(names(&p), [(13, "気", "spirit"), (12, "作業", "work")]);
    }

    #[test]
    fn untrusted_or_missing_alignment_and_self_give_nothing() {
        let conn = db();
        assert!(compose(&conn, "共同作業", "きょうどうさぎょう", None).unwrap().is_empty());
        // Ruby that does not reproduce the reading.
        assert!(compose(&conn, "共同作業", "きょうどうさぎょう", Some("共[きょう] 同[どう] 作[さく] 業[ぎょう]")).unwrap().is_empty());
        // A grouped span is never split; the whole form is not its own part.
        assert!(compose(&conn, "共同", "きょうどう", Some("共同[きょうどう]")).unwrap().is_empty());
        assert!(compose(&conn, "気", "き", Some("気[き]")).unwrap().is_empty());
        let long = "気".repeat(MAX_UNITS + 1);
        let ruby = vec!["気[き]"; MAX_UNITS + 1].join(" ");
        assert!(compose(&conn, &long, &"き".repeat(MAX_UNITS + 1), Some(&ruby)).unwrap().is_empty());
    }

    #[test]
    fn tag_classes() {
        assert!(is_lexical("n vs vi") && is_lexical("adj-no n") && is_lexical("v5k vi") && is_lexical("exp v5k"));
        assert!(!is_lexical("prt") && !is_lexical("suf uk") && !is_lexical("n-pref") && !is_lexical("aux-v") && !is_lexical("uk"));
        assert!(is_name("n company") && !is_name("n tradem"));
    }
}
