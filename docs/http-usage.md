# Loopback HTTP server and Nix packaging

## Server

```sh
install -d -m 700 "$HOME/.cache/jpdbalt-server"
jpdbalt-server --sources ~/jpdbalt-sources --cache-dir "$HOME/.cache/jpdbalt-server" --port 7457
```

`--keywords-db PATH` sets the optional personal keyword store (see [Personal keywords](#personal-keywords)).

Binds `127.0.0.1` only; there is no option to bind anything else. One request per connection, `GET` only, no CORS headers, no UI. `Host` must be `127.0.0.1:PORT` or `localhost:PORT` with the exact bound port (DNS-rebinding guard). The request head is capped at 8 KiB and 32 headers, the target at 2048 bytes, with 5 s I/O timeouts and a 10 s head deadline; request bodies are rejected. Four worker threads share one read-only connection.

| Route | Parameters |
|---|---|
| `GET /healthz` | none → `{"status":"ready"}` (listens only after the cache DB is open) |
| `GET /v1/lookup` | `q` (required), `mode` = `auto` (default), `meaning`, `kanji`, `vocabulary` or `used-in-kanji`, `reading`, `pick` (positive integer), `kanji_reading` (only with `mode=kanji`) |
| `GET /v1/entry` | `seq` (integer), `spelling`, `reading` (all required), `vocabulary` = `true` or `false` |

Use a dedicated cache directory, not the source directory or the CLI database. At startup the server checks the six source digests, schema, and executable digest. It reuses the matching service-owned cache or validates a fresh import before replacing it. A failed import leaves the previous database in place and does not start serving it. Requests do not write data.

Queries use form encoding (`%XX` UTF-8, `+` is space). Unknown, duplicate, empty, valueless or control-character parameters are 400s. Errors are JSON `{"error": CODE, "message": TEXT}` with HTTP 400 `bad_request`, 404 `not_found` (missing result or route), 405 `method_not_allowed` (with `Allow: GET`) or 500 `internal` (details only in the server log).

```sh
curl 'http://127.0.0.1:7457/v1/lookup?q=tsuku&pick=2'
curl --get 'http://127.0.0.1:7457/v1/lookup' --data-urlencode 'q=時' \
  --data 'mode=kanji&kanji_reading=toki'
curl 'http://127.0.0.1:7457/v1/entry?seq=1347870&spelling=%E5%B0%8F%E5%AD%A6%E6%A0%A1&reading=%E3%81%97%E3%82%87%E3%81%86%E3%81%8C%E3%81%A3%E3%81%93%E3%81%86'
```

Lookup returns `kind` (`shortlist`, `entry`, `kanji`, or `used_in_kanji`). When only a leading part of `q` matched in `auto` mode, a shortlist or entry also has `matched_surface` and `remainder` (verbatim; see [prefix fallback](lookup.md)); otherwise those fields are absent. Every `entry` (from lookup or `/v1/entry`) has `kanji_keywords`: an object from each distinct Han glyph written in the entry’s spelling to that exact glyph’s provisional keyword (its first nonempty KANJIDIC meaning, the same value as the kanji card’s `keyword`; no variant fallback). Glyphs without one are omitted, so kana-only spellings give `{}`; key order is not meaningful. E.g. 空港 → `{"空": "empty", "港": "harbor"}`. Vocabulary rows (entry `vocabulary`, kanji `vocabulary`) also have `ruby`: the row form’s JmdictFurigana string in the same encoding as the entry `ruby` (`女[おんな] の 子[こ]`; grouped spans stay one `今日[きょう]`), or `null` when the exact spelling+reading has none or it does not reproduce them. Kanji cards also have `used_in_kanji`: the `used_in_kanji` hosts (same objects and order) restricted to single Han glyphs, so every host can open a card; radical-form hosts such as ⻃ appear only in the standalone mode; `[]` means none. Pass a result’s `id` fields verbatim to `/v1/entry` to retrieve that form; `pick` is a position in one query, not an ID. `kanji_reading` takes kana or romaji and returns the full list filtered by that glyph’s exact single-character furigana, before ranking and grouping. It is separate from the whole-word `reading` parameter. Every `entry` (from `/v1/lookup` or `/v1/entry`) has `composed_of`: an ordered array of `{id, gloss}` for dictionary words inside the selected form, empty when none (see [composition](lookup.md#composed-of)); each `id` opens with `/v1/entry`.

## Personal keywords

The server can override kanji keywords with your own labels from a separate, optional SQLite file. It never writes the file, and the file is not part of the lexicon cache, so cache rebuilds leave it alone. By default the server reads `CACHE_DIR/keywords.sqlite`, which is `/var/lib/jpdbalt/keywords.sqlite` under the NixOS module. `--keywords-db PATH` chooses another file. The file may be missing, at the default or an explicit path; then the KANJIDIC keywords are used.

The server reads the file per response, in one short read transaction for all glyphs in that result. An edit, or a store installed after startup, shows on the next request without a restart.

A label replaces the KANJIDIC value for exactly that glyph; there are no variant or `kvg:original` fallbacks:

- the kanji `keyword`;
- the `meaning` of a `components` row;
- an entry's `kanji_keywords`, from both `/v1/lookup` and `/v1/entry`. A labelled glyph without a KANJIDIC keyword is added.

`meanings`, search, ranks and `used_in_kanji` meanings are unchanged. Existing API clients, including `jpdbalt lookup --server`, see the labels in these fields without any change on their side.

A store that is present but unreadable, not a v1 keyword store or invalid makes responses that need keywords fail with 500 `keyword store unavailable`. The server never falls back to KANJIDIC silently in that case, and never repairs or recreates the file. There is no HTTP route to change labels.

Edit the store with the local CLI, which is its only regular writer:

```sh
jpdbalt keywords --db STORE set 時 "o'clock"   # creates STORE if it does not exist
jpdbalt keywords --db STORE get 時             # exit 1 if unset
jpdbalt keywords --db STORE reset 時           # deletes only this glyph's label
jpdbalt keywords --db STORE seed labels.tsv    # creates a new STORE from a TSV file
jpdbalt keywords --db STORE backup NEW_FILE    # consistent copy to a new file
```

Glyphs are one Han character or CJK/Kangxi radical. Labels are trimmed, 1–100 characters, without control or bidi characters. Placeholders such as `missing`, `null` or only `?` are refused, and nothing is inferred.

`seed` reads UTF-8 TSV with two columns, `glyph<TAB>label`, and no header. Blank lines are skipped, and duplicates must agree. Any invalid or conflicting line rejects the whole file; errors give line numbers only. Keep private seed files outside the repository and out of command lines.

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
