# 0001: Contour-based confidence region replaces the κ ellipse

- **Status:** proposed
- **Date:** 2026-12-07
- **Affects:** SDD sections 6.4, 6.5, 10.4 and 13 (FR-SL-04, G2/G3);
  crates `search` (refine), `pipeline` (run), `cli` (analyze/eval/figures);
  result payload `Location` fields.

## Problem

FR-SL-04 reports the observer uncertainty as a κ-scaled ellipse derived
from the Laplace covariance at the refined optimum
(`Calibration::ellipse_covariance`, `ellipse_semi_major_95`). The 72-scenario
ensemble run showed this is not honest in practice:

- The position block of the Gauss–Newton Hessian is near rank-1 along the
  observer-locus valley, so reported ellipses are degenerate — semi-minor
  ≈ 0 m on most runs — or absurd (one run reported a 328 km semi-major).
- Every localized run's truth fell **outside** the 95 % ellipse (0/18):
  the estimator's errors are bias-dominated (wrong `(v, d)` valleys), and
  no single κ rescales a rank-deficient, biased covariance into an honest
  region.
- `eval`'s `verdict_correct` check does not gate on error magnitude, so
  "Locatable" answers kilometres off still count as correct.

The reference implementation (franken_doppler_finder `search.rs`
`refine_winner`) does not use a covariance ellipse at all: it re-scores the
full physical model on a fine grid around the winner and reports the
Δχ² ≤ 5.99 contour as the confidence region, with an honest
"radius is a lower bound" flag when the region touches the window edge.

## Proposal

Replace the reported region with a measured contour of the actual objective:

1. After `refine` returns `RefinedSolution`, evaluate
   `log_posterior = constants − ½‖residuals‖²` via the existing
   `eval_theta` on a grid of `(east, north)` offsets around the refined
   observer. The clock offset `s` is profiled out analytically per grid
   point: the `s` residuals are linear in `s`, so the profile is the
   inverse-variance weighted mean of the per-event implied starts plus the
   known-time term — no extra model evaluations.
2. The 95 % region is the set of grid points with
   `2·(log_post(best) − log_post(grid)) ≤ 5.99` (χ²₂ 95 %). Report
   `region_radius_m` = max distance from the best point to any contour
   cell plus half the cell diagonal, with a provisional floor (the
   reference uses 75 m) and a `region_lower_bound` flag when the contour
   touches the search window edge. All grid spacing, floor and expansion
   parameters carry `PROVISIONAL(G#)` tags pending G3 measurements.
3. A `WorkBudget` cap bounds grid evaluations; truncation is reported the
   same way other stages report it.
4. `RefinedSolution` keeps `covariance` for diagnostics, but
   `LocalizeOutcome`/`Location::Research` gain `region_radius_m` and
   `region_lower_bound` (the ellipse fields are removed or demoted to
   diagnostics — exact field shape is part of the sign-off below).
   `VerdictInput::ellipse_semi_major_95_m` becomes
   `region_radius_m` (+ lower-bound flag); `ReasonCode::EllipseTooLarge`
   becomes `RegionTooLarge`; `VerdictThresholds::max_semi_major_95_m`
   becomes `max_region_radius_m`.
5. Consumers: `eval` checks truth against `region_radius_m` (plus the
   lower-bound flag semantics) instead of the ellipse;
   `figures.rs` draws the contour/circle with the radius-basis string;
   `src_09`/`src_10` verdict tests and `pip_03`/`pip_05` pipeline tests are
   updated; a requirement-named test such as
   `fr_sl_04_contour_region_is_honest_on_a_degenerate_valley` is added.

## Alternatives

- **Keep the κ ellipse and fit κ on the ensemble.** Rejected by
  measurement: the covariance is rank-deficient and bias-dominated, so no
  κ produces honest regions; the experiment already ran (κ sweep over 72
  scenarios) and showed the failure mode is structural, not a scale
  factor.
- **Regularize the Hessian** (add a prior/ ridge term so the position
  block is full-rank). Produces a finite ellipse but still centred on a
  biased optimum and still unable to express the elongated valley shape —
  it would report a small honest-looking region around a wrong answer.
- **Contour without profiling `s`.** Grid over `(east, north, s)` triples
  instead of profiling `s` analytically. Rejected as ~50× more model
  evaluations for no accuracy gain; the `s` residuals are exactly linear.
- **Keep both regions.** Report ellipse and contour side by side.
  Rejected: two uncertainty statements invite consumers to pick the
  flattering one; the contour subsumes the ellipse's job.

## Impact

- **Requirements:** FR-SL-04 semantics change from "calibrated κ ellipse"
  to "Δχ² contour region"; SDD 6.4/6.5/10.4 wording needs updating in the
  same PR once accepted. FR-SL-04 traceability moves `partial` → `done`
  only after G3 calibration data exists.
- **API/result payload:** `Location::Research` field changes are a
  breaking change for `result.json` consumers (`eval`, `figures`, any
  external reader). Manifest `calibration.kappa` stays as provenance but
  stops driving the verdict.
- **Tests:** verdict unit tests (`src_10`), κ utility tests (`src_09` —
  `fit_kappa` remains a valid standalone statistical utility), pipeline
  tests (`pip_03`, `pip_05`), CLI eval/figure tests, plus the new
  requirement-named contour test.
- **Performance:** grid evaluations call `predict` per cell per assigned
  event; bounded by `WorkBudget` with truncation reporting. The 300 s
  research deadline needs a budget check on the largest supported
  scenario.
- **Licence:** if contour code is ported rather than reimplemented,
  `docs/third_party.md` needs the same MIT+rider entry used for
  `fdop_detect`/`fdop_trace`/`fdop_measure`.
- **Sequencing:** recommended after EVT-07 measurement improvements land
  (ridge-traced fits, cell-aware gate) so the contour reflects the
  improved objective; the contour does not fix bias — it reports an
  honest, possibly elongated, extent.

## Decision

Pending owner sign-off. Open questions for the owner:

1. Remove the ellipse fields from `Location::Research` entirely, or keep
   them as diagnostics alongside the contour?
2. Is `region_radius_m` + `region_lower_bound` the right public shape, or
   should the payload carry the contour polygon/cells themselves?
3. Should `fit_kappa`/`Calibration` remain in the manifest as provenance
   (recommended) or be removed once nothing consumes it?
