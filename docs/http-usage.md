# Loopback HTTP server and Nix packaging

## Server

```sh
install -d -m 700 "$HOME/.cache/jpdbalt-server"
jpdbalt-server --sources ~/jpdbalt-sources --cache-dir "$HOME/.cache/jpdbalt-server" --port 7457
```

`--keywords-db PATH` sets the optional personal keyword store (see [Personal keywords](#personal-keywords)).

Binds `127.0.0.1` only; there is no option to bind anything else. One request per connection, `GET` only (except the opt-in [keyword editing](#editing-keywords-over-http-opt-in) route), no CORS headers, no UI. `Host` must be `127.0.0.1:PORT` or `localhost:PORT` with the exact bound port (DNS-rebinding guard). The request head is capped at 8 KiB and 32 headers, the target at 2048 bytes, with 5 s I/O timeouts and a 10 s head deadline; request bodies are rejected except on `PUT /v1/keywords`. Four worker threads share one read-only connection.

| Route | Parameters |
|---|---|
| `GET /healthz` | none → `{"status":"ready"}` (listens only after the cache DB is open) |
| `GET /v1/lookup` | `q` (required), `mode` = `auto` (default), `meaning`, `kanji`, `vocabulary` or `used-in-kanji`, `reading`, `pick` (positive integer), `kanji_reading` (only with `mode=kanji`) |
| `GET /v1/entry` | `seq` (integer), `spelling`, `reading` (all required), `vocabulary` = `true` or `false` |
| `GET`/`PUT`/`DELETE /v1/keywords` | `glyph` (required); only with `--keyword-token-file`, otherwise 404 ([details](#editing-keywords-over-http-opt-in)) |

Use a dedicated cache directory, not the source directory or the CLI database. At startup the server checks the six source digests, schema, and executable digest. It reuses the matching service-owned cache or validates a fresh import before replacing it. A failed import leaves the previous database in place and does not start serving it. Requests do not write data.

Queries use form encoding (`%XX` UTF-8, `+` is space). Unknown, duplicate, empty, valueless or control-character parameters are 400s. Errors are JSON `{"error": CODE, "message": TEXT}` with HTTP 400 `bad_request`, 404 `not_found` (missing result or route), 405 `method_not_allowed` (with `Allow: GET`) or 500 `internal` (details only in the server log).

```sh
curl 'http://127.0.0.1:7457/v1/lookup?q=tsuku&pick=2'
curl --get 'http://127.0.0.1:7457/v1/lookup' --data-urlencode 'q=時' \
  --data 'mode=kanji&kanji_reading=toki'
curl 'http://127.0.0.1:7457/v1/entry?seq=1347870&spelling=%E5%B0%8F%E5%AD%A6%E6%A0%A1&reading=%E3%81%97%E3%82%87%E3%81%86%E3%81%8C%E3%81%A3%E3%81%93%E3%81%86'
```

Lookup returns `kind` (`shortlist`, `entry`, `kanji`, or `used_in_kanji`). When only a leading part of `q` matched in `auto` mode, a shortlist or entry also has `matched_surface` and `remainder` (verbatim; see [prefix fallback](lookup.md)); otherwise those fields are absent. Every `entry` (from lookup or `/v1/entry`) has `kanji_keywords`: an object from each distinct Han glyph written in the entry’s spelling to that exact glyph’s provisional keyword (its first nonempty KANJIDIC meaning, the same value as the kanji card’s `keyword`; no variant fallback). Glyphs without one are omitted, so kana-only spellings give `{}`; key order is not meaningful. E.g. 空港 → `{"空": "empty", "港": "harbor"}`. Vocabulary rows (entry `vocabulary`, kanji `vocabulary`) also have `ruby`: the row form’s JmdictFurigana string in the same encoding as the entry `ruby` (`女[おんな] の 子[こ]`; grouped spans stay one `今日[きょう]`), or `null` when the exact spelling+reading has none or it does not reproduce them. Kanji cards also have `used_in_kanji`: the `used_in_kanji` hosts (same objects and order) restricted to single Han glyphs, so every host can open a card; radical-form hosts such as ⻃ appear only in the standalone mode; `[]` means none. Pass a result’s `id` fields verbatim to `/v1/entry` to retrieve that form; `pick` is a position in one query, not an ID. `kanji_reading` takes kana or romaji and returns the full list filtered by that glyph’s exact single-character furigana, before ranking and grouping. It is separate from the whole-word `reading` parameter. Every `entry` (from `/v1/lookup` or `/v1/entry`) has `composed_of`: an ordered array of `{id, gloss}` for dictionary words inside the selected form, empty when none (see [composition](lookup.md#composed-of)); each `id` opens with `/v1/entry`.

A selected `entry` from `/v1/lookup` may also have `display_form: {"spelling", "rank"}`. It appears when `q`, exactly as typed, is a kana spelling that JPDB ranks for this exact entry (sequence and reading), and that spelling is not itself a JMdict form. Example: `q=ふくれる` returns the 膨れる entry with `display_form` `{"spelling": "ふくれる", "rank": 19585}`. Everything else stays canonical: `id`, `rank` (8942), `ruby` and shares. Clients may show the typed spelling with its own rank and no ruby. The field never appears on shortlists, meaning, prefix or deinflected matches, romaji queries, or `/v1/entry`.

## Personal keywords

The server can override kanji keywords with your own labels from a separate, optional SQLite file. Unless [editing is enabled](#editing-keywords-over-http-opt-in), it never writes the file. The file is not part of the lexicon cache, so cache rebuilds leave it alone. By default the server reads `CACHE_DIR/keywords.sqlite`, which is `/var/lib/jpdbalt/keywords.sqlite` under the NixOS module. `--keywords-db PATH` chooses another file. The file may be missing, at the default or an explicit path; then the KANJIDIC keywords are used.

The server reads the file per response, in one short read transaction for all glyphs in that result. An edit, or a store installed after startup, shows on the next request without a restart.

A label replaces the KANJIDIC value for exactly that glyph; there are no variant or `kvg:original` fallbacks:

- the kanji `keyword`;
- the `meaning` of a `components` row;
- an entry's `kanji_keywords`, from both `/v1/lookup` and `/v1/entry`. A labelled glyph without a KANJIDIC keyword is added.

`meanings`, search, ranks and `used_in_kanji` meanings are unchanged. Existing API clients, including `jpdbalt lookup --server`, see the labels in these fields without any change on their side.

A store that is present but unreadable, not a v1 keyword store or invalid makes responses that need keywords fail with 500 `keyword store unavailable`. The server never falls back to KANJIDIC silently in that case, and never repairs or recreates the file. Labels can be changed over HTTP only when [editing is enabled](#editing-keywords-over-http-opt-in).

Edit the store with the local CLI. The only other writer is the opt-in HTTP route, which uses the same code:

```sh
jpdbalt keywords --db STORE set 時 "o'clock"   # creates STORE if it does not exist
jpdbalt keywords --db STORE get 時             # exit 1 if unset
jpdbalt keywords --db STORE reset 時           # deletes only this glyph's label
jpdbalt keywords --db STORE seed labels.tsv    # creates a new STORE from a TSV file
jpdbalt keywords --db STORE backup NEW_FILE    # consistent copy to a new file
```

Glyphs are one Han character or CJK/Kangxi radical. Labels are trimmed, 1–100 characters, without control or bidi characters. Placeholders such as `missing`, `null` or only `?` are refused, and nothing is inferred.

`seed` reads UTF-8 TSV with two columns, `glyph<TAB>label`, and no header. Blank lines are skipped, and duplicates must agree. Any invalid or conflicting line rejects the whole file; errors give line numbers only. Keep private seed files outside the repository and out of command lines.

### Editing keywords over HTTP (opt-in)

`jpdbalt-server --keyword-token-file PATH` enables `/v1/keywords`. Without the flag the route answers 404 to every method, exactly like an unknown route.

**Token file.** The file holds one bearer token: at least 32 base64url characters (`A–Z a–z 0–9 - _`, no padding), optionally followed by one newline. A file that is missing, unreadable, larger than 1 KiB or not exactly that shape stops the server at startup, before the cache is touched; the error never shows the contents. Generate a fresh random token for this purpose only:

```sh
umask 077
python3 -c 'import secrets; print(secrets.token_urlsafe(32))' > ~/.config/jpdbalt/keyword-token   # 43 chars
```

Keep it mode 0600, readable only by the account running the server and by the trusted client that edits. Use a different random file for any other secret (for example a UI unlock password). Do not put the token on command lines, in URLs, in shell history or in Git.

**Requests.** All three methods take exactly one `glyph` query parameter: one Han character or CJK/Kangxi radical, the same rule as the CLI store. They all return 200 `{"glyph": G, "label": TEXT or null}`.

| Request | Effect |
|---|---|
| `GET /v1/keywords?glyph=G` | Returns the stored label for exactly `G`, or `null` (also when there is no store). KANJIDIC values are not returned here. |
| `PUT /v1/keywords?glyph=G` | Sets the label from the body and returns it trimmed. Creates the store if it is missing. |
| `DELETE /v1/keywords?glyph=G` | Removes only that label. Repeating it, or deleting with no store, is still 200 and creates nothing. |

Lookups show the change on the next request (the store is read per response).

**Authentication.** Every request needs exactly one `Authorization: Bearer TOKEN` header. Missing, wrong, duplicated or non-Bearer credentials get 401 with `WWW-Authenticate: Bearer`. Tokens are not accepted in cookies or query parameters. The presented token is hashed and compared in constant time.

**Strict framing:**

- The `Host` check runs first, as on every route.
- Any `Transfer-Encoding` header is rejected with 400, even alongside `Content-Length`.
- `PUT` needs exactly one `Content-Length` with plain decimal digits, at most 512. It also needs exactly one `Content-Type: text/plain`, optionally with `; charset=utf-8`.
- The body must be complete within 10 s of the head; a body that completes later is rejected. Each read also has a 5 s timeout, so one stalled read can delay the 400 by up to that much. Body bytes sent in the same packet as the head count towards it.
- A short body, more bytes than declared, non-UTF-8 text or a label that fails the store rules is 400. Errors never echo the label.
- `GET` and `DELETE` take no body: anything other than at most one `Content-Length: 0` is 400.
- Other methods are 405 with `Allow: GET, PUT, DELETE`.
- Other routes keep their GET-only, bodiless rules.

**Ordering and writes.** The checks run in this order: enabled, method, bearer, framing and glyph, then the body and label. Nothing touches the store until all of them pass. Writes use the same code as `jpdbalt keywords set` and `reset`:

- an existing store is edited in a transaction;
- a missing store is created by the no-replace publication described under **Safe writes** below.

A present but invalid store, a symlink or a stale sidecar gives 500 `keyword store unavailable` and is left unchanged.

**Logs.** The server never logs tokens, labels or request bodies; store errors are logged with the store path only. Responses carry `Cache-Control: no-store` and no CORS headers.

**Example** (curl reads the header from a private file, so the token stays out of argv):

```sh
umask 077
printf 'Authorization: Bearer %s\n' "$(cat ~/.config/jpdbalt/keyword-token)" > "$XDG_RUNTIME_DIR/jpdbalt-auth.h"
u=http://127.0.0.1:7457/v1/keywords
curl -q -s -H @"$XDG_RUNTIME_DIR/jpdbalt-auth.h" "$u?glyph=%E6%99%82"
curl -q -s -H @"$XDG_RUNTIME_DIR/jpdbalt-auth.h" -X PUT -H 'Content-Type: text/plain; charset=utf-8' \
  --data-binary @label.txt "$u?glyph=%E6%99%82"
curl -q -s -H @"$XDG_RUNTIME_DIR/jpdbalt-auth.h" -X DELETE "$u?glyph=%E6%99%82"
rm "$XDG_RUNTIME_DIR/jpdbalt-auth.h"
```

**Standalone install.** Run the server as its own user, with the cache and store in a 0700 directory owned by that user. Put the 0600 token file somewhere that user can read and no one else can, for example `/etc/jpdbalt/keyword-token`, owned by the service user, with the directory at 0700. Then add `--keyword-token-file` to its command line.

The NixOS module in this repository has no option for this flag, so editing stays disabled unless you override the service. The override below was checked by evaluating the module; it has not been activated anywhere. systemd's `LoadCredential` copies a root-owned 0600 file into the service's private credentials directory at start (`%d`), readable only by the service. The token never enters the Nix store or the unit file:

```nix
{ config, lib, utils, ... }:
let cfg = config.services.jpdbalt; in
{
  systemd.services.jpdbalt.serviceConfig = {
    # A string, not a Nix path: a path literal would copy the token into the world-readable store.
    LoadCredential = [ "keyword-token:/etc/jpdbalt/keyword-token" ];
    # Repeat the module's ExecStart, then append the flag unescaped:
    # escapeSystemdExecArgs would turn %d into a literal "%%d".
    ExecStart = lib.mkForce (utils.escapeSystemdExecArgs [
      (lib.getExe' cfg.package "jpdbalt-server")
      "--sources" cfg.sources
      "--cache-dir" "/var/lib/jpdbalt"
      "--port" (toString cfg.port)
    ] + " --keyword-token-file %d/keyword-token");
  };
}
```

Create `/etc/jpdbalt/keyword-token` as root with mode 0600, in a 0700 directory, before switching. A bad or missing token file makes the service fail at start rather than run without editing. The forced `ExecStart` must be kept in sync with the module if the module's arguments change.

The server listens only on loopback, so remote editors must reach it through a trusted local proxy. That proxy keeps the bearer server-side, never sends it to browsers, and uses verified HTTPS unless it runs on the same machine over literal loopback HTTP.

Back up the store with `jpdbalt keywords --db STORE backup NEW_FILE` before bulk edits.

**File format.** The store is a SQLite file with `application_id` 0x4A504B57, `user_version` 1, rollback journal and one table, `keyword(glyph TEXT PRIMARY KEY NOT NULL, label TEXT NOT NULL)`. There is no metadata.

**Safe writes:**

- **Existing store:** edits happen inside SQLite transactions, with normal locking and journal recovery.
- **New store:** a first `set`, `seed` and `backup` build a complete, validated 0600 sibling scratch file, sync it, and hard-link it into place.
- **No replacement:** creation fails if the destination exists in any form: an empty file, a symlink or another process's new store. It also fails if a `-journal`, `-wal` or `-shm` sidecar exists; inspect and remove a stale sidecar by hand. The scratch file is always removed. After a lost race, rerun the command.
- **No resets:** neither the CLI nor the server ever resets a store.
- **Interrupted writes:** if a write was interrupted, a hot `-journal` makes the read-only server answer 500 until a writer opens the store. Any `set`, or a `reset` of an unset glyph, run as the owner, lets SQLite roll the journal back. Never delete an active journal.

**Permissions and drop-in (NixOS).** `/var/lib/jpdbalt` is 0700 and owned by `jpdbalt`. Run all writes as that user, so the file and its journal stay 0600 and service-owned:

```sh
sudo -u jpdbalt jpdbalt keywords --db /var/lib/jpdbalt/keywords.sqlite set 時 "o'clock"
sudo install -o jpdbalt -g jpdbalt -m 0600 labels.tsv /var/lib/jpdbalt/seed.tsv
sudo -u jpdbalt jpdbalt keywords --db /var/lib/jpdbalt/keywords.sqlite seed /var/lib/jpdbalt/seed.tsv
sudo rm /var/lib/jpdbalt/seed.tsv
```

To install a store built elsewhere, check it while it is not being written. Then copy it under a temporary name into `/var/lib/jpdbalt`, owned by `jpdbalt` with mode 0600, and rename it to `keywords.sqlite` only if that name is free (`ln` then remove the temporary name). Do not overwrite an edited store. For a user-run server, use a 0700 directory you own.

**Backup.** Use `jpdbalt keywords --db STORE backup NEW_FILE`, which takes a consistent read snapshot into a new file, or copy the file while no writer runs. Restore by stopping writers and installing the backup as above.

## Nix

- `packages.<system>.default`: the `jpdbalt` CLI and `jpdbalt-server`, built from `Cargo.lock` (code files only in the source closure).
- `packages.<system>.open-sources`: the four openly licensed archives (JMdict English, KANJIDIC English, JmdictFurigana, KanjiVG) as fixed-output fetches of the pinned edition. This is not a complete importer input.
- `lib.mkSources pkgs DIR`: the complete six-file input from a local directory. Each pinned file is hash-checked and copied into the local store. Nothing else in `DIR` is read. Pure flake evaluation cannot read arbitrary paths; use `--impure` or pass `DIR` as a flake input.

The JPDB archives have no explicit redistribution license. They are never fetched by Nix and must be supplied locally; verify them with `sha256sum -c SHA256SUMS`. Build locally (`--option builders ''`) and do not push `jpdbalt-sources` or JPDB store paths to a binary cache.

To avoid copying the data into the store, point the module at the directory in place:

```nix
{
  imports = [ jpdbalt.nixosModules.default ];
  services.jpdbalt = {
    enable = true;                       # default false
    sources = "/srv/jpdbalt-sources";    # required, absolute; or "${jpdbalt.lib.mkSources pkgs /srv/...}"
    port = 7457;
  };
}
```

The module runs as the `jpdbalt` system user. It mounts `sources` read-only, and stores its persistent cache only in the dedicated `/var/lib/jpdbalt` state directory. systemd allows IPv4 to localhost only. Firewall settings are not changed. The `jpdbalt` user must be able to read `sources`. A source directory under `/home` is reachable only through that bind mount.
