//! Automatic flyover detection: a matched-filter bank of retarded-model Doppler curves.
//!
//! A pass's frequency trajectory is f(t) = f0 * r_{v,d}(t - t0r). On a log-frequency axis the
//! shape r is a fixed path for each (v, d) and f0 is a pure row shift, so one template per
//! (v, d) scores every (t0r, f0) by summing the row-normalised spectrogram along the shifted
//! path. The statistic is min(mean over the approach half, mean over the recede half): a real
//! flyover lights up both halves, while a flat engine tone, a stepped tone or a click column can
//! only light one. Detections are then refined on the linear spectrogram (continuous f0, t0r,
//! v, d) so that ridge-trace seeds land on the ridge, and grouped into harmonic families.

//! Ported from `franken_doppler_finder/crates/fdop-core/src/detect.rs`.
//!
//! Changes from the reference: rayon parallelism is sequential, the
//! `fdop-types`/`fdop-core` helpers (`Spec`, `stft_band_db`, physics
//! functions) are local to this module, recovery scans that need the
//! reference's `Trace` type are omitted, and the recovery-only public
//! functions are not ported. The survey, template bank, acceptance,
//! harmonic grouping, `path_score` and `refine` logic is unchanged.

// The ported bank indexes spectrogram cells directly; every offset is clamped
// by the template/window construction above it, so the indexing cannot panic.
// Rewriting the hot loops to iterators would diverge from the reference. The
// remaining allows cover style lints the verbatim port trips (cast forms,
// single-letter names, loop shapes) without changing any behaviour.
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

const RIDGE_HALF_ROWS: i64 = 3;
const PRIMARY_SPEED_GRID: [f64; 11] = [
    40.0, 52.0, 64.0, 76.0, 88.0, 100.0, 113.0, 127.0, 142.0, 158.0, 175.0,
];

/// Upper speed of the original survey bank (m/s). Faster coarse seeds come from the
/// supplemental bank and count as measurements past the old line in the locate pipeline.
pub const PRIMARY_MAX_SPEED_MPS: f64 = PRIMARY_SPEED_GRID[PRIMARY_SPEED_GRID.len() - 1];

/// Settings for the survey spectrogram, template bank and acceptance lines.
#[derive(Clone, Debug)]
pub struct DetectParams {
    /// Lowest surveyed frequency, hertz.
    pub fmin: f64,
    /// Highest surveyed frequency, hertz.
    pub fmax: f64,
    /// STFT window length, seconds.
    pub win_s: f64,
    /// STFT hop, seconds.
    pub hop_s: f64,
    /// Log-frequency axis resolution, bins per octave.
    pub bins_per_octave: usize,
    /// Candidate groundspeeds, m/s.
    pub v_grid: Vec<f64>,
    /// After the existing banks, search their residual with faster subsonic templates. Their
    /// spacing continues the primary bank's last ratio, up to the measurement bound, 0.8 c.
    /// Full-length templates run before their edge templates. Each only fills unused detection
    /// slots and must clear the strong detection line.
    pub fast_templates: bool,
    /// Candidate closest-approach slant ranges, metres.
    pub d_grid: Vec<f64>,
    /// Spacing (s) of the path samples.
    pub path_dt: f64,
    /// Path half-lengths = clamp(k * d / v, min_half_s, max_half_s) for each k: short paths
    /// catch passes whose asymptotes fade into the noise, long ones accumulate more evidence.
    pub k_tau: Vec<f64>,
    /// Shortest template half-length, seconds.
    pub min_half_s: f64,
    /// Longest template half-length, seconds.
    pub max_half_s: f64,
    /// Half-length (s) of the edge templates; 0 (or anything from `min_half_s` up) turns them
    /// off. A short transition (shortest k * d / v at or under `min_half_s`) has a `min_half_s`
    /// template, which needs 60 % of each half on the recording, so a CPA nearer than that to
    /// the start or end cannot be scored however loud it is. After both passes, an edge
    /// template of this half scores exactly those cells, on the residual of every accepted
    /// curve: it explains only what the full-length bank left unexplained.
    pub edge_half_s: f64,
    /// Min-halves matched-filter score (robust-z sum / sqrt(n)) of a strong curve: strong curves
    /// are accepted first and their residual searched for weaker ones. Pure noise peaks near 3.
    pub thr_db: f64,
    /// Least score a detection keeps. Every primary from here up is a measurement candidate,
    /// strongest first, and the measurement gates decide which are flyovers; the line also
    /// decides whether a gap between two events is silent.
    pub thr_silence_db: f64,
    /// Cap on accepted detections; candidates beyond it are counted as cut.
    pub max_detections: usize,
    /// Least robust spread (1.4826 x MAD over every cell) the survey image is scored at. The two
    /// lines above were set on recordings whose image spread is 0.57 to 0.78. A recording that is
    /// loud only while a pass goes over (a short clip, a livestream near traffic) inflates each
    /// row's MAD with that swell, which shrinks noise and ridge alike (Livermore clips: 0.18 to
    /// 0.7), so a fixed line asks several times more of it. An image under this spread is
    /// multiplied up to it (at most `MAX_IMAGE_GAIN` times) and clamped again; an image at or
    /// above it is left exactly as it is.
    pub min_image_scale: f64,
    /// Speed of sound used by the Doppler model, m/s.
    pub c: f64,
}

/// Largest factor the survey image is raised by. An image with almost no spread holds almost no
/// structure; raising it without bound would turn rounding into ridges.
pub const MAX_IMAGE_GAIN: f64 = 4.0;

impl Default for DetectParams {
    fn default() -> Self {
        let d_grid: Vec<f64> = (0..14)
            .map(|i| 250.0 * (12_000.0f64 / 250.0).powf(i as f64 / 13.0))
            .collect();
        Self {
            fmin: 35.0,
            fmax: 1100.0,
            win_s: 1.0,
            hop_s: 1.0,
            bins_per_octave: 48,
            v_grid: PRIMARY_SPEED_GRID.to_vec(),
            fast_templates: true,
            d_grid,
            path_dt: 2.0,
            k_tau: vec![1.25, 2.0, 3.0],
            min_half_s: 24.0,
            max_half_s: 240.0,
            edge_half_s: 10.0,
            thr_db: 4.5,
            thr_silence_db: 3.5,
            max_detections: 60,
            min_image_scale: 0.5,
            c: 343.0,
        }
    }
}

/// Log-frequency survey spectrogram, row-major `[row][frame]`.
pub struct LogSpec {
    /// Frame centre times, seconds.
    pub t: Vec<f64>,
    /// Log-axis row centre frequencies, hertz.
    pub freqs: Vec<f64>,
    /// Robust-z image values, row-major by frequency row.
    pub data: Vec<f32>,
    /// Log-axis resolution, bins per octave.
    pub bins_per_octave: usize,
    /// Frame spacing, seconds.
    pub hop_s: f64,
    /// Robust spread of the image as surveyed (1.4826 x MAD over every cell), before any gain.
    pub scale: f64,
    /// Factor the image was multiplied by to reach `DetectParams::min_image_scale` (1 = none).
    pub gain: f64,
    /// Only for an image under `DetectParams::min_image_scale`: the survey image built contrast
    /// first (each frame's pooled level minus its median over +-1/3 octave, then each row's robust
    /// z), raised to the same floor. A loud pass that raises every row together inflates each
    /// row's MAD before the frame contrast can remove the swell, which shrinks its own ridge;
    /// taking the frame contrast first keeps the swell out of the row statistics.
    /// [`detect_counted`] scores it after the primary and edge banks, on what `data` left unexplained.
    /// A final edge scan recovers short-clip coverage after every existing stage has had its turn.
    pub contrast: Option<Vec<f32>>,
}

/// 1.4826 x the median absolute deviation from the median, over every value.
fn robust_scale(v: &[f32]) -> f64 {
    let mut tmp = v.to_vec();
    let m = median_f32(&mut tmp);
    for x in &mut tmp {
        *x = (*x - m).abs();
    }
    1.4826 * median_f32(&mut tmp) as f64
}

/// Gain that brings an image of robust spread `scale` up to `floor`: 1 at or above it, and at
/// most `MAX_IMAGE_GAIN`. An image with no spread at all (silence) is left alone.
fn image_gain(scale: f64, floor: f64) -> f64 {
    if scale > 0.0 && scale < floor {
        (floor / scale).min(MAX_IMAGE_GAIN)
    } else {
        1.0
    }
}

impl LogSpec {
    /// Number of frames.
    pub fn nt(&self) -> usize {
        self.t.len()
    }
    /// Number of log-frequency rows.
    pub fn nr(&self) -> usize {
        self.freqs.len()
    }
}

/// Survey: linear STFT, row-median normalisation, clip, then max-pool onto a log-f axis.
pub fn survey(x: &[f32], sr: u32, p: &DetectParams) -> Result<(LogSpec, LinSpec), String> {
    let mut lin = stft_band_db(
        x,
        sr,
        p.win_s,
        p.hop_s,
        p.fmin * 0.95,
        p.fmax * 1.05,
        1.0,
        0.0,
    )?;
    lin.normalize_rows(None);
    for v in &mut lin.db {
        *v = v.clamp(-6.0, 20.0);
    }
    let b = p.bins_per_octave as f64;
    let n_rows = ((p.fmax / p.fmin).log2() * b).floor() as usize + 1;
    let freqs: Vec<f64> = (0..n_rows)
        .map(|k| p.fmin * 2f64.powf(k as f64 / b))
        .collect();
    let nt = lin.nt();
    let df = lin.df();
    let mut data = vec![0f32; n_rows * nt];
    for (k, row) in data.chunks_mut(nt).enumerate() {
        let fc = freqs[k];
        let (lo, hi) = (fc * 2f64.powf(-0.5 / b), fc * 2f64.powf(0.5 / b));
        let i0 = ((lo - lin.f[0]) / df).ceil().max(0.0) as usize;
        let i1 = (((hi - lin.f[0]) / df).floor() as i64).min(lin.nf() as i64 - 1);
        if i1 >= i0 as i64 {
            for (ti, out) in row.iter_mut().enumerate() {
                let mut m = f32::NEG_INFINITY;
                for fi in i0..=i1 as usize {
                    m = m.max(lin.at(fi, ti));
                }
                *out = m;
            }
        } else {
            for (ti, out) in row.iter_mut().enumerate() {
                *out = lin.bilinear(lin.t[ti], fc).unwrap_or(0.0);
            }
        }
    }
    let pooled = data.clone();
    // Max-pooling k linear bins raises the noise floor by an amount that grows with k (i.e. with
    // frequency), so put every log row on a common robust z scale before matched filtering.
    data.chunks_mut(nt).for_each(robust_z_row);
    // Broadband events (traffic, wind gusts, handling noise) raise whole columns; a Doppler ridge
    // is 1-3 log-rows wide. Subtract each frame's running median across +-1/3 octave so only
    // narrowband structure survives.
    let half_w = (p.bins_per_octave / 3).max(4);
    let mut cols = vec![0f32; n_rows * nt];
    for (ti, col) in cols.chunks_mut(n_rows).enumerate() {
        let src: Vec<f32> = (0..n_rows).map(|r| data[r * nt + ti]).collect();
        let mut win = Vec::with_capacity(2 * half_w + 1);
        for (r, out) in col.iter_mut().enumerate() {
            let (a, b) = (r.saturating_sub(half_w), (r + half_w + 1).min(n_rows));
            win.clear();
            win.extend_from_slice(&src[a..b]);
            let m = median_f32(&mut win);
            *out = (src[r] - m).clamp(-3.0, 8.0);
        }
    }
    for (r, row) in data.chunks_mut(nt).enumerate() {
        for (ti, v) in row.iter_mut().enumerate() {
            *v = cols[ti * n_rows + r];
        }
    }
    // Put a compressed image back on the spread the detection lines were set at (see
    // `DetectParams::min_image_scale`). Noise and ridge scale together, so this changes the
    // lines' meaning, not the evidence; an image at or above the floor is untouched.
    let scale = robust_scale(&data);
    let gain = image_gain(scale, p.min_image_scale);
    raise(&mut data, gain);
    let contrast = (gain > 1.0).then(|| {
        let mut c = contrast_first(&pooled, n_rows, nt, half_w);
        let g = image_gain(robust_scale(&c), p.min_image_scale);
        raise(&mut c, g);
        c
    });
    Ok((
        LogSpec {
            t: lin.t.clone(),
            freqs,
            data,
            bins_per_octave: p.bins_per_octave,
            hop_s: lin.dt(),
            scale,
            gain,
            contrast,
        },
        lin,
    ))
}

/// A row on its robust z scale (MAD + 0.05), clamped to [-3, 8].
fn robust_z_row(row: &mut [f32]) {
    let mut tmp = row.to_vec();
    let med = median_f32(&mut tmp);
    for v in &mut tmp {
        *v = (*v - med).abs();
    }
    let mad = 1.4826 * median_f32(&mut tmp) + 0.05;
    for v in row.iter_mut() {
        *v = ((*v - med) / mad).clamp(-3.0, 8.0);
    }
}

/// Multiply an image by `gain` (from [`image_gain`]) and clamp it again; a gain of 1 leaves it
/// exactly as it is.
fn raise(data: &mut [f32], gain: f64) {
    if gain > 1.0 {
        let g = gain as f32;
        data.iter_mut().for_each(|v| *v = (*v * g).clamp(-3.0, 8.0));
    }
}

/// [`LogSpec::contrast`] from the max-pooled image `pooled` (`n_rows` x `nt`, row-major): each
/// frame's level minus its median over +-`half_w` rows, then each row on its robust z scale.
fn contrast_first(pooled: &[f32], n_rows: usize, nt: usize, half_w: usize) -> Vec<f32> {
    let mut cols = vec![0f32; n_rows * nt];
    for (ti, col) in cols.chunks_mut(n_rows).enumerate() {
        let src: Vec<f32> = (0..n_rows).map(|r| pooled[r * nt + ti]).collect();
        let mut win = Vec::with_capacity(2 * half_w + 1);
        for (r, out) in col.iter_mut().enumerate() {
            let (a, b) = (r.saturating_sub(half_w), (r + half_w + 1).min(n_rows));
            win.clear();
            win.extend_from_slice(&src[a..b]);
            *out = src[r] - median_f32(&mut win);
        }
    }
    let mut data = vec![0f32; n_rows * nt];
    for (r, row) in data.chunks_mut(nt).enumerate() {
        for (ti, v) in row.iter_mut().enumerate() {
            *v = cols[ti * n_rows + r];
        }
        robust_z_row(row);
    }
    data
}

/// A template's part in scoring ([`score_bank`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum EdgeRole {
    /// An ordinary bank template.
    Plain,
    /// Scores nothing itself: records, per cell, whether it is covered, for the edge template
    /// that follows it.
    Base,
    /// Scores a cell only where the base template before it is not covered and the cell lies
    /// within `base_half` of the recording's first or last frame.
    Edge { base_half: f64 },
}

struct Template {
    v: f64,
    d: f64,
    half: f64,
    /// (frame offset, row offset, is_approach)
    path: Vec<(i32, i32, bool)>,
    n_a: usize,
    n_r: usize,
    edge: EdgeRole,
}

/// Score each row independently so a worker keeps only one row's sums in cache. Coverage
/// comes from intervals of valid frames, rather than summing a full padded mask per sample.
/// The evidence additions retain path order, including when scoring the residual pass. Only
/// the cells (frames) in `windows` are scored, from the whole evidence image; every other cell
/// keeps -inf. A full window scores exactly as one without windows.
fn score_bank(
    ls: &LogSpec,
    tmpls: &[Template],
    evidence: &[f32],
    windows: &[(usize, usize)],
) -> (Vec<f32>, Vec<u16>) {
    let (nt, nr) = (ls.nt(), ls.nr());
    let mut best = vec![f32::NEG_INFINITY; nr * nt];
    let mut indices = vec![0u16; nr * nt];
    let max_count = tmpls.iter().map(|t| t.n_a.max(t.n_r)).max().unwrap_or(0);
    let roots: Vec<f32> = (0..=max_count).map(|n| (n as f32).sqrt()).collect();
    for (r, (bs, bi)) in best.chunks_mut(nt).zip(indices.chunks_mut(nt)).enumerate() {
        let (mut sa, mut sr, mut ca, mut cr, mut base_covered) = (
            vec![0f32; nt],
            vec![0f32; nt],
            vec![0i32; nt + 1],
            vec![0i32; nt + 1],
            vec![false; nt],
        );
        for &(c0, c1) in windows {
            let (c0, c1) = (c0.min(nt), c1.min(nt));
            if c0 >= c1 {
                continue;
            }
            for (ti, tm) in tmpls.iter().enumerate() {
                sa[c0..c1].fill(0.0);
                sr[c0..c1].fill(0.0);
                ca[c0..=c1].fill(0);
                cr[c0..=c1].fill(0);
                for &(dt, dr, app) in &tm.path {
                    let source_row = r as i64 + dr as i64;
                    if source_row < 0 || source_row >= nr as i64 {
                        continue;
                    }
                    let a = (-(dt as i64)).clamp(c0 as i64, c1 as i64) as usize;
                    let b = (nt as i64 - dt as i64).clamp(c0 as i64, c1 as i64) as usize;
                    if a >= b {
                        continue;
                    }
                    let (s, counts) = if app {
                        (&mut sa[..], &mut ca[..])
                    } else {
                        (&mut sr[..], &mut cr[..])
                    };
                    let src = source_row as usize * nt + (a as i64 + dt as i64) as usize;
                    for (sum, &z) in s[a..b].iter_mut().zip(&evidence[src..src + b - a]) {
                        *sum += z;
                    }
                    counts[a] += 1;
                    counts[b] -= 1;
                }
                let (mut na, mut nrr) = (0i32, 0i32);
                for k in c0..c1 {
                    na += ca[k];
                    nrr += cr[k];
                    let uncovered =
                        (na as f32) < 0.6 * tm.n_a as f32 || (nrr as f32) < 0.6 * tm.n_r as f32;
                    match tm.edge {
                        EdgeRole::Plain => {}
                        EdgeRole::Base => {
                            base_covered[k] = !uncovered;
                            continue;
                        }
                        EdgeRole::Edge { base_half } => {
                            let near_edge =
                                ls.t[k] - ls.t[0] < base_half || ls.t[nt - 1] - ls.t[k] < base_half;
                            if base_covered[k] || !near_edge {
                                continue;
                            }
                        }
                    }
                    if uncovered {
                        continue;
                    }
                    // Keep sum/sqrt(n), including zeroed known samples in n: removing
                    // those samples from coverage would inflate residual detections.
                    let s = (sa[k] / roots[na as usize]).min(sr[k] / roots[nrr as usize]);
                    if s > bs[k] || (s == bs[k] && ti < bi[k] as usize) {
                        bs[k] = s;
                        bi[k] = ti as u16;
                    }
                }
            }
        }
    }
    (best, indices)
}

fn template(p: &DetectParams, hop: f64, v: f64, d: f64, half: f64, edge: EdgeRole) -> Template {
    let b = p.bins_per_octave as f64;
    let n = (half / p.path_dt).floor() as i64;
    let mut path = Vec::new();
    for k in -n..=n {
        if k == 0 {
            continue;
        }
        let u = k as f64 * p.path_dt;
        let r = cv_ratio_rel_t0r(u, v, d, p.c);
        path.push((
            (u / hop).round() as i32,
            (r.log2() * b).round() as i32,
            k < 0,
        ));
    }
    let n_a = path.iter().filter(|x| x.2).count();
    let n_r = path.len() - n_a;
    Template {
        v,
        d,
        half,
        path,
        n_a,
        n_r,
        edge,
    }
}

fn build_templates(p: &DetectParams, hop: f64) -> Vec<Template> {
    let mut out = Vec::new();
    for &v in &p.v_grid {
        for &d in &p.d_grid {
            let mut halves: Vec<f64> = p
                .k_tau
                .iter()
                .map(|k| (k * d / v).clamp(p.min_half_s, p.max_half_s))
                .collect();
            halves.sort_by(f64::total_cmp);
            halves.dedup_by(|a, b| (*a - *b).abs() < 0.15 * *b);
            for half in halves {
                out.push(template(p, hop, v, d, half, EdgeRole::Plain));
            }
        }
    }
    out
}

/// Continue the established speed spacing without changing any primary template. Only the
/// existing subsonic measurement domain is added; no detection or measurement line is relaxed.
fn fast_template_params(p: &DetectParams) -> Option<DetectParams> {
    if !p.fast_templates || !p.c.is_finite() || 0.8 * p.c <= PRIMARY_MAX_SPEED_MPS {
        return None;
    }
    let ratio = PRIMARY_MAX_SPEED_MPS / PRIMARY_SPEED_GRID[PRIMARY_SPEED_GRID.len() - 2];
    let mut speeds = Vec::new();
    let mut speed = PRIMARY_MAX_SPEED_MPS * ratio;
    while speed <= 0.8 * p.c {
        speeds.push(speed);
        speed *= ratio;
    }
    Some(DetectParams {
        v_grid: speeds,
        ..p.clone()
    })
}

fn build_fast_templates(p: &DetectParams, hop: f64) -> Vec<Template> {
    fast_template_params(p).map_or_else(Vec::new, |p| build_templates(&p, hop))
}

fn build_fast_edge_templates(p: &DetectParams, hop: f64) -> Vec<Template> {
    fast_template_params(p).map_or_else(Vec::new, |p| build_edge_templates(&p, hop))
}

/// The edge bank: for each (v, d) whose shortest half is the `min_half_s` floor, that template
/// as a [`EdgeRole::Base`] followed by its `edge_half_s` edge template. Empty when
/// `edge_half_s` is not in (0, `min_half_s`).
fn build_edge_templates(p: &DetectParams, hop: f64) -> Vec<Template> {
    let mut out = Vec::new();
    if !(p.edge_half_s > 0.0 && p.edge_half_s < p.min_half_s) {
        return out;
    }
    let k_min = p.k_tau.iter().copied().fold(f64::INFINITY, f64::min);
    for &v in &p.v_grid {
        for &d in &p.d_grid {
            if k_min * d / v > p.min_half_s {
                continue;
            }
            let base = p.min_half_s.min(p.max_half_s);
            out.push(template(p, hop, v, d, base, EdgeRole::Base));
            out.push(template(
                p,
                hop,
                v,
                d,
                p.edge_half_s,
                EdgeRole::Edge { base_half: base },
            ));
        }
    }
    out
}

/// Only frames near a recording end can need the shorter coverage of an edge template.
fn edge_windows(ls: &LogSpec, min_half_s: f64) -> Vec<(usize, usize)> {
    let nt = ls.nt();
    let head = ls.t.partition_point(|&x| x - ls.t[0] < min_half_s);
    let tail = ls.t.partition_point(|&x| ls.t[nt - 1] - x >= min_half_s);
    if tail <= head {
        vec![(0, nt)]
    } else {
        vec![(0, head), (tail, nt)]
    }
}

/// One accepted Doppler curve: grid seed refined on the linear spectrogram,
/// grouped into harmonic families.
#[derive(Clone, Debug)]
pub struct Detection {
    /// Position in the returned detection list.
    pub id: usize,
    /// Delayed (received) CPA time, recording seconds.
    pub t0r: f64,
    /// Detected tone frequency at CPA, hertz (a family member's, not
    /// necessarily the fundamental — see [`Detection::harmonics`]).
    pub f0: f64,
    /// Grounds speed, m/s.
    pub v: f64,
    /// Closest-approach slant range, metres.
    pub d: f64,
    /// min(approach mean, recede mean), dB above the row median.
    pub score: f64,
    /// Approach-half matched-filter score.
    pub score_approach: f64,
    /// Recede-half matched-filter score.
    pub score_recede: f64,
    /// Path half-length used (s).
    pub half_s: f64,
    /// Primary detection of the harmonic family this one belongs to (None = primary).
    pub harmonic_of: Option<usize>,
    /// For primaries: frequency ratios (to this f0) of the other family members.
    pub harmonics: Vec<f64>,
    /// Found by the contrast stage ([`LogSpec::contrast`]): on no image the detection lines were
    /// set on, so no null run has tested what it adds. Written only when true.
    pub from_contrast: bool,
}

/// Run the template banks. Primary/edge detections come first, then the contrast stage's, then
/// the fast full-length and fast edge stages', then contrast edge recovery. Each group is
/// strongest first. All clear `thr_silence_db`; supplemental groups also clear `thr_db`.
/// Family primaries are the measurement candidates.
pub fn detect(ls: &LogSpec, p: &DetectParams) -> Vec<Detection> {
    detect_counted(ls, p).0
}

/// [`detect`], plus how many accepted candidates the cap `p.max_detections` cut. The count is a
/// lower bound when the scan stopped at three times the cap.
pub fn detect_counted(ls: &LogSpec, p: &DetectParams) -> (Vec<Detection>, usize) {
    let (detections, cut, _) = detect_counted_with_budget(ls, p);
    (detections, cut)
}

/// [`detect_counted`], also returning the unused part of the shared 400,000 candidate-cell
/// allowance. A later recovery scan must use this allowance rather than start another scan
/// budget. This does not change the ordinary stage order or any accepted detection.
pub fn detect_counted_with_budget(
    ls: &LogSpec,
    p: &DetectParams,
) -> (Vec<Detection>, usize, usize) {
    detect_with_budget_impl(ls, p, true)
}

fn detect_with_budget_impl(
    ls: &LogSpec,
    p: &DetectParams,
    recover_contrast_edges: bool,
) -> (Vec<Detection>, usize, usize) {
    let (nt, nr) = (ls.nt(), ls.nr());
    if nt < 8 || nr < 8 {
        return (Vec::new(), 0, 400_000);
    }
    let tmpls = build_templates(p, ls.hop_s);
    let mut lp = ls.data.clone();
    // Greedy non-maximum suppression in (t0r, log f0) plus residual evidence: `known` marks
    // the cells (+-3 log-rows) along every accepted curve; a later candidate is re-scored with
    // those cells counted as zero, so a template that merely rides an already detected ridge
    // with a different (v, d) cannot become a second event.
    let mut known = vec![false; nr * nt];
    let mut out: Vec<Detection> = Vec::new();
    let mut remaining_candidates = 400_000usize;
    for pass in 0..2 {
        let (bs, bi) = score_bank(ls, &tmpls, &lp, &[(0, nt)]);
        // Weak detections excuse unheard passes; they must not erase a measurable curve
        // before its template gets a chance to win. Accept strong curves first, then search
        // their residual for both strong and weak curves. A weak-only recording keeps the
        // ordinary single scan at the silence threshold.
        let strong_pass = pass == 0 && bs.iter().any(|&s| s as f64 >= p.thr_db);
        let threshold = if strong_pass {
            p.thr_db.max(p.thr_silence_db)
        } else {
            p.thr_silence_db
        };
        let mut cand: Vec<usize> = (0..nr * nt)
            .filter(|&k| bs[k] as f64 >= threshold)
            .collect();
        cand.sort_by(|&a, &b| bs[b].total_cmp(&bs[a]));
        cand.truncate(remaining_candidates);
        remaining_candidates -= cand.len();
        accept_candidates(
            ls,
            p,
            &tmpls,
            (&bs, &bi),
            &cand,
            threshold,
            &mut known,
            &mut out,
        );
        if !strong_pass
            || out.is_empty()
            || out.len() >= p.max_detections * 3
            || remaining_candidates == 0
        {
            break;
        }
        // A weaker, different curve can lose every (time, tone) cell to the stronger pass.
        // Search the residual evidence once so its template can become a cell winner.
        // Keep the original coverage mask and denominator: known samples contribute zero,
        // exactly as in residual_halves, rather than making short fragments look stronger.
        zero_known(&mut lp, &known);
    }
    // Edge stage (`DetectParams::edge_half_s`): after both passes, so every detection they
    // accepted is the one they accept without it, on the residual of every accepted curve and
    // from the silence line, with the passes' suppression, residual and marking rules.
    let edge = build_edge_templates(p, ls.hop_s);
    if !edge.is_empty() && out.len() < p.max_detections * 3 && remaining_candidates > 0 {
        // Edge templates score only cells within the base half of the first or last frame.
        let windows = edge_windows(ls, p.min_half_s);
        zero_known(&mut lp, &known);
        let (bs, bi) = score_bank(ls, &edge, &lp, &windows);
        let threshold = p.thr_silence_db;
        let mut cand: Vec<usize> = (0..nr * nt)
            .filter(|&k| bs[k] as f64 >= threshold)
            .collect();
        cand.sort_by(|&a, &b| bs[b].total_cmp(&bs[a]));
        cand.truncate(remaining_candidates);
        remaining_candidates -= cand.len();
        accept_candidates(
            ls,
            p,
            &edge,
            (&bs, &bi),
            &cand,
            threshold,
            &mut known,
            &mut out,
        );
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut cut = out.len().saturating_sub(p.max_detections);
    out.truncate(p.max_detections);
    // Contrast stage (`LogSpec::contrast`, only for an image under the spread floor): the full
    // bank on the contrast-first image, with every cell the curves above explain counted as zero,
    // with the same suppression and marking. The lines were not set on this image, so it adds
    // strong curves only (`thr_db`), not weak ones down to the silence line. Its detections follow
    // every detection above, strongest first among themselves, in the room the cap leaves: so each
    // detection above keeps its place, its harmonic grouping and its measurement order.
    if let Some(contrast) = ls.contrast.as_deref() {
        let room = p.max_detections - out.len();
        if room > 0 && remaining_candidates > 0 {
            let view = LogSpec {
                t: ls.t.clone(),
                freqs: ls.freqs.clone(),
                data: contrast.to_vec(),
                bins_per_octave: ls.bins_per_octave,
                hop_s: ls.hop_s,
                scale: ls.scale,
                gain: ls.gain,
                contrast: None,
            };
            let mut lc = view.data.clone();
            zero_known(&mut lc, &known);
            let (bs, bi) = score_bank(&view, &tmpls, &lc, &[(0, nt)]);
            let threshold = p.thr_db.max(p.thr_silence_db);
            let mut cand: Vec<usize> = (0..nr * nt)
                .filter(|&k| bs[k] as f64 >= threshold)
                .collect();
            cand.sort_by(|&a, &b| bs[b].total_cmp(&bs[a]));
            cand.truncate(remaining_candidates);
            remaining_candidates -= cand.len();
            let before = out.len();
            accept_candidates(
                &view,
                p,
                &tmpls,
                (&bs, &bi),
                &cand,
                threshold,
                &mut known,
                &mut out,
            );
            let mut added = out.split_off(before);
            for d in &mut added {
                d.from_contrast = true;
            }
            added.sort_by(|a, b| b.score.total_cmp(&a.score));
            cut += added.len().saturating_sub(room);
            added.truncate(room);
            out.extend(added);
        }
    }
    // Faster passes were outside the original bank. Search only evidence its detections and
    // the contrast stage left unexplained, and append rather than displacing their candidates.
    if p.fast_templates {
        // Full-length seeds keep priority. Their edge scan uses only the remaining slots and
        // evidence, and the ordinary edge bank's exact same base-coverage guard.
        for edges_only in [false, true] {
            let room = p.max_detections - out.len();
            if room == 0 || remaining_candidates == 0 {
                break;
            }
            let fast = if edges_only {
                build_fast_edge_templates(p, ls.hop_s)
            } else {
                build_fast_templates(p, ls.hop_s)
            };
            if fast.is_empty() {
                continue;
            }
            let windows = if edges_only {
                edge_windows(ls, p.min_half_s)
            } else {
                vec![(0, nt)]
            };
            zero_known(&mut lp, &known);
            let (bs, bi) = score_bank(ls, &fast, &lp, &windows);
            let threshold = p.thr_db.max(p.thr_silence_db);
            let mut cand: Vec<usize> = (0..nr * nt)
                .filter(|&k| bs[k] as f64 >= threshold)
                .collect();
            cand.sort_by(|&a, &b| bs[b].total_cmp(&bs[a]));
            cand.truncate(remaining_candidates);
            remaining_candidates -= cand.len();
            let before = out.len();
            accept_candidates(
                ls,
                p,
                &fast,
                (&bs, &bi),
                &cand,
                threshold,
                &mut known,
                &mut out,
            );
            let mut added = out.split_off(before);
            added.sort_by(|a, b| b.score.total_cmp(&a.score));
            cut += added.len().saturating_sub(room);
            added.truncate(room);
            out.extend(added);
        }
    }
    // Contrast-first evidence can reveal a pass in a clip too short for any full template.
    // Run its edge templates last, so no original stage loses its candidates or their order.
    if recover_contrast_edges
        && !edge.is_empty()
        && out.len() < p.max_detections
        && remaining_candidates > 0
        && let Some(contrast) = ls.contrast.as_deref()
    {
        let view = LogSpec {
            t: ls.t.clone(),
            freqs: ls.freqs.clone(),
            data: contrast.to_vec(),
            bins_per_octave: ls.bins_per_octave,
            hop_s: ls.hop_s,
            scale: ls.scale,
            gain: ls.gain,
            contrast: None,
        };
        // The primary residual is no longer needed; reuse its allocation for this image.
        lp.copy_from_slice(contrast);
        zero_known(&mut lp, &known);
        let windows = edge_windows(&view, p.min_half_s);
        let (bs, bi) = score_bank(&view, &edge, &lp, &windows);
        let threshold = p.thr_db.max(p.thr_silence_db);
        let mut cand: Vec<usize> = (0..nr * nt)
            .filter(|&k| bs[k] as f64 >= threshold)
            .collect();
        cand.sort_by(|&a, &b| bs[b].total_cmp(&bs[a]));
        // This last stage can consume only what the shared candidate budget left.
        cand.truncate(remaining_candidates);
        remaining_candidates -= cand.len();
        let before = out.len();
        let room = p.max_detections - before;
        // A short sparse path can join unrelated peaks while the intervening frames hold
        // no coherent ridge. Check native frames inside the seed's survey cell, at the same
        // effective sample count and strong line. Companion templates retain the bank indices.
        let dense = build_edge_templates(
            &DetectParams {
                path_dt: ls.hop_s,
                ..p.clone()
            },
            ls.hop_s,
        );
        for &k in &cand {
            if out.len() >= p.max_detections * 3 {
                break;
            }
            // Recheck the live mask after each acceptance: explained intermediate frames
            // count as zero, with their coverage and denominator intact, just like the bank.
            let ti = bi[k] as usize;
            if !corroborate_contrast_edge(
                &view,
                p,
                (k / nt, k % nt),
                (&edge[ti], &dense[ti]),
                &known,
                threshold,
            ) {
                continue;
            }
            accept_candidates(
                &view,
                p,
                &edge,
                (&bs, &bi),
                &[k],
                threshold,
                &mut known,
                &mut out,
            );
        }
        let mut added = out.split_off(before);
        for d in &mut added {
            d.from_contrast = true;
        }
        added.sort_by(|a, b| b.score.total_cmp(&a.score));
        cut += added.len().saturating_sub(room);
        added.truncate(room);
        out.extend(added);
    }
    for (i, d) in out.iter_mut().enumerate() {
        d.id = i;
    }
    group_harmonics(&mut out, p);
    (out, cut, remaining_candidates)
}
/// Require one coherent curve between a short contrast seed's sparse samples. Keep its
/// speed/range and observed-frame coverage fixed; only the half-row tone cell and half-hop
/// clock cell are searched. Native-frame means use the original sparse sample counts so a
/// finer cadence cannot increase the score merely by adding correlated observations.
fn corroborate_contrast_edge(
    ls: &LogSpec,
    p: &DetectParams,
    (r, i): (usize, usize),
    (sparse, dense): (&Template, &Template),
    known: &[bool],
    threshold: f64,
) -> bool {
    if p.path_dt <= ls.hop_s {
        return true;
    }
    let (nt, nr) = (ls.nt() as i64, ls.nr() as i64);
    let index = |dt: i32, dr: i32| {
        let (t, row) = (i as i64 + dt as i64, r as i64 + dr as i64);
        (t >= 0 && t < nt && row >= 0 && row < nr).then_some(t as usize)
    };
    let mut counts = [0usize; 2];
    for &(dt, dr, approach) in &sparse.path {
        if index(dt, dr).is_some() {
            counts[usize::from(!approach)] += 1;
        }
    }
    let frames: Vec<_> = dense
        .path
        .iter()
        .filter_map(|&(dt, dr, approach)| index(dt, dr).map(|t| (t, usize::from(!approach))))
        .collect();
    let mut native_counts = [0usize; 2];
    for &(_, side) in &frames {
        native_counts[side] += 1;
    }
    if counts.contains(&0)
        || native_counts.contains(&0)
        || (native_counts[0] as f64) < 0.6 * dense.n_a as f64
        || (native_counts[1] as f64) < 0.6 * dense.n_r as f64
    {
        return false;
    }
    let scale = [
        (counts[0] as f64).sqrt() / native_counts[0] as f64,
        (counts[1] as f64).sqrt() / native_counts[1] as f64,
    ];
    let clears = |sums: [f64; 2]| (sums[0] * scale[0]).min(sums[1] * scale[1]) >= threshold;
    let sample = |t: usize, row: i64| {
        if row < 0 || row >= nr {
            return 0.0;
        }
        let k = row as usize * nt as usize + t;
        if known[k] { 0.0 } else { ls.data[k] as f64 }
    };
    let mut crossings = Vec::with_capacity(frames.len());
    // As in refine, four binary scales resolve the clock cell. The score line is unchanged.
    for phase in -8..=8 {
        let clock = phase as f64 * ls.hop_s / 16.0;
        let mut sums = [0.0; 2];
        crossings.clear();
        for &(t, side) in &frames {
            let u = ls.t[t] - ls.t[i] - clock;
            let row = r as f64
                + cv_ratio_rel_t0r(u, sparse.v, sparse.d, p.c).log2() * p.bins_per_octave as f64;
            if !row.is_finite() {
                return false;
            }
            // Inside a one-row-wide f0 cell each frame crosses at most one rounding
            // boundary. Start just inside its lower edge, then sweep every open interval.
            let lower = row.floor() as i64;
            let old = sample(t, lower);
            sums[side] += old;
            let shift = lower as f64 + 0.5 - row;
            if shift < 0.5 {
                crossings.push((shift, side, sample(t, lower + 1) - old));
            }
        }
        if clears(sums) {
            return true;
        }
        crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut j = 0;
        while j < crossings.len() {
            let boundary = crossings[j].0;
            // Equal boundaries move together: mixing their old/new rows would not describe
            // any single physical frequency. Masked or out-of-band rows contribute zero.
            while j < crossings.len() && crossings[j].0 == boundary {
                let (_, side, delta) = crossings[j];
                sums[side] += delta;
                j += 1;
            }
            if clears(sums) {
                return true;
            }
        }
    }
    false
}
/// Known samples contribute zero to a later bank scan.
fn zero_known(lp: &mut [f32], known: &[bool]) {
    for (z, &seen) in lp.iter_mut().zip(known) {
        if seen {
            *z = 0.0;
        }
    }
}

/// Accept `cand` (cells, strongest first) in order: a candidate is kept unless an accepted
/// detection on its line, near its CPA and of its shape suppresses it, or its residual halves
/// (known cells counted as zero) fall under `threshold`; a kept curve marks its cells known.
#[allow(clippy::too_many_arguments)]
fn accept_candidates(
    ls: &LogSpec,
    p: &DetectParams,
    tmpls: &[Template],
    (bs, bi): (&[f32], &[u16]),
    cand: &[usize],
    threshold: f64,
    known: &mut [bool],
    out: &mut Vec<Detection>,
) {
    let nt = ls.nt();
    let bpo = p.bins_per_octave as f64;
    for &k in cand {
        if out.len() >= p.max_detections * 3 {
            break;
        }
        let (r, i) = (k / nt, k % nt);
        let tm = &tmpls[bi[k] as usize];
        let t0r = ls.t[i];
        let f0 = ls.freqs[r];
        let tau = tm.d / tm.v;
        let half = tm.half;
        let mut candidate = Detection {
            id: out.len(),
            t0r,
            f0,
            v: tm.v,
            d: tm.d,
            score: bs[k] as f64,
            score_approach: 0.0,
            score_recede: 0.0,
            half_s: half,
            harmonic_of: None,
            harmonics: Vec::new(),
            from_contrast: false,
        };
        let suppressed = out.iter().any(|o| {
            let dt_lim = (0.5 * tau.min(o.d / o.v)).max(10.0);
            let same_line = ((f0 / o.f0).log2() * bpo).abs() < 4.0;
            // Separate aircraft can share a tone and CPA. Suppress a neighbouring seed only
            // when its transition also agrees at the accepted-curve mask resolution.
            (t0r - o.t0r).abs() < dt_lim && same_line && harmonic_shapes(&candidate, o, p)
        });
        if suppressed {
            continue;
        }
        let (ra, rr) = residual_halves(ls, r, i, tm, known);
        if (ra.min(rr) as f64) < threshold {
            continue;
        }
        mark_detection_ridge(ls, p, &candidate, known);
        candidate.score = ra.min(rr) as f64;
        candidate.score_approach = ra as f64;
        candidate.score_recede = rr as f64;
        out.push(candidate);
    }
}

fn mark_detection_ridge(ls: &LogSpec, p: &DetectParams, d: &Detection, known: &mut [bool]) {
    let (nt, nr) = (ls.nt(), ls.nr());
    let (j0, j1) = (
        ls.t.partition_point(|&t| t < d.t0r - d.half_s),
        ls.t.partition_point(|&t| t <= d.t0r + d.half_s),
    );
    for j in j0..j1 {
        let fr = d.f0 * cv_ratio_rel_t0r(ls.t[j] - d.t0r, d.v, d.d, p.c);
        let row = ((fr / ls.freqs[0]).log2() * p.bins_per_octave as f64).round() as i64;
        for r in (row - RIDGE_HALF_ROWS).max(0)..=(row + RIDGE_HALF_ROWS).min(nr as i64 - 1) {
            known[r as usize * nt + j] = true;
        }
    }
}

/// Matched-filter halves of template `tm` anchored at (row `r`, frame `i`), with samples on
/// `known` cells contributing zero (but still counted in n).
fn residual_halves(ls: &LogSpec, r: usize, i: usize, tm: &Template, known: &[bool]) -> (f32, f32) {
    let (nt, nr) = (ls.nt() as i64, ls.nr() as i64);
    let (mut sa, mut na, mut sr, mut nrr) = (0f32, 0usize, 0f32, 0usize);
    for &(dt, dr, app) in &tm.path {
        let (ti, ri) = (i as i64 + dt as i64, r as i64 + dr as i64);
        if ti < 0 || ti >= nt || ri < 0 || ri >= nr {
            continue;
        }
        let k = ri as usize * nt as usize + ti as usize;
        let z = if known[k] { 0.0 } else { ls.data[k] };
        if app {
            sa += z;
            na += 1;
        } else {
            sr += z;
            nrr += 1;
        }
    }
    if (na as f64) < 0.6 * tm.n_a as f64 || (nrr as f64) < 0.6 * tm.n_r as f64 {
        return (f32::NEG_INFINITY, f32::NEG_INFINITY);
    }
    (sa / (na as f32).sqrt(), sr / (nrr as f32).sqrt())
}

/// Mark detections that are harmonics of a lower-frequency family member
/// (same t0r within 4 s, same shape, small-integer frequency ratio within
/// 1.5 %).
///
/// Members are visited in ascending `f0`, so the first accepted member of a
/// family — its lowest observed tone — becomes the parent. The parent is the
/// seed the fit stage uses; choosing the lowest tone keeps its stored ratios
/// greater than one and lets [`family_fit_seed`] recover a missing
/// fundamental when only higher harmonics were detected.
fn group_harmonics(dets: &mut [Detection], p: &DetectParams) {
    let mut order: Vec<usize> = (0..dets.len()).collect();
    order.sort_by(|&a, &b| dets[a].f0.total_cmp(&dets[b].f0).then_with(|| a.cmp(&b)));
    let mut parent: Vec<Option<usize>> = vec![None; dets.len()];
    let mut links: Vec<(usize, usize, f64)> = Vec::new();
    for (position, &j) in order.iter().enumerate() {
        for &i in &order[..position] {
            if parent[i].is_some() {
                continue;
            }
            let (a, b) = (&dets[i], &dets[j]);
            if (a.t0r - b.t0r).abs() > 4.0 || (a.v - b.v).abs() > 30.0 {
                continue;
            }
            if harmonic_frequencies(a.f0, b.f0, 8, 0.015, false) && harmonic_shapes(a, b, p) {
                parent[j] = Some(i);
                links.push((i, j, b.f0 / a.f0));
                break;
            }
        }
    }
    for (i, j, ratio) in links {
        dets[j].harmonic_of = Some(dets[i].id);
        dets[i].harmonics.push(ratio);
    }
}

fn harmonic_shapes(a: &Detection, b: &Detection, p: &DetectParams) -> bool {
    let ta = (a.t0r - a.half_s).max(b.t0r - b.half_s);
    let tb = (a.t0r + a.half_s).min(b.t0r + b.half_s);
    if tb <= ta {
        return false;
    }
    let n = ((tb - ta) / p.path_dt.max(p.hop_s)).ceil() as usize;
    // Use the combined widths of the existing +/- RIDGE_HALF_ROWS accepted-curve masks.
    // This permits neighbouring v/d grid choices for the same physical pass,
    // but not different Doppler transitions that only share a CPA time and tone ratio.
    (0..=n).all(|k| {
        let t = ta + (tb - ta) * k as f64 / n.max(1) as f64;
        let ra = cv_ratio_rel_t0r(t - a.t0r, a.v, a.d, p.c);
        let rb = cv_ratio_rel_t0r(t - b.t0r, b.v, b.d, p.c);
        ((ra / rb).log2() * p.bins_per_octave as f64).abs() <= 2.0 * RIDGE_HALF_ROWS as f64
    })
}

/// Mean of the linear spectrogram along the modelled curve (approach, recede halves) for a
/// continuous (t0r, f0, v, d) hypothesis.
#[allow(clippy::too_many_arguments)]
pub fn path_score(
    spec: &LinSpec,
    t0r: f64,
    f0: f64,
    v: f64,
    d: f64,
    half: f64,
    step: f64,
    c: f64,
) -> (f64, f64) {
    let n = (half / step).floor() as i64;
    let (mut sa, mut na, mut sr, mut nr) = (0.0, 0usize, 0.0, 0usize);
    for k in -n..=n {
        if k == 0 {
            continue;
        }
        let u = k as f64 * step;
        if let Some(val) = spec.bilinear(t0r + u, f0 * cv_ratio_rel_t0r(u, v, d, c)) {
            if k < 0 {
                sa += val as f64;
                na += 1;
            } else {
                sr += val as f64;
                nr += 1;
            }
        }
    }
    let ma = if na * 3 >= n as usize {
        sa / na as f64
    } else {
        f64::NEG_INFINITY
    };
    let mr = if nr * 3 >= n as usize {
        sr / nr as f64
    } else {
        f64::NEG_INFINITY
    };
    (ma, mr)
}

/// Coordinate-descent refinement of a detection on a finer linear spectrogram, over the path
/// half 3 d / v (24 to 240 s). A detection whose half is under 24 s (an edge template's, whose
/// CPA lies too near the recording's start or end for a 24 s path) keeps its own half.
pub fn refine(spec: &LinSpec, det: &Detection, c: f64) -> Detection {
    let mut best = det.clone();
    // Keep the original refinement path for every primary-bank seed. A faster seed must
    // be allowed to refine inside the same 0.8 c domain that measurement already accepts.
    let v_max = if det.v > PRIMARY_MAX_SPEED_MPS {
        0.8 * c
    } else {
        0.6 * c
    };
    let step = spec.dt().max(0.25);
    let fixed_half = (det.half_s < 24.0).then_some(det.half_s);
    let score = |t0r: f64, f0: f64, v: f64, d: f64| {
        let half = fixed_half.unwrap_or_else(|| (3.0 * d / v).clamp(24.0, 240.0));
        let (a, r) = path_score(spec, t0r, f0, v, d, half, step, c);
        (a.min(r), a, r)
    };
    let (mut s, mut sa, mut sr) = score(best.t0r, best.f0, best.v, best.d);
    for round in 0..4 {
        let scale = 1.0 / (1 << round) as f64;
        // f0
        let mut improved = false;
        for k in -12..=12 {
            let f0 = best.f0 * (1.0 + 0.0015 * k as f64 * scale);
            let r = score(best.t0r, f0, best.v, best.d);
            if r.0 > s {
                (s, sa, sr) = r;
                best.f0 = f0;
                improved = true;
            }
        }
        for k in -12..=12 {
            let t0r = best.t0r + 0.5 * k as f64 * scale;
            let r = score(t0r, best.f0, best.v, best.d);
            if r.0 > s {
                (s, sa, sr) = r;
                best.t0r = t0r;
                improved = true;
            }
        }
        for k in -8..=8 {
            let v = (best.v + 2.0 * k as f64 * scale).clamp(20.0, v_max);
            let r = score(best.t0r, best.f0, v, best.d);
            if r.0 > s {
                (s, sa, sr) = r;
                best.v = v;
                improved = true;
            }
        }
        for k in -8..=8 {
            let d = (best.d * (1.0 + 0.05 * k as f64 * scale)).clamp(100.0, 40_000.0);
            let r = score(best.t0r, best.f0, best.v, d);
            if r.0 > s {
                (s, sa, sr) = r;
                best.d = d;
                improved = true;
            }
        }
        if !improved && round > 0 {
            break;
        }
    }
    best.score = s;
    best.score_approach = sa;
    best.score_recede = sr;
    best.half_s = fixed_half.unwrap_or_else(|| (3.0 * best.d / best.v).clamp(24.0, 240.0));
    best
}

// ---------------------------------------------------------------------------
// Support code ported from `fdop-core/src/{spectro,physics}.rs`.
// ---------------------------------------------------------------------------

/// Median of a mutable slice via `select_nth_unstable` (reference `median_f32`).
pub(crate) fn median_f32(v: &mut [f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let k = v.len() / 2;
    let (_, m, _) = v.select_nth_unstable_by(k, f32::total_cmp);
    *m
}

/// Median of an `f64` slice (reference `median_f64`).
pub(crate) fn median_f64(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let k = v.len() / 2;
    let (_, m, _) = v.select_nth_unstable_by(k, f64::total_cmp);
    *m
}

/// Periodic Hann window (reference `hann`).
fn hann(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos())
        .collect()
}

/// How a [`LinSpec`] was produced; the tracing stage reads the window and hop
/// from it (ported from the reference `SpecMeta`).
#[derive(Clone, Debug)]
pub struct SpecMeta {
    /// Analysis sample rate, hertz.
    pub sr: u32,
    /// STFT window length, seconds.
    pub win_s: f64,
    /// STFT hop, seconds.
    pub hop_s: f64,
    /// FFT size.
    pub nfft: usize,
    /// Frequency resolution, hertz.
    pub df: f64,
    /// Requested band edges, hertz.
    pub fmin: f64,
    /// See [`SpecMeta::fmin`].
    pub fmax: f64,
    /// Row-normalisation description.
    pub norm: String,
}

/// Linear spectrogram in dB, row-major `[f][t]` — the subset of the reference
/// `Spec` that detection, refinement and ridge tracing use.
#[derive(Clone)]
pub struct LinSpec {
    /// Frame centre times, seconds.
    pub t: Vec<f64>,
    /// Bin centre frequencies, hertz.
    pub f: Vec<f64>,
    /// dB values, row-major by frequency bin.
    pub db: Vec<f32>,
    /// Spectrogram provenance.
    pub meta: SpecMeta,
}

impl LinSpec {
    /// Number of frames.
    pub fn nt(&self) -> usize {
        self.t.len()
    }
    /// Number of frequency bins.
    pub fn nf(&self) -> usize {
        self.f.len()
    }
    #[inline]
    pub(crate) fn at(&self, fi: usize, ti: usize) -> f32 {
        self.db[fi * self.t.len() + ti]
    }
    /// Frame spacing, seconds.
    pub fn dt(&self) -> f64 {
        if self.t.len() > 1 {
            self.t[1] - self.t[0]
        } else {
            self.meta.hop_s
        }
    }
    /// Bin spacing, hertz.
    pub fn df(&self) -> f64 {
        if self.f.len() > 1 {
            self.f[1] - self.f[0]
        } else {
            self.meta.df
        }
    }
    /// Bilinear sample at (t, f); `None` outside the grid.
    #[inline]
    pub(crate) fn bilinear(&self, tq: f64, fq: f64) -> Option<f32> {
        let (nt, nf) = (self.t.len(), self.f.len());
        if nt < 2 || nf < 2 {
            return None;
        }
        let ti = (tq - self.t[0]) / self.dt();
        let fi = (fq - self.f[0]) / self.df();
        if !(ti >= 0.0 && fi >= 0.0 && ti <= (nt - 1) as f64 && fi <= (nf - 1) as f64) {
            return None;
        }
        let ti = ti.min(nt as f64 - 1.000_001);
        let fi = fi.min(nf as f64 - 1.000_001);
        let (t0, f0) = (ti as usize, fi as usize);
        let (wt, wf) = ((ti - t0 as f64) as f32, (fi - f0 as f64) as f32);
        let a = self.db[f0 * nt + t0];
        let b = self.db[f0 * nt + t0 + 1];
        let c = self.db[(f0 + 1) * nt + t0];
        let d = self.db[(f0 + 1) * nt + t0 + 1];
        Some(a * (1.0 - wt) * (1.0 - wf) + b * wt * (1.0 - wf) + c * (1.0 - wt) * wf + d * wt * wf)
    }
    /// Subtract each row's median over frames `[a, b)` (whole row when `None`).
    pub(crate) fn normalize_rows(&mut self, frames: Option<(usize, usize)>) {
        let _ = self.normalize_rows_with_offsets(frames);
    }

    /// Row medians as in [`Self::normalize_rows`], also returning the removed
    /// per-row offsets so callers can restore raw spectral shape locally.
    pub(crate) fn normalize_rows_with_offsets(
        &mut self,
        frames: Option<(usize, usize)>,
    ) -> Vec<f32> {
        let nt = self.t.len();
        let (a, b) = frames.unwrap_or((0, nt));
        let (a, b) = (a.min(nt), b.min(nt).max(a.min(nt) + 1).min(nt));
        let offsets: Vec<f32> = self
            .db
            .chunks_mut(nt)
            .map(|row| {
                let mut tmp: Vec<f32> = row[a..b].to_vec();
                let m = median_f32(&mut tmp);
                for v in row.iter_mut() {
                    *v -= m;
                }
                m
            })
            .collect();
        self.meta.norm = format!(
            "row-median over t=[{:.1},{:.1}]",
            self.t[a],
            self.t[b.saturating_sub(1)]
        );
        offsets
    }

    /// Row medians computed only over frames with nonzero PCM when an exact
    /// support mask is available (ported from the reference `Spec`).
    pub(crate) fn normalize_rows_with_support(&mut self, support: Option<&[bool]>) -> Vec<f32> {
        let Some(support) = support else {
            return self.normalize_rows_with_offsets(None);
        };
        let offsets = self
            .db
            .chunks_mut(support.len())
            .map(|row| {
                let mut observed: Vec<_> = row
                    .iter()
                    .zip(support)
                    .filter_map(|(&value, &present)| present.then_some(value))
                    .collect();
                let median = median_f32(&mut observed);
                for value in row {
                    *value -= median;
                }
                median
            })
            .collect();
        self.meta.norm = format!(
            "row-median over {} nonzero PCM frames of {}",
            support.iter().filter(|&&present| present).count(),
            support.len(),
        );
        offsets
    }

    /// Frame index nearest `t`.
    pub(crate) fn frame_index(&self, t: f64) -> usize {
        (((t - self.t[0]) / self.dt()).round().max(0.0) as usize)
            .min(self.t.len().saturating_sub(1))
    }
    /// Prepare a fixed time for repeated frequency queries (ported from the
    /// reference `Spec::time_sampler`).
    pub(crate) fn time_sampler(&self, tq: f64) -> Option<TimeSampler<'_>> {
        let (nt, nf) = (self.t.len(), self.f.len());
        if nt < 2 || nf < 2 {
            return None;
        }
        let ti = (tq - self.t[0]) / self.dt();
        if !(ti >= 0.0 && ti <= (nt - 1) as f64) {
            return None;
        }
        let ti = ti.min(nt as f64 - 1.000_001);
        let t0 = ti as usize;
        Some(TimeSampler {
            spec: self,
            t0,
            wt: (ti - t0 as f64) as f32,
            df: self.df(),
        })
    }
}

/// The time half of bilinear interpolation, reused while sampling many
/// frequencies along one integration frame (ported from the reference).
#[derive(Clone, Copy)]
pub(crate) struct TimeSampler<'a> {
    spec: &'a LinSpec,
    t0: usize,
    wt: f32,
    df: f64,
}

impl TimeSampler<'_> {
    #[inline]
    pub(crate) fn sample(self, fq: f64) -> Option<f32> {
        let (nt, nf) = (self.spec.t.len(), self.spec.f.len());
        let fi = (fq - self.spec.f[0]) / self.df;
        if !(fi >= 0.0 && fi <= (nf - 1) as f64) {
            return None;
        }
        let fi = fi.min(nf as f64 - 1.000_001);
        let f0 = fi as usize;
        let (wt, wf) = (self.wt, (fi - f0 as f64) as f32);
        let a = self.spec.db[f0 * nt + self.t0];
        let b = self.spec.db[f0 * nt + self.t0 + 1];
        let c = self.spec.db[(f0 + 1) * nt + self.t0];
        let d = self.spec.db[(f0 + 1) * nt + self.t0 + 1];
        Some(a * (1.0 - wt) * (1.0 - wf) + b * wt * (1.0 - wf) + c * (1.0 - wt) * wf + d * wt * wf)
    }
}

/// Digitally empty STFT windows carry no background observation (ported from
/// the reference `pcm_frame_support`).
pub(crate) fn pcm_frame_support(
    x: &[f32],
    sr: u32,
    win_s: f64,
    hop_s: f64,
    frames: usize,
) -> Option<Vec<bool>> {
    let win = (win_s * f64::from(sr)).round() as usize;
    let hop = ((hop_s * f64::from(sr)).round() as usize).max(1);
    let support: Vec<_> = (0..frames)
        .map(|i| {
            x[i * hop..i * hop + win]
                .iter()
                .any(|&sample| sample != 0.0)
        })
        .collect();
    let present = support.iter().filter(|&&observed| observed).count();
    (present > 0 && present < frames).then_some(support)
}

/// Hann STFT of `x` restricted to `[fmin, fmax]`, raw dB
/// (`power / (sum w)^2`), sequential port of the reference `stft_band_db`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stft_band_db(
    x: &[f32],
    sr: u32,
    win_s: f64,
    hop_s: f64,
    fmin: f64,
    fmax: f64,
    df_max: f64,
    t_offset: f64,
) -> Result<LinSpec, String> {
    let srf = sr as f64;
    let nwin = (win_s * srf).round() as usize;
    let hop = ((hop_s * srf).round() as usize).max(1);
    if nwin < 8 || x.len() < nwin {
        return Err(format!(
            "audio ({} samples) shorter than one {win_s} s window",
            x.len()
        ));
    }
    let nfft = nwin.max((srf / df_max).ceil() as usize).next_power_of_two();
    let df = srf / nfft as f64;
    let b0 = (fmin / df).ceil() as usize;
    let b1 = ((fmax / df).floor() as usize).min(nfft / 2);
    if b1 <= b0 + 1 {
        return Err("empty frequency band".into());
    }
    let nb = b1 - b0 + 1;
    let nfr = (x.len() - nwin) / hop + 1;
    let w = hann(nwin);
    let wsum: f64 = w.iter().sum();
    let norm = wsum * wsum;

    use realfft::RealFftPlanner;
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(nfft);
    let mut buf = fft.make_input_vec();
    let mut spectrum = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();

    let mut db = vec![0f32; nb * nfr];
    for ti in 0..nfr {
        let s = ti * hop;
        for (k, b) in buf.iter_mut().enumerate() {
            *b = if k < nwin {
                f64::from(x[s + k]) * w[k]
            } else {
                0.0
            };
        }
        fft.process_with_scratch(&mut buf, &mut spectrum, &mut scratch)
            .map_err(|e| format!("fft failed: {e}"))?;
        for (fi, v) in db.chunks_mut(nfr).take(nb).enumerate() {
            let bin = b0 + fi;
            let value = spectrum.get(bin).map_or((0.0, 0.0), |c| (c.re, c.im));
            v[ti] =
                (10.0 * ((value.0 * value.0 + value.1 * value.1) / norm + 1e-20).log10()) as f32;
        }
    }
    let t = (0..nfr)
        .map(|i| t_offset + (i * hop) as f64 / srf + nwin as f64 / (2.0 * srf))
        .collect();
    let f = (b0..=b1).map(|k| k as f64 * df).collect();
    Ok(LinSpec {
        t,
        f,
        db,
        meta: SpecMeta {
            sr,
            win_s,
            hop_s,
            nfft,
            df,
            fmin,
            fmax,
            norm: String::new(),
        },
    })
}

// -- physics (verbatim port of `fdop-core/src/physics.rs` helpers) -----------

/// Frequency ratio f/f0 at reception offset `u_r` from the delayed CPA t0r.
fn cv_ratio_rel_t0r(u_r: f64, v: f64, d: f64, c: f64) -> f64 {
    cv_ratio(u_r + d / c, v, d, c)
}

fn cv_ratio(u: f64, v: f64, d: f64, c: f64) -> f64 {
    let (c2, v2) = (c * c, v * v);
    let a = c2 - v2;
    let q = (c2 * v2 * u * u + d * d * a).sqrt();
    (c2 / a) * (1.0 - v2 * u / q)
}

/// Small-integer tone ratios, independent of which member of a harmonic family is louder.
fn harmonic_frequencies(
    a: f64,
    b: f64,
    max_order: u32,
    tolerance: f64,
    include_unison: bool,
) -> bool {
    if !(a.is_finite() && b.is_finite() && a > 0.0 && b > 0.0) {
        return false;
    }
    let ratio = a.max(b) / a.min(b);
    (1..=max_order).any(|m| {
        (1..=m.min(4)).any(|q| {
            (include_unison || m != q) && (ratio / (m as f64 / q as f64) - 1.0).abs() < tolerance
        })
    })
}

/// Survey the mono analysis-rate audio and run the full detection bank,
/// returning every accepted detection (harmonic family members included,
/// `harmonic_of`/`harmonics` populated) refined on the linear spectrogram,
/// plus the number of accepted candidates the `max_detections` cap cut.
///
/// # Errors
///
/// Returns [`EventError::Detection`] when the audio is too short for one
/// window or the transform fails, and [`EventError::NotFinite`] for unusable
/// parameters.
pub fn detect_audio(
    x: &[f32],
    sr_hz: f64,
    p: &DetectParams,
) -> Result<(Vec<Detection>, usize), crate::error::EventError> {
    use crate::error::EventError;
    if !p.c.is_finite() || p.c <= 0.0 || p.v_grid.is_empty() || p.d_grid.is_empty() {
        return Err(EventError::NotFinite);
    }
    let sr = sr_hz.round();
    if !(sr >= 1.0 && sr <= f64::from(u32::MAX)) {
        return Err(EventError::NotFinite);
    }
    let (ls, lin) = survey(x, sr as u32, p).map_err(EventError::Detection)?;
    let (mut dets, cut, _) = detect_counted_with_budget(&ls, p);
    for d in &mut dets {
        *d = refine(&lin, d, p.c);
    }
    // Grouping in `detect_counted_with_budget` runs on grid seeds. Refinement
    // moves every `f0`, so rebuild the family ratios from the refined values;
    // otherwise a member's stored ratio no longer matches its own `f0`.
    for d in &mut dets {
        d.harmonic_of = None;
        d.harmonics.clear();
    }
    group_harmonics(&mut dets, p);
    Ok((dets, cut))
}

/// Largest harmonic number a family seed may use, matching the detector's
/// small-integer ratio search.
const MAX_FAMILY_HARMONIC: u32 = 8;
/// Fractional tolerance for calling a measured ratio an integer harmonic.
const FAMILY_RATIO_TOLERANCE: f64 = 0.02;

/// Fundamental frequency and observed harmonic numbers implied by a
/// detection's harmonic family, for seeding an integer-harmonic fit.
///
/// `det.harmonics` lists frequency ratios to `det.f0`. The smallest
/// denominator `q` for which `1/q` divides every ratio into an integer within
/// [`FAMILY_RATIO_TOLERANCE`] gives the fundamental as `det.f0 / q`; each
/// family member's harmonic number is its ratio over that divisor. A search
/// over small denominators tolerates the few-percent frequency error of a
/// refined ridge, where a continued-fraction gcd would collapse to noise.
/// Only observed members are listed — an undetected fundamental tone is not
/// invented. The returned harmonic list is sorted, deduplicated and never
/// empty.
pub fn family_fit_seed(det: &Detection) -> (f64, Vec<u32>) {
    let mut ratios: Vec<f64> = std::iter::once(1.0)
        .chain(det.harmonics.iter().copied())
        .filter(|r| r.is_finite() && *r > 0.0)
        .collect();
    if ratios.is_empty() {
        return (det.f0, vec![1]);
    }
    ratios.sort_by(f64::total_cmp);
    let mut divisor = 1.0;
    'denominators: for q in 1..=MAX_FAMILY_HARMONIC {
        let candidate = 1.0 / f64::from(q);
        for &ratio in &ratios {
            let number = (ratio / candidate).round();
            if !(1.0..=f64::from(MAX_FAMILY_HARMONIC)).contains(&number) {
                continue 'denominators;
            }
            if ((ratio / candidate) - number).abs() > FAMILY_RATIO_TOLERANCE * number {
                continue 'denominators;
            }
        }
        divisor = candidate;
        break;
    }
    let fundamental = det.f0 * divisor;
    let mut harmonics: Vec<u32> = ratios
        .iter()
        .map(|r| (r / divisor).round() as u32)
        .filter(|&n| (1..=MAX_FAMILY_HARMONIC).contains(&n))
        .collect();
    harmonics.sort_unstable();
    harmonics.dedup();
    if harmonics.is_empty() {
        harmonics.push(1);
    }
    (fundamental, harmonics)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detection(id: usize, f0: f64, t0r: f64, v: f64, d: f64) -> Detection {
        Detection {
            id,
            t0r,
            f0,
            v,
            d,
            score: 10.0,
            score_approach: 0.0,
            score_recede: 0.0,
            half_s: 30.0,
            harmonic_of: None,
            harmonics: Vec::new(),
            from_contrast: false,
        }
    }

    #[test]
    fn family_seed_recovers_a_third_harmonic_fundamental() {
        // Measured 3rd harmonic and its two siblings: ratios to the parent
        // are 2/3 and 1/3 within the refinement's few-percent error.
        let mut det = detection(0, 374.2, 50.5, 87.0, 645.0);
        det.harmonics = vec![0.6674, 0.3289];
        let (fundamental, harmonics) = family_fit_seed(&det);
        assert!((fundamental - 124.73).abs() < 0.2, "{fundamental}");
        assert_eq!(harmonics, vec![1, 2, 3]);
    }

    #[test]
    fn family_seed_keeps_a_missing_fundamental_out_of_the_fit() {
        // Only the 2nd and 3rd harmonics were detected: the fundamental is
        // half the lowest tone, and the harmonic numbers start at 2.
        let mut det = detection(0, 220.0, 21.5, 88.0, 640.0);
        det.harmonics = vec![1.5];
        let (fundamental, harmonics) = family_fit_seed(&det);
        assert!((fundamental - 110.0).abs() < 0.1, "{fundamental}");
        assert_eq!(harmonics, vec![2, 3]);
    }

    #[test]
    fn grouping_promotes_the_lowest_tone_to_family_parent() {
        let p = DetectParams::default();
        let mut dets = vec![
            detection(0, 220.8, 21.5, 88.0, 641.0),
            detection(1, 110.1, 21.5, 88.0, 641.0),
            detection(2, 330.8, 21.5, 88.0, 641.0),
        ];
        group_harmonics(&mut dets, &p);
        assert_eq!(dets[1].harmonic_of, None);
        assert_eq!(dets[0].harmonic_of, Some(1));
        assert_eq!(dets[2].harmonic_of, Some(1));
        let (fundamental, harmonics) = family_fit_seed(&dets[1]);
        assert!((fundamental - 110.1).abs() < 0.1, "{fundamental}");
        assert_eq!(harmonics, vec![1, 2, 3]);
    }
}
