# jpdbalt

A local Japanese dictionary for the terminal and for other programs on the same machine. It imports pinned public dictionary archives (JMdict, KANJIDIC, KanjiVG, JmdictFurigana and JPDB frequency ranks) into a SQLite database you build yourself, then answers lookups:

- words by spelling, kana reading, romaji or common inflections (`待って` → 待つ), with JPDB frequency ranks and furigana;
- English meanings (`--meaning wait`);
- kanji cards with components, reading mix and vocabulary, plus reverse component search;
- the same lookups as JSON from a loopback-only HTTP server.

No database or dictionary data ships with this repository. Ranks are JPDB *ranks*, not counts.

## Build

You need [Nix](https://nixos.org/download/) with flakes enabled. The toolchain and dependencies are pinned by `flake.lock` and `Cargo.lock`.

```sh
git clone https://github.com/mindreader/jpdbalt
cd jpdbalt
nix build                     # result/bin/jpdbalt and result/bin/jpdbalt-server
# or, for development:
nix develop -c cargo build --release --locked   # target/release/…
```

## Get the dictionary archives

The importer needs these six files, unmodified, in one directory. These commands assume you are in the clone root.

```sh
./result/bin/jpdbalt sources fetch --sources ./dictionaries
(cd ./dictionaries && sha256sum -c --ignore-missing ../SHA256SUMS)
```

The fetch command is the only runtime command that uses the network. It verifies SHA-256 before publishing each archive, skips existing files that match, and refuses to replace mismatches. For an offline setup, place the six pinned files in `./dictionaries` yourself; see the data guide for URLs and checksums.

[`SHA256SUMS`](SHA256SUMS) also lists two optional references that the importer does not read: `JMdict_english_with_examples.zip` (JMdict with Tatoeba example sentences) and `JPDB_v2.2_Frequency_Kana_Display_Only_2024-10-13.zip`. URLs, row counts, formats and caveats for all eight are in [docs/dictionary-data.md](docs/dictionary-data.md).

**Data licenses.** The archives and their upstream terms are separate from the code.
- JMdict, KANJIDIC and JmdictFurigana: [EDRDG licence](https://www.edrdg.org/edrdg/licence.html) (CC BY-SA 4.0).
- KanjiVG: [CC BY-SA 3.0](https://creativecommons.org/licenses/by-sa/3.0/).
- JPDB ranks: published by [Kuuuube/yomitan-dictionaries](https://github.com/Kuuuube/yomitan-dictionaries#jpdb-v22-frequency) from the [jpdb.io](https://jpdb.io/) corpus, with no explicit data license. Download them for your own use and do not redistribute them. The Nix input derivations do not fetch the JPDB files.

## Import and look up

```sh
./result/bin/jpdbalt import --sources ./dictionaries --db "$HOME/jpdbalt.sqlite"
```

`import` reads the archives without modifying them. It refuses to overwrite an existing `--db` path. It builds a sibling temporary file, checks integrity and only then publishes it under the requested name. The database holds only derived data: to rebuild, delete it and import again (about 10 s). After an upgrade that changes the schema, `lookup` asks you to rebuild.

```sh
db="$HOME/jpdbalt.sqlite"
./result/bin/jpdbalt lookup --db "$db" 小学校                      # one match: full entry, rank, furigana
./result/bin/jpdbalt lookup --db "$db" tsuku                       # several: numbered shortlist (same as つく)
./result/bin/jpdbalt lookup --db "$db" --pick 2 tsuku --vocabulary # choice 2 (付く) plus longer words containing it
./result/bin/jpdbalt lookup --db "$db" 待って                      # inflected → 待つ (te-form)
./result/bin/jpdbalt lookup --db "$db" --meaning wait              # English gloss search
./result/bin/jpdbalt lookup --db "$db" --kanji 時 --kanji-reading toki   # kanji card; vocabulary where 時 reads とき
./result/bin/jpdbalt lookup --db "$db" --used-in-kanji 小          # glyphs with 小 as a KanjiVG component
```

Without a flag, lookup tries words first: exact spelling or reading, romaji converted to kana, and deinflection. If the whole query misses, it tries the longest leading run of Japanese characters (`行ってしまいましょうか` → `行ってしまいましょう` + `か`) and shows the matched text and remainder. Only when nothing matches does it fall back to a kanji card for a single character, then to English meanings. Exit status is 0 for a result, 1 for no match and 2 for usage or other errors. Matching, grouping and ordering rules are in [docs/lookup.md](docs/lookup.md).

`import` and `lookup` read the path from `JPDBALT_DB` when `--db` is absent; an explicit `--db` always wins, and an empty variable is an error. `lookup` can also query a running server instead (see [Lookup through the server](#lookup-through-the-server)). The server ignores `JPDBALT_DB`. On NixOS, for example:

```nix
environment.variables.JPDBALT_DB = "/home/alice/jpdbalt.sqlite";
```

The user running `lookup` must be able to read the file and traverse its parent directories. `import` also needs write access to the parent directory, where it stages the build next to the target.

## JSON API

From the clone root, start the server in one terminal:

```sh
install -d -m 700 ~/.cache/jpdbalt-server
./result/bin/jpdbalt-server --sources ./dictionaries --cache-dir "$HOME/.cache/jpdbalt-server" --port 7457
```

Then query it from another terminal:

```sh
curl 'http://127.0.0.1:7457/v1/lookup?q=tsuku&pick=2'
curl --get http://127.0.0.1:7457/v1/lookup --data-urlencode q=時 --data 'mode=kanji&kanji_reading=toki'
```

The server binds only to `127.0.0.1`, answers GET only and returns the same results as the CLI. Results carry a stable `id` (`seq`, `spelling`, `reading`) that `/v1/entry` accepts.

It builds and owns its database in the cache directory. That database is keyed by a hash of the six source archives, the schema version and the server executable. A matching cache is reused. Otherwise the server imports into a staging file, validates it, and atomically replaces the old database. A failed rebuild leaves the previous file in place, and the server does not serve stale data.

Routes, errors and the disabled-by-default NixOS module are documented in [docs/http-usage.md](docs/http-usage.md). The server can also show your own kanji keywords from an optional local store, edited with `jpdbalt keywords`; see [Personal keywords](docs/http-usage.md#personal-keywords). The design notes are in [docs/http-design.md](docs/http-design.md).

### Lookup through the server

```sh
./result/bin/jpdbalt lookup --server http://127.0.0.1:7457 --pick 2 tsuku --vocabulary
export JPDBALT_URL=http://127.0.0.1:7457
./result/bin/jpdbalt lookup --kanji 時 --kanji-reading toki
```

`lookup --server URL` sends the same query to `GET /v1/lookup` and prints the same text as a local lookup, including all modes and flags. Exit status is 1 when the server reports no match and 2 for usage, connection, TLS, HTTP or response errors.

The backend is chosen in this order:

1. `--db` or `--server`; giving both is an error.
2. A non-empty `JPDBALT_URL`.
3. `JPDBALT_DB`.

There is no fallback between them, and `import` is always local.

- **URLs:** only `http://` and `https://` URLs with a host (and optional path prefix) are accepted. User info, queries and fragments are rejected.
- **Requests:** queries are percent-encoded, so glob or shell characters are sent literally. Control characters in the query are rejected.
- **curl:** requests use curl, which the Nix package pins along with a CA bundle. `CURL_CA_BUNDLE` or `SSL_CERT_FILE` overrides the bundle. User `.curlrc` files and proxy settings are ignored, and redirects are not followed.
- **Limits:** a connection must open within 5 s and a request must finish within 60 s. Responses over 16 MiB are refused.
- **Untrusted output:** terminal control characters (C0, C1 including ESC, and bidi controls) are stripped from every string the server returns, including error messages. Failures print fixed messages, never curl's own output.

Limitations:

- **Kanji cards:** the keyword, frequency band and vocabulary rows are the server's own values. A server keyword is shown even for characters not in KANJIDIC; local cards only have KANJIDIC keywords.
- **Shortlists:** rows show the server's finished gloss.
- **Entry keywords:** `kanji_keywords` from entries is not shown, matching local output.
- **No-match detection:** exit 1 comes only from the server's `not_found` reply. A wrong URL path (`no such route`) or a response that does not match the v1 shape exits 2.

### Editing keywords on a server

A server started with `--keyword-token-file` accepts authenticated keyword edits. The CLI sends them with the same `get`/`set`/`reset` commands as a local store:

```sh
# One-time: a private random token, shared with the server's token file.
mkdir -p ~/.config/jpdbalt; (umask 077; head -c 32 /dev/urandom | basenc --base64url -w0 | tr -d = > ~/.config/jpdbalt/keyword-token)
export JPDBALT_KEYWORD_TOKEN_FILE=~/.config/jpdbalt/keyword-token

./result/bin/jpdbalt keywords --server http://127.0.0.1:7457 set 時 "o'clock"   # silent on success
./result/bin/jpdbalt keywords --server http://127.0.0.1:7457 get 時             # exit 1 if unset
JPDBALT_URL=https://jpdbalt.example ./result/bin/jpdbalt keywords reset 時   # idempotent, silent
```

- **Backend:** `--db STORE` (local, unchanged) or `--server URL`; giving both is an error. Without either, a non-empty `JPDBALT_URL` is used. `JPDBALT_DB` is never a keyword store and is not consulted. `seed` and `backup` are local only.
- **URLs:** `https://` with normal certificate verification, or `http://` only to a literal loopback address (`127.0.0.1`, `[::1]`; not `localhost`). No user info. Redirects, retries, proxies and `.curlrc` are never used.
- **Token:** `JPDBALT_KEYWORD_TOKEN_FILE` must name a regular file (not a symlink) with mode 0600 or 0400, holding one base64url token of at least 32 characters and an optional final newline. It is passed to curl on stdin, never on a command line. Use a token generated for this purpose only, not one shared with other services.
- **Labels:** the glyph and label rules of the local store are checked before anything is sent. The label is sent from a private temporary file that is removed afterwards.
- **Exit status:** 0 on success (`set` and `reset` print nothing), 1 when `get` finds no label, 2 for usage, token, connection, TLS or HTTP errors. Errors are fixed messages, never server text or curl output.

## Private keyword comparison

[docs/jpdb-keywords.md](docs/jpdb-keywords.md) describes a private, single-page tool that compares one JPDB kanji page's keywords with KANJIDIC, using your own captured session. Its results stay in a private state directory.

## Estimates

JPDB supplies ranks for many spellings with readings and some kana spellings without readings; lower means more frequent. Entries show that original rank as `rank N`. The estimates below combine ranks using the weight

    w(r) = 1 / (r + 100)

The offset keeps a single very frequent word from dominating. Every estimate is an ordering heuristic built from dictionary words. None of them is a count of how often something occurs in text.

| Estimate | Shown as | Formula |
|---|---|---|
| Kanji frequency | `Frequency: <band>` (N is the API's `estimated_frequency.rank`) | score(c) = Σ w(best rank of s) over distinct ranked spellings s containing kanji c. N = position by descending score; bands: 1–500 very common, –1,000 common, –2,000 moderate, –3,000 uncommon, then rare. |
| Reading mix | `~66% ま  e.g. 待つ` | share(c, k) = Σ w(r) over ranked words whose furigana gives c alone the reading k, divided by the same sum over all readings of c. Readings under 2% are listed as Rare. |
| Spelling share | `侍 61%  サムライ 22% …` | Within one JMdict entry and reading: share(s) = w(r_s) / Σ w(r_t) over the spellings t with an attributable rank. Spellings with no rank are shown as `?`, not counted as zero. |
| Word rank | `word rank N` (vocabulary lists) | score(entry, reading) = Σ w(r_s) over its attributable spellings; N = position by descending score. Groups without a score come last. |

"Attributable" means a rank that can be tied to exactly one JMdict entry. That includes kana-only ranks only when they are unambiguous. [docs/lookup.md](docs/lookup.md) gives the exact rules, worked examples and limitations.
