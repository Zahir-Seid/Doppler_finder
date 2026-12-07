//! End-to-end stage orchestration (PIP-01, FR-OUT-04, SDD 10.1).
//!
//! [`analyze`] runs `ingest → decode → detect → fit → match → localize` on a
//! synchronous [`JobCtx`], reporting progress, checking cancellation at every
//! stage boundary and inside the fit loop, and timing each stage for the run
//! manifest. The silence term is not yet computed per candidate, so scoring
//! runs with silence evidence absent — an honest gap, not a fabricated term.

use std::path::Path;
use std::time::Instant;

use adsb::FlightTrack;
use core_types::manifest::StageTiming;
use core_types::{AudioSeconds, CancelReason, Hertz, JobCtx, UtcMillis};
use dsp::{FrontEndConfig, MediaDecoder, StftConfig, WhiteningConfig, spectrogram, whiten};
use events::fit::{FitConfig, HarmonicTrack, TrackPoint, fit_event_from_seeds};
use events::{
    DirectConfig, EventError, EventFit, EventHypothesis, QualityAssessment, QualityConfig,
    fdop_detect, fdop_measure, fit_event_direct,
};
use search::{
    Calibration, CandidateCluster, CoarseEnv, CoarseOutcome, ContourParams, ContourRegion,
    ErrorBudget, GridSpec, JoinCandidate, JoinConfig, JoinOutcome, LandPrior, PosteriorEnv,
    RankedAlternative, RefineBounds, RefineEnv, RefinedSolution, ScoredCandidate, ScoredOutcome,
    VerdictDecision, VerdictInput, VerdictThresholds, WorkBudget, best_assignment,
    coarse_hypotheses, contour_region, decide, ellipsoidal_track, join_pairs, ranked_alternatives,
    refine, score_candidates, top_clusters,
};

use crate::budget::PipelineConfig;
use crate::error::PipelineError;
use crate::progress::ProgressSink;
use crate::stages::Stage;

/// Everything the front-end and event stages need for one recording.
#[derive(Debug, Clone)]
pub struct FrontEndSpec {
    /// Band-limit and decimation settings for the decoded audio.
    pub front_end: FrontEndConfig,
    /// Spectrogram geometry.
    pub stft: StftConfig,
    /// Whitening settings.
    pub whiten: WhiteningConfig,
    /// Doppler template-bank detection settings.
    pub detect: fdop_detect::DetectParams,
    /// Ridge-measurement settings for the track-then-fit estimator (EVT-07).
    pub measure: fdop_measure::MeasureParams,
    /// Direct parametric fit settings.
    pub fit: DirectConfig,
    /// Track-then-fit settings (EVT-07).
    pub track_fit: FitConfig,
    /// Quality gate settings.
    pub quality: QualityConfig,
}

/// Everything the search stages need for one recording.
#[derive(Clone)]
pub struct LocalizeSpec<'a> {
    /// Candidate flight tracks; baro heights are corrected inside.
    pub tracks: &'a [FlightTrack],
    /// Coarse observer grid.
    pub grid: GridSpec,
    /// Shared coarse-stage environment.
    pub coarse_env: CoarseEnv<'a>,
    /// Pair-join settings.
    pub join: JoinConfig,
    /// `(v, d)` error budget reused by scoring and refinement.
    pub error_budget: &'a ErrorBudget,
    /// ADS-B timing sigma, seconds.
    pub adsb_timing_sigma_s: f64,
    /// Optional known recording time `(unix_s, sigma_s)`.
    pub known_time: Option<(f64, f64)>,
    /// Land prior.
    pub prior: &'a dyn LandPrior,
    /// Refinement bounds.
    pub refine_bounds: RefineBounds,
    /// Work budgets for every enumeration stage.
    pub work: WorkBudget,
    /// Contour-region grid and `s`-profile parameters (ADR 0001).
    pub contour: ContourParams,
    /// Cluster radius for posterior summarization, metres.
    pub cluster_radius_m: f64,
    /// Maximum clusters reported.
    pub top_k: usize,
    /// Verdict thresholds.
    pub verdict: VerdictThresholds,
    /// Ellipse calibration (`κ` and version) applied to the refined
    /// covariance before the verdict sees it.
    pub calibration: Calibration,
}

impl std::fmt::Debug for LocalizeSpec<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalizeSpec")
            .field("tracks", &self.tracks.len())
            .field("grid", &self.grid)
            .field("join", &self.join)
            .field("work", &self.work)
            .field("cluster_radius_m", &self.cluster_radius_m)
            .field("top_k", &self.top_k)
            .field("verdict", &self.verdict)
            .field("calibration", &self.calibration)
            .finish_non_exhaustive()
    }
}

/// All inputs for one [`analyze`] run.
pub struct AnalyzeSpec<'a> {
    /// Decoder used by the ingest stage.
    pub decoder: &'a dyn MediaDecoder,
    /// Path handed to the decoder.
    pub media_path: &'a Path,
    /// Front-end and event settings.
    pub front_end: FrontEndSpec,
    /// Search settings.
    pub localize: LocalizeSpec<'a>,
    /// Pipeline configuration (mode, public cell size).
    pub config: PipelineConfig,
}

impl std::fmt::Debug for AnalyzeSpec<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalyzeSpec")
            .field("media_path", &self.media_path)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// A fitted event together with its quality assessment.
#[derive(Debug, Clone)]
pub struct FittedEvent {
    /// Fitted parameters and covariance.
    pub fit: EventFit,
    /// Quality gate outcome; `retained == false` events are excluded from
    /// localization but kept for the report.
    pub assessment: QualityAssessment,
}

/// The search half of a run: clusters, refinement, verdict.
#[derive(Debug, Clone)]
pub struct LocalizeOutcome {
    /// Scored candidates, best first.
    pub scored: Vec<ScoredCandidate>,
    /// Join candidates feeding the scores.
    pub join_candidates: Vec<JoinCandidate>,
    /// Posterior clusters.
    pub clusters: Vec<CandidateCluster>,
    /// Ranked alternatives with margins.
    pub ranked: Vec<RankedAlternative>,
    /// LM-refined winner, when a cluster existed to refine.
    pub refined: Option<RefinedSolution>,
    /// Measured `Δ log-posterior` confidence region around the refined
    /// winner (ADR 0001); `None` when nothing refined or the contour
    /// failed. The refined covariance stays available on
    /// [`RefinedSolution::covariance`] for diagnostics only.
    pub contour: Option<ContourRegion>,
    /// SDD 6.5 verdict.
    pub decision: VerdictDecision,
    /// Indices into the caller's track slice for the aircraft in the winning
    /// assignment, sorted and deduplicated. Empty when nothing was refined.
    pub matched_track_indices: Vec<usize>,
    /// Any stage reported a work-budget truncation.
    pub truncated: bool,
}

/// Everything one [`analyze`] call produced.
#[derive(Debug)]
pub struct AnalyzeOutcome {
    /// Accepted detections, strongest first (harmonic family members
    /// included; `harmonic_of` marks non-primary members).
    pub detections: Vec<fdop_detect::Detection>,
    /// Fitted events with quality assessments.
    pub events: Vec<FittedEvent>,
    /// Detections whose direct fit was refused: an unphysical seed, a curve
    /// that leaves the map, or a singular Hessian. These are candidates the
    /// event model could not measure, not run failures.
    pub refused_fits: usize,
    /// Search outcome, or `None` when no event survived the quality gate.
    pub localize: Option<LocalizeOutcome>,
    /// Per-stage wall times for the run manifest.
    pub stage_timings: Vec<StageTiming>,
    /// Whitened spectrogram-time map the detect stage searched; kept for the
    /// render stage's figures.
    pub zmap: dsp::ZMap,
    /// Any input cap or work budget truncated the run.
    pub truncated: bool,
}

/// Run the synchronous pipeline for one recording (SDD 10.1).
///
/// Stages: ingest, decode, detect, fit, match+localize. The render stage is
/// PIP-05 and reports no work here. Cancellation is checked at every boundary
/// and inside the fit loop; the job deadline is enforced at the same points
/// and the mode wall-time limit after the last stage.
///
/// # Errors
///
/// Returns [`PipelineError::Cancelled`] on cancellation or deadline, and
/// [`PipelineError::StageFailed`] with the failing [`Stage`] otherwise.
pub fn analyze(
    ctx: &JobCtx,
    spec: &AnalyzeSpec<'_>,
    progress: &dyn ProgressSink,
) -> Result<AnalyzeOutcome, PipelineError> {
    spec.localize
        .verdict
        .validate()
        .map_err(|e| PipelineError::InvalidConfig(format!("verdict thresholds: {e}")))?;
    spec.localize
        .refine_bounds
        .validate()
        .map_err(|e| PipelineError::InvalidConfig(format!("refine bounds: {e}")))?;
    let started = Instant::now();
    let mut timings = Vec::new();
    let mut truncated = false;

    // -- ingest ---------------------------------------------------------
    check(ctx)?;
    let stage_start = Instant::now();
    let decoded = spec
        .decoder
        .decode(spec.media_path)
        .map_err(|e| failed(Stage::Ingest, e))?;
    finish(&mut timings, Stage::Ingest, stage_start);
    progress.progress(Stage::Ingest, 1.0);

    // -- decode ---------------------------------------------------------
    check(ctx)?;
    let stage_start = Instant::now();
    let samples = dsp::resample_to_analysis_rate(decoded.samples(), &spec.front_end.front_end)
        .map_err(|e| failed(Stage::Decode, e))?;
    finish(&mut timings, Stage::Decode, stage_start);
    progress.progress(Stage::Decode, 1.0);

    // -- detect ---------------------------------------------------------
    check(ctx)?;
    let stage_start = Instant::now();
    let spectrogram =
        spectrogram(&samples, &spec.front_end.stft).map_err(|e| failed(Stage::Detect, e))?;
    let map = whiten(&spectrogram, &spec.front_end.whiten).map_err(|e| failed(Stage::Detect, e))?;
    let (detections, detect_cut) = fdop_detect::detect_audio(
        &samples,
        spec.front_end.front_end.output_rate_hz,
        &spec.front_end.detect,
    )
    .map_err(|e| failed(Stage::Detect, e))?;
    truncated |= detect_cut > 0;
    finish(&mut timings, Stage::Detect, stage_start);
    progress.progress(Stage::Detect, 1.0);

    // -- fit ------------------------------------------------------------
    check(ctx)?;
    let (fitted, refused_fits) = fit_stage(
        ctx,
        &detections,
        &samples,
        spec.front_end.front_end.output_rate_hz,
        &map,
        &spec.front_end,
        &mut timings,
        progress,
    )?;

    // -- match + localize ----------------------------------------------
    let retained: Vec<EventFit> = fitted
        .iter()
        .filter(|event| event.assessment.retained)
        .map(|event| event.fit)
        .collect();
    let localize = if retained.is_empty() {
        progress.progress(Stage::Match, 1.0);
        progress.progress(Stage::Localize, 1.0);
        None
    } else {
        check(ctx)?;
        let outcome = localize(&retained, spec)?;
        truncated |= outcome.truncated;
        progress.progress(Stage::Match, 1.0);
        progress.progress(Stage::Localize, 1.0);
        Some(outcome)
    };

    // Wall-time budget: research 300 s, service 120 s (SDD 11.3).
    if started.elapsed().as_secs_f64() > spec.config.mode.wall_time_limit_s() {
        return Err(PipelineError::Cancelled(CancelReason::Deadline));
    }

    Ok(AnalyzeOutcome {
        detections,
        events: fitted,
        refused_fits,
        localize,
        stage_timings: timings,
        zmap: map,
        truncated,
    })
}

/// Fit stage: traced ridge fits per detect-level family (EVT-07), the
/// direct-estimator fallback, then post-fit family merges.
#[allow(clippy::too_many_arguments)]
fn fit_stage(
    ctx: &JobCtx,
    detections: &[fdop_detect::Detection],
    samples: &[f32],
    output_rate_hz: f64,
    map: &dsp::ZMap,
    front_end: &FrontEndSpec,
    timings: &mut Vec<StageTiming>,
    progress: &dyn ProgressSink,
) -> Result<(Vec<FittedEvent>, usize), PipelineError> {
    let stage_start = Instant::now();
    let mut families: Vec<FamilyFit> = Vec::new();
    let mut fitted: Vec<FittedEvent> = Vec::new();
    let mut refused_fits = 0usize;
    for detection in detections {
        // Harmonic family members describe the same physical pass as their
        // primary; fitting each would duplicate the event.
        if detection.harmonic_of.is_some() {
            continue;
        }
        check(ctx)?;
        // EVT-07: trace each family member's ridge and fit the joint
        // track-then-fit model; fall back to the direct estimator when the
        // traced fit cannot produce an event.
        let members: Vec<&fdop_detect::Detection> = detections
            .iter()
            .filter(|d| d.id == detection.id || d.harmonic_of == Some(detection.id))
            .collect();
        let event = fit_family(samples, output_rate_hz, detection, &members, map, front_end)?;
        match event {
            Some(family) => families.push(family),
            None => match fit_one(map, detection, front_end)? {
                Some(event) => fitted.push(event),
                None => refused_fits += 1,
            },
        }
    }
    // Families the bank split across different (v, d) grid cells merge here
    // on their traced-fit parameters, then refit jointly (EVT-07).
    fitted.extend(merge_families(families, map, front_end)?);
    finish(timings, Stage::Fit, stage_start);
    progress.progress(Stage::Fit, 1.0);
    Ok((fitted, refused_fits))
}

/// Compose the search stages for one retained-event set (SDD 6.3).
fn localize(events: &[EventFit], spec: &AnalyzeSpec<'_>) -> Result<LocalizeOutcome, PipelineError> {
    let l = &spec.localize;
    let geoid = l.coarse_env.geoid;
    let tracks: Vec<FlightTrack> = l
        .tracks
        .iter()
        .map(|track| ellipsoidal_track(track, geoid))
        .collect::<Result<_, _>>()
        .map_err(|e| failed(Stage::Match, e))?;

    let coarse = coarse_hypotheses(events, &tracks, &l.grid, &l.coarse_env, &l.work)
        .map_err(|e| failed(Stage::Match, e))?;
    let join =
        join_pairs(&coarse.hypotheses, &l.join, &l.work).map_err(|e| failed(Stage::Match, e))?;

    // Silence evidence is per-candidate and not yet computed; `None` is the
    // honest "no silence term" entry (SRC-04 semantics).
    let silence = vec![None; join.candidates.len()];
    let posterior_env = PosteriorEnv {
        budget: l.error_budget,
        adsb_timing_sigma_s: l.adsb_timing_sigma_s,
        known_time: l.known_time,
        silence: &silence,
        prior: l.prior,
    };
    let scored = score_candidates(
        &join.candidates,
        &coarse.hypotheses,
        events,
        &posterior_env,
        &l.work,
    )
    .map_err(|e| failed(Stage::Localize, e))?;
    let clusters = top_clusters(
        &scored.candidates,
        &join.candidates,
        l.top_k,
        l.cluster_radius_m,
    )
    .map_err(|e| failed(Stage::Localize, e))?;
    let ranked = ranked_alternatives(&clusters);
    conclude(
        events,
        spec,
        &tracks,
        &coarse,
        &join,
        &scored,
        clusters,
        ranked,
        &posterior_env,
    )
}

/// Refine the winning cluster, measure its confidence region and decide
/// the verdict — the tail of [`localize`] once clusters exist (ADR 0001).
#[allow(clippy::too_many_arguments)]
fn conclude(
    events: &[EventFit],
    spec: &AnalyzeSpec<'_>,
    tracks: &[FlightTrack],
    coarse: &CoarseOutcome,
    join: &JoinOutcome,
    scored: &ScoredOutcome,
    clusters: Vec<CandidateCluster>,
    ranked: Vec<RankedAlternative>,
    posterior_env: &PosteriorEnv<'_>,
) -> Result<LocalizeOutcome, PipelineError> {
    let l = &spec.localize;
    // One refinement environment feeds both the LM polish and the contour
    // region measured around it (ADR 0001).
    let refine_env = RefineEnv {
        tracks,
        terrain: l.coarse_env.terrain,
        geoid: l.coarse_env.geoid,
        ear_height_m: l.coarse_env.ear_height_m,
        sound_speed_m_per_s: l.coarse_env.sound_speed_m_per_s,
        budget: l.error_budget,
        adsb_timing_sigma_s: l.adsb_timing_sigma_s,
        known_time: l.known_time,
        prior: l.prior,
        bounds: l.refine_bounds,
    };

    // Refine the best member of the best cluster; remember how many distinct
    // events its assignment covers, which tracks it matched, and the
    // assignment itself — the contour scores the same fixed assignment.
    let (refined, assignment, independent_events, matched_track_indices) = refine_winner(
        &clusters,
        &scored.candidates,
        &join.candidates,
        &coarse.hypotheses,
        events,
        posterior_env,
        &refine_env,
    );

    // The measured contour replaces the κ ellipse as the reported region.
    // A failed contour is uncertainty, not an error: the verdict sees an
    // unbounded region and caps at Ambiguous.
    let contour = match (&refined, &assignment) {
        (Some(solution), Some(assign)) => contour_region(
            solution,
            assign,
            &coarse.hypotheses,
            events,
            &refine_env,
            &l.contour,
            l.calibration.kappa,
            None,
        )
        .ok(),
        _ => None,
    };

    let (top_mass, rival_mass) = match clusters.as_slice() {
        [] => (0.0, 0.0),
        [first] => (first.posterior_mass, 0.0),
        [first, second, ..] => (first.posterior_mass, second.posterior_mass),
    };
    let (region_area_radius_m, region_unbounded) = match &contour {
        Some(region) => (region.area_radius_m, region.lower_bound || region.truncated),
        None => (f64::MAX, true),
    };
    let truncated = coarse.truncated
        || join.truncated
        || scored.truncated
        || contour.as_ref().is_some_and(|region| region.truncated);
    let decision = decide(
        &VerdictInput {
            top_mass,
            rival_mass,
            independent_events,
            known_time: l.known_time.is_some(),
            silence_support: false,
            region_area_radius_m,
            region_unbounded,
            truncated,
            veto: false,
        },
        &l.verdict,
    )
    .map_err(|e| failed(Stage::Localize, e))?;

    Ok(LocalizeOutcome {
        scored: scored.candidates.clone(),
        join_candidates: join.candidates.clone(),
        clusters,
        ranked,
        refined,
        contour,
        decision,
        matched_track_indices,
        truncated,
    })
}

/// LM-refine the best member of the best cluster.
///
/// Returns the refined solution, the winning assignment (kept for the
/// contour region), the number of distinct events it covers and the sorted
/// track indices it matched; empty results when there is nothing to refine
/// or the assignment/refinement fails — a failed refinement is uncertainty,
/// not an error, because the coarse answer still stands.
#[allow(clippy::too_many_arguments)]
fn refine_winner(
    clusters: &[CandidateCluster],
    scored: &[ScoredCandidate],
    join_candidates: &[JoinCandidate],
    hypotheses: &[search::Hypothesis],
    events: &[EventFit],
    posterior_env: &PosteriorEnv<'_>,
    refine_env: &RefineEnv<'_>,
) -> (
    Option<RefinedSolution>,
    Option<Vec<usize>>,
    usize,
    Vec<usize>,
) {
    let empty = || (None, None, 0, Vec::new());
    let Some(cluster) = clusters.first() else {
        return empty();
    };
    let Some(&member) = cluster.member_indices.first() else {
        return empty();
    };
    let Some(scored_candidate) = scored.get(member) else {
        return empty();
    };
    let Some(candidate) = join_candidates.get(scored_candidate.candidate_index) else {
        return empty();
    };
    let Ok((assignment, _)) = best_assignment(candidate, hypotheses, events, posterior_env) else {
        return empty();
    };
    let covered = assignment.len();
    let mut matched: Vec<usize> = assignment
        .iter()
        .filter_map(|index| hypotheses.get(*index))
        .map(|hypothesis| hypothesis.track_index)
        .collect();
    matched.sort_unstable();
    matched.dedup();
    let refined = refine(candidate, &assignment, hypotheses, events, refine_env).ok();
    (refined, Some(assignment), covered, matched)
}

/// Cooperative-cancellation and deadline check at a stage boundary.
fn check(ctx: &JobCtx) -> Result<(), PipelineError> {
    if ctx.cancel.is_cancelled() {
        return Err(PipelineError::Cancelled(CancelReason::Client));
    }
    if let Some(deadline) = ctx.deadline
        && UtcMillis::now().get() > deadline.get()
    {
        return Err(PipelineError::Cancelled(CancelReason::Deadline));
    }
    Ok(())
}

/// Record one stage's wall time.
fn finish(timings: &mut Vec<StageTiming>, stage: Stage, started: Instant) {
    timings.push(StageTiming {
        stage: stage.as_str().to_owned(),
        elapsed_s: started.elapsed().as_secs_f64(),
    });
}

/// A traced ridge member kept for a possible cross-family harmonic merge.
struct TracedMember {
    /// Detected tone frequency at CPA, hertz.
    tone_hz: f64,
    /// Received CPA time seed, recording seconds.
    t0r: f64,
    /// Grounds speed seed, m/s.
    v: f64,
    /// Closest-approach distance seed, metres.
    closest_m: f64,
    /// Traced ridge samples.
    points: Vec<TrackPoint>,
}

/// A fitted detect-level family plus its traced members, kept so
/// harmonic-consistent families can be merged and refit (EVT-07).
struct FamilyFit {
    /// The assessed fit for this family alone.
    event: FittedEvent,
    /// Traced members the fit used.
    members: Vec<TracedMember>,
}

/// Trace every family member's ridge on the adaptive spectrogram.
fn trace_members(
    samples: &[f32],
    sample_rate_hz: f64,
    members: &[&fdop_detect::Detection],
    front_end: &FrontEndSpec,
) -> Vec<TracedMember> {
    let sr = sample_rate_hz.round() as u32;
    let min_points = front_end.track_fit.min_points_per_harmonic;
    let mut out = Vec::new();
    for det in members {
        let Some(traced) = fdop_measure::trace_detection(samples, sr, det, &front_end.measure)
        else {
            continue;
        };
        if traced.trace.len() < min_points {
            continue;
        }
        let points: Vec<TrackPoint> = traced
            .trace
            .t
            .iter()
            .zip(&traced.trace.f)
            .filter_map(|(&t, &f)| {
                TrackPoint::new(AudioSeconds(t), Hertz(f), TRACE_VARIANCE_HZ2).ok()
            })
            .collect();
        if points.len() >= min_points {
            out.push(TracedMember {
                tone_hz: det.f0,
                t0r: det.t0r,
                v: det.v,
                closest_m: det.d,
                points,
            });
        }
    }
    out
}

/// Joint track-then-fit over traced members at a known fundamental.
///
/// Returns `Ok(None)` on model refusals so the caller can fall back or try a
/// different grouping.
fn fit_traced_members(
    map: &dsp::ZMap,
    members: &[TracedMember],
    fundamental_hz: f64,
    front_end: &FrontEndSpec,
) -> Result<Option<FittedEvent>, PipelineError> {
    // One track per harmonic index; the longest traced ridge wins duplicates.
    let mut tracks: Vec<HarmonicTrack> = Vec::new();
    for member in members {
        let harmonic = ((member.tone_hz / fundamental_hz).round() as u32).max(1);
        let Ok(track) = HarmonicTrack::new(harmonic, member.points.clone()) else {
            continue;
        };
        if let Some(existing) = tracks.iter_mut().find(|t| t.harmonic == harmonic) {
            if existing.len() < track.len() {
                *existing = track;
            }
        } else {
            tracks.push(track);
        }
    }
    if tracks.is_empty() {
        return Ok(None);
    }

    let mut seeds = Vec::with_capacity(members.len());
    for member in members {
        let harmonic = ((member.tone_hz / fundamental_hz).round() as u32).max(1);
        seeds.push(EventHypothesis {
            heard_at: AudioSeconds(member.t0r),
            fundamental_hz: Hertz(member.tone_hz / f64::from(harmonic)),
            speed_m_per_s: member.v,
            closest_m: member.closest_m,
        });
    }
    let report = match fit_event_from_seeds(
        &tracks,
        core_types::EventId::new_v7(),
        &seeds,
        &front_end.track_fit,
    ) {
        Ok(report) => report,
        Err(
            EventError::NoHypothesis
            | EventError::SingularFit
            | EventError::InsufficientObservations { .. }
            | EventError::InsufficientTrackPoints { .. }
            | EventError::ZeroLength
            | EventError::DuplicateHarmonic(_),
        ) => return Ok(None),
        Err(e) => return Err(failed(Stage::Fit, e)),
    };
    let assessment =
        events::assess(map, &report, &front_end.quality).map_err(|e| failed(Stage::Fit, e))?;
    Ok(Some(FittedEvent {
        fit: report.fit,
        assessment,
    }))
}

/// Fit one detect-level family by ridge tracing plus the joint
/// track-then-fit model (EVT-07). Returns `Ok(None)` when tracing cannot
/// produce an event so the caller can fall back to the direct estimator.
fn fit_family(
    samples: &[f32],
    sample_rate_hz: f64,
    primary: &fdop_detect::Detection,
    members: &[&fdop_detect::Detection],
    map: &dsp::ZMap,
    front_end: &FrontEndSpec,
) -> Result<Option<FamilyFit>, PipelineError> {
    let (fundamental_hz, _) = fdop_detect::family_fit_seed(primary);
    if !(fundamental_hz.is_finite() && fundamental_hz > 0.0) {
        return Ok(None);
    }
    let traced = trace_members(samples, sample_rate_hz, members, front_end);
    if traced.is_empty() {
        return Ok(None);
    }
    let event = fit_traced_members(map, &traced, fundamental_hz, front_end)?;
    Ok(event.map(|event| FamilyFit {
        event,
        members: traced,
    }))
}

/// `PROVISIONAL(EVT-07)`: two fitted families describe the same physical
/// pass when their heard-CPA times agree this closely. Passes in a recording
/// are typically tens of seconds apart; traced fits land within ~2 s of truth.
const MERGE_T0R_S: f64 = 3.0;
/// Speed agreement for a same-pass merge, m/s — generous because single-tone
/// fits on short or noisy ridges can be tens of m/s off.
const MERGE_V_MPS: f64 = 50.0;
/// Accepted ratio band for the two families' fitted fundamentals.
const MERGE_RATIO_TOL: f64 = 0.15;
/// Largest allowed ratio between the two families' distance seeds.
const MERGE_D_RATIO: f64 = 2.5;
/// Lowest candidate fundamental considered when solving a merged grouping,
/// hertz — below this the "fundamental" is almost certainly a subharmonic of
/// the true engine tone.
const MIN_FUNDAMENTAL_HZ: f64 = 60.0;
/// Highest harmonic index assigned to a member tone.
const MAX_HARMONIC: u32 = 12;
/// Mean per-member log-ratio residual tolerated when scoring a candidate
/// fundamental for a merged family.
const MERGE_FIT_TOL: f64 = 0.08;

/// Score a candidate fundamental against member tone frequencies: each member
/// takes its nearest integer harmonic, and the mean absolute log-ratio
/// residual measures how well the set is explained.
fn fundamental_score(members: &[TracedMember], fundamental_hz: f64) -> f64 {
    let mut total = 0.0;
    for member in members {
        let mut best = f64::INFINITY;
        for harmonic in 1..=MAX_HARMONIC {
            let predicted = fundamental_hz * f64::from(harmonic);
            let residual = (member.tone_hz / predicted).ln().abs();
            if residual < best {
                best = residual;
            }
        }
        total += best;
    }
    total / members.len() as f64
}

/// Solve the fundamental for a merged member set: every member tone divided
/// by small integers is a candidate; the lowest mean residual wins, with
/// larger fundamentals preferred on ties (avoids subharmonic collapse).
fn merged_fundamental(members: &[TracedMember]) -> Option<f64> {
    let mut best: Option<(f64, f64)> = None; // (score, fundamental)
    for member in members {
        for n in 1..=6u32 {
            let candidate = member.tone_hz / f64::from(n);
            if !(candidate >= MIN_FUNDAMENTAL_HZ && candidate.is_finite()) {
                continue;
            }
            let score = fundamental_score(members, candidate);
            let better = match best {
                None => true,
                Some((s, f)) => score < s - 1e-9 || ((score - s).abs() <= 1e-9 && candidate > f),
            };
            if better {
                best = Some((score, candidate));
            }
        }
    }
    best.and_then(|(score, f)| (score <= MERGE_FIT_TOL).then_some(f))
}

/// Merge detect-level families whose fitted events are harmonic-consistent:
/// same heard-CPA time, compatible speed/distance seeds and fundamentals in a
/// near-integer ratio. The detect-level grouping keys on grid `(v, d)` seeds,
/// which diverge on short passes; traced fits recover precise values, so the
/// merge runs here and the combined member set is refit jointly.
fn merge_families(
    families: Vec<FamilyFit>,
    map: &dsp::ZMap,
    front_end: &FrontEndSpec,
) -> Result<Vec<FittedEvent>, PipelineError> {
    let mut families = families;
    'outer: loop {
        for i in 0..families.len() {
            for j in (i + 1)..families.len() {
                // Merge check and pooled members while both families are
                // borrowed; the merge commits below once the refit succeeds.
                let pooled = {
                    let (Some(first), Some(second)) = (families.get(i), families.get(j)) else {
                        continue;
                    };
                    let (a, b) = (&first.event.fit, &second.event.fit);
                    let dt0r = (a.heard_at.0 - b.heard_at.0).abs();
                    if dt0r > MERGE_T0R_S {
                        continue;
                    }
                    let dv = (a.speed_m_per_s - b.speed_m_per_s).abs();
                    if dv > MERGE_V_MPS {
                        continue;
                    }
                    let (lo, hi) = if a.fundamental_hz.0 <= b.fundamental_hz.0 {
                        (a.fundamental_hz.0, b.fundamental_hz.0)
                    } else {
                        (b.fundamental_hz.0, a.fundamental_hz.0)
                    };
                    let ratio = hi / lo;
                    // ratio ≈ 1 accepts same-fundamental duplicates: the
                    // bank can split one pass's strongest tone into its own
                    // family while the weaker tones form another, and both
                    // traced fits then land on the same f0. Genuinely equal
                    // fundamentals agree to a percent or two, so the band is
                    // tighter than the harmonic-ratio tolerance.
                    let harmonic_consistent = if ratio <= 1.05 {
                        true
                    } else {
                        let k = ratio.round();
                        k >= 2.0 && (ratio - k).abs() <= MERGE_RATIO_TOL
                    };
                    if !harmonic_consistent {
                        continue;
                    }
                    let d_lo = a.closest_m.0.min(b.closest_m.0);
                    let d_hi = a.closest_m.0.max(b.closest_m.0);
                    if !(d_lo > 0.0 && (d_hi / d_lo) <= MERGE_D_RATIO) {
                        continue;
                    }
                    let mut members: Vec<TracedMember> = Vec::new();
                    members.extend(first.members.iter().map(clone_member));
                    members.extend(second.members.iter().map(clone_member));
                    merged_fundamental(&members).map(|fundamental| (fundamental, members))
                };
                let Some((fundamental, members)) = pooled else {
                    continue;
                };
                let Some(event) = fit_traced_members(map, &members, fundamental, front_end)? else {
                    continue;
                };
                families.remove(j);
                families.remove(i);
                families.insert(i, FamilyFit { event, members });
                continue 'outer;
            }
        }
        break;
    }
    Ok(families.into_iter().map(|f| f.event).collect())
}

fn clone_member(member: &TracedMember) -> TracedMember {
    TracedMember {
        tone_hz: member.tone_hz,
        t0r: member.t0r,
        v: member.v,
        closest_m: member.closest_m,
        points: member.points.clone(),
    }
}

/// Per-point frequency variance for traced ridge samples.
/// `PROVISIONAL(EVT-07)`: the reference derives measurement noise per frame;
/// a constant keeps every point equally weighted until that lands.
const TRACE_VARIANCE_HZ2: f64 = 0.25;

/// `None` means the event model refused this candidate: its seed is
/// unphysical, the modelled curve leaves the map, or the Hessian is singular.
/// Those are event-level refusals, not stage failures, so the caller keeps the
/// other detections.
fn fit_one(
    map: &dsp::ZMap,
    detection: &fdop_detect::Detection,
    front_end: &FrontEndSpec,
) -> Result<Option<FittedEvent>, PipelineError> {
    let (fundamental_hz, harmonics) = fdop_detect::family_fit_seed(detection);
    let hypothesis = EventHypothesis {
        heard_at: AudioSeconds(detection.t0r),
        fundamental_hz: Hertz(fundamental_hz),
        speed_m_per_s: detection.v,
        closest_m: detection.d,
    };
    let report = match fit_event_direct(
        map,
        core_types::EventId::new_v7(),
        &hypothesis,
        &harmonics,
        &front_end.fit,
    ) {
        Ok(report) => report,
        Err(EventError::NoHypothesis | EventError::SingularFit) => return Ok(None),
        Err(e) => return Err(failed(Stage::Fit, e)),
    };
    let assessment =
        events::assess(map, &report, &front_end.quality).map_err(|e| failed(Stage::Fit, e))?;
    Ok(Some(FittedEvent {
        fit: report.fit,
        assessment,
    }))
}

/// Wrap a stage error with its stage identity.
fn failed(stage: Stage, error: impl std::fmt::Display) -> PipelineError {
    PipelineError::StageFailed {
        stage,
        message: error.to_string(),
    }
}
