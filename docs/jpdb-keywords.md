# Private JPDB kanji keyword comparison

`tools/jpdb_keywords.py` compares the keywords JPDB shows on one kanji page with KANJIDIC in your local lexicon. It covers the page's own keyword and the keywords of its immediate "Composed of" components. Each is compared with the exact first nonempty KANJIDIC meaning of that glyph, from a read-only schema 8 `jpdbalt` database. It is a personal, single-page tool: no bulk runs, no service, Python standard library only.

## What it does and does not do

- `live --live` makes **one** HTTPS GET to `https://jpdb.io/kanji/<glyph>`. The connection uses verified TLS to that fixed host, a 20 s timeout and a 2 MiB response cap, and ignores proxy environment variables. It never redirects or retries.
- **Trust anchors are checked before connecting.** If OpenSSL's defaults hold no CA certificates, the tool loads a fixed system bundle such as `/etc/ssl/certs/ca-certificates.crt`. If none is usable, it fails with `tls-no-ca` before any connection.
- **Already-checked glyphs skip everything.** Before reading the capture or opening any connection, `live` reads and validates an existing state directory. If `--glyph` is already checked, it prints `already_checked=1 …` and exits 0, without reading the capture and without any request or write. If the directory has a lock file, that lock is held from this check through the commit, so a second run against the same directory fails with `state-locked` instead of requesting. A missing state directory is not created until a successful commit. Invalid state stops the run before any request.
- The session cookie comes from a request you captured with your browser's "Copy as cURL (bash)" on that **same kanji page**. The file is parsed as inert data and never executed.
  - The capture must be a GET to `https://jpdb.io/kanji/<one kanji>`, with no query or fragment, and contain exactly one Cookie with one `sid`.
  - `--glyph` must equal that kanji.
  - All other captured headers and options are discarded.
- **Fails before the request** on a missing, ambiguous or malformed capture, an unknown curl option, a non-GET method, a glyph mismatch, an unsafe state directory or a wrong database schema.
- **Writes nothing** on a non-200 response or redirect, an unproven login, an unexpected page shape, or a label that is empty, contains control characters, or conflicts with another label.
  - Login counts as proven only when the page links to `/settings` or `/logout` and not to `/login`.
  - Page shape means exactly one `Keyword` section label, and `Composed of` items made of `spelling` and `description` elements.
- When a live page fails to parse, it prints only sanitized structure: tags, site class names, auth flags, and counts of fixed UI labels. It never prints text, labels or the cookie.
- Page HTML is never saved. Output is static error codes and counts.
- **What gets compared and recorded:**
  - Only the page's own keyword and its immediate component labels are compared.
  - The requested kanji is recorded as checked, even when its keyword matches KANJIDIC.
  - Components are never marked checked.
  - A component glyph absent from KANJIDIC is recorded with an empty KANJIDIC column.
  - Comparison is exact after collapsing whitespace.

- **Operator pilot (`--pilot-auth-only`).** This is a one-off exception, valid only for `--glyph 彼`. The capture may come from any page, as long as it has exactly one `https://jpdb.io` URL (exact authority: no port or userinfo) and passes the same strict parsing. Only its `sid=…` pair is used. The captured URL, the other cookie pairs and all captured headers are discarded. The single request goes to `/kanji/%E5%BD%BC`, encoded independently by the tool.
- **Structure output uses fixed tokens only.** On a failed parse, live runs print only tag and class names from the tool's fixed allowlists, auth flags, and counts of fixed UI labels. Any other site tag or class appears only as `x`.

## Batch

`batch` chooses kanji pages coverage-first.
- **Candidates:** every single-kanji KANJIDIC glyph in the lexicon, with its immediate KanjiVG components.
- **Order:** greedily, the most not-yet-known glyphs among the page's own glyph and its direct components; then local estimated frequency (`kanji_freq` rank, unranked last); then code point.
- **Rare slot:** every fifth request overall (counted from persisted progress) goes to a rare (rank ≥ 3,001) or unranked glyph when one is left.
- **Never selected:** checked pages and unresolved attempts.

Without `--live` it only previews counts and the planned glyphs. It reads state read-only and does not open the capture or the network.

With `--live` it makes at most `--limit` requests (default 5, maximum 25), one at a time, while holding the state lock for the whole run.
- Auth works as in the pilot: only the capture's `sid` pair is used, and each glyph gets its own canonical `/kanji/<encoded glyph>` URL.
- **Spacing:** request starts are at least 30 s apart, using a monotonic clock within a run. A new run first waits out 30 s from the persisted `last_attempt_at`, or the full 30 s if the clock went backwards.
- **Before each request:** the glyph is durably recorded under `attempts`, with progress and time, by atomic replace. A failed write stops before the network.
- **After each parsed page:** the page is checkpointed as checked, with its labels in `known` and its differences, and the TSV is updated.
- **On failure:** any HTTP, auth, parse or write failure stops the run. The glyph stays an unresolved attempt and is never retried automatically.

The output is counts only: `attempted`, `succeeded`, `new_differences` and the totals.

## State

Use a dedicated directory outside the checkout, for example `~/.local/state/jpdbalt-keywords`.

- **Directory rules:** it must be mode 0700, owned by you, and not a symlink; symlinked path components are rejected. It is created 0700 on the first commit.
- **State version 2** adds:
  - `known`: every observed glyph → its JPDB label, including labels equal to KANJIDIC;
  - `attempts`: unresolved requests;
  - `last_attempt_at` and `progress.slots`.

  A version 1 file is migrated on load. Differences become known labels, and checked pages without a difference become known with `jpdb: null` (matched KANJIDIC, label not kept). Components that matched in v1 were never stored and are not refetched.
- **`state.json`** is the authoritative record of checked glyphs and differences, mode 0600.
  - Each run holds `lock` and rereads the file.
  - It writes only if something changed: the checked glyph and its differences are replaced together in one same-directory atomic rename.
  - Glyphs not on the page are preserved.
- **`differences.tsv`** (`glyph`, `jpdb`, `kanjidic`) is a derived private export. Regenerate it offline at any time with `export`.

## Use

```sh
db=/path/to/lexicon.sqlite          # schema 8, opened read-only
state=~/.local/state/jpdbalt-keywords
python3 tools/jpdb_keywords.py check-capture --capture ~/bit/jpdb-kanji-req.txt   # offline; prints the glyph
python3 tools/jpdb_keywords.py live --live --glyph 待 --capture ~/bit/jpdb-kanji-req.txt --state-dir "$state" --db "$db"
# again for the same glyph: "already_checked=1 …", no capture read, no request
python3 tools/jpdb_keywords.py live --live --pilot-auth-only --glyph 彼 --capture ~/bit/jpdb-kanji-req.txt --state-dir "$state" --db "$db"   # operator pilot
python3 tools/jpdb_keywords.py batch --limit 25 --state-dir "$state" --db "$db"     # offline preview
python3 tools/jpdb_keywords.py batch --live --limit 25 --capture ~/bit/jpdb-kanji-req.txt --state-dir "$state" --db "$db"
python3 tools/jpdb_keywords.py export --state-dir "$state"                        # offline TSV rebuild
```

`replay --glyph G --page FILE --state-dir DIR --db DB` runs the same comparison on a local synthetic page; add `--structure` to print only its sanitized structure. Exit status is 0 on success, 1 for a refused input or response (code on stderr), and 2 for an internal error (no details). Keep captures private: they contain your session cookie.

## Tests

Synthetic and offline; the network is disabled in the tests:

```sh
python3 -m py_compile tools/jpdb_keywords.py tools/test_jpdb_keywords.py
python3 -m unittest discover -s tools -p 'test_*.py'
```

**Limits:**
- The page parser follows the expected JPDB kanji markup and is unproven until one real response. On a mismatch it refuses rather than guessing, and the parser must be adapted from the sanitized structure before another attempt.
- Radicals listed outside "Composed of", nested components, and readings are not compared.
