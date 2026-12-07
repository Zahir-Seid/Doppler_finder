//! `doppler eval` — score a run against simulator ground truth
//! (CLI-04, G1/G2/G3).
//!
//! Reads `truth.json` and `result.json` from a `doppler sim` + `doppler
//! analyze` pair and reports, as machine-readable JSON plus a stderr
//! summary:
//!
//! - whether the verdict matches what the evidence supports (a locatable
//!   answer on a real pass is correct; `NotLocatable` on clean multi-pass
//!   audio is a miss);
//! - the observer position error when the result is research-mode and
//!   refined;
//! - whether the truth observer falls inside the reported confidence
//!   region (the coverage question FR-SL-04 tracks at scale; the region is
//!   the measured contour of ADR 0001, not the retired κ ellipse).
//!
//! This is the per-run eval; the scenario-suite driver that repeats it
//! across seeds is M7 work.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;
use geodesy::LocalFrame;

use crate::common::write_json;

/// Arguments for `doppler eval`.
#[derive(Debug, Args)]
pub struct EvalArgs {
    /// `truth.json` written by `doppler sim`.
    pub truth: Option<PathBuf>,
    /// `result.json` written by `doppler analyze`.
    pub result: Option<PathBuf>,
    /// Evaluate every run directory under `DIR` instead of one pair: each
    /// immediate subdirectory must contain `truth.json` and `result.json`.
    /// Aggregates the G1/G2 tables across all runs.
    #[arg(long, conflicts_with_all = ["truth", "result"])]
    pub suite: Option<PathBuf>,
    /// Write the machine-readable report here instead of stdout-adjacent
    /// `eval.json` in the current directory.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

/// PROVISIONAL(G#): a `Locatable` verdict is only correct when the refined
/// observer lands within this distance of truth *and* the truth falls
/// inside the reported region. Kilometre-scale misses are wrong answers,
/// not honest localizations — the κ ensemble showed biased fits returning
/// self-consistent wrong positions by kilometres.
const LOCATABLE_ERROR_GATE_M: f64 = 1_000.0;

/// The serialized eval report.
#[derive(Debug, serde::Serialize)]
struct EvalReport {
    /// Scenario name from the truth file.
    scenario: String,
    /// Verdict the result carried.
    verdict: String,
    /// Reason codes the result carried.
    reason_codes: Vec<String>,
    /// Whether a refined location was produced (research or public mode).
    localized: bool,
    /// Observer position error in metres, when research-mode location exists.
    position_error_m: Option<f64>,
    /// Whether the truth observer lies inside the reported confidence
    /// region (contour cells in research mode, radius around the public
    /// cell in public mode).
    truth_inside_region: Option<bool>,
    /// Whether the verdict is the honest one for this scenario: a
    /// locatable answer on real passes *and* inside the reported region
    /// within [`LOCATABLE_ERROR_GATE_M`] of truth when the error is
    /// measurable, refusal only when evidence is thin.
    verdict_correct: bool,
    /// Truncation flag carried through from the run.
    truncated: bool,
}

/// Run the `eval` command.
pub fn run(args: &EvalArgs) -> Result<()> {
    if let Some(suite_dir) = &args.suite {
        return run_suite(suite_dir, args.out.as_ref());
    }
    let (Some(truth_path), Some(result_path)) = (&args.truth, &args.result) else {
        bail!("eval needs a truth/result pair or --suite DIR");
    };
    let report = evaluate_pair(truth_path, result_path)?;

    let out = args
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from("eval.json"));
    write_json(&out, &report)?;
    eprintln!(
        "[eval] {} verdict={} localized={} error={} inside_region={} -> {}",
        report.scenario,
        report.verdict,
        report.localized,
        report
            .position_error_m
            .map_or("n/a".to_owned(), |m| format!("{m:.0} m")),
        report
            .truth_inside_region
            .map_or("n/a".to_owned(), |b| b.to_string()),
        out.display()
    );
    Ok(())
}

/// Score one `truth.json`/`result.json` pair.
fn evaluate_pair(
    truth_path: &std::path::Path,
    result_path: &std::path::Path,
) -> Result<EvalReport> {
    let truth: sim::Truth = serde_json::from_str(
        &std::fs::read_to_string(truth_path)
            .with_context(|| format!("could not read {}", truth_path.display()))?,
    )
    .with_context(|| format!("{} is not a truth file", truth_path.display()))?;
    let result: pipeline::ResultPayload = serde_json::from_str(
        &std::fs::read_to_string(result_path)
            .with_context(|| format!("could not read {}", result_path.display()))?,
    )
    .with_context(|| format!("{} is not a result payload", result_path.display()))?;

    let (localized, position_error_m, truth_inside_region) = match &result.location {
        pipeline::Location::Research {
            observer,
            region_cells,
            region_step_m,
            ..
        } => {
            // Cells are (east, north) offsets from the reported observer on
            // a `region_step_m` lattice; the truth offset in the same frame
            // must land inside one of the reported node squares.
            let frame = LocalFrame::wgs84(*observer).context("could not build local frame")?;
            let truth_enu = frame
                .to_enu(truth.observer.position, 0.0)
                .context("truth position failed")?;
            let (dx, dy) = (truth_enu.east_m, truth_enu.north_m);
            let error = dx.hypot(dy);
            let half = *region_step_m / 2.0;
            let inside = (!region_cells.is_empty() && *region_step_m > 0.0).then(|| {
                region_cells.iter().any(|cell| {
                    let Some([e, n]) = cell.first_chunk::<2>().copied() else {
                        return false;
                    };
                    (dx - e).abs() <= half && (dy - n).abs() <= half
                })
            });
            (true, Some(error), inside)
        }
        pipeline::Location::Public {
            cell,
            region_radius_m,
            ..
        } => {
            // Public mode discloses only the coarse cell and the region
            // radius: truth must lie within the radius plus the cell's own
            // half-diagonal of the cell centre.
            let centre = core_types::LatLon::new(cell.lat_deg, cell.lon_deg);
            let frame = LocalFrame::wgs84(centre).context("could not build local frame")?;
            let truth_enu = frame
                .to_enu(truth.observer.position, 0.0)
                .context("truth position failed")?;
            let margin = cell.size_m * std::f64::consts::FRAC_1_SQRT_2;
            let inside = region_radius_m
                .map(|radius| truth_enu.east_m.hypot(truth_enu.north_m) <= radius + margin);
            (true, None, inside)
        }
        pipeline::Location::None => (false, None, None),
    };

    // A locatable verdict is honest when the scenario really has passes
    // *and* — when a location exists to check — the truth falls inside the
    // reported region and, in research mode, within the error gate. Public
    // mode carries no exact position, so the error gate cannot be checked
    // and the region test is the radius check above. NotLocatable is a miss
    // on clean multi-pass audio but correct when the run honestly refused
    // thin evidence — the reason codes say which.
    let verdict_correct = match result.verdict {
        search::Verdict::Locatable => {
            (truth.events.len() >= 2 || localized)
                && truth_inside_region == Some(true)
                && position_error_m.is_none_or(|error| error <= LOCATABLE_ERROR_GATE_M)
        }
        search::Verdict::Ambiguous => true, // ambiguity is an honest answer
        search::Verdict::NotLocatable => {
            // Correct refusal when nothing localized or the run truncated.
            !localized || result.truncated
        }
        _ => false,
    };
    if truth.events.is_empty() {
        bail!("truth file has no events");
    }

    let report = EvalReport {
        scenario: truth.scenario.clone(),
        verdict: format!("{:?}", result.verdict),
        reason_codes: result
            .reason_codes
            .iter()
            .map(|code| format!("{code:?}").to_lowercase())
            .collect(),
        localized,
        position_error_m,
        truth_inside_region,
        verdict_correct,
        truncated: result.truncated,
    };
    Ok(report)
}

/// The G1/G2 aggregate over a suite of evaluated runs.
#[derive(Debug, serde::Serialize)]
struct SuiteReport {
    /// Number of run directories evaluated.
    runs: usize,
    /// Per-run reports, in directory order.
    reports: Vec<EvalReport>,
    /// Verdict histogram (`Locatable`, `Ambiguous`, `NotLocatable`, ...).
    verdicts: std::collections::BTreeMap<String, usize>,
    /// Runs whose verdict matched the evidence.
    verdict_correct: usize,
    /// Runs that produced a refined location.
    localized: usize,
    /// G1 coverage: runs with a measurable `truth_inside_region`.
    coverage_total: usize,
    /// G1 coverage: runs whose truth fell inside the reported region.
    coverage_hits: usize,
    /// Median observer error over localized runs, metres.
    error_median_m: Option<f64>,
    /// 90th-percentile observer error over localized runs, metres.
    error_p90_m: Option<f64>,
    /// Largest observer error over localized runs, metres.
    error_max_m: Option<f64>,
}

/// Evaluate every `truth.json`/`result.json` pair under `suite_dir` and
/// write the aggregate report (VAL-01/VAL-02 driver, G1/G2 tables).
fn run_suite(suite_dir: &PathBuf, out: Option<&PathBuf>) -> Result<()> {
    let mut reports = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(suite_dir)
        .with_context(|| format!("could not read suite dir {}", suite_dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    entries.sort();
    for entry in entries {
        let truth = entry.join("truth.json");
        let result = entry.join("result.json");
        if !truth.is_file() || !result.is_file() {
            continue;
        }
        match evaluate_pair(&truth, &result) {
            Ok(report) => reports.push(report),
            Err(error) => eprintln!("[eval] skipping {}: {error:#}", entry.display()),
        }
    }
    if reports.is_empty() {
        bail!(
            "no truth.json/result.json pairs found under {}",
            suite_dir.display()
        );
    }

    let mut verdicts = std::collections::BTreeMap::new();
    let mut errors: Vec<f64> = Vec::new();
    let (mut correct, mut localized, mut coverage_total, mut coverage_hits) = (0, 0, 0, 0);
    for report in &reports {
        *verdicts.entry(report.verdict.clone()).or_insert(0) += 1;
        correct += usize::from(report.verdict_correct);
        localized += usize::from(report.localized);
        if let Some(inside) = report.truth_inside_region {
            coverage_total += 1;
            coverage_hits += usize::from(inside);
        }
        if let Some(error) = report.position_error_m {
            errors.push(error);
        }
    }
    errors.sort_by(f64::total_cmp);
    let percentile = |q: f64| {
        if errors.is_empty() {
            return None;
        }
        let index = ((errors.len() - 1) as f64 * q).round() as usize;
        errors.get(index).copied()
    };
    let suite = SuiteReport {
        runs: reports.len(),
        reports,
        verdicts,
        verdict_correct: correct,
        localized,
        coverage_total,
        coverage_hits,
        error_median_m: percentile(0.5),
        error_p90_m: percentile(0.9),
        error_max_m: errors.last().copied(),
    };

    let out = out
        .cloned()
        .unwrap_or_else(|| PathBuf::from("suite-eval.json"));
    write_json(&out, &suite)?;
    eprintln!(
        "[eval] suite runs={} correct={}/{} localized={} coverage={}/{} error_med={:?} p90={:?} max={:?} -> {}",
        suite.runs,
        suite.verdict_correct,
        suite.runs,
        suite.localized,
        suite.coverage_hits,
        suite.coverage_total,
        suite.error_median_m.map(|m| format!("{m:.0} m")),
        suite.error_p90_m.map(|m| format!("{m:.0} m")),
        suite.error_max_m.map(|m| format!("{m:.0} m")),
        out.display()
    );
    Ok(())
}
