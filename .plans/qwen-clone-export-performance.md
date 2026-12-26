# Qwen3-TTS Cloned Voice Export Performance Plan

## Goal

Make audiobook export with a cloned (Qwen3-TTS) voice as fast as possible on a CUDA GPU, with performance as the
number one priority, without overloading the machine in ways that would cause slowdowns (VRAM exhaustion, CPU
oversubscription, unbounded buffering).

Baseline reported by the user on Windows with an RTX 5070 Ti (16 GB): roughly 1.5x realtime with about 55% GPU
utilisation. The low utilisation indicates the GPU is waiting on the host: batch-1 autoregressive decoding in
candle performs many small kernel launches and a host sync per sampled token (the talker plus 15 code-predictor
sampling steps per 12 Hz frame), and the exporter post-processes sentences serially between generations.

## Findings That Shape the Design

* `qwen_tts` 0.1.1 has no batched voice-clone API. Its internal `generate_batch` does not mask left padding or
  offset positions during incremental decoding, so using it would degrade audio. True batching is out of scope.
* `candle_core::Device::new_cuda_with_stream(0)` creates a device on the shared primary context with its own
  non-blocking stream, so independent model instances can overlap on the GPU instead of serialising on the
  legacy default stream.
* Voice-clone prompts are already cached per loaded model, release builds already use `opt-level = 3`,
  `lto = "fat"` and `codegen-units = 1`, and the app logs at INFO so the crate's debug-only host syncs are off.
* The worktree already contains an uncommitted single-thread synthesis/post-processing pipeline and per-chunk
  debug timing. This plan builds on and supersedes it.

## Non-Goals

* Forking or patching `qwen_tts`/candle (GPU-side sampling, CUDA graphs, flash attention). Flash attention needs
  the CUDA toolkit at build time and may not support sm_120 yet.
* Changing the default model variant (0.6B vs 1.7B is a user quality choice), or merging sentences (alters pauses).
* Changing playback (non-export) synthesis behaviour or the Phonon/Pocket export paths.

## Constraints

* The development container has no GPU or CUDA toolkit. CUDA-only code must be minimal and checked against the
  candle 0.9.2 / cudarc 0.19.10 sources. GPU throughput gains must be measured by the user on Windows.
* Correctness and ordering are validated on Linux CPU with the real 0.6B model.

## Amendments

* **2026-12-26, CUDA default worker count (user approved):** the dev container gained GPU passthrough (RTX PRO
  2000 Blackwell laptop, 8 GB, CUDA 13.0). Measurements with the user's ICL voice on 0.6B over 160 sentences:
  1 worker 1.45x realtime, 2 workers 1.35x. One worker pins a host thread at about 100% CPU; with 2 workers, 45%
  of sampled worker time is blocked on the CUDA driver's per-context lock (`cuLaunchKernel`,
  `cuModuleGetFunction`). Extra in-process instances therefore contend instead of overlapping. Every backend now
  defaults to 1 worker; `BOOKREADER_QWEN_EXPORT_WORKERS` still opts in to more (VRAM gated). This supersedes the
  Phase 2 "CUDA only by default, cap of 3" deliverable. 1.7B with 1 worker on this GPU: 1.26x realtime.

## Phases

| Phase | Name | Depends on |
| --- | --- | --- |
| ✅ 1 | Export timing instrumentation ([001](../.tickets/001-add-cloned-voice-export-timing-summary.md)) | - |
| ✅ 2 | Independent Qwen worker instances in the engine ([002](../.tickets/002-add-independent-qwen-export-worker-instances.md)) | 1 |
| ✅ 3 | Parallel ordered export pipeline ([003](../.tickets/003-parallel-ordered-cloned-voice-export-pipeline.md)) | 2 |
| ✅ 4 | Optimisation review loop, docs and final verification ([004](../.tickets/004-cloned-voice-export-optimisation-review-and-docs.md)) | 3 |

### ✅ Phase 1: Export timing instrumentation

**Ticket:** [001-add-cloned-voice-export-timing-summary](../.tickets/001-add-cloned-voice-export-timing-summary.md)

Deliverables:

* Per-export INFO summary for cloned-voice exports: worker count, wall time, audio seconds, realtime factor,
  summed synthesis time, post-processing (trim, pause boost, WSOLA) time, encoder write time and time the writer
  spent waiting for synthesis.
* Per-chunk Qwen timing (generate vs device-to-host copy) kept at DEBUG.

Exit gate: summary is emitted on completion; unit tests pass.

### ✅ Phase 2: Independent Qwen worker instances in the engine

**Ticket:** [002-add-independent-qwen-export-worker-instances](../.tickets/002-add-independent-qwen-export-worker-instances.md)

Deliverables:

* A `QwenExportWorker` type in `src-tauri/src/tts/qwen_engine.rs` owning a private loaded model on its own CUDA
  stream (`Device::new_cuda_with_stream`), with its own prompt cache, sharing one synthesis implementation with
  `QwenCloneEngine::synthesize`.
* A pure, unit-tested worker-count planner: CUDA only by default, cap of 3 total workers, gated by free VRAM
  (per-instance estimate from on-disk weight sizes plus working headroom, keeping a reserve free), optional
  `BOOKREADER_QWEN_EXPORT_WORKERS` override (1 to 4) that is still VRAM-gated, and no extra workers for short
  exports. CPU and Metal default to 1 worker to avoid oversubscription.

Exit gate: CPU build and unit tests pass; extra worker loads and synthesises identically to the primary on CPU.

### ✅ Phase 3: Parallel ordered export pipeline

**Ticket:** [003-parallel-ordered-cloned-voice-export-pipeline](../.tickets/003-parallel-ordered-cloned-voice-export-pipeline.md)

Deliverables:

* Replace the single synthesis thread in `src-tauri/src/exporter.rs` with N synthesis workers (worker 0 uses the
  shared engine; workers 1..N load private instances in their own threads so loading never delays the first
  sentence) feeding the writer in strict sentence order.
* Bounded lookahead window so buffered PCM cannot grow without bound.
* Cancellation, error propagation in sentence order, and prompt worker shutdown when the writer exits.
* An extra worker that fails to load or synthesise falls back to the shared engine for that sentence and retires.

Exit gate: unit tests for the ordered dispatcher pass; real-model CPU run produces complete, in-order output with
more than one worker.

### ✅ Phase 4: Optimisation review loop, docs and final verification

**Ticket:** [004](../.tickets/004-cloned-voice-export-optimisation-review-and-docs.md)

Deliverables:

* `/code-optimisation` review of the changed hot path, repeated via `/ralph-loop` until diminishing returns.
* README documentation of the worker behaviour, override variable and how to read the timing summary.
* Full `cargo test`, clippy and real-model benchmark evidence.

Exit gate: all checks pass; documentation matches behaviour.

## Completion Summary

All phases are complete. Benchmarked against HEAD on an RTX PRO 2000 (8 GB) with a 48-sentence ICL export at
one worker: 1.7B 1.268x vs 1.255x realtime, 0.6B 1.435x vs 1.455x. These are within noise, so there is no
measurable speed change at the default. The change adds timing instrumentation, an opt-in multi-worker path
and an ordered bounded pipeline. Extra in-process workers are slower on CUDA because synthesis is launch-bound
and the driver serialises launches per context. A real speed-up needs changes inside candle/qwen_tts (cached
kernel handles, GPU-side sampling, CUDA graphs), which this plan excluded.


### Follow-up: library patches

**Ticket:** [005](../.tickets/005-patch-qwen-tts-and-candle-for-faster-synthesis.md)

Patched copies of `qwen_tts` and `candle-core` in `src-tauri/patches/` cut per-token overhead in sampling,
RoPE, the KV cache and kernel lookup. At one worker, realtime factor improved from 1.253x to 1.386x on 1.7B
(+10.6%) and from 1.421x to 1.617x on 0.6B (+13.8%).
