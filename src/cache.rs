//! Service-owned lexicon cache for `jpdbalt-server` (docs/http-design.md).
//!
//! The cache directory holds only `lexicon.sqlite`, the lock file and this process's
//! uniquely named staging directories. An existing `lexicon.sqlite` is touched only if
//! it carries [`OWNER_VALUE`] under [`OWNER_KEY`]; anything else is refused, never
//! adopted or replaced.
//!
//! Guarantees: every failure before the rename leaves the destination and all
//! unrelated files untouched and removes only this attempt's staging paths. If the
//! rename succeeds but syncing the cache directory fails, `open` still fails, with an
//! error saying the new DB *was published* but may not survive a crash; the old DB is
//! gone at that point.

use crate::kanji::{KANJIDIC_ZIP, KANJIVG_GZ};
use crate::{FURIGANA_ZIP, JMDICT_ZIP, JPDB_KANA_ZIP, JPDB_ZIP, SCHEMA_VERSION};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DB_NAME: &str = "lexicon.sqlite";
pub const LOCK_NAME: &str = "lexicon.lock";
const STAGING_PREFIX: &str = ".lexicon-staging-";
pub const OWNER_KEY: &str = "jpdbalt_server.owner";
pub const OWNER_VALUE: &str = "jpdbalt-server cache";
pub const FINGERPRINT_KEY: &str = "jpdbalt_server.fingerprint";
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

/// Importer inputs in fingerprint order, with the `meta` key the importer records
/// each archive's SHA-256 under.
pub const SOURCES: [(&str, &str); 6] = [
    (JMDICT_ZIP, "jmdict.sha256"),
    (JPDB_ZIP, "jpdb.sha256"),
    (JPDB_KANA_ZIP, "jpdb_kana.sha256"),
    (FURIGANA_ZIP, "furigana.sha256"),
    (KANJIDIC_ZIP, "kanjidic.sha256"),
    (KANJIVG_GZ, "kanjivg.sha256"),
];

pub struct Cache {
    /// Read-only serving connection. Declared before the lock so it closes first.
    pub conn: Connection,
    /// True if an existing owned DB was reused without rebuilding.
    pub reused: bool,
    pub fingerprint: String,
    pub path: PathBuf,
    _lock: File,
}

/// Opens (reusing or rebuilding) the cache DB in `cache_dir` for the archives in
/// `sources`, holding the cache lock for the lifetime of the returned [`Cache`].
pub fn open(sources: &Path, cache_dir: &Path) -> Result<Cache> {
    let src_real = fs::canonicalize(sources).with_context(|| format!("resolving sources {}", sources.display()))?;
    let cache_real =
        fs::canonicalize(cache_dir).with_context(|| format!("resolving cache dir {}", cache_dir.display()))?;
    ensure!(cache_real.is_dir(), "cache dir {} is not a directory", cache_real.display());
    ensure!(
        src_real != cache_real,
        "cache dir {} is the source directory; use a dedicated cache directory",
        cache_real.display()
    );
    let lock = lock(&cache_real.join(LOCK_NAME))?;
    let dest = cache_real.join(DB_NAME);
    refuse_sidecars(&dest)?;

    let digests = source_digests(&src_real)?;
    let fingerprint = fingerprint(&digests, &exe_digest()?);

    let before = match fs::symlink_metadata(&dest) {
        Ok(md) => {
            ensure!(!md.file_type().is_symlink(), "{} is a symlink; refusing to use or replace it", dest.display());
            ensure!(md.is_file(), "{} is not a regular file; refusing to use or replace it", dest.display());
            match inspect(&dest, &fingerprint)? {
                Owned::Current => {
                    let conn = open_serving(&dest, &fingerprint)?;
                    return Ok(Cache { conn, reused: true, fingerprint, path: dest, _lock: lock });
                }
                Owned::Stale => Some((md.dev(), md.ino())),
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", dest.display())),
    };

    let staging = Staging::create(&cache_real)?;
    let staged = staging.dir.join(DB_NAME);
    crate::import(&src_real, &staged).context("building cache candidate")?;
    finish_candidate(&staged, &digests, &fingerprint)?;
    File::open(&staged)
        .and_then(|f| f.sync_all())
        .with_context(|| format!("syncing {}", staged.display()))?;

    // The lock keeps other servers out, but recheck that nothing replaced or joined
    // the destination since inspection before renaming over it.
    refuse_sidecars(&dest)?;
    let now = match fs::symlink_metadata(&dest) {
        Ok(md) => Some((md.dev(), md.ino())),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("re-inspecting {}", dest.display())),
    };
    ensure!(now == before, "{} changed during rebuild; not replacing it", dest.display());
    fs::rename(&staged, &dest).with_context(|| format!("publishing {}", dest.display()))?;
    drop(staging);
    File::open(&cache_real).and_then(|d| d.sync_all()).with_context(|| {
        format!(
            "published {} but syncing {} failed; the new cache may not survive a crash",
            dest.display(),
            cache_real.display()
        )
    })?;
    let conn = open_serving(&dest, &fingerprint)?;
    Ok(Cache { conn, reused: false, fingerprint, path: dest, _lock: lock })
}

fn lock(path: &Path) -> Result<File> {
    if let Ok(md) = fs::symlink_metadata(path) {
        ensure!(md.is_file(), "lock {} is not a regular file", path.display());
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening lock {}", path.display()))?;
    let (md, fmd) = (fs::symlink_metadata(path)?, f.metadata()?);
    ensure!(
        md.is_file() && (md.dev(), md.ino()) == (fmd.dev(), fmd.ino()),
        "lock {} changed while opening",
        path.display()
    );
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(TryLockError::WouldBlock) => bail!("cache {} is locked by another process", path.display()),
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

fn refuse_sidecars(dest: &Path) -> Result<()> {
    for suffix in SIDECARS {
        let mut name = dest.as_os_str().to_owned();
        name.push(suffix);
        let p = PathBuf::from(name);
        match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(_) => bail!("{} exists; refusing to touch the cache (remove it after checking)", p.display()),
            Err(e) => return Err(e).with_context(|| format!("checking {}", p.display())),
        }
    }
    Ok(())
}

fn source_digests(sources: &Path) -> Result<Vec<(&'static str, &'static str, String)>> {
    SOURCES
        .iter()
        .map(|&(name, key)| {
            let p = sources.join(name);
            let bytes = fs::read(&p).with_context(|| format!("reading source {}", p.display()))?;
            Ok((name, key, format!("{:x}", Sha256::digest(&bytes))))
        })
        .collect()
}

/// The running executable stands in for importer identity: any rebuilt binary
/// invalidates the cache, which is conservative but never stale.
fn exe_digest() -> Result<String> {
    let bytes = match fs::read("/proc/self/exe") {
        Ok(b) => b,
        Err(_) => {
            let exe = std::env::current_exe().context("locating current executable")?;
            fs::read(&exe).with_context(|| format!("reading {}", exe.display()))?
        }
    };
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

fn fingerprint(digests: &[(&str, &str, String)], exe: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("jpdbalt-server cache v1\nschema {SCHEMA_VERSION}\nexe {exe}\n"));
    for (name, _, sha) in digests {
        h.update(format!("source {name} {sha}\n"));
    }
    format!("{:x}", h.finalize())
}

enum Owned {
    Current,
    Stale,
}

fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()
}

fn open_ro(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
}

/// Errors (refuse) unless `dest` carries our ownership marker. Once owned, any
/// unsupported schema, fingerprint mismatch or read failure only means "rebuild".
fn inspect(dest: &Path, fingerprint: &str) -> Result<Owned> {
    let refuse = || format!("{} is not a jpdbalt-server cache; refusing to use or replace it", dest.display());
    let conn = open_ro(dest).with_context(refuse)?;
    let owner = meta(&conn, OWNER_KEY).with_context(refuse)?;
    ensure!(owner.as_deref() == Some(OWNER_VALUE), "{} (no ownership marker)", refuse());
    Ok(match current(&conn) {
        Ok(Some(fp)) if fp == fingerprint => Owned::Current,
        _ => Owned::Stale,
    })
}

/// Returns the stored fingerprint if the schema is supported and the DB reads cleanly.
fn current(conn: &Connection) -> Result<Option<String>> {
    if meta(conn, "schema_version")?.as_deref() != Some(SCHEMA_VERSION) {
        return Ok(None);
    }
    let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        return Ok(None);
    }
    Ok(meta(conn, FINGERPRINT_KEY)?)
}

fn open_serving(dest: &Path, fingerprint: &str) -> Result<Connection> {
    let conn = crate::open_readonly(dest)?;
    let stored = meta(&conn, FINGERPRINT_KEY)?;
    ensure!(meta(&conn, OWNER_KEY)?.as_deref() == Some(OWNER_VALUE), "{} lost its ownership marker", dest.display());
    ensure!(stored.as_deref() == Some(fingerprint), "{} fingerprint mismatch after open", dest.display());
    Ok(conn)
}

/// Checks the importer recorded the same archive digests we fingerprinted (so a
/// source that changed mid-import is caught), then stamps ownership + fingerprint.
fn finish_candidate(staged: &Path, digests: &[(&str, &str, String)], fingerprint: &str) -> Result<()> {
    let mut conn = Connection::open_with_flags(staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    ensure!(
        meta(&conn, "schema_version")?.as_deref() == Some(SCHEMA_VERSION),
        "candidate has an unexpected schema version"
    );
    for (name, key, sha) in digests {
        let got = meta(&conn, key)?;
        ensure!(
            got.as_deref() == Some(sha.as_str()),
            "{name} changed during import (preflight {sha}, importer recorded {got:?})"
        );
    }
    let tx = conn.transaction()?;
    tx.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![OWNER_KEY, OWNER_VALUE])?;
    tx.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![FINGERPRINT_KEY, fingerprint])?;
    tx.commit()?;
    crate::integrity_check(&conn)?;
    conn.close().map_err(|(_, e)| e)?;
    Ok(())
}

/// A uniquely created staging directory. Drop removes exactly the paths this attempt
/// can create in it, then the (now empty) directory; anything else keeps it in place.
struct Staging {
    dir: PathBuf,
}

impl Staging {
    fn create(cache: &Path) -> Result<Staging> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        loop {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = cache.join(format!("{STAGING_PREFIX}{}-{nanos}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Staging { dir }),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating staging {}", dir.display())),
            }
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let db = self.dir.join(DB_NAME);
        let mut owned = vec![db.clone(), self.dir.join(format!("{DB_NAME}-building-{}", std::process::id()))];
        for s in SIDECARS {
            owned.push(self.dir.join(format!("{DB_NAME}{s}")));
        }
        for p in owned {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const REAL_SOURCES: &str = "/home/toad/working/jpdbalt";

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jpdbalt-cache-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("cache")).unwrap();
        // Fixture guard: tests must never write next to the real archives or DB.
        let real = fs::canonicalize(REAL_SOURCES).ok();
        assert!(real.is_none_or(|r| !fs::canonicalize(&d).unwrap().starts_with(r)));
        d
    }

    /// Fake (non-importable) sources: enough for fingerprinting and refusal paths.
    fn fake_sources(dir: &Path) {
        for (name, _) in SOURCES {
            fs::write(dir.join(name), format!("not an archive: {name}")).unwrap();
        }
    }

    /// Names, inodes and content digests of everything but the (possibly new) lock.
    fn snapshot(dir: &Path) -> Vec<(String, u64, String)> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name() != LOCK_NAME)
            .map(|e| {
                let md = fs::symlink_metadata(e.path()).unwrap();
                let sha = if md.is_file() { format!("{:x}", Sha256::digest(fs::read(e.path()).unwrap())) } else { String::new() };
                (e.file_name().into_string().unwrap(), md.ino(), sha)
            })
            .collect();
        v.sort();
        v
    }

    fn native_db(path: &Path, extra: &[(&str, &str)]) {
        let c = Connection::open(path).unwrap();
        c.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;").unwrap();
        c.execute("INSERT INTO meta VALUES ('schema_version', ?1)", [SCHEMA_VERSION]).unwrap();
        for (k, v) in extra {
            c.execute("INSERT INTO meta VALUES (?1, ?2)", [k, v]).unwrap();
        }
    }

    fn expected_fp(src: &Path) -> String {
        fingerprint(&source_digests(src).unwrap(), &exe_digest().unwrap())
    }

    fn no_staging(cache: &Path) {
        for e in fs::read_dir(cache).unwrap() {
            let n = e.unwrap().file_name().into_string().unwrap();
            assert!(!n.starts_with(STAGING_PREFIX), "leftover staging {n}");
        }
    }

    const LOCKED: &str = "is locked by another process";

    /// `open`, waiting out transient lock contention. A child spawned by a concurrent
    /// test (curl, `true`) shares every open file description from fork until exec
    /// closes CLOEXEC fds, so a lock this process just released can briefly still be
    /// held. Only that error is retried; every other outcome is returned as is.
    fn open_settled(src: &Path, cache: &Path) -> Result<Cache> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match open(src, cache) {
                Err(e) if format!("{e:#}").contains(LOCKED) && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                r => return r,
            }
        }
    }

    fn err(src: &Path, cache: &Path) -> String {
        match open_settled(src, cache) {
            Ok(c) => panic!("open of {} unexpectedly succeeded (reused: {})", cache.display(), c.reused),
            Err(e) => format!("{e:#}"),
        }
    }

    #[track_caller]
    fn assert_err(src: &Path, cache: &Path, want: &str) {
        let e = err(src, cache);
        assert!(e.contains(want), "expected an error containing {want:?}, got: {e}");
    }

    #[test]
    fn refuses_unowned_native_db_and_garbage() {
        let d = scratch("unowned");
        let (src, cache) = (d.join("src"), d.join("cache"));
        fake_sources(&src);
        let dest = cache.join(DB_NAME);
        // A valid native CLI DB (correct schema, matching fingerprint even) is not ours.
        native_db(&dest, &[(FINGERPRINT_KEY, &expected_fp(&src))]);
        let before = snapshot(&cache);
        assert_err(&src, &cache, "no ownership marker");
        assert_eq!(snapshot(&cache), before);
        fs::remove_file(&dest).unwrap();
        fs::write(&dest, b"not sqlite").unwrap();
        assert_err(&src, &cache, "not a jpdbalt-server cache");
        assert_eq!(fs::read(&dest).unwrap(), b"not sqlite");
        no_staging(&cache);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_symlink_and_nonregular_destination() {
        let d = scratch("symlink");
        let (src, cache) = (d.join("src"), d.join("cache"));
        fake_sources(&src);
        let target = d.join("elsewhere.sqlite");
        native_db(&target, &[(OWNER_KEY, OWNER_VALUE)]);
        symlink(&target, cache.join(DB_NAME)).unwrap();
        assert_err(&src, &cache, "symlink");
        assert!(fs::symlink_metadata(cache.join(DB_NAME)).unwrap().file_type().is_symlink());
        fs::remove_file(cache.join(DB_NAME)).unwrap();
        fs::create_dir(cache.join(DB_NAME)).unwrap();
        assert_err(&src, &cache, "not a regular file");
        no_staging(&cache);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_sidecars_preserving_db_and_cache() {
        let d = scratch("sidecar");
        let (src, cache) = (d.join("src"), d.join("cache"));
        fake_sources(&src);
        native_db(&cache.join(DB_NAME), &[(OWNER_KEY, OWNER_VALUE), (FINGERPRINT_KEY, &expected_fp(&src))]);
        fs::write(cache.join("unrelated-marker"), b"keep").unwrap();
        for s in SIDECARS {
            let side = cache.join(format!("{DB_NAME}{s}"));
            fs::write(&side, b"sidecar").unwrap();
            let before = snapshot(&cache);
            assert_err(&src, &cache, "refusing to touch");
            assert_eq!(snapshot(&cache), before, "{s}");
            fs::remove_file(&side).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_cache_equal_to_sources() {
        let d = scratch("samedir");
        let src = d.join("src");
        fake_sources(&src);
        symlink(&src, d.join("alias")).unwrap();
        assert_err(&src, &d.join("alias"), "is the source directory");
        assert_err(&src, &src, "is the source directory");
        assert!(!src.join(LOCK_NAME).exists() && !src.join(DB_NAME).exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reuses_owned_current_db_and_holds_lock() {
        let d = scratch("reuse");
        let (src, cache) = (d.join("src"), d.join("cache"));
        fake_sources(&src);
        let dest = cache.join(DB_NAME);
        native_db(&dest, &[(OWNER_KEY, OWNER_VALUE), (FINGERPRINT_KEY, &expected_fp(&src))]);
        let (ino, bytes) = (fs::metadata(&dest).unwrap().ino(), fs::read(&dest).unwrap());
        let c = open_settled(&src, &cache).unwrap();
        assert!(c.reused);
        assert!(c.conn.execute("DELETE FROM meta", []).is_err(), "serving connection must be read-only");
        let e = format!("{:#}", open(&src, &cache).err().expect("a second open must fail while the first Cache lives"));
        assert!(e.contains(LOCKED), "expected the lock error, got: {e}");
        drop(c);
        let c = open_settled(&src, &cache).unwrap();
        assert!(c.reused);
        drop(c);
        assert_eq!(fs::metadata(&dest).unwrap().ino(), ino);
        assert_eq!(fs::read(&dest).unwrap(), bytes);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Regression for the flaky refusal tests: the lock stays held while any copy of
    /// its open file description lives, as one does in a child mid-spawn. A plain
    /// reopen then reports the lock; `open_settled` waits for the holder to go away.
    #[test]
    fn lock_outlives_cache_while_description_is_shared() {
        let d = scratch("shared-lock");
        let (src, cache) = (d.join("src"), d.join("cache"));
        fake_sources(&src);
        native_db(&cache.join(DB_NAME), &[(OWNER_KEY, OWNER_VALUE), (FINGERPRINT_KEY, &expected_fp(&src))]);
        let c = open_settled(&src, &cache).unwrap();
        let inherited = c._lock.try_clone().unwrap();
        drop(c);
        let e = format!("{:#}", open(&src, &cache).err().expect("lock must survive via the shared description"));
        assert!(e.contains(LOCKED), "expected the lock error, got: {e}");
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(inherited);
        });
        let c = open_settled(&src, &cache).unwrap();
        assert!(c.reused);
        holder.join().unwrap();
        drop(c);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn failed_rebuild_keeps_stale_owned_db() {
        let d = scratch("stale");
        let (src, cache) = (d.join("src"), d.join("cache"));
        fake_sources(&src);
        native_db(&cache.join(DB_NAME), &[(OWNER_KEY, OWNER_VALUE), (FINGERPRINT_KEY, "old")]);
        fs::write(cache.join("unrelated-marker"), b"keep").unwrap();
        let before = snapshot(&cache);
        assert_err(&src, &cache, "building cache candidate");
        assert_eq!(snapshot(&cache), before);
        // Missing sources fail before any staging is created.
        fs::remove_file(src.join(KANJIVG_GZ)).unwrap();
        assert_err(&src, &cache, "reading source");
        assert_eq!(snapshot(&cache), before);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Full import against symlinks to the real archives (read only). Skips if absent.
    #[test]
    fn real_archives_build_reuse_invalidate_and_fail() {
        if !Path::new(REAL_SOURCES).join(JMDICT_ZIP).exists() {
            eprintln!("skipping: archives not found in {REAL_SOURCES}");
            return;
        }
        let d = scratch("real");
        let (src, cache) = (d.join("src"), d.join("cache"));
        for (name, _) in SOURCES {
            symlink(Path::new(REAL_SOURCES).join(name), src.join(name)).unwrap();
        }
        fs::write(cache.join("unrelated-marker"), b"keep").unwrap();
        let dest = cache.join(DB_NAME);

        let c = open_settled(&src, &cache).unwrap();
        assert!(!c.reused);
        assert_eq!(crate::lookup(&c.conn, "小学校", Some("しょうがっこう")).unwrap()[0].seq, 1347870);
        drop(c);
        let ino = fs::metadata(&dest).unwrap().ino();

        let c = open_settled(&src, &cache).unwrap();
        assert!(c.reused, "no-op restart must reuse");
        drop(c);
        assert_eq!(fs::metadata(&dest).unwrap().ino(), ino);

        // Same KanjiVG content, different gzip bytes: a valid change that must rebuild.
        let xml = {
            use std::io::Read;
            let mut s = Vec::new();
            flate2::read::GzDecoder::new(File::open(src.join(KANJIVG_GZ)).unwrap()).read_to_end(&mut s).unwrap();
            s
        };
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &xml).unwrap();
        fs::remove_file(src.join(KANJIVG_GZ)).unwrap();
        fs::write(src.join(KANJIVG_GZ), gz.finish().unwrap()).unwrap();
        let c = open_settled(&src, &cache).unwrap();
        assert!(!c.reused, "changed source must invalidate");
        let fp = c.fingerprint.clone();
        drop(c);
        let ino2 = fs::metadata(&dest).unwrap().ino();
        assert_ne!(ino2, ino);
        no_staging(&cache);

        // Invalid bytes: rebuild fails, prior DB and unrelated marker stay put.
        let good = fs::read(&dest).unwrap();
        fs::write(src.join(KANJIVG_GZ), b"corrupt").unwrap();
        assert_err(&src, &cache, "building cache candidate");
        assert_eq!(fs::metadata(&dest).unwrap().ino(), ino2);
        assert_eq!(fs::read(&dest).unwrap(), good);
        assert_eq!(fs::read(cache.join("unrelated-marker")).unwrap(), b"keep");
        no_staging(&cache);
        let conn = open_ro(&dest).unwrap();
        assert_eq!(meta(&conn, FINGERPRINT_KEY).unwrap().as_deref(), Some(fp.as_str()));
        drop(conn);
        fs::remove_dir_all(&d).unwrap();
    }
}
