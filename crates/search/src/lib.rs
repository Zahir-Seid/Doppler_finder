//! Localization estimates, posterior summaries and verdicts.
//!
//! Requirements FR-SL-01 to FR-SL-05 and FR-OUT-01. The grid, join, likelihood
//! fusion and refinement stages are added with their simulator tests; this
//! crate fixes the result types and the refusal rule.

pub mod budget;
pub mod calibration;
pub mod clock;
pub mod coarse;
pub mod contour;
pub mod error;
pub mod estimate;
pub mod join;
pub mod likelihood;
pub mod posterior;
pub mod predict;
pub mod refine;
pub mod silence;
pub mod verdict;

pub use budget::WorkBudget;
pub use calibration::{Calibration, PROVISIONAL_CALIBRATION_VERSION, PROVISIONAL_KAPPA, fit_kappa};
pub use clock::{
    PROVISIONAL_ADSB_TIMING_SIGMA_S, clock_log_likelihood, clock_terms_log_likelihood,
    implied_recording_start, known_time_log_likelihood, recording_start_sigma,
};
pub use coarse::{
    CoarseEnv, CoarseOutcome, DEFAULT_GATE_SIGMA, GridSpec, Hypothesis, coarse_hypotheses,
};
pub use contour::{ContourParams, ContourRegion, contour_region};
pub use error::SearchError;
pub use estimate::LocalizationEstimate;
pub use join::{JoinCandidate, JoinConfig, JoinOutcome, PROVISIONAL_CLOCK_BIN_S, join_pairs};
pub use likelihood::{ErrorBudget, event_log_likelihood};
pub use posterior::{
    CandidateCluster, DEFAULT_TOP_K, LandPrior, MAX_ASSIGNMENTS, PROVISIONAL_CLUSTER_RADIUS_M,
    PosteriorEnv, RankedAlternative, ScoredCandidate, ScoredOutcome, UniformPrior,
    ranked_alternatives, score_candidates, top_clusters,
};
pub use predict::{NOMINAL_EAR_HEIGHT_M, Prediction, ellipsoidal_track, predict};
pub use refine::{RefineBounds, RefineEnv, RefinedSolution, best_assignment, refine};
pub use silence::{
    DetectionModel, PROVISIONAL_HALF_RANGE_M, PROVISIONAL_UNKNOWN_PROP_PRIOR, PROVISIONAL_WIDTH_M,
    SilencePass, silence_log_likelihood,
};
pub use verdict::{ReasonCode, Verdict, VerdictDecision, VerdictInput, VerdictThresholds, decide};
