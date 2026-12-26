# Patch qwen_tts and candle-core for Faster Cloned Voice Synthesis

**Plan:** [Qwen3-TTS Cloned Voice Export Performance Plan](../.plans/qwen-clone-export-performance.md), follow-up

**Depends on:** [004-cloned-voice-export-optimisation-review-and-docs](004-cloned-voice-export-optimisation-review-and-docs.md)

This ticket documents completed work.

## Story

As a BookReader user exporting with a cloned voice, I want Qwen3-TTS synthesis itself to waste less time per
token, so that audiobook exports finish sooner on the same GPU.

## Description

Ticket 004 found no remaining waste in BookReader's own code. Profiling showed that per-token overhead in
`qwen_tts` 0.1.1 and `candle-core` 0.9.2 dominated synthesis. This work vendors both crates under
`src-tauri/patches/`, redirects cargo to them with `[patch.crates-io]` and fixes the measured hotspots.
Model output is preserved.

**Technical Context**

* `src-tauri/Cargo.toml` - `[patch.crates-io]`
* `src-tauri/patches/qwen_tts/src/nn/` - `sampling.rs`, `rope/mod.rs`, `talker.rs`, `kv_cache.rs`,
  `generation.rs`, `code_predictor.rs`
* `src-tauri/patches/candle-core/src/cuda_backend/device.rs`
* `src-tauri/patches/README.md`, `README.md`

## Acceptance Criteria

* [x] Both crates build from in-repo copies on any platform, with no extra setup steps.
* [x] Each change is marked `BookReader patch` and described in `src-tauri/patches/README.md`.
* [x] The merged RoPE path is bit-identical to upstream for the standard and interleaved layouts.
* [x] The KV cache returns every appended position across a growth boundary, and cloned caches stay
  independent.
* [x] qwen_tts tests, BookReader CPU `cargo test --lib` and the CUDA worker identity test pass.
* [x] Generated speech stays intelligible: an ASR transcript matches the input text.
* [x] An interleaved A/B against the unpatched build shows a measurable speed-up on 1.7B and 0.6B.

## Estimate

5 (evidence-based approximation)

## Design

* Profile the synthesis thread by sampling stacks with gdb on a symbolized release build. Fix the largest
  CPU-side costs first.
* Sampling: copy logits to the host once per token and run the processing pipeline on a `Vec<f32>`.
* Cached decode steps: pass `None` instead of building an all-zero causal mask.
* RoPE: merge the multimodal cos/sin sections once per talker forward pass instead of in every layer.
* KV cache: write into preallocated buffers that grow in 256-position blocks, instead of calling
  `Tensor::cat` per step.
* candle: cache `CudaFunction` handles in `get_or_load_func`.
* Keep public APIs and RNG behaviour unchanged. Add focused unit tests for the RoPE merge and the KV cache.

## Implementation Notes

* Implemented as designed. `TalkerModel` reads `mrope_section` and `interleaved` from the same config as
  `TalkerAttention`. `apply_multimodal_rotary_pos_emb` treats rank-3 cos/sin as pre-merged.
* For the interleaved layout, the merge uses a single `index_select` instead of upstream's per-column `cat`.
* `KVCacheEntry` now holds private buffers with `key()`/`value()` views. `KVCacheEntry::new` returns
  `Result`. `Clone` deep-copies, because appends write in place.
* Stack sampling after the patches shows the GPU busy about 97% of the time. The remaining ideas (fused
  kernels, CUDA graphs, batched sentence generation) are larger changes and were not attempted.

## Verification Notes

* `cargo test --manifest-path patches/qwen_tts/Cargo.toml --lib`: 118 passed, including the new tests
  `merged_cos_sin_matches_per_layer_merge` and `appends_past_growth_boundary_keep_every_position`.
* `cargo test --lib` (CPU): 104 passed, 2 ignored.
* CUDA `export_worker_matches_shared_engine_output` (0.6B, ICL): passed.
* faster-whisper `small.en` transcribed all 7 spoken benchmark sentences from the patched 1.7B build exactly.
* Benchmark: RTX PRO 2000 Blackwell laptop (8 GB), Toby ICL voice, 48 sentences, one worker, interleaved
  three times each:
  * 1.7B: 1.253x to 1.386x realtime (+10.6%).
  * 0.6B: 1.421x to 1.617x realtime (+13.8%).
* Not run: a Windows build on the RTX 5070 Ti.

## Technical Release Notes

* `qwen_tts` and `candle-core` are now built from `src-tauri/patches/` via `[patch.crates-io]`. Upgrading
  either crate requires re-applying or dropping the patches; see `src-tauri/patches/README.md`.
* `Cargo.lock` entries for both crates no longer have a registry source or checksum.

## Customer Release Notes

Audiobook export with a cloned voice is about 10 to 14 percent faster, with no change in voice quality.
