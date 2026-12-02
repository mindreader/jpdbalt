//! Optional personal kanji keyword store: a separate SQLite file of exact-glyph labels
//! that override the KANJIDIC-derived keyword in API responses.
//!
//! Format v1: rollback-journal SQLite with `application_id` [`APPLICATION_ID`],
//! `user_version` 1 and exactly the [`SCHEMA`] table. `jpdbalt keywords` is the only
//! regular writer. It edits an existing store in place inside a transaction, and
//! otherwise (first `set`, `seed`, `backup`) builds a validated sibling scratch file
//! and publishes it with a no-replace hard link. The server only reads, per response.

use crate::kanji::is_han;
use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// "JPKW".
pub const APPLICATION_ID: i32 = 0x4A50_4B57;
pub const USER_VERSION: i32 = 1;
pub const SCHEMA: &str = "CREATE TABLE keyword (glyph TEXT PRIMARY KEY NOT NULL, label TEXT NOT NULL)";
pub const DEFAULT_NAME: &str = "keywords.sqlite";
pub const MAX_LABEL_CHARS: usize = 100;
/// Largest accepted seed file.
pub const MAX_SEED_BYTES: u64 = 4 << 20;
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];
const READ_BUSY: Duration = Duration::from_millis(250);
const WRITE_BUSY: Duration = Duration::from_secs(2);

/// A single scalar that is Han or a CJK/Kangxi radical (assigned code points only).
pub fn validate_glyph(s: &str) -> Result<char> {
    let mut it = s.chars();
    let (Some(c), None) = (it.next(), it.next()) else { bail!("a glyph must be exactly one character") };
    let radical = matches!(c, '\u{2E80}'..='\u{2E99}' | '\u{2E9B}'..='\u{2EF3}' | '\u{2F00}'..='\u{2FD5}');
    ensure!(is_han(c) || radical, "U+{:04X} is not a kanji or radical", c as u32);
    Ok(c)
}

fn bad_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Trimmed label: non-empty, at most [`MAX_LABEL_CHARS`], no control or bidi
/// characters, not a placeholder (`missing`, `null`, only `?`).
pub fn validate_label(s: &str) -> Result<String> {
    let t = s.trim();
    ensure!(!t.is_empty(), "the label is blank");
    ensure!(t.chars().count() <= MAX_LABEL_CHARS, "the label is longer than {MAX_LABEL_CHARS} characters");
    ensure!(!t.chars().any(bad_char), "the label contains control or bidi characters");
    let lower = t.to_lowercase();
    ensure!(lower != "missing" && lower != "null" && !t.chars().all(|c| c == '?'), "the label is a placeholder");
    Ok(t.to_string())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Whether a store exists at `path`: `false` if absent; an error for a symlink or
/// anything other than a regular file (never followed).
pub fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
        Ok(md) if md.file_type().is_file() => Ok(true),
        Ok(_) => bail!("{} is not a regular file (symlinks are refused)", path.display()),
    }
}

/// Validates format v1 on an open connection.
fn check(conn: &Connection, path: &Path) -> Result<()> {
    let bad = |what: &str| anyhow!("{} is not a jpdbalt keyword store ({what})", path.display());
    let app: i32 = conn.query_row("PRAGMA application_id", [], |r| r.get(0)).map_err(|_| bad("unreadable"))?;
    ensure!(app == APPLICATION_ID, bad("application_id"));
    let ver: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(ver == USER_VERSION, "{}: unsupported keyword store version {ver}", path.display());
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    ensure!(!mode.eq_ignore_ascii_case("wal"), bad("WAL mode; v1 uses a rollback journal"));
    let objects: Vec<(String, String, Option<String>)> = conn
        .prepare("SELECT type, name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(objects == [("table".into(), "keyword".into(), Some(SCHEMA.into()))], bad("schema"));
    Ok(())
}

fn harden(conn: &Connection, busy: Duration) -> Result<()> {
    conn.busy_timeout(busy)?;
    conn.execute_batch("PRAGMA trusted_schema = OFF;")?;
    Ok(())
}

/// Read-only connection to an existing store, validated. `None` if absent.
pub fn open_readonly(path: &Path) -> Result<Option<Connection>> {
    if !present(path)? {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", path.display()))?;
    harden(&conn, READ_BUSY)?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    check(&conn, path)?;
    Ok(Some(conn))
}

/// Read-write connection to an existing store (never created here), validated.
fn open_existing_rw(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", path.display()))?;
    harden(&conn, WRITE_BUSY)?;
    check(&conn, path)?;
    Ok(conn)
}

/// Labels for `glyphs` in one read transaction; every stored row read is re-validated.
pub fn labels(conn: &Connection, glyphs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if glyphs.is_empty() {
        return Ok(out);
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare("SELECT glyph, label FROM keyword WHERE glyph IN (SELECT value FROM json_each(?1))")?;
        let mut rows = stmt.query([serde_json::to_string(glyphs)?])?;
        while let Some(r) = rows.next()? {
            let (g, l): (String, String) = (r.get(0)?, r.get(1)?);
            validate_glyph(&g).context("invalid glyph in keyword store")?;
            ensure!(validate_label(&l)? == l, "invalid label in keyword store");
            out.insert(g, l);
        }
    }
    tx.commit()?;
    Ok(out)
}

pub fn get(path: &Path, glyph: &str) -> Result<Option<String>> {
    validate_glyph(glyph)?;
    let Some(conn) = open_readonly(path)? else { return Ok(None) };
    Ok(labels(&conn, &[glyph.to_string()])?.remove(glyph))
}

/// Sets one label. An existing store is edited in a transaction; a missing one is
/// created by no-replace publication (a concurrent creator makes this fail: rerun).
pub fn set(path: &Path, glyph: &str, label: &str) -> Result<()> {
    validate_glyph(glyph)?;
    let label = validate_label(label)?;
    if !present(path)? {
        let rows = BTreeMap::from([(glyph.to_string(), label)]);
        return publish_new(path, |conn| insert_all(conn, &rows));
    }
    let mut conn = open_existing_rw(path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO keyword (glyph, label) VALUES (?1, ?2) ON CONFLICT(glyph) DO UPDATE SET label = excluded.label",
        params![glyph, label],
    )?;
    tx.commit()?;
    Ok(())
}

/// Deletes only `glyph`'s label. Returns whether one was removed. Never creates or
/// clears a store.
pub fn reset(path: &Path, glyph: &str) -> Result<bool> {
    validate_glyph(glyph)?;
    ensure!(present(path)?, "no keyword store at {}", path.display());
    let mut conn = open_existing_rw(path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let n = tx.execute("DELETE FROM keyword WHERE glyph = ?1", [glyph])?;
    tx.commit()?;
    Ok(n > 0)
}

/// Parses a two-column UTF-8 TSV (`glyph<TAB>label`, blank lines skipped, optional
/// CRLF). Duplicates must agree; errors cite line numbers, never contents.
pub fn parse_seed(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out: BTreeMap<String, (String, usize)> = BTreeMap::new();
    let mut errors = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        let n = i + 1;
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 2 {
            errors.push(format!("line {n}: expected 2 tab-separated columns, got {}", cols.len()));
            continue;
        }
        let glyph = match validate_glyph(cols[0]) {
            Ok(_) => cols[0].to_string(),
            Err(e) => {
                errors.push(format!("line {n}: {e}"));
                continue;
            }
        };
        let label = match validate_label(cols[1]) {
            Ok(l) => l,
            Err(e) => {
                errors.push(format!("line {n}: {e}"));
                continue;
            }
        };
        match out.get(&glyph) {
            Some((old, _)) if *old == label => {}
            Some((_, first)) => errors.push(format!("line {n}: conflicts with line {first} for the same glyph")),
            None => {
                out.insert(glyph, (label, n));
            }
        }
    }
    ensure!(errors.is_empty(), "seed rejected, nothing written:\n{}", errors.join("\n"));
    ensure!(!out.is_empty(), "seed rejected: no rows");
    Ok(out.into_iter().map(|(g, (l, _))| (g, l)).collect())
}

/// Creates a new store at `path` from a seed TSV file. Refuses an existing store.
pub fn seed(path: &Path, tsv: &Path) -> Result<usize> {
    let md = fs::metadata(tsv).with_context(|| format!("reading {}", tsv.display()))?;
    ensure!(md.len() <= MAX_SEED_BYTES, "{} is larger than {MAX_SEED_BYTES} bytes", tsv.display());
    let bytes = fs::read(tsv).with_context(|| format!("reading {}", tsv.display()))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| anyhow!("{} is not UTF-8", tsv.display()))?;
    let rows = parse_seed(text.strip_prefix('\u{feff}').unwrap_or(text))?;
    publish_new(path, |conn| insert_all(conn, &rows))?;
    Ok(rows.len())
}

/// Consistent copy of the store at `path` to the new file `dest` (never replaced).
pub fn backup(path: &Path, dest: &Path) -> Result<usize> {
    let src = open_readonly(path)?.ok_or_else(|| anyhow!("no keyword store at {}", path.display()))?;
    let rows: BTreeMap<String, String> = {
        let tx = src.unchecked_transaction()?;
        let all = tx
            .prepare("SELECT glyph, label FROM keyword")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        tx.commit()?;
        all
    };
    for (g, l) in &rows {
        validate_glyph(g).context("invalid glyph in keyword store")?;
        ensure!(validate_label(l)? == *l, "invalid label in keyword store");
    }
    publish_new(dest, |conn| insert_all(conn, &rows))?;
    Ok(rows.len())
}

fn insert_all(conn: &Connection, rows: &BTreeMap<String, String>) -> Result<()> {
    let mut ins = conn.prepare("INSERT INTO keyword (glyph, label) VALUES (?1, ?2)")?;
    for (g, l) in rows {
        ins.execute(params![g, l])?;
    }
    Ok(())
}

/// Removes this attempt's scratch file and its journal unless disarmed.
struct Scratch(Option<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(sidecar(&p, "-journal"));
            let _ = fs::remove_file(p);
        }
    }
}

/// Builds a complete store in a 0600 sibling scratch file, validates and syncs it,
/// then hard-links it to `dest`, which must not exist (not even as a symlink or empty
/// file) and must have no `-journal`/`-wal`/`-shm` sidecar.
fn publish_new(dest: &Path, fill: impl FnOnce(&Connection) -> Result<()>) -> Result<()> {
    let refuse = |p: &Path| -> Result<()> {
        match fs::symlink_metadata(p) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Ok(_) => bail!("{} already exists; refusing to replace it", p.display()),
            Err(e) => Err(e).with_context(|| format!("checking {}", p.display())),
        }
    };
    refuse(dest)?;
    for s in SIDECARS {
        refuse(&sidecar(dest, s)).context("a stale SQLite sidecar must be inspected and removed by hand first")?;
    }
    let dir = match dest.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = dest.file_name().ok_or_else(|| anyhow!("{} has no file name", dest.display()))?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(".{}.jpdbalt-new-{}-{nanos}", name.to_string_lossy(), std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let scratch = Scratch(Some(tmp.clone()));
    {
        let mut conn = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        harden(&conn, WRITE_BUSY)?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE; PRAGMA application_id = {APPLICATION_ID}; PRAGMA user_version = {USER_VERSION};"
        ))?;
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA)?;
        fill(&tx)?;
        tx.commit()?;
        check(&conn, &tmp)?;
        let ok: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(ok == "ok", "integrity_check: {ok}");
        conn.close().map_err(|(_, e)| e)?;
    }
    ensure!(!sidecar(&tmp, "-journal").exists(), "scratch journal left behind");
    File::open(&tmp)?.sync_all()?;
    fs::hard_link(&tmp, dest).with_context(|| {
        format!("publishing {} (it appeared meanwhile; nothing was replaced, rerun the command)", dest.display())
    })?;
    drop(scratch);
    File::open(&dir)?.sync_all().with_context(|| format!("syncing {}", dir.display()))?;
    Ok(())
}

/// Distinct Han glyphs of `spelling`, in order (the entry `kanji_keywords` domain).
fn han_glyphs(spelling: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in spelling.chars().filter(|&c| is_han(c)) {
        let g = c.to_string();
        if !out.contains(&g) {
            out.push(g);
        }
    }
    out
}

/// Applies stored labels to an API result in place: kanji `keyword` and component
/// `meaning`, entry `kanji_keywords`. Unset glyphs keep their KANJIDIC values; other
/// fields are untouched. Reads the store once, only if a result has such fields.
pub fn apply(store: &Path, v: &mut Value) -> Result<()> {
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
    let glyphs: Vec<String> = match kind.as_str() {
        "kanji" => {
            let mut g: Vec<String> = v.get("character").and_then(Value::as_str).map(str::to_string).into_iter().collect();
            for c in v.get("components").and_then(Value::as_array).into_iter().flatten() {
                if let Some(e) = c.get("element").and_then(Value::as_str) {
                    if !g.iter().any(|x| x == e) {
                        g.push(e.to_string());
                    }
                }
            }
            g
        }
        "entry" => han_glyphs(v.pointer("/id/spelling").and_then(Value::as_str).unwrap_or("")),
        _ => return Ok(()),
    };
    let Some(conn) = open_readonly(store)? else { return Ok(()) };
    let labels = labels(&conn, &glyphs)?;
    drop(conn);
    if labels.is_empty() {
        return Ok(());
    }
    if kind == "kanji" {
        if let Some(l) = v.get("character").and_then(Value::as_str).and_then(|c| labels.get(c)) {
            v["keyword"] = Value::String(l.clone());
        }
        if let Some(cs) = v.get_mut("components").and_then(Value::as_array_mut) {
            for c in cs {
                if let Some(l) = c.get("element").and_then(Value::as_str).and_then(|e| labels.get(e)) {
                    c["meaning"] = Value::String(l.clone());
                }
            }
        }
    } else if let Some(map) = v.get_mut("kanji_keywords").and_then(Value::as_object_mut) {
        for (g, l) in labels {
            map.insert(g, Value::String(l));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jpdbalt-kw-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn glyph_and_label_validation() {
        for ok in ["小", "𠀋", "⺌", "⼝"] {
            assert!(validate_glyph(ok).is_ok(), "{ok}");
        }
        for bad in ["", "小学", "a", "さ", "々", "\u{2E9A}", "\u{2FD6}", "小\u{301}"] {
            assert!(validate_glyph(bad).is_err(), "{bad:?}");
        }
        assert_eq!(validate_label("  little  ").unwrap(), "little");
        for bad in ["", "   ", "MISSING", "null", "???", "?", "a\u{1b}[31m", "a\nb", "a\u{202e}b", &"x".repeat(101)] {
            assert!(validate_label(bad).is_err(), "{bad:?}");
        }
        assert!(validate_label("what?").is_ok() && validate_label("Null set").is_ok());
    }

    #[test]
    fn set_get_reset_roundtrip_and_permissions() {
        let d = scratch("rt");
        let db = d.join(DEFAULT_NAME);
        assert_eq!(get(&db, "小").unwrap(), None, "absent store reads as unset");
        assert!(reset(&db, "小").is_err() && !db.exists(), "reset never creates");
        set(&db, "小", " small ").unwrap();
        assert_eq!(fs::metadata(&db).unwrap().permissions().mode() & 0o777, 0o600);
        set(&db, "少", "few").unwrap();
        set(&db, "小", "tiny").unwrap();
        assert_eq!(get(&db, "小").unwrap().as_deref(), Some("tiny"));
        assert!(reset(&db, "小").unwrap());
        assert!(!reset(&db, "小").unwrap());
        assert_eq!(get(&db, "少").unwrap().as_deref(), Some("few"), "reset removes only its glyph");
        assert!(set(&db, "小", "missing").is_err() && set(&db, "ab", "x").is_err());
        let c = Connection::open(&db).unwrap();
        let (app, ver): (i32, i32) =
            c.query_row("SELECT * FROM pragma_application_id, pragma_user_version", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((app, ver), (APPLICATION_ID, USER_VERSION));
        drop(c);
        assert_eq!(names(&d), [DEFAULT_NAME]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn publication_never_replaces_or_adopts() {
        let d = scratch("noclobber");
        let db = d.join(DEFAULT_NAME);
        // Stale sidecars block first creation and are left as they are.
        for s in SIDECARS {
            let side = sidecar(&db, s);
            fs::write(&side, b"stale").unwrap();
            let err = set(&db, "小", "small").unwrap_err();
            assert!(format!("{err:#}").contains("sidecar"), "{err:#}");
            assert_eq!(fs::read(&side).unwrap(), b"stale");
            assert!(!db.exists());
            fs::remove_file(&side).unwrap();
        }
        // An empty file or a symlink at the destination is refused, never replaced.
        fs::write(&db, b"").unwrap();
        assert!(set(&db, "小", "small").is_err() && seed_text(&db, "小\tsmall\n").is_err());
        assert_eq!(fs::read(&db).unwrap(), b"");
        fs::remove_file(&db).unwrap();
        symlink(d.join("elsewhere"), &db).unwrap();
        assert!(set(&db, "小", "small").is_err() && get(&db, "小").is_err());
        assert!(!d.join("elsewhere").exists());
        fs::remove_file(&db).unwrap();
        // Seed refuses an existing store and keeps its edits.
        set(&db, "小", "small").unwrap();
        assert!(seed_text(&db, "小\tother\n").is_err());
        assert_eq!(get(&db, "小").unwrap().as_deref(), Some("small"));
        // A foreign SQLite file is refused for reads and edits, untouched.
        let other = d.join("other.sqlite");
        Connection::open(&other).unwrap().execute_batch("CREATE TABLE keyword (glyph, label)").unwrap();
        let before = fs::read(&other).unwrap();
        assert!(get(&other, "小").is_err() && set(&other, "小", "x").is_err() && reset(&other, "小").is_err());
        assert_eq!(fs::read(&other).unwrap(), before);
        // Lost creation race: the destination appears after the checks; the link fails
        // and the newcomer is kept.
        let raced = d.join("raced.sqlite");
        let err = publish_new(&raced, |_| {
            fs::write(&raced, b"winner").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("rerun"), "{err:#}");
        assert_eq!(fs::read(&raced).unwrap(), b"winner");
        let mut entries = names(&d);
        entries.retain(|n| n.contains("jpdbalt-new"));
        assert!(entries.is_empty(), "no scratch left: {entries:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    fn seed_text(db: &Path, text: &str) -> Result<usize> {
        let tsv = db.with_extension("seed.tsv");
        fs::write(&tsv, text).unwrap();
        let r = seed(db, &tsv);
        fs::remove_file(&tsv).unwrap();
        r
    }

    #[test]
    fn seed_validates_dedups_and_rejects_conflicts() {
        let d = scratch("seed");
        let db = d.join(DEFAULT_NAME);
        let err = seed_text(&db, "小\tsmall\n少\tfew\n小\tother\n").unwrap_err();
        assert!(format!("{err:#}").contains("line 3: conflicts with line 1"), "{err:#}");
        let err = seed_text(&db, "小\tsmall\nab\tx\n少\t???\n人\n").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("line 2") && msg.contains("line 3") && msg.contains("line 4"), "{msg}");
        assert!(!msg.contains("small"), "errors do not echo contents");
        assert!(!db.exists());
        assert_eq!(seed_text(&db, "\u{feff}小\tsmall\r\n\n少\tfew\n小\t small\n").unwrap(), 2);
        assert_eq!(get(&db, "小").unwrap().as_deref(), Some("small"));
        let bak = d.join("backup.sqlite");
        assert_eq!(backup(&db, &bak).unwrap(), 2);
        assert_eq!(get(&bak, "少").unwrap().as_deref(), Some("few"));
        assert!(backup(&db, &bak).is_err(), "backup never replaces");
        assert_eq!(names(&d), ["backup.sqlite", DEFAULT_NAME]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn apply_overrides_exact_glyphs_only() {
        let d = scratch("apply");
        let db = d.join(DEFAULT_NAME);
        let card = json!({"kind": "kanji", "character": "時", "keyword": "time", "meanings": ["time", "hour"],
            "components": [{"element": "日", "meaning": "day"}, {"element": "寺", "meaning": "Buddhist temple"}],
            "used_in_kanji": [{"character": "蒔", "meaning": "sow"}]});
        let entry = json!({"kind": "entry", "id": {"seq": 1, "spelling": "時々", "reading": "ときどき"},
            "kanji_keywords": {"時": "time"}});
        let mut v = card.clone();
        apply(&db, &mut v).unwrap();
        assert_eq!(v, card, "absent store: KANJIDIC values");
        set(&db, "時", "o'clock").unwrap();
        set(&db, "日", "sun").unwrap();
        set(&db, "蒔", "unused").unwrap();
        let mut v = card.clone();
        apply(&db, &mut v).unwrap();
        assert_eq!(v["keyword"], "o'clock");
        assert_eq!(v["meanings"], json!(["time", "hour"]));
        assert_eq!(v["components"], json!([{"element": "日", "meaning": "sun"}, {"element": "寺", "meaning": "Buddhist temple"}]));
        assert_eq!(v["used_in_kanji"], card["used_in_kanji"], "reverse meanings unchanged");
        let mut e = entry.clone();
        apply(&db, &mut e).unwrap();
        assert_eq!(e["kanji_keywords"], json!({"時": "o'clock"}));
        // A glyph with no KANJIDIC keyword gains its own label; others are untouched.
        set(&db, "尖", "pointed").unwrap();
        let mut e = json!({"kind": "entry", "id": {"seq": 2, "spelling": "尖小", "reading": "x"}, "kanji_keywords": {"小": "little"}});
        apply(&db, &mut e).unwrap();
        assert_eq!(e["kanji_keywords"], json!({"小": "little", "尖": "pointed"}));
        // An invalid store fails closed.
        let bad = d.join("bad.sqlite");
        fs::write(&bad, b"not sqlite").unwrap();
        assert!(apply(&bad, &mut card.clone()).is_err());
        let mut shortlist = json!({"kind": "shortlist"});
        assert!(apply(&bad, &mut shortlist).is_ok(), "no keyword fields, store not read");
        fs::remove_dir_all(&d).unwrap();
    }
}
