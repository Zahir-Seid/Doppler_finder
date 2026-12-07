//! CLI smoke tests: the `doppler` binary runs `sim`, `ingest`, `analyze` and
//! `eval` end-to-end on local fixtures, writes machine-readable artefacts and
//! rejects bad arguments cleanly. No test opens a socket: every input is a
//! generated or recorded local file.

#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn doppler() -> Command {
    Command::new(env!("CARGO_BIN_EXE_doppler"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cli-smoke-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn str_path(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
}

fn status_of(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const SCENARIO: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scenarios/example-single-pass.json"
);

/// Generate one noisy single-pass recording with its degraded feed.
fn sim_artifacts(tag: &str) -> PathBuf {
    let out = scratch_dir(tag);
    status_of(
        &doppler()
            .args([
                "sim",
                SCENARIO,
                "--out",
                str_path(&out),
                "--noise-snr-db",
                "20",
                "--feed-jitter-s",
                "0.5",
            ])
            .output()
            .expect("spawn doppler sim"),
        "sim",
    );
    out
}

/// Analyze the generated recording with a known UTC start and a local feed.
fn analyze_artifacts(sim: &Path, tag: &str, start_unix: &str, offline: bool) -> PathBuf {
    let out = scratch_dir(tag);
    let mut command = doppler();
    command.args([
        "analyze",
        str_path(&sim.join("audio.wav")),
        "--feed",
        str_path(&sim.join("feed.json")),
        "--start-unix",
        start_unix,
        "--bbox",
        "51.9,12.9,52.1,13.1",
        "--out",
        str_path(&out),
    ]);
    if offline {
        command.arg("--offline");
    }
    status_of(&command.output().expect("spawn doppler analyze"), "analyze");
    out
}

fn has_parquet(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .expect("store dir")
        .filter_map(Result::ok)
        .any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                has_parquet(&path)
            } else {
                path.extension().is_some_and(|ext| ext == "parquet")
            }
        })
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("read json")).expect("parse json")
}

#[test]
fn cli_sim_produces_all_artifacts() {
    let out = scratch_dir("sim");
    let status = doppler()
        .args([
            "sim",
            SCENARIO,
            "--out",
            str_path(&out),
            "--noise-snr-db",
            "20",
            "--feed-jitter-s",
            "0.5",
        ])
        .status()
        .expect("spawn doppler");
    assert!(status.success(), "doppler sim exited {status}");

    for name in ["audio.wav", "truth.json", "feed.json", "crlb.json"] {
        let path = out.join(name);
        assert!(path.is_file(), "missing {name}");
        assert!(std::fs::metadata(&path).expect("meta").len() > 0);
    }

    // The truth file round-trips and carries the scenario's pass.
    let truth: sim::Truth =
        serde_json::from_str(&std::fs::read_to_string(out.join("truth.json")).expect("truth"))
            .expect("truth parses");
    assert_eq!(truth.events.len(), 1);
    assert!(truth.sound_speed_m_per_s > 300.0);

    // The CRLB report states its inputs and flags the single-event
    // singularity honestly.
    let crlb: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("crlb.json")).expect("crlb"))
            .expect("crlb parses");
    assert!(crlb["sigma_hz"].as_f64().expect("sigma") > 0.0);
    assert_eq!(crlb["report"]["is_singular"], true);
}

#[test]
fn cli_sim_rejects_a_missing_scenario() {
    let status = doppler()
        .args(["sim", "does/not/exist.json", "--out", "/tmp/cli-smoke-none"])
        .status()
        .expect("spawn doppler");
    assert!(!status.success());
}

#[test]
fn fr_in_02_analyze_uses_feed_window_and_region() {
    let sim = sim_artifacts("in02");
    let out = analyze_artifacts(&sim, "in02-analyze", "1764000000", false);
    for name in ["result.json", "manifest.json"] {
        assert!(out.join(name).is_file(), "missing {name}");
    }
    assert!(out.join("figures").join("spectrogram.svg").is_file());
    assert!(out.join("figures").join("evidence.svg").is_file());

    let result = read_json(&out.join("result.json"));
    assert!(result.get("verdict").is_some(), "result has no verdict");
    // The feed is recorded as a data source in the manifest.
    let manifest = read_json(&out.join("manifest.json"));
    let inner: serde_json::Value =
        serde_json::from_str(manifest["manifest"].as_str().expect("manifest json"))
            .expect("manifest parses");
    let sources = inner["data_sources"].as_array().expect("data sources");
    assert!(
        sources.iter().any(|source| source["source"] == "sim-feed"),
        "manifest lost the feed source: {sources:?}"
    );
}

#[test]
fn fr_in_03_known_start_is_recorded_in_the_manifest() {
    let sim = sim_artifacts("in03");
    let a = analyze_artifacts(&sim, "in03-a", "1764000000", false);
    let b = analyze_artifacts(&sim, "in03-b", "1764000120", false);
    let hash = |out: &Path| {
        let manifest = read_json(&out.join("manifest.json"));
        let inner: serde_json::Value =
            serde_json::from_str(manifest["manifest"].as_str().expect("manifest json"))
                .expect("manifest parses");
        inner["parameter_hash"].as_str().expect("hash").to_owned()
    };
    assert_ne!(hash(&a), hash(&b), "known start must change the run hash");
}

#[test]
fn fr_out_04_result_and_manifest_are_exported() {
    let sim = sim_artifacts("out04");
    let out = analyze_artifacts(&sim, "out04-analyze", "1764000000", false);
    let result = std::fs::read(out.join("result.json")).expect("result bytes");
    let payload: pipeline::ResultPayload =
        serde_json::from_slice(&result).expect("result parses as a payload");
    assert!(matches!(
        payload.verdict,
        search::Verdict::Locatable | search::Verdict::Ambiguous | search::Verdict::NotLocatable
    ));
    let manifest = read_json(&out.join("manifest.json"));
    assert_eq!(manifest["sha256"].as_str().expect("hash").len(), 64);
}

#[test]
fn nfr_04_offline_analyze_matches_an_online_run() {
    let sim = sim_artifacts("nfr04");
    let online = analyze_artifacts(&sim, "nfr04-online", "1764000000", false);
    let offline = analyze_artifacts(&sim, "nfr04-offline", "1764000000", true);
    let a = read_json(&online.join("result.json"));
    let b = read_json(&offline.join("result.json"));
    // Event ids and the manifest hash are per-run identifiers; the scientific
    // content of the result must be identical with and without `--offline`.
    for field in [
        "verdict",
        "reason_codes",
        "location",
        "aircraft",
        "altimeters",
        "figures",
    ] {
        assert_eq!(a[field], b[field], "offline mode changed {field}");
    }
    // Event ids are per-run UUIDv7 values; the evidence they carry is not.
    let evidence = |value: &serde_json::Value| -> serde_json::Value {
        value
            .as_array()
            .expect("events")
            .iter()
            .map(|event| {
                let mut event = event.clone();
                event.as_object_mut().expect("event").remove("event_id");
                event
            })
            .collect()
    };
    assert_eq!(evidence(&a["events"]), evidence(&b["events"]));
}

#[test]
fn cli_05_progress_is_reported_on_stderr() {
    let sim = sim_artifacts("cli05");
    let out = scratch_dir("cli05-analyze");
    let output = doppler()
        .args([
            "analyze",
            str_path(&sim.join("audio.wav")),
            "--feed",
            str_path(&sim.join("feed.json")),
            "--start-unix",
            "1764000000",
            "--bbox",
            "51.9,12.9,52.1,13.1",
            "--out",
            str_path(&out),
            "--offline",
        ])
        .output()
        .expect("spawn doppler analyze");
    status_of(&output, "analyze");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[analyze] terrain="),
        "no input summary on stderr: {stderr}"
    );
    assert!(
        stderr.contains("[analyze] verdict"),
        "no verdict summary on stderr: {stderr}"
    );
}

const TWO_PASS_SCENARIO: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scenarios/two-pass-localize.json"
);

/// FR-DM-01: a two-pass harmonic-rich recording must produce two harmonic
/// families (not one event per tone) and localize the observer. This is the
/// durable end-to-end proof for the fdop_detect port; the truth-inside-ellipse
/// check is deliberately absent — that is the κ/coverage calibration gap
/// tracked under FR-SL-04/G2.
#[test]
fn fr_dm_01_two_pass_recording_groups_harmonics_and_localizes() {
    let sim = scratch_dir("frdm01-sim");
    status_of(
        &doppler()
            .args([
                "sim",
                TWO_PASS_SCENARIO,
                "--out",
                str_path(&sim),
                "--noise-snr-db",
                "20",
                "--feed-jitter-s",
                "0.2",
            ])
            .output()
            .expect("spawn doppler sim"),
        "sim",
    );
    let out = analyze_artifacts(&sim, "frdm01-analyze", "1764000000", true);

    let result = read_json(&out.join("result.json"));
    assert_eq!(result["verdict"].as_str(), Some("Locatable"));
    assert_eq!(result["reason_codes"].as_array().expect("reasons").len(), 0);
    assert_eq!(result["truncated"].as_bool(), Some(false));

    // At least two retained events must carry a harmonic family — this is the
    // proof that tones of the same pass were grouped, not filed separately.
    let family_events = result["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|event| {
            event["retained"].as_bool() == Some(true)
                && event["harmonic_count"].as_i64().unwrap_or(0) >= 2
        })
        .count();
    assert!(
        family_events >= 2,
        "expected two harmonic families, got {family_events}"
    );

    // The localized observer must be within 1 km of the simulated truth.
    let truth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sim.join("truth.json")).expect("truth"))
            .expect("truth parses");
    let research = &result["location"]["research"]["observer"];
    let (lat, lon) = (
        research["lat_deg"].as_f64().expect("lat"),
        research["lon_deg"].as_f64().expect("lon"),
    );
    let (tlat, tlon) = (
        truth["observer"]["position"]["lat_deg"]
            .as_f64()
            .expect("truth lat"),
        truth["observer"]["position"]["lon_deg"]
            .as_f64()
            .expect("truth lon"),
    );
    let dlat = (lat - tlat).to_radians();
    let dlon = (lon - tlon).to_radians();
    let mean_lat = (lat + tlat).to_radians() / 2.0;
    let error_m = 6_371_000.0 * (dlat * dlat + (dlon * mean_lat.cos()).powi(2)).sqrt();
    assert!(
        error_m <= 1_000.0,
        "observer error {error_m:.0} m exceeds 1 km"
    );
}

const TWO_PASS_FAST_SCENARIO: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scenarios/two-pass-fast.json"
);

/// FR-SL-01: fast passes move the predicted `(v, d)` faster than a 1 km
/// coarse cell is wide, so cell centres alone could never satisfy the gate.
/// The cell-aware gate (sub-cell sampling on near misses) plus the
/// clock-spread join must still localize on the default grid — this is the
/// regression proof for EVT-07's match-stage fixes.
#[test]
fn fr_sl_01_two_pass_fast_localizes_on_the_default_grid() {
    let sim = scratch_dir("frsl01-sim");
    status_of(
        &doppler()
            .args([
                "sim",
                TWO_PASS_FAST_SCENARIO,
                "--out",
                str_path(&sim),
                "--noise-snr-db",
                "20",
                "--feed-jitter-s",
                "0.5",
            ])
            .output()
            .expect("spawn doppler sim"),
        "sim",
    );
    // `analyze_artifacts` uses the default 1 km grid — the resolution this
    // fixture previously failed on.
    let out = analyze_artifacts(&sim, "frsl01-analyze", "1764000000", true);

    let result = read_json(&out.join("result.json"));
    assert_eq!(result["verdict"].as_str(), Some("Locatable"));
    assert_eq!(result["reason_codes"].as_array().expect("reasons").len(), 0);

    // Both passes must be matched — a single-aircraft answer is a failure
    // even when the observer lands nearby.
    let callsigns: Vec<&str> = result["aircraft"]
        .as_array()
        .expect("aircraft")
        .iter()
        .filter_map(|aircraft| aircraft["callsign"].as_str())
        .collect();
    assert!(
        callsigns.contains(&"P1") && callsigns.contains(&"P2"),
        "expected both passes matched, got {callsigns:?}"
    );

    // The localized observer must be within 1 km of the simulated truth.
    let truth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sim.join("truth.json")).expect("truth"))
            .expect("truth parses");
    let research = &result["location"]["research"]["observer"];
    let (lat, lon) = (
        research["lat_deg"].as_f64().expect("lat"),
        research["lon_deg"].as_f64().expect("lon"),
    );
    let (tlat, tlon) = (
        truth["observer"]["position"]["lat_deg"]
            .as_f64()
            .expect("truth lat"),
        truth["observer"]["position"]["lon_deg"]
            .as_f64()
            .expect("truth lon"),
    );
    let dlat = (lat - tlat).to_radians();
    let dlon = (lon - tlon).to_radians();
    let mean_lat = (lat + tlat).to_radians() / 2.0;
    let error_m = 6_371_000.0 * (dlat * dlat + (dlon * mean_lat.cos()).powi(2)).sqrt();
    assert!(
        error_m <= 1_000.0,
        "observer error {error_m:.0} m exceeds 1 km"
    );
}

#[test]
fn cli_eval_reports_single_run_evidence() {
    let sim = sim_artifacts("eval");
    let analyze = analyze_artifacts(&sim, "eval-analyze", "1764000000", false);
    let out = scratch_dir("eval-report");
    let report = out.join("eval.json");
    status_of(
        &doppler()
            .args([
                "eval",
                str_path(&sim.join("truth.json")),
                str_path(&analyze.join("result.json")),
                "--out",
                str_path(&report),
            ])
            .output()
            .expect("spawn doppler eval"),
        "eval",
    );
    let json = read_json(&report);
    assert_eq!(
        json["scenario"].as_str().expect("scenario"),
        "example-single-pass"
    );
    assert!(json.get("verdict_correct").is_some(), "no verdict check");
    assert!(json.get("position_error_m").is_some(), "no error field");

    // `--suite` aggregates run directories (truth.json + result.json pairs)
    // into the G1/G2 tables.
    let suite = scratch_dir("eval-suite");
    let entry = suite.join("run-0");
    std::fs::create_dir_all(&entry).expect("suite entry");
    std::fs::copy(sim.join("truth.json"), entry.join("truth.json")).expect("copy truth");
    std::fs::copy(analyze.join("result.json"), entry.join("result.json")).expect("copy result");
    let suite_report = out.join("suite-eval.json");
    status_of(
        &doppler()
            .args([
                "eval",
                "--suite",
                str_path(&suite),
                "--out",
                str_path(&suite_report),
            ])
            .output()
            .expect("spawn doppler eval --suite"),
        "eval --suite",
    );
    let json = read_json(&suite_report);
    assert_eq!(json["runs"].as_i64().expect("runs"), 1);
    assert_eq!(
        json["reports"]
            .as_array()
            .expect("reports")
            .first()
            .and_then(|report| report["scenario"].as_str()),
        Some("example-single-pass")
    );
    assert!(json["verdicts"].is_object(), "no verdict histogram");
    assert!(json.get("coverage_total").is_some(), "no G1 coverage");
    assert!(json.get("error_median_m").is_some(), "no error stats");
}

#[test]
fn fr_da_01_ingest_fills_the_local_track_store() {
    let archive = scratch_dir("ingest-archive");
    std::fs::create_dir_all(&archive).expect("archive dir");
    // An adsb.lol `trace_full` member: two samples inside the window/region.
    let member = r#"{"icao":"a1b2c3","r":"TEST","t":"PC12","timestamp":1788825600,"trace":[[70030.0,40.5,-73.9,5000,200,90,0,0,null,"adsb_icao",5100,0,null,null],[70040.0,40.5,-73.8,5000,200,90,0,0,null,"adsb_icao",5100,0,null,null]]}"#;
    std::fs::write(archive.join("trace_full_a1b2c3.json"), member).expect("write member");

    let store = scratch_dir("ingest-store");
    status_of(
        &doppler()
            .args([
                "ingest",
                "--archive",
                str_path(&archive),
                "--store",
                str_path(&store),
                "--bbox",
                "40,-74,41,-73",
                "--from",
                "1788895600",
                "--to",
                "1788896000",
                "--offline",
            ])
            .output()
            .expect("spawn doppler ingest"),
        "ingest",
    );
    let runs = read_json(&store.join("ingest-runs.json"));
    assert_eq!(runs["tracks"].as_i64().expect("tracks"), 1);
    let run_list = runs["runs"].as_array().expect("runs");
    assert!(
        run_list
            .first()
            .and_then(|run| run["file_sha256"].as_str())
            .is_some_and(|hash| hash.len() == 64),
        "no ingest run recorded"
    );
    assert!(has_parquet(&store), "no parquet file written");
}
