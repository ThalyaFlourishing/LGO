# LGO Agent Context

**Purpose:** A durable, in-repo brief so an AI coding agent can resume work on LGO without losing
context across sessions. Read this first at the start of every session.

**Default base branch:** `main`.

**Model guidance:** Before editing Rust source, see `docs/MODEL_GUIDANCE.md` for which class of AI
model suits each file. For current optimizer semantics and search design, see `docs/07 - Locked
Semantics and Rewrite Plan.md`. `src/optimizer.rs` and `src/slot_resolver.rs` need a frontier model
for non-trivial edits; most other files are fine with a cheap one.

---

## 1. What LGO is

LGO (LOTRO Gear Optimizer) is a two-part personal tool for the MMO *Lord of the Rings Online*. The
target user base is a small group of personal acquaintances of the author of this project. There
will be no general public release, and there are no commercial needs or long-term engineering
best-practices needs. It has not yet been released at all, in fact, so there are currently no
concerns about backwards compatibility. Also, it is meant to function exclusively in the Windows OS.
No concerns regarding other OS's is warranted.

1. A **Lua in-game plugin** (`src/lgo.lua`) that exports one flat list of owned item names:
everything the character is wearing plus the contents of a Shared Storage chest named `lgo`. Where
an item came from is not recorded. It writes one file to `Documents\The Lord of the Rings
Online\PluginData\<account>\AllServers\`:
   - `lgo_<character-name>_gearNames_<timestamp>.plugindata` — a flat list of owned item names, plus
the export version, character name, class, base stats, and level (input for the bookmarklet).
2. A **Rust CLI optimizer** (`src/main.rs` etc.) that reads the plugindata-derived canonical gear
`.toml` file and finds the best gear combination for a set of priority-ordered stat goals using the
clamped-satisfaction objective in `docs/07 - Locked Semantics and Rewrite Plan.md`.

Item stats cannot be fetched programmatically from lotro-wiki.com — Cloudflare blocks the Rust
binary. The workaround is a **bookmarklet** (`bookmarklet/lgo_bookmarklet.html`): the user opens
lotro-wiki.com, clicks the bookmarklet, pastes the plugindata, and the bookmarklet either opens a
Save As dialog (Chromium browsers, via `showSaveFilePicker`) or saves to the browser's Downloads
folder (other browsers).

---

## 2. User workflow (current, end-to-end)

See 'docs/User Workflow.txt' for the full step-by-step.
The short form:
- User exports a file from the in-game plug-in:
`lgo_<character-name>_gearNames_<timestamp>.plugindata`.
- User uses the bookmarklet, pasting in the .plugindata contents, which
then fetches each item's stats from lotro-wiki.com to create a a TOML
file containing each item's name, slot, and stats.
- User clicks **Save TOML...** to save the bookmarklet's output as:
lgo_`<character>`_gearStats.toml, into the character's `<install>\<CharacterName>_Gear\` folder (the
install directory is the folder containing `lgo.exe`), or into the install root on the first run — a
root-saved file is moved into the character folder by `resolve-slots`.
- User invokes 'lgo resolve-slots' to merge that list into a file named:
lgo_`<character>`_gearReady.toml, in the same `<CharacterName>_Gear\` folder (created if missing).
- This step generates/regenerates `level` from the plugindata; do not hand-edit it.
- User hand-edits persistent corrections, including `[VirtueInnateStats]` and
  per-item essence totals, in `gearReady.toml` only. The user does **not**
  pick Virtues; the optimizer does.
- User may optionally save named build-goal profiles in the sibling file
  `lgo_<character>_builds.toml` via `lgo optimize --save-build <name> ...`,
  then re-run them later with `lgo optimize --build <name>`. The two flags are
  mutually exclusive.
- User may optionally tag items for a build by listing build names in the
  item's `builds = [...]` array in `gearReady.toml` (Build Precedence; see §5).
  A named run (`--build` / `--save-build`) wears a tagged item in preference to
  any untagged one, even if that leaves a stat goal unmet.
- User invokes 'lgo optimize' which reads the canonical file, derives the raw
Base stats (Might/Agility/Vitality/Will/Fate/Armour) into tracked-stat contributions
via the per-class coefficients in `data/base_stat_derivations.json`, builds
the Virtue candidate pool from `data/lgo_virtues.json` (every Virtue derived
and linked the same way), and provides a final optimization report according to
user's specified stats of interest. The optimizer chooses the best **five
distinct Virtues jointly with the gear** — the Virtue family is a sixth kind
of search pool, like the two Finger slots sharing one ring pool — and the
report lists them. Derivation happens at optimize time, before
candidates enter the optimizer; a tracked-stat link pass (Tactical Mastery →
Outgoing Healing, ×1) then runs after derivation. `data/lgo_virtues.json` is required
(at least five Virtues) for `optimize`. All inputs (`data/` and the
`<CharacterName>_Gear` folders) and all outputs (reports) resolve from the install
directory — the folder containing the executable — never the current working directory.
- Characters are discovered as `<CharacterName>_Gear\` folders under the install
  directory. With one folder it auto-selects; with several it picks the most
  recently updated `gearReady.toml` and prints the choice; `-c/--character`
  selects a specific one (case-insensitive directory match). Reports for a run go
  to `<install>\<CharacterName>_Gear\<CharacterName>_Reports\`. Only the
  `.plugindata` export still lives in the game's `Documents\...\AllServers\` tree;
  its location is fixed by the Turbine API.
- User may invoke `lgo scrap-gear`, which parses the saved `lgo optimize
  --to-file` text reports in the character's `<CharacterName>_Reports\` folder
  (or a sub-folder named with `--reports-folder`), prints a text report listing
  items not used in any of those reports, and writes that same text report into
  the parent `<CharacterName>_Reports\` folder as
  `lgo_<Character>_ScrapGear_Report_<TimeStamp>.txt`. It never runs the
  optimizer and never reads saved builds.

---

## 3. Repo layout (relevant)

- `src/main.rs` — CLI entry: resolve install dir → discover/select character folder → find `.toml` →
optimize → route report.
- `src/install.rs` — install-directory anchoring and character-folder discovery: `install_dir()`
(the executable's directory, or `LGO_HOME` for dev/test), the `<CharacterName>_Gear` /
`<CharacterName>_Reports` path helpers, character selection (single / most-recently-updated / `-c`
override / errors), the resolve-slots stray-file relocation and folder creation, the name-mismatch
warning, and report-character resolution for out-of-tree `--file` TOMLs.
- `src/build_profiles.rs` — saved-build profile reader/writer for
  `lgo_<character>_builds.toml`; pure user-data TOML, strict validation on read.
- `src/plugindata.rs` — hand-written recursive-descent Lua parser; produces `PluginExport {
character, class, base_stats, level }` from the plugin export.
- `src/gearstats.rs` — TOML reader (`read_stats_file`) + `find_latest_stats_file`; reads Base stats,
13 tracked stats, and virtue-passive masteries (`[VirtueInnateStats]`), and rejects unknown keys (a
`[Virtues]` block is an unknown key). `gear::parse_slot_display` enforces the canonical 19-string
slot allow-list. `read_stats_file` **skips** items with non-canonical slots rather than erroring:
silently for `slot = "Unknown"`, with a stderr warning for any other unrecognised value (Bridle,
tool, Tool, hand-edited typos, etc.). See Bug 2 / Bug 10 in `BUG_HISTORY.md`.
- `src/virtues.rs` — `data/lgo_virtues.json` loading/validation (canonical
  stat keys, duplicate names, at least five Virtues) and
  `VirtuesDb::candidates`, which turns every Virtue into a `VirtueCandidate`
  with a fully derived + linked tracked-stat map (and the raw Base map kept
  alongside for reports). Also the `[VirtueInnateStats]` constants.
- `src/base_stats.rs` — Base-stat derivation loading/conversion (`BaseStatDerivations`,
`derive_doc`) plus the tracked-stat link pass: `TRACKED_LINKS` (currently Tactical Mastery →
Outgoing Healing ×1), `apply_tracked_links`, `link_doc`. Links run after `derive_doc`.
- `src/optimizer.rs` — exact optimizer: Build Precedence pruning of each gear pool's legal choices
(`retain_highest_precedence`), clamped-satisfaction comparator, per-pool dominance
filtering, branch-and-bound search, paired-slot super-candidates for Wrist/Finger/Ear, and the
Virtue family (`Choice::Virtues`: 5-combination super-candidates over the whole Virtue pool,
appended as the last search pool). Verified against a brute-force oracle by a differential fuzzer
that includes a synthetic Virtue table and random `builds` tags/build names; the oracle checks
precedence with its own tag matcher. The chosen `GearSet` records each slot's owned-copy instance
key (`GearSet::instance_keys`), which `main.rs` uses to project that exact copy's raw Base stats.
- `src/stat.rs` — `Stat` enum, `TRACKED_STATS` (13, canonical order), `BASE_STATS` (6, Armour last),
CLI abbrev parsing, `StatGoal`.
- `src/gear.rs` — `Slot` enum (19 variants; `CraftItem`/`Bridle` excluded), the single canonical
slot string table, `parse_slot_display`, `Display` impl, `GearItem` (including its `builds` tags and
`matches_build`), `GearSet`.
- `src/report.rs` — terminal + HTML optimize report formatter (header fields are passed as a
`ReportHeader` struct; gear table, then a "Virtues" section listing only the names of the five
chosen Virtues, then projected totals) and base-stats formatter (the base-stats report prints the
Base-only derived table, then a "Fixed tracked-stat baseline before gear" section —
`[VirtueInnateStats]`, Base derivation, TM → OH link; no Virtues, since those are chosen by
`optimize`).
- `src/report.rs` also formats the `scrap-gear` text report that is printed to
  the terminal and written into the character's `<CharacterName>_Reports`
  folder.
- `src/scrap_reports.rs` — pure helpers behind `scrap-gear`: list candidate
  `.txt` report files in a folder, recognise scrap-gear's own report names,
  validate `--reports-folder` values, and parse one optimize report's text
  (headers plus the `Recommended Gear:` table) into build name and
  per-item-name counts.
- `src/report_files.rs` — optimize/scrap-gear report file naming and writing into the character's
`<CharacterName>_Reports` folder (nested inside `<CharacterName>_Gear`, under the install
directory); the caller passes the resolved reports directory. Runs with a build name
(`--save-build`, or the stored name behind `--build`) write `lgo_<Character>_<Build>.{txt,html}` and
silently overwrite them; runs without one keep the `lgo_GearReport_###` serial names. Scrap-gear
reports are named `lgo_<Character>_ScrapGear_Report_<TimeStamp>.txt` (local `%Y%m%d_%H%M%S`). Build
and character names are validated as Windows-safe filename parts before anything is written.
- `src/lgo.lua`, `src/Main.lua`, `src/lgo.plugin` — in-game plugin (tested, working).
- `bookmarklet/lgo_bookmarklet.html` — the bookmarklet HTML page; handles direct lookups,
disambiguation auto-pick (via MediaWiki `prefixsearch`), outcome-typed reporting (see Bug 9), a
pinned-top-right status panel, a Cloudflare warm-up probe + fetch-error circuit breaker (see Bug
11), and a programmatic Save TOML... button (`showSaveFilePicker` on Chromium, Blob/`<a download>`
fallback elsewhere). It always emits `slot = "Unknown"`; `resolve-slots` replaces that placeholder
from `data/lgo_items.json`.
- `data/items.xml` (~71 MB), `data/lgo_items.json` (~5 MB), `data/lgo_virtues.json`
  — canonical game data / fixed-stat data files used by the CLI.
- `src/build_db.rs` — offline database builder, exposed as `lgo build-db [options]`. Reads
`data/items.xml`, writes `data/lgo_items.json` — a name → slot (+ `two_handed` and `either_hand`
flags) index; no stats (those come from the bookmarklet). Handles both paired-tag `<item>...</item>`
and self-closing `<item/>` XML forms. Run via `cargo run --release -- build-db` (dev) or `lgo
build-db` (user). Always overwrites the output file.
- `TestData/` — committed test fixtures, all for character Thalya:
  - `lgo_<character-name>_gearNames_<timestamp>.plugindata` — fresh in-game plugin export (input for
the bookmarklet).
  - `lgo_Thalya_gearStats.toml` — historical bookmarklet-output fixture (input for `resolve-slots`);
contains a mix of canonical slots, `slot = "Unknown"` entries, and pre-Bug-2-fix wiki-vocabulary
slots (`"Shoulder"`, `"Gloves"`).
  - `lgo_Thalya_gearReady.toml` — already-resolved canonical gear file (input for `optimize`).
- `docs/` — live docs: `User Workflow.txt`, `BUG_HISTORY.md`, `lgo_reference_slots.md`,
`lgo_reference_stats.md`, `Command Line Reference.txt`, `MODEL_GUIDANCE.md`, and `07 - Locked
Semantics and Rewrite Plan.md` (authoritative optimizer spec). The optimizer audit chain and PR
prompt docs under `docs/Optimizer_Overhaul/` are historical records retained for traceability; do
not treat them as the live optimizer spec.
- Saved build profiles live beside the canonical gear file, inside the
  `<CharacterName>_Gear` folder, as `lgo_<character>_builds.toml`, discovered with
  the same case-insensitive character-name filename convention as `gearReady.toml`.

**Recent structural changes (2026-08):** `data/progressions.xml` removed from the repo and from
`build-db` entirely. `data/lgo_items.json` no longer carries item stats — it is a slot +
`two_handed` + `either_hand` index only; item stats come exclusively from the bookmarklet's
lotro-wiki lookups. `CachedItem` (DB entry: name/slot/two_handed/either_hand) and `GearItem`
(TOML-derived, with stats) are now distinct types. [PRs #53, #55]

---

## 4. Canonical reference data

### 4.1 Canonical external slot strings (from `src/gear.rs` Display + `parse_slot_display`)

```
Head            Wrist          Pocket
Chest           Neck           Main-hand
Legs            Finger         Off-hand
Hands           Ear            Ranged
Feet                           Class Item
Shoulders
Back
```

The TOML loader exact-matches against this list. Items with any other slot string are **skipped** by
`read_stats_file` (silently for `"Unknown"`, with a stderr warning otherwise). The optimizer
continues with the items that did match. The internal `Slot` enum still has 19 variants, including
`Wrist1`/`Wrist2`, `Finger1`/`Finger2`, and `Ear1`/`Ear2`; the external strings for those pooled
families are intentionally unnumbered.

### 4.2 The 13 tracked stats (canonical order)

`CriticalRating`, `Finesse`, `PhysicalMastery`, `TacticalMastery`, `OutgoingHealing`, `Resistance`,
`CriticalDefense`, `IncomingHealing`, `Block`, `Parry`, `Evade`, `PhysicalMitigation`,
`TacticalMitigation`.

Two-letter CLI abbreviations: `cr fn pm tm oh rs cd ih bl pa ev pt tt`.

`Armour` is **not** a tracked stat and has no CLI abbreviation — it is the sixth Base stat (see §5).
Vitality and Fate remain Base stats but derive no tracked stats.

### 4.3 Slot vocabularies (important — easy to confuse)

| # | Where it lives | Style | Example | 
|---|---|---|---|
| 1 | `data/items.xml` (game data dump) | UPPERCASE enum values | `HEAD`, `SHOULDER`, `HAND`, `FEET`, `CHEST`, `LEGS` |
| 2 | lotro-wiki.com `{{Item Tooltip}}` `slot=` / slot-bearing `type=` fields | Free-text, editor-typed | `Gloves`, `Wrist`, `Ear`, `Back`, `Feet`, `Shoulder`/`Shoulders`, `One-Handed Axe` |
| 3 | `src/gear.rs` slot table, TOML, reports, and `data/lgo_items.json` `slot` values (canonical) | Curated display strings | `Wrist`, `Main-hand`, `Class Item` |

The Rust code is vocabulary #3. `data/items.xml` (#1) is the game's source of truth for which slot
an item goes in. The bookmarklet no longer reads wiki slot vocabulary #2 at all; every emitted
`[[item]]` block carries the literal placeholder `slot = "Unknown"`. The `resolve-slots` subcommand
then uses `data/lgo_items.json` entries whose `slot` values already use vocabulary #3 (`Head`,
`Wrist`, `Main-hand`, `Class Item`, etc.), mapping pooled family strings such as `Wrist` to the
first internal variant for optimizer input.

---

## 5. `.toml` format expected by `gearstats::read_stats_file`

The file begins with a top header containing `character`, `class`, `level`,
`[InnateStats]`, and `[VirtueInnateStats]` as the last pre-items blocks. There
is no `[Virtues]` block: Virtues are chosen by the optimizer from
`data/lgo_virtues.json`, and a file containing `[Virtues]` fails the
unknown-top-level-key check.

- `level` is an integer, taken from the plugindata and regenerated on every `resolve-slots`.
- `[InnateStats]` holds only the five plugin-exported raw Base stats (`Might`, `Agility`,
`Vitality`, `Will`, `Fate`), passed through verbatim from the plugindata by `resolve-slots`.
`Armour` — the sixth Base stat — is **omitted** here (innate/character Armour is always zero;
omitted means zero).
- `[VirtueInnateStats]` holds two user-maintained tracked-stat values (`PhysicalMastery`,
`TacticalMastery`, in that canonical order), representing virtue-passive masteries the API cannot
expose. Both default to `9275`; the block is preserved across `resolve-slots` reruns (missing fields
seeded, existing values kept verbatim) and folds directly into the fixed tracked baseline at
optimize time with no Base-stat derivation.

Top-level structure:

```toml
character = "Thalya"
class = "Lore-master"
level = 160

[InnateStats]
# Extracted by in-game plugin; probably inaccurate. Strip your gear, let all buffs expire, and
# write the correct values here.
Might              = 5300
Agility            = 2650
Vitality           = 10200
Will               = 7950
Fate               = 4000

[VirtueInnateStats]
# Virtue-passive masteries. This assumes you have all of them maxed. If you don't, you can go look
# at what your actual mastery passives are and correct the number here.
PhysicalMastery    = 9275
TacticalMastery    = 9275
```

After that, the format per item is:

```toml
[[item]]
slot               = "Head"
name               = "Forgotten Elvish Healer's Hood"
builds             = []
CriticalRating     = 12345
# ...all 13 tracked stats, canonical order...
TacticalMitigation = 0
# ...then the 6 raw Base stats (Armour last)...
Might              = 0
Agility            = 0
Vitality           = 0
Will               = 0
Fate               = 0
Armour             = 0
[item.EssenceTotals]
CriticalRating     = 0
# ...same 19 keys: 13 tracked stats then 6 Base stats (Armour last)...
Armour             = 0
```

`gearReady.toml` is the canonical hand-edited file. Each item has an attached
`[item.EssenceTotals]` child table for user-maintained per-item essence overlays.
The loader immediately adds those values to the base item stats and discards the
base-vs-essence separation in the runtime model. Unknown stat keys in either the
base item block or `EssenceTotals` are hard errors; omitted stats are treated as
zero. Raw Base stats are carried separately from tracked stats and are never
added raw to any tracked total; at optimize time they are derived into
tracked-stat contributions per class (per-product `f64::ceil()` rounding — see
`docs/lgo_reference_stats.md`). The two
`[VirtueInnateStats]` values (`PhysicalMastery`, `TacticalMastery`) fold
into the fixed tracked baseline directly, with no Base-stat derivation.
After Base derivation, a tracked-stat link pass
(`base_stats::link_doc`) adds each map's Tactical Mastery into its Outgoing
Healing (×1, class-independent; see "Tracked-stat links" in
`docs/lgo_reference_stats.md`) — never hand-enter the TM-derived Outgoing
Healing. The pre-optimization pipeline for the gear file is derive → link.
Virtues are not part of that pipeline: `VirtuesDb::candidates` derives and
links every Virtue in `data/lgo_virtues.json` independently (its Base stats
through the same class coefficients, then the TM → OH link), and the optimizer
picks five of them jointly with the gear. The report's projected raw Base-stat
pool includes the chosen Virtues' Base stats.

### Multi-value stat entries

A stat value in an `[[item]]` block or `[item.EssenceTotals]` may be either a
single integer or a non-empty TOML array of integers (e.g.
`CriticalRating = [4917, 3222]`, one element per socket). The effective value
is the sum; readers get the sum, but `resolve-slots` preserves the array
**verbatim** (internal whitespace, multi-line layout, and trailing comments
included) so the user keeps seeing the per-socket breakdown —
`insert_canonical_stats` carries the existing node forward rather than
rebuilding it. `[InnateStats]` stays integer-only (the block is generated from
the plugin export). Everything else — empty array, float, string, bool,
datetime, inline table, nested or mixed array — is a hard error naming the
item and key. A sum of zero is omitted from the runtime stat maps like an
integer zero. A side effect of carrying the existing node forward: a
hand-typed integer's *spelling* also survives `resolve-slots` — `1_000`,
`+100`, or `0x64` stay as written instead of being normalised to `1000` /
`100` (TOML parses them to the same value, so `optimize` is unaffected). This
is intentional and idempotent; do not "fix" it back to normalisation, because
rebuilding the node would break the merge-idempotency invariant for any user
who typed such a value.

### Stat-line alignment (canonical, enforced)

Every stat assignment line in `gearReady.toml` — the 13 tracked stats and the
6 Base stats, in `[[item]]` blocks, `[item.EssenceTotals]`, and
`[InnateStats]` (five Base stats there; Armour omitted) — plus the two lines in
`[VirtueInnateStats]`,
is written with its `=` at column 20 (key padded to width 19). This is
normalized, not preserved: `resolve-slots` re-aligns spacing on every
resolve/merge regardless of incoming decor, so hand-edited spacing does not
survive, while values and comments do. Any change that lets non-conforming
spacing survive a merge will break the merge-idempotency invariant (output
decor feeds the next run's input decor).

### `two_handed` generated metadata

Two-handed `Main-hand` items carry `two_handed = true` between `name` and the
stat block:

```toml
[[item]]
slot       = "Main-hand"
name       = "Example Greatsword"
two_handed = true
# ...stats and [item.EssenceTotals] as usual...
```

- **Source of truth:** the `precludedSlots` attribute in `data/items.xml`
  (present exactly on `MAIN_HAND` items that block `OFF_HAND`). `build-db`
  emits `two_handed: true` into `data/lgo_items.json`, and `resolve-slots`
  carries it into `gearReady.toml`. `optimize` never reads the items DB —
  the TOML flag is its only source.
- **Generated, not hand-edited:** on every merge, `resolve-slots` refreshes
  the flag from the DB for items the DB knows (adding it or removing a stale
  one) while still preserving hand-edited stats/essence totals. For items
  *not* in the DB (legendary/renamed), a user-provided `two_handed = true`
  is preserved.
- The flag is omitted unless true; missing means false. It must never appear
  under `[item.EssenceTotals]`.
- **Optimizer effect:** `MainHand` + `OffHand` form one combined search pool
  of legal hand configurations; a two-handed main hand only ever pairs with
  an empty off-hand, which suppresses real off-hand candidates structurally.
  When the chosen main hand is two-handed, the report renders the off-hand
  line as `(2-handed item)` instead of an empty-slot placeholder.

### `either_hand` generated metadata

Items usable in either hand carry `either_hand = true` between `name` and the
stat block, while keeping their slot as `Off-hand`:

```toml
[[item]]
slot        = "Off-hand"
name        = "Example Versatile Mace"
either_hand = true
# ...stats and [item.EssenceTotals] as usual...
```

- **Modeled as a flag, not a slot:** an Either-hand item still occupies the
  Main-hand or Off-hand slot in a gear set; there is no "Either-hand slot" and
  the 19-slot `Slot` enum is unchanged. `two_handed` and `either_hand` are
  mutually exclusive on real items.
- **Source of truth:** the `EITHER_HAND` slot value in `data/items.xml`.
  `build-db` maps such items to `Slot::OffHand` and emits `either_hand: true`
  into `data/lgo_items.json`; `resolve-slots` carries it into `gearReady.toml`.
  It follows the same generated/refresh/preserve rules as `two_handed`: it is
  refreshed from the DB for DB-known items and preserved verbatim for unknown
  (legendary/renamed) items, omitted unless true, and rejected under
  `[item.EssenceTotals]`.
- **Optimizer effect:** Either-hand items are eligible in both hand positions
  (main and off). A single owned instance fills only one hand; two owned
  copies may dual-wield. Real items are required for a hand position: the
  empty placeholder is offered only when that position has no eligible real
  item, and a real item wins any exact tie against the placeholder.

### `builds` user-maintained Build Precedence tags

Every `[[item]]` carries a `builds` array of quoted build names after `name`
and any hand flags, before the stat block:

```toml
[[item]]
slot               = "Finger"
name               = "Example Ring"
builds             = ["Healer", "Tank"]
# ...stats and [item.EssenceTotals] as usual...
```

- **User data, never generated:** the bookmarklet and the items DB know
  nothing about tags. `resolve-slots` writes `builds = []` for new items, fills
  in a missing list on existing items, and otherwise preserves the user's list
  verbatim (entries, internal formatting, comments) through ordinary merges
  and accepted `--force` overwrites, including "yes to all". Tags never
  influence duplicate-copy pairing or whether `--force` prompts.
- **Parsing:** a missing `builds` and `builds = []` both mean "no preference".
  Anything other than an array of non-blank strings is an error naming the
  item; `builds` under `[item.EssenceTotals]` is an unknown key.
- **Matching:** the run's build name is the saved build's stored name for
  `--build`, or the name being saved for `--save-build` (also on its first
  run). Matching is ASCII-case-insensitive; a repeated name counts once.
  `--build` and `--save-build` cannot be combined. Runs without a build name
  ignore every tag, and a tag for some *other* build is not a penalty.
- **Precedence comes before every stat goal.** Within each gear pool, the
  optimizer keeps only the legal choices holding the most tagged owned copies
  and lets the ordinary stat search choose among them. A tagged item is worn
  even if an untagged item would have met a goal it misses; the miss is
  reported normally, and the optimizer never falls back to recover a goal.
  When no candidate in a pool is tagged, the pool is untouched (all items
  compete normally).
- **Per pool:** single slots keep only the tagged items if any exist.
  Wrist/Finger/Ear keep their two-distinct-copies rule: one tagged copy pairs
  with the best legal untagged partner (the second slot is never left empty
  when an item could fill it), and a legal pair of two tagged copies beats
  pairs with one. The two hands are ranked together over legal configurations:
  a two-handed weapon counts once, empty placeholders count zero, a tagged
  two-hander and a tagged shield can never be worn together, ties in the tag
  count go to stats, and a legal configuration with two tagged copies beats
  either. Virtues are never tagged.

If any slot's candidate pool is empty, the optimizer does not halt; the report
shows a `NO ITEMS` placeholder for that slot (a safety net for bad input).

### Outcome-typed comments emitted by the bookmarklet

The bookmarklet annotates each `[[item]]` with an outcome-typed comment when resolution wasn't a
clean direct hit. Five forms exist:

```
# AUTO-PICKED highest-item-level variant: Item:Foo (Item Level 563)
# UNRESOLVED: multiple wiki variants exist — you should hand-edit stats
# UNRESOLVED: wiki page has no Item Tooltip (likely legendary) — you should hand-edit stats
# UNRESOLVED: no wiki page found — you should hand-edit stats
# UNRESOLVED: fetch error — retry or you should hand-edit stats
```

See Bug 7 / Bug 9 for the rationale. The downstream `resolve-slots` step preserves these comments
via `toml_edit`.

### Formatting decisions (now handled by `resolve-slots`)

- Group `[[item]]` entries by slot, in canonical `Slot::all()` order.
- Insert a visible divider comment between slot groups.

The bookmarklet emits items in fetch order; `resolve-slots` re-groups them.

---

## 6. General Guidelines

- Assume the developer's level of knowledge is about that of a second-year computer-science student:
knowledgeable, but not professional-level.
- There exists no need for any kind of backward compatibility. Ever. Just don't even bring it up.
No.
- There exists no need for any kind of MacOS or Linux compatibility. Ever. Just don't even bring it
up. No. This is a Windows-only product.
- The user base for this will be tiny. Likely no more than 40 people.
- This is not a commercial product. No one has any financial interest or risk in this project.
- While the documentation is a good thing, and we *will* continue to maintain it, keep in mind that
only one person will ever read it.

---

## 7. Honest tool / methodology notes for the agent

- Do not attempt to launch a coding agent yourself. The reason for this is that you are unable to
reliably dictate a choice of model used to perform the coding tasks. Instead, provide a prompt for
an agent to *the user* in the form of a tilde-delimited, literal-markdown text block. The user will
copy-paste that prompt into an agent of his own choosing.
- Consider the user's level of technical expertise to be somewhere between that of a novice and a
second-year college computer-science student: Knowledgeable, but not a fully-trained engineer. Keep
this in mind when guaging how and how much to explain things.
- The `bing-search` tool returns LLM-summarized results, not raw page content. It is the **wrong
instrument** for "what does this wiki template actually say." For wiki source, ask the user to open
the page in a browser and view source.
- `data/items.xml` is too large for the code-search index (~384 KB threshold) and too large for
`getfile` to be useful. To inspect it, ask the user to paste a representative snippet.
- `data/lgo_items.json` (~5 MB) is at the edge of `getfile`'s comfort zone. The first ~125 entries
are reliably retrievable via `getfile`, which is plenty for schema verification. For deeper
questions (collisions, counts, name lookups), ask the user to run a `grep` / `Select-String` command
locally and paste the output.
- `SSG_U25_LuaDocumentation/*.html` files are UTF-16 with BOM. Pulling several into chat blows past
the model's context window and causes mid-session amnesia. **Do not ingest them in chat — hard
rule.**
- Slot strings, stat names, and TOML field formatting must round-trip exactly through
`parse_slot_display` and the canonical 13-tracked / 6-Base stat lists. Do not invent or paraphrase.
- Filename discovery for `lgo_<character>_gearStats.toml` and `lgo_<character>_gearReady.toml` is
case-insensitive on the character segment, and directory discovery of `<CharacterName>_Gear` folders
is likewise case-insensitive on both the character segment and the `_Gear` suffix. On Windows, names
differing only by case are the same file/folder, so case-only "collisions" are not a real runtime
condition in LGO's target environment.
- The bookmarklet does **not** trust or parse the wiki's free-text `slot=` / slot-bearing `type=`
vocabulary. It always writes `slot = "Unknown"` and leaves slot resolution to `resolve-slots` and
`data/lgo_items.json`.
- **The in-game Turbine plugin API cannot distinguish player-crafted items from non-crafted items.**
Verified empirically via a temporary `/lgo probe` subcommand (since removed) that dumped every
callable on `Item` and `ItemInfo`. Don't waste a session re-investigating this — crafted-item
handling lives in the bookmarklet (see Bug 9).
- **`GetDescription()` on `ItemInfo` returns `<string table error; tableDID [...] token [...]>` for
*all* gear items** on the current client. This is a long-standing wiki-side or engine-side
string-table failure, not something the plugin can fix. The probe confirmed it succeeds for non-gear
items (e.g. fireworks) but fails uniformly across gear.
- **`info.__implementation` is engine-private userdata:** no enumerable metatable methods, no
addressable fields. Don't try to use it.
- **`showSaveFilePicker()` requires a *fresh* user activation.** The bookmarklet's original click is
consumed by the multi-second wiki fetch loop, so the Save TOML... button is necessary — calling the
picker after `await` boundaries throws `SecurityError`. The Blob/`<a download>` fallback path has
the same activation requirement. Verified empirically; don't try to "auto-save" without a button.
- When the agent finds itself unsure what was previously decided, **ask the user** rather than
reconstructing from inference. Reconstruction from inference is what produced the speculative
"Cloakroom of Dol Amroth" episode in earlier sessions; the user's tolerance for it is low and
rightly so.
- **`toml_edit` serializes top-level tables by internal `position` index, not map insertion order.**
`doc.remove(key)` + `doc.insert(key, ...)` does NOT move a table in the rendered output. To relocate
a table you must call `set_position()` on it *and* renumber its sibling tables consistently (see
`reorder_resolved_header_before_items` in `src/slot_resolver.rs`, and Bug 10 in
`docs/BUG_HISTORY.md`). Note `push_group` renumbers every `[[item]]` table to `0..n` — any header
table must be positioned relative to that. Root-level *values* (`character`, `class`, `level`) are
unaffected; they always render before all tables. The generated header tables are pinned to fixed
positions: `[InnateStats]` 0, `[VirtueInnateStats]` 1, `[[item]]` tables from 2.
- **`gearReady.toml` is both output and next-run input.** Any layout/decor bug in the merge path
compounds across runs (each run's output seeds the next run's parse positions), producing drift that
convincingly masquerades as a race condition or nondeterminism. It never is — re-running from an
identical file snapshot reproduces byte-identically. Diagnose by diffing consecutive outputs, and
guard with bit-identical idempotency tests (modulo the `# gearReady.toml updated:` timestamp line).
- **The Copilot coding agent cannot push to an existing PR's branch from a new task.** A new task
always branches from `main` — a prompt instruction to "work on branch X" will be garbled into a
fresh branch off `main`, silently producing code against the wrong base (this burned a full agent
run as PR #54). To amend an existing agent PR, comment on that PR mentioning `@copilot` instead of
starting a new task.
- **CI now runs these gates automatically. A green check is expected and a red X on your own PR
means to fix it.
- **"ItemInfo:GetCategory() maps 1:1 to slot for armour, but returns a single Jewelry (49) category
for all Ear/Finger/Wrist/Neck/Pocket items, and weapon categories encode type not hand. Per-family
overflow bucketing in the Lua plugin is therefore impossible for the slots that matter. Verified
empirically 2026-08 via a temporary slot probe (since removed)."
- **The bookmarklet must never contain `//` line comments — block comments (`/* */`) only.** The
harness serializes `runBookmarklet.toString()` into a `javascript:` URL; browsers collapse newlines
in bookmark URLs, so a single `//` comments out the entire remainder of the script and the
bookmarklet silently fails to parse. Every existing comment in the file is a block comment for this
reason.
- **Turbine `Save()` writes table keys in `pairs()` order, which is unspecified.** Never assume a
key is first or last in a `.plugindata` file; parse structurally.
- **`data/lgo_virtues.json` stat keys must exactly match a `TRACKED_STATS` or `BASE_STATS` key**
(see `src/stat.rs`); `src/virtues.rs::parse_canonical_stat_key` matches JSON keys exactly with no
aliasing, and a dedicated test (`virtues::tests::default_virtue_data_stat_keys_are_all_canonical`)
enforces this against the real file.
- **Tests must not snapshot user-maintained data or user-facing text.** `data/*.json` values are
corrected by hand whenever in-game numbers change, and comment/note wording is edited freely, so a
test that copies either breaks on routine edits while nothing is wrong. Assert structure instead
(keys present, counts, values `> 0`), and reference the production constant rather than a copied
string — e.g. `slot_resolver::INNATE_STATS_NOTE` / `VIRTUE_INNATE_NOTE` (both `pub` so integration
tests can import them) and `virtues::VIRTUE_INNATE_DEFAULT`. Literal values chosen by the test
itself (fixture inputs, hand-edit values) are fine.
- **After any edit to `bookmarklet/lgo_bookmarklet.html`, the user must reload the harness page and
re-drag the link to the bookmarks bar.** The bookmarks-bar copy is a snapshot of the generated URL;
editing the file does nothing to already-installed bookmarks. When debugging "my edit had no
effect," check this first.
- **Cloudflare challenges on lotro-wiki.com can return HTTP 200 with an HTML interstitial body, not
a 403.** `resp.ok` checks do NOT detect them; only attempting `resp.json()` does. This produced the
"first run speeds through and everything is a fetch-error" symptom (Bug 10). The bookmarklet's
warm-up probe therefore verifies the body parses as JSON (`j && j.query`), not just the status code.
- **`base_stats::TRACKED_LINKS` entries must use tracked stats (`TRACKED_STATS`) for both source and
target, and integer coefficients only.** A non-integer coefficient re-opens the per-source vs.
whole-total rounding question and must be decided explicitly (and documented in
`lgo_reference_stats.md`) before being added.
- **The Virtue family is exempt from any per-slot candidate cap** because its pool is the whole
`data/lgo_virtues.json` (21 Virtues → C(21,5) = 20,349 raw 5-sets). Tractability comes from three
layers, in order: the ≥5-dominators pre-filter (a Virtue may be dropped iff at least five *other*
Virtues each weakly dominate it on every goal stat — the sound k-subset analogue of single-candidate
dominance; dropping a Virtue with fewer dominators is unsound), the ordinary `dominance_filter` on
the resulting 5-combination super-candidates, and branch-and-bound with the Virtue pool placed
**last**, where it is bounded *per candidate* (prune only if every real Virtue set loses) rather
than by per-goal maxima — a per-goal-max over 74 five-sets is a fantasy set thousands of points
better than any real one, and bounding the Virtue pool that way made the Uniform benchmark fail to
complete at N = 8 (Bug 16). Under `BENCHMARK_GOALS` the real pool shrinks to 12 survivors → 792
combos → 74 super-candidates. Distinctness is structural (strictly increasing index order), never a
search-time check, and there is deliberately no way to pin a Virtue.
- **LGO does not distinguish equipped items from chest items.** The plugin merges both sources into
one flat `names` list; nothing downstream knows or cares which source an item came from, and nothing
should be added that does. The craft-tool (19) and bridle (21) paperdoll slots are skipped at read
time; that is a slot filter, not an equipped-item rule.
- **Cloud-agent tasks launched from Copilot Chat pick their own model regardless of the chat's
model; to control the model, launch from github.com/copilot/agents and select it explicitly.**

---

## 8. Character context (test data)

- Character: **Thalya**
- Class: **Lore-master**
- Base stats: Might 5300, Agility 2650, Vitality 10200, Will 7950, Fate 4000.
- Plugindata fixture: `TestData/lgo_Thalya_gearNames_<time stamp>.plugindata` — fresh in-game plugin
export (input for the bookmarklet).
- Bookmarklet-output fixture: `TestData/lgo_Thalya_gearStats.toml` — historical 66-item TOML fixture
used by `tests/resolve_slots_integration.rs`. It intentionally contains a mix of canonical slots,
`slot = "Unknown"` entries, and pre-Bug-2-fix wiki-vocabulary slots like `"Shoulder"` and `"Gloves"`
so the resolver still exercises name-based slot canonicalisation against legacy input.
- Canonical-gear fixture: `TestData/lgo_Thalya_gearReady.toml` — already-resolved gear file (input
for `optimize`). Every item carries an empty `builds = []` list (no Build Precedence tags).

---

## 9. Likely next features

- Improve the 'scrap-gear' feature.

---

## 10. Deferred work (don't lose track of these)

These are known, decided-but-not-urgent items. Do **not** silently fold them into other PRs; track
and address explicitly.

- Per-item `ceil()` on derived stats may over-count versus the game's single rounding of a
fractional total; unverified, low priority.
- **Bookmarklet test harness.** The bookmarklet currently has no automated tests. Adding one would
mean introducing a JS test runner and mocking `fetch()` of the wiki API. Decision: don't bother
unless a regression slips through manual testing badly enough to make it worth the setup cost.
- **Hand-edit preservation across re-runs:** implemented via preserve-by-default merge in
`resolve-slots`. The `[__user_edits__]` design from `docs/Merge Coding Prompt.txt` and `docs/User
Story & Hand-Edit-Tracking Approach.txt` was rejected in favour of the simpler preserve-by-default
model. Those two design docs are now historical.
- **Rename detection.** The merge step matches items by NFC-normalized name. If the wiki renames an
item between exports, the merge will treat the renamed item as a removal-and-add pair rather than
the same item, silently dropping the user's hand-edits. Accepted risk; revisit if it becomes a real
problem.

---

Bug 11 write-up moved to `docs/BUG_HISTORY.md`.
