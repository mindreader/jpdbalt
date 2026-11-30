//! `jpdbalt sources fetch`: downloads the six importer archives from pinned upstream
//! URLs. This is the only networked code path; import, lookup and the server never fetch.
//!
//! Existing files are hash-checked and never replaced. Downloads go to a tool-owned,
//! uniquely named staging file in the destination directory, are hash-checked, then
//! published with a hard link, which fails rather than clobbering a file that
//! appeared meanwhile.

use crate::kanji::{KANJIDIC_ZIP, KANJIVG_GZ};
use crate::{FURIGANA_ZIP, JMDICT_ZIP, JPDB_KANA_ZIP, JPDB_ZIP};
use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Pin<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub sha256: &'a str,
}

macro_rules! jpdb_url {
    ($file:literal) => {
        concat!(
            "https://raw.githubusercontent.com/Kuuuube/yomitan-dictionaries/",
            "19abbf3328108a3719958f0f2cde13b494262898/dictionaries/",
            $file
        )
    };
}

/// Same edition and digests as SHA256SUMS and the README source table.
pub const PINNED: [Pin<'static>; 6] = [
    Pin {
        name: JMDICT_ZIP,
        url: "https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/JMdict_english.zip",
        sha256: "0f7f2b0b783ce60e8ed7a206cbd5e91c41d3b51107005f33aa08bfb36e6761a3",
    },
    Pin {
        name: JPDB_ZIP,
        url: jpdb_url!("JPDB_v2.2_Frequency_2024-10-13.zip"),
        sha256: "1468be7ebf7b920f63f76747fe0a571add70d788afc6e55b154c678de24fb9e5",
    },
    Pin {
        name: JPDB_KANA_ZIP,
        url: jpdb_url!("JPDB_v2.2_Frequency_Kana_2024-10-13.zip"),
        sha256: "4fa06c784155ea0ea0953740b99d421296c775ee0d035cfe1ff65a40d7d3e685",
    },
    Pin {
        name: FURIGANA_ZIP,
        url: "https://github.com/Doublevil/JmdictFurigana/releases/download/2.3.1%2B2026-11-25/JmdictFurigana.json.zip",
        sha256: "6d35f54965f66c6a27bdea4b75ce1edd0fc4f9f7e6f773403fb297377ea315e8",
    },
    Pin {
        name: KANJIDIC_ZIP,
        url: "https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/KANJIDIC_english.zip",
        sha256: "6aa50500d15a7fd3119c3892d19136b8b7f1425372b3259d7f95a2f62f280448",
    },
    Pin {
        name: KANJIVG_GZ,
        url: "https://github.com/KanjiVG/kanjivg/releases/download/r20260714/kanjivg-20260714.xml.gz",
        sha256: "d4a8e5e11533fe6a5d81a158b2c153964322641d2982c90a919461f3c06dca6b",
    },
];

/// Largest accepted download; the biggest pinned archive is well under this.
const MAX_BYTES: u64 = 256 << 20;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Present,
    Fetched,
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(format!("{:x}", h.finalize()));
        }
        h.update(&buf[..n]);
    }
}

/// curl arguments. `-q` must come first: it stops curl reading any `.curlrc`.
pub fn curl_args(url: &str, out: &Path) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = [
        "-q", "--silent", "--show-error", "--fail", "--location", "--max-redirs", "5",
        "--proto", "=https", "--proto-redir", "=https", "--tlsv1.2",
        "--connect-timeout", "30", "--max-time", "900", "--retry", "2",
    ]
    .iter()
    .map(Into::into)
    .collect();
    a.push("--max-filesize".into());
    a.push(MAX_BYTES.to_string().into());
    a.extend(ca_args());
    a.push("--output".into());
    a.push(out.into());
    a.push(url.into());
    a
}

/// The curl executable: the one pinned at build time (Nix), else `curl` on PATH.
pub fn curl_program() -> &'static str {
    option_env!("JPDBALT_CURL").unwrap_or("curl")
}

/// Nix builds pin a CA bundle; an explicit CURL_CA_BUNDLE/SSL_CERT_FILE still wins.
pub fn ca_args() -> Vec<std::ffi::OsString> {
    match option_env!("JPDBALT_CA_BUNDLE") {
        Some(ca) if std::env::var_os("CURL_CA_BUNDLE").is_none() && std::env::var_os("SSL_CERT_FILE").is_none() => {
            vec!["--cacert".into(), ca.into()]
        }
        _ => Vec::new(),
    }
}

/// Downloads `url` into the existing file `out` with curl over HTTPS.
pub fn curl_download(url: &str, out: &Path) -> Result<()> {
    let curl = curl_program();
    let status = Command::new(curl)
        .args(curl_args(url, out))
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("running {curl} (is curl installed?)"))?;
    ensure!(status.success(), "curl failed ({status}) for {url}");
    Ok(())
}

/// Removes the staging file unless it was disarmed.
struct Staging(Option<PathBuf>);

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn fetch_one(dir: &Path, pin: &Pin, download: &dyn Fn(&str, &Path) -> Result<()>) -> Result<()> {
    let dest = dir.join(pin.name);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(".{}.jpdbalt-fetch-{}-{nanos}", pin.name, std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("creating staging file {}", tmp.display()))?;
    let staging = Staging(Some(tmp.clone()));
    download(pin.url, &tmp).with_context(|| format!("downloading {}", pin.name))?;
    let got = sha256_file(&tmp)?;
    ensure!(
        got == pin.sha256,
        "{} from {} has sha256 {got}, expected {}; nothing was saved. The upstream file may have \
         changed; do not substitute another edition without updating the pins.",
        pin.name,
        pin.url,
        pin.sha256
    );
    File::open(&tmp)?.sync_all()?;
    fs::hard_link(&tmp, &dest).with_context(|| {
        format!("publishing {} (it appeared during the download; it was left untouched)", dest.display())
    })?;
    drop(staging);
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Ensures `dir` holds every pinned archive with its pinned digest. Checks all existing
/// files before downloading anything, so a mismatch fails without network traffic.
pub fn fetch_with(
    dir: &Path,
    pins: &[Pin],
    download: &dyn Fn(&str, &Path) -> Result<()>,
    report: &mut dyn FnMut(&str, Outcome),
) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut missing = Vec::new();
    let mut bad = Vec::new();
    for pin in pins {
        let path = dir.join(pin.name);
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(pin);
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
        }
        if !path.is_file() {
            bad.push(format!("{} exists but is not a regular file", path.display()));
            continue;
        }
        let got = sha256_file(&path)?;
        if got == pin.sha256 {
            report(pin.name, Outcome::Present);
        } else {
            bad.push(format!("{} has sha256 {got}, expected {}", path.display(), pin.sha256));
        }
    }
    if !bad.is_empty() {
        bail!(
            "{}\nThese files were left untouched and nothing was downloaded. Move them aside \
             (or restore the pinned edition) and rerun.",
            bad.join("\n")
        );
    }
    for pin in missing {
        fetch_one(dir, pin, download)?;
        report(pin.name, Outcome::Fetched);
    }
    Ok(())
}

pub fn fetch(dir: &Path, report: &mut dyn FnMut(&str, Outcome)) -> Result<()> {
    fetch_with(dir, &PINNED, &curl_download, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn hex(b: &[u8]) -> String {
        format!("{:x}", Sha256::digest(b))
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jpdbalt-fetch-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    struct Fixture {
        a: String,
        b: String,
    }

    impl Fixture {
        fn new() -> Self {
            Fixture { a: hex(b"alpha"), b: hex(b"beta") }
        }
        fn pins(&self) -> [Pin<'_>; 2] {
            [
                Pin { name: "a.zip", url: "https://example.invalid/a", sha256: &self.a },
                Pin { name: "b.gz", url: "https://example.invalid/b", sha256: &self.b },
            ]
        }
    }

    fn serve(calls: &Cell<usize>) -> impl Fn(&str, &Path) -> Result<()> + '_ {
        move |url, out| {
            calls.set(calls.get() + 1);
            let body: &[u8] = if url.ends_with("/a") { b"alpha" } else { b"beta" };
            fs::write(out, body)?;
            Ok(())
        }
    }

    #[test]
    fn fetches_missing_then_skips_valid() {
        let (fx, dir, calls) = (Fixture::new(), scratch("ok").join("nested"), Cell::new(0));
        let mut log = Vec::new();
        fetch_with(&dir, &fx.pins(), &serve(&calls), &mut |n, o| log.push((n.to_string(), o))).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(entries(&dir), ["a.zip", "b.gz"]);
        assert_eq!(fs::read(dir.join("a.zip")).unwrap(), b"alpha");
        log.clear();
        fetch_with(&dir, &fx.pins(), &serve(&calls), &mut |n, o| log.push((n.to_string(), o))).unwrap();
        assert_eq!(calls.get(), 2, "valid files are not downloaded again");
        assert!(log.iter().all(|(_, o)| *o == Outcome::Present));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn mismatched_existing_file_is_preserved_before_any_download() {
        let (fx, dir, calls) = (Fixture::new(), scratch("mismatch"), Cell::new(0));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("b.gz"), b"local edit").unwrap();
        let err = fetch_with(&dir, &fx.pins(), &serve(&calls), &mut |_, _| {}).unwrap_err();
        assert!(format!("{err:#}").contains("b.gz has sha256"), "{err:#}");
        assert_eq!(calls.get(), 0);
        assert_eq!(fs::read(dir.join("b.gz")).unwrap(), b"local edit");
        assert_eq!(entries(&dir), ["b.gz"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bad_or_failed_download_leaves_nothing() {
        let (fx, dir) = (Fixture::new(), scratch("bad"));
        let truncated = |_: &str, out: &Path| -> Result<()> { Ok(fs::write(out, b"alp")?) };
        let err = fetch_with(&dir, &fx.pins(), &truncated, &mut |_, _| {}).unwrap_err();
        assert!(format!("{err:#}").contains("expected"), "{err:#}");
        assert!(entries(&dir).is_empty());
        let failing = |_: &str, out: &Path| -> Result<()> {
            fs::write(out, b"partial")?;
            bail!("connection reset")
        };
        assert!(fetch_with(&dir, &fx.pins(), &failing, &mut |_, _| {}).is_err());
        assert!(entries(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_appearing_during_download_is_not_clobbered() {
        let (fx, dir) = (Fixture::new(), scratch("race"));
        let racing = |_: &str, out: &Path| -> Result<()> {
            fs::write(out.parent().unwrap().join("a.zip"), b"someone else")?;
            Ok(fs::write(out, b"alpha")?)
        };
        assert!(fetch_with(&dir, &fx.pins(), &racing, &mut |_, _| {}).is_err());
        assert_eq!(fs::read(dir.join("a.zip")).unwrap(), b"someone else");
        assert_eq!(entries(&dir), ["a.zip"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn curl_is_https_only_and_ignores_curlrc() {
        let a: Vec<String> = curl_args("https://x/y", Path::new("/t/o"))
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect();
        assert_eq!(a[0], "-q");
        assert!(a.windows(2).any(|w| w == ["--proto", "=https"]));
        assert!(a.windows(2).any(|w| w == ["--proto-redir", "=https"]));
        assert!(a.contains(&"--fail".to_string()) && a.contains(&"--max-time".to_string()));
        assert_eq!(&a[a.len() - 3..], ["--output", "/t/o", "https://x/y"]);
    }

    #[test]
    fn pins_cover_the_importer_sources() {
        let mut names: Vec<_> = PINNED.iter().map(|p| p.name).collect();
        let mut want: Vec<_> = crate::cache::SOURCES.iter().map(|s| s.0).collect();
        names.sort();
        want.sort();
        assert_eq!(names, want);
        assert!(PINNED.iter().all(|p| p.url.starts_with("https://") && p.url.ends_with(p.name)));
    }
}
