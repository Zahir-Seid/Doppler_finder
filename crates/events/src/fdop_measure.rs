//! Event measurement: ridge tracing for a survey detection (EVT-07).
//!
//! Ported from `fdop-core/src/measure.rs` — the tracing half only. The
//! reference interleaves guided tracing with its own per-trace constant-velocity
//! fit (`guided_rounds`); here the traced ridge is handed to our joint
//! track-then-fit estimator (`fit::fit_event_from_seeds`) instead, so the
//! fit-round machinery lands in a later increment.
//!
//! 1. Adaptive STFT around the detection: window from the expected maximum
//!    chirp rate (`win ~ 1/sqrt(RoC)`, at least [`MIN_MAIN_WIN_S`]), hop
//!    `MeasureParams::hop_s`, bins <= `df_max`, band from the detection's
//!    asymptotes; rows median-normalised over a wide context so the pass does
//!    not raise its own noise floor.
//! 2. Model-guided ridge trace: at every frame, choose the nearest qualifying
//!    local peak within `band` Hz of the current model curve, so a louder
//!    neighbouring ridge does not win solely on strength.
//!
//! Verbatim port of the tracing half: spectrogram indexing and single-letter
//! names trip the same style lints as `fdop_detect.rs`, so the same allow set
//! applies.
#![allow(clippy::indexing_slicing)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::float_cmp)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::redundant_closure)]
#![allow(clippy::needless_for_each)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::single_match_else)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::used_underscore_binding)]

use super::fdop_detect::{LinSpec as Spec, median_f64, pcm_frame_support, stft_band_db};
use super::fdop_physics::{cv_curve, readouts, window_for_roc};
use super::fdop_trace::{Trace, guided_raw_ridge_peak, guided_ridge_peak_with_exclusion};

/// Settings for the measurement stage.
///
/// Ported from the reference `MeasureParams`; the `PROVISIONAL(G1)` values are
/// the reference defaults pending the simulator suite.
#[derive(Debug, Clone, Copy)]
pub struct MeasureParams {
    /// Speed of sound, metres per second.
    pub c: f64,
    /// Spectrogram hop for measurement, seconds.
    pub hop_s: f64,
    /// Maximum frequency-bin width, hertz.
    pub df_max: f64,
    /// Row-normalisation context on each side of the event, seconds.
    pub context_s: f64,
    /// Minimum ridge SNR, dB.
    pub min_snr: f64,
    /// Minimum ridge robust-z.
    pub min_z: f64,
    /// Minimum traced points for a usable ridge.
    pub min_points: usize,
    /// Minimum continuous retained ridge span on each side of the CPA, seconds.
    pub min_side_s: f64,
    /// Least [`drop_traversed`] of an event that counts.
    pub min_drop_traversed: f64,
    /// Maximum fit RMS, hertz.
    pub max_rmse_hz: f64,
    /// Guided trace/fit rounds in the reference; kept for parity.
    pub rounds: usize,
    /// Free-reseed recovery flag from the reference; unused until the
    /// fit-round machinery lands.
    pub free_reseed: bool,
}

impl Default for MeasureParams {
    fn default() -> Self {
        Self {
            c: 343.0,
            hop_s: 0.1,
            df_max: 0.25,
            context_s: 600.0,
            min_snr: 3.0,
            min_z: 4.0,
            min_points: 80,
            min_side_s: 8.0,
            min_drop_traversed: 0.15,
            max_rmse_hz: 1.5,
            rounds: 3,
            free_reseed: true,
        }
    }
}

/// Shortest window (s) of an event's main spectrogram. A shorter one's main lobe
/// would fill the noise reference around the steady sides of a pass.
const MIN_MAIN_WIN_S: f64 = 0.5;

/// Time error (s) the guided trace allows for in a steep frame.
const STEEP_TIME_ERROR_S: f64 = 0.25;

/// A longer silence ends a continuous observed ridge.
const MAX_RIDGE_GAP_S: f64 = 3.0;

fn model_fn(f0: f64, v: f64, d: f64, t0r: f64, c: f64) -> impl Fn(f64) -> f64 {
    let t0e = t0r - d / c;
    move |t| cv_curve(t, f0, v, d, t0e, c)
}

/// The spectral window must hold the largest received chirp, which occurs at
/// `t0e`, `d/c` before the heard CPA.
fn peak_received_chirp(f0: f64, v: f64, d: f64, c: f64) -> f64 {
    readouts(f0, v, d, c).max_roc * (1.0 - (v / c).powi(2)).powf(-1.5)
}

/// Share of a fit's frequency drop that the trace travels through (ported
/// verbatim; used by the quality gates once fitting lands).
#[allow(dead_code)]
fn drop_traversed(
    t: &[f64],
    f: &[f64],
    f_pre: f64,
    f_post: f64,
    model: impl Fn(f64) -> f64,
) -> f64 {
    const MAX_STEP_OFF_MODEL_HZ: f64 = 2.0;
    const MIN_STRETCH_POINTS: usize = 5;
    let net_fall = |stretch: &[f64]| {
        if stretch.len() < MIN_STRETCH_POINTS {
            return 0.0;
        }
        let k = (stretch.len() / 4).clamp(2, 10);
        let start = median_f64(&mut stretch[..k].to_vec());
        let end = median_f64(&mut stretch[stretch.len() - k..].to_vec());
        (start - end).max(0.0)
    };
    let drop = f_pre - f_post;
    if !drop.is_finite() || drop <= 0.0 {
        return 0.0;
    }
    let (mut fell, mut stretch, mut last_t, mut last_off) =
        (0.0, Vec::new(), f64::NEG_INFINITY, 0.0);
    for (&ti, &fi) in t.iter().zip(f) {
        let fitted = model(ti);
        if !(0.1..=0.9).contains(&((f_pre - fitted) / drop)) {
            continue;
        }
        let off = fi - fitted;
        if ti - last_t > MAX_RIDGE_GAP_S || (off - last_off).abs() > MAX_STEP_OFF_MODEL_HZ {
            fell += net_fall(&stretch);
            stretch.clear();
        }
        stretch.push(fi);
        last_t = ti;
        last_off = off;
    }
    fell += net_fall(&stretch);
    fell / (0.8 * drop)
}

/// Trace the ridge within `band` Hz of `model` over frames whose time lies in
/// [ta, tb] (ported from the reference `guided_trace`).
#[allow(clippy::too_many_arguments)]
pub fn guided_trace(
    spec: &Spec,
    steep: Option<&Spec>,
    model: &(dyn Fn(f64) -> f64 + Sync),
    ta: f64,
    tb: f64,
    band: f64,
    min_snr: f64,
    min_z: f64,
) -> Trace {
    guided_trace_with_background(
        spec,
        None,
        steep.map(|short| (short, None)),
        model,
        ta,
        tb,
        band,
        min_snr,
        min_z,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn guided_trace_with_background(
    spec: &Spec,
    background: Option<&[f32]>,
    steep: Option<(&Spec, Option<&[f32]>)>,
    model: &(dyn Fn(f64) -> f64 + Sync),
    ta: f64,
    tb: f64,
    band: f64,
    min_snr: f64,
    min_z: f64,
    raw_only: bool,
) -> Trace {
    let nt = spec.nt();
    let hop = spec.dt();
    let half = ((1.5 / hop).round() as usize).max(1);
    let noise_band = (4.0 * band).max(8.0);
    let held_chirp = 1.0 / (spec.meta.win_s * spec.meta.win_s);
    let mut rows: Vec<Option<(f64, f64, f64)>> = Vec::with_capacity(nt);
    for j in 0..nt {
        let t = spec.t[j];
        if t < ta || t > tb {
            rows.push(None);
            continue;
        }
        let fp = model(t);
        let chirp = (model(t + 0.125) - model(t - 0.125)).abs() / 0.25;
        let (peak, allowed) = match steep.filter(|_| chirp > held_chirp) {
            Some((short, short_background)) => {
                let band = band.max(STEEP_TIME_ERROR_S * chirp);
                let win = short.meta.win_s;
                let half_width = 2.0 / win + 0.5 * chirp * win;
                let peak_band = band.max(half_width);
                let reference = (4.0 * band).max(noise_band).max(4.0 * half_width);
                let along = |tk: f64| model(tk) - fp;
                let j = short.frame_index(t);
                let peak = match (short_background, raw_only) {
                    (Some(background), true) => guided_raw_ridge_peak(
                        short, j, fp, along, peak_band, peak_band, reference, half, min_snr, min_z,
                        background, band,
                    ),
                    _ => guided_ridge_peak_with_exclusion(
                        short,
                        j,
                        fp,
                        along,
                        peak_band,
                        peak_band,
                        reference,
                        half,
                        min_snr,
                        min_z,
                        short_background,
                        band,
                    ),
                };
                (peak, band)
            }
            None => {
                let along = |tk: f64| model(tk) - fp;
                let win = spec.meta.win_s;
                let peak_band = band.max(2.0 / win + 0.5 * chirp * win);
                let reference = noise_band.max(4.0 * peak_band);
                let peak = match (background, raw_only) {
                    (Some(background), true) => guided_raw_ridge_peak(
                        spec, j, fp, along, peak_band, peak_band, reference, half, min_snr, min_z,
                        background, band,
                    ),
                    _ => guided_ridge_peak_with_exclusion(
                        spec, j, fp, along, peak_band, peak_band, reference, half, min_snr, min_z,
                        background, band,
                    ),
                };
                (peak, band)
            }
        };
        rows.push(peak.and_then(|(fh, snr, z)| {
            (snr >= min_snr && z >= min_z && (fh - fp).abs() <= allowed).then_some((t, fh, snr))
        }));
    }
    let mut tr = Trace::default();
    for row in rows.into_iter().flatten() {
        tr.t.push(row.0);
        tr.f.push(row.1);
        tr.snr.push(row.2);
    }
    tr
}

/// Match each spectrum's exact PCM slice and window (ported from the
/// reference `measurement_background`).
fn measurement_background(spec: &mut Spec, x: &[f32]) -> Vec<f32> {
    let support = pcm_frame_support(x, spec.meta.sr, spec.meta.win_s, spec.meta.hop_s, spec.nt());
    spec.normalize_rows_with_support(support.as_deref())
}

/// Spectral band covering the pass's approach/recede asymptotes with margin
/// (ported from the reference `measurement_band`).
fn measurement_band(f0: f64, v: f64, sr: u32, c: f64) -> (f64, f64) {
    let v_hi = (v * 1.4).min(0.8 * c);
    (
        (f0 * c / (c + v_hi) * 0.93 - 3.0).max(15.0),
        (f0 * c / (c - v_hi) * 1.07 + 3.0).min(sr as f64 * 0.45),
    )
}

/// A traced ridge for one detection: the adaptive spectrogram parameters used
/// and the `(t, f, snr)` points the guided trace retained.
pub struct TracedDetection {
    /// Traced ridge points in recording seconds.
    pub trace: Trace,
    /// STFT window used for the main spectrogram, seconds.
    pub win_s: f64,
    /// Trace window `[ta, tb]` applied, seconds.
    pub ta: f64,
    /// See [`TracedDetection::ta`].
    pub tb: f64,
}

/// Trace one detection's ridge on an adaptive spectrogram (the spectrogram +
/// guided-trace half of the reference `measure_with_fit`; the fit rounds are
/// replaced by our joint estimator downstream).
///
/// Returns `None` when the spectrogram cannot be built.
pub fn trace_detection(
    x: &[f32],
    sr: u32,
    det: &super::fdop_detect::Detection,
    p: &MeasureParams,
) -> Option<TracedDetection> {
    let c = p.c;
    let dur = x.len() as f64 / f64::from(sr);
    let tau = det.d / det.v.max(10.0);
    let span = (4.0 * tau).clamp(45.0, 300.0);
    let (ta, tb) = ((det.t0r - span).max(0.0), (det.t0r + span).min(dur));
    let (fmin, fmax) = measurement_band(det.f0, det.v, sr, c);
    let roc = peak_received_chirp(det.f0, det.v, det.d.max(50.0), c);
    let win = window_for_roc(roc).clamp(MIN_MAIN_WIN_S, 2.0);
    let (ca, cb) = ((ta - p.context_s).max(0.0), (tb + p.context_s).min(dur));
    let s0 = (ca * f64::from(sr)) as usize;
    let s1 = ((cb * f64::from(sr)) as usize).min(x.len());
    let mut spec = stft_band_db(&x[s0..s1], sr, win, p.hop_s, fmin, fmax, p.df_max, ca).ok()?;
    let _background = measurement_background(&mut spec, &x[s0..s1]);

    // A steep pass gets a shorter-window spectrogram for frames whose chirp
    // the main window cannot hold (reference `short_spectrum`).
    let steep_win = window_for_roc(roc);
    let mut steep_spec = None;
    let mut steep_background = None;
    if steep_win < MIN_MAIN_WIN_S {
        if let Ok(mut short) =
            stft_band_db(&x[s0..s1], sr, steep_win, p.hop_s, fmin, fmax, p.df_max, ca)
        {
            steep_background = Some(measurement_background(&mut short, &x[s0..s1]));
            steep_spec = Some(short);
        }
    }

    let model = model_fn(det.f0, det.v, det.d, det.t0r, c);
    let band = (0.04 * det.f0).clamp(3.0, 12.0);
    let steep = steep_spec
        .as_ref()
        .map(|s| (s, steep_background.as_deref()));
    let trace = guided_trace_with_background(
        &spec,
        Some(&_background),
        steep,
        &model,
        ta,
        tb,
        band,
        p.min_snr,
        p.min_z,
        false,
    );
    Some(TracedDetection {
        trace,
        win_s: win,
        ta,
        tb,
    })
}
