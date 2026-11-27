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

    // いる: JPDB has only reading-less, duplicated ranks for this key, so none is attached.
    let e = jpdbalt::lookup(&conn, "いる", Some("いる")).unwrap();
    let literal: Vec<_> = e.iter().filter(|x| x.spelling == "いる").collect();
    assert!(!literal.is_empty() && literal.iter().all(|x| x.jpdb_rank.is_none()), "{e:?}");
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
    // --reading filters both branches exactly.
    let e = jpdbalt::lookup(&conn, "いる", Some("おる")).unwrap();
    assert!(e.is_empty(), "{e:?}");
    let e = jpdbalt::lookup(&conn, "居る", Some("おる")).unwrap();
    assert!(!e.is_empty() && e.iter().all(|x| x.reading == "おる"));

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
