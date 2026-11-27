# Japanese dictionary starter inventory

Downloaded 2026-11-27. These are unmodified public dictionary and reference files, not an app, corpus, or account export. [Yomitan’s Japanese recommendations](https://yomitan.wiki/dictionaries/#japanese) link to [JMdict](https://github.com/yomidevs/jmdict-yomitan#jmdict-for-yomitan) and [KANJIDIC](https://github.com/yomidevs/jmdict-yomitan#kanjidic-for-yomitan) builds from the [EDRDG](https://www.edrdg.org/) projects via [yomitan-import](https://github.com/yomidevs/yomitan-import). Yomitan prefers [Jitendex](https://github.com/stephenmk/Jitendex) for English users; this inventory contains the requested JMdict exports instead. Its JPDB recommendation points to [Kuuuube’s v2.2 variants](https://github.com/Kuuuube/yomitan-dictionaries#jpdb-v22-frequency), which the publisher attributes to the [jpdb.io](https://jpdb.io/) media corpus. Only the published archives were downloaded; no accounts or corpus were scraped.

## Local archives

| File / pinned source | Revision in `index.json` | Data banks and JSON row counts |
|---|---|---|
| [JMdict_english.zip](https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/JMdict_english.zip) | `JMdict.2026-11-26` | 53 term banks, 528,500 rows; 1 tag bank, 328 rows |
| [JMdict_english_with_examples.zip](https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/JMdict_english_with_examples.zip) | `JMdict.2026-11-26` | Same counts; 49,343 term rows contain example blocks (plain build: 0) |
| [KANJIDIC_english.zip](https://github.com/yomidevs/jmdict-yomitan/releases/download/2026-11-26/KANJIDIC_english.zip) | `kanjidic2.2026-330` | 2 kanji banks, 10,384 distinct characters; 1 tag bank, 39 rows |
| [JPDB_v2.2_Frequency_2024-10-13.zip](https://raw.githubusercontent.com/Kuuuube/yomitan-dictionaries/19abbf3328108a3719958f0f2cde13b494262898/dictionaries/JPDB_v2.2_Frequency_2024-10-13.zip) | v2.2, 2024-10-13, exact | 1 term metadata bank, 278,946 rows |
| [JPDB_v2.2_Frequency_Kana_2024-10-13.zip](https://raw.githubusercontent.com/Kuuuube/yomitan-dictionaries/19abbf3328108a3719958f0f2cde13b494262898/dictionaries/JPDB_v2.2_Frequency_Kana_2024-10-13.zip) | v2.2, 2024-10-13, Kana | 1 term metadata bank, 338,814 rows |
| [JPDB_v2.2_Frequency_Kana_Display_Only_2024-10-13.zip](https://raw.githubusercontent.com/Kuuuube/yomitan-dictionaries/19abbf3328108a3719958f0f2cde13b494262898/dictionaries/JPDB_v2.2_Frequency_Kana_Display_Only_2024-10-13.zip) | v2.2, 2024-10-13, Kana Display Only | 1 term metadata bank, 278,946 rows |

All six passed `unzip -tq`; every JSON member was opened and parsed. All indexes say format 3. The EDRDG-derived ZIPs match GitHub release SHA-256 digests; the JPDB ZIPs match the pinned repository blobs. Recheck locally with `sha256sum -c SHA256SUMS`. No required source was unreachable.

**Licenses:** The [build publisher](https://github.com/yomidevs/jmdict-yomitan#license) lists the dictionaries under [EDRDG CC BY-SA 4.0](https://www.edrdg.org/edrdg/licence.html); MIT is for the build repository code, not the data. The examples build uses Tatoeba data; see [Tatoeba’s sentence licensing notes](https://tatoeba.org/en/downloads) (CC BY 2.0 FR, with a CC0 subset). No explicit data license was found in the JPDB publisher repo or ZIP indexes; public download does not establish redistribution rights.

## What the data gives you

- **Spellings, readings, senses.** JMdict `term_bank_*.json` rows are `[term, reading, definitionTags, deinflectionRules, score, definitions, sequence, termTags]`. There are 306,979 distinct term strings and 231,830 sequence IDs per build, not 528,500 distinct words. Structured definitions include glosses and sometimes notes or references; `forms` rows list variants. Sequence `1310620` groups 止まる・留まる・停まる・駐まる with とまる and senses such as stopping and perching. The spelling 止まる also occurs under `2657130` (とどまる) and `2657250` (rare やまる). Sequence `1577980` groups いる and 居る/いる (animate existence, staying, auxiliary uses); 居る/おる is separate (`1577985`). Group variants by sequence, not by spelling alone.
- **Examples and furigana.** The examples ZIP puts Japanese/English pairs in structured `examples` blocks for some senses, e.g. `そして、電車はキーッという音を立てて止まった。` under 止まる/とまる. Readings support whole-word ruby where a reading is known, but do not tell you how to align kana to each kanji, resolve arbitrary text, or annotate whole example sentences. Neither JMdict ZIP had ruby markup in its definition rows.
- **Kanji and compounds.** KANJIDIC `kanji_bank_*.json` rows are `[character, on, kun, tags, meanings, stats]`. 鳴 has メイ, `な.く な.る な.らす`, meanings including “chirp” and “ring,” and 14 strokes. Reading dots mark the okurigana boundary; reference IDs and stroke counts do not encode component trees (e.g. 口 + 鳥), stroke paths, or compound readings. Search JMdict spellings containing 鳴 for attested words like 悲鳴/ひめい and 鳴き声/なきごえ; substring matches are candidates, not a curated compound list or a way to generate every valid compound.
- **Ranks, not counts.** JPDB `term_meta_bank_1.json` rows are `[term, "freq", payload]`. The payload is `{value, displayValue}` or `{reading, frequency: {value, displayValue}}`. Each variant has 274,218 distinct term strings. In the exact ZIP, 止まる/とまる is rank 656, 居る/いる is 3021, and 悲鳴/ひめい is 1717. The Kana ZIP adds separate numeric kana ranks (e.g. `6996㋕` for 止まる/とまる and `18㋕` for 居る/いる); Display Only keeps the exact numeric value for sorting and appends the kana rank to the displayed label for those entries. Lower is more frequent; these are not token counts, per-sense counts, or rates, and the underlying counts cannot be recovered from them. Plain kana keys can have multiple ranks; join by spelling and reading where available, not by kana alone. There are no JMdict sequence IDs in these ranks.
- **Personal keywords.** Dictionary glosses and reference numbers are not personal mnemonics or account keywords. None of these files contains personal keywords, decks, or review history; keep that data separately.

## Component and furigana add-ons (not Yomitan imports)

| Local file / pinned source | Contents and license |
|---|---|
| [kanjivg-20260714.xml.gz](https://github.com/KanjiVG/kanjivg/releases/download/r20260714/kanjivg-20260714.xml.gz) | [KanjiVG](https://kanjivg.tagaini.net/), `r20260714`: 6,703 non-variant glyph records (including some non-kanji), with nested `<g>` groups and stroke `<path>`s. Ulrich Apel / KanjiVG, [CC BY-SA 3.0](https://creativecommons.org/licenses/by-sa/3.0/). |
| [JmdictFurigana.json.zip](https://github.com/Doublevil/JmdictFurigana/releases/download/2.3.1%2B2026-11-25/JmdictFurigana.json.zip) | [Doublevil/JmdictFurigana](https://github.com/Doublevil/JmdictFurigana), `2.3.1+2026-11-25`: one JSON array with 237,062 `(text, reading)` pairs across 222,482 spellings. The project applies [JMdict’s license](https://www.edrdg.org/edrdg/licence.html), CC BY-SA 4.0. |

Both add-ons passed archive checks, parsed successfully, and match their published release SHA-256 digests; both are in `SHA256SUMS`.

- **Characters containing 小 as a component.** In KanjiVG, excluding the glyph’s root group and matching literal `kvg:element="小"`, immediate children yield 6 glyphs (少・尓・尖・歳・県・齋); searching all descendants yields 126. 少 and 歳 are direct; 原 has 小 under `CDP-8BC4`, and 京 under an unlabeled bottom group, so both are recursive only. Also accepting `kvg:original="小"` (variant-origin labels) changes the totals to 10 and 183. These are glyph-grouping choices, not etymology or a list of words. 鳴 has immediate groups 口 and 鳥.
- **Ordering characters.** KANJIDIC `stats.freq` is present for 2,501 of 10,384 characters in this export (observed ranks 1–2501). [EDRDG describes it](https://www.edrdg.org/kanjidic/kanjidic2_dtdh.html) as a newspaper-based rank, not a count. 京 74, 原 172, 歳 269, 少 287; only 51 of the 126 literal recursive hits have a rank. Keep missing ranks unknown, not zero. This is separate from JPDB word frequency.
- **Ordering words containing 小.** Literal spelling search in the plain JMdict ZIP gives 1,595 distinct spelling/reading pairs across 1,490 spellings (including standalone 小, phrases and proper names). An exact spelling/reading join to the exact JPDB ZIP ranks 864 pairs; 731 are unmatched. The first matches are 小さい/ちいさい (334), 小さな/ちいさな (539), 小/しょう (2064), 小学校/しょうがっこう (2883), and 小説/しょうせつ (3302). These are ranks, not occurrence counts; a missing rank does not mean zero use.
- **Lexical split vs. dictionary relation.** JMdict has separate entries for 小学校/しょうがっこう (`1347870`), 小/しょう (`2083540`) and 学校/がっこう (`1206730`). Their spellings and readings yield the candidate 小 + 学校, not a curated parent–child relation. A local check with [SudachiPy 0.7.0](https://pypi.org/project/SudachiPy/0.7.0/) and [SudachiDict-core 20261015](https://pypi.org/project/SudachiDict-core/20261015/) yielded 小 + 学校 in mode **A** and kept 小学校 whole in modes **B and C**. That is a tokenizer choice, not a universal decomposition; Sudachi was only used for this check and is not in the inventory.
- **Furigana.** Join by both `text` and `reading`. Ordered `furigana` spans have `ruby` (base text) and optional `rt` (reading). Actual examples: 小学校/しょうがっこう → 小[しょう]・学[がっ]・校[こう]; 止まる/とまる → 止[と]・まる; 鳴き声/なきごえ → 鳴[な]・き・声[ごえ]; 五月雨/さみだれ is a single span. These are reading alignments, not lexical boundaries. The add-on does not choose a reading from context or align arbitrary sentences. It uses a differently dated JMdict snapshot; not every pair is guaranteed to join.

## Local lexicon CLI

A Rust CLI builds a rebuildable SQLite lexicon from `JMdict_english.zip`, `JPDB_v2.2_Frequency_2024-10-13.zip` and `JmdictFurigana.json.zip` (read in place, never modified) and does exact lookups. The database holds only derived dictionary data; delete and rebuild it at will. Toolchain is pinned by `flake.lock`.

```sh
cd /home/toad/working/jpdbalt
sha256sum -c SHA256SUMS
nix develop -c cargo build --release --locked
nix develop -c cargo test --release --locked   # reads archives from JPDBALT_SOURCES (default /home/toad/working/jpdbalt)
time target/release/jpdbalt import --sources . --db rebuilt.sqlite
target/release/jpdbalt lookup --db lexicon.sqlite --reading しょうがっこう 小学校
```

`import` refuses an existing `--db` path; it builds in a sibling `*-building-PID` file and hard-links it into place only after an integrity check. To rebuild, remove the old database first. `lookup` matches the spelling exactly (kana-only words are spelled in kana) and exits 1 when nothing matches. Each JMdict sequence/spelling/reading stays a separate result with its own numbered senses; glosses come only from sense rows, not `forms` rows, and reading-less redirect rows are skipped. JPDB ranks and ruby attach only by exact spelling + reading; reading-less JPDB rows and keys with several ranks are left unranked. Source digests, available revisions and import counts are in the `meta` table.

The supplied `lexicon.sqlite` is 71 MiB and SQLite integrity and foreign-key checks passed. Local import took 5.68 s wall time (not including compilation). Across 80 warm-cache invocations of the released lookup command above, including process startup, median was 1.64 ms and p95 was 2.30 ms. SQLite used indexes for the spelling, rank, and ruby lookups.
