//! Result payload and manifest export (PIP-03, FR-OUT-04, SDD 10.4).
//!
//! The serialized shape is fixed here: the public variant physically cannot
//! carry exact coordinates — there is no field for them — while the research
//! variant adds observer position, the measured confidence-region cells and
//! the implied recording start (D-1, ADR 0001). The formal covariance is a
//! diagnostic only; the contour cells are the single uncertainty statement.

use core_types::LatLon;
use serde::{Deserialize, Serialize};

use search::{ReasonCode, Verdict};

use crate::run::{AnalyzeOutcome, FittedEvent};

/// Which geometry a result is allowed to disclose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// Public output: a coarse region cell, radius and masses only (D-1).
    Public,
    /// Research output: exact observer, region cells and recording start.
    Research,
}

/// Quality evidence for one detected event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEvidence {
    /// Fitted event identity.
    pub event_id: core_types::EventId,
    /// Combined quality score in `[0, 1]`.
    pub quality_score: f64,
    /// Whether the event survived the quality gate.
    pub retained: bool,
    /// Harmonics that contributed to the fit.
    pub harmonic_count: usize,
    /// Mean whitened curve SNR in decibels.
    pub curve_snr_db: f64,
    /// One-line explanation of the gate outcome.
    pub explanation: String,
}

/// Evidence for one matched aircraft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AircraftEvidence {
    /// ICAO 24-bit address.
    pub icao24: String,
    /// Callsign when the source provided one.
    pub callsign: Option<String>,
    /// ICAO type code when known.
    pub type_code: Option<String>,
    /// Archive the track came from.
    pub source: String,
}

/// A ranked alternative cluster with its margin over the best rival.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeEvidence {
    /// 0-based rank by descending mass.
    pub rank: usize,
    /// Normalized posterior mass in `[0, 1]`.
    pub posterior_mass: f64,
    /// Log-mass margin over the best other cluster, in nats.
    pub margin_nats: f64,
}

/// The public region cell (D-1): a square of at least `size_m` on a side,
/// centred on the best estimate. No exact coordinate appears anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PublicCell {
    /// Cell centre latitude in degrees.
    pub lat_deg: f64,
    /// Cell centre longitude in degrees.
    pub lon_deg: f64,
    /// Cell side length in metres.
    pub size_m: f64,
}

/// What the result says about where the recording was made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Location {
    /// No locatable answer; `reason_codes` explains why.
    None,
    /// Public mode: a coarse cell, the region radius and the winning mass.
    Public {
        /// Coarse output cell.
        cell: PublicCell,
        /// Farthest extent of the confidence region from the observer, metres.
        /// `None` when no region could be measured.
        region_radius_m: Option<f64>,
        /// Posterior mass of the winning cluster.
        posterior_mass: f64,
    },
    /// Research mode: exact observer, measured region cells, implied start.
    Research {
        /// Refined observer position; the region cells are offsets from it.
        observer: LatLon,
        /// Grid nodes inside the `2Δ ≤ κ·χ²₂(0.95)` region, as
        /// `(east_m, north_m)` offsets from `observer` on a `region_step_m`
        /// square lattice.
        region_cells: Vec<[f64; 2]>,
        /// Region grid spacing in metres.
        region_step_m: f64,
        /// Farthest inside-node distance plus half a cell diagonal, metres.
        region_radius_m: f64,
        /// Area-equivalent radius `sqrt(area/π)`, metres — the extent the
        /// verdict gates on.
        region_area_radius_m: f64,
        /// True when the region touched the search window edge: the reported
        /// extents are lower bounds.
        region_lower_bound: bool,
        /// Implied recording start, Unix seconds.
        recording_start_unix_s: f64,
        /// Posterior mass of the winning cluster.
        posterior_mass: f64,
    },
}

/// Diagnostic-only quantities carried with the result. Nothing here is
/// authoritative for the reported region or the verdict — the contour cells
/// in [`Location`] are the single uncertainty statement (ADR 0001).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diagnostics {
    /// Formal 3×3 Gauss–Newton covariance over `(east_m, north_m,
    /// s_unix_s)` at the refined optimum. Diagnostic only; populated for
    /// research-mode results only (D-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covariance: Option<[[f64; 3]; 3]>,
}

/// The serialized result payload (SDD 10.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultPayload {
    /// SDD 6.5 verdict.
    pub verdict: Verdict,
    /// Stable reason codes behind the verdict.
    pub reason_codes: Vec<ReasonCode>,
    /// SHA-256 of the run manifest JSON.
    pub manifest_sha256: String,
    /// Per-event quality evidence.
    pub events: Vec<EventEvidence>,
    /// Matched-aircraft evidence.
    pub aircraft: Vec<AircraftEvidence>,
    /// Ranked alternatives with margins.
    pub alternatives: Vec<AlternativeEvidence>,
    /// Location disclosure for the requested mode.
    pub location: Location,
    /// Whether any stage truncated its work budget.
    pub truncated: bool,
    /// Figure links or artifact names produced by the render stage.
    pub figures: Vec<String>,
    /// Diagnostic-only quantities.
    pub diagnostics: Diagnostics,
}

impl ResultPayload {
    /// Build the payload for one finished run.
    ///
    /// `tracks` is the same slice the localize stage saw, so
    /// `matched_track_indices` resolve to aircraft evidence. `location` is
    /// supplied by the caller because public coarsening (PIP-04) and the
    /// region cells are computed outside this type; the [`OutputMode`]
    /// the caller intends is implied by the [`Location`] variant chosen.
    #[must_use]
    pub fn build(
        outcome: &AnalyzeOutcome,
        tracks: &[adsb::FlightTrack],
        manifest_sha256: &str,
        location: Location,
        figures: Vec<String>,
    ) -> Self {
        let (verdict, reason_codes, alternatives, truncated, matched) = match &outcome.localize {
            Some(localize) => (
                localize.decision.verdict,
                localize.decision.reason_codes.clone(),
                localize
                    .ranked
                    .iter()
                    .map(|alt| AlternativeEvidence {
                        rank: alt.rank,
                        posterior_mass: alt.cluster.posterior_mass,
                        margin_nats: alt.margin_nats,
                    })
                    .collect(),
                localize.truncated || outcome.truncated,
                localize.matched_track_indices.clone(),
            ),
            None => (
                Verdict::NotLocatable,
                vec![ReasonCode::NoFlightMatch],
                Vec::new(),
                outcome.truncated,
                Vec::new(),
            ),
        };
        // The covariance is research-mode disclosure (D-1): public payloads
        // carry no position-uncertainty shape at all.
        let covariance = if matches!(location, Location::Research { .. }) {
            outcome
                .localize
                .as_ref()
                .and_then(|localize| localize.refined.as_ref())
                .map(|refined| refined.covariance)
        } else {
            None
        };
        Self {
            verdict,
            reason_codes,
            manifest_sha256: manifest_sha256.to_owned(),
            events: outcome.events.iter().map(event_evidence).collect(),
            aircraft: matched
                .iter()
                .filter_map(|index| tracks.get(*index))
                .map(aircraft_evidence)
                .collect(),
            alternatives,
            location,
            truncated,
            figures,
            diagnostics: Diagnostics { covariance },
        }
    }

    /// Serialize the payload to JSON.
    ///
    /// # Errors
    ///
    /// Returns a [`serde_json::Error`] if serialization fails.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

fn event_evidence(event: &FittedEvent) -> EventEvidence {
    EventEvidence {
        event_id: event.fit.event_id,
        quality_score: event.assessment.quality.score,
        retained: event.assessment.retained,
        harmonic_count: event.assessment.harmonic_count,
        curve_snr_db: event.assessment.curve_snr_db,
        explanation: event.assessment.explanation(),
    }
}

fn aircraft_evidence(track: &adsb::FlightTrack) -> AircraftEvidence {
    AircraftEvidence {
        icao24: track.icao24.clone(),
        callsign: track.callsign.clone(),
        type_code: track.type_code.clone(),
        source: track.source.as_str().to_owned(),
    }
}
