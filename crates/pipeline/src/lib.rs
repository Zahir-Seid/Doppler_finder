//! Stage orchestration, progress and run manifests.
//!
//! Requirements FR-OUT-01 to FR-OUT-04. The pipeline is synchronous; the
//! binaries hand it a [`core_types::JobCtx`] and poll cancellation at stage
//! boundaries. Stage implementations arrive with their crate-level tasks.

pub mod budget;
pub mod coarsen;
pub mod error;
pub mod figures;
pub mod manifest;
pub mod progress;
pub mod result;
pub mod run;
pub mod stages;

pub use budget::{PipelineConfig, RunMode};
pub use coarsen::public_cell;
pub use error::PipelineError;
pub use figures::render_figures;
pub use manifest::{
    AtmosphereSource, DataSource, MANIFEST_VERSION, ManifestInputs, ManifestJson, ModelVersions,
    RunManifest, StageTiming, build_manifest, parameter_hash, sha256_hex,
};
pub use progress::ProgressSink;
pub use result::{
    AircraftEvidence, AlternativeEvidence, Diagnostics, EventEvidence, Location, OutputMode,
    PublicCell, ResultPayload,
};
pub use run::{
    AnalyzeOutcome, AnalyzeSpec, FittedEvent, FrontEndSpec, LocalizeOutcome, LocalizeSpec, analyze,
};
pub use stages::Stage;
