//! `doppler sim` — scenario JSON to WAV, truth, degraded feed and CRLB
//! report (CLI-01, FR-SIM-01/03/04, SDD section 7).
//!
//! One scenario and one seed produce four artefacts in `--out`:
//! `audio.wav`, `truth.json`, `feed.json` and `crlb.json`. Noise colour,
//! SNR, air absorption and every feed error source are exposed as flags so
//! a scenario file stays a statement of geometry, not of corruption.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;
use sim::{
    AirAbsorption, CrlbReport, ErrorProfile, EventModel, EventTrack, NoiseConfig,
    ObservationWindow, Scenario, SynthesisConfig, degraded_feed, event_bound, position_bound,
    synthesize, tone_frequency_sigma_hz, truth, write_truth, write_wav,
};

/// Arguments for `doppler sim`.
#[derive(Debug, Args)]
pub struct SimArgs {
    /// Scenario JSON file (`scenarios/*.json`).
    pub scenario: PathBuf,
    /// Output directory for audio and reports.
    #[arg(long, default_value = "data/runs")]
    pub out: PathBuf,
    /// Override the scenario seed.
    #[arg(long)]
    pub seed: Option<u64>,
    /// Audio sample rate in hertz.
    #[arg(long, default_value_t = 8_000.0)]
    pub sample_rate_hz: f64,
    /// Peak amplitude of one pass at closest approach, in `(0, 1]`.
    #[arg(long, default_value_t = 0.5)]
    pub amplitude: f64,
    /// Ambient-noise SNR in decibels; omit for clean audio.
    #[arg(long)]
    pub noise_snr_db: Option<f64>,
    /// Noise colour when `--noise-snr-db` is set.
    #[arg(long, default_value = "white", value_enum)]
    pub noise_colour: NoiseColourArg,
    /// Air absorption in dB/km at 1 kHz; omit for a transparent atmosphere.
    #[arg(long)]
    pub absorption_db_per_km: Option<f64>,
    /// Seconds between degraded-feed samples.
    #[arg(long, default_value_t = 1.0)]
    pub feed_interval_s: f64,
    /// Constant feed timestamp latency in seconds.
    #[arg(long, default_value_t = 0.0)]
    pub feed_latency_s: f64,
    /// Feed timestamp jitter standard deviation in seconds.
    #[arg(long, default_value_t = 0.0)]
    pub feed_jitter_s: f64,
    /// Feed position rounding in degrees; zero disables.
    #[arg(long, default_value_t = 0.0)]
    pub feed_pos_quant_deg: f64,
    /// Feed altitude rounding in metres; zero disables.
    #[arg(long, default_value_t = 0.0)]
    pub feed_alt_quant_m: f64,
    /// Baro-minus-geometric altitude offset injected into the feed.
    #[arg(long, default_value_t = 0.0)]
    pub feed_alt_offset_m: f64,
    /// Observation window length for the CRLB report, seconds.
    #[arg(long, default_value_t = 20.0)]
    pub crlb_window_s: f64,
    /// Frequency samples per second inside the CRLB window.
    #[arg(long, default_value_t = 10.0)]
    pub crlb_rate_hz: f64,
    /// Frequency-measurement sigma in hertz for the CRLB; derived from the
    /// noise SNR when `--noise-snr-db` is set, otherwise this value.
    #[arg(long, default_value_t = 0.5)]
    pub crlb_sigma_hz: f64,
}

/// Noise colour choice on the command line.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum NoiseColourArg {
    /// Flat spectrum.
    White,
    /// Low-frequency-weighted.
    Pink,
}

/// The serializable CRLB report: the bound plus the inputs that produced it,
/// so a reader never has to guess which sigma or window was used.
#[derive(Debug, serde::Serialize)]
struct CrlbOutput {
    /// Frequency-measurement sigma in hertz.
    sigma_hz: f64,
    /// Observation window, seconds and samples per second.
    window: ObservationWindow,
    /// Per-event bounds and the combined position bound.
    report: CrlbReport,
}

/// Run the `sim` command.
pub fn run(args: &SimArgs) -> Result<()> {
    let mut scenario: Scenario = serde_json::from_str(
        &std::fs::read_to_string(&args.scenario)
            .with_context(|| format!("could not read {}", args.scenario.display()))?,
    )
    .with_context(|| format!("{} is not a scenario", args.scenario.display()))?;
    if let Some(seed) = args.seed {
        scenario.seed = seed;
    }
    scenario
        .validate()
        .map_err(|e| anyhow::anyhow!("scenario: {e}"))?;

    let noise = args.noise_snr_db.map(|snr_db| match args.noise_colour {
        NoiseColourArg::White => NoiseConfig::white(snr_db),
        NoiseColourArg::Pink => NoiseConfig::pink(snr_db),
    });
    let absorption = match args.absorption_db_per_km {
        Some(db_per_km) => AirAbsorption::new(db_per_km)
            .with_context(|| format!("bad absorption {db_per_km} dB/km"))?,
        None => AirAbsorption::none(),
    };
    let config = SynthesisConfig {
        sample_rate_hz: args.sample_rate_hz,
        duration_s: scenario.duration_s,
        amplitude: args.amplitude,
        absorption,
        noise,
    };
    let atmosphere = acoustics::Atmosphere::standard();

    let samples = synthesize(&scenario, &config, &atmosphere)
        .map_err(|e| anyhow::anyhow!("synthesis: {e}"))?;
    let truth =
        truth(&scenario, &config, &atmosphere).map_err(|e| anyhow::anyhow!("truth: {e}"))?;
    let profile = ErrorProfile {
        sampling_interval_s: args.feed_interval_s,
        latency_s: args.feed_latency_s,
        time_jitter_s: args.feed_jitter_s,
        position_quantization_deg: args.feed_pos_quant_deg,
        altitude_quantization_m: args.feed_alt_quant_m,
        altitude_datum_offset_m: args.feed_alt_offset_m,
    };
    profile
        .validate()
        .map_err(|e| anyhow::anyhow!("feed profile: {e}"))?;
    let feed = degraded_feed(&scenario, &profile).map_err(|e| anyhow::anyhow!("feed: {e}"))?;

    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("could not create {}", args.out.display()))?;
    let wav_path = args.out.join("audio.wav");
    write_wav(&wav_path, &samples).map_err(|e| anyhow::anyhow!("wav: {e}"))?;
    write_truth(args.out.join("truth.json"), &truth).map_err(|e| anyhow::anyhow!("truth: {e}"))?;
    crate::common::write_json(&args.out.join("feed.json"), &feed)?;

    let report = crlb_report(&scenario, &truth, &samples, args)?;
    crate::common::write_json(&args.out.join("crlb.json"), &report)?;

    eprintln!(
        "[sim] {}: {} pass(es), {} samples at {} Hz -> {}",
        scenario.name,
        scenario.passes.len(),
        samples.len(),
        samples.sample_rate_hz(),
        args.out.display()
    );
    let position = &report.report;
    eprintln!(
        "[sim] position bound: sigma {:.1} m over {} event(s){}",
        position.position_sigma_m.0,
        position.event_count,
        if position.is_singular {
            " (singular)"
        } else {
            ""
        }
    );
    Ok(())
}

/// Build the CRLB report for every pass of the scenario.
///
/// The frequency sigma comes from the noise SNR when one was configured —
/// `tone_frequency_sigma_hz` turns peak SNR into a per-sample frequency
/// standard deviation — and falls back to `--crlb-sigma-hz` for clean audio,
/// where no noise floor exists to derive one from.
fn crlb_report(
    scenario: &Scenario,
    truth: &sim::Truth,
    samples: &sim::Samples,
    args: &SimArgs,
) -> Result<CrlbOutput> {
    let window = ObservationWindow {
        duration_s: args.crlb_window_s,
        sample_rate_hz: args.crlb_rate_hz,
    };
    let noise_rms = args
        .noise_snr_db
        .map(|snr_db| f64::from(samples.peak_amplitude()) / 10f64.powf(snr_db / 20.0));
    let sigma_hz = match noise_rms {
        Some(rms) => tone_frequency_sigma_hz(
            f64::from(samples.peak_amplitude()),
            rms,
            window.sample_count().unwrap_or(2),
        )
        .unwrap_or(args.crlb_sigma_hz),
        None => args.crlb_sigma_hz,
    };

    let sound_speed = truth.sound_speed_m_per_s;
    let mut tracks = Vec::with_capacity(scenario.passes.len());
    for (index, pass) in scenario.passes.iter().enumerate() {
        let height_m = pass.altitude_m - scenario.observer.ear_height_m;
        if height_m <= 0.0 {
            bail!("pass {index} does not clear the ear height");
        }
        let model = EventModel {
            closest_range_m: pass.closest_approach_m.hypot(height_m),
            speed_m_per_s: pass.velocity_m_per_s,
            fundamental_hz: pass.fundamental_hz,
            sound_speed_m_per_s: sound_speed,
        };
        let bound = event_bound(&model, &window, sigma_hz)
            .map_err(|e| anyhow::anyhow!("event bound for pass {index}: {e}"))?;
        tracks.push(EventTrack {
            bound,
            azimuth_rad: pass.heading_deg.to_radians(),
            speed_m_per_s: pass.velocity_m_per_s,
        });
    }
    let report = position_bound(&tracks).map_err(|e| anyhow::anyhow!("position bound: {e}"))?;
    Ok(CrlbOutput {
        sigma_hz,
        window,
        report,
    })
}
