//! SDD 6.4 / ADR 0001: the reported confidence region is the measured
//! `2Δ ≤ κ·χ²₂(0.95)` contour of the actual log-posterior, not a covariance
//! ellipse.
//!
//! After [`crate::refine`] returns its optimum, this stage re-scores the
//! same objective on a grid of `(east, north)` offsets around the refined
//! observer. For every cell the recording start `s` is profiled out by a
//! bounded 1-D scan: the Gaussian clock terms are linear in `s`, but the
//! silence term (SDD 6.2 `log(1 − P_detect)`) depends on `s` through the
//! recording window nonlinearly, so an analytic profile would be wrong for
//! exactly the known-time-plus-silence cases that matter. The scan is cheap
//! — predictions depend only on `(east, north)`, so per cell the `(v, d)`
//! Gaussians are computed once and only clock arithmetic repeats.
//!
//! The window adapts: when the contour touches the edge and budget remains,
//! the half-width doubles. Evaluations are cached by grid index, so
//! expansion only pays for the new cells. A region that still touches the
//! final edge — or that the cell budget cut — reports
//! [`ContourRegion::lower_bound`], the honest "radius is a lower bound"
//! flag.
//!
//! `κ` keeps its manifest name but changes meaning (ADR 0001): it scales
//! the contour threshold until ensemble coverage is measured.
//! [`crate::PROVISIONAL_KAPPA`] = 1.0 is the uncalibrated value.

use std::collections::HashMap;

use core_types::LatLon;
use events::EventFit;
use geodesy::LocalFrame;

use crate::clock::{
    clock_log_likelihood, implied_recording_start, known_time_log_likelihood, recording_start_sigma,
};
use crate::coarse::Hypothesis;
use crate::error::SearchError;
use crate::likelihood::event_log_likelihood;
use crate::predict::{Prediction, predict};
use crate::refine::{RefineEnv, RefinedSolution};

/// χ²₂(0.95): the two-degree-of-freedom 95 % quantile the contour
/// threshold scales.
const CHI2_95_2DOF: f64 = 5.991_464_547_107_979;

/// Grid and search parameters for [`contour_region`].
///
/// All values are `PROVISIONAL(G1/G3)`: they bound work and set the floor,
/// and are replaced by ensemble measurements under VAL-04.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContourParams {
    /// Grid spacing in metres.
    pub step_m: f64,
    /// First window half-width in metres.
    pub initial_half_m: f64,
    /// Largest window half-width tried, metres.
    pub max_half_m: f64,
    /// Most grid cells evaluated across all expansions.
    pub max_cells: usize,
    /// The `s` scan spans `max(s_scan_sigma_multiple·σ_s,
    /// s_scan_min_half_width_s)` either side of the Gaussian-profiled
    /// centre.
    pub s_scan_sigma_multiple: f64,
    /// Minimum `s` scan half-width in seconds.
    pub s_scan_min_half_width_s: f64,
    /// `s` scan spacing in seconds.
    pub s_scan_step_s: f64,
    /// Reported radius floor in metres.
    pub floor_m: f64,
}

impl Default for ContourParams {
    fn default() -> Self {
        Self {
            step_m: 50.0,
            initial_half_m: 400.0,
            max_half_m: 1_600.0,
            max_cells: 8_192,
            s_scan_sigma_multiple: 8.0,
            s_scan_min_half_width_s: 3.0,
            s_scan_step_s: 0.25,
            floor_m: 75.0,
        }
    }
}

impl ContourParams {
    /// Check that every parameter is finite and positive where required.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::NotFinite`] on any violation.
    pub fn validate(&self) -> Result<(), SearchError> {
        let values = [
            self.step_m,
            self.initial_half_m,
            self.max_half_m,
            self.s_scan_sigma_multiple,
            self.s_scan_min_half_width_s,
            self.s_scan_step_s,
            self.floor_m,
        ];
        if values.iter().any(|v| !v.is_finite() || *v <= 0.0) || self.max_cells == 0 {
            return Err(SearchError::NotFinite);
        }
        Ok(())
    }
}

/// The measured confidence region around a refined solution.
#[derive(Debug, Clone)]
pub struct ContourRegion {
    /// `(east_m, north_m)` offsets of the grid nodes inside the region,
    /// in the local frame centred on the refined observer.
    pub cells: Vec<[f64; 2]>,
    /// Farthest inside-node distance from the refined observer plus half a
    /// cell diagonal, floored at [`ContourParams::floor_m`]. For an
    /// elongated region this overstates the typical extent — the verdict
    /// gates on [`Self::area_radius_m`] instead (ADR 0001).
    pub region_radius_m: f64,
    /// Area-equivalent radius `sqrt(cells·step²/π)` — the radius of a disc
    /// with the region's area.
    pub area_radius_m: f64,
    /// True when the region touched the final window edge: the reported
    /// extents are lower bounds, not measurements.
    pub lower_bound: bool,
    /// True when [`ContourParams::max_cells`] stopped evaluation before the
    /// window could close; also reported through `lower_bound`.
    pub truncated: bool,
    /// Grid spacing used, metres.
    pub step_m: f64,
    /// Window half-width actually reached, metres.
    pub half_m: f64,
    /// Cell evaluations performed (each costs one `predict` per assigned
    /// event).
    pub evaluations: usize,
}

/// Evaluate the profiled log-posterior at `(east_m, north_m)`.
///
/// Returns `Ok(None)` when the land prior excludes the position.
/// Prediction and scoring errors propagate like [`crate::refine`]'s.
fn eval_cell(
    ctx: &ContourCtx<'_>,
    east_m: f64,
    north_m: f64,
    silence: Option<&dyn Fn(LatLon, f64) -> f64>,
) -> Result<Option<f64>, SearchError> {
    let enu = geodesy::Enu {
        east_m,
        north_m,
        up_m: 0.0,
    };
    let (observer, _height) = ctx
        .frame
        .enu_to_geodetic(enu)
        .map_err(|e| SearchError::Geodesy(e.to_string()))?;
    let mut log_post = ctx.env.prior.log_prior(observer);
    if log_post == f64::NEG_INFINITY {
        return Ok(None);
    }

    let mut fits: Vec<(usize, Prediction)> = Vec::with_capacity(ctx.assignment.len());
    let mut clock: Vec<(f64, f64)> = Vec::with_capacity(ctx.assignment.len());
    for &hyp_index in ctx.assignment {
        let Some(hypothesis) = ctx.hypotheses.get(hyp_index) else {
            return Err(SearchError::NotFinite);
        };
        let Some(fit) = ctx.events.get(hypothesis.event_index) else {
            return Err(SearchError::NotFinite);
        };
        let Some(track) = ctx.env.tracks.get(hypothesis.track_index) else {
            return Err(SearchError::NotFinite);
        };
        let Some(prediction) = predict(
            observer,
            track,
            ctx.env.terrain,
            ctx.env.geoid,
            ctx.env.ear_height_m,
            ctx.env.sound_speed_m_per_s,
        )?
        else {
            return Err(SearchError::Adsb("track is not interpolable".to_owned()));
        };
        log_post += event_log_likelihood(fit, &prediction, ctx.env.budget)?;
        clock.push((
            implied_recording_start(fit, &prediction)?,
            recording_start_sigma(fit, ctx.env.adsb_timing_sigma_s)?,
        ));
        fits.push((hypothesis.event_index, prediction));
    }

    // Profile s by scan: the Gaussian clock part is maximized near the
    // precision-weighted mean of the implied starts, but the silence term
    // (when wired) can move the optimum, so the scan covers
    // ±max(k·σ_s, floor) at `s_scan_step_s` resolution.
    let (s_hat, sigma_s) = clock_centre(&clock, ctx.env.known_time);
    let half_width =
        (ctx.params.s_scan_sigma_multiple * sigma_s).max(ctx.params.s_scan_min_half_width_s);
    let lo = (s_hat - half_width).max(ctx.env.bounds.min_s_unix_s);
    let hi = (s_hat + half_width).min(ctx.env.bounds.max_s_unix_s);
    let mut best_g = f64::NEG_INFINITY;
    let mut s = lo;
    while s <= hi {
        let mut g = known_time_log_likelihood_opt(ctx.env.known_time, s);
        for (event_index, prediction) in &fits {
            let Some(fit) = ctx.events.get(*event_index) else {
                return Err(SearchError::NotFinite);
            };
            g += clock_log_likelihood(fit, prediction, s, ctx.env.adsb_timing_sigma_s)?;
        }
        if let Some(term) = silence {
            g += term(observer, s);
        }
        if g > best_g {
            best_g = g;
        }
        s += ctx.params.s_scan_step_s;
    }
    // A degenerate scan range (clamped to a point) still evaluates s.
    if hi <= lo {
        let mut g = known_time_log_likelihood_opt(ctx.env.known_time, lo);
        for (event_index, prediction) in &fits {
            let Some(fit) = ctx.events.get(*event_index) else {
                return Err(SearchError::NotFinite);
            };
            g += clock_log_likelihood(fit, prediction, lo, ctx.env.adsb_timing_sigma_s)?;
        }
        if let Some(term) = silence {
            g += term(observer, lo);
        }
        best_g = best_g.max(g);
    }
    Ok(Some(log_post + best_g))
}

/// Context shared by every [`eval_cell`] call.
struct ContourCtx<'a> {
    frame: &'a LocalFrame,
    assignment: &'a [usize],
    hypotheses: &'a [Hypothesis],
    events: &'a [EventFit],
    env: &'a RefineEnv<'a>,
    params: &'a ContourParams,
}

/// Precision-weighted centre `s_hat` and combined sigma `σ_s` of the clock
/// terms: per-event implied starts plus the known-time term when present.
fn clock_centre(clock: &[(f64, f64)], known_time: Option<(f64, f64)>) -> (f64, f64) {
    let mut weight_sum = 0.0;
    let mut weighted = 0.0;
    for &(s_i, sigma_i) in clock {
        if sigma_i > 0.0 {
            let w = 1.0 / (sigma_i * sigma_i);
            weight_sum += w;
            weighted += w * s_i;
        }
    }
    if let Some((s_known, sigma_known)) = known_time
        && sigma_known > 0.0
    {
        let w = 1.0 / (sigma_known * sigma_known);
        weight_sum += w;
        weighted += w * s_known;
    }
    if weight_sum <= 0.0 {
        return (0.0, 1.0);
    }
    (weighted / weight_sum, weight_sum.sqrt().recip())
}

/// `log N(s; s_known, σ²_known)` or 0 when no known time is configured.
fn known_time_log_likelihood_opt(known_time: Option<(f64, f64)>, s: f64) -> f64 {
    match known_time {
        Some((s_known, sigma)) => {
            known_time_log_likelihood(s, s_known, sigma).unwrap_or(f64::NEG_INFINITY)
        }
        None => 0.0,
    }
}

/// Measure the `Δ ≤ κ·χ²₂(0.95)/2` contour around `refined`.
///
/// `assignment` is the winning event→hypothesis assignment from
/// [`crate::best_assignment`]; the same fixed assignment is scored at every
/// grid point (re-assigning per cell would multiply the cost and is not
/// what the reference contour does either).
///
/// `silence` is an optional `Fn(observer, s) -> log L_silence` hook: `None`
/// means no silence evidence exists for this run (the current state until
/// SRC-04 wires per-candidate leg sets). When `Some`, it is evaluated at
/// every `(cell, s)` pair of the profile scan.
///
/// # Errors
///
/// Propagates parameter, geodesy, prediction and scoring errors like
/// [`crate::refine`].
#[allow(clippy::too_many_arguments)]
pub fn contour_region(
    refined: &RefinedSolution,
    assignment: &[usize],
    hypotheses: &[Hypothesis],
    events: &[EventFit],
    env: &RefineEnv<'_>,
    params: &ContourParams,
    kappa: f64,
    silence: Option<&dyn Fn(LatLon, f64) -> f64>,
) -> Result<ContourRegion, SearchError> {
    params.validate()?;
    if !kappa.is_finite() || kappa <= 0.0 {
        return Err(SearchError::NotFinite);
    }
    let frame =
        LocalFrame::wgs84(refined.observer).map_err(|e| SearchError::Geodesy(e.to_string()))?;
    let ctx = ContourCtx {
        frame: &frame,
        assignment,
        hypotheses,
        events,
        env,
        params,
    };

    // Cache profiled log-posteriors by integer grid index; expansion reuses
    // every cell already paid for.
    let mut cache: HashMap<(i64, i64), Option<f64>> = HashMap::new();
    let mut half_m = params.initial_half_m;
    let mut truncated = false;
    // Assigned inside the loop before every `break`; `loop` always runs once.
    let mut touches_edge: bool;

    loop {
        let half_cells = (half_m / params.step_m).ceil() as i64;
        // Evaluate the window; cells beyond the budget stay unevaluated and
        // count as outside, which can only shrink the region — flagged via
        // `truncated`/`lower_bound`.
        for i in -half_cells..=half_cells {
            for j in -half_cells..=half_cells {
                let key = (i, j);
                if cache.contains_key(&key) {
                    continue;
                }
                if cache.len() >= params.max_cells {
                    truncated = true;
                    break;
                }
                let score = eval_cell(
                    &ctx,
                    i as f64 * params.step_m,
                    j as f64 * params.step_m,
                    silence,
                )?;
                cache.insert(key, score);
            }
            if truncated {
                break;
            }
        }

        // Region membership at this window: 2(best − score) ≤ κ·χ²₂(0.95).
        let threshold = kappa * CHI2_95_2DOF;
        let best = cache
            .values()
            .filter_map(|score| *score)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut window_edge = false;
        for (&key, &score) in &cache {
            let Some(score) = score else { continue };
            if best.is_finite()
                && 2.0 * (best - score) <= threshold
                && (key.0.abs() == half_cells || key.1.abs() == half_cells)
            {
                window_edge = true;
            }
        }
        touches_edge = window_edge;

        // Expand only while the contour reaches the edge and a doubled
        // window still fits the cell budget.
        let next_half = half_m * 2.0;
        let next_cells = ((next_half / params.step_m).ceil() as i64 * 2 + 1).pow(2) as usize;
        if touches_edge
            && next_half <= params.max_half_m
            && !truncated
            && next_cells <= params.max_cells
        {
            half_m = next_half;
            continue;
        }
        break;
    }

    // Final membership pass over the cache at the reached window.
    let threshold = kappa * CHI2_95_2DOF;
    let best = cache
        .values()
        .filter_map(|score| *score)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut cells = Vec::new();
    let mut rmax = 0.0_f64;
    for (&(i, j), &score) in &cache {
        let Some(score) = score else { continue };
        if !best.is_finite() || 2.0 * (best - score) > threshold {
            continue;
        }
        let (e, n) = (i as f64 * params.step_m, j as f64 * params.step_m);
        cells.push([e, n]);
        rmax = rmax.max(e.hypot(n));
    }

    let half_diagonal = params.step_m / std::f64::consts::SQRT_2;
    let region_radius_m = (rmax + half_diagonal).max(params.floor_m);
    let area_radius_m =
        (cells.len() as f64 * params.step_m * params.step_m / std::f64::consts::PI).sqrt();
    Ok(ContourRegion {
        cells,
        region_radius_m,
        area_radius_m,
        lower_bound: touches_edge || truncated,
        truncated,
        step_m: params.step_m,
        half_m,
        evaluations: cache.len(),
    })
}
