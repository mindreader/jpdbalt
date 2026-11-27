# Dictionary inputs for the importer, all from the same pinned edition (see README).
#
# - `open`: the four openly licensed archives as fixed-output fetches.
# - `fromDir`: the complete six-file set from an operator-supplied directory. Each file
#   is hash-checked on import into the local store; nothing else in the directory is
#   read. JPDB archives have no explicit redistribution license, so they are never
#   fetched here and their store paths must not be pushed to a binary cache.
{ lib, fetchurl, linkFarm }:

let
  openFiles = {
    "JMdict_english.zip" = {
      url = "https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/JMdict_english.zip";
      sha256 = "0f7f2b0b783ce60e8ed7a206cbd5e91c41d3b51107005f33aa08bfb36e6761a3";
    };
    "KANJIDIC_english.zip" = {
      url = "https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/KANJIDIC_english.zip";
      sha256 = "6aa50500d15a7fd3119c3892d19136b8b7f1425372b3259d7f95a2f62f280448";
    };
    "JmdictFurigana.json.zip" = {
      url = "https://github.com/Doublevil/JmdictFurigana/releases/download/2.3.1%2B2026-11-25/JmdictFurigana.json.zip";
      sha256 = "6d35f54965f66c6a27bdea4b75ce1edd0fc4f9f7e6f773403fb297377ea315e8";
    };
    "kanjivg-20260714.xml.gz" = {
      url = "https://github.com/KanjiVG/kanjivg/releases/download/r20260714/kanjivg-20260714.xml.gz";
      sha256 = "d4a8e5e11533fe6a5d81a158b2c153964322641d2982c90a919461f3c06dca6b";
    };
  };
  localOnlyFiles = {
    "JPDB_v2.2_Frequency_2024-10-13.zip" = "1468be7ebf7b920f63f76747fe0a571add70d788afc6e55b154c678de24fb9e5";
    "JPDB_v2.2_Frequency_Kana_2024-10-13.zip" = "4fa06c784155ea0ea0953740b99d421296c775ee0d035cfe1ff65a40d7d3e685";
  };
  allHashes = lib.mapAttrs (_: f: f.sha256) openFiles // localOnlyFiles;

  farm = name: files: linkFarm name (lib.mapAttrsToList (n: path: { name = n; inherit path; }) files);
in
{
  open = farm "jpdbalt-open-sources" (lib.mapAttrs (name: f: fetchurl { inherit name; inherit (f) url sha256; }) openFiles);

  # `dir` must be an absolute path string (or path); pure flake evaluation needs it to
  # be a flake input or `--impure`.
  # The explicit hashFile matters: builtins.path skips reading when a store path with
  # the expected hash already exists, so it alone would not validate the directory.
  fromDir = dir:
    farm "jpdbalt-sources" (lib.mapAttrs
      (name: sha256:
        let path = /. + "${toString dir}/${name}"; in
        if builtins.hashFile "sha256" path != sha256
        then throw "jpdbalt sources: ${toString path} does not match the pinned sha256 ${sha256}"
        else builtins.path { inherit path name sha256; recursive = false; })
      allHashes);
}
