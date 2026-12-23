//! Integration tests for the Base-stat derivation pre-pass in the optimize
//! path: raw Base stats (innate and per item, essence values included) must
//! be converted into tracked-stat contributions via the per-class
//! coefficients in `data/base_stat_derivations.json` before candidates enter
//! the optimizer.

use std::collections::HashMap;
use std::path::Path;

use lgo::base_stats::BaseStatDerivations;
use lgo::gear::optimizer_candidate_key;
use lgo::gearstats::read_stats_file;
use lgo::optimizer::optimize;
use lgo::stat::{Stat, StatGoal};

mod common;

const THALYA_FIXTURE: &str = "TestData/lgo_Thalya_gearReady.toml";
const LORE_MASTER: &str = "Lore-master";

/// Real committed derivation table — used ONLY by the Category-3 ground-truth
/// test that verifies computed results against the real Thalya fixture.
fn load_derivations() -> BaseStatDerivations {
    // Integration tests run with CWD = crate root, matching the
    // working-directory convention `lgo optimize` uses at runtime.
    BaseStatDerivations::load_default().expect("data/base_stat_derivations.json must load")
}

/// Minimal synthetic derivation table the behaviour/logic tests own, so
/// updating the real coefficients never breaks them.
fn synthetic_derivations() -> BaseStatDerivations {
    BaseStatDerivations::from_json_str(common::DERIVATIONS_JSON, Path::new("synthetic"))
        .expect("synthetic derivations must parse")
}

fn tm_goal() -> Vec<StatGoal> {
    vec!["tm:0".parse::<StatGoal>().expect("tm:0 must parse")]
}

fn make_test_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lgo_base_stats_test_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn item_signature(item: &lgo::gear::GearItem) -> String {
    let mut stats: Vec<(String, i64)> = item
        .stats
        .iter()
        .map(|(stat, value)| (stat.to_string(), *value))
        .collect();
    stats.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    format!(
        "{}|{}|{}|{}|{:?}",
        item.slot, item.name, item.two_handed, item.either_hand, stats
    )
}

/// End-to-end over the Thalya fixture (Lore-master; innate Might 5300,
/// Agility 2650, Vitality 10200, Will 7950, Fate 4000): derived
/// contributions must be present in optimize totals, and the achieved
/// TacticalMastery for a `tm:0` goal must be far above the underived value.
/// The expected total is recomputed independently from the raw fixture
/// values — no magic numbers.
#[test]
fn thalya_fixture_optimize_totals_include_derived_contributions() {
    let fixture = Path::new(THALYA_FIXTURE);
    let derivations = load_derivations();
    let goals = tm_goal();

    // ── Underived run (raw tracked stats only, PR #57 mid-state) ────────────
    let raw_doc = read_stats_file(fixture).expect("fixture must parse");
    assert_eq!(raw_doc.class.as_deref(), Some(LORE_MASTER));
    let raw_resolved: HashMap<String, lgo::gear::GearItem> = raw_doc
        .items
        .iter()
        .enumerate()
        .map(|(idx, doc_item)| {
            (
                optimizer_candidate_key(idx, &doc_item.item),
                doc_item.item.clone(),
            )
        })
        .collect();
    let raw_keys: Vec<String> = raw_resolved.keys().cloned().collect();
    let underived = optimize(
        &raw_resolved,
        &raw_keys,
        &goals,
        &raw_doc.innate_stats,
        &[],
        None,
    );
    let tm_underived = underived.gear_set.total(&Stat::TacticalMastery);

    let innate_derived = derivations
        .derive_stats(LORE_MASTER, &raw_doc.innate_base_stats)
        .expect("innate derivation must succeed");
    let innate_derived_tm = innate_derived
        .get(&Stat::TacticalMastery)
        .copied()
        .unwrap_or(0);
    assert!(
        innate_derived_tm > 0,
        "fixture innate base stats must derive a TacticalMastery contribution"
    );

    // ── Derived run (this PR's optimize path) ────────────────────────────────
    let mut derived_doc = read_stats_file(fixture).expect("fixture must parse");
    derivations
        .derive_doc(LORE_MASTER, &mut derived_doc)
        .expect("derivation pre-pass must succeed");
    let mut tm_by_signature: HashMap<String, i64> = HashMap::new();
    for raw_doc_item in &raw_doc.items {
        let mut derived_item = raw_doc_item.item.clone();
        derivations
            .apply_derivations(
                LORE_MASTER,
                &raw_doc_item.base_stats,
                &mut derived_item.stats,
            )
            .expect("item derivation must succeed");
        let contribution = derived_item.stat(&Stat::TacticalMastery);
        if let Some(previous) = tm_by_signature.insert(item_signature(&derived_item), contribution)
        {
            assert_eq!(
                previous, contribution,
                "exact duplicate fixture items must stay equivalent after derivation"
            );
        }
    }
    let resolved: HashMap<String, lgo::gear::GearItem> = derived_doc
        .items
        .into_iter()
        .map(|doc_item| doc_item.item)
        .enumerate()
        .map(|(idx, item)| (optimizer_candidate_key(idx, &item), item))
        .collect();
    let keys: Vec<String> = resolved.keys().cloned().collect();
    let result = optimize(
        &resolved,
        &keys,
        &goals,
        &derived_doc.innate_stats,
        &[],
        None,
    );
    let tm_derived = result.gear_set.total(&Stat::TacticalMastery);

    // Recompute the expected total independently from the raw fixture: each
    // chosen item's contribution is its raw tracked TM plus its derived TM.
    // `[empty ...]` placeholders are absent from the maps and contribute 0.
    let innate_tracked_tm = derived_doc
        .innate_stats
        .get(&Stat::TacticalMastery)
        .copied()
        .unwrap_or(0);
    let expected_tm: i64 = innate_tracked_tm
        + result
            .gear_set
            .items
            .values()
            .map(|item| {
                tm_by_signature
                    .get(&item_signature(item))
                    .copied()
                    .expect("chosen item must map back to a derived fixture entry")
            })
            .sum::<i64>();
    assert_eq!(
        tm_derived, expected_tm,
        "optimize total must equal raw tracked TM plus derived contributions for the chosen build"
    );

    // Far above the underived value: at minimum the innate derivation alone
    // (a computed value, not a magic number) must separate the two runs.
    assert!(
        tm_derived >= tm_underived + innate_derived_tm,
        "derived TM total ({}) must exceed underived total ({}) by at least the innate derived contribution ({})",
        tm_derived,
        tm_underived,
        innate_derived_tm
    );
}

/// Innate base stats contribute on their own: with `[InnateStats]`
/// Will = 7950 and no stat-bearing items, a Lore-master's TacticalMastery
/// total must include the derived Will contribution.
#[test]
fn innate_base_stats_contribute_to_optimize_totals() {
    let dir = make_test_dir();
    let path = dir.join("test.toml");
    let toml = r#"
character = "Thalya"
class = "Lore-master"

[InnateStats]
Will = 7950

[[item]]
slot = "Head"
name = "Statless Helm"
"#;
    std::fs::write(&path, toml).expect("write toml");

    let derivations = synthetic_derivations();
    let mut doc = read_stats_file(&path).expect("must parse");
    derivations
        .derive_doc(LORE_MASTER, &mut doc)
        .expect("derivation pre-pass must succeed");

    let resolved: HashMap<String, lgo::gear::GearItem> = doc
        .items
        .into_iter()
        .map(|doc_item| doc_item.item)
        .enumerate()
        .map(|(idx, item)| (optimizer_candidate_key(idx, &item), item))
        .collect();
    let keys: Vec<String> = resolved.keys().cloned().collect();
    let result = optimize(&resolved, &keys, &tm_goal(), &doc.innate_stats, &[], None);

    // The innate Will must derive a TacticalMastery contribution. Compute the
    // expectation from the same synthetic table this test supplies.
    let expected = synthetic_derivations()
        .derive_stats(LORE_MASTER, &HashMap::from([(Stat::Will, 7950)]))
        .expect("synthetic derivation must succeed")
        .get(&Stat::TacticalMastery)
        .copied()
        .expect("Will must derive TacticalMastery in the synthetic table");
    assert!(expected > 0, "innate Will must derive TacticalMastery");
    assert_eq!(result.gear_set.total(&Stat::TacticalMastery), expected);

    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// An item carrying a raw `Armour` Base stat must derive into mitigation
/// tracked stats at optimize time: `Armour = N` yields `+N` PhysicalMitigation
/// and `+ceil(0.2 × N)` TacticalMitigation in the gear-set totals, with no raw
/// Armour key surviving in the tracked totals. Mirrors the innate-base test
/// but exercises the per-item derivation path. Uses N = 1001 to also pin the
/// per-product `ceil()` rule (ceil(200.2) = 201).
#[test]
fn item_armour_derives_mitigations_into_optimize_totals() {
    let dir = make_test_dir();
    let path = dir.join("test.toml");
    let toml = r#"
character = "Thalya"
class = "Lore-master"

[[item]]
slot = "Head"
name = "Armoured Helm"
Armour = 1001
"#;
    std::fs::write(&path, toml).expect("write toml");

    // Real committed coefficients: every class's Armour row is
    // PhysicalMitigation 1.0, TacticalMitigation 0.2.
    let derivations = load_derivations();
    let mut doc = read_stats_file(&path).expect("must parse");
    derivations
        .derive_doc(LORE_MASTER, &mut doc)
        .expect("derivation pre-pass must succeed");

    let resolved: HashMap<String, lgo::gear::GearItem> = doc
        .items
        .into_iter()
        .map(|doc_item| doc_item.item)
        .enumerate()
        .map(|(idx, item)| (optimizer_candidate_key(idx, &item), item))
        .collect();
    let keys: Vec<String> = resolved.keys().cloned().collect();
    let result = optimize(&resolved, &keys, &tm_goal(), &doc.innate_stats, &[], None);

    assert_eq!(result.gear_set.total(&Stat::PhysicalMitigation), 1001);
    assert_eq!(result.gear_set.total(&Stat::TacticalMitigation), 201);
    assert_eq!(
        result.gear_set.total(&Stat::Armor),
        0,
        "Armour is a derivation input and must never appear in tracked totals"
    );

    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// Base values entered in `[item.EssenceTotals]` (e.g. Might/Will
/// essences) must derive identically to the same value on the item itself.
#[test]
fn essence_base_values_derive_identically_to_item_base_values() {
    let dir = make_test_dir();

    let on_item = dir.join("on_item.toml");
    std::fs::write(
        &on_item,
        r#"
class = "Lore-master"

[[item]]
slot = "Head"
name = "Will Helm"
Will = 100
"#,
    )
    .expect("write toml");

    let in_essence = dir.join("in_essence.toml");
    std::fs::write(
        &in_essence,
        r#"
class = "Lore-master"

[[item]]
slot = "Head"
name = "Will Helm"
[item.EssenceTotals]
Will = 100
"#,
    )
    .expect("write toml");

    let derivations = synthetic_derivations();
    let mut doc_item = read_stats_file(&on_item).expect("must parse");
    let mut doc_essence = read_stats_file(&in_essence).expect("must parse");
    derivations
        .derive_doc(LORE_MASTER, &mut doc_item)
        .expect("derive item variant");
    derivations
        .derive_doc(LORE_MASTER, &mut doc_essence)
        .expect("derive essence variant");

    // Will derives a CriticalRating contribution in the synthetic table; the exact
    // value is derived from that table rather than a real fixture coefficient.
    let expected_crit = synthetic_derivations()
        .derive_stats(LORE_MASTER, &HashMap::from([(Stat::Will, 100)]))
        .expect("synthetic derivation must succeed")
        .get(&Stat::CriticalRating)
        .copied()
        .expect("Will must derive CriticalRating in the synthetic table");
    assert!(expected_crit > 0, "Will must derive CriticalRating");
    assert_eq!(
        doc_item.items[0].item.stat(&Stat::CriticalRating),
        expected_crit
    );
    assert_eq!(
        doc_item.items[0].item.stats, doc_essence.items[0].item.stats,
        "essence base values must derive identically to item base values"
    );

    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// The `base-stats` verb: raw innate Base stats plus the derived tracked
/// contributions, clearly labeled, without running an optimization. Uses a
/// synthetic gear doc and synthetic derivation table (via `LGO_HOME`), and
/// asserts shape/relational properties rather than real-fixture numbers.
#[test]
fn base_stats_verb_prints_raw_and_derived_sections() {
    let dir = make_test_dir();
    common::write_derivations(&dir.join("data"));

    // Synthetic innate base stats this test owns.
    let innate = [
        (Stat::Might, common::PLUGIN_MIGHT),
        (Stat::Agility, common::PLUGIN_AGILITY),
        (Stat::Vitality, common::PLUGIN_VITALITY),
        (Stat::Will, common::PLUGIN_WILL),
        (Stat::Fate, common::PLUGIN_FATE),
    ];
    let gear = dir.join("lgo_Tester_gearReady.toml");
    std::fs::write(
        &gear,
        format!(
            r#"character = "Tester"
class = "Lore-master"

[InnateStats]
Might              = {might}
Agility            = {agility}
Vitality           = {vitality}
Will               = {will}
Fate               = {fate}

[[item]]
slot = "Head"
name = "Statless Helm"
"#,
            might = common::PLUGIN_MIGHT,
            agility = common::PLUGIN_AGILITY,
            vitality = common::PLUGIN_VITALITY,
            will = common::PLUGIN_WILL,
            fate = common::PLUGIN_FATE,
        ),
    )
    .expect("write gear toml");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_lgo"))
        .args(["base-stats", "--file", &gear.display().to_string()])
        .current_dir(&dir)
        .env("LGO_HOME", &dir)
        .output()
        .expect("lgo base-stats must run");
    assert!(
        output.status.success(),
        "base-stats must exit 0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    let with_commas = |value: i64| -> String {
        format!("{}", value)
            .as_bytes()
            .rchunks(3)
            .rev()
            .map(|chunk| String::from_utf8_lossy(chunk).to_string())
            .collect::<Vec<_>>()
            .join(",")
    };

    assert!(stdout.contains("Character : Tester (Lore-master)"));
    // Raw section: the five Base stats with this test's own innate values.
    assert!(stdout.contains("derivation inputs only"));
    for (stat, value) in innate {
        assert!(
            stdout.contains(&stat.to_string()) && stdout.contains(&with_commas(value)),
            "raw section must list {} = {}; got:\n{}",
            stat,
            with_commas(value),
            stdout
        );
    }

    // Derived section: labeled as already included in optimize totals, with
    // values matching an independent derivation of this test's innate base
    // stats through the same synthetic table.
    assert!(stdout.contains("already included in optimize totals"));
    let derivations = synthetic_derivations();
    let innate_base: HashMap<Stat, i64> = innate.into_iter().collect();
    let derived = derivations
        .derive_stats(LORE_MASTER, &innate_base)
        .expect("innate derivation must succeed");
    assert!(
        !derived.is_empty(),
        "synthetic table must derive some tracked stats from the innate base stats"
    );
    for (stat, value) in &derived {
        assert!(
            stdout.contains(&with_commas(*value)),
            "derived section must list {} = {}; got:\n{}",
            stat,
            with_commas(*value),
            stdout
        );
    }
    // No optimization output.
    assert!(!stdout.contains("Recommended Item"));

    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// End-to-end tracked-stat link over the Thalya fixture: after Base
/// derivation, `link_doc` must raise Outgoing Healing by exactly the final
/// Tactical Mastery in the innate map and in every item map.
#[test]
fn thalya_fixture_link_pass_adds_tm_to_oh_for_innate_and_items() {
    let fixture = Path::new(THALYA_FIXTURE);
    let derivations = load_derivations();

    let mut doc = read_stats_file(fixture).expect("fixture must parse");
    derivations
        .derive_doc(LORE_MASTER, &mut doc)
        .expect("derivation pre-pass must succeed");
    let before_innate = doc.innate_stats.clone();
    let before_items: Vec<HashMap<Stat, i64>> = doc
        .items
        .iter()
        .map(|doc_item| doc_item.item.stats.clone())
        .collect();

    lgo::base_stats::link_doc(&mut doc);

    let oh = |m: &HashMap<Stat, i64>| m.get(&Stat::OutgoingHealing).copied().unwrap_or(0);
    let tm = |m: &HashMap<Stat, i64>| m.get(&Stat::TacticalMastery).copied().unwrap_or(0);

    assert!(tm(&doc.innate_stats) > 0, "innate TM must be positive");
    assert_eq!(tm(&doc.innate_stats), tm(&before_innate));
    assert_eq!(
        oh(&doc.innate_stats),
        oh(&before_innate) + tm(&doc.innate_stats)
    );

    let mut items_with_tm = 0;
    for (doc_item, before) in doc.items.iter().zip(&before_items) {
        let after = &doc_item.item.stats;
        assert_eq!(oh(after), oh(before) + tm(after), "{}", doc_item.item.name);
        if tm(after) != 0 {
            items_with_tm += 1;
        }
    }
    assert!(items_with_tm > 0, "fixture must have an item with TM");
}

/// The fixed baseline `lgo base-stats` prints is `innate_stats` after the
/// pre-pass. It must carry the `[VirtueInnateStats]` Tactical Mastery (which
/// the Base-only derived table never has) and the matching Outgoing Healing.
#[test]
fn thalya_fixture_fixed_baseline_includes_virtue_innate_tm_and_linked_oh() {
    let derivations = load_derivations();
    let mut doc = read_stats_file(Path::new(THALYA_FIXTURE)).expect("fixture must parse");
    // Before any derivation, `innate_stats` holds only the fixed
    // `[VirtueInnateStats]` values (the fixture carries its own, not the
    // 9275 default).
    let virtue_innate_tm = doc
        .innate_stats
        .get(&Stat::TacticalMastery)
        .copied()
        .unwrap_or(0);
    assert!(
        virtue_innate_tm > 0,
        "fixture must set VirtueInnateStats TM"
    );
    derivations
        .derive_doc(LORE_MASTER, &mut doc)
        .expect("derivation pre-pass must succeed");
    let pre_link_oh = doc
        .innate_stats
        .get(&Stat::OutgoingHealing)
        .copied()
        .unwrap_or(0);

    lgo::base_stats::link_doc(&mut doc);

    let tm = doc
        .innate_stats
        .get(&Stat::TacticalMastery)
        .copied()
        .unwrap_or(0);
    let oh = doc
        .innate_stats
        .get(&Stat::OutgoingHealing)
        .copied()
        .unwrap_or(0);
    assert!(
        tm >= virtue_innate_tm,
        "baseline TM must include [VirtueInnateStats] TM {}, got {}",
        virtue_innate_tm,
        tm
    );
    assert_eq!(oh, pre_link_oh + tm);

    let base_only = derivations
        .derive_stats(LORE_MASTER, &doc.innate_base_stats)
        .expect("innate derivation must succeed");
    assert!(
        tm > base_only.get(&Stat::TacticalMastery).copied().unwrap_or(0),
        "baseline TM must exceed the Base-only derived TM"
    );
}
