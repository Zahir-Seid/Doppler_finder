//! `doppler analyze` — run the pipeline on one recording and export the
//! result payload plus the run manifest (CLI-02, FR-IN-02/03, FR-OUT-04).
//!
//! Tracks come from a simulator feed (`--feed feed.json`, the degraded ADS-B
//! feed `doppler sim` writes) or from a local [`adsb::TrackStore`]
//! (`--tracks DIR`). Feed timestamps are seconds from the recording start,
//! so `--start-unix` anchors them to the UTC clock the search stages use;
//! without it a feed cannot be placed in time and `--tracks` must be used.
//!
//! Terrain and geoid models are optional file inputs (`--dem`, `--geoid`,
//! the grid text formats of `geodesy`); without them the run assumes flat
//! terrain and zero geoid undulation, which matches the flat synthetic
//! world the simulator generates but is wrong for real terrain — the
//! manifest records which models were used.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use core_types::{Cancel, LatLon, UtcMillis};
use dsp::MediaDecoder as _;
use pipeline::{
    AnalyzeSpec, AtmosphereSource, DataSource, FrontEndSpec, LocalizeSpec, Location,
    ManifestInputs, PipelineConfig, ResultPayload, RunMode, build_manifest, parameter_hash,
    public_cell, render_figures,
};
use search::{
    Calibration, CoarseEnv, ErrorBudget, GridSpec, JoinConfig, RefineBounds, UniformPrior,
    VerdictThresholds, WorkBudget,
};

use crate::common::{
    StderrProgress, job_ctx, parse_bbox, sha256_file, sha256_hex, unix_s_to_utc_millis,
    watch_ctrl_c, write_json,
};

/// Arguments for `doppler analyze`.
#[derive(Debug, Args)]
pub struct AnalyzeArgs {
    /// Input audio or video file.
    pub path: PathBuf,
    /// Simulator degraded-feed JSON (`feed.json` from `doppler sim`).
    #[arg(long)]
    pub feed: Option<PathBuf>,
    /// Local track-store directory to read cached tracks from.
    #[arg(long)]
    pub tracks: Option<PathBuf>,
    /// Recording start as Unix seconds; required with `--feed`, also sets
    /// the known-time term of the search.
    #[arg(long)]
    pub start_unix: Option<f64>,
    /// Standard deviation of `--start-unix`, seconds.
    #[arg(long, default_value_t = 1.0)]
    pub start_sigma_s: f64,
    /// Observer search box `lat0,lon0,lat1,lon1` in degrees.
    #[arg(long)]
    pub bbox: String,
    /// Coarse-grid cell size in metres.
    #[arg(long, default_value_t = 1_000.0)]
    pub grid_cell_m: f64,
    /// Ear height above terrain in metres.
    #[arg(long, default_value_t = 1.7)]
    pub ear_height_m: f64,
    /// Sound speed in metres per second; defaults to the standard atmosphere.
    #[arg(long)]
    pub sound_speed: Option<f64>,
    /// Terrain grid file (`geodesy::DemGrid` text format).
    #[arg(long)]
    pub dem: Option<PathBuf>,
    /// Geoid grid file (`geodesy::GeoidGrid` text format).
    #[arg(long)]
    pub geoid: Option<PathBuf>,
    /// ADS-B timing sigma in seconds.
    #[arg(long, default_value_t = 0.5)]
    pub adsb_timing_sigma_s: f64,
    /// Result mode: `research` discloses exact geometry, `public` a coarse cell.
    #[arg(long, default_value = "research", value_enum)]
    pub mode: ModeArg,
    /// Public cell side length in metres (D-1).
    #[arg(long, default_value_t = 2_000.0)]
    pub public_cell_m: f64,
    /// Output directory for `result.json`, `manifest.json` and figures.
    #[arg(long, default_value = "analyze-out")]
    pub out: PathBuf,
    /// Use only local inputs (the default for this command; accepted for
    /// interface parity with the service).
    #[arg(long)]
    pub offline: bool,
}

/// Result-mode choice on the command line.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ModeArg {
    /// Exact observer, region cells and recording start.
    Research,
    /// Coarse public cell only.
    Public,
}

/// Flat terrain stand-in used when no DEM file is supplied.
#[derive(Debug)]
struct FlatTerrain;

impl geodesy::ElevationModel for FlatTerrain {
    fn elevation_m(&self, _position: LatLon) -> Result<f64, geodesy::GeodesyError> {
        Ok(0.0)
    }
}

/// Zero geoid undulation used when no geoid file is supplied.
#[derive(Debug)]
struct ZeroGeoid;

impl geodesy::GeoidModel for ZeroGeoid {
    fn undulation_m(&self, _position: LatLon) -> Result<f64, geodesy::GeodesyError> {
        Ok(0.0)
    }
}

/// Run the `analyze` command.
#[allow(clippy::too_many_lines)]
pub fn run(args: &AnalyzeArgs) -> Result<()> {
    let [min_lat, min_lon, max_lat, max_lon] = parse_bbox(&args.bbox)?;
    if !(min_lat < max_lat && min_lon < max_lon) {
        bail!("bbox must be ordered south,west,north,east");
    }
    if args.feed.is_some() == args.tracks.is_some() {
        bail!("give exactly one of --feed or --tracks");
    }
    if args.feed.is_some() && args.start_unix.is_none() {
        bail!("--feed needs --start-unix to place feed times on the UTC clock");
    }

    // Decode once to learn the input rate, then build the front end for it.
    // The pipeline decodes again inside `analyze`; media decode is cheap
    // relative to detection and this keeps `FrontEndConfig` honest about
    // the rate it was designed for.
    let decoder = dsp::FfmpegDecoder::new(dsp::DecoderConfig::for_sample_rate(48_000.0))
        .context("could not build ffmpeg decoder")?;
    let probe = decoder
        .decode(&args.path)
        .with_context(|| format!("could not decode {}", args.path.display()))?;
    let input_rate = probe.sample_rate_hz();

    let tracks = load_tracks(args)?;
    let (terrain, terrain_label): (Box<dyn geodesy::ElevationModel>, &str) = match &args.dem {
        Some(path) => (
            Box::new(
                geodesy::DemGrid::parse(
                    &std::fs::read_to_string(path)
                        .with_context(|| format!("could not read DEM {}", path.display()))?,
                )
                .with_context(|| format!("{} is not a DEM grid", path.display()))?,
            ),
            "dem-file",
        ),
        None => (Box::new(FlatTerrain), "flat-stand-in"),
    };
    let (geoid, geoid_label): (Box<dyn geodesy::GeoidModel>, &str) = match &args.geoid {
        Some(path) => (
            Box::new(
                geodesy::GeoidGrid::parse(
                    &std::fs::read_to_string(path)
                        .with_context(|| format!("could not read geoid {}", path.display()))?,
                )
                .with_context(|| format!("{} is not a geoid grid", path.display()))?,
            ),
            "geoid-file",
        ),
        None => (Box::new(ZeroGeoid), "zero-stand-in"),
    };
    eprintln!(
        "[analyze] terrain={terrain_label} geoid={geoid_label} tracks={} input={} Hz",
        tracks.len(),
        input_rate
    );

    let sound_speed = args
        .sound_speed
        .unwrap_or_else(|| acoustics::Atmosphere::standard().speed_of_sound_m_per_s());
    let start_unix = args.start_unix;
    let known_time = start_unix.map(|unix| (unix, args.start_sigma_s));
    let error_budget = ErrorBudget::default();
    let prior = UniformPrior;

    let front_end = dsp::FrontEndConfig::for_input_rate(input_rate);
    let analysis_rate = front_end.output_rate_hz;
    let spec = AnalyzeSpec {
        decoder: &decoder,
        media_path: &args.path,
        front_end: FrontEndSpec {
            front_end,
            stft: dsp::StftConfig::survey(analysis_rate).context("could not build STFT config")?,
            whiten: dsp::WhiteningConfig::default(),
            detect: events::fdop_detect::DetectParams {
                // Match the simulator/pipeline sound speed so the Doppler
                // templates use the same physics as the audio.
                c: sound_speed,
                ..events::fdop_detect::DetectParams::default()
            },
            fit: events::DirectConfig {
                sound_speed_m_per_s: sound_speed,
                ..events::DirectConfig::default()
            },
            measure: events::fdop_measure::MeasureParams {
                c: sound_speed,
                ..events::fdop_measure::MeasureParams::default()
            },
            track_fit: events::fit::FitConfig {
                sound_speed_m_per_s: sound_speed,
                ..events::fit::FitConfig::default()
            },
            quality: events::QualityConfig {
                sound_speed_m_per_s: sound_speed,
                ..events::QualityConfig::default()
            },
        },
        localize: LocalizeSpec {
            tracks: &tracks,
            grid: GridSpec {
                min_lat_deg: min_lat,
                max_lat_deg: max_lat,
                min_lon_deg: min_lon,
                max_lon_deg: max_lon,
                cell_size_m: args.grid_cell_m,
            },
            coarse_env: CoarseEnv {
                terrain: terrain.as_ref(),
                geoid: geoid.as_ref(),
                ear_height_m: core_types::Metres(args.ear_height_m),
                sound_speed_m_per_s: sound_speed,
                budget: &error_budget,
                gate_sigma: search::DEFAULT_GATE_SIGMA,
                adsb_timing_sigma_s: args.adsb_timing_sigma_s,
            },
            join: JoinConfig {
                cell_size_m: args.grid_cell_m,
                reference_lat_deg: f64::midpoint(min_lat, max_lat),
                clock_bin_s: search::PROVISIONAL_CLOCK_BIN_S,
            },
            error_budget: &error_budget,
            adsb_timing_sigma_s: args.adsb_timing_sigma_s,
            known_time,
            prior: &prior,
            refine_bounds: RefineBounds {
                min_east_m: -100_000.0,
                max_east_m: 100_000.0,
                min_north_m: -100_000.0,
                max_north_m: 100_000.0,
                min_s_unix_s: 0.0,
                max_s_unix_s: 4_102_444_800.0,
            },
            work: WorkBudget::default(),
            cluster_radius_m: search::PROVISIONAL_CLUSTER_RADIUS_M,
            top_k: search::DEFAULT_TOP_K,
            verdict: VerdictThresholds::default(),
            calibration: Calibration::provisional(),
            contour: search::ContourParams::default(),
        },
        config: PipelineConfig {
            mode: RunMode::Research,
            public_cell_m: args.public_cell_m,
        },
    };

    let cancel = Cancel::new();
    watch_ctrl_c(cancel.clone());
    let ctx = job_ctx(cancel, &args.out);
    let outcome = pipeline::analyze(&ctx, &spec, &StderrProgress).context("pipeline failed")?;

    // Location disclosure follows the requested mode (PIP-03/PIP-04).
    let location = match &outcome.localize {
        Some(localize) => match &localize.refined {
            Some(refined) if matches!(args.mode, ModeArg::Public) => Location::Public {
                cell: public_cell(refined.observer, args.public_cell_m)
                    .context("could not coarsen observer")?,
                region_radius_m: localize
                    .contour
                    .as_ref()
                    .map(|region| region.region_radius_m),
                posterior_mass: localize
                    .clusters
                    .first()
                    .map_or(0.0, |cluster| cluster.posterior_mass),
            },
            Some(refined) => {
                let region = localize.contour.as_ref();
                Location::Research {
                    observer: refined.observer,
                    region_cells: region.map_or_else(Vec::new, |r| r.cells.clone()),
                    region_step_m: region.map_or(0.0, |r| r.step_m),
                    region_radius_m: region.map_or(f64::INFINITY, |r| r.region_radius_m),
                    region_area_radius_m: region.map_or(f64::INFINITY, |r| r.area_radius_m),
                    region_lower_bound: region.is_none_or(|r| r.lower_bound),
                    recording_start_unix_s: refined.s_unix_s,
                    posterior_mass: localize
                        .clusters
                        .first()
                        .map_or(0.0, |cluster| cluster.posterior_mass),
                }
            }
            None => Location::None,
        },
        None => Location::None,
    };

    // Figures are rendered off the compute path into the output directory.
    let figure_names =
        render_figures(&outcome, sound_speed, &args.out.join("figures")).unwrap_or_default();

    let params = serde_json::json!({
        "media": args.path.file_name().map(|n| n.to_string_lossy().into_owned()),
        "bbox": args.bbox,
        "grid_cell_m": args.grid_cell_m,
        "ear_height_m": args.ear_height_m,
        "sound_speed": sound_speed,
        "mode": format!("{:?}", args.mode),
        "adsb_timing_sigma_s": args.adsb_timing_sigma_s,
        "start_unix": start_unix,
        "start_sigma_s": args.start_sigma_s,
    });
    let inputs = ManifestInputs {
        job_id: ctx.job_id,
        git_commit: option_env!("GIT_COMMIT").map(str::to_owned),
        crate_version: env!("CARGO_PKG_VERSION").to_owned(),
        parameter_hash: parameter_hash(&params),
        rng_seed: 0,
        data_sources: data_sources(args, &tracks)?,
        atmosphere: AtmosphereSource::StandardFallback,
        models: Calibration::provisional().model_versions("fdop-search-v0"),
        thread_count: std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
    };
    let manifest = build_manifest(inputs, &outcome);
    let manifest_json = manifest
        .to_json_and_hash()
        .context("could not serialize manifest")?;

    let payload = ResultPayload::build(
        &outcome,
        &tracks,
        &manifest_json.sha256,
        location,
        figure_names,
    );
    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("could not create {}", args.out.display()))?;
    write_json(&args.out.join("result.json"), &payload)?;
    write_json(
        &args.out.join("manifest.json"),
        &serde_json::json!({
            "manifest": manifest_json.json,
            "sha256": manifest_json.sha256,
        }),
    )?;

    eprintln!(
        "[analyze] verdict {:?} reasons {:?} -> {}",
        payload.verdict,
        payload.reason_codes,
        args.out.display()
    );
    Ok(())
}

/// Load tracks from `--feed` or `--tracks`.
fn load_tracks(args: &AnalyzeArgs) -> Result<Vec<adsb::FlightTrack>> {
    if let Some(feed_path) = &args.feed {
        let feed: sim::Feed = serde_json::from_str(
            &std::fs::read_to_string(feed_path)
                .with_context(|| format!("could not read {}", feed_path.display()))?,
        )
        .with_context(|| format!("{} is not a sim feed", feed_path.display()))?;
        return Ok(feed_to_tracks(feed, args.start_unix.unwrap_or(0.0)));
    }
    let store_dir = args
        .tracks
        .as_ref()
        .map_or_else(|| PathBuf::from("data/tracks"), PathBuf::from);
    let [min_lat, min_lon, max_lat, max_lon] = parse_bbox(&args.bbox)?;
    // A track-store query needs a UTC window; the feed window comes from
    // --start-unix when given, otherwise the whole store range is read.
    let from_ms = args
        .start_unix
        .map_or(0, |unix| (unix * 1000.0).round() as i64);
    let to_ms = args.start_unix.map_or(i64::MAX / 2, |unix| {
        (unix * 1000.0).round() as i64 + 86_400_000
    });
    let query = adsb::RegionQuery {
        min_lat_deg: min_lat,
        min_lon_deg: min_lon,
        max_lat_deg: max_lat,
        max_lon_deg: max_lon,
        from: UtcMillis(from_ms),
        to: UtcMillis(to_ms),
    };
    let store = adsb::TrackStore::new(&store_dir);
    store
        .read_tracks(&query)
        .with_context(|| format!("could not read track store {}", store_dir.display()))
}

/// Convert a simulator feed into [`adsb::FlightTrack`]s.
///
/// Feed times are seconds from the recording start; `start_unix` places
/// them on the UTC clock. Callsigns become synthetic ICAO24 labels because
/// the feed carries no addresses; the search layer treats the field as a
/// label only.
fn feed_to_tracks(feed: sim::Feed, start_unix: f64) -> Vec<adsb::FlightTrack> {
    let mut by_callsign: BTreeMap<String, Vec<sim::TrackPoint>> = BTreeMap::new();
    for point in feed.points() {
        by_callsign
            .entry(point.callsign.clone())
            .or_default()
            .push(point.clone());
    }
    let mut tracks = Vec::with_capacity(by_callsign.len());
    for (callsign, mut points) in by_callsign {
        points.sort_by(|a, b| a.t_s.total_cmp(&b.t_s));
        let samples = points
            .iter()
            .map(|point| adsb::TrackSample {
                utc: unix_s_to_utc_millis(start_unix + point.t_s),
                lat_deg: point.position.lat_deg.0,
                lon_deg: point.position.lon_deg.0,
                geometric_altitude_m: point.altitude_m,
                barometric_altitude_m: None,
                ground_speed_m_per_s: point.ground_speed_m_per_s,
                track_deg: point.track_deg,
                vertical_rate_m_per_s: point.vertical_rate_m_per_s,
                latency_s: None,
                flags: 0,
            })
            .collect();
        tracks.push(adsb::FlightTrack {
            icao24: crate::common::synthetic_icao24(&callsign),
            callsign: Some(callsign),
            type_code: None,
            source: adsb::TrackSourceKind::AdsbLol,
            samples,
        });
    }
    tracks
}

/// Data sources for the manifest: the feed file or the track-store query.
fn data_sources(args: &AnalyzeArgs, tracks: &[adsb::FlightTrack]) -> Result<Vec<DataSource>> {
    let mut sources = Vec::new();
    if let Some(feed_path) = &args.feed {
        let stats = adsb::sampling_stats(tracks);
        let hash = sha256_file(feed_path)?;
        sources.push(match stats {
            Some(stats) => stats.data_source("sim-feed", "feed-v1", hash),
            None => DataSource {
                source: "sim-feed".to_owned(),
                version: "feed-v1".to_owned(),
                file_sha256: hash,
                sampling_median_s: 0.0,
                sampling_p90_s: 0.0,
                latency_median_s: None,
                latency_p90_s: None,
            },
        });
    }
    if args.tracks.is_some() {
        let query = serde_json::json!({
            "bbox": args.bbox,
            "start_unix": args.start_unix,
        });
        sources.push(DataSource {
            source: "track-store".to_owned(),
            version: TRACK_STORE_SCHEMA_VERSION_LABEL.to_owned(),
            file_sha256: sha256_hex(query.to_string().as_bytes()),
            sampling_median_s: adsb::sampling_stats(tracks).map_or(0.0, |s| s.median_s),
            sampling_p90_s: adsb::sampling_stats(tracks).map_or(0.0, |s| s.p90_s),
            latency_median_s: adsb::sampling_stats(tracks).and_then(|s| s.latency_median_s),
            latency_p90_s: adsb::sampling_stats(tracks).and_then(|s| s.latency_p90_s),
        });
    }
    Ok(sources)
}

const TRACK_STORE_SCHEMA_VERSION_LABEL: &str = "track-store-v2";
