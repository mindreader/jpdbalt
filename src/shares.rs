//! Estimated spelling shares for one JMdict sequence + reading, from JPDB ranks.
//!
//! Evidence per spelling (one vote each):
//! - an exact JPDB keyed rank for a JMdict form of that sequence/reading, unless the
//!   same spelling/reading key also belongs to another sequence;
//! - a reading-less JPDB rank for a kana spelling, only when the archive has exactly
//!   one distinct rank for it and the literal kana or its hiragana/katakana equivalent
//!   is a reading (or kana spelling) of exactly one sequence/reading in JMdict.
//!   Readings JMdict marks as rarely-used kana forms (`r`) don't compete, so 武士's
//!   rare さむらい doesn't block さむらい/サムライ for 侍.
//!
//! - a Kana-ZIP link: a keyed row `(spelling, reading)` displayed as `N㋕` says the
//!   kana-written word has rank N. It is used when the exact archive also has a
//!   reading-less row `(reading, N)`, and every JMdict sequence holding that
//!   spelling/reading key agrees: one sequence per `(kana, N)` and one N per
//!   `(sequence, kana)`. くれる 40 → 呉れる's sequence, 66301 → 暮れる's. A kana key with
//!   any link never falls back to the unique-rank rule above.
//!
//! Share = (1/(rank+100)) / Σ over the ranked spellings. Ranks are not counts, so the
//! result is a rough ordering aid; unranked forms are unknown, not zero.

use anyhow::Result;
use rusqlite::{params, Connection};
use unicode_width::UnicodeWidthStr;

pub const SCHEMA: &str = "
CREATE TABLE spelling_rank (
  seq INTEGER NOT NULL,
  reading TEXT NOT NULL,
  spelling TEXT NOT NULL,
  rank INTEGER NOT NULL,
  kana_evidence INTEGER NOT NULL,
  PRIMARY KEY (seq, reading, spelling)
) WITHOUT ROWID;";

/// Rank offset that damps the gap between the very top ranks.
const RANK_OFFSET: f64 = 100.0;

fn is_kana(c: char) -> bool {
    matches!(c, '\u{3041}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}')
}

fn shift_kana(s: &str, from: std::ops::RangeInclusive<char>, delta: i32) -> String {
    s.chars()
        .map(|c| if from.contains(&c) { char::from_u32((c as i32 + delta) as u32).unwrap_or(c) } else { c })
        .collect()
}

/// The kana string as typed, all-hiragana and all-katakana (ー and marks unchanged).
pub fn script_variants(kana: &str) -> Vec<String> {
    let mut v = vec![
        kana.to_string(),
        shift_kana(kana, '\u{30A1}'..='\u{30F6}', -0x60),
        shift_kana(kana, '\u{3041}'..='\u{3096}', 0x60),
    ];
    v.sort();
    v.dedup();
    v
}

/// Fills `spelling_rank`. Expects the import's temp tables `form_term_tags`,
/// `jpdb_readingless` and `jpdb_kana_link`, and drops them.
pub fn import(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    let keyed = conn.execute(
        "WITH uniq AS (SELECT spelling, reading, min(seq) AS seq FROM form
                       GROUP BY spelling, reading HAVING count(DISTINCT seq) = 1)
         INSERT INTO spelling_rank
         SELECT u.seq, u.reading, u.spelling, j.rank, 0
         FROM uniq u JOIN jpdb_rank j ON j.spelling = u.spelling AND j.reading = u.reading",
        [],
    )?;
    conn.execute_batch(
        "CREATE INDEX temp.readingless_key ON jpdb_readingless (spelling, rank);
         CREATE INDEX temp.kana_link_key ON jpdb_kana_link (spelling, reading);",
    )?;
    let linked = conn.execute(
        "WITH m AS (
           SELECT DISTINCT l.reading AS kana, l.rank, f.seq
           FROM form f JOIN jpdb_kana_link l ON l.spelling = f.spelling AND l.reading = f.reading
           WHERE EXISTS (SELECT 1 FROM jpdb_readingless r WHERE r.spelling = l.reading AND r.rank = l.rank)
         ), one_seq AS (
           SELECT kana, rank, min(seq) AS seq FROM m GROUP BY kana, rank HAVING count(DISTINCT seq) = 1
         ), one_rank AS (
           SELECT seq, kana FROM m GROUP BY seq, kana HAVING count(DISTINCT rank) = 1
         )
         INSERT OR IGNORE INTO spelling_rank
         SELECT o.seq, o.kana, o.kana, o.rank, 1
         FROM one_seq o JOIN one_rank r ON r.seq = o.seq AND r.kana = o.kana",
        [],
    )?;
    conn.execute_batch(
        "CREATE TEMP TABLE linked_kana (kana TEXT PRIMARY KEY) WITHOUT ROWID;
         INSERT OR IGNORE INTO linked_kana SELECT reading FROM jpdb_kana_link;",
    )?;
    conn.execute_batch(
        "CREATE TEMP TABLE kana_ev (spelling TEXT PRIMARY KEY, rank INTEGER NOT NULL) WITHOUT ROWID;
         CREATE TEMP TABLE kana_key (key TEXT NOT NULL, spelling TEXT NOT NULL,
                                     PRIMARY KEY (key, spelling)) WITHOUT ROWID;
         CREATE TEMP TABLE rare (seq INTEGER NOT NULL, reading TEXT NOT NULL,
                                 PRIMARY KEY (seq, reading)) WITHOUT ROWID;
         INSERT INTO rare SELECT f.seq, f.reading FROM form f JOIN form_term_tags t ON t.form_id = f.id
                          GROUP BY f.seq, f.reading HAVING min(t.rare_kana) = 1;",
    )?;
    {
        let mut single = conn.prepare(
            "SELECT spelling, min(rank) FROM jpdb_readingless
             WHERE spelling NOT IN (SELECT kana FROM linked_kana)
             GROUP BY spelling HAVING count(DISTINCT rank) = 1",
        )?;
        let mut ins_ev = conn.prepare("INSERT INTO kana_ev VALUES (?1, ?2)")?;
        let mut ins_key = conn.prepare("INSERT OR IGNORE INTO kana_key VALUES (?1, ?2)")?;
        let mut rows = single.query([])?;
        while let Some(r) = rows.next()? {
            let (spelling, rank): (String, i64) = (r.get(0)?, r.get(1)?);
            if spelling.is_empty() || !spelling.chars().all(is_kana) {
                continue;
            }
            ins_ev.execute(params![spelling, rank])?;
            for key in script_variants(&spelling) {
                ins_key.execute(params![key, spelling])?;
            }
        }
    }
    let kana = conn.execute(
        "WITH cand AS (
           SELECT k.spelling, f.seq, f.reading FROM form f JOIN kana_key k ON k.key = f.reading
           WHERE NOT EXISTS (SELECT 1 FROM rare r WHERE r.seq = f.seq AND r.reading = f.reading)
           UNION
           SELECT k.spelling, f.seq, f.reading FROM form f JOIN kana_key k ON k.key = f.spelling
         ), uniq AS (
           SELECT spelling, min(seq) AS seq, min(reading) AS reading FROM cand
           GROUP BY spelling HAVING count(*) = 1
         )
         INSERT OR IGNORE INTO spelling_rank
         SELECT u.seq, u.reading, u.spelling, e.rank, 1 FROM uniq u JOIN kana_ev e ON e.spelling = u.spelling",
        [],
    )?;
    conn.execute(
        "INSERT INTO meta VALUES ('count.spelling_rank_keyed', ?1), ('count.spelling_rank_kana_linked', ?2),
                                 ('count.spelling_rank_kana_unique', ?3)",
        params![keyed.to_string(), linked.to_string(), kana.to_string()],
    )?;
    conn.execute_batch(
        "DROP TABLE kana_ev; DROP TABLE kana_key; DROP TABLE rare; DROP TABLE linked_kana;
         DROP TABLE form_term_tags; DROP TABLE jpdb_readingless; DROP TABLE jpdb_kana_link;",
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    pub spelling: String,
    pub rank: Option<i64>,
    /// Percentage of the ranked spellings; `None` for known unranked forms.
    pub percent: Option<f64>,
    pub kana_evidence: bool,
}

/// Shares for `seq`/`reading`, ranked first (rank ascending), then known unranked
/// JMdict forms. Empty unless at least two spellings are ranked.
pub fn spelling_shares(conn: &Connection, seq: i64, reading: &str) -> Result<Vec<Share>> {
    let mut stmt = conn.prepare_cached(
        "SELECT spelling, rank, kana_evidence FROM spelling_rank
         WHERE seq = ?1 AND reading = ?2 ORDER BY rank, spelling",
    )?;
    let mut out: Vec<Share> = stmt
        .query_map(params![seq, reading], |r| {
            Ok(Share { spelling: r.get(0)?, rank: Some(r.get(1)?), percent: None, kana_evidence: r.get(2)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    if out.len() < 2 {
        return Ok(Vec::new());
    }
    let weight = |rank: i64| 1.0 / (rank as f64 + RANK_OFFSET);
    let total: f64 = out.iter().filter_map(|s| s.rank).map(weight).sum();
    for s in &mut out {
        s.percent = s.rank.map(|r| 100.0 * weight(r) / total);
    }
    let mut forms = conn.prepare_cached("SELECT DISTINCT spelling FROM form WHERE reading = ?1 AND seq = ?2 ORDER BY spelling")?;
    let known: Vec<String> = forms.query_map(params![reading, seq], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for spelling in known {
        if !out.iter().any(|s| s.spelling == spelling) {
            out.push(Share { spelling, rank: None, percent: None, kana_evidence: false });
        }
    }
    Ok(out)
}

pub fn format_shares(shares: &[Share]) -> String {
    let w = shares.iter().map(|s| s.spelling.width()).max().unwrap_or(0);
    let mut s = String::from("Estimated spelling share (JPDB ranks, this sequence and reading):");
    for sh in shares {
        let pad = " ".repeat(w - sh.spelling.width());
        let pct = match sh.percent {
            Some(p) if p < 0.5 => "<1%".to_string(),
            Some(p) => format!("{p:.0}%"),
            None => "?".to_string(),
        };
        let rank = match sh.rank {
            Some(r) => format!("rank {}", crate::group_digits(r)),
            None => "unranked".to_string(),
        };
        let note = if sh.kana_evidence { "  (reading-less kana rank)" } else { "" };
        s.push_str(&format!("\n  {}{pad}  {pct:>4}  {rank}{note}", sh.spelling));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE form (id INTEGER PRIMARY KEY, seq INTEGER, spelling TEXT, reading TEXT);
             CREATE TABLE jpdb_rank (spelling TEXT, reading TEXT, rank INTEGER, PRIMARY KEY (spelling, reading));
             CREATE TEMP TABLE form_term_tags (form_id INTEGER PRIMARY KEY, rare_kana INTEGER NOT NULL);
             CREATE TEMP TABLE jpdb_readingless (spelling TEXT NOT NULL, rank INTEGER NOT NULL);
             CREATE TEMP TABLE jpdb_kana_link (spelling TEXT NOT NULL, reading TEXT NOT NULL, rank INTEGER NOT NULL);
             -- 侍-like: two kanji forms, kana attested only reading-less; a rare reading elsewhere.
             INSERT INTO form VALUES (1, 10, '侍', 'さむらい'), (2, 10, '士', 'さむらい'),
                                     (3, 11, '武士', 'さむらい'), (4, 12, '士', 'し');
             INSERT INTO form_term_tags VALUES (1, 0), (2, 0), (3, 1), (4, 0);
             INSERT INTO jpdb_rank VALUES ('侍', 'さむらい', 8648), ('士', 'さむらい', 146901), ('士', 'し', 3773);
             INSERT INTO jpdb_readingless VALUES ('サムライ', 23992), ('さむらい', 38500);
             -- Unique reading-less rank, but two sequences read はし: not attributable.
             INSERT INTO form VALUES (5, 20, '橋', 'はし'), (6, 21, '箸', 'はし');
             INSERT INTO form_term_tags VALUES (5, 0), (6, 0);
             INSERT INTO jpdb_rank VALUES ('橋', 'はし', 2000), ('箸', 'はし', 9000);
             INSERT INTO jpdb_readingless VALUES ('はし', 500);
             -- Duplicate raw ranks for one kana spelling: not used.
             INSERT INTO form VALUES (7, 30, 'いる', 'いる'), (8, 30, '居る', 'いる');
             INSERT INTO form_term_tags VALUES (7, 0), (8, 0);
             INSERT INTO jpdb_rank VALUES ('居る', 'いる', 3021);
             INSERT INTO jpdb_readingless VALUES ('いる', 18), ('いる', 701);
             -- A key shared by two sequences is not attributed to either.
             INSERT INTO form VALUES (9, 40, '元', 'もと'), (10, 41, '元', 'もと'), (11, 40, '本', 'もと');
             INSERT INTO form_term_tags VALUES (9, 0), (10, 0), (11, 0);
             INSERT INTO jpdb_rank VALUES ('元', 'もと', 377), ('本', 'もと', 5000);
             -- くれる-like: two raw ranks resolved one-to-one by links to two sequences.
             INSERT INTO form VALUES (13, 50, 'くれる', 'くれる'), (14, 50, '呉れる', 'くれる'),
                                     (15, 51, '暮れる', 'くれる'), (16, 52, '繰れる', 'くれる');
             INSERT INTO form_term_tags VALUES (13, 0), (14, 0), (15, 0), (16, 0);
             INSERT INTO jpdb_rank VALUES ('呉れる', 'くれる', 30172), ('暮れる', 'くれる', 7745);
             INSERT INTO jpdb_readingless VALUES ('くれる', 40), ('くれる', 66301);
             INSERT INTO jpdb_kana_link VALUES ('呉れる', 'くれる', 40), ('暮れる', 'くれる', 66301);
             -- Refusals: 60 claimed by two sequences; seq 70 linked to two ranks; a link
             -- with no matching raw rank; a link whose spelling isn't in JMdict. A linked
             -- kana key never falls back to the unique-rank rule (なし would match seq 90).
             INSERT INTO form VALUES (17, 60, '甲', 'かぶ'), (18, 61, '乙', 'かぶ'),
                                     (19, 70, '玉', 'たま'), (20, 70, '球', 'たま'),
                                     (21, 80, '鞠', 'まり'), (22, 80, '毬', 'まり'), (23, 90, '梨', 'なし');
             INSERT INTO form_term_tags VALUES (17, 0), (18, 0), (19, 0), (20, 0), (21, 0), (22, 0), (23, 0);
             INSERT INTO jpdb_readingless VALUES ('かぶ', 60), ('たま', 70), ('たま', 80), ('まり', 5), ('なし', 33);
             INSERT INTO jpdb_kana_link VALUES ('甲', 'かぶ', 60), ('乙', 'かぶ', 60), ('玉', 'たま', 70),
                                               ('球', 'たま', 80), ('鞠', 'まり', 99), ('無し', 'なし', 33);",

        )
        .unwrap();
        import(&c).unwrap();
        c
    }

    #[test]
    fn samurai_like_shares() {
        let c = fixture();
        let s = spelling_shares(&c, 10, "さむらい").unwrap();
        let got: Vec<_> = s.iter().map(|x| (x.spelling.as_str(), x.rank, x.percent.map(|p| p.round() as i64))).collect();
        assert_eq!(
            got,
            [
                ("侍", Some(8648), Some(61)),
                ("サムライ", Some(23992), Some(22)),
                ("さむらい", Some(38500), Some(14)),
                ("士", Some(146901), Some(4))
            ]
        );
        assert!(s[1].kana_evidence && !s[0].kana_evidence);
    }

    #[test]
    fn ambiguous_evidence_is_dropped() {
        let c = fixture();
        // Two ranked kanji forms but the unique kana rank isn't attributable: no はし row.
        let s = spelling_shares(&c, 20, "はし").unwrap();
        assert!(s.is_empty(), "only one ranked spelling: {s:?}");
        let n: i64 = c.query_row("SELECT count(*) FROM spelling_rank WHERE spelling = 'はし'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        // Duplicate raw kana ranks: いる unranked, so no comparison.
        assert!(spelling_shares(&c, 30, "いる").unwrap().is_empty());
        // Shared key 元/もと: unknown, listed after the comparison only if one exists.
        assert!(spelling_shares(&c, 40, "もと").unwrap().is_empty());
    }

    #[test]
    fn kana_links() {
        let c = fixture();
        let rows: Vec<(i64, String, i64)> = c
            .prepare("SELECT seq, spelling, rank FROM spelling_rank WHERE kana_evidence = 1 AND reading = 'くれる' ORDER BY seq")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, [(50, "くれる".into(), 40), (51, "くれる".into(), 66301)]);
        let s = spelling_shares(&c, 50, "くれる").unwrap();
        assert_eq!((s[0].spelling.as_str(), s[0].rank), ("くれる", Some(40)));
        assert_eq!((s[1].spelling.as_str(), s[1].rank), ("呉れる", Some(30172)));
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM spelling_rank WHERE spelling IN ('かぶ', 'たま', 'まり', 'なし')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "conflicting, unmatched or unmapped links must not attribute");
    }

    #[test]
    fn unranked_forms_are_unknown() {
        let c = fixture();
        c.execute_batch("INSERT INTO form VALUES (12, 10, '候', 'さむらい')").unwrap();
        let s = spelling_shares(&c, 10, "さむらい").unwrap();
        let last = s.last().unwrap();
        assert_eq!((last.spelling.as_str(), last.rank, last.percent), ("候", None, None));
        let sum: f64 = s.iter().filter_map(|x| x.percent).sum();
        assert!((sum - 100.0).abs() < 1e-9);
        assert!(format_shares(&s).ends_with("候           ?  unranked"), "{}", format_shares(&s));
    }

    #[test]
    fn kana_scripts() {
        assert_eq!(script_variants("サムライ"), ["さむらい", "サムライ"]);
        assert_eq!(script_variants("コーヒー"), ["こーひー", "コーヒー"]);
    }
}
