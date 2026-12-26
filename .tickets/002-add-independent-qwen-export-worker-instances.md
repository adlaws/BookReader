# Add Independent Qwen Export Worker Instances

**Plan:** [Qwen3-TTS Cloned Voice Export Performance Plan](../.plans/qwen-clone-export-performance.md), Phase 2

**Depends on:** [001-add-cloned-voice-export-timing-summary](001-add-cloned-voice-export-timing-summary.md)

## Story

As a BookReader user exporting an audiobook with a cloned voice, I want the app to run several Qwen3-TTS model
instances on my GPU at once when VRAM allows so that the GPU stays busy and exports finish sooner.

## Description

Batch-1 Qwen3-TTS decoding is host-bound and leaves the GPU about 45% idle. `qwen_tts` has no correct batched
voice-clone API, but independent model instances on separate CUDA streams can overlap. The engine needs a way to
create private export-only instances and decide how many are safe to run.

**Technical Context**

* `src-tauri/src/tts/qwen_engine.rs` - `QwenCloneEngine`, `LoadedQwen`, `load_unlocked`, `synthesize`
* candle 0.9.2 `Device::new_cuda_with_stream`; cudarc 0.19.10 `driver::result::mem_get_info`

## Acceptance Criteria

* [x] `QwenCloneEngine::spawn_export_worker` returns a `QwenExportWorker` owning a private model on its own device
  (a new non-blocking stream on CUDA), with its own prompt cache
* [x] Primary and export workers share one synthesis implementation; primary behaviour is unchanged
* [x] A pure worker-count planner defaults to 1 worker on CPU and Metal, up to 3 on CUDA, limited by free VRAM
  minus a reserve, limited for short exports, and honours `BOOKREADER_QWEN_EXPORT_WORKERS` (1 to 4) without
  bypassing the VRAM gate
* [x] When free VRAM cannot be read on CUDA, the planner returns 1
* [x] Android and non-`voice-cloning` builds compile with equivalent stubs
* [x] Unit tests added for the planner
* [x] An export worker synthesises the same audio as the primary for the same text when the global `qwen_tts`
  RNG is reseeded identically and calls run sequentially (real 0.6B model, CPU, ignored test)
* [x] Project builds successfully
* [x] All unit tests pass

## Design

### Approach

Split `QwenCloneEngine::synthesize` into reusable helpers that operate on a `LoadedQwen`: prompt resolution and
chunk generation. Add `QwenExportWorker` wrapping a privately loaded `LoadedQwen`, created on a device matching
the primary's kind. Add a pure planner plus an engine method that gathers its inputs (device kind, free VRAM,
on-disk weight sizes, env override).

### Key Changes

* **`src-tauri/src/tts/qwen_engine.rs`**
  * `LoadedQwen::resolve_prompt(&mut self, paths, voice_id, meta)` and `LoadedQwen::synthesize_text(&self, ...)`
    extracted from `synthesize`.
  * `load_on_device(paths, variant, device, dtype, label)` used by `load_unlocked` and workers.
  * `pub struct QwenExportWorker` with `synthesize(&mut self, paths, language, text, voice_id, meta)`.
  * `QwenCloneEngine::spawn_export_worker(paths, variant)` and
    `QwenCloneEngine::plan_export_workers(paths, variant, speakable_sentences) -> usize`.
  * `pub(crate) fn plan_export_worker_count(accel, free_vram, per_instance_bytes, override, speakable)`.
  * Stubs for the non-cloning build.

### Data & Interfaces

* `ExportAccel { Cpu, Cuda, Metal }` internal enum.
* Env var `BOOKREADER_QWEN_EXPORT_WORKERS`.
* Constants: default CUDA cap 3, hard cap 4, VRAM reserve 1.5 GiB, per-instance working headroom 1 GiB,
  4 speakable sentences per worker minimum.

### Edge Cases & Risks

* The CUDA-only VRAM query cannot be compiled here (no toolkit); keep it to a few lines verified against
  candle/cudarc sources.
* Primary on CPU fallback after a GPU load failure reports `Cpu`, so no extra GPU instances are attempted.
* Prompt tensors are per-device; each worker loads its own prompt from disk.
* `qwen_tts` samples from a process-global `Mutex`-guarded MT19937 RNG. Concurrent workers share it safely; the
  lock is held per draw only. Sampled output is not reproducible across concurrent runs, as before.

### Testing

* Planner unit tests: CPU/Metal default, override, VRAM gate, missing VRAM info, short exports, caps.
* Ignored real-model test (`BOOKREADER_QWEN_TEST_MODEL_DIR`, `BOOKREADER_QWEN_TEST_REF_WAV`) comparing primary
  vs worker output with greedy sampling and timing both.

### Documentation

* Doc comments; README in Phase 4.

## Implementation Notes

* `LoadedQwen` gained `load_on_device`, `resolve_prompt` and `synthesize_text`; `QwenCloneEngine::synthesize`
  and `load_unlocked` now delegate to them, so the shared engine and export workers run identical code.
* `QwenExportWorker` owns a private `LoadedQwen`. `spawn_export_worker` creates a device on the shared
  engine's backend (`QwenAccel`, recorded in `mark_loaded`) without taking the engine lock.
* CUDA workers use `Device::new_cuda_with_stream(0)` (a non-blocking stream on the primary context). cudarc
  switches that context wrapper into multi-stream mode, which records an event on every kernel argument;
  the worker disables event tracking before loading weights because its tensors never leave its own stream.
  This keeps per-launch overhead equal to the primary instance in a launch-bound workload.
* `plan_export_workers` loads the variant, reads free VRAM with `cuMemGetInfo` (CUDA only), sizes an instance
  as its weight files plus 1 GiB, keeps 1.5 GiB in reserve, and applies `BOOKREADER_QWEN_EXPORT_WORKERS`.
  The decision is logged at INFO.
* Stubs: `plan_export_workers` / `spawn_export_worker` return errors, and `QwenExportWorker` is uninhabited.
* `test_support::real_model_paths` builds throwaway `AppPaths` around a real model, for ignored tests.

## Estimate

**Estimate:** **5** - refactor of the engine synthesis path plus a new worker type, planner and tests.

## Verification Notes

* `cargo build --lib`: OK. `cargo check --lib --no-default-features` (stub build): OK.
* `cargo check --lib --features qwen-cuda` type-checks the CUDA-only code against candle 0.9.2 / cudarc
  0.19.10, using a shim `nvcc` (no toolkit in the container), with `CUDARC_CUDA_VERSION=13000` and
  `CUDA_COMPUTE_CAP=120`.
* `cargo test --lib`: 93 passed, 1 ignored (new: planner and override parsing tests).
* Real model: `export_worker_matches_shared_engine_output` (0.6B, CPU, release, seeded RNG) passed in 38 s;
  the worker output matched the primary within 1e-4 per sample and had the same length.
* Clippy: no findings in changed files. Dead-code warnings remain until Phase 3 wires the API into the export.
* Gap: CUDA runtime behaviour (separate streams, VRAM query) cannot be run without a GPU.
* **Addendum (2026-12-26, after GPU passthrough):** `export_worker_matches_shared_engine_output` passed on CUDA
  (RTX PRO 2000, 0.6B, X-Vector and ICL), so the separate stream and disabled event tracking produce identical
  audio. Benchmarks showed extra in-process CUDA workers are slower (driver lock contention), so per the plan's
  user-approved amendment the planner's default is now 1 worker on every backend and more are opt-in through
  `BOOKREADER_QWEN_EXPORT_WORKERS`. The planner test was updated accordingly.

## Technical Release Notes

* Added `QwenCloneEngine::plan_export_workers` and `spawn_export_worker` for independent Qwen3-TTS export
  instances (CUDA: own non-blocking stream, no cross-stream event tracking).
* New environment override `BOOKREADER_QWEN_EXPORT_WORKERS` (1-4), still gated by free VRAM.

## Customer Release Notes

No user-visible change yet; this prepares faster cloned-voice exports.
