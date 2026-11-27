//! Bounded whole-input Japanese deinflection.
//!
//! Turns one already-normalized surface word into candidate dictionary forms,
//! each with the JMdict conjugation classes it may belong to and the chain of
//! constructions applied (dictionary → surface order). Candidates are
//! hypotheses: callers confirm them against the lexicon with [`accepts`].
//!
//! Behavioral reference (rules independently written, not copied):
//! <https://github.com/yomidevs/yomitan/blob/64b4eba7acc5ab2702504d863832261eb4fee2c7/ext/js/language/ja/japanese-transforms.js>
//! and its `test/language/japanese-transforms.test.js` at the same commit.
//!
//! Each rule rewrites a suffix and is guarded by a typed state: it applies only
//! when the word being undone can be of the rule's input kind (e.g. "いる"
//! only undoes something conjugating as an ichidan verb, and yields a te-form).
//! Terminal forms (past, conditional, …) only apply to the raw input, which
//! keeps chains grammatical rather than merely string-plausible.

use std::collections::{HashSet, VecDeque};
use std::sync::OnceLock;

// Dictionary classes (the `Candidate::classes` mask). Godan subclasses stay distinct.
pub const V1: u16 = 1 << 0;
pub const V5U: u16 = 1 << 1;
pub const V5K: u16 = 1 << 2;
pub const V5KS: u16 = 1 << 3;
pub const V5G: u16 = 1 << 4;
pub const V5S: u16 = 1 << 5;
pub const V5T: u16 = 1 << 6;
pub const V5N: u16 = 1 << 7;
pub const V5B: u16 = 1 << 8;
pub const V5M: u16 = 1 << 9;
pub const V5R: u16 = 1 << 10;
pub const V5RI: u16 = 1 << 11;
pub const V5ARU: u16 = 1 << 12;
pub const VK: u16 = 1 << 13;
pub const VS: u16 = 1 << 14;
pub const ADJI: u16 = 1 << 15;

// Intermediate (non-dictionary) states, above the class bits.
const SURF: u32 = 1 << 16; // the raw input; terminal forms only
const TE: u32 = 1 << 17; // te-form
const STEM: u32 = 1 << 18; // continuative (masu) stem
const DESU: u32 = 1 << 19; // adjective past before polite です

const DICT: u32 = 0xFFFF;
const INITIAL: u32 = SURF | TE | DICT;
const MAX_DEPTH: usize = 6;
const MAX_STATES: usize = 512;
const MAX_CANDIDATES: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub base: String,
    pub classes: u16,
    /// Constructions applied, from the dictionary form outward to the surface.
    pub labels: Vec<&'static str>,
}

struct Rule {
    from: String,
    to: String,
    cin: u32,
    cout: u32,
    /// Empty for bookkeeping steps (stem → dictionary) already named by the outer rule.
    label: &'static str,
}

/// Whether any space-separated JMdict POS tag conjugates like one of `classes`.
pub fn accepts(classes: u16, tags: &str) -> bool {
    tags.split_whitespace().any(|t| tag_class(t) & classes != 0)
}

fn tag_class(tag: &str) -> u16 {
    match tag {
        "v1" | "v1-s" => V1,
        "v5u" => V5U,
        "v5k" => V5K,
        "v5k-s" => V5KS,
        "v5g" => V5G,
        "v5s" => V5S,
        "v5t" => V5T,
        "v5n" => V5N,
        "v5b" => V5B,
        "v5m" => V5M,
        "v5r" => V5R,
        "v5r-i" => V5RI,
        "v5aru" => V5ARU,
        "vk" => VK,
        "vs" | "vs-i" | "vs-s" => VS,
        "adj-i" | "adj-ix" => ADJI,
        _ => 0,
    }
}

/// Candidate dictionary forms of `input`, most direct first. The input itself
/// is never returned. Bounded in depth, explored states and output size.
pub fn candidates(input: &str) -> Vec<Candidate> {
    let rules = rules();
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<(String, u32)> = HashSet::new();
    let mut queue: VecDeque<(String, u32, Vec<&'static str>)> = VecDeque::new();
    queue.push_back((input.to_string(), INITIAL, Vec::new()));
    seen.insert((input.to_string(), INITIAL));

    while let Some((text, state, labels)) = queue.pop_front() {
        if labels.len() >= MAX_DEPTH {
            continue;
        }
        for r in rules {
            if r.cin & state == 0 {
                continue;
            }
            let Some(stem) = text.strip_suffix(r.from.as_str()) else {
                continue;
            };
            let base = format!("{stem}{}", r.to);
            if base.is_empty() || base == input {
                continue;
            }
            let mut next = labels.clone();
            if !r.label.is_empty() {
                next.insert(0, r.label);
            }
            let classes = (r.cout & DICT) as u16;
            if classes != 0 && !r.to.is_empty() && geminate_or_moraic_n_ending(&base) {
                continue;
            }
            if classes != 0 {
                push(&mut out, &base, classes, &next);
                if out.len() >= MAX_CANDIDATES {
                    return out;
                }
            }
            if seen.len() < MAX_STATES && seen.insert((base.clone(), r.cout)) {
                queue.push_back((base, r.cout, next));
            }
        }
    }
    out
}

/// No dictionary verb or adjective ends in っ/ん plus its final kana (待っる, 読んむ).
fn geminate_or_moraic_n_ending(base: &str) -> bool {
    matches!(base.chars().rev().nth(1), Some('っ' | 'ッ' | 'ん' | 'ン'))
}

fn push(out: &mut Vec<Candidate>, base: &str, classes: u16, labels: &[&'static str]) {
    if let Some(c) = out
        .iter_mut()
        .find(|c| c.base == base && c.labels == labels)
    {
        c.classes |= classes;
    } else {
        out.push(Candidate {
            base: base.to_string(),
            classes,
            labels: labels.to_vec(),
        });
    }
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(build)
}

fn build() -> Vec<Rule> {
    let mut v: Vec<Rule> = Vec::new();
    let mut r = |from: &str, to: &str, cin: u32, cout: u32, label: &'static str| {
        v.push(Rule {
            from: from.into(),
            to: to.into(),
            cin,
            cout,
            label,
        });
    };
    const V1X: u32 = V1 as u32;
    const ADJ: u32 = ADJI as u32;
    const V5UX: u32 = V5U as u32;
    const V5KX: u32 = V5K as u32;

    // Polite ます forms rest on the continuative stem.
    r("ます", "", SURF, STEM, "polite");
    r("ません", "", SURF, STEM, "polite negative");
    r("ました", "", SURF, STEM, "polite past");
    r("ませんでした", "", SURF, STEM, "polite past negative");
    r("ましょう", "", SURF, STEM, "polite volitional");
    r("たい", "", ADJ, STEM, "-tai");
    r("ながら", "", SURF, STEM, "-nagara");
    r("なさい", "", SURF, STEM, "-nasai");
    r("すぎる", "", V1X, STEM, "-sugiru");
    r("そう", "", SURF, STEM, "-sou");

    // Auxiliaries that attach to the te-form.
    for (te, de) in [("ている", "でいる"), ("てる", "でる")] {
        r(te, "て", V1X, TE, "いる");
        r(de, "で", V1X, TE, "いる");
    }
    // Directional くる; inflected forms come through the 来る rules below.
    let vk = VK as u32;
    for (te, de) in [("てくる", "でくる"), ("て来る", "で来る")] {
        r(te, "て", vk, TE, "くる");
        r(de, "で", vk, TE, "くる");
    }
    r("てしまう", "て", V5UX, TE, "-te shimau");
    r("でしまう", "で", V5UX, TE, "-te shimau");
    r("ちゃう", "て", V5UX, TE, "-te shimau");
    r("じゃう", "で", V5UX, TE, "-te shimau");
    r("ておく", "て", V5KX, TE, "-te oku");
    r("でおく", "で", V5KX, TE, "-te oku");
    r("とく", "て", V5KX, TE, "-te oku");
    r("どく", "で", V5KX, TE, "-te oku");

    // Ichidan.
    r("て", "る", TE, V1X, "te-form");
    r("た", "る", SURF, V1X, "past");
    r("たら", "る", SURF, V1X, "-tara");
    r("ない", "る", ADJ, V1X, "negative");
    r("", "る", STEM, V1X, "");
    r("れば", "る", SURF, V1X, "conditional");
    r("ろ", "る", SURF, V1X, "imperative");
    r("よう", "る", SURF, V1X, "volitional");
    r("られる", "る", V1X, V1X, "passive/potential");
    r("させる", "る", V1X, V1X, "causative");

    // Godan rows: dictionary kana, i/a/e/o rows, te, past, classes.
    let ru = (V5R | V5RI | V5ARU) as u32;
    type Row = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        u32,
    );
    let rows: [Row; 9] = [
        ("う", "い", "わ", "え", "お", "って", "った", V5UX),
        (
            "く",
            "き",
            "か",
            "け",
            "こ",
            "いて",
            "いた",
            (V5K | V5KS) as u32,
        ),
        ("ぐ", "ぎ", "が", "げ", "ご", "いで", "いだ", V5G as u32),
        ("す", "し", "さ", "せ", "そ", "して", "した", V5S as u32),
        ("つ", "ち", "た", "て", "と", "って", "った", V5T as u32),
        ("ぬ", "に", "な", "ね", "の", "んで", "んだ", V5N as u32),
        ("ぶ", "び", "ば", "べ", "ぼ", "んで", "んだ", V5B as u32),
        ("む", "み", "ま", "め", "も", "んで", "んだ", V5M as u32),
        ("る", "り", "ら", "れ", "ろ", "って", "った", ru),
    ];
    for (u, i, a, e, o, te, ta, cls) in rows {
        // 行く is the one く-verb with a geminate te/past (v5k-s).
        let onbin = if u == "く" { V5KX } else { cls };
        let cat = |x: &str, y: &str| format!("{x}{y}");
        r(te, u, TE, onbin, "te-form");
        r(ta, u, SURF, onbin, "past");
        r(&cat(ta, "ら"), u, SURF, onbin, "-tara");
        // ある negates as ない, never あらない.
        r(&cat(a, "ない"), u, ADJ, cls & !(V5RI as u32), "negative");
        r(i, u, STEM, cls, "");
        r(&cat(e, "ば"), u, SURF, cls, "conditional");
        r(e, u, SURF, cls & !(V5ARU as u32), "imperative");
        r(&cat(o, "う"), u, SURF, cls, "volitional");
        r(&cat(e, "る"), u, V1X, cls, "potential");
        r(&cat(a, "れる"), u, V1X, cls, "passive");
        r(&cat(a, "せる"), u, V1X, cls, "causative");
        if u != "す" {
            r(&cat(a, "される"), u, V1X, cls, "causative-passive");
        }
    }
    let ks = V5KS as u32;
    r("って", "く", TE, ks, "te-form");
    r("った", "く", SURF, ks, "past");
    r("ったら", "く", SURF, ks, "-tara");
    // なさる・くださる etc. use an い stem and imperative.
    let aru = V5ARU as u32;
    r("い", "る", STEM, aru, "");
    r("い", "る", SURF, aru, "imperative");

    // 来る: kana stems vary, kanji spelling keeps 来.
    for (kana, kanji, cin, label) in [
        ("きて", "来て", TE, "te-form"),
        ("きた", "来た", SURF, "past"),
        ("きたら", "来たら", SURF, "-tara"),
        ("こない", "来ない", ADJ, "negative"),
        ("き", "来", STEM, ""),
        ("くれば", "来れば", SURF, "conditional"),
        ("こい", "来い", SURF, "imperative"),
        ("こよう", "来よう", SURF, "volitional"),
        ("こられる", "来られる", V1X, "passive/potential"),
        ("こさせる", "来させる", V1X, "causative"),
    ] {
        r(kana, "くる", cin, vk, label);
        r(kanji, "来る", cin, vk, label);
    }

    // する, and the noun it verbalizes (勉強する → 勉強, tagged `vs`).
    let vs = VS as u32;
    for (from, cin, label) in [
        ("して", TE, "te-form"),
        ("した", SURF, "past"),
        ("したら", SURF, "-tara"),
        ("しない", ADJ, "negative"),
        ("し", STEM, ""),
        ("すれば", SURF, "conditional"),
        ("しろ", SURF, "imperative"),
        ("しよう", SURF, "volitional"),
        ("される", V1X, "passive"),
        ("させる", V1X, "causative"),
    ] {
        r(from, "する", cin, vs, label);
    }
    r("する", "", vs, vs, "suru");

    // い-adjectives (and adjective-like ない/たい).
    r("かった", "い", SURF | DESU, ADJ, "past");
    r("くない", "い", ADJ, ADJ, "negative");
    r("くて", "い", SURF, ADJ, "te-form");
    r("く", "い", SURF, ADJ, "adverbial");
    r("ければ", "い", SURF, ADJ, "conditional");
    r("かったら", "い", SURF, ADJ, "-tara");
    r("いです", "い", SURF, ADJ, "polite");
    r("かったです", "かった", SURF, DESU, "polite");
    r("くありません", "い", SURF, ADJ, "polite negative");
    r(
        "くありませんでした",
        "い",
        SURF,
        ADJ,
        "polite past negative",
    );
    r("そう", "い", SURF, ADJ, "-sou");
    r("さそう", "い", SURF, ADJ, "-sou"); // よさそう, なさそう
    r("すぎる", "い", V1X, ADJ, "-sugiru");
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(input: &str, base: &str, tags: &str, labels: &[&str]) -> bool {
        candidates(input)
            .iter()
            .any(|c| c.base == base && accepts(c.classes, tags) && c.labels == labels)
    }

    #[track_caller]
    fn yes(input: &str, base: &str, tags: &str, labels: &[&str]) {
        assert!(
            has(input, base, tags, labels),
            "{input} -> {base} [{tags}] {labels:?}\n{:#?}",
            candidates(input)
        );
    }

    #[track_caller]
    fn no(input: &str, base: &str, tags: &str) {
        let c = candidates(input);
        assert!(
            !c.iter().any(|c| c.base == base && accepts(c.classes, tags)),
            "{input} -/-> {base} [{tags}]\n{c:#?}"
        );
    }

    #[test]
    fn te_form_both_scripts() {
        yes("待って", "待つ", "v5t", &["te-form"]);
        assert!(candidates("待って").iter().all(|c| !c.base.contains('っ')));
        yes("まって", "まつ", "v5t", &["te-form"]);
        yes("まって", "まう", "v5u", &["te-form"]);
        no("待って", "待つ", "v5r v5u v1");
        yes("読んで", "読む", "v5m", &["te-form"]);
        yes("行って", "行く", "v5k-s", &["te-form"]);
        no("行って", "行く", "v5k");
        no("書って", "書く", "v5k");
        yes("書いて", "書く", "v5k", &["te-form"]);
    }

    #[test]
    fn causative_and_progressive() {
        yes("離させる", "離す", "v5s", &["causative"]);
        yes("食べさせる", "食べる", "v1", &["causative"]);
        yes("切っている", "切る", "v5r", &["te-form", "いる"]);
        yes("切ってる", "切る", "v5r", &["te-form", "いる"]);
        yes("切っていた", "切る", "v5r", &["te-form", "いる", "past"]);
        yes(
            "切っています",
            "切る",
            "v5r",
            &["te-form", "いる", "polite"],
        );
        yes(
            "書かせられた",
            "書く",
            "v5k",
            &["causative", "passive/potential", "past"],
        );
        yes("書かされる", "書く", "v5k", &["causative-passive"]);
        yes("聞こえてくる", "聞こえる", "v1", &["te-form", "くる"]);
        yes(
            "聞こえてきた",
            "聞こえる",
            "v1",
            &["te-form", "くる", "past"],
        );
        yes(
            "聞こえて来た",
            "聞こえる",
            "v1",
            &["te-form", "くる", "past"],
        );
        yes("飛んでくる", "飛ぶ", "v5b", &["te-form", "くる"]);
        yes(
            "飛んできました",
            "飛ぶ",
            "v5b",
            &["te-form", "くる", "polite past"],
        );
        no("聞こえてくる", "くる", "vk");
        yes(
            "食べちゃった",
            "食べる",
            "v1",
            &["te-form", "-te shimau", "past"],
        );
    }

    #[test]
    fn polite_negative_past() {
        yes(
            "食べませんでした",
            "食べる",
            "v1",
            &["polite past negative"],
        );
        yes(
            "行きませんでした",
            "行く",
            "v5k-s",
            &["polite past negative"],
        );
        yes("しませんでした", "する", "vs-i", &["polite past negative"]);
        yes("来ませんでした", "来る", "vk", &["polite past negative"]);
        yes("きませんでした", "くる", "vk", &["polite past negative"]);
        yes("書かなかった", "書く", "v5k", &["negative", "past"]);
        yes(
            "書かなかったです",
            "書く",
            "v5k",
            &["negative", "past", "polite"],
        );
        yes(
            "なさいませんでした",
            "なさる",
            "v5aru",
            &["polite past negative"],
        );
        no("あらない", "ある", "v5r-i");
    }

    #[test]
    fn i_adjectives() {
        yes("高かった", "高い", "adj-i", &["past"]);
        yes("高くない", "高い", "adj-i", &["negative"]);
        yes("高くなかった", "高い", "adj-i", &["negative", "past"]);
        yes("高くて", "高い", "adj-i", &["te-form"]);
        yes("高く", "高い", "adj-i", &["adverbial"]);
        yes("高ければ", "高い", "adj-i", &["conditional"]);
        yes("高かったです", "高い", "adj-i", &["past", "polite"]);
        yes(
            "高くありませんでした",
            "高い",
            "adj-i",
            &["polite past negative"],
        );
        yes("よかった", "よい", "adj-ix", &["past"]);
        yes(
            "食べたくなかった",
            "食べる",
            "v1",
            &["-tai", "negative", "past"],
        );
        no("高かった", "高い", "v1 v5r");
    }

    #[test]
    fn kita_is_kuru_or_kiru() {
        yes("きた", "くる", "vk", &["past"]);
        yes("きた", "きる", "v1", &["past"]);
        yes("来た", "来る", "vk", &["past"]);
        yes("着た", "着る", "v1", &["past"]);
        no("来た", "くる", "vk");
        yes("こない", "くる", "vk", &["negative"]);
    }

    #[test]
    fn suru_nouns_and_bounds() {
        yes("勉強した", "勉強", "n vs", &["suru", "past"]);
        yes("勉強した", "勉強する", "vs", &["past"]);
        yes("ゲットした", "ゲット", "n vs", &["suru", "past"]);
        assert!(candidates("食べる").iter().all(|c| c.base != "食べる"));
        assert!(candidates("").is_empty());
        for w in [
            "させられませんでした",
            "食べさせられていませんでした",
            "ああああ",
        ] {
            assert!(candidates(w).len() <= MAX_CANDIDATES);
        }
        // Past forms are terminal: no stacking a second past or te-form on top.
        no("食べたた", "食べる", "v1");
        // No continuative stem as a bare input.
        no("書き", "書く", "v5k");
    }

    #[test]
    fn ordered_most_direct_first() {
        let c = candidates("待って");
        assert_eq!(c[0].labels, vec!["te-form"]);
        let c = candidates("食べませんでした");
        let i = c
            .iter()
            .position(|c| c.base == "食べる" && accepts(c.classes, "v1"))
            .unwrap();
        assert!(c[..i].iter().all(|x| x.labels.len() <= 1));
    }

    #[test]
    fn accepts_tags() {
        assert!(accepts(V5T, "v5t vt"));
        assert!(!accepts(V5T, "v5r vi"));
        assert!(accepts(VS, "n vs"));
        assert!(!accepts(0, "v1"));
    }
}
