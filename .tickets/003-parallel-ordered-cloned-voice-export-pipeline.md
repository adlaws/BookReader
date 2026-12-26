# Parallel Ordered Cloned Voice Export Pipeline

**Plan:** [Qwen3-TTS Cloned Voice Export Performance Plan](../.plans/qwen-clone-export-performance.md), Phase 3

**Depends on:** [002-add-independent-qwen-export-worker-instances](002-add-independent-qwen-export-worker-instances.md)

_Retrospective ticket: documents work already present in the uncommitted worktree._

## Story

As a BookReader user exporting an audiobook with a cloned voice, I want synthesis and per-sentence audio
post-processing to run ahead of the file encoder, optionally on several Qwen3-TTS instances, so that exports
finish sooner without unbounded memory use.

## Description

The cloned-voice export previously ran synthesis on one background thread and did trimming, clause pause boost
and WSOLA stretching on the writer thread. This change moves all per-sentence work into a pool of synthesis
workers that deliver prepared sentences to the writer strictly in order, with a bounded lookahead. Worker 0 uses
the shared engine; workers 1..N use private instances from Phase 2.

**Technical Context**

* `src-tauri/src/ordered_pool.rs` (new), `src-tauri/src/lib.rs`
* `src-tauri/src/exporter.rs` - `prepare_sentence`, `ClonedExportJob`, `run_export_worker_inner`
* `src-tauri/src/tts/qwen_engine.rs` - `plan_export_workers`, `spawn_export_worker`, `test_support`

## Acceptance Criteria

* [x] A generic ordered pool hands out item indices in ascending order, never more than a fixed window ahead of
  the consumer, and yields results strictly in index order
* [x] A panic in a worker becomes an error for that item; dropping the consumer stops workers at their next claim;
  the consumer gets `None` if every worker exits early
* [x] Cloned-voice exports run text pipeline, synthesis, trim, pause boost and WSOLA in the pool workers; the
  writer only encodes and writes pauses
* [x] Worker 0 synthesises on the shared engine; extra workers load private instances in their own threads, so
  loading never delays the first sentence
* [x] An extra worker that fails to load retires; one that fails to synthesise retries that sentence on the shared
  engine, then retires
* [x] The worker count comes from `plan_export_workers`; the lookahead is 4 sentences per worker
* [x] Cancellation reports "cancelled"; synthesis errors are reported at the failing sentence, in order
* [x] The timing summary reports the worker count used
* [x] Non-cloned exports keep their existing serial path
* [x] Unit tests added for the ordered pool
* [x] Real-model run produces complete, in-order output with more than one worker
* [x] Project builds successfully
* [x] All unit tests pass

## Design

### Approach

Implemented approach: a small Mutex and Condvar claim counter (`next_claim`, `consumed`, `stopped`) bounds
lookahead, an mpsc channel carries `(index, result)` pairs, and a `BTreeMap` reorder buffer in the consumer
restores order. The exporter wraps everything a worker needs in an `Arc<ClonedExportJob>` independent of the Tauri
`AppHandle`, so the pipeline can be driven from tests.

### Key Changes

* **`src-tauri/src/ordered_pool.rs`**: `OrderedPool<R>` (consumer, `next`, `Drop` stops workers) and
  `PoolWorker<R>` (`claim`, `complete` with `catch_unwind`).
* **`src-tauri/src/lib.rs`**: registers the module.
* **`src-tauri/src/exporter.rs`**:
  * `PreparedSentence` and `prepare_sentence`, shared by the pool and the non-cloned serial path.
  * `ClonedExportJob` with `run_shared_worker`, `run_extra_worker` and `start(workers)`.
  * `run_export_worker_inner` plans workers, starts the pool for cloned voices and reads results in order.
  * `CLONED_EXPORT_LOOKAHEAD_PER_WORKER = 4`.
* **`src-tauri/src/tts/qwen_engine.rs`** (test support only): `test_variant()` and `test_voice_meta()` let the
  ignored real-model tests use 0.6B or 1.7B (`BOOKREADER_QWEN_TEST_VARIANT`) and ICL cloning
  (`BOOKREADER_QWEN_TEST_REF_TEXT`).

### Data & Interfaces

* No public or IPC interface changes. Export progress events and output files are unchanged.
* Peak buffered PCM is bounded by `workers * 4` prepared sentences.

### Edge Cases & Risks

* Skipped sentences (section breaks, ignorable text) produce empty speech but still occupy their slot, so pause
  handling is unchanged.
* Cancellation: workers stop claiming; the writer finishes the in-flight sentence wait and reports "cancelled".
* Extra CUDA instances contend on the driver lock (see the plan's amendment); the planner now defaults to one
  worker, so the multi-worker path is opt-in.
* `plan_export_workers` receives the total sentence count, including non-speakable entries; this only affects the
  short-export limit.

### Testing

* `ordered_pool` unit tests: out-of-order completion across 3 workers within the window; panic to error plus
  drop stopping workers; early exit returning `None`.
* Ignored real-model test `parallel_cloned_export_delivers_every_sentence_in_order` (worker count, variant, ICL
  text and repeat count set by environment variables).

### Documentation

* Inline docs on the new types. User-facing README documentation of worker behaviour is Phase 4 scope.

## Implementation Notes

* Implemented as designed. The earlier uncommitted single synthesis thread in `exporter.rs` was replaced by the
  pool; the writer loop now only encodes, writes pauses and updates progress.
* `run_extra_worker` logs load time and device at INFO and failures at WARN.
* Deviation from the plan's original intent: after GPU measurement the default worker count became 1 on every
  backend (plan amendment, user approved), so on default settings the pool runs one worker that overlaps
  post-processing with the writer's encoding. More workers remain available through
  `BOOKREADER_QWEN_EXPORT_WORKERS`.
* Test support for the 1.7B model and ICL voices was added during GPU validation.

## Estimate

**Estimate:** **5** - new concurrency primitive with tests, exporter restructuring and real-model validation.

## Verification Notes

* `cargo test --lib` (CPU, default features, parallel test runner): 96 passed, 2 ignored.
* `cargo test --release --features qwen-cuda --lib` (CUDA 13.0, `CUDA_COMPUTE_CAP=120`): 96 passed, 2 ignored.
* Clippy (CPU and `qwen-cuda`, `--lib --tests`): no findings in changed files; existing warnings are in untouched
  files.
* Real model, CPU (previous session, 0.6B, X-Vector, 8 sentences): 1 worker 78.71 s, 2 workers 48.10 s; every
  sentence delivered in order.
* Real model, CUDA (RTX PRO 2000 Blackwell laptop, 8 GB), all runs delivered every sentence in order:
  * 0.6B, X-Vector, 48 sentences: realtime factor 2.24 / 1.94 / 1.83 / 1.86 for 1 / 2 / 3 / 4 workers.
  * 0.6B, ICL with the user's voice, 160 sentences: 1.446 (1 worker) and 1.346 (2 workers).
  * 1.7B, ICL, 48 sentences, 1 worker: 1.263, 94% GPU utilisation, 5.7 GB peak VRAM.
* `export_worker_matches_shared_engine_output` passed on CUDA for 0.6B (X-Vector and ICL). It cannot run for 1.7B
  on an 8 GB GPU because two 1.7B instances do not fit (expected OOM; the planner's VRAM gate prevents this in the
  app).
* Not verified: throughput on the user's RTX 5070 Ti under Windows, and a before/after comparison against the
  previous single synthesis thread.
* Review: PASS (retrospective). Final gate: **YES**, all criteria supported; no Critical or Major findings.

## Technical Release Notes

* New `ordered_pool` module: bounded-lookahead, in-order parallel work pool with panic isolation.
* Cloned-voice export post-processing (trim, pause boost, WSOLA) now runs on synthesis workers, overlapping the
  encoder. Optional extra Qwen3-TTS instances (`BOOKREADER_QWEN_EXPORT_WORKERS`) fall back to the shared engine on
  failure.

## Customer Release Notes

Audiobook export with a cloned voice now prepares upcoming sentences while earlier ones are being written to the
file, with a fixed limit on how far ahead it works so memory use stays bounded.
