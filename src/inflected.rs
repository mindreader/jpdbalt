//! Word lookup with deinflection: exact spelling/reading matches first, then
//! dictionary forms guessed by [`crate::deinflect`] that exist in JMdict with a
//! part of speech the guess allows.

use crate::{deinflect, lookup, Entry};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashSet;

/// How an inflected query reached a dictionary form.
#[derive(Debug, Clone, PartialEq)]
pub struct Via {
    pub base: String,
    /// Transforms applied to the dictionary form, in order (base outward).
    pub labels: Vec<&'static str>,
}

impl Via {
    pub fn label(&self) -> String {
        self.labels.join(" + ")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub entry: Entry,
    /// `None` for an exact spelling/reading match.
    pub via: Option<Via>,
}

/// Exact matches for `query` (already romaji-normalized), then POS-checked
/// deinflection guesses. A guessed base is looked up exactly like a query — as a
/// spelling, or for kana as a reading — so a kanji guess only matches that written
/// form, and `reading` stays an exact dictionary-reading filter.
pub fn lookup_inflected(conn: &Connection, query: &str, reading: Option<&str>) -> Result<Vec<Found>> {
    let exact = lookup(conn, query, reading)?;
    let mut guessed = Vec::new();
    for c in deinflect::candidates(query) {
        if c.labels.is_empty() || c.base == query {
            continue;
        }
        for e in lookup(conn, &c.base, reading)? {
            if e.senses.iter().any(|s| deinflect::accepts(c.classes, &s.tags)) {
                guessed.push((e, Via { base: c.base.clone(), labels: c.labels.clone() }));
            }
        }
    }
    Ok(merge(exact, guessed))
}

/// Exact matches keep their order and win over any guess for the same form. Guesses
/// follow, by chain length, then rank (unranked last), spelling, reading, sequence;
/// each form appears once, with its shortest chain (ties: engine order).
pub fn merge(exact: Vec<Entry>, mut guessed: Vec<(Entry, Via)>) -> Vec<Found> {
    let key = |e: &Entry| (e.seq, e.spelling.clone(), e.reading.clone());
    let mut seen: HashSet<_> = exact.iter().map(key).collect();
    let mut out: Vec<Found> = exact.into_iter().map(|entry| Found { entry, via: None }).collect();
    guessed.sort_by(|(a, va), (b, vb)| {
        (va.labels.len(), a.jpdb_rank.is_none(), a.jpdb_rank, &a.spelling, &a.reading, a.seq)
            .cmp(&(vb.labels.len(), b.jpdb_rank.is_none(), b.jpdb_rank, &b.spelling, &b.reading, b.seq))
    });
    for (entry, via) in guessed {
        if seen.insert(key(&entry)) {
            out.push(Found { entry, via: Some(via) });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sense;

    fn e(seq: i64, spelling: &str, reading: &str, rank: Option<i64>) -> Entry {
        Entry {
            seq,
            spelling: spelling.into(),
            reading: reading.into(),
            jpdb_rank: rank,
            ruby: None,
            senses: vec![Sense { no: 1, tags: String::new(), glosses: vec![] }],
        }
    }

    fn via(base: &str, labels: &[&'static str]) -> Via {
        Via { base: base.into(), labels: labels.to_vec() }
    }

    #[test]
    fn exact_first_then_shorter_chains_then_rank_without_duplicates() {
        let exact = vec![e(1, "北", "きた", Some(600))];
        let guessed = vec![
            (e(3, "着る", "きる", Some(2000)), via("きる", &["past"])),
            (e(2, "来る", "くる", Some(90)), via("くる", &["past"])),
            (e(4, "切る", "きる", Some(50)), via("きる", &["causative", "past"])),
            (e(2, "来る", "くる", Some(90)), via("くる", &["polite", "past"])),
            (e(1, "北", "きた", Some(600)), via("きた", &["te-form"])),
        ];
        let got: Vec<_> = merge(exact, guessed)
            .into_iter()
            .map(|f| (f.entry.spelling, f.via.map(|v| v.label())))
            .collect();
        assert_eq!(
            got,
            [
                ("北".to_string(), None),
                ("来る".to_string(), Some("past".to_string())),
                ("着る".to_string(), Some("past".to_string())),
                ("切る".to_string(), Some("causative + past".to_string())),
            ]
        );
    }
}
