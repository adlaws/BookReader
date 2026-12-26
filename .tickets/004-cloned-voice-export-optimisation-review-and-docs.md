# Cloned Voice Export Optimisation Review, Docs and Final Verification

**Plan:** [Qwen3-TTS Cloned Voice Export Performance Plan](../.plans/qwen-clone-export-performance.md), Phase 4

**Depends on:** [003-parallel-ordered-cloned-voice-export-pipeline](003-parallel-ordered-cloned-voice-export-pipeline.md)

## Story

As a BookReader user exporting with a cloned voice, I want the export path reviewed for remaining waste,
documented, and measured against the original code, so that I know what changed and how to tune it on my GPU.

## Description

Run an optimisation review over the changed export hot path, document worker behaviour and the timing summary
log line in the README, and benchmark the original (HEAD) export path against the new one on a real GPU with a
real cloned voice.

**Technical Context**

* `src-tauri/src/exporter.rs`, `src-tauri/src/ordered_pool.rs`, `src-tauri/src/tts/qwen_engine.rs`
* `README.md` - Building from Source section
* Benchmark: the ignored test `parallel_cloned_export_delivers_every_sentence_in_order`, plus an equivalent
  serial baseline test added only in a throwaway worktree of HEAD

## Acceptance Criteria

* [x] Optimisation review completed; findings are classified and actionable ones are addressed or recorded.
* [x] README explains the default of one worker, the `BOOKREADER_QWEN_EXPORT_WORKERS` override and its limits,
  why extra workers do not help on CUDA, and the fields of the timing summary log line.
* [x] CPU `cargo test --lib` passes, and clippy reports nothing in the changed files.
* [x] A/B benchmark of HEAD against the new code on a real GPU with the 1.7B and 0.6B models is recorded.

## Estimate

3

## Design

* Apply `/code-optimisation` to `exporter.rs` (`prepare_sentence`, `ClonedExportJob`, writer loop),
  `ordered_pool.rs` and the planner in `qwen_engine.rs`. Repeat via `/ralph-loop` until a pass yields no
  actionable High or Medium findings.
* README: add a "Cloned voice export performance" subsection under Building from Source.
* Benchmark: build HEAD in a detached `git worktree` with a serial baseline test that mirrors the original
  writer loop (shared engine synth, trim, clause pause boost, WSOLA). Interleave the baseline and new binaries
  with the same model, voice, text and repeat count to limit thermal bias.
* The benchmark test also reports summed `synth_secs` and `post_secs` so the share of non-synthesis work is
  visible.

## Implementation Notes

* Optimisation review (one `/ralph-loop` iteration; the second pass had nothing new):
  * High/Medium: none in BookReader code. Profiling from Phase 3 showed time is spent in candle/qwen_tts
    per-token kernel launches on one CPU thread, which the plan lists as a non-goal.
  * Low: the planner receives `sentences.len()`, including non-speakable entries. This only affects the
    short-export cap when an override is set; recorded, not changed.
  * Informational: post-processing at speed 1.0 totals under 10 ms for 48 sentences, so overlapping it with
    synthesis gives no measurable gain at default speed.
* README: new subsection "Cloned voice export performance".
* `exporter.rs` test: the benchmark output now includes `synth_secs` and `post_secs`.

## Verification Notes

* `cargo test --lib` (CPU): 96 passed, 2 ignored. CUDA release build of the same tests passed earlier in
  Phase 3.
* `cargo clippy --lib --tests`: no warnings in `exporter.rs`, `ordered_pool.rs`, `qwen_engine.rs` or `lib.rs`.
* A/B benchmark, RTX PRO 2000 Blackwell laptop (8 GB), Toby ICL voice, 48 sentences (42 spoken), 1 worker,
  realtime factor (higher is faster):
  * 1.7B: HEAD 1.256 / 1.283 / 1.266 (mean 1.268); new 1.259 / 1.259 / 1.248 (mean 1.255).
  * 0.6B: HEAD 1.445 / 1.425 (mean 1.435); new 1.468 / 1.441 (mean 1.455).
  * 0.6B with `BOOKREADER_QWEN_EXPORT_WORKERS=2`: 1.346.
  * Differences at 1 worker are within run-to-run noise (about +/-1.5%).
* Not verified: the user's RTX 5070 Ti under Windows.

## Technical Release Notes

* Documented export worker behaviour and the timing summary log line in the README.
* The real-model export benchmark test now reports summed synthesis and post-processing time.

## Customer Release Notes

* The README now explains how cloned voice export uses the GPU and how to experiment with more export workers.
