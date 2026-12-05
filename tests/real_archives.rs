//! Real-archive checks. Sources default to /home/toad/working/jpdbalt; override with
//! JPDBALT_SOURCES. The archives are only read; the DB is built in Cargo's scratch dir.

use std::path::PathBuf;

fn sources() -> Option<PathBuf> {
    let dir = PathBuf::from(
        std::env::var("JPDBALT_SOURCES").unwrap_or_else(|_| "/home/toad/working/jpdbalt".into()),
    );
    if dir.join(jpdbalt::JMDICT_ZIP).exists() {
        Some(dir)
    } else {
        eprintln!("skipping: archives not found in {}", dir.display());
        None
    }
}

#[test]
fn real_archives_import_and_exact_lookup() {
    let Some(src) = sources() else { return };
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("real-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let db = scratch.join("lexicon.sqlite");

    let st = jpdbalt::import(&src, &db).unwrap();
    assert!(st.forms > 200_000 && st.senses > 300_000, "{st:?}");
    assert!(jpdbalt::import(&src, &db).is_err(), "second import must not clobber");

    let conn = jpdbalt::open_readonly(&db).unwrap();
    jpdbalt::integrity_check(&conn).unwrap();

    let e = jpdbalt::lookup(&conn, "小学校", Some("しょうがっこう")).unwrap();
    assert_eq!(e.len(), 1);
    let e = &e[0];
    assert_eq!(e.seq, 1347870);
    assert_eq!(e.jpdb_rank, Some(2883));
    assert_eq!(e.ruby.as_deref(), Some("小[しょう] 学[がっ] 校[こう]"));
    assert!(e.senses[0].glosses.iter().any(|g| g == "elementary school"), "{e:?}");

    assert!(jpdbalt::lookup(&conn, "小学校ではない語", None).unwrap().is_empty());
    assert!(jpdbalt::lookup(&conn, "小学校", Some("しょうがく")).unwrap().is_empty());

    // 止まる has three distinct sequences/readings, each with its own exact rank.
    let e = jpdbalt::lookup(&conn, "止まる", None).unwrap();
    let got: Vec<_> = e.iter().map(|x| (x.seq, x.reading.as_str(), x.jpdb_rank)).collect();
    assert_eq!(
        got,
        vec![(1310620, "とまる", Some(656)), (2657130, "とどまる", Some(54301)), (2657250, "やまる", Some(232601))]
    );
    assert!(e[0].senses.iter().any(|s| s.glosses.iter().any(|g| g == "to perch on")));

    // いる: reading-less ranks 18 and 701 are resolved only by Kana-ZIP links
    // (居る 18㋕, 要る 701㋕); the JMdict kana form いる belongs to 居る's sequence.
    let e = jpdbalt::lookup(&conn, "いる", Some("いる")).unwrap();
    let literal: Vec<_> = e.iter().filter(|x| x.spelling == "いる").map(|x| (x.seq, x.jpdb_rank)).collect();
    assert_eq!(literal, [(1577980, Some(18))]);
    assert_eq!(e[1].spelling, "居る");
    assert_eq!(e[1].jpdb_rank, Some(3021), "kanji ranks stay exact");
    // くれる: literal kana rank 40 (呉れる 40㋕) first, kanji ranks preserved; romaji the same.
    let k = jpdbalt::lookup(&conn, "くれる", None).unwrap();
    let got: Vec<_> = k.iter().take(3).map(|x| (x.spelling.as_str(), x.seq, x.jpdb_rank)).collect();
    assert_eq!(got, [("くれる", 1269130, Some(40)), ("暮れる", 1514960, Some(7745)), ("呉れる", 1269130, Some(30172))]);
    assert_eq!(jpdbalt::lookup(&conn, &jpdbalt::normalize_query("kureru"), None).unwrap(), k);
    // 居る/いる and 居る/おる stay separate sequences.
    let seqs: Vec<_> = jpdbalt::lookup(&conn, "居る", None).unwrap().iter().map(|x| (x.seq, x.reading.clone())).collect();
    assert!(seqs.contains(&(1577980, "いる".into())) && seqs.contains(&(1577985, "おる".into())), "{seqs:?}");

    // Reading query: homophones in JPDB rank order, unranked last.
    let e = jpdbalt::lookup(&conn, "ふるい", None).unwrap();
    let got: Vec<_> = e.iter().map(|x| (x.spelling.as_str(), x.jpdb_rank)).collect();
    assert_eq!(
        got,
        vec![
            ("古い", Some(1192)),
            ("旧い", Some(35007)),
            ("篩", Some(64359)),
            ("故い", Some(64403)),
            ("震い", Some(111103)),
            ("篩い", None)
        ]
    );
    // Literal kana spelling matches both branches but appears once; homophones are kept.
    let e = jpdbalt::lookup(&conn, "いる", None).unwrap();
    let mut keys: Vec<_> = e.iter().map(|x| (x.seq, x.spelling.clone(), x.reading.clone())).collect();
    let n = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), n, "duplicate form rows");
    for s in ["いる", "居る", "要る"] {
        assert!(e.iter().any(|x| x.spelling == s), "{s} missing");
    }
    // Romaji is normalized to the same kana query, so choices and order are identical.
    let kana = jpdbalt::lookup(&conn, "つく", None).unwrap();
    assert_eq!(jpdbalt::lookup(&conn, &jpdbalt::normalize_query("tsuku"), None).unwrap(), kana);
    for s in ["着く", "付く"] {
        assert!(kana.iter().any(|x| x.spelling == s), "{s} missing");
    }
    // Spelling shares: 侍/さむらい with reading-less kana ranks; 士/し (3773) is another word.
    let sh = jpdbalt::shares::spelling_shares(&conn, 1314780, "さむらい").unwrap();
    let got: Vec<_> = sh.iter().map(|x| (x.spelling.as_str(), x.rank, x.percent.map(|p| p.round() as i64))).collect();
    assert_eq!(
        got,
        [
            ("侍", Some(8648), Some(61)),
            ("サムライ", Some(23992), Some(22)),
            ("さむらい", Some(38500), Some(14)),
            ("士", Some(146901), Some(4))
        ]
    );
    // いる/くれる kana ranks come only from one-to-one links; no unique-rank guess.
    let rows: Vec<(String, i64, i64)> = conn
        .prepare("SELECT spelling, seq, rank FROM spelling_rank WHERE spelling IN ('いる', 'イル', 'くれる') ORDER BY spelling, seq")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            ("いる".into(), 1546640, 701),
            ("いる".into(), 1577980, 18),
            ("くれる".into(), 1269130, 40),
            ("くれる".into(), 1514960, 66301)
        ]
    );
    // Only one attributable ranked spelling for 最も/もっとも: no comparison.
    assert!(jpdbalt::shares::spelling_shares(&conn, 1293700, "もっとも").unwrap().is_empty());

    // Shortlist groups by sequence + reading: 呉/ご soybean (with 豆油, 豆汁) and Wu stay
    // separate; the soybean row gets its explaining second gloss; くれる 40 heads its group.
    let go = jpdbalt::lookup(&conn, "ご", None).unwrap();
    let groups = jpdbalt::shortlist::group(&go);
    let lines = jpdbalt::shortlist::format(&go, &groups, None, None);
    let soy: Vec<_> = lines.iter().filter(|l| l.contains("呉【ご】")).collect();
    assert_eq!(soy.len(), 2, "{lines:#?}");
    assert!(soy[0].contains("also 豆油 (rank 224,150), 豆汁 (rank 231,385)") && soy[0].contains("— go; soy beans"), "{soy:?}");
    assert!(soy[1].contains("— Wu (region") && !soy[1].contains("also"), "{soy:?}");
    assert!(lines.iter().all(|l| !l.contains("豆油【")));
    let gloss_col: Vec<_> = lines.iter().map(|l| unicode_width::UnicodeWidthStr::width(&l[..l.find(" — ").unwrap()])).collect();
    assert!(gloss_col.windows(2).all(|w| w[0] == w[1]), "{lines:#?}");
    let kureru = jpdbalt::lookup(&conn, "くれる", None).unwrap();
    let kg = jpdbalt::shortlist::group(&kureru);
    let kl = jpdbalt::shortlist::format(&kureru, &kg, None, None);
    assert!(kl[0].starts_with("1. くれる【くれる】  rank    40  also 呉れる (rank 30,172)"), "{kl:#?}");
    assert_eq!((kureru[kg[1].primary].spelling.as_str(), kureru[kg[1].primary].jpdb_rank), ("暮れる", Some(7745)));

    // Deinflection (engine: jpdbalt::deinflect): exact matches first, POS-checked
    // dictionary forms after, each with its transform chain.
    let inf = |q: &str, r: Option<&str>| -> Vec<(String, String, Option<String>)> {
        jpdbalt::inflected::lookup_inflected(&conn, &jpdbalt::normalize_query(q), r)
            .unwrap()
            .into_iter()
            .map(|f| (f.entry.spelling, f.entry.reading, f.via.map(|v| v.label())))
            .collect()
    };
    let first = |q: &str| inf(q, None).into_iter().next().unwrap();
    assert_eq!(first("待って"), ("待つ".into(), "まつ".into(), Some("te-form".into())));
    assert_eq!(first("まって"), first("matte"));
    assert_eq!(first("まって").0, "待つ");
    assert_eq!(first("離させる"), ("離す".into(), "はなす".into(), Some("causative".into())));
    assert_eq!(first("切っている"), ("切る".into(), "きる".into(), Some("te-form + いる".into())));
    assert_eq!(first("高かった"), ("高い".into(), "たかい".into(), Some("past".into())));
    assert_eq!(first("食べなかった").0, "食べる");
    assert_eq!(first("待ちます").0, "待つ");
    assert_eq!(first("聞こえてくる"), ("聞こえる".into(), "きこえる".into(), Some("te-form + くる".into())));
    assert_eq!(first("聞こえてきた").2.as_deref(), Some("te-form + くる + past"));
    assert_eq!(first("飛んでくる"), ("飛ぶ".into(), "とぶ".into(), Some("te-form + くる".into())));
    let kita = inf("きた", None);
    assert_eq!((kita[0].0.as_str(), kita[0].2.as_deref()), ("北", None), "{kita:?}");
    let pos = |s: &str| kita.iter().position(|x| x.0 == s && x.2.is_some());
    assert!(pos("来る").is_some() && pos("着る").is_some(), "{kita:?}");
    assert!(kita.iter().all(|x| x.2.is_none() || x.0 != "北"));
    // --reading filters the dictionary reading; kanji guesses only match that spelling.
    assert!(inf("きた", Some("くる")).iter().all(|x| x.1 == "くる"));
    assert!(inf("待って", None).iter().all(|x| x.0 == "待つ"));
    // Direct lookups are unchanged at the head of the list.
    assert_eq!(inf("小学校", None)[0], ("小学校".into(), "しょうがっこう".into(), None));

    // Shared query flow (CLI + HTTP): typed outcomes and JSON.
    use jpdbalt::query::{self, Error as QErr};
    use serde_json::json;
    let lj = |q: &str, mode: &str, r: Option<&str>, p: Option<usize>, kr: Option<&str>| query::lookup_json(&conn, q, mode, r, p, kr);
    let sl = lj("くれる", "auto", None, None, None).unwrap();
    assert_eq!(sl["kind"], "shortlist");
    assert_eq!(sl["matched_by"], "word");
    assert_eq!(sl["groups"][0]["id"], json!({"seq": 1269130, "spelling": "くれる", "reading": "くれる"}));
    assert_eq!(sl["groups"][0]["rank"], 40);
    assert_eq!(sl["groups"][0]["alternates"][0]["id"]["spelling"], "呉れる");
    assert_eq!(sl["groups"][0]["alternates"][0]["rank"], 30172);
    assert_eq!(sl["groups"][1]["id"]["spelling"], "暮れる");
    assert_eq!(lj("kureru", "auto", None, None, None).unwrap(), sl);
    // pick opens the same group as the shortlist index; romaji tsuku pick 2 = 付く.
    let ts = lj("tsuku", "auto", None, None, None).unwrap();
    let picked = lj("tsuku", "vocabulary", None, Some(2), None).unwrap();
    assert_eq!(picked["kind"], "entry");
    assert_eq!(picked["id"], ts["groups"][1]["id"]);
    assert_eq!(picked["id"]["spelling"], "付く");
    assert!(picked["vocabulary"].as_array().unwrap().iter().any(|v| v["id"]["spelling"] == "気が付く"));
    // Vocabulary rows carry the exact form's validated ruby, as the headword does.
    let ki = picked["vocabulary"].as_array().unwrap().iter().find(|v| v["id"]["spelling"] == "気が付く").unwrap();
    assert_eq!(ki["ruby"], "気[き] が 付[つ] く");
    let onna = lj("女", "kanji", None, None, None).unwrap();
    let row = onna["vocabulary"].as_array().unwrap().iter().find(|v| v["id"]["spelling"] == "女の子").unwrap();
    assert_eq!((row["id"]["reading"].as_str(), row["ruby"].as_str()), (Some("おんなのこ"), Some("女[おんな] の 子[こ]")));
    let head = query::entry_json(&conn, row["id"]["seq"].as_i64().unwrap(), "女の子", "おんなのこ", false).unwrap();
    assert_eq!(head["ruby"], row["ruby"]);
    let all = jpdbalt::kanji::card(&conn, '女', None).unwrap().unwrap().vocabulary;
    assert!(all.iter().any(|w| w.ruby.is_none()), "rows without stored ruby stay null");
    assert!(all.iter().filter(|w| w.ruby.is_some()).count() > all.len() / 2);
    // Card used_in_kanji: the standalone reverse list, minus non-Han hosts.
    let reverse = |c: &str| lj(c, "used-in-kanji", None, None, None).unwrap()["hosts"].clone();
    let card_hosts = |c: &str| lj(c, "kanji", None, None, None).unwrap()["used_in_kanji"].clone();
    assert_eq!(card_hosts("小"), reverse("小"));
    assert_eq!(card_hosts("小").as_array().unwrap().len(), 126);
    let nishi = reverse("西");
    assert!(nishi.as_array().unwrap().iter().any(|h| h["character"] == "⻃"), "radical host in standalone list");
    let mut want = nishi.as_array().unwrap().clone();
    want.retain(|h| h["character"] != "⻃");
    assert_eq!(card_hosts("西"), json!(want));
    assert_eq!(onna["used_in_kanji"][0], json!({"character": "要", "direct": true, "meaning": "need", "newspaper_rank": 106}));
    assert_eq!(card_hosts("鬱"), json!([]), "valid empty list");
    assert!(matches!(lj("tsuku", "auto", None, Some(99), None), Err(QErr::BadRequest(_))));
    // Deinflection: entry with ordered labels; きた mixes exact and inflected groups.
    let te = lj("切っている", "auto", None, None, None).unwrap();
    assert_eq!((te["id"]["spelling"].as_str(), te["inflection"]["labels"].clone()), (Some("切る"), json!(["te-form", "いる"])));
    let kk = lj("聞こえてくる", "auto", None, None, None).unwrap();
    assert_eq!((kk["id"]["spelling"].as_str(), kk["inflection"]["labels"].clone()), (Some("聞こえる"), json!(["te-form", "くる"])));
    let kita = lj("きた", "auto", None, None, None).unwrap();
    assert_eq!(kita["groups"][0]["id"]["spelling"], "北");
    assert!(kita["groups"][0]["inflection"].is_null());
    assert!(kita["groups"].as_array().unwrap().iter().any(|g| g["id"]["spelling"] == "来る" && g["inflection"]["labels"] == json!(["past"])));
    // Meaning: matched gloss kept per group (何々 → "wait…" from sense 3).
    let mw = lj("wait", "meaning", None, None, None).unwrap();
    assert_eq!((mw["matched_by"].as_str(), mw["groups"][0]["id"]["spelling"].as_str()), (Some("meaning"), Some("待つ")));
    let nani = mw["groups"].as_array().unwrap().iter().find(|g| g["id"]["spelling"] == "何々").unwrap();
    assert!(nani["gloss"].as_str().unwrap().starts_with("wait"), "{nani}");
    // Spelling shares: JMdict forms have IDs, evidence-only kana spellings do not.
    let sam = lj("侍", "auto", Some("さむらい"), None, None).unwrap();
    let shares = sam["spelling_shares"].as_array().unwrap();
    assert_eq!(shares[0]["id"]["spelling"], "侍");
    assert!(shares[1]["id"].is_null() && shares[1]["spelling"] == "サムライ");
    // Exact entry by ID: same shape, no inflection, 404 for unknown tuples.
    let ex = query::entry_json(&conn, 1410590, "待つ", "まつ", false).unwrap();
    let via = lj("待って", "auto", None, None, None).unwrap();
    assert_eq!(ex["id"], via["id"]);
    assert!(ex["inflection"].is_null() && via["inflection"]["labels"] == json!(["te-form"]));
    assert_eq!(ex["senses"], via["senses"]);
    assert!(matches!(query::entry_json(&conn, 1410590, "待つ", "まった", false), Err(QErr::NotFound(_))));
    assert!(matches!(query::entry_json(&conn, 1, "待つ", "まつ", false), Err(QErr::NotFound(_))));
    // kanji_keywords: same exact-glyph keyword as the cards, in lookup and entry alike.
    let kk = query::entry_json(&conn, 1245570, "空港", "くうこう", false).unwrap();
    assert_eq!(kk["kanji_keywords"], json!({"空": "empty", "港": "harbor"}));
    assert_eq!(lj("空港", "auto", None, None, None).unwrap()["kanji_keywords"], kk["kanji_keywords"]);
    for g in ['空', '港'] {
        let c = jpdbalt::kanji::card(&conn, g, None).unwrap().unwrap();
        assert_eq!(kk["kanji_keywords"][g.to_string()], json!(c.keyword.unwrap()));
    }
    let hito = query::entry_json(&conn, 1580650, "人々", "ひとびと", false).unwrap();
    assert_eq!(hito["kanji_keywords"], json!({"人": "person"}));
    assert_eq!(ex["kanji_keywords"], json!({"待": "wait"}));
    assert_eq!(query::entry_json(&conn, 1000060, "々", "のま", false).unwrap()["kanji_keywords"], json!({}));
    // Kanji: typed card, reading filter by aligned single-character ruby.
    let card = jpdbalt::kanji::card(&conn, '時', Some("とき")).unwrap().unwrap();
    assert!(card.vocabulary.iter().all(|w| w.spelling != "時間"));
    assert_eq!(card.vocabulary[0].spelling, "時");
    assert!(jpdbalt::kanji::card(&conn, '時', None).unwrap().unwrap().vocabulary.iter().any(|w| w.spelling == "時間"));
    let toki = lj("時", "kanji", None, None, Some("toki")).unwrap();
    assert_eq!(toki, lj("時", "kanji", None, None, Some("とき")).unwrap());
    assert_eq!(toki["kanji_reading"], "とき");
    assert_eq!(toki["vocabulary"].as_array().unwrap().len(), toki["vocabulary_total"].as_u64().unwrap() as usize);
    let plain = lj("時", "kanji", None, None, None).unwrap();
    assert_eq!(plain["vocabulary"].as_array().unwrap().len(), 10);
    assert_eq!((plain["keyword"].as_str(), plain["onyomi"].clone()), (Some("time"), json!(["ジ"])));
    assert!(matches!(lj("時", "auto", None, None, Some("toki")), Err(QErr::BadRequest(_))));
    assert!(matches!(lj("時", "kanji", None, None, Some("時")), Err(QErr::BadRequest(_))));
    assert!(matches!(lj("小", "kanji", Some("しょう"), None, None), Err(QErr::BadRequest(_))));
    // Composed of: exact aligned forms inside the selected form, stable IDs and glosses.
    let parts = |seq: i64, sp: &str, rd: &str| -> Vec<(i64, String, String, String)> {
        let v = query::entry_json(&conn, seq, sp, rd, false).unwrap();
        v["composed_of"].as_array().unwrap().iter().map(|p| (
            p["id"]["seq"].as_i64().unwrap(), p["id"]["spelling"].as_str().unwrap().to_string(),
            p["id"]["reading"].as_str().unwrap().to_string(), p["gloss"].as_str().unwrap().to_string())).collect()
    };
    let t = |seq: i64, sp: &str, rd: &str, g: &str| (seq, sp.to_string(), rd.to_string(), g.to_string());
    assert_eq!(parts(1953030, "生野菜", "なまやさい"), [t(1378450, "生", "なま", "raw"), t(1537370, "野菜", "やさい", "vegetable")]);
    assert_eq!(parts(5584572, "任天堂", "にんてんどう"), [t(1467110, "任", "にん", "obligation"), t(1440050, "天堂", "てんどう", "heaven")]);
    // 共同 cooperation (1591660), not the Kyodo News company entry (5220560).
    assert_eq!(parts(1933270, "共同作業", "きょうどうさぎょう"), [t(1591660, "共同", "きょうどう", "cooperation"), t(1297540, "作業", "さぎょう", "work")]);
    // Particle が and suffix 中 stay uncovered; 雰囲 has no form.
    assert_eq!(parts(1591050, "気が付く", "きがつく"), [t(1221520, "気", "き", "spirit"), t(1495740, "付く", "つく", "to be attached")]);
    assert_eq!(parts(1753790, "世界中", "せかいじゅう"), [t(1373860, "世界", "せかい", "the world")]);
    assert_eq!(parts(1505070, "雰囲気", "ふんいき"), [t(1221520, "気", "き", "spirit")]);
    // No furigana row (unknown alignment), grouped ruby, and no proper part: empty.
    let empty = |q: &str, r: &str| {
        let v = lj(q, "auto", Some(r), None, None).unwrap();
        assert_eq!(v["kind"], "entry", "{q}");
        assert_eq!(v["composed_of"], json!([]), "{q}");
    };
    empty("真っ赤", "まっか");
    empty("今日", "きょう");
    assert!(parts(1591660, "共同", "きょうどう").is_empty());
    // Each part ID opens via /v1/entry; lookup and entry agree; parts are not recursed.
    let via_lookup = lj("共同作業", "auto", None, None, None).unwrap();
    assert_eq!(via_lookup["composed_of"], query::entry_json(&conn, 1933270, "共同作業", "きょうどうさぎょう", false).unwrap()["composed_of"]);
    for p in via_lookup["composed_of"].as_array().unwrap() {
        let id = &p["id"];
        let e = query::entry_json(&conn, id["seq"].as_i64().unwrap(), id["spelling"].as_str().unwrap(), id["reading"].as_str().unwrap(), false).unwrap();
        assert_eq!(e["id"], *id);
    }

    // display_form: exact typed kana alias attributable to the selected seq/reading only.
    let fk = lj("ふくれる", "auto", None, None, None).unwrap();
    assert_eq!(fk["id"], json!({"seq": 1602550, "spelling": "膨れる", "reading": "ふくれる"}));
    assert_eq!((fk["rank"].as_i64(), fk["ruby"].as_str()), (Some(8942), Some("膨[ふく] れる")), "canonical data unchanged");
    assert_eq!(fk["display_form"], json!({"spelling": "ふくれる", "rank": 19585}));
    assert_eq!(lj("ふくれる", "vocabulary", None, Some(1), None).unwrap()["display_form"], fk["display_form"]);
    let mut without = fk.clone();
    without.as_object_mut().unwrap().remove("display_form");
    let canon = lj("膨れる", "auto", None, None, None).unwrap();
    assert!(canon.get("display_form").is_none());
    assert_eq!(without, canon, "alias changes nothing else");
    for (q, mode, pick) in [("fukureru", "auto", None), ("ふくれた", "auto", None), ("swell", "meaning", Some(1)),
                            ("いる", "auto", Some(3)), ("くれる", "auto", Some(1)), ("ふくれるか", "auto", None)] {
        let v = lj(q, mode, None, pick, None).unwrap();
        assert!(v.get("display_form").is_none(), "{q} {mode} {pick:?}");
    }
    // Shortlists never carry it; a homophone group shows only its own attributed rank.
    assert!(lj("くれる", "auto", None, None, None).unwrap().get("display_form").is_none());
    let kure2 = lj("くれる", "auto", None, Some(2), None).unwrap();
    assert_eq!((kure2["id"]["spelling"].as_str(), kure2["display_form"]["rank"].as_i64()), (Some("暮れる"), Some(66301)));
    // Stable entry by ID has no lookup context.
    for voc in [false, true] {
        assert!(query::entry_json(&conn, 1602550, "膨れる", "ふくれる", voc).unwrap().get("display_form").is_none());
    }

    // Auto prefix fallback: whole query first, then the longest leading Japanese prefix.
    let pre = lj("行ってしまいましょうか", "auto", None, None, None).unwrap();
    assert_eq!((pre["kind"].as_str(), pre["matched_surface"].as_str(), pre["remainder"].as_str()),
        (Some("shortlist"), Some("行ってしまいましょう"), Some("か")));
    assert_eq!(pre["groups"][0]["id"]["spelling"], "行く");
    let p1 = lj("行ってしまいましょうか", "auto", None, Some(1), None).unwrap();
    assert_eq!((p1["kind"].as_str(), p1["id"]["spelling"].as_str()), (Some("entry"), Some("行く")));
    assert_eq!(p1["inflection"]["labels"], pre["groups"][0]["inflection"]["labels"]);
    assert_eq!(p1["inflection"]["labels"][0], "te-form");
    assert_eq!((p1["matched_surface"].as_str(), p1["remainder"].as_str()), (Some("行ってしまいましょう"), Some("か")));
    let punct = lj("小学校へ行った。", "auto", None, None, None).unwrap();
    assert_eq!((punct["id"]["spelling"].as_str(), punct["remainder"].as_str()), (Some("小学校"), Some("へ行った。")));
    let bang = lj("食べた！", "auto", None, None, None).unwrap();
    assert_eq!((bang["id"]["spelling"].as_str(), bang["matched_surface"].as_str(), bang["remainder"].as_str()), (Some("食べる"), Some("食べた"), Some("！")));
    // Whole-query matches carry no prefix fields; explicit modes never take prefixes.
    let nanika = lj("何か", "auto", None, None, None).unwrap();
    assert!(nanika.get("matched_surface").is_none() && nanika.get("remainder").is_none());
    assert_eq!(nanika["groups"][0]["id"]["spelling"], "何か");
    assert!(lj("小学校", "auto", None, None, None).unwrap().get("remainder").is_none());
    assert!(matches!(lj("行ってしまいましょうか", "vocabulary", None, None, None), Err(QErr::NotFound(_))));
    assert!(matches!(lj("行ってしまいましょうか", "meaning", None, None, None), Err(QErr::NotFound(_))));
    // --reading filters prefix probes too; romaji/English are never split.
    let rd = lj("行ってしまいましょうか", "auto", Some("おこなう"), None, None).unwrap();
    assert_eq!((rd["id"]["spelling"].as_str(), rd["remainder"].as_str()), (Some("行う"), Some("か")));
    assert!(matches!(lj("tsukuka", "auto", None, None, None), Err(QErr::NotFound(_))));
    assert!(lj("whiskers", "auto", None, None, None).unwrap().get("remainder").is_none());
    let exact = query::entry_json(&conn, 1578850, "行く", "いく", false).unwrap();
    assert!(exact.get("matched_surface").is_none());

    // Auto: lone Han miss falls back to the kanji card; reverse components.
    assert_eq!(lj("亅", "auto", None, None, None).unwrap()["kind"], "kanji");
    assert_eq!(lj("鬱", "auto", None, None, None).unwrap()["kind"], "entry");
    let rev = lj("小", "used-in-kanji", None, None, None).unwrap();
    assert_eq!(rev["kind"], "used_in_kanji");
    assert!(rev["hosts"].as_array().unwrap().iter().any(|h| h["character"] == "少" && h["direct"] == true));
    assert!(matches!(lj("xyzzyqq", "auto", None, None, None), Err(QErr::NotFound(_))));
    assert!(matches!(lj("x", "bogus", None, None, None), Err(QErr::BadRequest(_))));

    // Vocabulary for 付く/つく: aligned つく compounds only, one row per sequence+reading,
    // by estimated word rank; no self, no 着く-only spelling.
    let v = jpdbalt::vocabulary(&conn, "付く", "つく").unwrap();
    let pos = |s: &str| v.iter().position(|x| x.spelling == s);
    let (a, b, c) = (pos("気が付く").unwrap(), pos("張り付く").unwrap(), pos("凍り付く").unwrap());
    assert!(a < b && b < c, "{a} {b} {c}");
    assert!(v.iter().all(|x| x.spelling != "付く" && x.spelling.contains("付く")));
    assert!(pos("気付く").is_none() && pos("色付く").is_none(), "づく readings must be excluded");
    let ranks: Vec<_> = v.iter().map(|x| x.word_rank.unwrap_or(i64::MAX)).collect();
    assert!(ranks.windows(2).all(|w| w[0] <= w[1]));
    // 傷付く and 疵付く share a sequence: collapsed to the better-ranked 傷付く.
    assert!(pos("傷付く").is_some() && pos("疵付く").is_none());
    let mut groups: Vec<_> = v.iter().map(|x| (x.seq, &x.reading)).collect();
    let n = groups.len();
    groups.sort();
    groups.dedup();
    assert_eq!(groups.len(), n);
    // Word rank sums attributable spellings per sequence+reading: 呉れる's group has
    // くれる 40, 暮れる's doesn't; the 呉 card shows the eligible 呉れる with that rank.
    let wr = |seq: i64| -> (f64, i64) {
        conn.query_row("SELECT score, word_rank FROM word_rank WHERE seq = ?1 AND reading = 'くれる'", [seq], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    };
    let ((give, give_rank), (dark, _)) = (wr(1269130), wr(1514960));
    assert!(give > 1.0 / 140.0 && dark < 1.0 / 140.0, "{give} {dark}");
    // 呉/ご is one exact JPDB key (20,360) in two sequences (Wu, soybean): direct lookup
    // keeps the spelling rank, but it confers no word rank; Wu has no other evidence.
    let go = jpdbalt::lookup(&conn, "呉", Some("ご")).unwrap();
    assert_eq!(go.iter().map(|e| e.jpdb_rank).collect::<Vec<_>>(), [Some(20360), Some(20360)]);
    let n: i64 = conn
        .query_row("SELECT count(*) FROM spelling_rank WHERE spelling = '呉' AND reading = 'ご'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    let unscored: Vec<i64> = go
        .iter()
        .filter(|e| {
            conn.query_row("SELECT count(*) FROM word_rank WHERE seq = ?1 AND reading = 'ご'", [e.seq], |r| r.get::<_, i64>(0))
                .unwrap()
                == 0
        })
        .map(|e| e.seq)
        .collect();
    assert_eq!(unscored, [2836255]);
    let card = jpdbalt::kanji::lookup(&conn, '呉').unwrap().unwrap();
    let first = card.lines().skip_while(|l| !l.starts_with("Vocabulary")).nth(1).unwrap();
    assert!(first.contains("1. 呉れる【くれる】") && first.contains("word rank"), "{card}");
    assert!(first.contains(&format!(" {} — to give", jpdbalt::group_digits(give_rank))), "{first}");
    // 朝日/あさひ exists under two sequences but is listed once, with a gloss.
    let v = jpdbalt::vocabulary(&conn, "朝", "あさ").unwrap();
    let hits: Vec<_> = v.iter().filter(|x| x.spelling == "朝日" && x.reading == "あさひ").collect();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert!(hits[0].gloss.is_some());
    let mut keys: Vec<_> = v.iter().map(|x| (&x.spelling, &x.reading)).collect();
    let n = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), n);

    // English meanings: whole-token, case-insensitive; exact gloss bases first.
    let hits = jpdbalt::meaning::search(&conn, "wait", None).unwrap();
    // 何々 matches only in sense 3 ("wait"); the shortlist gloss must be that one.
    let nani = hits.iter().find(|h| h.entry.spelling == "何々").unwrap();
    assert_eq!(nani.gloss, "wait");
    assert_eq!(nani.entry.senses[0].glosses[0], "what", "full senses keep original order");
    assert!(hits.iter().all(|h| h.gloss.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|t| t == "wait")));
    let w: Vec<_> = hits.into_iter().map(|h| h.entry).collect();
    assert_eq!((w[0].spelling.as_str(), w[0].reading.as_str(), w[0].jpdb_rank), ("待つ", "まつ", Some(102)));
    let top: Vec<_> = w.iter().take(3).map(|e| e.spelling.as_str()).collect();
    assert_eq!(top, ["待つ", "待ち構える", "俟つ"]);
    let upper: Vec<_> = jpdbalt::meaning::search(&conn, "WAIT", None).unwrap().into_iter().map(|h| h.entry).collect();
    assert_eq!(upper, w);
    for e in &w {
        let all: Vec<_> = e.senses.iter().flat_map(|s| s.glosses.iter()).map(|g| g.to_lowercase()).collect();
        assert!(all.iter().any(|g| g.split(|c: char| !c.is_alphanumeric()).any(|t| t == "wait")), "{e:?}");
    }
    assert!(!w.iter().any(|e| e.senses.iter().flat_map(|s| s.glosses.iter()).all(|g| !g.to_lowercase().contains("wait"))));
    let waiter: Vec<_> = jpdbalt::meaning::search(&conn, "waiter", None).unwrap().into_iter().map(|h| h.entry).collect();
    assert!(!waiter.is_empty() && waiter.iter().all(|e| !w.contains(e)), "wait must not match waiter");
    let p = jpdbalt::meaning::search(&conn, "wait for", None).unwrap();
    assert!(p.iter().any(|h| h.entry.spelling == "待ち受ける") && p.len() < w.len());
    let r = jpdbalt::meaning::search(&conn, "wait", Some("まつ")).unwrap();
    assert!(!r.is_empty() && r.iter().all(|h| h.entry.reading == "まつ"));
    assert!(jpdbalt::meaning::search(&conn, "zzzqqq", None).unwrap().is_empty());

    // --reading filters both branches exactly.
    let e = jpdbalt::lookup(&conn, "いる", Some("おる")).unwrap();
    assert!(e.is_empty(), "{e:?}");
    let e = jpdbalt::lookup(&conn, "居る", Some("おる")).unwrap();
    assert!(!e.is_empty() && e.iter().all(|x| x.reading == "おる"));

    // Study-frequency proxy: global score ranks and fixed bands.
    let card = |c| jpdbalt::kanji::lookup(&conn, c).unwrap().unwrap();
    let study = |c| jpdbalt::kanji::card(&conn, c, None).unwrap().unwrap().study_rank;
    assert_eq!((study('士'), study('侍'), study('扌')), (Some(326), Some(1622), None));
    assert!(card('士').contains("\n  Frequency: very common\n"));
    assert!(card('侍').contains("\n  Frequency: moderate\n"));
    assert!(!card('侍').contains("newspaper"));
    assert!(card('扌').contains("\n  Frequency: unknown\n"));
    // Reading mix for 待: ま/たい major; まち (raw 1.92%) stays Rare.
    let mix = card('待');
    let mix = &mix[mix.find("Reading mix").unwrap()..mix.find("\n\nComponents").unwrap()];
    assert!(mix.ends_with(
        "\n    ~66% ま    e.g. 待つ【まつ】\n    ~32% たい  e.g. 期待【きたい】\n    Rare: まち・まつ・だい"
    ), "{mix}");
    assert!(card('扌').contains("\n  Reading mix: Unknown — "));

    // Literal KanjiVG membership of 小: 126 hosts, direct beats nested, ranked first.
    // direct = first named group on its branch, the same boundary as card components.
    let t = std::time::Instant::now();
    let hosts = jpdbalt::kanji::used_in(&conn, '小').unwrap();
    eprintln!("used_in 小: {:?}", t.elapsed());
    assert_eq!(hosts.len(), 126);
    let kind = |c: &str| hosts.iter().find(|h| h.ch == c).map(|h| (h.direct, h.freq));
    assert_eq!(kind("少"), Some((true, Some(287))));
    assert_eq!(kind("歳"), Some((true, Some(269))));
    assert_eq!(kind("京"), Some((true, Some(74))), "under an unnamed wrapper");
    assert_eq!(kind("原"), Some((false, Some(172))));
    assert_eq!((kind("小"), kind("光")), (None, None), "no self, no kvg:original alias");
    let direct: Vec<_> = hosts.iter().filter(|h| h.direct).map(|h| h.ch.as_str()).collect();
    assert_eq!(direct.len(), 13, "{direct:?}");
    for h in &hosts {
        let c = jpdbalt::kanji::card(&conn, h.ch.chars().next().unwrap(), None).unwrap().unwrap();
        assert_eq!(c.components.iter().any(|x| x.element == "小"), h.direct, "{}", h.ch);
    }
    let comps = |c: char| -> Vec<String> {
        jpdbalt::kanji::card(&conn, c, None).unwrap().unwrap().components.into_iter().map(|x| x.element).collect()
    };
    assert_eq!(comps('墾'), ["豸", "艮", "土"]);
    assert_eq!(comps('待'), ["彳", "寺"]);
    // 堇: a literal component of 饉 etc. with no KANJIDIC entry or drawing of its own.
    assert!(comps('饉').contains(&"堇".to_string()));
    let kin = jpdbalt::kanji::card(&conn, '堇', None).unwrap().unwrap();
    let kin_hosts: Vec<_> = kin.component_of.as_ref().unwrap().iter().map(|h| h.ch.as_str()).collect();
    assert_eq!(kin_hosts, ["謹", "槿", "瑾", "覲", "饉"]);
    assert!(kin.kanjidic.is_none() && kin.keyword.is_none());
    let kj = lj("堇", "kanji", None, None, None).unwrap();
    assert_eq!(kj["used_in_kanji"].as_array().unwrap().len(), 5);
    assert_eq!(jpdbalt::kanji::card(&conn, '吅', None).unwrap(), None, "kvg:original alias only");
    assert_eq!(hosts.iter().filter(|h| h.freq.is_some()).count(), 51);
    let key: Vec<_> = hosts.iter().map(|h| (h.freq.is_none(), h.freq, h.ch.clone())).collect();
    assert!(key.windows(2).all(|w| w[0] < w[1]), "rank order, unranked last");

    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", jpdbalt::meaning::MATCH_SQL)).unwrap();
    let plan: Vec<String> = stmt.query_map(["\"wait\""], |r| r.get(3)).unwrap().map(Result::unwrap).collect();
    eprintln!("{plan:?}");
    assert!(plan.iter().any(|p| p.contains("VIRTUAL TABLE INDEX")), "{plan:?}");
    assert!(plan.iter().any(|p| p.contains("SEARCH g USING INTEGER PRIMARY KEY")), "{plan:?}");
    drop(stmt);
    let lookup_params = rusqlite::params!["小学校", "しょうがっこう"];
    for (sql, params) in [(jpdbalt::LOOKUP_SQL, lookup_params), (jpdbalt::SENSE_SQL, rusqlite::params![1])] {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let plan: Vec<String> = stmt
            .query_map(params, |r| r.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        eprintln!("{plan:?}");
        assert!(plan.iter().all(|p| !p.starts_with("SCAN")), "full scan in {plan:?}");
        if sql == jpdbalt::LOOKUP_SQL {
            assert!(plan.iter().any(|p| p.contains("form_key (spelling=?)")), "{plan:?}");
            assert!(plan.iter().any(|p| p.contains("form_reading (reading=?)")), "{plan:?}");
        }
    }
    drop(conn);
    std::fs::remove_dir_all(&scratch).unwrap();
}
