//! Shared CLI plumbing: progress reporting, cancellation, argument parsing
//! helpers and file hashing (CLI-05, NFR-02).

use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use core_types::{Cancel, JobCtx, JobId, UtcMillis};
use pipeline::{ProgressSink, Stage};
use sha2::{Digest, Sha256};

/// Progress sink that reports every stage transition to stderr (CLI-05).
///
/// Stdout stays clean for the result JSON; diagnostics belong on stderr.
#[derive(Debug, Default)]
pub struct StderrProgress;

impl ProgressSink for StderrProgress {
    fn progress(&self, stage: Stage, fraction: f64) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "[progress] {stage:?} {:.0}%",
            fraction * 100.0
        );
    }
}

/// Arm a Ctrl-C watcher that flips `cancel` (CLI-05).
///
/// The watcher runs on its own thread with a minimal tokio runtime so the
/// synchronous pipeline keeps its `JobCtx`-only contract. The thread is
/// detached; process exit ends it.
pub fn watch_ctrl_c(cancel: Cancel) {
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("[cli] interrupt received; cancelling job");
                cancel.cancel();
            }
        });
    });
}

/// Build a [`JobCtx`] for one CLI job with the cooperative cancel flag.
pub fn job_ctx(cancel: Cancel, scratch: &Path) -> JobCtx {
    JobCtx {
        job_id: JobId::new_v7(),
        cancel,
        deadline: None,
        scratch_dir: scratch.to_path_buf(),
    }
}

/// Parse a `lat0,lon0,lat1,lon1` bounding box argument.
pub fn parse_bbox(text: &str) -> Result<[f64; 4]> {
    let parts: Vec<&str> = text.split(',').collect();
    if parts.len() != 4 {
        bail!("expected lat0,lon0,lat1,lon1, got '{text}'");
    }
    let mut values = [0.0_f64; 4];
    for (slot, part) in values.iter_mut().zip(parts.iter()) {
        *slot = part
            .trim()
            .parse::<f64>()
            .with_context(|| format!("bad coordinate '{part}' in bbox '{text}'"))?;
    }
    Ok(values)
}

/// Lowercase hex SHA-256 of a file's bytes.
pub fn sha256_file(path: &Path) -> Result<String> {
    let bytes =
        std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// Lowercase hex SHA-256 of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Deterministic 24-bit hex identifier for a simulator callsign.
///
/// Simulated feeds carry callsigns, not ICAO addresses; the search layer
/// only uses the field as a label, so a stable hash keeps runs reproducible.
pub fn synthetic_icao24(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut out = String::with_capacity(6);
    for byte in digest.iter().take(3) {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Unix seconds to [`UtcMillis`], rounding to the nearest millisecond.
pub fn unix_s_to_utc_millis(unix_s: f64) -> UtcMillis {
    UtcMillis((unix_s * 1000.0).round() as i64)
}

/// Write pretty JSON to `path`, creating parent directories.
pub fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(value).context("could not serialize JSON")?;
    std::fs::write(path, text).with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}
