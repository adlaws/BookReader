# Add Cloned Voice Export Timing Summary

**Plan:** [Qwen3-TTS Cloned Voice Export Performance Plan](../.plans/qwen-clone-export-performance.md), Phase 1

## Story

As a BookReader developer, I want a per-export timing breakdown for cloned-voice exports so that I can see where
export time goes and measure each speed optimisation on the target GPU.

## Description

Cloned-voice exports run at about 1.5x realtime with roughly 55% GPU utilisation. There is no record of how
export time splits between synthesis, post-processing, encoding and the writer waiting on synthesis, so
optimisations cannot be measured. Add an INFO-level summary logged when a cloned-voice export finishes.

**Technical Context**

* `src-tauri/src/exporter.rs` - `run_export_worker_inner` export loop and cloned synthesis thread
* `src-tauri/src/tts/qwen_engine.rs` - per-chunk generate/copy timing (DEBUG)

## Acceptance Criteria

* [x] A completed cloned-voice export logs one INFO line with worker count, sentences, wall seconds, audio seconds,
  realtime factor, summed synthesis seconds, post-processing seconds, encoder seconds and writer wait seconds
* [x] Timing collection adds no extra host/device syncs and negligible overhead
* [x] Non-cloned exports are unchanged
* [x] Unit tests added/updated (if relevant): none needed; the summary is arithmetic over timers, verified by a real-model export log
* [x] Project builds successfully
* [x] All unit tests pass

## Design

### Approach

Add a small `CloneExportTimings` accumulator in `exporter.rs`. The synthesis thread measures each
`engine.synthesize` call with `Instant` and sends the duration with its result. The writer loop times the
`recv` wait, trim/pause-boost/WSOLA, and `sink` writes, then logs a summary on completion.

### Key Changes

* **`src-tauri/src/exporter.rs`** - add `CloneExportTimings` with `log_summary`; carry `synth_secs` in the
  worker message; time wait, post-processing and encoding in the writer loop for cloned exports.

### Data & Interfaces

* Internal only. No IPC or settings changes.

### Edge Cases & Risks

* Cancelled or failed exports do not log the summary (only completed ones are meaningful for throughput).
* Realtime factor guards against zero elapsed time.

### Testing

* Existing unit tests; real-model CPU export run in Phase 3 shows the summary line. A unit test of the summary
  arithmetic would only restate the implementation (review suggestion accepted).

### Documentation

* None in this phase; Phase 4 documents how to read the summary.

## Implementation Notes

* Added `CloneExportTimings` and `log_summary` in `src-tauri/src/exporter.rs`.
* The synthesis thread times `pipeline.process` plus `engine.synthesize` and sends `synth_secs` with each result.
* The writer times `recv` (writer wait), trim/pause boost/WSOLA (post-processing) and sink writes including
  silence (encode). The summary logs only for completed cloned exports.
* Timers are host `Instant`s only; no tensor reads or device syncs were added.

## Estimate

**Estimate:** **2** - one file, additive timing around existing calls.

## Verification Notes

* `cargo build --lib`: no warnings. `cargo test --lib`: 91 passed.
* The exporter needs a Tauri `AppHandle`, so the log line itself cannot be exercised headless here; it is a
  single `tracing::info!` on the completion path, reviewed by inspection. Phase 3 timing evidence comes from the
  real-model harness.

## Technical Release Notes

* Cloned-voice exports log `Cloned voice export timing summary` at INFO with worker count, realtime factor and
  synthesis, writer wait, post-processing and encode seconds.

## Customer Release Notes

* No visible change. Adds diagnostics used to speed up cloned-voice exports.
