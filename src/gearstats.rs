//! TOML gear stats file reader.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::gear::{parse_slot_display, GearItem, BUILDS_KEY};
use crate::stat::{Stat, BASE_STATS, INNATE_BASE_STATS, TRACKED_STATS};
use crate::virtues::{VIRTUE_INNATE_FIELDS, VIRTUE_INNATE_TABLE_KEY};

const ESSENCE_TOTALS_KEY: &str = "EssenceTotals";
/// The parsed contents of a gear stats TOML file, including any top-level
/// metadata and the list of items.
#[derive(Debug)]
pub struct GearDoc {
    /// Character name, if present as `character = "..."` at top level.
    pub character: Option<String>,
    /// Character class, if present as `class = "..."` at top level.
    pub class: Option<String>,
    /// Character level, if present as `level = <int>` at top level. Generated
    /// from the plugin export by `resolve-slots`.
    pub level: Option<u32>,
    /// Fixed tracked-stat totals present before item optimization begins.
    /// `[InnateStats]` no longer contributes tracked stats directly; this map
    /// is populated by `[VirtueInnateStats]` and by Base-stat derivation
    /// during the optimize pre-pass. Virtues themselves are *not* fixed: the
    /// optimizer chooses them alongside gear.
    pub innate_stats: HashMap<Stat, i64>,
    /// The five raw Base-stat values from top-level `[InnateStats]`
    /// (Might/Agility/Vitality/Will/Fate). Derivation inputs only: the
    /// optimize path converts them into tracked-stat contributions via
    /// per-class coefficients before optimization.
    pub innate_base_stats: HashMap<Stat, i64>,
    /// Parsed gear items from `[[item]]` entries.
    pub items: Vec<DocItem>,
}

/// One `[[item]]` entry as read from the TOML: the optimizer-facing item plus
/// its raw Base-stat values, kept apart from the tracked-stat map so Base
/// stats can never leak raw into any tracked total.
#[derive(Debug)]
pub struct DocItem {
    /// The optimizer-facing item (tracked stats only).
    pub item: GearItem,
    /// Raw Base-stat values from the item block, with `[item.EssenceTotals]`
    /// base values merged in — derivation inputs for the optimize pre-pass.
    pub base_stats: HashMap<Stat, i64>,
}

/// Parse a TOML gear stats file back into a `GearDoc` carrying top-level
/// metadata (`character`, `class`) and a list of items.
///
/// Only non-zero stat values are stored in each item's stats map,
/// consistent with how the optimizer treats missing stats as 0.
pub fn read_stats_file(path: &Path) -> Result<GearDoc, String> {
    let src = fs::read_to_string(path)
        .map_err(|e| format!("Cannot read gear stats file {}: {}", path.display(), e))?;

    let doc: toml::Value = src
        .parse()
        .map_err(|e| format!("Malformed TOML in {}: {}", path.display(), e))?;

    let table = doc
        .as_table()
        .ok_or_else(|| "Gear stats file must contain a TOML table".to_string())?;
    for key in table.keys() {
        if ![
            "character",
            "class",
            "level",
            "InnateStats",
            VIRTUE_INNATE_TABLE_KEY,
            "item",
        ]
        .contains(&key.as_str())
        {
            return Err(format!("Unknown top-level key `{}`.", key));
        }
    }

    let items_arr = doc
        .get("item")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("No [[item]] entries found in {}", path.display()))?;

    let mut items = Vec::new();

    for (idx, entry) in items_arr.iter().enumerate() {
        let entry_table = entry
            .as_table()
            .ok_or_else(|| format!("[[item]] #{} must be a TOML table", idx + 1))?;
        let slot_str = entry_table
            .get("slot")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("[[item]] #{} missing 'slot'", idx + 1))?;

        let name = entry_table
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("[[item]] #{} missing 'name'", idx + 1))?
            .to_string();

        validate_item_keys(entry_table, &name)?;

        let two_handed = match entry_table.get("two_handed") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                format!(
                    "Key `two_handed` for item `{}` must be a boolean (true/false).",
                    name
                )
            })?,
        };

        let either_hand = match entry_table.get("either_hand") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                format!(
                    "Key `either_hand` for item `{}` must be a boolean (true/false).",
                    name
                )
            })?,
        };

        let builds = read_item_builds(entry_table, &name)?;

        if let Some(essence_table) = entry_table
            .get(ESSENCE_TOTALS_KEY)
            .and_then(|value| value.as_table())
        {
            validate_essence_keys(essence_table, &name)?;
        }

        let slot = match parse_slot_display(slot_str) {
            Some(s) => s,
            None => {
                // "Unknown" is the bookmarklet's explicit marker for items it
                // couldn't resolve (no wiki page, disambiguation, etc.).
                // These are dropped silently because the user already saw the
                // UNRESOLVED/AUTO-PICKED comment in the TOML; no extra noise.
                // Any other unrecognised string (e.g. "Bridle", "tool") gets a
                // warning so the user knows the item was skipped.
                if slot_str != "Unknown" {
                    eprintln!(
                        "Warning: skipping \"{}\": slot \"{}\" is not optimizer-relevant",
                        name, slot_str
                    );
                }
                continue;
            }
        };

        let item_label = format!("`item` for item `{}`", name);
        let essence_label = format!("`{}` for item `{}`", ESSENCE_TOTALS_KEY, name);
        let mut stats = read_stats_map(entry_table, TRACKED_STATS, &item_label, true)?;
        let mut base_stats = read_stats_map(entry_table, BASE_STATS, &item_label, true)?;
        if let Some(essence_totals) = entry_table.get(ESSENCE_TOTALS_KEY) {
            let essence_table = essence_totals.as_table().ok_or_else(|| {
                format!(
                    "`{}` for item `{}` must be a TOML table",
                    ESSENCE_TOTALS_KEY, name
                )
            })?;
            for (stat, value) in read_stats_map(essence_table, TRACKED_STATS, &essence_label, true)?
            {
                *stats.entry(stat).or_insert(0) += value;
            }
            for (stat, value) in read_stats_map(essence_table, BASE_STATS, &essence_label, true)? {
                *base_stats.entry(stat).or_insert(0) += value;
            }
            // Runtime item stat maps store only non-zero effective totals; if
            // base and essence values cancel out, absence still means zero.
            stats.retain(|_, value| *value != 0);
            base_stats.retain(|_, value| *value != 0);
        }

        items.push(DocItem {
            item: GearItem {
                name,
                slot,
                two_handed,
                either_hand,
                builds,
                stats,
            },
            base_stats,
        });
    }

    let character = doc
        .get("character")
        .and_then(|v| v.as_str())
        .map(String::from);
    let class = doc.get("class").and_then(|v| v.as_str()).map(String::from);
    if let Some(innate) = doc.get("InnateStats") {
        let innate_table = innate
            .as_table()
            .ok_or_else(|| "`InnateStats` must be a TOML table".to_string())?;
        validate_innate_keys(innate_table)?;
    }
    let mut innate_stats = HashMap::new();
    if let Some(virtue_innate) = doc.get(VIRTUE_INNATE_TABLE_KEY) {
        let virtue_innate_table = virtue_innate
            .as_table()
            .ok_or_else(|| format!("`{}` must be a TOML table", VIRTUE_INNATE_TABLE_KEY))?;
        validate_virtue_innate_keys(virtue_innate_table)?;
        // Virtue-passive masteries fold into the fixed tracked baseline
        // directly — no Base-stat derivation. Integer-only, like
        // `[InnateStats]`.
        for (stat, value) in read_virtue_innate_stats(virtue_innate_table)? {
            *innate_stats.entry(stat).or_insert(0) += value;
        }
        innate_stats.retain(|_, value| *value != 0);
    }
    // `[InnateStats]` holds only the five plugin-exported Base stats. Armour is
    // a Base stat too, but it never appears innately (omitted = zero), so the
    // innate base-stat map is read against `INNATE_BASE_STATS`, not `BASE_STATS`.
    let innate_base_stats = read_innate_stats(&doc, INNATE_BASE_STATS)?;
    let level = read_level(&doc)?;

    Ok(GearDoc {
        character,
        class,
        level,
        innate_stats,
        innate_base_stats,
        items,
    })
}

/// Read the generated top-level `level` value. Absent ⇒ `None`; present but
/// not a non-negative integer ⇒ hard error (the value is generated, so a
/// wrong type means the user hand-edited something they shouldn't have).
fn read_level(doc: &toml::Value) -> Result<Option<u32>, String> {
    let Some(value) = doc.get("level") else {
        return Ok(None);
    };
    let Some(level) = value.as_integer() else {
        return Err(format!(
            "Invalid value for `level`: found {}; `level` must be a non-negative integer.",
            value.type_str()
        ));
    };
    u32::try_from(level).map(Some).map_err(|_| {
        format!("Invalid value for `level`: {level} is out of range; `level` must be a non-negative integer.")
    })
}

fn read_innate_stats(
    doc: &toml::Value,
    keys: &[(Stat, &str)],
) -> Result<HashMap<Stat, i64>, String> {
    let Some(table) = doc.get("InnateStats").and_then(|v| v.as_table()) else {
        return Ok(HashMap::new());
    };
    read_stats_map(table, keys, "`InnateStats`", false)
}

/// Convert one stat value to its effective `i64`: an integer passes through;
/// a non-empty array of integers sums (the multi-value essence/tracery entry
/// form); anything else is a hard error naming the item and key. A silent
/// zero for a wrong-typed value would destroy user data on the next merge —
/// "missing" and "wrong type" must never be conflated (Bug 13).
fn stat_value_to_i64(
    value: &toml::Value,
    item_label: &str,
    key: &str,
    allow_array: bool,
) -> Result<i64, String> {
    match value {
        toml::Value::Integer(n) => Ok(*n),
        toml::Value::Array(_) if !allow_array => Err(format!(
            "Invalid value for stat `{}` in {}: arrays are not allowed in `[InnateStats]` because the block is generated from the plugin export; use a single integer.",
            key, item_label
        )),
        toml::Value::Array(elements) => {
            if elements.is_empty() {
                return Err(format!(
                    "Invalid value for stat `{}` in {}: an empty array `[]` is ambiguous — delete the entry or write 0.",
                    key, item_label
                ));
            }
            let mut sum: i64 = 0;
            for element in elements {
                let toml::Value::Integer(n) = element else {
                    return Err(format!(
                        "Invalid value for stat `{}` in {}: array elements must all be integers, found {}.",
                        key,
                        item_label,
                        element.type_str()
                    ));
                };
                sum = sum.checked_add(*n).ok_or_else(|| {
                    format!(
                        "Invalid value for stat `{}` in {}: array sum overflows a 64-bit integer.",
                        key, item_label
                    )
                })?;
            }
            Ok(sum)
        }
        other => Err(format!(
            "Invalid value for stat `{}` in {}: found {}; a stat value must be a single integer or a non-empty array of integers (e.g. [4917, 3222]).",
            key,
            item_label,
            other.type_str()
        )),
    }
}

/// Read the non-zero values for `keys` (a `(Stat, TOML key)` table such as
/// `TRACKED_STATS` or `BASE_STATS`) out of a TOML table. Arrays sum to their
/// effective value (and a zero sum is omitted like an integer zero); invalid
/// value types are hard errors via `stat_value_to_i64`.
fn read_stats_map(
    table: &toml::value::Table,
    keys: &[(Stat, &str)],
    item_label: &str,
    allow_array: bool,
) -> Result<HashMap<Stat, i64>, String> {
    let mut stats = HashMap::new();
    for (stat, key) in keys {
        if let Some(val) = table.get(*key) {
            let val = stat_value_to_i64(val, item_label, key, allow_array)?;
            if val != 0 {
                stats.insert(*stat, val);
            }
        }
    }
    Ok(stats)
}

fn is_tracked_stat_key(key: &str) -> bool {
    TRACKED_STATS.iter().any(|(_, stat_key)| *stat_key == key)
}

fn is_base_stat_key(key: &str) -> bool {
    BASE_STATS.iter().any(|(_, stat_key)| *stat_key == key)
}

/// A key allowed in `[InnateStats]`: only the five plugin-exported Base stats.
/// Armour is a Base stat but is never innate (omitted = zero), so it is NOT
/// allowed here even though it is a valid Base stat elsewhere.
fn is_innate_base_stat_key(key: &str) -> bool {
    INNATE_BASE_STATS
        .iter()
        .any(|(_, stat_key)| *stat_key == key)
}

/// A key allowed in `[[item]]` and `[item.EssenceTotals]`: the 13 tracked
/// stats plus the six raw Base stats the resolver passes through (Armour
/// included). Anything else is a typo and must hard-error rather than silently
/// dropping user data.
fn is_allowed_stat_key(key: &str) -> bool {
    is_tracked_stat_key(key) || is_base_stat_key(key)
}

fn validate_item_keys(table: &toml::value::Table, item_name: &str) -> Result<(), String> {
    for key in table.keys() {
        if key == "slot"
            || key == "name"
            || key == "two_handed"
            || key == "either_hand"
            || key == BUILDS_KEY
            || key == ESSENCE_TOTALS_KEY
            || is_allowed_stat_key(key)
        {
            continue;
        }
        return Err(format!(
            "Unknown stat key `{}` in `item` for item `{}`.",
            key, item_name
        ));
    }
    Ok(())
}

/// Read an item's user-maintained Build Precedence list. Missing and `[]`
/// both mean "no preference". Anything other than an array of non-blank
/// strings is a hard error naming the item, so a typo can never silently
/// drop a preference.
fn read_item_builds(table: &toml::value::Table, item_name: &str) -> Result<Vec<String>, String> {
    let Some(value) = table.get(BUILDS_KEY) else {
        return Ok(Vec::new());
    };
    let array = value.as_array().ok_or_else(|| {
        format!(
            "Key `{}` for item `{}` must be an array of quoted build names (e.g. `builds = [\"Healer\"]`), found a {}.",
            BUILDS_KEY,
            item_name,
            value.type_str()
        )
    })?;
    let mut builds = Vec::with_capacity(array.len());
    for element in array {
        let Some(build_name) = element.as_str() else {
            return Err(format!(
                "Key `{}` for item `{}` must contain only quoted build names, found a {}.",
                BUILDS_KEY,
                item_name,
                element.type_str()
            ));
        };
        if build_name.trim().is_empty() {
            return Err(format!(
                "Key `{}` for item `{}` contains a blank build name.",
                BUILDS_KEY, item_name
            ));
        }
        builds.push(build_name.to_string());
    }
    Ok(builds)
}

fn validate_essence_keys(table: &toml::value::Table, item_name: &str) -> Result<(), String> {
    for key in table.keys() {
        if is_allowed_stat_key(key) {
            continue;
        }
        return Err(format!(
            "Unknown stat key `{}` in `EssenceTotals` for item `{}`.",
            key, item_name
        ));
    }
    Ok(())
}

fn validate_innate_keys(table: &toml::value::Table) -> Result<(), String> {
    for key in table.keys() {
        if is_innate_base_stat_key(key) {
            continue;
        }
        return Err(format!(
            "Invalid key `{}` in `InnateStats`; `[InnateStats]` may contain only raw Base stats: Might, Agility, Vitality, Will, Fate. Fixed tracked-stat sources belong in `[VirtueInnateStats]`; Virtues are chosen by the optimizer.",
            key
        ));
    }
    Ok(())
}

fn validate_virtue_innate_keys(table: &toml::value::Table) -> Result<(), String> {
    for key in table.keys() {
        if VIRTUE_INNATE_FIELDS
            .iter()
            .any(|(_, field_key)| *field_key == key.as_str())
        {
            continue;
        }
        return Err(format!(
            "Unknown key `{}` in `{}`.",
            key, VIRTUE_INNATE_TABLE_KEY
        ));
    }
    Ok(())
}

/// Read the two `[VirtueInnateStats]` values into a tracked-stat map. The block
/// is user-maintained but integer-only, like `[InnateStats]`: arrays (or any
/// other non-integer value) are hard errors rather than multi-value entries.
fn read_virtue_innate_stats(table: &toml::value::Table) -> Result<HashMap<Stat, i64>, String> {
    let label = format!("`{}`", VIRTUE_INNATE_TABLE_KEY);
    read_stats_map(table, &VIRTUE_INNATE_FIELDS, &label, false)
}

/// Scan `dir` for a file whose name matches `<prefix><X><suffix>` where
/// `X` equals `char_segment` case-insensitively (ASCII).  The prefix and
/// suffix are also matched case-insensitively so that user-typed or
/// Windows-filesystem-typed filenames are handled uniformly.
///
/// Returns:
/// - `Ok(Some(path))` — exactly one match (the on-disk path, preserving
///   whatever casing the filesystem has)
/// - `Ok(None)` — no match
/// - `Err(msg)` — two or more matches (collision); message names both files
///   and tells the user what to do
fn find_case_insensitive_char_file(
    dir: &Path,
    prefix: &str,
    char_segment: &str,
    suffix: &str,
) -> Result<Option<PathBuf>, String> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let suffix_lower = suffix.to_ascii_lowercase();
    let char_lower = char_segment.to_ascii_lowercase();

    let matches: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("Cannot read directory {}: {}", dir.display(), e))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = match p.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => return false,
            };
            let name_lower = name.to_ascii_lowercase();
            if !name_lower.starts_with(&prefix_lower) || !name_lower.ends_with(&suffix_lower) {
                return false;
            }
            let mid_start = prefix_lower.len();
            let mid_end = name_lower.len() - suffix_lower.len();
            if mid_start > mid_end {
                return false;
            }
            name_lower[mid_start..mid_end] == char_lower
        })
        .collect();

    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.into_iter().next().unwrap())),
        _ => {
            let mut names: Vec<String> = matches
                .iter()
                .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
                .collect();
            names.sort();
            Err(format!(
                "ambiguous character-name files found: {} — please delete one",
                names.join(", ")
            ))
        }
    }
}

/// Find a `lgo_<X>_gearReady.toml` file in `dir` where `X` matches `character`
/// case-insensitively.  Used by both the optimizer and the resolver.
///
/// Returns `Ok(Some(path))`, `Ok(None)`, or `Err(collision_message)`.
pub fn find_canonical_gear_file(dir: &Path, character: &str) -> Result<Option<PathBuf>, String> {
    find_case_insensitive_char_file(dir, "lgo_", character, "_gearReady.toml")
}

/// Find the bookmarklet output for `character` (`lgo_<X>_gearStats.toml`),
/// matched case-insensitively on both prefix/suffix and character segment.
///
/// The resolver reads this file *exactly* — no scanning over other patterns,
/// no lex-latest fallback.
///
/// Returns `Ok(Some(path))`, `Ok(None)`, or `Err(collision_message)`.
pub fn find_bookmarklet_output(dir: &Path, character: &str) -> Result<Option<PathBuf>, String> {
    find_case_insensitive_char_file(dir, "lgo_", character, "_gearStats.toml")
}

/// Find a `lgo_<X>_builds.toml` file in `dir` where `X` matches `character`
/// case-insensitively.
pub fn find_builds_file(dir: &Path, character: &str) -> Result<Option<PathBuf>, String> {
    find_case_insensitive_char_file(dir, "lgo_", character, "_builds.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lgo_gearstats_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn find_bookmarklet_output_returns_exact_filename() {
        let dir = make_test_dir();

        // Decoy lgo_stats_*.toml — must NOT be returned.
        std::fs::write(dir.join("lgo_stats_Thalya_20260101_000000.toml"), "").expect("write decoy");
        assert!(
            find_bookmarklet_output(&dir, "Thalya")
                .expect("no error")
                .is_none(),
            "decoy timestamped file must not be picked up"
        );

        let target = dir.join("lgo_Thalya_gearStats.toml");
        std::fs::write(&target, "").expect("write target");
        assert_eq!(
            find_bookmarklet_output(&dir, "Thalya").expect("no error"),
            Some(target)
        );

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    // ── New case-insensitive tests ────────────────────────────────────────────

    #[test]
    fn find_canonical_gear_file_case_insensitive_lowercase() {
        let dir = make_test_dir();
        let f = dir.join("lgo_thalya_gearReady.toml");
        std::fs::write(&f, "").expect("write file");

        let found = find_canonical_gear_file(&dir, "Thalya")
            .expect("no error")
            .expect("must find file");
        assert_eq!(found, f);

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    #[test]
    fn find_canonical_gear_file_case_insensitive_uppercase() {
        let dir = make_test_dir();
        let f = dir.join("lgo_THALYA_gearReady.toml");
        std::fs::write(&f, "").expect("write file");

        let found = find_canonical_gear_file(&dir, "thalya")
            .expect("no error")
            .expect("must find file");
        assert_eq!(found, f);

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    #[test]
    fn find_bookmarklet_output_finds_lowercase_stats_file_for_mixed_case_query() {
        let dir = make_test_dir();
        let f = dir.join("lgo_thalya_gearStats.toml");
        std::fs::write(&f, "").expect("write file");

        let found = find_bookmarklet_output(&dir, "Thalya")
            .expect("no error")
            .expect("must find file");
        assert_eq!(found, f);

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    #[test]
    fn find_bookmarklet_output_finds_mixed_case_stats_file_for_lowercase_query() {
        let dir = make_test_dir();
        let f = dir.join("lgo_Thalya_gearStats.toml");
        std::fs::write(&f, "").expect("write file");

        let found = find_bookmarklet_output(&dir, "thalya")
            .expect("no error")
            .expect("must find file");
        assert_eq!(found, f);

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    #[test]
    fn find_builds_file_is_case_insensitive() {
        let dir = make_test_dir();
        let f = dir.join("lgo_THALYA_builds.toml");
        std::fs::write(&f, "").expect("write file");

        let found = find_builds_file(&dir, "thalya")
            .expect("no error")
            .expect("must find file");
        assert_eq!(found, f);

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }

    // ── read_stats_file: non-canonical slot handling ──────────────────────────

    #[test]
    fn read_stats_file_silently_skips_unknown_slot() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Good Helm"

[[item]]
slot = "Unknown"
name = "Mystery Item"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(
            result.items.len(),
            1,
            "Unknown slot must be silently skipped"
        );
        assert_eq!(result.items[0].item.slot, crate::gear::Slot::Head);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_skips_bridle_slot_with_warning() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Good Helm"

[[item]]
slot = "Bridle"
name = "Scholar's Light Bridle"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(result.items.len(), 1, "Bridle slot must be skipped");
        assert_eq!(result.items[0].item.slot, crate::gear::Slot::Head);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_skips_tool_slot_variants() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Good Helm"

[[item]]
slot = "tool"
name = "Craft Tool A"

[[item]]
slot = "Tool"
name = "Craft Tool B"

[[item]]
slot = "Craft Tool"
name = "Craft Tool C"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(
            result.items.len(),
            1,
            "all tool slot variants must be skipped"
        );
        assert_eq!(result.items[0].item.slot, crate::gear::Slot::Head);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_parses_all_19_canonical_slots() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let mut toml = String::new();
        for slot in crate::gear::Slot::all() {
            toml.push_str(&format!(
                "\n[[item]]\nslot = \"{}\"\nname = \"Item for {}\"\n",
                slot, slot
            ));
        }
        // Add one Unknown and one Bridle — both must be skipped.
        toml.push_str("\n[[item]]\nslot = \"Unknown\"\nname = \"Mystery\"\n");
        toml.push_str("\n[[item]]\nslot = \"Bridle\"\nname = \"A Bridle\"\n");
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(
            result.items.len(),
            crate::gear::Slot::all().count(),
            "all internal slots' external display strings must parse; Unknown and Bridle must be skipped"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_rejects_legacy_numbered_pooled_slots() {
        assert!(parse_slot_display("Wrist (1)").is_none());
        assert!(parse_slot_display("Wrist (2)").is_none());
        assert!(parse_slot_display("Finger (1)").is_none());
        assert!(parse_slot_display("Finger (2)").is_none());
        assert!(parse_slot_display("Ear (1)").is_none());
        assert!(parse_slot_display("Ear (2)").is_none());
    }

    #[test]
    fn read_stats_file_errors_on_missing_name() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = "[[item]]\nslot = \"Head\"\n";
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path);
        assert!(result.is_err(), "missing name must return Err");
        assert!(
            result.unwrap_err().contains("missing 'name'"),
            "error must mention missing 'name'"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_extracts_character_and_class() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
character          = "Thalya"
class              = "Lore-master"

[[item]]
slot = "Head"
name = "Test Helm"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let doc = read_stats_file(&path).expect("must return Ok");
        assert_eq!(doc.character.as_deref(), Some("Thalya"));
        assert_eq!(doc.class.as_deref(), Some("Lore-master"));
        assert!(doc.innate_stats.is_empty());
        assert_eq!(doc.items.len(), 1);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_returns_none_for_absent_metadata() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = "[[item]]\nslot = \"Head\"\nname = \"Test Helm\"\n";
        std::fs::write(&path, toml).expect("write toml");
        let doc = read_stats_file(&path).expect("must return Ok");
        assert!(
            doc.character.is_none(),
            "character must be None when absent"
        );
        assert!(doc.class.is_none(), "class must be None when absent");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_rejects_removed_virtues_block_as_unknown_key() {
        // `[Virtues]` is gone: the optimizer chooses Virtues. A file that
        // still carries the block hits the ordinary unknown-top-level-key
        // hard error — no tolerant parsing, no migration.
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[Virtues]
Virtue1 = "Wisdom"

[[item]]
slot = "Head"
name = "Test Helm"
"#;
        std::fs::write(&path, toml).expect("write toml");

        let err = read_stats_file(&path).expect_err("[Virtues] must be rejected");
        assert_eq!(err, "Unknown top-level key `Virtues`.");

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_merges_full_essence_totals() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Essenced Helm"
CriticalRating = 100
Finesse = 10
[item.EssenceTotals]
CriticalRating = 25
Finesse = 5
"#;
        std::fs::write(&path, toml).expect("write toml");
        let doc = read_stats_file(&path).expect("must parse");
        assert_eq!(doc.items[0].item.stat(&Stat::CriticalRating), 125);
        assert_eq!(doc.items[0].item.stat(&Stat::Finesse), 15);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_treats_missing_essence_totals_as_zero() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Plain Helm"
CriticalRating = 100
"#;
        std::fs::write(&path, toml).expect("write toml");
        let doc = read_stats_file(&path).expect("must parse");
        assert_eq!(doc.items[0].item.stat(&Stat::CriticalRating), 100);
        assert_eq!(doc.items[0].item.stat(&Stat::Finesse), 0);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_treats_partial_essence_totals_as_zero_for_omissions() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Partly Essenced Helm"
CriticalRating = 100
[item.EssenceTotals]
Finesse = 5
"#;
        std::fs::write(&path, toml).expect("write toml");
        let doc = read_stats_file(&path).expect("must parse");
        assert_eq!(doc.items[0].item.stat(&Stat::CriticalRating), 100);
        assert_eq!(doc.items[0].item.stat(&Stat::Finesse), 5);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_errors_on_unknown_essence_key() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Typo Helm"
[item.EssenceTotals]
# Deliberately misspelled to verify unknown essence stat keys are hard errors.
CritcalRating = 25
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("unknown essence key must fail");
        assert!(err.contains("CritcalRating"));
        assert!(err.contains("EssenceTotals"));
        assert!(err.contains("Typo Helm"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_errors_on_unknown_base_item_key() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Typo Helm"
# Deliberately misspelled to verify unknown base stat keys are hard errors.
CritcalRating = 25
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("unknown base key must fail");
        assert!(err.contains("CritcalRating"));
        assert!(err.contains("item"));
        assert!(err.contains("Typo Helm"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_accepts_base_stat_keys_in_all_three_locations() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[InnateStats]
Might = 5300
Agility = 2650
Vitality = 10200
Will = 7950
Fate = 4000

[[item]]
slot = "Head"
name = "Base Stat Helm"
CriticalRating = 100
Might = 9
Vitality = 3434
[item.EssenceTotals]
Finesse = 5
Will = 12
"#;
        std::fs::write(&path, toml).expect("write toml");
        let doc = read_stats_file(&path).expect("base stat keys must be accepted");
        // Base values are carried in the separate base-stat maps, never in
        // any tracked total: item stat maps and innate stats stay tracked-only.
        assert_eq!(doc.items[0].item.stat(&Stat::CriticalRating), 100);
        assert_eq!(doc.items[0].item.stat(&Stat::Finesse), 5);
        assert!(!doc.items[0].item.stats.contains_key(&Stat::Might));
        assert!(!doc.items[0].item.stats.contains_key(&Stat::Vitality));
        assert!(!doc.items[0].item.stats.contains_key(&Stat::Will));
        assert_eq!(doc.items[0].base_stats.get(&Stat::Might), Some(&9));
        assert_eq!(doc.items[0].base_stats.get(&Stat::Vitality), Some(&3434));
        // EssenceTotals base values merge into the item's base-stat map.
        assert_eq!(doc.items[0].base_stats.get(&Stat::Will), Some(&12));
        assert!(doc.innate_stats.is_empty());
        assert_eq!(doc.innate_base_stats.get(&Stat::Might), Some(&5300));
        assert_eq!(doc.innate_base_stats.get(&Stat::Agility), Some(&2650));
        assert_eq!(doc.innate_base_stats.get(&Stat::Vitality), Some(&10200));
        assert_eq!(doc.innate_base_stats.get(&Stat::Will), Some(&7950));
        assert_eq!(doc.innate_base_stats.get(&Stat::Fate), Some(&4000));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_rejects_tracked_stats_in_innate_stats_and_points_to_virtue_innate() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[InnateStats]
Might = 5300
CriticalRating = 100

[[item]]
slot = "Head"
name = "Test Helm"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("tracked InnateStats key must fail");
        for needle in [
            "CriticalRating",
            "InnateStats",
            "raw Base stats",
            "Might",
            "Agility",
            "Vitality",
            "Will",
            "Fate",
            "VirtueInnateStats",
        ] {
            assert!(
                err.contains(needle),
                "error must mention {needle:?}; got: {err}"
            );
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_folds_virtue_innate_stats_into_innate_stats() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[VirtueInnateStats]
PhysicalMastery    = 9275
TacticalMastery    = 5000

[[item]]
slot = "Head"
name = "Test Helm"
"#;
        std::fs::write(&path, toml).expect("write toml");

        let doc = read_stats_file(&path).expect("must return Ok");
        assert_eq!(doc.innate_stats.get(&Stat::PhysicalMastery), Some(&9275));
        assert_eq!(doc.innate_stats.get(&Stat::TacticalMastery), Some(&5000));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_errors_on_unknown_virtue_innate_key() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[VirtueInnateStats]
PhysicalMastery    = 9275
Might = 100

[[item]]
slot = "Head"
name = "Test Helm"
"#;
        std::fs::write(&path, toml).expect("write toml");

        let err = read_stats_file(&path).expect_err("unknown VirtueInnateStats key must fail");
        assert!(err.contains("Might"), "error must name the key: {err}");
        assert!(
            err.contains("VirtueInnateStats"),
            "error must name the block: {err}"
        );

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_absent_virtue_innate_block_contributes_nothing() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Test Helm"
"#;
        std::fs::write(&path, toml).expect("write toml");

        let doc = read_stats_file(&path).expect("must return Ok");
        assert!(!doc.innate_stats.contains_key(&Stat::PhysicalMastery));
        assert!(!doc.innate_stats.contains_key(&Stat::TacticalMastery));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_errors_on_genuinely_unknown_key_next_to_base_stats() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Head"
name = "Wise Helm"
Might = 9
Wisdom = 42
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("unknown key must fail even beside base keys");
        assert!(err.contains("Wisdom"));
        assert!(err.contains("Wise Helm"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    // ── two_handed parsing ─────────────────────────────────────────────────────

    #[test]
    fn read_stats_file_parses_two_handed_true() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Main-hand"
name = "Example Greatsword"
two_handed = true
CriticalRating = 100
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(result.items.len(), 1);
        assert!(result.items[0].item.two_handed);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_missing_two_handed_defaults_false() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Main-hand"
name = "Example Dagger"
CriticalRating = 100
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(result.items.len(), 1);
        assert!(!result.items[0].item.two_handed);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_errors_on_non_bool_two_handed() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Main-hand"
name = "Example Greatsword"
two_handed = "yes"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("non-bool two_handed must fail");
        assert!(err.contains("two_handed"));
        assert!(err.contains("Example Greatsword"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_rejects_two_handed_under_essence_totals() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Main-hand"
name = "Example Greatsword"
[item.EssenceTotals]
two_handed = true
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("two_handed under EssenceTotals must fail");
        assert!(err.contains("two_handed"));
        assert!(err.contains("EssenceTotals"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    // ── either_hand parsing ────────────────────────────────────────────────────

    #[test]
    fn read_stats_file_parses_either_hand_true() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Off-hand"
name = "Example Rune-stone"
either_hand = true
CriticalRating = 100
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(result.items.len(), 1);
        assert!(result.items[0].item.either_hand);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_missing_either_hand_defaults_false() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Off-hand"
name = "Example Shield"
CriticalRating = 100
"#;
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path).expect("must return Ok");
        assert_eq!(result.items.len(), 1);
        assert!(!result.items[0].item.either_hand);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_errors_on_non_bool_either_hand() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Off-hand"
name = "Example Rune-stone"
either_hand = "yes"
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("non-bool either_hand must fail");
        assert!(err.contains("either_hand"));
        assert!(err.contains("Example Rune-stone"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn read_stats_file_rejects_either_hand_under_essence_totals() {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        let toml = r#"
[[item]]
slot = "Off-hand"
name = "Example Rune-stone"
[item.EssenceTotals]
either_hand = true
"#;
        std::fs::write(&path, toml).expect("write toml");
        let err = read_stats_file(&path).expect_err("either_hand under EssenceTotals must fail");
        assert!(err.contains("either_hand"));
        assert!(err.contains("EssenceTotals"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    // ── Build Precedence `builds` lists ───────────────────────────────────────

    #[test]
    fn read_stats_file_parses_builds_lists() {
        let doc = read_toml_str(
            r#"
[[item]]
slot = "Head"
name = "Tagged Helm"
builds = [
  "Healer",   # main spec
  "Tank Build",
]
TacticalMastery = 10

[[item]]
slot = "Chest"
name = "Empty Chest"
builds = []

[[item]]
slot = "Legs"
name = "Untagged Legs"
"#,
        )
        .expect("builds lists must parse");
        assert_eq!(doc.items[0].item.builds, vec!["Healer", "Tank Build"]);
        assert_eq!(
            doc.items[0].item.stats.get(&Stat::TacticalMastery),
            Some(&10)
        );
        assert!(doc.items[1].item.builds.is_empty());
        assert!(doc.items[2].item.builds.is_empty());
    }

    #[test]
    fn read_stats_file_rejects_invalid_builds_naming_the_item() {
        for (value, expected) in [
            (r#""Healer""#, "must be an array"),
            ("true", "must be an array"),
            (r#"["Healer", 3]"#, "only quoted build names"),
            (r#"[["Healer"]]"#, "only quoted build names"),
            (r#"["Healer", "  "]"#, "blank build name"),
            (r#"[""]"#, "blank build name"),
        ] {
            let err = read_toml_str(&format!(
                "[[item]]\nslot = \"Head\"\nname = \"Bad Helm\"\nbuilds = {value}\n"
            ))
            .expect_err("invalid builds must fail");
            assert!(err.contains("builds"), "{value}: {err}");
            assert!(err.contains("Bad Helm"), "{value}: {err}");
            assert!(err.contains(expected), "{value}: {err}");
        }
    }

    #[test]
    fn read_stats_file_validates_builds_even_on_skipped_slots() {
        let err = read_toml_str(
            "[[item]]\nslot = \"Unknown\"\nname = \"Mystery Item\"\nbuilds = \"Healer\"\n",
        )
        .expect_err("invalid builds on a skipped item must still fail");
        assert!(err.contains("Mystery Item"));
    }

    #[test]
    fn read_stats_file_rejects_builds_under_essence_totals() {
        let err = read_toml_str(
            "[[item]]\nslot = \"Head\"\nname = \"Test Helm\"\n[item.EssenceTotals]\nbuilds = [\"Healer\"]\n",
        )
        .expect_err("builds under EssenceTotals must fail");
        assert!(err.contains("builds"));
        assert!(err.contains("EssenceTotals"));
    }

    // ── Multi-value stat entries (arrays sum on read) ─────────────────────────

    fn read_toml_str(toml: &str) -> Result<GearDoc, String> {
        let dir = make_test_dir();
        let path = dir.join("test.toml");
        std::fs::write(&path, toml).expect("write toml");
        let result = read_stats_file(&path);
        std::fs::remove_dir_all(&dir).expect("cleanup");
        result
    }

    #[test]
    fn removed_stats_are_unknown_item_and_essence_keys() {
        for key in ["Morale", "Power", "ml", "pw"] {
            for (table, header) in [("item", ""), ("EssenceTotals", "[item.EssenceTotals]\n")] {
                for value in ["0", "100", "[10, 20]"] {
                    let source = format!(
                        "[[item]]\nslot = \"Head\"\nname = \"Test Helm\"\n{}{} = {}\n",
                        header, key, value
                    );
                    let err = read_toml_str(&source).expect_err("removed key must fail");
                    assert_eq!(
                        err,
                        format!(
                            "Unknown stat key `{}` in `{}` for item `Test Helm`.",
                            key, table
                        )
                    );
                }
            }
        }
    }

    #[test]
    fn skipped_slots_still_reject_unknown_essence_keys() {
        for slot in ["Unknown", "Bridle"] {
            for key in ["Morale", "Power", "CritcalRating"] {
                let source = format!(
                    "[[item]]\nslot = \"{}\"\nname = \"Skipped Item\"\n[item.EssenceTotals]\n{} = 0\n",
                    slot, key
                );
                let err = read_toml_str(&source).expect_err("unknown essence key must fail");
                assert_eq!(
                    err,
                    format!(
                        "Unknown stat key `{}` in `EssenceTotals` for item `Skipped Item`.",
                        key
                    )
                );
            }
        }
    }

    #[test]
    fn removed_stats_are_rejected_in_fixed_stat_tables() {
        for table in ["InnateStats", "VirtueInnateStats"] {
            for key in ["Morale", "Power"] {
                let source = format!(
                    "[{}]\n{} = 100\n[[item]]\nslot = \"Head\"\nname = \"Test Helm\"\n",
                    table, key
                );
                let err = read_toml_str(&source).expect_err("removed key must fail");
                assert!(err.contains(key), "{}", err);
                assert!(err.contains(table), "{}", err);
            }
        }
    }

    #[test]
    fn measured_stats_is_an_ordinary_unknown_top_level_key() {
        for key in ["MeasuredStats", "TypoTable"] {
            for block in [
                format!("[{}]\n", key),
                format!("[{}]\nMaxMorale = 100\nMaxPower = 50\nEquipped = []\n", key),
                format!("{} = 100\n", key),
            ] {
                let source = format!("{}[[item]]\nslot = \"Head\"\nname = \"Test Helm\"\n", block);
                let err = read_toml_str(&source).expect_err("unknown top-level key must fail");
                assert_eq!(err, format!("Unknown top-level key `{}`.", key));
            }
        }
    }

    #[test]
    fn array_stat_in_item_block_sums() {
        let doc = read_toml_str(
            r#"
[[item]]
slot = "Class Item"
name = "Encyclopedia of Fauna"
TacticalMastery = [6059, 6059, 6059, 6059]
"#,
        )
        .expect("must return Ok");
        assert_eq!(doc.items[0].item.stat(&Stat::TacticalMastery), 24236);
    }

    #[test]
    fn array_stat_in_essence_totals_sums_and_adds_to_base_block() {
        let doc = read_toml_str(
            r#"
[[item]]
slot = "Head"
name = "Test Helm"
CriticalRating = 1000
[item.EssenceTotals]
CriticalRating = [4917, 3222]
"#,
        )
        .expect("must return Ok");
        assert_eq!(doc.items[0].item.stat(&Stat::CriticalRating), 9139);
    }

    #[test]
    fn array_base_stat_lands_in_base_stats_not_tracked() {
        let doc = read_toml_str(
            r#"
[[item]]
slot = "Head"
name = "Test Helm"
Will = [3053, 1358]
"#,
        )
        .expect("must return Ok");
        assert_eq!(doc.items[0].base_stats.get(&Stat::Will), Some(&4411));
        assert!(
            doc.items[0].item.stats.is_empty(),
            "Base stats must never land in tracked stats"
        );
    }

    #[test]
    fn array_summing_to_zero_is_omitted_like_integer_zero() {
        let doc = read_toml_str(
            r#"
[[item]]
slot = "Head"
name = "Test Helm"
CriticalRating = [5, -5]
"#,
        )
        .expect("must return Ok");
        assert!(
            !doc.items[0].item.stats.contains_key(&Stat::CriticalRating),
            "zero-sum array must be omitted like an integer zero"
        );
    }

    #[test]
    fn invalid_stat_value_types_are_hard_errors_naming_item_and_key() {
        let cases = [
            ("float", "CriticalRating = 1.5"),
            ("string", "CriticalRating = \"12\""),
            ("bool", "CriticalRating = true"),
            ("empty array", "CriticalRating = []"),
            ("mixed array", "CriticalRating = [1, \"2\"]"),
            ("nested array", "CriticalRating = [[1], [2]]"),
        ];
        for (label, line) in cases {
            let toml = format!(
                "[[item]]\nslot = \"Head\"\nname = \"Test Helm\"\n{}\n",
                line
            );
            let err = read_toml_str(&toml).expect_err(&format!("{} must be a hard error", label));
            assert!(
                err.contains("Test Helm"),
                "{} error must name the item: {}",
                label,
                err
            );
            assert!(
                err.contains("CriticalRating"),
                "{} error must name the key: {}",
                label,
                err
            );
        }
    }

    #[test]
    fn array_sum_overflow_is_hard_error_naming_item_and_key() {
        let err = read_toml_str(
            r#"
[[item]]
slot = "Head"
name = "Test Helm"
CriticalRating = [9223372036854775807, 1]
"#,
        )
        .expect_err("array sum overflowing i64 must be a hard error");
        assert!(
            err.contains("Test Helm"),
            "error must name the item: {}",
            err
        );
        assert!(
            err.contains("CriticalRating"),
            "error must name the key: {}",
            err
        );
        assert!(
            err.contains("overflow"),
            "error must mention overflow: {}",
            err
        );
    }

    #[test]
    fn array_in_innate_stats_is_hard_error_mentioning_generated_block() {
        let err = read_toml_str(
            r#"
[[item]]
slot = "Head"
name = "Test Helm"

[InnateStats]
Might = [10, 20]
"#,
        )
        .expect_err("array in [InnateStats] must fail");
        assert!(err.contains("Might"), "error must name the key: {}", err);
        assert!(
            err.contains("generated"),
            "error must mention the block is generated: {}",
            err
        );
    }
}
