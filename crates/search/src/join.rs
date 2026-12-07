//! SDD 6.3 stage 2: pair join on a spatial hash of observer cells plus a
//! clock-spread cluster (FR-SL-01).
//!
//! Two events at a known real time gap fix a point; one event fixes only a
//! curve. The join keeps only hypothesis groups where at least two distinct
//! events land in the same observer cell *and* imply recording starts
//! within the clock tolerance of each other, so the surviving candidates
//! already carry a consistent `(x, s)`.
//!
//! The clock tolerance is provisional: it must comfortably exceed the
//! per-event `σ_s,i` or true pairs are lost. SRC-07 re-scores survivors
//! with the exact Gaussian clock term, so a slightly wide tolerance costs
//! work, not correctness.

use std::collections::BTreeSet;
use std::collections::HashMap;

use crate::budget::WorkBudget;
use crate::coarse::Hypothesis;
use crate::error::SearchError;

/// PROVISIONAL(T-4/SRC-06): maximum implied-start spread within a join
/// group, in seconds. Fit heard-time sigmas are expected to be ~0.5–2 s, so
/// 4 s spans several σ while staying selective; refine when measured fit
/// covariances exist. The spread is checked directly rather than through
/// fixed clock bins so hypotheses straddling a bin edge still join.
pub const PROVISIONAL_CLOCK_BIN_S: f64 = 4.0;

/// Mean metres per degree of latitude, matching `coarse`.
const METRES_PER_DEG_LAT: f64 = 111_320.0;

/// Hash cell and clock-bin widths for the pair join.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoinConfig {
    /// Observer cell size in metres. Pass the coarse grid's cell size so
    /// hypotheses generated on the same cell share a key.
    pub cell_size_m: f64,
    /// Reference latitude in degrees for the longitude cell width; use the
    /// grid centre so cells stay roughly square over the region.
    pub reference_lat_deg: f64,
    /// Clock tolerance in seconds; [`PROVISIONAL_CLOCK_BIN_S`] unless
    /// validation says otherwise. Hypotheses in one observer cell join when
    /// their implied starts span at most this much.
    pub clock_bin_s: f64,
}

impl JoinConfig {
    /// Check that all parameters are finite and positive.
    ///
    /// # Errors
    /// Returns [`SearchError::NotFinite`] on any violation.
    pub fn validate(&self) -> Result<(), SearchError> {
        if !self.cell_size_m.is_finite()
            || self.cell_size_m <= 0.0
            || !self.reference_lat_deg.is_finite()
            || self.reference_lat_deg.abs() >= 90.0
            || !self.clock_bin_s.is_finite()
            || self.clock_bin_s <= 0.0
        {
            return Err(SearchError::NotFinite);
        }
        Ok(())
    }
}

/// A `(cell, clock bin)` group shared by at least two distinct events.
#[derive(Debug, Clone)]
pub struct JoinCandidate {
    /// Indices into the hypothesis slice passed to [`join_pairs`].
    pub hypothesis_indices: Vec<usize>,
    /// Distinct event indices covered by the group.
    pub event_indices: BTreeSet<usize>,
    /// Observer cell centre in degrees (lower-left corner plus half a cell).
    pub cell_lat_deg: f64,
    /// See [`Self::cell_lat_deg`].
    pub cell_lon_deg: f64,
    /// Precision-weighted mean implied recording start over the distinct
    /// events, Unix seconds.
    pub implied_start_unix_s: f64,
    /// Standard deviation of the weighted mean, seconds.
    pub clock_sigma_s: f64,
}

/// Spatial hash key: observer cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CellKey {
    lat_cell: i64,
    lon_cell: i64,
}

/// Join hypotheses that share an observer cell and a consistent implied
/// recording start (SDD 6.3 stage 2).
///
/// Within each observer cell, hypotheses are sorted by implied start and
/// scanned as sliding windows spanning at most `clock_bin_s` from the
/// window's first member — a direct spread check that cannot miss pairs
/// straddling a fixed bin edge. Windows that do not extend past an already
/// emitted window's right edge are subsets of it and skipped. Groups
/// containing hypotheses from fewer than two distinct
/// events are dropped: a single event cannot fix a position. Within a
/// surviving group the implied recording start is the inverse-variance
/// weighted mean over the best (lowest Mahalanobis) hypothesis of each
/// distinct event, so a duplicated event does not double-count its clock
/// term.
///
/// The join stage output: surviving candidates plus the truncation flag
/// (SRC-12). When more than `budget.max_pairs` groups survive, the
/// smallest-`clock_sigma_s` candidates are kept and `truncated` is set.
#[derive(Debug, Clone)]
pub struct JoinOutcome {
    /// Multi-event candidates, sorted as before.
    pub candidates: Vec<JoinCandidate>,
    /// True when `budget.max_pairs` cut the candidate list.
    pub truncated: bool,
}

/// # Errors
///
/// Returns [`SearchError::NotFinite`] for an invalid [`JoinConfig`] or a
/// hypothesis with non-finite `implied_start_unix_s` or `clock_sigma_s`,
/// and [`SearchError::InvalidThresholds`] for a zero [`WorkBudget`] limit.
pub fn join_pairs(
    hypotheses: &[Hypothesis],
    config: &JoinConfig,
    budget: &WorkBudget,
) -> Result<JoinOutcome, SearchError> {
    config.validate()?;
    budget.validate()?;
    let lat_step_deg = config.cell_size_m / METRES_PER_DEG_LAT;
    let metres_per_deg_lon =
        METRES_PER_DEG_LAT * config.reference_lat_deg.to_radians().cos().abs().max(0.01);
    let lon_step_deg = config.cell_size_m / metres_per_deg_lon;

    let mut cells: HashMap<CellKey, Vec<(usize, &Hypothesis)>> = HashMap::new();
    for (index, hypothesis) in hypotheses.iter().enumerate() {
        if !hypothesis.implied_start_unix_s.is_finite()
            || !hypothesis.clock_sigma_s.is_finite()
            || hypothesis.clock_sigma_s <= 0.0
        {
            return Err(SearchError::NotFinite);
        }
        let key = CellKey {
            lat_cell: (hypothesis.observer.lat_deg.0 / lat_step_deg).floor() as i64,
            lon_cell: (hypothesis.observer.lon_deg.0 / lon_step_deg).floor() as i64,
        };
        cells.entry(key).or_default().push((index, hypothesis));
    }

    let mut candidates = Vec::new();
    for (key, mut members) in cells {
        members.sort_by(|a, b| {
            a.1.implied_start_unix_s
                .total_cmp(&b.1.implied_start_unix_s)
        });
        // Clock-consistent windows: members `[i, end)` whose implied starts
        // span at most `clock_bin_s` from the window's first member. Every
        // consistent set sits inside the window anchored at its minimum, so
        // scanning each member as anchor covers all of them. A window is
        // emitted only when it reaches past every previously emitted
        // window's right edge — otherwise it is a subset of an already
        // emitted candidate and adds nothing.
        let mut max_emitted_end = 0_usize;
        for (i, anchor) in members.iter().enumerate() {
            let start = anchor.1.implied_start_unix_s;
            // `end` is the first index past the clock window: members are
            // sorted by implied start, so the window is a contiguous range.
            let end = members.get(i + 1..).map_or(members.len(), |rest| {
                rest.iter()
                    .position(|member| member.1.implied_start_unix_s - start > config.clock_bin_s)
                    .map_or(members.len(), |p| i + 1 + p)
            });
            if end <= max_emitted_end {
                continue;
            }
            if let Some(candidate) = window_candidate(
                members.get(i..end).unwrap_or(&[]),
                key,
                lat_step_deg,
                lon_step_deg,
            ) {
                max_emitted_end = end;
                candidates.push(candidate);
            }
        }
    }
    candidates.sort_by(|a, b| {
        a.implied_start_unix_s
            .total_cmp(&b.implied_start_unix_s)
            .then(a.cell_lat_deg.total_cmp(&b.cell_lat_deg))
            .then(a.cell_lon_deg.total_cmp(&b.cell_lon_deg))
    });

    // Work budget: keep the most clock-precise candidates when the join
    // overflows; ties break on the deterministic sort key.
    let truncated = candidates.len() > budget.max_pairs;
    if truncated {
        candidates.sort_by(|a, b| {
            a.clock_sigma_s
                .total_cmp(&b.clock_sigma_s)
                .then(a.implied_start_unix_s.total_cmp(&b.implied_start_unix_s))
                .then(a.cell_lat_deg.total_cmp(&b.cell_lat_deg))
                .then(a.cell_lon_deg.total_cmp(&b.cell_lon_deg))
        });
        candidates.truncate(budget.max_pairs);
        candidates.sort_by(|a, b| {
            a.implied_start_unix_s
                .total_cmp(&b.implied_start_unix_s)
                .then(a.cell_lat_deg.total_cmp(&b.cell_lat_deg))
                .then(a.cell_lon_deg.total_cmp(&b.cell_lon_deg))
        });
    }
    Ok(JoinOutcome {
        candidates,
        truncated,
    })
}

/// Build a join candidate from one clock-consistent window, or `None` when
/// the window covers fewer than two distinct events. The implied recording
/// start is the inverse-variance weighted mean over the best (lowest
/// Mahalanobis) hypothesis of each distinct event.
fn window_candidate(
    window: &[(usize, &Hypothesis)],
    key: CellKey,
    lat_step_deg: f64,
    lon_step_deg: f64,
) -> Option<JoinCandidate> {
    let mut event_indices = BTreeSet::new();
    for (_, hypothesis) in window {
        event_indices.insert(hypothesis.event_index);
    }
    if event_indices.len() < 2 {
        return None;
    }

    let mut best_per_event: HashMap<usize, &Hypothesis> = HashMap::new();
    for (_, hypothesis) in window {
        match best_per_event.get(&hypothesis.event_index) {
            Some(current) if current.maha_distance <= hypothesis.maha_distance => {}
            _ => {
                best_per_event.insert(hypothesis.event_index, hypothesis);
            }
        }
    }
    let (mut weight_sum, mut start_sum) = (0.0, 0.0);
    for hypothesis in best_per_event.values() {
        let weight = 1.0 / (hypothesis.clock_sigma_s * hypothesis.clock_sigma_s);
        weight_sum += weight;
        start_sum += weight * hypothesis.implied_start_unix_s;
    }
    Some(JoinCandidate {
        hypothesis_indices: window.iter().map(|(index, _)| *index).collect(),
        event_indices,
        cell_lat_deg: (key.lat_cell as f64 + 0.5) * lat_step_deg,
        cell_lon_deg: (key.lon_cell as f64 + 0.5) * lon_step_deg,
        implied_start_unix_s: start_sum / weight_sum,
        clock_sigma_s: 1.0 / weight_sum.sqrt(),
    })
}
