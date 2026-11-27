//! Ambiguous-lookup shortlist: matching forms grouped by JMdict sequence + reading.
//!
//! Groups follow the first appearance of any member in the lookup order, so the
//! primary is the best-ordered matching form and keeps its own spelling rank.
//! Alternates are other matching forms of the same group, never forms outside the
//! query results. `--pick N` opens group N's primary.

use crate::{group_digits, Entry};
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

/// Glosses at most this many characters get a second gloss from the same sense.
const SHORT_GLOSS: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// Index of the primary in the lookup results.
    pub primary: usize,
    /// Indexes of the other matching forms, in lookup order.
    pub alternates: Vec<usize>,
}

pub fn group(entries: &[Entry]) -> Vec<Group> {
    let mut at: HashMap<(i64, &str), usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        match at.get(&(e.seq, e.reading.as_str())) {
            Some(&g) => groups[g].alternates.push(i),
            None => {
                at.insert((e.seq, e.reading.as_str()), groups.len());
                groups.push(Group { primary: i, alternates: Vec::new() });
            }
        }
    }
    groups
}

/// The shown gloss of `e` and the sense it comes from: the matched gloss for an
/// English lookup (the first sense containing it), else the first gloss of the
/// first sense that has one.
fn shown_gloss<'a>(e: &'a Entry, matched: Option<&'a str>) -> Option<(&'a str, &'a [String])> {
    match matched {
        Some(m) => {
            let sense = e.senses.iter().find(|s| s.glosses.iter().any(|g| g == m));
            Some((m, sense.map_or(&[][..], |s| &s.glosses[..])))
        }
        None => e.senses.iter().find_map(|s| s.glosses.first().map(|g| (g.as_str(), &s.glosses[..]))),
    }
}

/// The gloss text each group row shows: the head's first (or matched) gloss, plus
/// the next distinct gloss of that sense when the first is short or repeated.
pub fn row_glosses(entries: &[Entry], groups: &[Group], matched: Option<&[String]>) -> Vec<Option<String>> {
    let shown: Vec<_> = groups
        .iter()
        .map(|g| shown_gloss(&entries[g.primary], matched.map(|m| m[g.primary].as_str())))
        .collect();
    let mut uses: HashMap<&str, usize> = HashMap::new();
    for (g, _) in shown.iter().flatten() {
        *uses.entry(g).or_default() += 1;
    }
    shown
        .iter()
        .map(|gloss| {
            gloss.map(|(first, sense)| {
                let mut t = first.to_string();
                if first.chars().count() <= SHORT_GLOSS || uses[first] > 1 {
                    if let Some(second) = sense.iter().find(|x| x.as_str() != first) {
                        t.push_str(&format!("; {second}"));
                    }
                }
                t
            })
        })
        .collect()
}

/// One line per group, columns aligned by terminal cells: right-aligned choice
/// number, headword, right-aligned rank, alternates (when any group has them), gloss.
/// `matched[i]` is the winning English gloss of entry `i`; `via[i]` the inflection
/// label of entry `i` (shown for the group head, in its own column).
pub fn format(
    entries: &[Entry],
    groups: &[Group],
    matched: Option<&[String]>,
    via: Option<&[Option<String>]>,
) -> Vec<String> {
    let glosses = row_glosses(entries, groups, matched);
    let rows: Vec<(String, Option<String>, String, Option<String>)> = groups
        .iter()
        .zip(glosses)
        .map(|(g, gloss)| {
            let e = &entries[g.primary];
            let head = format!("{}【{}】", e.spelling, e.reading);
            let alts: Vec<_> = g
                .alternates
                .iter()
                .map(|&a| format!("{} ({})", entries[a].spelling, rank_label(entries[a].jpdb_rank)))
                .collect();
            let alts = if alts.is_empty() { String::new() } else { format!("also {}", alts.join(", ")) };
            (head, e.jpdb_rank.map(group_digits), alts, gloss)
        })
        .collect();
    let n_w = groups.len().to_string().len();
    let head_w = rows.iter().map(|r| r.0.width()).max().unwrap_or(0);
    let digits_w = rows.iter().filter_map(|r| r.1.as_ref().map(String::len)).max().unwrap_or(0);
    let rank_w = rows.iter().map(|r| if r.1.is_some() { 5 + digits_w } else { "unranked".len() }).max().unwrap_or(0);
    let alt_w = rows.iter().map(|r| r.2.width()).max().unwrap_or(0);
    let vias: Vec<String> = groups
        .iter()
        .map(|g| match via.and_then(|v| v[g.primary].as_deref()) {
            Some(l) => format!("← {l}"),
            None => String::new(),
        })
        .collect();
    let via_w = vias.iter().map(|v| v.width()).max().unwrap_or(0);
    rows.iter()
        .zip(&vias)
        .enumerate()
        .map(|(i, ((head, digits, alts, gloss), via))| {
            let rank = match digits {
                Some(d) => format!("rank {d:>digits_w$}"),
                None => "unranked".to_string(),
            };
            let mut s = format!("{:>n_w$}. {head}{}  {rank}{}", i + 1, pad(head, head_w), " ".repeat(rank_w - rank.len()));
            if via_w > 0 {
                s.push_str(&format!("  {via}{}", pad(via, via_w)));
            }
            if alt_w > 0 {
                s.push_str(&format!("  {alts}{}", pad(alts, alt_w)));
            }
            match gloss {
                Some(g) => s.push_str(&format!("  — {g}")),
                None => s.truncate(s.trim_end().len()),
            }
            s
        })
        .collect()
}

fn pad(s: &str, width: usize) -> String {
    " ".repeat(width - s.width())
}

fn rank_label(rank: Option<i64>) -> String {
    rank.map_or("unranked".to_string(), |r| format!("rank {}", group_digits(r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sense;

    fn entry(seq: i64, spelling: &str, reading: &str, rank: Option<i64>, senses: &[&[&str]]) -> Entry {
        Entry {
            seq,
            spelling: spelling.into(),
            reading: reading.into(),
            jpdb_rank: rank,
            ruby: None,
            senses: senses
                .iter()
                .enumerate()
                .map(|(i, g)| Sense { no: i as i64 + 1, tags: String::new(), glosses: g.iter().map(|x| x.to_string()).collect() })
                .collect(),
        }
    }

    #[test]
    fn groups_by_sequence_and_reading() {
        // Lookup order as returned (rank ascending). 呉/ご appears in two sequences.
        let es = [
            entry(1269130, "くれる", "くれる", Some(40), &[&["to give", "to let one have"]]),
            entry(1514960, "暮れる", "くれる", Some(7745), &[&["to get dark", "to grow dark"]]),
            entry(2811510, "呉", "ご", Some(20360), &[&["go", "soy beans soaked and mashed"]]),
            entry(2836255, "呉", "ご", Some(20360), &[&["Wu (region in China, south of the lower Yangtze)"]]),
            entry(1269130, "呉れる", "くれる", Some(30172), &[&["to give", "to let one have"]]),
            entry(1514960, "昏れる", "くれる", None, &[&["to get dark"]]),
            entry(2811510, "豆油", "ご", Some(224150), &[&["go", "soy beans soaked and mashed"]]),
        ];
        let gs = group(&es);
        assert_eq!(
            gs,
            [
                Group { primary: 0, alternates: vec![4] },
                Group { primary: 1, alternates: vec![5] },
                Group { primary: 2, alternates: vec![6] },
                Group { primary: 3, alternates: vec![] },
            ]
        );
        assert_eq!(
            format(&es, &gs, None, None),
            [
                "1. くれる【くれる】  rank     40  also 呉れる (rank 30,172)  — to give; to let one have",
                "2. 暮れる【くれる】  rank  7,745  also 昏れる (unranked)     — to get dark; to grow dark",
                "3. 呉【ご】          rank 20,360  also 豆油 (rank 224,150)   — go; soy beans soaked and mashed",
                "4. 呉【ご】          rank 20,360                             — Wu (region in China, south of the lower Yangtze)",
            ]
        );
    }

    /// Every line's gloss separator starts at the same terminal cell.
    fn assert_aligned(lines: &[String]) {
        let col = |l: &String| l.find(" — ").map(|i| l[..i].width());
        let cols: Vec<_> = lines.iter().filter_map(col).collect();
        assert!(cols.windows(2).all(|w| w[0] == w[1]), "{lines:#?}");
    }

    #[test]
    fn mixed_widths_align() {
        // Ten groups (two-digit numbers), narrow Latin and wide kana headwords, mixed rank widths.
        let mut es: Vec<Entry> = (1..=9).map(|i| entry(i, "ご", "ご", Some(i * 1111), &[&["x"]])).collect();
        es[0].jpdb_rank = Some(12);
        es.push(entry(10, "ABC", "えーびーしー", None, &[&["abc"]]));
        let lines = format(&es, &group(&es), None, None);
        assert_aligned(&lines);
        assert!(lines[0].starts_with(" 1. ご【ご】") && lines[9].starts_with("10. ABC【えーびーしー】"), "{lines:#?}");
        assert!(lines[0].contains("rank    12  — x") && lines[9].contains("unranked "), "{lines:#?}");
    }

    #[test]
    fn inflection_column_for_group_heads() {
        let es = [
            entry(1, "北", "きた", Some(600), &[&["north"]]),
            entry(2, "来る", "くる", Some(90), &[&["to come", "to approach"]]),
        ];
        let via = [None, Some("past".to_string())];
        let lines = format(&es, &group(&es), None, Some(&via));
        assert_eq!(
            lines,
            [
                "1. 北【きた】    rank 600          — north",
                "2. 来る【くる】  rank  90  ← past  — to come; to approach",
            ]
        );
    }

    #[test]
    fn repeated_gloss_gets_second_and_none_is_invented() {
        let es = [
            entry(1, "碁", "ご", Some(1), &[&["go (board game)", "igo"]]),
            entry(2, "棋", "ご", Some(2), &[&["go (board game)"]]),
            entry(3, "期", "ご", Some(3), &[&["time when something is expected"]]),
            entry(4, "伍", "ご", None, &[]),
        ];
        assert_eq!(
            format(&es, &group(&es), None, None),
            [
                "1. 碁【ご】  rank 1    — go (board game); igo",
                "2. 棋【ご】  rank 2    — go (board game)",
                "3. 期【ご】  rank 3    — time when something is expected",
                "4. 伍【ご】  unranked",
            ]
        );
    }

    #[test]
    fn english_rows_keep_the_matched_gloss() {
        // 何々's match is in sense 3; the second gloss comes from that sense, not sense 1.
        let es = [
            entry(1, "待つ", "まつ", Some(102), &[&["to wait", "to await"]]),
            entry(2, "何々", "なになに", Some(9000), &[&["what"], &["so and so"], &["wait", "hold on", "what's that?"]]),
            entry(1, "俟つ", "まつ", None, &[&["to wait", "to await"]]),
        ];
        let matched: Vec<String> = ["to wait", "wait", "to wait"].map(String::from).into();
        let gs = group(&es);
        assert_eq!(
            format(&es, &gs, Some(&matched), None),
            [
                "1. 待つ【まつ】      rank   102  also 俟つ (unranked)  — to wait; to await",
                "2. 何々【なになに】  rank 9,000                        — wait; hold on",
            ]
        );
    }
}
