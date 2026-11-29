# Loopback HTTP server and Nix packaging

## Server

```sh
install -d -m 700 "$HOME/.cache/jpdbalt-server"
jpdbalt-server --sources ~/jpdbalt-sources --cache-dir "$HOME/.cache/jpdbalt-server" --port 7457
```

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
