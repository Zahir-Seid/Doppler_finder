//! `doppler ingest` — fill the local track store from a dump archive
//! (CLI-03, FR-DA-01, FR-DA-04).
//!
//! The archive is always a local file: a `.tar` of `trace_full_*` members, a
//! directory tree of them, or a single member. Remote release discovery and
//! download belong to the fetch layer and are not wired yet, so `--offline`
//! is accepted for interface parity — every ingest here is already offline.
//! Measured sampling statistics per source and UTC day are printed and
//! written to `ingest-runs.json` beside the store.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::common::{parse_bbox, write_json};

/// Arguments for `doppler ingest`.
#[derive(Debug, Args)]
pub struct IngestArgs {
    /// Local archive: tar, directory of `trace_full_*` files, or one member.
    #[arg(long)]
    pub archive: PathBuf,
    /// Track cache directory to fill.
    #[arg(long, default_value = "data/tracks")]
    pub store: PathBuf,
    /// Region `lat0,lon0,lat1,lon1` in degrees.
    #[arg(long)]
    pub bbox: String,
    /// Window start, ISO `YYYY-MM-DD` or Unix seconds.
    #[arg(long)]
    pub from: String,
    /// Window end, ISO `YYYY-MM-DD` or Unix seconds.
    #[arg(long)]
    pub to: String,
    /// Cache-only mode; every ingest is local already, so this is accepted
    /// for parity and changes nothing.
    #[arg(long)]
    pub offline: bool,
}

/// Run the `ingest` command.
pub fn run(args: &IngestArgs) -> Result<()> {
    let [min_lat, min_lon, max_lat, max_lon] = parse_bbox(&args.bbox)?;
    let from_ms = parse_time_arg(&args.from)?;
    let to_ms = parse_time_arg(&args.to)?;
    if from_ms >= to_ms {
        bail!("--from must be before --to");
    }

    let spec = adsb::DumpSpec {
        min_lat_deg: min_lat,
        min_lon_deg: min_lon,
        max_lat_deg: max_lat,
        max_lon_deg: max_lon,
        t_start_s: from_ms as f64 / 1000.0,
        t_end_s: to_ms as f64 / 1000.0,
    };
    let (tracks, stats) = adsb::ingest_path(&args.archive, &spec)
        .with_context(|| format!("could not ingest {}", args.archive.display()))?;
    eprintln!(
        "[ingest] {} members, {} bytes -> {} track(s)",
        stats.members,
        stats.bytes,
        tracks.len()
    );

    let store = adsb::TrackStore::new(&args.store);
    let runs = store
        .write_tracks(&tracks)
        .with_context(|| format!("could not write {}", args.store.display()))?;

    let report = serde_json::json!({
        "archive": args.archive,
        "store": args.store,
        "members": stats.members,
        "bytes": stats.bytes,
        "tracks": tracks.len(),
        "runs": runs.iter().map(|run| serde_json::json!({
            "source": run.source.as_str(),
            "date": run.date,
            "rows": run.rows,
            "sampling_median_s": run.sampling_median_s,
            "sampling_p90_s": run.sampling_p90_s,
            "latency_median_s": run.latency_median_s,
            "latency_p90_s": run.latency_p90_s,
            "file_sha256": run.file_sha256,
        })).collect::<Vec<_>>(),
    });
    write_json(&args.store.join("ingest-runs.json"), &report)?;
    eprintln!(
        "[ingest] {} run(s) recorded -> {}",
        runs.len(),
        args.store.display()
    );
    Ok(())
}

/// Parse a `--from`/`--to` argument: `YYYY-MM-DD` (UTC day) or Unix seconds.
fn parse_time_arg(text: &str) -> Result<i64> {
    if let Ok(unix) = text.parse::<f64>() {
        return Ok((unix * 1000.0).round() as i64);
    }
    // ISO date at UTC midnight; civil-date conversion without a chrono dep.
    let parts: Vec<&str> = text.split('-').collect();
    if parts.len() != 3 {
        bail!("expected YYYY-MM-DD or Unix seconds, got '{text}'");
    }
    let mut iter = parts.iter();
    let year: i64 = iter.next().map_or(0, |part| part.parse().unwrap_or(0));
    let month: u32 = iter.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let day: u32 = iter.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    if year == 0 || month == 0 || day == 0 {
        bail!("bad date '{text}'");
    }
    // Days-from-civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Ok(days * 86_400_000)
}
