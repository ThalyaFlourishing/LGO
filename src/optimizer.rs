//! Gear set optimizer.
//!
//! Model guidance: high borrow-checker/algorithmic friction — see `docs/MODEL_GUIDANCE.md` before non-trivial edits.
//!
//! Implements the clamped-satisfaction objective from
//! `docs/07 - Locked Semantics and Rewrite Plan.md` §1.
//! The search is exact: candidates are first dominance-filtered within each
//! slot/family, then a branch-and-bound DFS returns the comparator-maximal
//! complete build. Only goal stats participate in search; all selected item
//! stats are retained for display.
//!
//! Virtues are a sixth kind of family: five slots sharing one candidate pool
//! (the whole `data/lgo_virtues.json`), chosen jointly with gear in the same
//! exact search. See [`build_virtue_pool`].

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::gear::{GearItem, GearSet, Slot, SlottedVirtue};
use crate::stat::{Stat, StatGoal};
use crate::virtues::{VirtueCandidate, VIRTUE_SLOT_COUNT};

// ── Public types ──────────────────────────────────────────────────────────────

/// The result returned by the optimizer.
#[derive(Debug)]
pub struct OptimizeResult {
    pub gear_set: GearSet,
    pub feasible: bool,
    /// For each goal stat that failed its minimum: (stat, minimum, achieved).
    pub failed_minima: Vec<(Stat, i64, i64)>,
    /// Warning messages (e.g. empty-slot placeholders).
    pub warnings: Vec<String>,
}

// ── Internal types ────────────────────────────────────────────────────────────

/// A resolved item ready for the optimizer: instance key, name, stats, and slot.
#[derive(Debug, Clone)]
struct Candidate {
    /// Stable per-owned-instance optimizer key; distinguishes duplicate items
    /// with the same display name and feeds the deterministic final tiebreak.
    key: String,
    name: String,
    stats: HashMap<Stat, i64>,
    original_slot: Slot,
    /// True for two-handed `MainHand` weapons: legal only with an empty
    /// off-hand in the combined hand pool. Sourced from `GearItem.two_handed`
    /// (the optimizer never consults the items DB directly).
    two_handed: bool,
    /// True for Either-hand items: equippable in either the `MainHand` or the
    /// `OffHand` position. Sourced from `GearItem.either_hand`. Such items are
    /// resolved with `original_slot == OffHand`; the flag adds main-hand
    /// eligibility inside `build_hand_choices`.
    either_hand: bool,
    /// True when this owned copy's `builds` list names the run's build
    /// (Build Precedence). Always false for unnamed runs and placeholders.
    preferred: bool,
    /// True for the structural empty-slot placeholders, which are not owned
    /// copies and so carry no instance identity into the result.
    placeholder: bool,
}

impl Candidate {
    fn stat(&self, s: &Stat) -> i64 {
        self.stats.get(s).copied().unwrap_or(0)
    }

    fn zero(name: impl Into<String>, slot: Slot) -> Self {
        let name = name.into();
        Candidate {
            key: format!("0000::{}::{}", slot, name),
            name,
            stats: HashMap::new(),
            original_slot: slot,
            two_handed: false,
            either_hand: false,
            preferred: false,
            placeholder: true,
        }
    }

    /// Owned copies tagged for the run's build that this candidate
    /// contributes: one for a preferred item (a two-handed weapon included),
    /// zero otherwise.
    fn precedence_count(&self) -> usize {
        usize::from(self.preferred)
    }
}

/// A "super-candidate" for a paired slot: holds the two constituent items
/// and their combined stats.
#[derive(Debug, Clone)]
struct PairCandidate {
    a: Candidate,
    b: Candidate,
    combined: HashMap<Stat, i64>,
}

impl PairCandidate {
    fn new(a: Candidate, b: Candidate) -> Self {
        let mut combined: HashMap<Stat, i64> = a.stats.clone();
        for (s, v) in &b.stats {
            *combined.entry(*s).or_insert(0) += v;
        }
        PairCandidate { a, b, combined }
    }

    fn stat(&self, s: &Stat) -> i64 {
        self.combined.get(s).copied().unwrap_or(0)
    }
}

/// A "super-candidate" for the combined hand pool: one legal
/// `MainHand` + `OffHand` configuration and its combined stats. Two-handed
/// main hands only ever appear here paired with the empty off-hand, which
/// is how off-hand suppression is enforced structurally rather than by a
/// search-time constraint.
#[derive(Debug, Clone)]
struct HandsCandidate {
    main: Candidate,
    off: Candidate,
    combined: HashMap<Stat, i64>,
}

impl HandsCandidate {
    fn new(main: Candidate, off: Candidate) -> Self {
        let mut combined: HashMap<Stat, i64> = main.stats.clone();
        for (s, v) in &off.stats {
            *combined.entry(*s).or_insert(0) += v;
        }
        HandsCandidate {
            main,
            off,
            combined,
        }
    }

    fn stat(&self, s: &Stat) -> i64 {
        self.combined.get(s).copied().unwrap_or(0)
    }
}

/// A "super-candidate" for the Virtue family: one set of exactly
/// [`VIRTUE_SLOT_COUNT`] distinct Virtues and its combined tracked stats.
/// Distinctness is structural — sets are only ever generated as
/// strictly-increasing index combinations (see [`build_virtue_sets`]), the
/// same way [`build_pairs`] never generates a self-pair.
#[derive(Debug, Clone)]
struct VirtueSetCandidate {
    picks: Vec<VirtueCandidate>,
    combined: HashMap<Stat, i64>,
}

impl VirtueSetCandidate {
    fn new(picks: Vec<VirtueCandidate>) -> Self {
        debug_assert_eq!(picks.len(), VIRTUE_SLOT_COUNT);
        let mut combined: HashMap<Stat, i64> = HashMap::new();
        for pick in &picks {
            for (s, v) in &pick.tracked {
                *combined.entry(*s).or_insert(0) += v;
            }
        }
        VirtueSetCandidate { picks, combined }
    }

    fn stat(&self, s: &Stat) -> i64 {
        self.combined.get(s).copied().unwrap_or(0)
    }
}

/// Instance key for a Virtue in the deterministic final tiebreak. Virtue
/// names are unique within the data file, so the name alone identifies one.
fn virtue_key(name: &str) -> String {
    format!("virtue::{name}")
}

#[derive(Debug, Clone)]
enum Choice {
    Single {
        slot: Slot,
        candidate: Candidate,
    },
    Pair {
        slot1: Slot,
        slot2: Slot,
        pair: PairCandidate,
    },
    /// One combined `MainHand` + `OffHand` configuration; slots are implied.
    Hands {
        hands: HandsCandidate,
    },
    /// One set of five distinct Virtues; there are no slots to name.
    Virtues {
        set: VirtueSetCandidate,
    },
}

impl Choice {
    fn stat(&self, stat: &Stat) -> i64 {
        match self {
            Choice::Single { candidate, .. } => candidate.stat(stat),
            Choice::Pair { pair, .. } => pair.stat(stat),
            Choice::Hands { hands } => hands.stat(stat),
            Choice::Virtues { set } => set.stat(stat),
        }
    }

    fn goal_totals(&self, goals: &[StatGoal]) -> Vec<i64> {
        goals.iter().map(|goal| self.stat(&goal.stat)).collect()
    }

    fn instance_keys(&self) -> Vec<String> {
        match self {
            Choice::Single { candidate, .. } => vec![candidate.key.clone()],
            Choice::Pair { pair, .. } => {
                let mut keys = vec![pair.a.key.clone(), pair.b.key.clone()];
                keys.sort();
                keys
            }
            Choice::Hands { hands } => {
                let mut keys = vec![hands.main.key.clone(), hands.off.key.clone()];
                keys.sort();
                keys
            }
            Choice::Virtues { set } => {
                let mut keys: Vec<String> = set
                    .picks
                    .iter()
                    .map(|pick| virtue_key(&pick.name))
                    .collect();
                keys.sort();
                keys
            }
        }
    }

    fn sort_key(&self) -> Vec<String> {
        self.instance_keys()
    }

    /// Build Precedence rank of this choice: the number of distinct owned
    /// copies in it that are tagged for the run's build. A pair or hand
    /// configuration can hold at most two; placeholders count zero.
    fn precedence_count(&self) -> usize {
        match self {
            Choice::Single { candidate, .. } => candidate.precedence_count(),
            Choice::Pair { pair, .. } => pair.a.precedence_count() + pair.b.precedence_count(),
            Choice::Hands { hands } => hands.main.precedence_count() + hands.off.precedence_count(),
            Choice::Virtues { .. } => 0,
        }
    }

    fn insert_into(&self, gear_set: &mut GearSet) {
        match self {
            Choice::Single { slot, candidate } => {
                insert_candidate(gear_set, candidate, *slot);
            }
            Choice::Pair { slot1, slot2, pair } => {
                let (item_for_slot1, item_for_slot2) =
                    if pair.a.original_slot == *slot1 && pair.b.original_slot == *slot2 {
                        (&pair.a, &pair.b)
                    } else if pair.a.original_slot == *slot2 && pair.b.original_slot == *slot1 {
                        (&pair.b, &pair.a)
                    } else {
                        (&pair.a, &pair.b)
                    };

                insert_candidate(gear_set, item_for_slot1, *slot1);
                insert_candidate(gear_set, item_for_slot2, *slot2);
            }
            Choice::Hands { hands } => {
                // A two-handed main hand carries the `[empty Off-hand]` zero
                // placeholder as its off component. The gear set stores that
                // placeholder as usual; the report renders the off-hand line
                // as `(2-handed item)` when the main hand is two-handed.
                insert_candidate(gear_set, &hands.main, Slot::MainHand);
                insert_candidate(gear_set, &hands.off, Slot::OffHand);
            }
            Choice::Virtues { set } => {
                gear_set.virtues = set
                    .picks
                    .iter()
                    .map(|pick| SlottedVirtue {
                        name: pick.name.clone(),
                        stats: pick.tracked.clone(),
                        base_stats: pick.base.clone(),
                    })
                    .collect();
            }
        }
    }
}

#[derive(Debug, Clone)]
struct SearchPool {
    choices: Vec<Choice>,
}

#[derive(Debug, Clone)]
struct SearchBuild {
    totals: Vec<i64>,
    tiebreak_key: Vec<String>,
    choices: Vec<Choice>,
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run the exact search over gear candidates plus the Virtue family.
///
/// `virtues` is the whole Virtue candidate pool (already class-derived and
/// linked by `VirtuesDb::candidates`). A non-empty pool must hold at least
/// [`VIRTUE_SLOT_COUNT`] entries — the `main.rs` layer enforces that with a
/// clear error before calling here, so the optimizer never substitutes a
/// placeholder. An **empty** slice means "no Virtue family" and is used only
/// by gear-only unit tests and the benchmark harness.
///
/// `build_precedence` is the run's build name (`--build` / `--save-build`),
/// or `None` for an unnamed run. When set, items whose `builds` list names it
/// take precedence over every stat goal inside their gear pool (see
/// [`retain_highest_precedence`]); `None` ignores all tags.
pub fn optimize(
    resolved: &HashMap<String, GearItem>,
    candidates: &[String],
    goals: &[StatGoal],
    innate_stats: &HashMap<Stat, i64>,
    virtues: &[VirtueCandidate],
    build_precedence: Option<&str>,
) -> OptimizeResult {
    let (mut pools, warnings) =
        build_search_pools(resolved, candidates, goals, true, build_precedence);
    if !virtues.is_empty() {
        // Appended last: the last pool is bounded per candidate in the
        // branch-and-bound (`DfsState::completion_can_beat`), which is what
        // keeps a pool of ~74 five-set super-candidates from inflating every
        // gear level's bound with a fantasy set (Bug 16).
        pools.push(build_virtue_pool(virtues, goals, true));
    }
    let innate_goal_totals = innate_goal_totals(innate_stats, goals);
    let best = exact_search(&pools, goals, &innate_goal_totals).unwrap_or_else(|| SearchBuild {
        totals: innate_goal_totals.clone(),
        tiebreak_key: Vec::new(),
        choices: Vec::new(),
    });

    let mut gear_set = GearSet::new(innate_stats.clone());
    for choice in &best.choices {
        choice.insert_into(&mut gear_set);
    }

    let failed_minima = failed_minima(&gear_set, goals);
    let feasible = failed_minima.is_empty();

    OptimizeResult {
        gear_set,
        feasible,
        failed_minima,
        warnings,
    }
}

// ── Objective comparator ─────────────────────────────────────────────────────

fn compare_builds(x_totals: &[i64], y_totals: &[i64], goals: &[StatGoal]) -> Ordering {
    debug_assert_eq!(x_totals.len(), goals.len());
    debug_assert_eq!(y_totals.len(), goals.len());

    for ((&x, &y), goal) in x_totals.iter().zip(y_totals).zip(goals) {
        let x_met = goal.minimum <= 0 || x >= goal.minimum;
        let y_met = goal.minimum <= 0 || y >= goal.minimum;
        match x_met.cmp(&y_met) {
            Ordering::Equal => {}
            non_equal => return non_equal,
        }
    }

    for ((&x, &y), goal) in x_totals.iter().zip(y_totals).zip(goals) {
        if goal.minimum <= 0 {
            continue;
        }
        match x.min(goal.minimum).cmp(&y.min(goal.minimum)) {
            Ordering::Equal => {}
            non_equal => return non_equal,
        }
    }

    for (&x, &y) in x_totals.iter().zip(y_totals) {
        match x.cmp(&y) {
            Ordering::Equal => {}
            non_equal => return non_equal,
        }
    }

    Ordering::Equal
}

fn compare_search_builds(x: &SearchBuild, y: &SearchBuild, goals: &[StatGoal]) -> Ordering {
    match compare_builds(&x.totals, &y.totals, goals) {
        // Earlier sorted instance keys win final ties. `cmp` returns Greater
        // when the right-hand key is later, so compare in reverse order.
        Ordering::Equal => y.tiebreak_key.cmp(&x.tiebreak_key),
        non_equal => non_equal,
    }
}

fn should_replace_best(
    candidate: &SearchBuild,
    best: Option<&SearchBuild>,
    goals: &[StatGoal],
) -> bool {
    best.is_none_or(|best_build| compare_search_builds(candidate, best_build, goals).is_gt())
}

// ── Exact production search ──────────────────────────────────────────────────

fn build_search_pools(
    resolved: &HashMap<String, GearItem>,
    candidates: &[String],
    goals: &[StatGoal],
    apply_dominance: bool,
    build_precedence: Option<&str>,
) -> (Vec<SearchPool>, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let mut pools: HashMap<Slot, Vec<Candidate>> = HashMap::new();

    let mut all_names: Vec<String> = candidates.to_vec();
    all_names.sort();

    for key in &all_names {
        let cached = match resolved.get(key) {
            Some(c) => c,
            None => continue,
        };
        let canonical = canonical_slot(cached.slot);
        let cand = Candidate {
            key: key.clone(),
            name: cached.name.clone(),
            stats: cached.stats.clone(),
            original_slot: cached.slot,
            two_handed: cached.two_handed,
            either_hand: cached.either_hand,
            preferred: build_precedence.is_some_and(|build| cached.matches_build(build)),
            placeholder: false,
        };
        pools.entry(canonical).or_default().push(cand);
    }

    for slot in Slot::all() {
        let canonical = canonical_slot(slot);
        // Hand slots get their empty candidates inside build_hand_choices
        // (pre-filling a zero here would duplicate them in the combined
        // pool); only the missing-candidates warning is kept.
        if canonical == Slot::MainHand || canonical == Slot::OffHand {
            if !pools.contains_key(&canonical) {
                warnings.push(format!(
                    "Slot {}: no candidates found; using zero placeholder.",
                    slot_display(slot)
                ));
            }
            continue;
        }
        pools.entry(canonical).or_insert_with(|| {
            warnings.push(format!(
                "Slot {}: no candidates found; using zero placeholder.",
                slot_display(slot)
            ));
            vec![Candidate::zero(
                format!("[empty {}]", slot_display(slot)),
                canonical,
            )]
        });
    }

    let paired_canonicals = [Slot::Wrist1, Slot::Finger1, Slot::Ear1];
    let mut seen = HashSet::new();
    let mut search_pools = Vec::new();

    for slot in Slot::all() {
        let canonical = canonical_slot(slot);
        if !seen.insert(canonical) {
            continue;
        }
        // The two hand slots form one combined pool, built when MainHand is
        // reached (it precedes OffHand in Slot::all()).
        if canonical == Slot::OffHand {
            continue;
        }

        // Keep benchmark_candidate_scaling in sync: its test-only harness mirrors
        // this structural pipeline.
        let mut choices: Vec<Choice> = if canonical == Slot::MainHand {
            build_hand_choices(
                pools.get(&Slot::MainHand).map(Vec::as_slice).unwrap_or(&[]),
                pools.get(&Slot::OffHand).map(Vec::as_slice).unwrap_or(&[]),
            )
            .into_iter()
            .map(|hands| Choice::Hands { hands })
            .collect()
        } else if paired_canonicals.contains(&canonical) {
            build_pairs(
                pools.get(&canonical).map(Vec::as_slice).unwrap_or(&[]),
                canonical,
                paired_slot2(canonical),
            )
            .into_iter()
            .map(|pair| Choice::Pair {
                slot1: canonical,
                slot2: paired_slot2(canonical),
                pair,
            })
            .collect()
        } else {
            pools
                .get(&canonical)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|candidate| Choice::Single {
                    slot: canonical,
                    candidate,
                })
                .collect()
        };

        // Build Precedence acts on the complete set of legal choices for this
        // pool — single candidates, distinct-copy pairs, and legal hand
        // configurations — before any stat-based pruning. Unnamed runs skip it
        // entirely, which also keeps the oracle's legal-choice enumeration
        // (built with no build name) independent of this step.
        if build_precedence.is_some() {
            choices = retain_highest_precedence(choices);
        }
        choices.sort_by_key(Choice::sort_key);
        if apply_dominance {
            choices = dominance_filter(choices, goals);
        }
        search_pools.push(SearchPool { choices });
    }

    (search_pools, warnings)
}

/// Build Precedence for one gear pool: keep every legal choice holding the
/// pool's highest number of owned copies tagged for the run's build, and drop
/// the rest. The unchanged stat optimizer then chooses among the survivors,
/// so precedence outranks every stat goal: a preferred item is kept even if
/// an ordinary item would have met a goal it misses.
///
/// When no choice holds a tagged copy (an unnamed run, or no item names the
/// build) every choice survives and the pool is untouched. Pruning operates on
/// already-legal choices, never on items, so a lone preferred ring still pairs
/// with its best ordinary partner and a preferred two-handed weapon competes
/// with one-handed configurations under the normal hand rules.
fn retain_highest_precedence(choices: Vec<Choice>) -> Vec<Choice> {
    let Some(best) = choices.iter().map(Choice::precedence_count).max() else {
        return choices;
    };
    if best == 0 {
        return choices;
    }
    choices
        .into_iter()
        .filter(|choice| choice.precedence_count() == best)
        .collect()
}

fn dominance_filter(choices: Vec<Choice>, goals: &[StatGoal]) -> Vec<Choice> {
    if choices.len() <= 1 {
        return choices;
    }

    let goal_vectors: Vec<Vec<i64>> = choices
        .iter()
        .map(|choice| choice.goal_totals(goals))
        .collect();
    let mut keep = vec![true; choices.len()];

    for i in 0..choices.len() {
        if !keep[i] {
            continue;
        }
        for j in 0..choices.len() {
            if i == j {
                continue;
            }
            let i_le_j = goal_vectors[i]
                .iter()
                .zip(&goal_vectors[j])
                .all(|(i_value, j_value)| i_value <= j_value);
            if !i_le_j {
                continue;
            }
            let i_lt_j = goal_vectors[i]
                .iter()
                .zip(&goal_vectors[j])
                .any(|(i_value, j_value)| i_value < j_value);
            if i_lt_j || i > j {
                keep[i] = false;
                break;
            }
        }
    }

    choices
        .into_iter()
        .enumerate()
        .filter_map(|(idx, choice)| keep[idx].then_some(choice))
        .collect()
}

// ── Virtue family ────────────────────────────────────────────────────────────

/// Build the Virtue family's search pool: every legal set of five distinct
/// Virtues as a super-candidate, dominance-filtered like pair super-candidates.
///
/// The Virtue pool is the whole data file (21 Virtues → C(21, 5) = 20 349
/// raw sets), so a sound pre-filter runs first when `apply_dominance` is set.
/// Filtering *individual* Virtues by ordinary single-candidate dominance is
/// **unsound** for k-subsets: a Virtue dominated by one other Virtue may still
/// be needed when that dominator is already in the set. The sound rule is:
///
/// > A Virtue V may be dropped iff at least five *other* Virtues each weakly
/// > dominate V on every goal stat (ties broken by index so that of two
/// > identical Virtues exactly one survives).
///
/// Soundness: take any optimal 5-set S containing such a V. V has ≥ 5
/// dominators and S has only 4 other members, so by pigeonhole some dominator
/// D ∉ S. Replacing V with D keeps the set distinct and weakly improves every
/// goal total, so S′ is also optimal. "D dominates V" (weakly ≥ on all goals
/// and either strictly > somewhere or earlier index) is a strict partial
/// order, so repeating the swap terminates in an optimal set made only of
/// survivors. The search over survivor sets therefore still contains an
/// optimal build.
///
/// `apply_dominance = false` (the brute-force oracle) skips both the
/// pre-filter and the set-level dominance filter.
fn build_virtue_pool(
    virtues: &[VirtueCandidate],
    goals: &[StatGoal],
    apply_dominance: bool,
) -> SearchPool {
    assert!(
        virtues.len() >= VIRTUE_SLOT_COUNT,
        "optimizer requires at least {VIRTUE_SLOT_COUNT} Virtue candidates; got {}",
        virtues.len()
    );
    let survivors: Vec<&VirtueCandidate> = if apply_dominance {
        virtue_prefilter_survivors(virtues, goals)
            .into_iter()
            .map(|idx| &virtues[idx])
            .collect()
    } else {
        virtues.iter().collect()
    };

    let mut choices: Vec<Choice> = build_virtue_sets(&survivors)
        .into_iter()
        .map(|set| Choice::Virtues { set })
        .collect();
    choices.sort_by_key(Choice::sort_key);
    if apply_dominance {
        choices = dominance_filter(choices, goals);
    }
    SearchPool { choices }
}

/// Indices of the Virtues that survive the ≥ 5-dominators pre-filter, in
/// increasing order. See [`build_virtue_pool`] for the soundness argument.
fn virtue_prefilter_survivors(virtues: &[VirtueCandidate], goals: &[StatGoal]) -> Vec<usize> {
    let goal_vectors: Vec<Vec<i64>> = virtues
        .iter()
        .map(|virtue| {
            goals
                .iter()
                .map(|goal| virtue.tracked.get(&goal.stat).copied().unwrap_or(0))
                .collect()
        })
        .collect();

    (0..virtues.len())
        .filter(|&i| {
            let dominators = (0..virtues.len())
                .filter(|&j| j != i)
                .filter(|&j| {
                    let j_ge_i = goal_vectors[i]
                        .iter()
                        .zip(&goal_vectors[j])
                        .all(|(i_value, j_value)| j_value >= i_value);
                    let j_gt_i = goal_vectors[i]
                        .iter()
                        .zip(&goal_vectors[j])
                        .any(|(i_value, j_value)| j_value > i_value);
                    j_ge_i && (j_gt_i || j < i)
                })
                .count();
            dominators < VIRTUE_SLOT_COUNT
        })
        .collect()
}

/// Enumerate every [`VIRTUE_SLOT_COUNT`]-combination of `pool` in strictly
/// increasing index order. This is what makes distinctness structural: no
/// generated set can contain the same Virtue twice.
fn build_virtue_sets(pool: &[&VirtueCandidate]) -> Vec<VirtueSetCandidate> {
    let mut sets = Vec::new();
    if pool.len() < VIRTUE_SLOT_COUNT {
        return sets;
    }
    let mut indices: Vec<usize> = (0..VIRTUE_SLOT_COUNT).collect();
    loop {
        sets.push(VirtueSetCandidate::new(
            indices.iter().map(|&idx| pool[idx].clone()).collect(),
        ));
        // Advance to the next combination in lexicographic order.
        let mut pos = VIRTUE_SLOT_COUNT;
        while pos > 0 {
            pos -= 1;
            if indices[pos] < pool.len() - VIRTUE_SLOT_COUNT + pos {
                indices[pos] += 1;
                for later in (pos + 1)..VIRTUE_SLOT_COUNT {
                    indices[later] = indices[later - 1] + 1;
                }
                break;
            }
            if pos == 0 {
                return sets;
            }
        }
    }
}

fn exact_search_counting(
    pools: &[SearchPool],
    goals: &[StatGoal],
    initial_totals: &[i64],
) -> (Option<SearchBuild>, u64) {
    if pools.iter().any(|pool| pool.choices.is_empty()) {
        return (None, 0);
    }

    let mut state = DfsState {
        pools,
        goals,
        pool_vectors: pools
            .iter()
            .map(|pool| {
                pool.choices
                    .iter()
                    .map(|choice| choice.goal_totals(goals))
                    .collect()
            })
            .collect(),
        suffix_maxima: suffix_goal_maxima(pools, goals),
        running_totals: initial_totals.to_vec(),
        optimistic: vec![0; goals.len()],
        chosen: Vec::with_capacity(pools.len()),
        best: None,
        bound_hint: 0,
        nodes: 0,
    };
    state.dfs(0);
    (state.best, state.nodes)
}

fn exact_search(
    pools: &[SearchPool],
    goals: &[StatGoal],
    initial_totals: &[i64],
) -> Option<SearchBuild> {
    exact_search_counting(pools, goals, initial_totals).0
}

fn innate_goal_totals(innate_stats: &HashMap<Stat, i64>, goals: &[StatGoal]) -> Vec<i64> {
    goals
        .iter()
        .map(|goal| innate_stats.get(&goal.stat).copied().unwrap_or(0))
        .collect()
}

/// Per-goal maxima summed over `pools[idx..]` **excluding the last pool**,
/// indexed by `idx` in `0..pools.len()`. The last pool is bounded
/// per-candidate instead (see [`DfsState::completion_can_beat`]), so it does
/// not take part in the component-wise sum.
///
/// The component-wise maximum of a pool is an admissible bound, but it is a
/// "fantasy" candidate: no single choice has every goal's maximum at once.
/// Over a small pool of single items the fantasy is close to a real item; over
/// a large pool of super-candidates (the Virtue family's ~74 five-sets, or a
/// paired family's `C(n, 2)` pairs) it can be far better than any real
/// candidate, and every DFS level above it inherits that slack. See Bug 16 in
/// `docs/BUG_HISTORY.md`.
fn suffix_goal_maxima(pools: &[SearchPool], goals: &[StatGoal]) -> Vec<Vec<i64>> {
    let bounded_pools = pools.len().saturating_sub(1);
    let mut suffix = vec![vec![0; goals.len()]; bounded_pools + 1];
    for idx in (0..bounded_pools).rev() {
        suffix[idx] = suffix[idx + 1].clone();
        for (goal_idx, goal) in goals.iter().enumerate() {
            let pool_max = pools[idx]
                .choices
                .iter()
                .map(|choice| choice.stat(&goal.stat))
                .max()
                .unwrap_or(0);
            suffix[idx][goal_idx] += pool_max;
        }
    }
    suffix
}

/// Mutable state of one branch-and-bound DFS over `pools`.
///
/// The partial build is tracked as choice *indices* (`chosen`), not cloned
/// `Choice` values; a `SearchBuild` is only materialised when a leaf actually
/// replaces the incumbent.
struct DfsState<'a> {
    pools: &'a [SearchPool],
    goals: &'a [StatGoal],
    /// `pool_vectors[pool][choice]` = that choice's goal totals.
    pool_vectors: Vec<Vec<Vec<i64>>>,
    /// See [`suffix_goal_maxima`]: component-wise maxima over every pool
    /// *after* `pool_idx` except the last.
    suffix_maxima: Vec<Vec<i64>>,
    running_totals: Vec<i64>,
    /// Scratch buffer for the optimistic completion under test.
    optimistic: Vec<i64>,
    chosen: Vec<usize>,
    best: Option<SearchBuild>,
    /// Index into the last pool of the candidate that most recently kept a
    /// node alive; checked first next time, since consecutive nodes tend to
    /// be rescued by the same completion.
    bound_hint: usize,
    nodes: u64,
}

impl DfsState<'_> {
    fn dfs(&mut self, pool_idx: usize) {
        self.nodes += 1;

        if pool_idx == self.pools.len() {
            self.consider_leaf();
            return;
        }

        if self.best.is_some() && !self.completion_can_beat(pool_idx) {
            return;
        }

        for choice_idx in 0..self.pools[pool_idx].choices.len() {
            for goal_idx in 0..self.goals.len() {
                self.running_totals[goal_idx] += self.pool_vectors[pool_idx][choice_idx][goal_idx];
            }
            self.chosen.push(choice_idx);

            self.dfs(pool_idx + 1);

            self.chosen.pop();
            for goal_idx in 0..self.goals.len() {
                self.running_totals[goal_idx] -= self.pool_vectors[pool_idx][choice_idx][goal_idx];
            }
        }
    }

    /// Admissible pruning test for the partial build at `pool_idx`.
    ///
    /// Every completion adds, to the running totals, one choice from each
    /// remaining pool. The pools before the last are bounded by their summed
    /// component-wise maxima (`suffix_maxima`); the last pool is bounded
    /// **per candidate**: a completion exists only if, for *some* last-pool
    /// choice `v`, `running + suffix_maxima + v` is not worse than the
    /// incumbent. Soundness: any completion is component-wise `<=` to
    /// `running + suffix_maxima + v` for the `v` it actually uses, and
    /// `compare_builds` is monotone in every component (met-vector, clamped
    /// scores and raw values all only increase), so if every `v` loses so does
    /// every completion. Since the last pool is already dominance-filtered in
    /// production, iterating it is exactly iterating its Pareto frontier; the
    /// test stays admissible for an unfiltered pool too, only slower.
    ///
    /// For a pool of single items this tightens little over the component-wise
    /// maximum. For the Virtue family it is the difference between a bound that
    /// credits a fantasy five-set (max CR from one set, max TT from another) and
    /// one that credits only sets that can actually be chosen.
    fn completion_can_beat(&mut self, pool_idx: usize) -> bool {
        let Some(best) = self.best.as_ref() else {
            return true;
        };
        let last = self.pools.len() - 1;
        let suffix = &self.suffix_maxima[pool_idx];
        let last_vectors = &self.pool_vectors[last];
        let count = last_vectors.len();

        for step in 0..count {
            let candidate_idx = (self.bound_hint + step) % count;
            let vector = &last_vectors[candidate_idx];
            for goal_idx in 0..self.goals.len() {
                self.optimistic[goal_idx] =
                    self.running_totals[goal_idx] + suffix[goal_idx] + vector[goal_idx];
            }
            if compare_builds(&self.optimistic, &best.totals, self.goals) != Ordering::Less {
                self.bound_hint = candidate_idx;
                return true;
            }
        }
        false
    }

    fn consider_leaf(&mut self) {
        let ordering = match self.best.as_ref() {
            None => Ordering::Greater,
            Some(best) => compare_builds(&self.running_totals, &best.totals, self.goals),
        };
        if ordering == Ordering::Less {
            return;
        }

        // Instance keys are only needed to break an exact tie on totals, so
        // they are built here rather than on every DFS step.
        let mut tiebreak_key: Vec<String> = self
            .chosen
            .iter()
            .enumerate()
            .flat_map(|(pool_idx, &choice_idx)| {
                self.pools[pool_idx].choices[choice_idx].instance_keys()
            })
            .collect();
        tiebreak_key.sort();

        // Earlier sorted instance keys win final ties (see
        // `compare_search_builds`).
        let replace = match (ordering, self.best.as_ref()) {
            (Ordering::Equal, Some(best)) => tiebreak_key < best.tiebreak_key,
            _ => true,
        };
        if replace {
            self.best = Some(SearchBuild {
                totals: self.running_totals.clone(),
                tiebreak_key,
                choices: self
                    .chosen
                    .iter()
                    .enumerate()
                    .map(|(pool_idx, &choice_idx)| self.pools[pool_idx].choices[choice_idx].clone())
                    .collect(),
            });
        }
    }
}

fn failed_minima(gear_set: &GearSet, goals: &[StatGoal]) -> Vec<(Stat, i64, i64)> {
    goals
        .iter()
        .filter(|g| g.minimum > 0)
        .filter_map(|g| {
            let achieved = gear_set.total(&g.stat);
            (achieved < g.minimum).then_some((g.stat, g.minimum, achieved))
        })
        .collect()
}

// ── Other helpers ─────────────────────────────────────────────────────────────

fn canonical_slot(slot: Slot) -> Slot {
    match slot {
        Slot::Wrist2 => Slot::Wrist1,
        Slot::Finger2 => Slot::Finger1,
        Slot::Ear2 => Slot::Ear1,
        other => other,
    }
}

fn paired_slot2(slot1: Slot) -> Slot {
    match slot1 {
        Slot::Wrist1 => Slot::Wrist2,
        Slot::Finger1 => Slot::Finger2,
        Slot::Ear1 => Slot::Ear2,
        other => other,
    }
}

fn build_pairs(pool: &[Candidate], slot1: Slot, slot2: Slot) -> Vec<PairCandidate> {
    if pool.is_empty() {
        return vec![PairCandidate::new(
            Candidate::zero("[empty]", slot1),
            Candidate::zero("[empty]", slot2),
        )];
    }
    if pool.len() == 1 {
        if pool[0].original_slot == slot2 {
            return vec![PairCandidate::new(
                Candidate::zero(format!("[empty {}]", slot_display(slot1)), slot1),
                pool[0].clone(),
            )];
        }
        return vec![PairCandidate::new(
            pool[0].clone(),
            Candidate::zero(format!("[empty {}]", slot_display(slot2)), slot2),
        )];
    }
    let mut pairs = Vec::new();
    for i in 0..pool.len() {
        for j in (i + 1)..pool.len() {
            pairs.push(PairCandidate::new(pool[i].clone(), pool[j].clone()));
        }
    }
    // Prefer natural slot assignments as a tiebreaker: a→slot1, b→slot2.
    pairs.sort_by_key(|p| {
        if p.a.original_slot == slot1 && p.b.original_slot == slot2 {
            0
        } else {
            1
        }
    });
    pairs
}

/// Enumerate every legal `MainHand` + `OffHand` configuration under the
/// hand-slot semantics.
///
/// Item eligibility by position:
/// - Main-hand position: main-hand-only items (incl. two-handed) ∪ Either-hand
///   items.
/// - Off-hand position: off-hand-only items ∪ Either-hand items.
///
/// Either-hand items arrive in `off_pool` with `either_hand = true` (their
/// resolved slot is `Off-hand`); they are also eligible for the main position.
///
/// Rules enforced:
/// - A single owned instance can never fill both hands at once (compared by
///   `key`); two owned copies of the same Either-hand item may dual-wield.
/// - A two-handed main occupies both positions and pairs only with the empty
///   off-hand placeholder.
/// - **Real items required:** the empty-hand placeholder for a position is
///   emitted only when no real item is available for that position given the
///   other hand's assignment. On an exact stat tie a real item therefore
///   always beats the placeholder, because the placeholder is not offered
///   whenever a real item can fill the hand.
fn build_hand_choices(main_pool: &[Candidate], off_pool: &[Candidate]) -> Vec<HandsCandidate> {
    let empty_main = Candidate::zero(
        format!("[empty {}]", slot_display(Slot::MainHand)),
        Slot::MainHand,
    );
    let empty_off = Candidate::zero(
        format!("[empty {}]", slot_display(Slot::OffHand)),
        Slot::OffHand,
    );

    // Main-hand-eligible items: everything in the main pool plus Either-hand
    // items (which live in the off pool). Off-hand-eligible items: the off
    // pool as-is (off-hand-only items plus Either-hand items).
    let main_eligible: Vec<&Candidate> = main_pool
        .iter()
        .chain(off_pool.iter().filter(|c| c.either_hand))
        .collect();
    let off_eligible: Vec<&Candidate> = off_pool.iter().collect();

    let mut hands = Vec::new();

    // Configurations that place a real item in the main hand.
    for main in &main_eligible {
        if main.two_handed {
            // A two-handed weapon occupies both hands: only the structural
            // empty off-hand pairs with it.
            hands.push(HandsCandidate::new((*main).clone(), empty_off.clone()));
            continue;
        }
        // Real off-hand items usable alongside this main (not the same owned
        // instance).
        let mut paired_any = false;
        for off in &off_eligible {
            if off.key == main.key {
                continue;
            }
            hands.push(HandsCandidate::new((*main).clone(), (*off).clone()));
            paired_any = true;
        }
        // Empty off-hand is offered only when no real off-hand item is
        // available for this main (real-items-required).
        if !paired_any {
            hands.push(HandsCandidate::new((*main).clone(), empty_off.clone()));
        }
    }

    // Configurations that leave the main hand empty: legal only when no
    // main-eligible item is available given the off-hand's assignment.
    for off in &off_eligible {
        let main_available = main_eligible.iter().any(|m| m.key != off.key);
        if !main_available {
            hands.push(HandsCandidate::new(empty_main.clone(), (*off).clone()));
        }
    }

    // Both hands empty: only when neither position has any real item.
    if main_eligible.is_empty() && off_eligible.is_empty() {
        hands.push(HandsCandidate::new(empty_main, empty_off));
    }

    hands
}

fn candidate_to_gear_item(c: &Candidate, slot: Slot) -> GearItem {
    GearItem {
        name: c.name.clone(),
        slot,
        two_handed: c.two_handed,
        either_hand: c.either_hand,
        builds: Vec::new(),
        stats: c.stats.clone(),
    }
}

/// Place `c` in `slot`, recording the owned copy's instance key so consumers
/// can recover that exact copy's raw data (placeholders have none).
fn insert_candidate(gear_set: &mut GearSet, c: &Candidate, slot: Slot) {
    gear_set.items.insert(slot, candidate_to_gear_item(c, slot));
    if c.placeholder {
        gear_set.instance_keys.remove(&slot);
    } else {
        gear_set.instance_keys.insert(slot, c.key.clone());
    }
}

fn slot_display(slot: Slot) -> &'static str {
    slot.display_name()
}

// ────────── TESTS ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stat::TRACKED_STATS;
    use std::any::Any;
    use std::env;
    use std::panic::AssertUnwindSafe;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    // benchmark_candidate_scaling:
    // Edit this single constant to raise or lower the per-run cutoff. The limit
    // applies to each individual optimizer search, not to the whole harness.
    const TIME_LIMIT_SECS: u64 = 100;
    const MAX_N: usize = 40;
    const BENCHMARK_BASELINE_SLOT_CANDIDATES: usize = 40;
    const BENCHMARK_BASELINE_HAND_CANDIDATES: usize = 60;

    const BENCHMARK_GOALS: [(Stat, i64); 4] = [
        (Stat::CriticalRating, 1_000),
        (Stat::TacticalMastery, 7_000),
        (Stat::PhysicalMastery, 3_000),
        (Stat::TacticalMitigation, 11_000),
    ];

    const BENCHMARK_SINGLETON_SLOTS: [Slot; 11] = [
        Slot::Head,
        Slot::Chest,
        Slot::Legs,
        Slot::Hands,
        Slot::Feet,
        Slot::Shoulders,
        Slot::Back,
        Slot::Neck,
        Slot::Pocket,
        Slot::Ranged,
        Slot::ClassItem,
    ];

    const BENCHMARK_PAIRED_FAMILIES: [(Slot, Slot); 3] = [
        (Slot::Wrist1, Slot::Wrist2),
        (Slot::Finger1, Slot::Finger2),
        (Slot::Ear1, Slot::Ear2),
    ];

    #[derive(Clone, Copy, Debug)]
    enum BenchmarkProfile {
        Uniform,
        SinglesAtN,
        PairsAtN,
        HandsAtN,
    }

    impl BenchmarkProfile {
        fn all() -> [Self; 4] {
            [
                Self::Uniform,
                Self::SinglesAtN,
                Self::PairsAtN,
                Self::HandsAtN,
            ]
        }

        fn label(self) -> &'static str {
            match self {
                Self::Uniform => "Uniform",
                Self::SinglesAtN => "Singles-at-N",
                Self::PairsAtN => "Pairs-at-N",
                Self::HandsAtN => "Hands-at-N",
            }
        }

        fn env_label(self) -> &'static str {
            match self {
                Self::Uniform => "Uniform",
                Self::SinglesAtN => "Singles",
                Self::PairsAtN => "Pairs",
                Self::HandsAtN => "Hands",
            }
        }

        fn singleton_count(self, n: usize) -> usize {
            match self {
                Self::Uniform | Self::SinglesAtN => n,
                Self::PairsAtN | Self::HandsAtN => BENCHMARK_BASELINE_SLOT_CANDIDATES,
            }
        }

        fn paired_count(self, n: usize) -> usize {
            match self {
                Self::Uniform | Self::PairsAtN => n,
                Self::SinglesAtN | Self::HandsAtN => BENCHMARK_BASELINE_SLOT_CANDIDATES,
            }
        }

        fn hand_count(self, n: usize) -> usize {
            match self {
                Self::Uniform | Self::HandsAtN => n,
                Self::SinglesAtN | Self::PairsAtN => BENCHMARK_BASELINE_HAND_CANDIDATES,
            }
        }
    }

    #[derive(Debug)]
    struct BenchmarkRun {
        raw_pool_sizes: Vec<(String, usize)>,
        post_pool_sizes: Vec<(String, usize)>,
        pair_super_counts: Vec<(String, usize)>,
        hand_configuration_count: usize,
        /// Size of the Virtue family's pool after the ≥5-dominators pre-filter,
        /// 5-combination enumeration and the combo dominance filter.
        virtue_super_count: usize,
        wall_time: BenchmarkWallTime,
        nodes: Option<u64>,
    }

    #[derive(Debug)]
    enum BenchmarkWallTime {
        Completed(Duration),
        TimedOut,
    }

    enum BenchmarkWorkerResult {
        Completed {
            elapsed: Duration,
            found_build: bool,
            nodes: u64,
        },
        Panicked(String),
    }

    impl BenchmarkWallTime {
        fn completed_within_limit(&self) -> bool {
            matches!(self, Self::Completed(_))
        }

        fn display(&self) -> String {
            match self {
                Self::Completed(elapsed) => format!("{:.3}s", elapsed.as_secs_f64()),
                Self::TimedOut => format!(">{TIME_LIMIT_SECS}s"),
            }
        }
    }

    #[derive(Clone)]
    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next_u32(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 32) as u32
        }

        fn range_usize(&mut self, start: usize, end_inclusive: usize) -> usize {
            start + (self.next_u32() as usize % (end_inclusive - start + 1))
        }

        fn range_i64(&mut self, start: i64, end_inclusive: i64) -> i64 {
            start + (self.next_u32() as i64).rem_euclid(end_inclusive - start + 1)
        }

        fn chance(&mut self, numerator: u32, denominator: u32) -> bool {
            self.next_u32() % denominator < numerator
        }
    }

    fn make_cached(name: &str, slot: Slot, stats: &[(Stat, i64)]) -> GearItem {
        GearItem {
            name: name.to_string(),
            slot,
            two_handed: false,
            either_hand: false,
            builds: Vec::new(),
            stats: stats.iter().copied().collect(),
        }
    }

    fn make_cached_2h(name: &str, stats: &[(Stat, i64)]) -> GearItem {
        GearItem {
            name: name.to_string(),
            slot: Slot::MainHand,
            two_handed: true,
            either_hand: false,
            builds: Vec::new(),
            stats: stats.iter().copied().collect(),
        }
    }

    // An Either-hand item: it lives in the Off-hand slot but may be worn in
    // either hand position.
    fn make_cached_either(name: &str, stats: &[(Stat, i64)]) -> GearItem {
        GearItem {
            name: name.to_string(),
            slot: Slot::OffHand,
            two_handed: false,
            either_hand: true,
            builds: Vec::new(),
            stats: stats.iter().copied().collect(),
        }
    }

    fn instance_key(idx: usize, slot: Slot, name: &str) -> String {
        crate::gear::optimizer_candidate_key(
            idx,
            &GearItem {
                name: name.to_string(),
                slot,
                two_handed: false,
                either_hand: false,
                builds: Vec::new(),
                stats: HashMap::new(),
            },
        )
    }

    fn goal(stat: Stat, minimum: i64) -> StatGoal {
        StatGoal { stat, minimum }
    }

    fn optimize_ok(
        resolved: &HashMap<String, GearItem>,
        candidates: &[String],
        goals: &[StatGoal],
    ) -> OptimizeResult {
        optimize(resolved, candidates, goals, &HashMap::new(), &[], None)
    }

    fn optimize_with_virtues(
        resolved: &HashMap<String, GearItem>,
        candidates: &[String],
        goals: &[StatGoal],
        virtues: &[VirtueCandidate],
    ) -> OptimizeResult {
        optimize(resolved, candidates, goals, &HashMap::new(), virtues, None)
    }

    /// A synthetic Virtue candidate with already-final tracked stats and no
    /// Base stats (derivation is `VirtuesDb::candidates`' job, tested there).
    fn virtue(name: &str, stats: &[(Stat, i64)]) -> VirtueCandidate {
        VirtueCandidate {
            name: name.to_string(),
            tracked: stats.iter().copied().collect(),
            base: HashMap::new(),
        }
    }

    fn chosen_virtue_names(result: &OptimizeResult) -> Vec<String> {
        result
            .gear_set
            .virtues
            .iter()
            .map(|v| v.name.clone())
            .collect()
    }

    fn single_slot_result(
        resolved: &HashMap<String, GearItem>,
        names: &[&str],
        goals: Vec<StatGoal>,
        slot: Slot,
    ) -> String {
        let name_strings: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        let result = optimize_ok(resolved, &name_strings, &goals);
        result
            .gear_set
            .items
            .get(&slot)
            .map(|i| i.name.clone())
            .unwrap_or_else(|| "[missing]".to_string())
    }

    fn result_goal_totals(result: &OptimizeResult, goals: &[StatGoal]) -> Vec<i64> {
        goals
            .iter()
            .map(|goal| result.gear_set.total(&goal.stat))
            .collect()
    }

    /// Brute-force oracle for unnamed runs (no Build Precedence).
    fn oracle_optimize(
        resolved: &HashMap<String, GearItem>,
        candidates: &[String],
        goals: &[StatGoal],
        virtues: &[VirtueCandidate],
    ) -> OptimizeResult {
        oracle_optimize_for_build(resolved, candidates, goals, virtues, None)
    }

    /// Brute-force oracle: every gear combination × every 5-subset of
    /// `virtues` (no pre-filter, no dominance filtering anywhere).
    ///
    /// Build Precedence is checked without `retain_highest_precedence` or
    /// `Candidate::preferred`: the pools are enumerated with *no* build name,
    /// so every legal choice is present; each choice's tagged-copy count comes
    /// from the `resolved` items' own `builds` lists via
    /// [`oracle_tagged_copies`]; and only complete builds whose per-pool
    /// counts equal the per-pool maxima over *all complete builds* compete on
    /// stats.
    fn oracle_optimize_for_build(
        resolved: &HashMap<String, GearItem>,
        candidates: &[String],
        goals: &[StatGoal],
        virtues: &[VirtueCandidate],
        build: Option<&str>,
    ) -> OptimizeResult {
        let (mut pools, warnings) = build_search_pools(resolved, candidates, goals, false, None);
        if !virtues.is_empty() {
            pools.push(build_virtue_pool(virtues, goals, false));
        }
        let choice_counts: Vec<Vec<usize>> = pools
            .iter()
            .map(|pool| {
                pool.choices
                    .iter()
                    .map(|choice| oracle_tagged_copies(resolved, &choice.instance_keys(), build))
                    .collect()
            })
            .collect();
        let best = oracle_best_build(&pools, goals, &choice_counts)
            .expect("oracle pools should not be empty");
        let mut gear_set = GearSet::new(HashMap::new());
        for choice in &best.choices {
            choice.insert_into(&mut gear_set);
        }
        let failed_minima = failed_minima(&gear_set, goals);
        OptimizeResult {
            gear_set,
            feasible: failed_minima.is_empty(),
            failed_minima,
            warnings,
        }
    }

    /// Independent tag matcher for the oracle: how many of `keys` name owned
    /// items whose `builds` list contains `build` (ASCII case folded).
    /// Placeholder and Virtue keys are not in `resolved` and count zero.
    fn oracle_tagged_copies(
        resolved: &HashMap<String, GearItem>,
        keys: &[String],
        build: Option<&str>,
    ) -> usize {
        let Some(build) = build else {
            return 0;
        };
        let wanted = build.to_ascii_lowercase();
        keys.iter()
            .filter(|key| {
                resolved.get(*key).is_some_and(|item| {
                    item.builds
                        .iter()
                        .any(|tag| tag.to_ascii_lowercase() == wanted)
                })
            })
            .count()
    }

    /// Tagged-copy count of a result's selection per gear family (the two
    /// hands form one family, as do each Wrist/Finger/Ear pair), in
    /// `Slot::all()` order.
    fn tagged_copies_by_family(
        result: &OptimizeResult,
        resolved: &HashMap<String, GearItem>,
        build: Option<&str>,
    ) -> Vec<usize> {
        let mut families: Vec<(Slot, usize)> = Vec::new();
        for slot in Slot::all() {
            let family = match canonical_slot(slot) {
                Slot::OffHand => Slot::MainHand,
                other => other,
            };
            let tagged = result
                .gear_set
                .instance_keys
                .get(&slot)
                .map(|key| oracle_tagged_copies(resolved, std::slice::from_ref(key), build))
                .unwrap_or(0);
            match families.iter_mut().find(|(seen, _)| *seen == family) {
                Some((_, count)) => *count += tagged,
                None => families.push((family, tagged)),
            }
        }
        families.into_iter().map(|(_, count)| count).collect()
    }

    fn oracle_best_build(
        pools: &[SearchPool],
        goals: &[StatGoal],
        choice_counts: &[Vec<usize>],
    ) -> Option<SearchBuild> {
        fn for_each_build(
            pools: &[SearchPool],
            picked: &mut Vec<usize>,
            visit: &mut dyn FnMut(&[usize]),
        ) {
            if picked.len() == pools.len() {
                visit(picked);
                return;
            }
            for choice_idx in 0..pools[picked.len()].choices.len() {
                picked.push(choice_idx);
                for_each_build(pools, picked, visit);
                picked.pop();
            }
        }

        if pools.iter().any(|pool| pool.choices.is_empty()) {
            return None;
        }

        // Pass 1: the most tagged copies any complete build reaches per pool.
        let mut max_counts = vec![0usize; pools.len()];
        for_each_build(pools, &mut Vec::new(), &mut |picked| {
            for (pool_idx, &choice_idx) in picked.iter().enumerate() {
                let count = choice_counts[pool_idx][choice_idx];
                max_counts[pool_idx] = max_counts[pool_idx].max(count);
            }
        });

        // Pass 2: only builds reaching that maximum in every pool compete,
        // under the production comparator and final tiebreak.
        let mut best: Option<SearchBuild> = None;
        for_each_build(pools, &mut Vec::new(), &mut |picked| {
            let admissible = picked.iter().enumerate().all(|(pool_idx, &choice_idx)| {
                choice_counts[pool_idx][choice_idx] == max_counts[pool_idx]
            });
            if !admissible {
                return;
            }
            let mut totals = vec![0; goals.len()];
            let mut tiebreak_key = Vec::new();
            for (pool_idx, &choice_idx) in picked.iter().enumerate() {
                let choice = &pools[pool_idx].choices[choice_idx];
                for (total, add) in totals.iter_mut().zip(choice.goal_totals(goals)) {
                    *total += add;
                }
                tiebreak_key.extend(choice.instance_keys());
            }
            tiebreak_key.sort();
            let mut candidate = SearchBuild {
                totals,
                tiebreak_key,
                choices: Vec::new(),
            };
            if should_replace_best(&candidate, best.as_ref(), goals) {
                candidate.choices = picked
                    .iter()
                    .enumerate()
                    .map(|(pool_idx, &choice_idx)| pools[pool_idx].choices[choice_idx].clone())
                    .collect();
                best = Some(candidate);
            }
        });
        best
    }

    fn assert_x_beats_y(x: &[i64], y: &[i64], goals: &[StatGoal]) {
        assert_eq!(compare_builds(x, y, goals), Ordering::Greater);
        assert_eq!(compare_builds(y, x, goals), Ordering::Less);
    }

    #[test]
    fn comparator_worked_example_both_meet_first_goal_stage2_second_goal() {
        // Stage 2: once both builds meet CR, compare the clamped TM contribution.
        let goals = vec![
            goal(Stat::CriticalRating, 100_000),
            goal(Stat::TacticalMastery, 100_000),
        ];
        assert_x_beats_y(&[120_000, 90_000], &[100_000, 89_999], &goals);
    }

    #[test]
    fn comparator_worked_example_ratchet_protects_met_lower_goal() {
        // Stage 1 ratchet: a build that already meets TM beats one that drops it, even with less CR.
        let goals = vec![
            goal(Stat::CriticalRating, 100),
            goal(Stat::TacticalMastery, 100),
        ];
        assert_x_beats_y(&[94, 100], &[96, 80], &goals);
    }

    #[test]
    fn comparator_worked_example_meeting_priority_one_justifies_drop() {
        // Stage 1: meeting the higher-priority CR minimum outranks missing it to keep more TM.
        let goals = vec![
            goal(Stat::CriticalRating, 100),
            goal(Stat::TacticalMastery, 100),
        ];
        assert_x_beats_y(&[100, 70], &[98, 100], &goals);
    }

    #[test]
    fn comparator_worked_example_both_unmet_stage2_priority_order() {
        // Stage 2: with both minima unmet, the earlier goal still wins 95/100 over 94/100.
        let goals = vec![
            goal(Stat::CriticalRating, 100),
            goal(Stat::TacticalMastery, 100),
        ];
        assert_x_beats_y(&[95, 96], &[94, 97], &goals);
    }

    #[test]
    fn comparator_worked_example_all_met_stage3_raw_polish() {
        // Stage 3: after all minima are met, raw overflow decides the winner.
        let goals = vec![
            goal(Stat::CriticalRating, 100_000),
            goal(Stat::TacticalMastery, 100_000),
        ];
        assert_x_beats_y(&[250_000, 100_000], &[100_000, 100_000], &goals);
    }

    #[test]
    fn comparator_zero_minimum_is_met_and_uses_stage3_raw_value() {
        let goals = vec![
            goal(Stat::CriticalRating, 0),
            goal(Stat::TacticalMastery, 100),
        ];
        assert_x_beats_y(&[200, 100], &[100, 100], &goals);
    }

    #[test]
    fn test_spec_run1_c2_wins() {
        // C2 is the first candidate to meet all four minima exactly enough; extra CR/TT elsewhere does not matter.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        for (name, cr, tm, fnv, tt) in [
            ("C1", 480, 420, 310, 190),
            ("C2", 500, 450, 310, 200),
            ("C3", 490, 450, 310, 230),
            ("C4", 520, 430, 310, 230),
            ("C5", 460, 450, 310, 230),
        ] {
            resolved.insert(
                name.into(),
                make_cached(
                    name,
                    Slot::Chest,
                    &[
                        (Stat::CriticalRating, cr),
                        (Stat::TacticalMastery, tm),
                        (Stat::Finesse, fnv),
                        (Stat::TacticalMitigation, tt),
                    ],
                ),
            );
        }
        let goals = vec![
            goal(Stat::CriticalRating, 450),
            goal(Stat::TacticalMastery, 450),
            goal(Stat::Finesse, 300),
            goal(Stat::TacticalMitigation, 200),
        ];
        let winner = single_slot_result(
            &resolved,
            &["C1", "C2", "C3", "C4", "C5"],
            goals,
            Slot::Chest,
        );
        assert_eq!(winner, "C2");
    }

    #[test]
    fn test_spec_run1_feasible() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "C2".into(),
            make_cached(
                "C2",
                Slot::Chest,
                &[
                    (Stat::CriticalRating, 500),
                    (Stat::TacticalMastery, 450),
                    (Stat::Finesse, 310),
                    (Stat::TacticalMitigation, 200),
                ],
            ),
        );
        let goals = vec![
            goal(Stat::CriticalRating, 450),
            goal(Stat::TacticalMastery, 450),
            goal(Stat::Finesse, 300),
            goal(Stat::TacticalMitigation, 200),
        ];
        let result = optimize_ok(&resolved, &["C2".to_string()], &goals);
        assert!(result.feasible);
        assert!(result.failed_minima.is_empty());
    }

    #[test]
    fn test_spec_run2_c6_wins_infeasible() {
        // Neither candidate is feasible, so the comparator prefers the stronger first-goal progress on CR.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "C6".into(),
            make_cached(
                "C6",
                Slot::Chest,
                &[
                    (Stat::CriticalRating, 440),
                    (Stat::TacticalMastery, 200),
                    (Stat::Finesse, 200),
                    (Stat::TacticalMitigation, 100),
                ],
            ),
        );
        resolved.insert(
            "C7".into(),
            make_cached(
                "C7",
                Slot::Chest,
                &[
                    (Stat::CriticalRating, 400),
                    (Stat::TacticalMastery, 440),
                    (Stat::Finesse, 290),
                    (Stat::TacticalMitigation, 190),
                ],
            ),
        );
        let goals = vec![
            goal(Stat::CriticalRating, 450),
            goal(Stat::TacticalMastery, 450),
            goal(Stat::Finesse, 300),
            goal(Stat::TacticalMitigation, 200),
        ];
        let result = optimize_ok(&resolved, &["C6".to_string(), "C7".to_string()], &goals);
        assert!(!result.feasible);
        assert_eq!(result.gear_set.items[&Slot::Chest].name, "C6");
    }

    #[test]
    fn innate_stats_seed_search_goal_totals() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "A".into(),
            make_cached("A", Slot::Chest, &[(Stat::CriticalRating, 50)]),
        );
        resolved.insert(
            "B".into(),
            make_cached("B", Slot::Chest, &[(Stat::TacticalMastery, 90)]),
        );
        let goals = vec![
            goal(Stat::CriticalRating, 100),
            goal(Stat::TacticalMastery, 100),
        ];
        let innate_stats = [(Stat::CriticalRating, 100)].into_iter().collect();

        let result = optimize(
            &resolved,
            &["A".to_string(), "B".to_string()],
            &goals,
            &innate_stats,
            &[],
            None,
        );

        assert_eq!(
            result
                .gear_set
                .items
                .get(&Slot::Chest)
                .map(|item| item.name.as_str()),
            Some("B")
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 100);
        assert_eq!(result.gear_set.total(&Stat::TacticalMastery), 90);
    }

    #[test]
    fn test_c5_over_c4_same_slot() {
        // Both meet CR/FN/TT, so hitting the TM minimum with C5 beats C4's extra CR.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "C4".into(),
            make_cached(
                "C4",
                Slot::Chest,
                &[
                    (Stat::CriticalRating, 520),
                    (Stat::TacticalMastery, 430),
                    (Stat::Finesse, 310),
                    (Stat::TacticalMitigation, 230),
                ],
            ),
        );
        resolved.insert(
            "C5".into(),
            make_cached(
                "C5",
                Slot::Chest,
                &[
                    (Stat::CriticalRating, 460),
                    (Stat::TacticalMastery, 450),
                    (Stat::Finesse, 310),
                    (Stat::TacticalMitigation, 230),
                ],
            ),
        );
        let goals = vec![
            goal(Stat::CriticalRating, 450),
            goal(Stat::TacticalMastery, 450),
            goal(Stat::Finesse, 300),
            goal(Stat::TacticalMitigation, 200),
        ];
        let winner = single_slot_result(&resolved, &["C4", "C5"], goals, Slot::Chest);
        assert_eq!(winner, "C5");
    }

    #[test]
    fn dominance_safety_keeps_lower_priority_met_ratchet_candidate() {
        // Dominance filtering must keep the build that preserves the later-goal ratchet, then match the brute-force oracle.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Balanced".into(),
            make_cached(
                "Balanced",
                Slot::Head,
                &[(Stat::CriticalRating, 9), (Stat::TacticalMastery, 9)],
            ),
        );
        resolved.insert(
            "HighCR".into(),
            make_cached(
                "HighCR",
                Slot::Head,
                &[(Stat::CriticalRating, 10), (Stat::TacticalMastery, 0)],
            ),
        );
        resolved.insert(
            "Filler".into(),
            make_cached("Filler", Slot::Chest, &[(Stat::TacticalMastery, 1)]),
        );
        let names = vec![
            "Balanced".to_string(),
            "HighCR".to_string(),
            "Filler".to_string(),
        ];
        let goals = vec![
            goal(Stat::CriticalRating, 11),
            goal(Stat::TacticalMastery, 10),
        ];
        let production = optimize_ok(&resolved, &names, &goals);
        let oracle = oracle_optimize(&resolved, &names, &goals, &[]);
        assert_eq!(production.gear_set.items[&Slot::Head].name, "Balanced");
        assert_eq!(
            compare_builds(
                &result_goal_totals(&production, &goals),
                &result_goal_totals(&oracle, &goals),
                &goals,
            ),
            Ordering::Equal
        );
    }

    #[test]
    fn branch_and_bound_exactness_rejects_high_priority_overshoot_for_lower_goal() {
        // Exact search must honor Stage 1 minima before Stage 3 overflow, so 10/10 beats 100/0.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Overshoot".into(),
            make_cached(
                "Overshoot",
                Slot::Head,
                &[(Stat::CriticalRating, 100), (Stat::TacticalMastery, 0)],
            ),
        );
        resolved.insert(
            "Satisfied".into(),
            make_cached(
                "Satisfied",
                Slot::Head,
                &[(Stat::CriticalRating, 10), (Stat::TacticalMastery, 10)],
            ),
        );
        let goals = vec![
            goal(Stat::CriticalRating, 10),
            goal(Stat::TacticalMastery, 10),
        ];
        let winner = single_slot_result(&resolved, &["Overshoot", "Satisfied"], goals, Slot::Head);
        assert_eq!(winner, "Satisfied");
    }

    #[test]
    fn test_paired_slots_use_two_distinct_instances_and_sum_once_each() {
        // Paired slots consume two distinct wrists and total 100 + 80 = 180 exactly once each.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "WristA".into(),
            make_cached("WristA", Slot::Wrist1, &[(Stat::Vitality, 100)]),
        );
        resolved.insert(
            "WristB".into(),
            make_cached("WristB", Slot::Wrist1, &[(Stat::Vitality, 80)]),
        );
        let goals = vec![goal(Stat::Vitality, 0)];
        let result = optimize_ok(
            &resolved,
            &["WristA".to_string(), "WristB".to_string()],
            &goals,
        );
        assert_eq!(result.gear_set.total(&Stat::Vitality), 180);
        let mut chosen = [
            result.gear_set.items[&Slot::Wrist1].name.as_str(),
            result.gear_set.items[&Slot::Wrist2].name.as_str(),
        ];
        chosen.sort_unstable();
        assert_eq!(chosen, ["WristA", "WristB"]);
    }

    #[test]
    fn test_no_goals_returns_first_candidates() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "ItemA".into(),
            make_cached("ItemA", Slot::Head, &[(Stat::Vitality, 50)]),
        );
        let result = optimize_ok(&resolved, &["ItemA".to_string()], &[]);
        assert!(result.feasible);
        assert!(result.failed_minima.is_empty());
    }

    #[test]
    fn test_single_paired_instance_cannot_fill_both_slots() {
        // One wrist item may satisfy the minimum alone, but it cannot be duplicated into the second wrist slot.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "WristX".into(),
            make_cached("WristX", Slot::Wrist1, &[(Stat::CriticalRating, 500)]),
        );
        let goals = vec![goal(Stat::CriticalRating, 400)];
        let result = optimize_ok(&resolved, &["WristX".to_string()], &goals);
        assert!(result.feasible);
        assert_eq!(result.gear_set.items[&Slot::Wrist1].name, "WristX");
        assert!(result.gear_set.items[&Slot::Wrist2]
            .name
            .starts_with("[empty"));
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 500);
    }

    #[test]
    fn test_no_self_pair_for_tight_minimum_is_infeasible() {
        // The best legal ring pair is 500 + 300 = 800, so a 900 minimum stays infeasible without self-pairing.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "RingA".into(),
            make_cached("RingA", Slot::Finger1, &[(Stat::CriticalRating, 500)]),
        );
        resolved.insert(
            "RingB".into(),
            make_cached("RingB", Slot::Finger1, &[(Stat::CriticalRating, 300)]),
        );
        let goals = vec![goal(Stat::CriticalRating, 900)];
        let result = optimize_ok(
            &resolved,
            &["RingA".to_string(), "RingB".to_string()],
            &goals,
        );
        assert!(!result.feasible);
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 800);
    }

    #[test]
    fn test_two_distinct_same_name_instances_can_fill_paired_slots() {
        // Duplicate display names are fine when the instance keys are distinct; both 500-value rings can be worn together.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            instance_key(1, Slot::Finger1, "Same Ring"),
            make_cached("Same Ring", Slot::Finger1, &[(Stat::CriticalRating, 500)]),
        );
        resolved.insert(
            instance_key(2, Slot::Finger1, "Same Ring"),
            make_cached("Same Ring", Slot::Finger1, &[(Stat::CriticalRating, 500)]),
        );
        let goals = vec![goal(Stat::CriticalRating, 900)];
        let names = vec![
            instance_key(1, Slot::Finger1, "Same Ring"),
            instance_key(2, Slot::Finger1, "Same Ring"),
        ];
        let result = optimize_ok(&resolved, &names, &goals);
        assert!(result.feasible);
        assert_eq!(result.gear_set.items[&Slot::Finger1].name, "Same Ring");
        assert_eq!(result.gear_set.items[&Slot::Finger2].name, "Same Ring");
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 1000);
    }

    #[test]
    fn test_one_same_name_instance_alone_is_infeasible_but_two_are_feasible() {
        let goals = vec![goal(Stat::CriticalRating, 900)];
        let mut one: HashMap<String, GearItem> = HashMap::new();
        one.insert(
            instance_key(1, Slot::Finger1, "Same Ring"),
            make_cached("Same Ring", Slot::Finger1, &[(Stat::CriticalRating, 500)]),
        );
        let one_name = vec![instance_key(1, Slot::Finger1, "Same Ring")];
        let one_result = optimize_ok(&one, &one_name, &goals);
        assert!(!one_result.feasible);
        assert_eq!(one_result.gear_set.total(&Stat::CriticalRating), 500);

        let mut two = one;
        two.insert(
            instance_key(2, Slot::Finger1, "Same Ring"),
            make_cached("Same Ring", Slot::Finger1, &[(Stat::CriticalRating, 500)]),
        );
        let two_names = vec![
            instance_key(1, Slot::Finger1, "Same Ring"),
            instance_key(2, Slot::Finger1, "Same Ring"),
        ];
        let two_result = optimize_ok(&two, &two_names, &goals);
        assert!(two_result.feasible);
        assert_eq!(two_result.gear_set.total(&Stat::CriticalRating), 1000);
    }

    #[test]
    fn test_pair_family_consistency_for_ear_singleton_and_duplicate_copy() {
        let goals = vec![goal(Stat::TacticalMitigation, 700)];
        let mut one: HashMap<String, GearItem> = HashMap::new();
        one.insert(
            "EarOnly".into(),
            make_cached(
                "Same Earring",
                Slot::Ear1,
                &[(Stat::TacticalMitigation, 400)],
            ),
        );
        let one_result = optimize_ok(&one, &["EarOnly".to_string()], &goals);
        assert!(!one_result.feasible);
        assert_eq!(one_result.gear_set.total(&Stat::TacticalMitigation), 400);

        let mut two = one;
        two.insert(
            "EarCopy".into(),
            make_cached(
                "Same Earring",
                Slot::Ear1,
                &[(Stat::TacticalMitigation, 400)],
            ),
        );
        let two_result = optimize_ok(
            &two,
            &["EarOnly".to_string(), "EarCopy".to_string()],
            &goals,
        );
        assert!(two_result.feasible);
        assert_eq!(two_result.gear_set.total(&Stat::TacticalMitigation), 800);
        assert_eq!(two_result.gear_set.items[&Slot::Ear1].name, "Same Earring");
        assert_eq!(two_result.gear_set.items[&Slot::Ear2].name, "Same Earring");
    }

    #[test]
    fn test_pair_infeasible_when_minimum_exceeds_best_legal_pair() {
        // Raising the minimum from 800 to 801 keeps the same best pair but flips feasibility.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "RingA".into(),
            make_cached("RingA", Slot::Finger1, &[(Stat::CriticalRating, 500)]),
        );
        resolved.insert(
            "RingB".into(),
            make_cached("RingB", Slot::Finger1, &[(Stat::CriticalRating, 300)]),
        );
        let goals = vec![goal(Stat::CriticalRating, 801)];
        let result = optimize_ok(
            &resolved,
            &["RingA".to_string(), "RingB".to_string()],
            &goals,
        );
        assert!(!result.feasible);
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 800);
    }

    #[test]
    fn test_single_candidate_meets_minimum_exactly() {
        // Equality counts as satisfied: 300 TMit meets a 300 minimum.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Helm".into(),
            make_cached("Helm", Slot::Head, &[(Stat::TacticalMitigation, 300)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Helm".to_string()],
            &[goal(Stat::TacticalMitigation, 300)],
        );
        assert!(result.feasible);
    }

    #[test]
    fn test_single_candidate_one_below_minimum() {
        // Falling short by one point should report the exact 300 vs 299 deficit.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Helm".into(),
            make_cached("Helm", Slot::Head, &[(Stat::TacticalMitigation, 299)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Helm".to_string()],
            &[goal(Stat::TacticalMitigation, 300)],
        );
        assert!(!result.feasible);
        assert!(matches!(
            result
                .failed_minima
                .iter()
                .find(|(s, _, _)| *s == Stat::TacticalMitigation),
            Some((_, 300, 299))
        ));
    }

    #[test]
    fn test_formerly_over_cap_single_slot_candidates_are_allowed() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for i in 1..=9usize {
            let name = format!("Head{}", i);
            resolved.insert(
                name.clone(),
                make_cached(&name, Slot::Head, &[(Stat::CriticalRating, i as i64 * 10)]),
            );
            names.push(name);
        }
        let result = optimize(
            &resolved,
            &names,
            &[goal(Stat::CriticalRating, 0)],
            &HashMap::new(),
            &[],
            None,
        );
        assert_eq!(
            result.gear_set.items[&Slot::Head].name,
            "Head9",
            "optimizer should search all 9 candidates and choose the best"
        );
    }

    #[test]
    fn test_formerly_over_cap_paired_family_candidates_are_allowed() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for i in 1..=9usize {
            let name = format!("Ring{}", i);
            let slot = if i % 2 == 0 {
                Slot::Finger1
            } else {
                Slot::Finger2
            };
            resolved.insert(
                name.clone(),
                make_cached(&name, slot, &[(Stat::CriticalRating, i as i64 * 10)]),
            );
            names.push(name);
        }
        let result = optimize(
            &resolved,
            &names,
            &[goal(Stat::CriticalRating, 0)],
            &HashMap::new(),
            &[],
            None,
        );
        assert_eq!(
            result.gear_set.total(&Stat::CriticalRating),
            170,
            "optimizer should search all 9 ring candidates and choose the best pair"
        );
    }

    #[test]
    fn test_eight_candidates_is_allowed() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for i in 1..=8usize {
            let name = format!("Head{}", i);
            resolved.insert(
                name.clone(),
                make_cached(&name, Slot::Head, &[(Stat::CriticalRating, i as i64 * 10)]),
            );
            names.push(name);
        }
        let result = optimize(
            &resolved,
            &names,
            &[goal(Stat::CriticalRating, 0)],
            &HashMap::new(),
            &[],
            None,
        );
        assert_eq!(result.gear_set.items[&Slot::Head].name, "Head8");
    }

    #[test]
    fn test_eight_per_family_paired_is_allowed() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for i in 1..=8usize {
            let name = format!("Ring{}", i);
            let slot = if i % 2 == 0 {
                Slot::Finger1
            } else {
                Slot::Finger2
            };
            resolved.insert(
                name.clone(),
                make_cached(&name, slot, &[(Stat::CriticalRating, i as i64 * 10)]),
            );
            names.push(name);
        }
        let result = optimize(
            &resolved,
            &names,
            &[goal(Stat::CriticalRating, 0)],
            &HashMap::new(),
            &[],
            None,
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 150);
    }

    #[test]
    fn test_missing_slot_emits_placeholder_warning() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Helm".into(),
            make_cached("Helm", Slot::Head, &[(Stat::CriticalRating, 100)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Helm".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert!(result
            .warnings
            .iter()
            .any(|w| w.contains("no candidates found")));
        assert_eq!(result.gear_set.items[&Slot::Head].name, "Helm");
    }

    #[test]
    fn test_negative_stat_compensated_across_slots() {
        // Negative contributions still add algebraically: -50 + 300 = 250, so another slot can compensate.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "ItemA".into(),
            make_cached(
                "ItemA",
                Slot::Head,
                &[(Stat::CriticalRating, 500), (Stat::TacticalMitigation, -50)],
            ),
        );
        resolved.insert(
            "ItemX".into(),
            make_cached("ItemX", Slot::Chest, &[(Stat::TacticalMitigation, 300)]),
        );
        let goals = vec![goal(Stat::TacticalMitigation, 200)];
        let result = optimize_ok(
            &resolved,
            &["ItemA".to_string(), "ItemX".to_string()],
            &goals,
        );
        assert!(result.feasible);
        assert_eq!(result.gear_set.total(&Stat::TacticalMitigation), 250);
        assert_eq!(result.gear_set.items[&Slot::Head].name, "ItemA");
    }

    #[test]
    fn test_negative_stat_causes_infeasibility() {
        // A negative goal stat may drive the achieved total below zero and must surface as an unmet minimum.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "ItemA".into(),
            make_cached("ItemA", Slot::Head, &[(Stat::TacticalMitigation, -50)]),
        );
        let result = optimize_ok(
            &resolved,
            &["ItemA".to_string()],
            &[goal(Stat::TacticalMitigation, 1)],
        );
        assert!(!result.feasible);
        assert!(matches!(
            result
                .failed_minima
                .iter()
                .find(|(s, _, _)| *s == Stat::TacticalMitigation),
            Some((_, 1, achieved)) if *achieved < 0
        ));
    }

    #[test]
    fn test_negative_stat_on_non_goal_stat_does_not_crash() {
        // Off-goal negatives are ignored by the objective but must still pass through the optimizer safely.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "ItemA".into(),
            make_cached(
                "ItemA",
                Slot::Head,
                &[(Stat::CriticalRating, 300), (Stat::Finesse, -999)],
            ),
        );
        let result = optimize_ok(
            &resolved,
            &["ItemA".to_string()],
            &[goal(Stat::CriticalRating, 300)],
        );
        assert!(result.feasible);
        assert_eq!(result.gear_set.items[&Slot::Head].name, "ItemA");
    }

    // ── Two-handed hand-pool tests ────────────────────────────────────────────

    #[test]
    fn test_two_handed_main_suppresses_attractive_off_hand() {
        // The shield's 999 CR would beat the greatsword's lone 1000 if it
        // could combine with it (1999); a two-handed main must never take a
        // real off-hand, so the best legal build is greatsword + empty off.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Greatsword".into(),
            make_cached_2h("Greatsword", &[(Stat::CriticalRating, 1000)]),
        );
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 999)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Greatsword".to_string(), "Shield".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Greatsword");
        assert_eq!(
            result.gear_set.items[&Slot::OffHand].name,
            "[empty Off-hand]",
            "two-handed main must block the off-hand slot"
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 1000);
    }

    #[test]
    fn test_one_handed_main_combines_with_off_hand() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Sword".into(),
            make_cached("Sword", Slot::MainHand, &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 50)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Sword".to_string(), "Shield".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Sword");
        assert_eq!(result.gear_set.items[&Slot::OffHand].name, "Shield");
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 150);
    }

    #[test]
    fn test_prefers_one_handed_plus_off_hand_when_stats_better() {
        // 1H (100) + off (50) = 150 beats 2H (120) + blocked off.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Greatsword".into(),
            make_cached_2h("Greatsword", &[(Stat::CriticalRating, 120)]),
        );
        resolved.insert(
            "Sword".into(),
            make_cached("Sword", Slot::MainHand, &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 50)]),
        );
        let result = optimize_ok(
            &resolved,
            &[
                "Greatsword".to_string(),
                "Sword".to_string(),
                "Shield".to_string(),
            ],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Sword");
        assert_eq!(result.gear_set.items[&Slot::OffHand].name, "Shield");
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 150);
    }

    #[test]
    fn test_prefers_two_handed_when_stats_better() {
        // 2H (200) beats 1H (100) + off (50) = 150.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Greatsword".into(),
            make_cached_2h("Greatsword", &[(Stat::CriticalRating, 200)]),
        );
        resolved.insert(
            "Sword".into(),
            make_cached("Sword", Slot::MainHand, &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 50)]),
        );
        let result = optimize_ok(
            &resolved,
            &[
                "Greatsword".to_string(),
                "Sword".to_string(),
                "Shield".to_string(),
            ],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Greatsword");
        assert_eq!(
            result.gear_set.items[&Slot::OffHand].name,
            "[empty Off-hand]"
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 200);
    }

    #[test]
    fn test_real_main_required_even_when_it_hurts_the_goal() {
        // Real-items-required: the empty main-hand placeholder is selectable
        // only when the main position has no eligible real item. Here the sole
        // main candidate is a two-handed weapon that hurts the goal, but it
        // must still be equipped (blocking the off-hand) rather than left empty
        // in favor of the shield. (Updated for Task 2: the old behavior let the
        // main hand go empty so the shield could be worn.)
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Cursed Greatsword".into(),
            make_cached_2h("Cursed Greatsword", &[(Stat::CriticalRating, -10)]),
        );
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 100)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Cursed Greatsword".to_string(), "Shield".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(
            result.gear_set.items[&Slot::MainHand].name,
            "Cursed Greatsword"
        );
        assert_eq!(
            result.gear_set.items[&Slot::OffHand].name,
            "[empty Off-hand]",
            "a two-handed main blocks the off-hand even when a shield exists"
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), -10);
    }

    #[test]
    fn test_one_handed_with_negative_off_hand_still_requires_real_off() {
        // Real-items-required: when a real off-hand item exists it must be worn
        // rather than leaving the off-hand empty, even if it hurts the goal.
        // (Updated for Task 2: the old behavior preferred the empty off-hand.)
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Sword".into(),
            make_cached("Sword", Slot::MainHand, &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "Cursed Shield".into(),
            make_cached(
                "Cursed Shield",
                Slot::OffHand,
                &[(Stat::CriticalRating, -40)],
            ),
        );
        let result = optimize_ok(
            &resolved,
            &["Sword".to_string(), "Cursed Shield".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Sword");
        assert_eq!(
            result.gear_set.items[&Slot::OffHand].name,
            "Cursed Shield",
            "a real off-hand must be worn rather than left empty"
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 60);
    }

    #[test]
    fn test_combined_hand_pool_of_twelve_is_allowed() {
        // Six main-hand items plus six off-hand items should be accepted.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for i in 1..=6usize {
            let main = format!("Main{}", i);
            let cached = if i % 2 == 0 {
                make_cached_2h(&main, &[(Stat::CriticalRating, i as i64 * 10)])
            } else {
                make_cached(
                    &main,
                    Slot::MainHand,
                    &[(Stat::CriticalRating, i as i64 * 10)],
                )
            };
            resolved.insert(main.clone(), cached);
            names.push(main);
            let off = format!("Off{}", i);
            resolved.insert(
                off.clone(),
                make_cached(&off, Slot::OffHand, &[(Stat::CriticalRating, i as i64)]),
            );
            names.push(off);
        }
        let result = optimize(
            &resolved,
            &names,
            &[goal(Stat::CriticalRating, 0)],
            &HashMap::new(),
            &[],
            None,
        );
        // Best: Main6 (60, two-handed) beats Main5 (50, 1H) + Off6 (6) = 56.
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 60);
    }

    #[test]
    fn test_formerly_over_cap_combined_hand_candidates_are_allowed() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        let mut names: Vec<String> = Vec::new();
        for i in 1..=7usize {
            let name = format!("Main{}", i);
            resolved.insert(
                name.clone(),
                make_cached(&name, Slot::MainHand, &[(Stat::CriticalRating, i as i64)]),
            );
            names.push(name);
        }
        for i in 1..=6usize {
            let name = format!("Off{}", i);
            resolved.insert(
                name.clone(),
                make_cached(&name, Slot::OffHand, &[(Stat::CriticalRating, i as i64)]),
            );
            names.push(name);
        }
        let result = optimize(
            &resolved,
            &names,
            &[goal(Stat::CriticalRating, 0)],
            &HashMap::new(),
            &[],
            None,
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 13);
    }

    #[test]
    fn test_missing_hand_slots_emit_placeholder_warnings() {
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Helm".into(),
            make_cached("Helm", Slot::Head, &[(Stat::CriticalRating, 100)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Helm".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        for label in ["Main-hand", "Off-hand"] {
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|w| w.contains(label) && w.contains("no candidates found")),
                "expected placeholder warning for {}: {:?}",
                label,
                result.warnings
            );
        }
        assert_eq!(
            result.gear_set.items[&Slot::MainHand].name,
            "[empty Main-hand]"
        );
        assert_eq!(
            result.gear_set.items[&Slot::OffHand].name,
            "[empty Off-hand]"
        );
    }

    // ── Either-hand hand-pool tests (Task 2) ──────────────────────────────────

    #[test]
    fn test_either_hand_item_selectable_in_main_hand() {
        // An Either-hand item paired with an off-hand-only item is best worn in
        // the main hand so both real items can be equipped together.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Versatile Mace".into(),
            make_cached_either("Versatile Mace", &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 50)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Versatile Mace".to_string(), "Shield".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(
            result.gear_set.items[&Slot::MainHand].name,
            "Versatile Mace"
        );
        assert_eq!(result.gear_set.items[&Slot::OffHand].name, "Shield");
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 150);
    }

    #[test]
    fn test_either_hand_item_selectable_in_off_hand() {
        // A main-hand-only item alongside an Either-hand item pushes the
        // Either-hand item into the off-hand so both are equipped.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Sword".into(),
            make_cached("Sword", Slot::MainHand, &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "Versatile Mace".into(),
            make_cached_either("Versatile Mace", &[(Stat::CriticalRating, 50)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Sword".to_string(), "Versatile Mace".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Sword");
        assert_eq!(result.gear_set.items[&Slot::OffHand].name, "Versatile Mace");
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 150);
    }

    #[test]
    fn test_one_either_hand_instance_cannot_dual_wield_but_two_copies_can() {
        // A single owned Either-hand instance fills only one hand, so a goal
        // that needs both hands' worth is infeasible; two owned copies with
        // distinct instance keys may dual-wield to reach it.
        let goals = vec![goal(Stat::CriticalRating, 200)];

        let mut one: HashMap<String, GearItem> = HashMap::new();
        one.insert(
            instance_key(1, Slot::OffHand, "Versatile Mace"),
            make_cached_either("Versatile Mace", &[(Stat::CriticalRating, 100)]),
        );
        let one_names = vec![instance_key(1, Slot::OffHand, "Versatile Mace")];
        let one_result = optimize_ok(&one, &one_names, &goals);
        assert!(!one_result.feasible, "one instance cannot fill both hands");
        assert_eq!(one_result.gear_set.total(&Stat::CriticalRating), 100);

        let mut two = one;
        two.insert(
            instance_key(2, Slot::OffHand, "Versatile Mace"),
            make_cached_either("Versatile Mace", &[(Stat::CriticalRating, 100)]),
        );
        let two_names = vec![
            instance_key(1, Slot::OffHand, "Versatile Mace"),
            instance_key(2, Slot::OffHand, "Versatile Mace"),
        ];
        let two_result = optimize_ok(&two, &two_names, &goals);
        assert!(two_result.feasible, "two copies may dual-wield");
        assert_eq!(
            two_result.gear_set.items[&Slot::MainHand].name,
            "Versatile Mace"
        );
        assert_eq!(
            two_result.gear_set.items[&Slot::OffHand].name,
            "Versatile Mace"
        );
        assert_eq!(two_result.gear_set.total(&Stat::CriticalRating), 200);
    }

    // ── Build Precedence ────────────────────────────────────────────────────

    fn with_builds(mut item: GearItem, builds: &[&str]) -> GearItem {
        item.builds = builds.iter().map(|b| b.to_string()).collect();
        item
    }

    /// Key every item by its position (as `main.rs` does for owned copies),
    /// so same-named copies stay distinct.
    fn keyed(items: Vec<GearItem>) -> (HashMap<String, GearItem>, Vec<String>) {
        let mut resolved = HashMap::new();
        let mut keys = Vec::new();
        for (idx, item) in items.into_iter().enumerate() {
            let key = crate::gear::optimizer_candidate_key(idx, &item);
            keys.push(key.clone());
            resolved.insert(key, item);
        }
        (resolved, keys)
    }

    fn optimize_for_build(
        resolved: &HashMap<String, GearItem>,
        keys: &[String],
        goals: &[StatGoal],
        build: Option<&str>,
    ) -> OptimizeResult {
        optimize(resolved, keys, goals, &HashMap::new(), &[], build)
    }

    fn worn(result: &OptimizeResult, slot: Slot) -> String {
        result.gear_set.items[&slot].name.clone()
    }

    fn worn_pair(result: &OptimizeResult, slot1: Slot, slot2: Slot) -> Vec<String> {
        let mut names = vec![worn(result, slot1), worn(result, slot2)];
        names.sort();
        names
    }

    #[test]
    fn build_precedence_spec_example_picks_the_tagged_item_per_build() {
        let tm = |value| [(Stat::TacticalMastery, value)];
        let (resolved, keys) = keyed(vec![
            with_builds(make_cached("Helm X", Slot::Head, &tm(100)), &["x"]),
            with_builds(make_cached("Helm Y", Slot::Head, &tm(2000)), &["y"]),
            with_builds(make_cached("Helm Empty", Slot::Head, &tm(3000)), &[]),
            make_cached("Helm Missing", Slot::Head, &tm(4000)),
        ]);
        let goals = vec![goal(Stat::TacticalMastery, 1)];

        for (build, expected) in [
            (Some("x"), "Helm X"),
            (Some("X"), "Helm X"),
            (Some("y"), "Helm Y"),
            (Some("Y"), "Helm Y"),
            (Some("z"), "Helm Missing"),
            (None, "Helm Missing"),
        ] {
            let result = optimize_for_build(&resolved, &keys, &goals, build);
            assert_eq!(worn(&result, Slot::Head), expected, "build {build:?}");
            assert!(result.feasible, "build {build:?}");
        }
    }

    #[test]
    fn preferred_item_wins_even_when_it_misses_a_goal() {
        // The ordinary helm alone meets the goal; precedence still takes the
        // tagged one and the miss is reported normally.
        let (resolved, keys) = keyed(vec![
            with_builds(
                make_cached("Tagged Helm", Slot::Head, &[(Stat::TacticalMastery, 100)]),
                &["Healer"],
            ),
            make_cached("Strong Helm", Slot::Head, &[(Stat::TacticalMastery, 4000)]),
        ]);
        let goals = vec![goal(Stat::TacticalMastery, 3000)];

        let named = optimize_for_build(&resolved, &keys, &goals, Some("healer"));
        assert_eq!(worn(&named, Slot::Head), "Tagged Helm");
        assert!(!named.feasible);
        assert_eq!(
            named.failed_minima,
            vec![(Stat::TacticalMastery, 3000, 100)]
        );

        let unnamed = optimize_for_build(&resolved, &keys, &goals, None);
        assert_eq!(worn(&unnamed, Slot::Head), "Strong Helm");
        assert!(unnamed.feasible);
    }

    #[test]
    fn multiple_preferred_candidates_are_resolved_by_stats() {
        let (resolved, keys) = keyed(vec![
            with_builds(
                make_cached("Tagged Low", Slot::Head, &[(Stat::TacticalMastery, 500)]),
                &["x"],
            ),
            with_builds(
                make_cached("Tagged High", Slot::Head, &[(Stat::TacticalMastery, 700)]),
                &["y", "X"],
            ),
            make_cached("Ordinary", Slot::Head, &[(Stat::TacticalMastery, 4000)]),
        ]);
        let goals = vec![goal(Stat::TacticalMastery, 1000)];
        let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(worn(&result, Slot::Head), "Tagged High");
        assert!(!result.feasible);
    }

    #[test]
    fn preferred_copy_is_identified_among_same_named_lookalikes() {
        let (resolved, keys) = keyed(vec![
            make_cached("Twin Helm", Slot::Head, &[(Stat::TacticalMastery, 100)]),
            with_builds(
                make_cached("Twin Helm", Slot::Head, &[(Stat::TacticalMastery, 100)]),
                &["x"],
            ),
        ]);
        let goals = vec![goal(Stat::TacticalMastery, 1)];

        let named = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(named.gear_set.instance_keys[&Slot::Head], keys[1]);
        let unnamed = optimize_for_build(&resolved, &keys, &goals, None);
        assert_eq!(unnamed.gear_set.instance_keys[&Slot::Head], keys[0]);
    }

    #[test]
    fn one_preferred_ring_pairs_with_the_best_ordinary_partner() {
        let ring =
            |name: &str, value| make_cached(name, Slot::Finger1, &[(Stat::TacticalMastery, value)]);
        let (resolved, keys) = keyed(vec![
            with_builds(ring("Tagged Ring", 10), &["x"]),
            ring("Ring A", 1000),
            ring("Ring B", 500),
            ring("Ring C", 2000),
        ]);
        let goals = vec![goal(Stat::TacticalMastery, 3000)];

        let named = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(
            worn_pair(&named, Slot::Finger1, Slot::Finger2),
            vec!["Ring C", "Tagged Ring"]
        );
        assert!(!named.feasible);

        let unnamed = optimize_for_build(&resolved, &keys, &goals, None);
        assert_eq!(
            worn_pair(&unnamed, Slot::Finger1, Slot::Finger2),
            vec!["Ring A", "Ring C"]
        );
        assert!(unnamed.feasible);
    }

    #[test]
    fn two_preferred_copies_beat_pairs_with_one_and_ties_go_to_stats() {
        let ear =
            |name: &str, value| make_cached(name, Slot::Ear1, &[(Stat::TacticalMastery, value)]);
        let goals = vec![goal(Stat::TacticalMastery, 1)];

        let (resolved, keys) = keyed(vec![
            with_builds(ear("Tagged A", 10), &["x"]),
            with_builds(ear("Tagged B", 20), &["x"]),
            ear("Ordinary", 5000),
        ]);
        let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(
            worn_pair(&result, Slot::Ear1, Slot::Ear2),
            vec!["Tagged A", "Tagged B"]
        );

        // Three tagged copies: every two-tagged pair ties on precedence, so
        // stats pick the best two. A repeated tag still counts once, so the
        // doubly listed earring gets no extra weight.
        let (resolved, keys) = keyed(vec![
            with_builds(ear("Tagged Twice", 100), &["x", "X"]),
            with_builds(ear("Tagged High", 1000), &["x"]),
            with_builds(ear("Tagged Mid", 900), &["x"]),
            ear("Ordinary", 5000),
        ]);
        let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(
            worn_pair(&result, Slot::Ear1, Slot::Ear2),
            vec!["Tagged High", "Tagged Mid"]
        );
    }

    #[test]
    fn preferred_two_hander_and_preferred_shield_compete_on_stats() {
        // The greatsword and the shield are both tagged but can never be worn
        // together, so each best legal configuration holds one tagged copy and
        // stats decide between them; the stronger untagged axe holds none.
        let goals = vec![goal(Stat::TacticalMastery, 1)];
        for (greatsword_tm, expected_main, expected_off) in [
            (1000, "Greatsword", "[empty Off-hand]"),
            (700, "Sword", "Shield"),
        ] {
            let (resolved, keys) = keyed(vec![
                with_builds(
                    make_cached_2h("Greatsword", &[(Stat::TacticalMastery, greatsword_tm)]),
                    &["x"],
                ),
                make_cached("Sword", Slot::MainHand, &[(Stat::TacticalMastery, 300)]),
                with_builds(
                    make_cached("Shield", Slot::OffHand, &[(Stat::TacticalMastery, 500)]),
                    &["x"],
                ),
                make_cached_2h("Ordinary Axe", &[(Stat::TacticalMastery, 9000)]),
            ]);
            let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
            assert_eq!(worn(&result, Slot::MainHand), expected_main);
            assert_eq!(worn(&result, Slot::OffHand), expected_off);
        }
    }

    #[test]
    fn two_preferred_one_handed_items_beat_a_preferred_two_hander() {
        let (resolved, keys) = keyed(vec![
            with_builds(
                make_cached_2h("Greatsword", &[(Stat::TacticalMastery, 5000)]),
                &["x", "x"],
            ),
            with_builds(
                make_cached("Sword", Slot::MainHand, &[(Stat::TacticalMastery, 10)]),
                &["x"],
            ),
            with_builds(
                make_cached("Shield", Slot::OffHand, &[(Stat::TacticalMastery, 10)]),
                &["x"],
            ),
        ]);
        let goals = vec![goal(Stat::TacticalMastery, 1000)];
        let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(worn(&result, Slot::MainHand), "Sword");
        assert_eq!(worn(&result, Slot::OffHand), "Shield");
        assert!(!result.feasible);
    }

    #[test]
    fn one_preferred_either_hand_copy_counts_once_but_two_copies_dual_wield() {
        let goals = vec![goal(Stat::TacticalMastery, 1)];
        let ordinary = || {
            vec![
                make_cached("Sword", Slot::MainHand, &[(Stat::TacticalMastery, 1000)]),
                make_cached("Shield", Slot::OffHand, &[(Stat::TacticalMastery, 2000)]),
            ]
        };

        // One copy cannot fill both hands, so it takes the main hand next to
        // the best ordinary off-hand.
        let mut items = vec![with_builds(
            make_cached_either("Dagger", &[(Stat::TacticalMastery, 100)]),
            &["x"],
        )];
        items.extend(ordinary());
        let (resolved, keys) = keyed(items);
        let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(worn(&result, Slot::MainHand), "Dagger");
        assert_eq!(worn(&result, Slot::OffHand), "Shield");

        // Two tagged copies dual-wield over the stronger ordinary items.
        let mut items = vec![
            with_builds(
                make_cached_either("Dagger", &[(Stat::TacticalMastery, 100)]),
                &["x"],
            ),
            with_builds(
                make_cached_either("Dagger", &[(Stat::TacticalMastery, 100)]),
                &["X"],
            ),
        ];
        items.extend(ordinary());
        let (resolved, keys) = keyed(items);
        let result = optimize_for_build(&resolved, &keys, &goals, Some("x"));
        assert_eq!(worn(&result, Slot::MainHand), "Dagger");
        assert_eq!(worn(&result, Slot::OffHand), "Dagger");
        assert_ne!(
            result.gear_set.instance_keys[&Slot::MainHand],
            result.gear_set.instance_keys[&Slot::OffHand]
        );
    }

    #[test]
    fn test_all_zero_real_main_hand_beats_empty_placeholder_on_tie() {
        // A real main-hand item contributing nothing still beats the empty
        // placeholder: real-items-required means the placeholder is not even
        // offered while a real main exists, so the build shows the real item.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Blank Sword".into(),
            make_cached("Blank Sword", Slot::MainHand, &[(Stat::CriticalRating, 0)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Blank Sword".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(result.gear_set.items[&Slot::MainHand].name, "Blank Sword");
        assert_eq!(
            result.gear_set.items[&Slot::OffHand].name,
            "[empty Off-hand]"
        );
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 0);
    }

    #[test]
    fn test_empty_placeholder_selected_when_hand_pool_is_truly_empty() {
        // With no main-hand-eligible item at all, the empty main-hand
        // placeholder becomes selectable so a real off-hand item can be worn.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "Shield".into(),
            make_cached("Shield", Slot::OffHand, &[(Stat::CriticalRating, 40)]),
        );
        let result = optimize_ok(
            &resolved,
            &["Shield".to_string()],
            &[goal(Stat::CriticalRating, 0)],
        );
        assert_eq!(
            result.gear_set.items[&Slot::MainHand].name,
            "[empty Main-hand]"
        );
        assert_eq!(result.gear_set.items[&Slot::OffHand].name, "Shield");
        assert_eq!(result.gear_set.total(&Stat::CriticalRating), 40);
    }

    // ── Virtue family ────────────────────────────────────────────────────────

    #[test]
    fn build_virtue_sets_enumerates_all_distinct_five_combinations() {
        let pool: Vec<VirtueCandidate> = (0..7)
            .map(|idx| virtue(&format!("V{idx}"), &[(Stat::CriticalRating, idx)]))
            .collect();
        let refs: Vec<&VirtueCandidate> = pool.iter().collect();
        let sets = build_virtue_sets(&refs);
        // C(7, 5) = 21
        assert_eq!(sets.len(), 21);
        let mut seen = HashSet::new();
        for set in &sets {
            assert_eq!(set.picks.len(), VIRTUE_SLOT_COUNT);
            let mut names: Vec<&str> = set.picks.iter().map(|p| p.name.as_str()).collect();
            let before = names.len();
            names.sort_unstable();
            names.dedup();
            assert_eq!(
                names.len(),
                before,
                "a set contained a Virtue twice: {set:?}"
            );
            assert!(seen.insert(names), "duplicate set generated: {set:?}");
        }
        assert!(build_virtue_sets(&refs[..4]).is_empty());
    }

    #[test]
    fn virtue_prefilter_drops_only_virtues_with_at_least_five_dominators() {
        let goals = vec![goal(Stat::CriticalRating, 0)];
        // Five strong Virtues dominate "Weak"; "Weak" has exactly five
        // dominators and must go. "Mid" is dominated by the five strong ones
        // too, so it also goes. The strong five themselves are mutually
        // non-dominated.
        let mut pool: Vec<VirtueCandidate> = (0..5)
            .map(|idx| virtue(&format!("Strong{idx}"), &[(Stat::CriticalRating, 100)]))
            .collect();
        pool.push(virtue("Mid", &[(Stat::CriticalRating, 50)]));
        pool.push(virtue("Weak", &[(Stat::CriticalRating, 1)]));
        // Identical Strong Virtues: each is weakly dominated by the other
        // four on ties, giving 4 dominators — fewer than five — so all survive.
        let survivors = virtue_prefilter_survivors(&pool, &goals);
        assert_eq!(survivors, vec![0, 1, 2, 3, 4]);

        // With six identical Virtues, the index tie-break gives the last one
        // five earlier dominators: exactly one of the ties is dropped.
        let six: Vec<VirtueCandidate> = (0..6)
            .map(|idx| virtue(&format!("Same{idx}"), &[(Stat::CriticalRating, 7)]))
            .collect();
        assert_eq!(
            virtue_prefilter_survivors(&six, &goals),
            vec![0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn exactly_five_virtues_are_always_chosen() {
        // (a) Even with a single statless item and seven Virtues, the result
        // slots exactly five, all distinct.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert("Helm".into(), make_cached("Helm", Slot::Head, &[]));
        let names = vec!["Helm".to_string()];
        let goals = vec![goal(Stat::TacticalMastery, 0)];
        let virtues: Vec<VirtueCandidate> = (0..7)
            .map(|idx| virtue(&format!("V{idx}"), &[(Stat::TacticalMastery, 10 + idx)]))
            .collect();

        let result = optimize_with_virtues(&resolved, &names, &goals, &virtues);
        let chosen = chosen_virtue_names(&result);
        assert_eq!(chosen.len(), VIRTUE_SLOT_COUNT);
        let mut distinct = chosen.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), VIRTUE_SLOT_COUNT);
        // The five highest-TM Virtues.
        assert_eq!(chosen, vec!["V2", "V3", "V4", "V5", "V6"]);
        assert_eq!(
            result.gear_set.total(&Stat::TacticalMastery),
            12 + 13 + 14 + 15 + 16
        );
    }

    #[test]
    fn a_strictly_dominant_virtue_is_never_slotted_twice() {
        // (b) "Titan" beats every other Virtue on every goal by a mile; the
        // optimizer must still pick five *distinct* Virtues, i.e. Titan plus
        // the best four others — never Titan five times.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert("Helm".into(), make_cached("Helm", Slot::Head, &[]));
        let names = vec!["Helm".to_string()];
        let goals = vec![
            goal(Stat::CriticalRating, 0),
            goal(Stat::TacticalMastery, 0),
        ];
        let mut virtues = vec![virtue(
            "Titan",
            &[
                (Stat::CriticalRating, 1_000),
                (Stat::TacticalMastery, 1_000),
            ],
        )];
        for idx in 0..6 {
            virtues.push(virtue(
                &format!("Minor{idx}"),
                &[
                    (Stat::CriticalRating, idx),
                    (Stat::TacticalMastery, 6 - idx),
                ],
            ));
        }

        let result = optimize_with_virtues(&resolved, &names, &goals, &virtues);
        let chosen = chosen_virtue_names(&result);
        assert_eq!(chosen.len(), VIRTUE_SLOT_COUNT);
        assert_eq!(
            chosen.iter().filter(|name| *name == "Titan").count(),
            1,
            "Titan must appear exactly once: {chosen:?}"
        );
        assert_eq!(
            result.gear_set.total(&Stat::CriticalRating),
            1_000 + 2 + 3 + 4 + 5
        );

        let oracle = oracle_optimize(&resolved, &names, &goals, &virtues);
        assert_eq!(chosen_virtue_names(&oracle), chosen);
    }

    #[test]
    fn prefilter_keeps_virtue_dominated_by_exactly_four_others() {
        // (c) "Fifth" is dominated by exactly four Virtues (the four
        // "Big" ones) and by nothing else, so it must survive the pre-filter;
        // the oracle picks it as the fifth member alongside the four Big ones.
        // The two "Dud" Virtues are each dominated by everything else and are
        // dropped — but that is irrelevant to the optimum.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert("Helm".into(), make_cached("Helm", Slot::Head, &[]));
        let names = vec!["Helm".to_string()];
        let goals = vec![goal(Stat::Finesse, 0)];
        let mut virtues: Vec<VirtueCandidate> = (0..4)
            .map(|idx| virtue(&format!("Big{idx}"), &[(Stat::Finesse, 100)]))
            .collect();
        virtues.push(virtue("Fifth", &[(Stat::Finesse, 10)]));
        virtues.push(virtue("Dud0", &[(Stat::Finesse, 1)]));
        virtues.push(virtue("Dud1", &[(Stat::Finesse, 1)]));

        let survivors = virtue_prefilter_survivors(&virtues, &goals);
        assert!(
            survivors.contains(&4),
            "Fifth (index 4) must survive the pre-filter: {survivors:?}"
        );

        let production = optimize_with_virtues(&resolved, &names, &goals, &virtues);
        let oracle = oracle_optimize(&resolved, &names, &goals, &virtues);
        let mut expected = vec!["Big0", "Big1", "Big2", "Big3", "Fifth"];
        expected.sort();
        let mut chosen = chosen_virtue_names(&production);
        chosen.sort();
        assert_eq!(chosen, expected);
        assert_eq!(
            result_goal_totals(&production, &goals),
            result_goal_totals(&oracle, &goals)
        );
    }

    #[test]
    fn virtue_base_stats_derive_into_tracked_totals_and_link_to_outgoing_healing() {
        // (d) Through `VirtuesDb::candidates`, Wisdom's Will derives into
        // Lore-master Tactical Mastery and the TM → OH link raises Outgoing
        // Healing; the optimizer then sees those as ordinary tracked totals.
        use crate::base_stats::BaseStatDerivations;
        use crate::virtues::VirtuesDb;
        use std::path::Path;

        const DERIVATIONS: &str = r#"{
            "Beorning": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Brawler": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Burglar": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Captain": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Champion": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Guardian": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Hunter": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Lore-master": {
                "Might": {}, "Agility": {}, "Vitality": {},
                "Will": { "TacticalMastery": 3.0 },
                "Fate": {},
                "Armour": { "PhysicalMitigation": 1.0, "TacticalMitigation": 0.2 }
            },
            "Mariner": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Minstrel": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Rune-keeper": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} },
            "Warden": { "Might": {}, "Agility": {}, "Vitality": {}, "Will": {}, "Fate": {}, "Armour": {} }
        }"#;
        let derivations = BaseStatDerivations::from_json_str(DERIVATIONS, Path::new("<synthetic>"))
            .expect("derivations parse");
        let db = VirtuesDb::from_json_str(
            r#"{
                "Wisdom": { "Will": 100, "TacticalMastery": 50 },
                "A": { "Evade": 1 }, "B": { "Evade": 1 }, "C": { "Evade": 1 },
                "D": { "Evade": 1 }, "E": { "Evade": 1 }
            }"#,
            Path::new("<test>"),
        )
        .expect("virtue db parses");
        let virtues = db
            .candidates("Lore-master", &derivations)
            .expect("candidates build");

        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert("Helm".into(), make_cached("Helm", Slot::Head, &[]));
        let names = vec!["Helm".to_string()];
        let goals = vec![goal(Stat::OutgoingHealing, 0)];

        let result = optimize_with_virtues(&resolved, &names, &goals, &virtues);
        assert!(chosen_virtue_names(&result).contains(&"Wisdom".to_string()));
        // 50 JSON TM + ceil(3.0 × 100) derived TM = 350; the link mirrors it.
        assert_eq!(result.gear_set.total(&Stat::TacticalMastery), 350);
        assert_eq!(result.gear_set.total(&Stat::OutgoingHealing), 350);
        assert_eq!(
            result.gear_set.total(&Stat::Will),
            0,
            "Base stats never appear in tracked totals"
        );
        let wisdom = result
            .gear_set
            .virtues
            .iter()
            .find(|v| v.name == "Wisdom")
            .expect("Wisdom slotted");
        assert_eq!(wisdom.base_stats.get(&Stat::Will), Some(&100));
    }

    #[test]
    fn virtue_supplying_a_goal_stat_flips_the_optimal_item_choice() {
        // (e) Joint choice. Goals: maximize TM subject to CR ≥ 100 (TM is
        // listed first so stage 3 of the comparator prefers TM over surplus
        // CR). Head options: "CritHelm" (CR 100, TM 0) and "TacHelm" (CR 0,
        // TM 60). Without Virtues the only way to meet CR 100 is CritHelm.
        // With a Virtue table containing "Confidence" (CR 100), the search
        // must notice that the Virtue can carry the CR minimum and swap the
        // Head to TacHelm.
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert(
            "CritHelm".into(),
            make_cached("CritHelm", Slot::Head, &[(Stat::CriticalRating, 100)]),
        );
        resolved.insert(
            "TacHelm".into(),
            make_cached("TacHelm", Slot::Head, &[(Stat::TacticalMastery, 60)]),
        );
        let names = vec!["CritHelm".to_string(), "TacHelm".to_string()];
        let goals = vec![
            goal(Stat::TacticalMastery, 0),
            goal(Stat::CriticalRating, 100),
        ];

        let without = optimize_ok(&resolved, &names, &goals);
        assert_eq!(without.gear_set.items[&Slot::Head].name, "CritHelm");

        let mut virtues = vec![virtue("Confidence", &[(Stat::CriticalRating, 100)])];
        for idx in 0..5 {
            virtues.push(virtue(&format!("Filler{idx}"), &[(Stat::Evade, 1)]));
        }
        let with = optimize_with_virtues(&resolved, &names, &goals, &virtues);
        assert_eq!(with.gear_set.items[&Slot::Head].name, "TacHelm");
        assert!(chosen_virtue_names(&with).contains(&"Confidence".to_string()));
        assert!(with.feasible);
        assert_eq!(with.gear_set.total(&Stat::CriticalRating), 100);
        assert_eq!(with.gear_set.total(&Stat::TacticalMastery), 60);

        let oracle = oracle_optimize(&resolved, &names, &goals, &virtues);
        assert_eq!(oracle.gear_set.items[&Slot::Head].name, "TacHelm");
    }

    #[test]
    fn virtue_pool_is_appended_after_every_gear_pool() {
        // The Virtue pool must sit last: the last pool is the one bounded
        // per candidate rather than by component-wise maxima, and the Virtue
        // family's five-set super-candidates are where that distinction
        // matters most (Bug 16).
        let mut resolved: HashMap<String, GearItem> = HashMap::new();
        resolved.insert("Helm".into(), make_cached("Helm", Slot::Head, &[]));
        let names = vec!["Helm".to_string()];
        let goals = vec![goal(Stat::CriticalRating, 0)];
        let (mut pools, _) = build_search_pools(&resolved, &names, &goals, true, None);
        let gear_pool_count = pools.len();
        let virtues: Vec<VirtueCandidate> = (0..5)
            .map(|idx| virtue(&format!("V{idx}"), &[(Stat::CriticalRating, idx)]))
            .collect();
        pools.push(build_virtue_pool(&virtues, &goals, true));
        assert_eq!(pools.len(), gear_pool_count + 1);
        assert!(matches!(
            pools.last().unwrap().choices[0],
            Choice::Virtues { .. }
        ));
        // The component-wise suffix covers only the gear pools (all zero CR
        // here); the Virtue set's 0+1+2+3+4 = 10 CR is credited per
        // candidate inside `DfsState::completion_can_beat`, never summed in.
        let maxima = suffix_goal_maxima(&pools, &goals);
        assert_eq!(maxima.len(), pools.len());
        assert_eq!(maxima[0][0], 0);
        assert_eq!(maxima[gear_pool_count][0], 0);
    }

    fn bare_candidate(name: &str, slot: Slot, stats: &[(Stat, i64)]) -> Choice {
        Choice::Single {
            slot,
            candidate: Candidate {
                key: name.to_string(),
                name: name.to_string(),
                stats: stats.iter().copied().collect(),
                original_slot: slot,
                two_handed: false,
                either_hand: false,
                preferred: false,
                placeholder: false,
            },
        }
    }

    #[test]
    fn last_pool_bound_is_per_candidate_not_component_wise_max() {
        // Bug 16 regression. Goals: maximise Block (priority 1, no floor),
        // then meet Parry >= 12. Head pool: H0 (Pa 5) then H1 (Pa 4). Last
        // pool: L0 (Pa 10) and L1 (Bl 100, Pa 5), both Pareto-maximal.
        //
        // The best build is H0+L0 (Bl 0, Pa 15): every build using L1 leaves
        // Parry unmet. After H0's subtree, the DFS reaches H1. The old
        // component-wise bound credited the fantasy completion
        // (Bl 100 from L1, Pa 10 from L0) = (100, 14): all met and Stage 3
        // Block 100 > 0, so H1 was *not* pruned and both of its leaves were
        // visited (7 nodes). Checking each real last-pool candidate instead:
        // H1+L0 = (0, 14) loses on Stage 3 Parry, H1+L1 = (100, 9) leaves
        // Parry unmet, so H1 is pruned (5 nodes). The answer is unchanged.
        let goals = vec![goal(Stat::Block, 0), goal(Stat::Parry, 12)];
        let pools = vec![
            SearchPool {
                choices: vec![
                    bare_candidate("H0", Slot::Head, &[(Stat::Parry, 5)]),
                    bare_candidate("H1", Slot::Head, &[(Stat::Parry, 4)]),
                ],
            },
            SearchPool {
                choices: vec![
                    bare_candidate("L0", Slot::Chest, &[(Stat::Parry, 10)]),
                    bare_candidate("L1", Slot::Chest, &[(Stat::Block, 100), (Stat::Parry, 5)]),
                ],
            },
        ];

        let (best, nodes) = exact_search_counting(&pools, &goals, &[0, 0]);
        let best = best.expect("search must find a build");
        assert_eq!(best.totals, vec![0, 15]);
        assert_eq!(best.tiebreak_key, vec!["H0".to_string(), "L0".to_string()]);
        assert_eq!(nodes, 5, "H1 must be pruned by the per-candidate bound");

        let untagged = vec![vec![0; 2]; pools.len()];
        let oracle =
            oracle_best_build(&pools, &goals, &untagged).expect("oracle must find a build");
        assert_eq!(oracle.totals, best.totals);
        assert_eq!(oracle.tiebreak_key, best.tiebreak_key);
    }

    fn benchmark_goal_set() -> Vec<StatGoal> {
        BENCHMARK_GOALS
            .iter()
            .map(|(stat, minimum)| goal(*stat, *minimum))
            .collect()
    }

    fn benchmark_pool_label(slot: Slot) -> String {
        match slot {
            Slot::Head => "Hd".to_string(),
            Slot::Chest => "Ch".to_string(),
            Slot::Legs => "Lg".to_string(),
            Slot::Hands => "Ha".to_string(),
            Slot::Feet => "Ft".to_string(),
            Slot::Shoulders => "Sh".to_string(),
            Slot::Back => "Bk".to_string(),
            Slot::Wrist1 => "Wr".to_string(),
            Slot::Wrist2 => "Wr".to_string(),
            Slot::Neck => "Nk".to_string(),
            Slot::Finger1 => "Fi".to_string(),
            Slot::Finger2 => "Fi".to_string(),
            Slot::Ear1 => "Er".to_string(),
            Slot::Ear2 => "Er".to_string(),
            Slot::Pocket => "Po".to_string(),
            Slot::MainHand => "MH+OH".to_string(),
            Slot::OffHand => "OH".to_string(),
            Slot::Ranged => "Ra".to_string(),
            Slot::ClassItem => "Ci".to_string(),
        }
    }

    fn make_benchmark_candidate(
        family: &str,
        frontier_idx: usize,
        original_slot: Slot,
        two_handed: bool,
        either_hand: bool,
    ) -> Candidate {
        let mut stats: HashMap<Stat, i64> = HashMap::new();
        let primary_stat = TRACKED_STATS[frontier_idx % TRACKED_STATS.len()].0;

        for (stat_idx, (stat, _)) in TRACKED_STATS.iter().enumerate() {
            let mut value = ((frontier_idx + stat_idx * 5) % 5) as i64;
            if *stat == Stat::CriticalRating {
                value += 20_000 - 200 * frontier_idx as i64;
            }
            if *stat == Stat::TacticalMastery {
                value += 2_000 + 200 * frontier_idx as i64;
            }
            if *stat == Stat::Finesse {
                value += 10_000 + (frontier_idx % 17) as i64;
            }
            if *stat == primary_stat {
                value += if matches!(
                    primary_stat,
                    Stat::CriticalRating | Stat::TacticalMastery | Stat::Finesse
                ) {
                    50
                } else {
                    8_000
                };
            }
            if value != 0 {
                stats.insert(*stat, value);
            }
        }

        let name = format!("{family}-{frontier_idx:03}");
        Candidate {
            key: format!(
                "bench::{family}::{frontier_idx:04}::{}::{}",
                original_slot.display_name(),
                name
            ),
            name,
            stats,
            original_slot,
            two_handed,
            either_hand,
            preferred: false,
            placeholder: false,
        }
    }

    fn make_benchmark_pool(family: &str, slot: Slot, count: usize) -> Vec<Candidate> {
        (0..count)
            .map(|idx| make_benchmark_candidate(family, idx, slot, false, false))
            .collect()
    }

    fn make_benchmark_paired_pool(
        family: &str,
        slot1: Slot,
        slot2: Slot,
        count: usize,
    ) -> Vec<Candidate> {
        (0..count)
            .map(|idx| {
                let slot = if idx % 2 == 0 { slot1 } else { slot2 };
                make_benchmark_candidate(family, idx, slot, false, false)
            })
            .collect()
    }

    fn make_benchmark_hand_pools(count: usize) -> (Vec<Candidate>, Vec<Candidate>) {
        assert!(
            count >= 8,
            "hand benchmark starts at N = 8 and needs enough items to mix main-hand-only, off-hand-only, and Either-hand categories"
        );

        let main_only = usize::max(2, count / 4);
        let off_only = usize::max(2, count / 4);
        let either = count.checked_sub(main_only + off_only).unwrap_or_else(|| {
            panic!(
                "hand benchmark category split exceeded total candidate count: count={count}, main_only={main_only}, off_only={off_only}"
            )
        });
        assert!(
            either >= 2,
            "hand benchmark needs Either-hand items to exercise the current hand semantics"
        );

        let main_pool: Vec<Candidate> = (0..main_only)
            .map(|idx| make_benchmark_candidate("main", idx, Slot::MainHand, idx % 2 == 0, false))
            .collect();

        let off_only_pool = (0..off_only)
            .map(|idx| {
                make_benchmark_candidate("off", main_only + idx, Slot::OffHand, false, false)
            })
            .collect::<Vec<_>>();

        let either_pool = (0..either)
            .map(|idx| {
                make_benchmark_candidate(
                    "either",
                    main_only + off_only + idx,
                    Slot::OffHand,
                    false,
                    true,
                )
            })
            .collect::<Vec<_>>();

        let mut off_pool = off_only_pool;
        off_pool.extend(either_pool);
        assert_eq!(main_pool.len() + off_pool.len(), count);

        (main_pool, off_pool)
    }

    fn assert_frontier_survives_dominance(label: &str, pool: &[Candidate], goals: &[StatGoal]) {
        let raw_choices = pool
            .iter()
            .cloned()
            .map(|candidate| Choice::Single {
                slot: canonical_slot(candidate.original_slot),
                candidate,
            })
            .collect();
        let kept = dominance_filter(raw_choices, goals);
        assert_eq!(
            kept.len(),
            pool.len(),
            "benchmark pool {label} collapsed under dominance; the generated frontier is invalid"
        );
    }

    fn benchmark_raw_pools(profile: BenchmarkProfile, n: usize) -> HashMap<Slot, Vec<Candidate>> {
        let mut pools = HashMap::new();

        for slot in BENCHMARK_SINGLETON_SLOTS {
            pools.insert(
                slot,
                make_benchmark_pool(
                    benchmark_pool_label(slot).as_str(),
                    slot,
                    profile.singleton_count(n),
                ),
            );
        }

        for (slot1, slot2) in BENCHMARK_PAIRED_FAMILIES {
            pools.insert(
                slot1,
                make_benchmark_paired_pool(
                    benchmark_pool_label(slot1).as_str(),
                    slot1,
                    slot2,
                    profile.paired_count(n),
                ),
            );
        }

        let (main_pool, off_pool) = make_benchmark_hand_pools(profile.hand_count(n));
        pools.insert(Slot::MainHand, main_pool);
        pools.insert(Slot::OffHand, off_pool);

        pools
    }

    fn format_benchmark_counts(entries: &[(String, usize)]) -> String {
        entries
            .iter()
            .map(|(label, count)| format!("{label}:{count}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn benchmark_panic_message(payload: Box<dyn Any + Send>) -> String {
        match payload.downcast::<String>() {
            Ok(message) => *message,
            Err(payload) => match payload.downcast::<&'static str>() {
                Ok(message) => (*message).to_string(),
                Err(_) => "non-string panic payload".to_string(),
            },
        }
    }

    fn benchmark_profiles_from_env() -> Vec<BenchmarkProfile> {
        match env::var("LGO_BENCH_PROFILE") {
            Ok(value) => {
                let profile = match value.as_str() {
                    "Uniform" => BenchmarkProfile::Uniform,
                    "Singles" => BenchmarkProfile::SinglesAtN,
                    "Pairs" => BenchmarkProfile::PairsAtN,
                    "Hands" => BenchmarkProfile::HandsAtN,
                    _ => panic!(
                        "invalid LGO_BENCH_PROFILE={value:?}; expected one of Uniform|Singles|Pairs|Hands"
                    ),
                };
                vec![profile]
            }
            Err(env::VarError::NotPresent) => BenchmarkProfile::all().to_vec(),
            Err(env::VarError::NotUnicode(_)) => {
                panic!("LGO_BENCH_PROFILE must be valid Unicode")
            }
        }
    }

    /// The real 21-Virtue pool from `data/lgo_virtues.json`, derived for a
    /// Lore-master with the committed derivation table. The benchmark uses the
    /// real pool (not a synthetic one) so `docs/Benchmark Testing.txt` numbers
    /// reflect what production actually searches.
    fn benchmark_virtue_candidates() -> Vec<VirtueCandidate> {
        let derivations = crate::base_stats::BaseStatDerivations::load_default()
            .expect("benchmark needs data/base_stat_derivations.json");
        crate::virtues::VirtuesDb::load_default()
            .expect("benchmark needs data/lgo_virtues.json")
            .candidates("Lore-master", &derivations)
            .expect("real Virtue data must derive for Lore-master")
    }

    fn run_benchmark_profile(profile: BenchmarkProfile, n: usize) -> BenchmarkRun {
        let goals = benchmark_goal_set();
        let pools = benchmark_raw_pools(profile, n);
        let virtues = benchmark_virtue_candidates();

        for slot in BENCHMARK_SINGLETON_SLOTS {
            let label = benchmark_pool_label(slot);
            let pool = pools
                .get(&slot)
                .unwrap_or_else(|| panic!("missing singleton benchmark pool {label}"));
            assert_frontier_survives_dominance(&label, pool, &goals);
        }

        for (slot1, _) in BENCHMARK_PAIRED_FAMILIES {
            let label = benchmark_pool_label(slot1);
            let pool = pools
                .get(&slot1)
                .unwrap_or_else(|| panic!("missing paired benchmark pool {label}"));
            assert_frontier_survives_dominance(&label, pool, &goals);
        }

        let main_pool = pools
            .get(&Slot::MainHand)
            .expect("missing main-hand benchmark pool");
        let off_pool = pools
            .get(&Slot::OffHand)
            .expect("missing off-hand benchmark pool");
        let mut combined_hands = main_pool.clone();
        combined_hands.extend(off_pool.iter().cloned());
        assert_frontier_survives_dominance("MH+OH", &combined_hands, &goals);

        let mut raw_pool_sizes = Vec::new();
        let mut post_pool_sizes = Vec::new();
        let mut pair_super_counts = Vec::new();
        let mut search_pools = Vec::new();
        let mut seen = HashSet::new();
        let mut hand_configuration_count = 0usize;

        for slot in Slot::all() {
            let canonical = canonical_slot(slot);
            if !seen.insert(canonical) || canonical == Slot::OffHand {
                continue;
            }

            let raw_count = if canonical == Slot::MainHand {
                main_pool.len() + off_pool.len()
            } else {
                pools
                    .get(&canonical)
                    .unwrap_or_else(|| {
                        panic!("missing benchmark pool {}", canonical.display_name())
                    })
                    .len()
            };
            raw_pool_sizes.push((benchmark_pool_label(canonical), raw_count));

            let pre_choices: Vec<Choice> = if canonical == Slot::MainHand {
                let hands = build_hand_choices(main_pool, off_pool);
                hand_configuration_count = hands.len();
                hands
                    .into_iter()
                    .map(|hands| Choice::Hands { hands })
                    .collect()
            } else if matches!(canonical, Slot::Wrist1 | Slot::Finger1 | Slot::Ear1) {
                let pairs = build_pairs(
                    pools.get(&canonical).unwrap_or_else(|| {
                        panic!("missing paired benchmark pool {}", canonical.display_name())
                    }),
                    canonical,
                    paired_slot2(canonical),
                );
                pair_super_counts.push((benchmark_pool_label(canonical), pairs.len()));
                pairs
                    .into_iter()
                    .map(|pair| Choice::Pair {
                        slot1: canonical,
                        slot2: paired_slot2(canonical),
                        pair,
                    })
                    .collect()
            } else {
                pools
                    .get(&canonical)
                    .unwrap_or_else(|| {
                        panic!(
                            "missing singleton benchmark pool {}",
                            canonical.display_name()
                        )
                    })
                    .iter()
                    .cloned()
                    .map(|candidate| Choice::Single {
                        slot: canonical,
                        candidate,
                    })
                    .collect()
            };

            // Mirrors production's precedence step; a no-op here because
            // benchmark candidates carry no build tags.
            let pre_choices = retain_highest_precedence(pre_choices);
            let post_choices = dominance_filter(pre_choices, &goals);
            post_pool_sizes.push((benchmark_pool_label(canonical), post_choices.len()));
            search_pools.push(SearchPool {
                choices: post_choices,
            });
        }

        // The Virtue family goes last, exactly as in production, so the gear
        // pools are bounded with the Virtue contribution already included.
        let virtue_pool = build_virtue_pool(&virtues, &goals, true);
        let virtue_super_count = virtue_pool.choices.len();
        search_pools.push(virtue_pool);

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let started = Instant::now();
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                exact_search_counting(&search_pools, &goals, &[0_i64; BENCHMARK_GOALS.len()])
            }));
            let _ = match result {
                Ok((best, nodes)) => tx.send(BenchmarkWorkerResult::Completed {
                    elapsed: started.elapsed(),
                    found_build: best.is_some(),
                    nodes,
                }),
                Err(payload) => tx.send(BenchmarkWorkerResult::Panicked(benchmark_panic_message(
                    payload,
                ))),
            };
        });

        let (wall_time, nodes) = match rx.recv_timeout(Duration::from_secs(TIME_LIMIT_SECS)) {
            Ok(BenchmarkWorkerResult::Completed {
                elapsed,
                found_build,
                nodes,
            }) => {
                assert!(
                    found_build,
                    "benchmark search unexpectedly returned no build"
                );
                (BenchmarkWallTime::Completed(elapsed), Some(nodes))
            }
            Ok(BenchmarkWorkerResult::Panicked(message)) => {
                panic!("benchmark worker thread panicked: {message}");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (BenchmarkWallTime::TimedOut, None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("benchmark worker thread disconnected before reporting")
            }
        };

        BenchmarkRun {
            raw_pool_sizes,
            post_pool_sizes,
            pair_super_counts,
            hand_configuration_count,
            virtue_super_count,
            wall_time,
            nodes,
        }
    }

    #[test]
    #[ignore]
    fn benchmark_candidate_scaling() {
        /*
        benchmark_candidate_scaling is an ignored empirical harness for tuning the
        optimizer's candidate-pool scaling from data rather than guesses.

        Run only this benchmark with:
            LGO_RUN_BENCH=1 cargo test --release benchmark_candidate_scaling -- --ignored --nocapture

        Optional isolation:
            LGO_BENCH_PROFILE=Uniform|Singles|Pairs|Hands

        Debug-build timings are meaningless. The benchmark also returns
        immediately unless LGO_RUN_BENCH=1 is set. Edit TIME_LIMIT_SECS above to
        change the per-run cutoff and MAX_N above to cap the escalation range.
        Each N is timed independently; escalation stops at the first run that
        does not finish within TIME_LIMIT_SECS, prints that breaching row as
        >TIME_LIMIT_SECS, and reports the last completed N for each profile. If
        any run times out, that worker thread keeps burning a core; later
        profiles are contaminated and should be re-run individually with
        LGO_BENCH_PROFILE. The pre column is the raw real-item pool size before
        pair/hand expansion; the post column is the search-pool size after the
        optimizer's dominance filter. The virtue supers column is the size of
        the Virtue family's pool (the real 21-Virtue data, Lore-master
        derivation) after the ≥5-dominators pre-filter, 5-combination
        enumeration and combo dominance filter; it does not vary with N.
        */
        let mut should_return = false;
        if cfg!(debug_assertions) {
            println!(
                "WARNING: benchmark_candidate_scaling should be run with --release; debug timings are meaningless."
            );
            should_return = true;
        }
        if env::var("LGO_RUN_BENCH").ok().as_deref() != Some("1") {
            println!("benchmark_candidate_scaling skipped: set LGO_RUN_BENCH=1 to run it.");
            should_return = true;
        }
        if should_return {
            return;
        }

        let profiles = benchmark_profiles_from_env();
        println!("benchmark_candidate_scaling");
        println!(
            "goals: {:?}",
            BENCHMARK_GOALS
                .iter()
                .map(|(stat, minimum)| format!("{stat}:{minimum}"))
                .collect::<Vec<_>>()
        );
        println!("time limit: {TIME_LIMIT_SECS}s per optimization run");
        println!("max N: {MAX_N}");
        if profiles.len() == 1 {
            println!("profile filter: {}", profiles[0].env_label());
        }
        println!("| profile | N | pre pools | post pools | pair supers | hand cfgs | virtue supers | wall time | nodes | nodes/s |");

        let mut summaries = Vec::new();
        let mut warned_contamination = false;
        for profile in profiles {
            let mut last_completed = None;
            let mut breach_at = None;

            for n in 8usize..=MAX_N {
                let run = run_benchmark_profile(profile, n);
                println!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                    profile.label(),
                    n,
                    format_benchmark_counts(&run.raw_pool_sizes),
                    format_benchmark_counts(&run.post_pool_sizes),
                    format_benchmark_counts(&run.pair_super_counts),
                    run.hand_configuration_count,
                    run.virtue_super_count,
                    run.wall_time.display(),
                    run.nodes.map_or("-".to_string(), |n| n.to_string()),
                    match (&run.wall_time, run.nodes) {
                        (BenchmarkWallTime::Completed(e), Some(n)) if e.as_secs_f64() > 0.0 =>
                            format!("{:.0}", n as f64 / e.as_secs_f64()),
                        _ => "-".to_string(),
                    },
                );

                if run.wall_time.completed_within_limit() {
                    last_completed = Some(n);
                } else {
                    breach_at = Some(n);
                    if !warned_contamination {
                        println!(
                            "WARNING: benchmark_candidate_scaling timed out; the runaway worker thread is still consuming a CPU core, so all later profiles are timing-contaminated and should be re-run individually with LGO_BENCH_PROFILE."
                        );
                        warned_contamination = true;
                    }
                    break;
                }
            }

            summaries.push((profile.label(), last_completed, breach_at));
        }

        println!();
        println!("benchmark_candidate_scaling summary");
        for (profile, last_completed, breach_at) in summaries {
            match (last_completed, breach_at) {
                (Some(last), Some(breach)) => {
                    println!("{profile}: last N within {TIME_LIMIT_SECS}s = {last}; breached at N = {breach}");
                }
                (None, Some(breach)) => {
                    println!("{profile}: no run completed within {TIME_LIMIT_SECS}s; first breach at N = {breach}");
                }
                (Some(last), None) => {
                    println!("{profile}: completed through N = {last} without breaching {TIME_LIMIT_SECS}s");
                }
                (None, None) => {
                    println!("{profile}: no runs executed");
                }
            }
        }
    }

    fn run_fuzzer_cases(case_count: usize, seed: u64) {
        let stats = [
            Stat::CriticalRating,
            Stat::TacticalMastery,
            Stat::Finesse,
            Stat::TacticalMitigation,
        ];
        let families = [
            Slot::Head,
            Slot::Chest,
            Slot::Legs,
            Slot::Wrist1,
            Slot::Finger1,
            Slot::Ear1,
            Slot::MainHand,
            Slot::OffHand,
        ];
        let mut rng = Lcg::new(seed);
        // Build Precedence tags and the run's build name come from a separate
        // stream so the original stat/slot case stream stays unchanged.
        let mut tag_rng = Lcg::new(seed ^ 0x6275_696c_6473_7461);
        let tag_options: [&[&str]; 8] = [
            &[],
            &[],
            &[],
            &["x"],
            &["X"],
            &["y"],
            &["x", "x"],
            &["y", "X"],
        ];
        let build_options = [None, Some("x"), Some("X"), Some("y"), Some("z")];

        for case_idx in 0..case_count {
            let build = build_options[tag_rng.range_usize(0, build_options.len() - 1)];
            let mut resolved: HashMap<String, GearItem> = HashMap::new();
            let mut names = Vec::new();
            let family_count = rng.range_usize(2, 4);
            let mut selected_families = Vec::new();
            while selected_families.len() < family_count {
                let family = families[rng.range_usize(0, families.len() - 1)];
                if !selected_families.contains(&family) {
                    selected_families.push(family);
                }
            }

            let mut instance_idx = 0usize;
            for family in selected_families {
                let candidate_count = rng.range_usize(1, 4);
                for local_idx in 0..candidate_count {
                    let slot = match family {
                        Slot::Wrist1 if rng.chance(1, 2) => Slot::Wrist2,
                        Slot::Finger1 if rng.chance(1, 2) => Slot::Finger2,
                        Slot::Ear1 if rng.chance(1, 2) => Slot::Ear2,
                        other => other,
                    };
                    let name = format!("case{}_item{}_{}", case_idx, instance_idx, local_idx);
                    let key = instance_key(instance_idx, slot, &name);
                    instance_idx += 1;
                    let item_stats: Vec<(Stat, i64)> = stats
                        .iter()
                        .map(|stat| (*stat, rng.range_i64(-3, 15)))
                        .collect();
                    // Half of the main-hand candidates are two-handed and
                    // half of the off-hand candidates are Either-hand so the
                    // fuzzer exercises every legal hand combination against
                    // the oracle.
                    let mut cached = if family == Slot::MainHand && rng.chance(1, 2) {
                        make_cached_2h(&name, &item_stats)
                    } else if slot == Slot::OffHand && rng.chance(1, 2) {
                        make_cached_either(&name, &item_stats)
                    } else {
                        make_cached(&name, slot, &item_stats)
                    };
                    cached.builds = tag_options[tag_rng.range_usize(0, tag_options.len() - 1)]
                        .iter()
                        .map(|tag| tag.to_string())
                        .collect();
                    resolved.insert(key.clone(), cached);
                    names.push(key);
                }
            }

            // Every case carries a synthetic Virtue table (5–8 Virtues, small
            // random stats on the same fuzz stats, with a fair share of zeros
            // and exact duplicates so the ≥5-dominators pre-filter and its
            // index tie-break are exercised) so production vs. oracle
            // agreement covers the Virtue family jointly with gear.
            let virtue_count = rng.range_usize(5, 8);
            let virtues: Vec<VirtueCandidate> = (0..virtue_count)
                .map(|virtue_idx| {
                    let virtue_stats: Vec<(Stat, i64)> = stats
                        .iter()
                        .map(|stat| {
                            let value = if rng.chance(1, 3) {
                                0
                            } else {
                                rng.range_i64(0, 6)
                            };
                            (*stat, value)
                        })
                        .collect();
                    virtue(&format!("case{case_idx}_virtue{virtue_idx}"), &virtue_stats)
                })
                .collect();

            let goal_count = rng.range_usize(1, 3);
            let mut goals = Vec::new();
            while goals.len() < goal_count {
                let stat = stats[rng.range_usize(0, stats.len() - 1)];
                if goals.iter().any(|goal: &StatGoal| goal.stat == stat) {
                    continue;
                }
                let minimum = if rng.chance(1, 5) {
                    0
                } else {
                    rng.range_i64(1, 30)
                };
                goals.push(goal(stat, minimum));
            }

            let production = optimize(&resolved, &names, &goals, &HashMap::new(), &virtues, build);
            let oracle = oracle_optimize_for_build(&resolved, &names, &goals, &virtues, build);
            assert_eq!(
                production.gear_set.virtues.len(),
                VIRTUE_SLOT_COUNT,
                "fuzzer case {case_idx}: production must slot exactly five Virtues"
            );
            let mut distinct: Vec<&str> = production
                .gear_set
                .virtues
                .iter()
                .map(|v| v.name.as_str())
                .collect();
            distinct.sort_unstable();
            distinct.dedup();
            assert_eq!(
                distinct.len(),
                VIRTUE_SLOT_COUNT,
                "fuzzer case {case_idx}: production slotted a Virtue twice"
            );
            let production_totals = result_goal_totals(&production, &goals);
            let oracle_totals = result_goal_totals(&oracle, &goals);
            let production_tagged = tagged_copies_by_family(&production, &resolved, build);
            let oracle_tagged = tagged_copies_by_family(&oracle, &resolved, build);
            if production.feasible != oracle.feasible
                || compare_builds(&production_totals, &oracle_totals, &goals) != Ordering::Equal
                || production_tagged != oracle_tagged
            {
                panic!(
                    "fuzzer mismatch case {case_idx}\nbuild: {:?}\ngoals: {:?}\nnames: {:?}\nresolved: {:#?}\nvirtues: {:#?}\nproduction feasible/totals/tagged: {:?} {:?} {:?}\noracle feasible/totals/tagged: {:?} {:?} {:?}",
                    build,
                    goals,
                    names,
                    resolved,
                    virtues,
                    production.feasible,
                    production_totals,
                    production_tagged,
                    oracle.feasible,
                    oracle_totals,
                    oracle_tagged,
                );
            }
        }
    }

    #[test]
    fn differential_fuzzer_matches_oracle_smoke() {
        // Smoke-check the production search against the brute-force oracle on a modest randomized corpus.
        run_fuzzer_cases(250, 0x5eed_1234_abcd_9876);
    }

    #[test]
    #[ignore]
    fn differential_fuzzer_matches_oracle_deep() {
        // Deeper randomized differential run against the same brute-force oracle.
        run_fuzzer_cases(5_000, 0x0dd5_ea51_5eed_f00d);
    }
}
