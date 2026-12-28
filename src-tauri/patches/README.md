# Vendored library patches

BookReader builds two crates.io dependencies from local copies in this folder. The
`[patch.crates-io]` section at the end of `src-tauri/Cargo.toml` makes the switch. The copies
contain performance fixes for cloned voice (Qwen3-TTS) synthesis. Text, model weights and
sampling behaviour are unchanged.

| Folder        | Upstream crate        | Files changed                                                                                                                                     |
| ------------- | --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `qwen_tts`    | `qwen_tts` 0.1.1      | `src/nn/sampling.rs`, `src/nn/rope/mod.rs`, `src/nn/talker.rs`, `src/nn/kv_cache.rs`, `src/nn/generation.rs`, `src/nn/code_predictor.rs`         |
| `candle-core` | `candle-core` 0.9.2   | `src/cuda_backend/device.rs`, `src/cpu/erf.rs`                                                                                                    |

Every other file is the unmodified published source. Changed code is marked with a
`BookReader patch` comment.

## Patches

1. **Host-side sampling** (`qwen_tts/src/nn/sampling.rs`). `sample_token_with_step` copies the
   logits to the host once, then applies repetition penalty, token suppression, temperature,
   top-k, top-p, softmax and the multinomial draw on a plain `Vec<f32>`. Upstream ran each
   step as separate tensor ops with several device-to-host copies per token. The pipeline
   order and the MT19937 random generator are unchanged. The public tensor `apply_*` helpers
   are kept for API compatibility.
2. **No all-zero masks on cached decode steps** (`generation.rs`, `code_predictor.rs`). With one
   query token and a KV cache, the causal mask is all zeros. Building and adding it per step was
   pure overhead, so `None` is passed instead. Prefill masks are unchanged.
3. **Multimodal RoPE merged once per step** (`rope/mod.rs`, `talker.rs`). The talker merged the
   three position sections of cos/sin inside every one of its decoder layers (28 on 1.7B). This
   was about a quarter of the synthesis thread's CPU time. `TalkerModel` now calls
   `merge_multimodal_cos_sin` once per forward pass. `apply_multimodal_rotary_pos_emb`
   recognises the merged rank-3 tensors and only applies the rotation. The output is
   bit-identical to upstream for both the standard and interleaved layouts. A unit test checks
   this.
4. **Preallocated KV cache** (`kv_cache.rs`). Keys and values are written in place into buffers
   that grow in blocks of 256 positions. Upstream allocated a new tensor and copied the whole
   history with `Tensor::cat` on every decode step and layer. `Clone` deep-copies the buffers,
   so two cloned caches cannot overwrite each other.
5. **Cached CUDA kernel handles** (`candle-core/src/cuda_backend/device.rs`).
   `get_or_load_func` keeps each loaded `CudaFunction` and returns it from a read-locked map.
   Upstream looked up the function in the driver on every kernel launch.
6. **Non-deprecated infinity constants** (`candle-core/src/cpu/erf.rs`). The `use std::f64;`
   import made `f64::INFINITY` / `f64::NEG_INFINITY` resolve to the deprecated free constants
   in the `std::f64` module. Removing the import makes them resolve to the associated
   constants on `f64`. Behaviour is unchanged.

## Measured effect

Measured on an RTX PRO 2000 Blackwell laptop GPU (8 GB), with an ICL cloned voice, one export
worker and a 48-sentence benchmark. The runs were interleaved A/B, three of each. Realtime
factor is audio seconds divided by wall seconds; larger is faster.

| Model | Upstream | Patched | Change |
| ----- | -------- | ------- | ------ |
| 1.7B  | 1.253x   | 1.386x  | +10.6% |
| 0.6B  | 1.421x   | 1.617x  | +13.8% |

The 1.7B gain came from these patches:

| Patch                     | Share of the 1.7B gain        |
| ------------------------- | ----------------------------- |
| 1, 2 and 5 together       | about +2%                     |
| 3                         | about +6%                     |
| 4                         | about +1%, within noise       |

After the patches the GPU is busy about 97% of the time. Further speed-ups need larger work:

* fused kernels, for example fused RMSNorm with QKV projection, or flash attention for decode;
* CUDA graphs;
* batching several sentences per `generate_batch` call.

## Checking and updating

* Run the crate's own tests from `src-tauri`. Use a temporary target directory so that no
  `target` folder is left inside `patches/`:

  ```sh
  CARGO_TARGET_DIR=/tmp/qwen-tts-target cargo test --manifest-path patches/qwen_tts/Cargo.toml --lib
  ```

* To see the exact changes, diff a folder against the published crate in the cargo registry,
  for example `diff -ru ~/.cargo/registry/src/*/qwen_tts-0.1.1 patches/qwen_tts`.
* To drop a patch, remove its line from `[patch.crates-io]` and delete the folder. When
  upgrading `qwen_tts` or `candle-core`, either re-apply the marked changes to the new version
  or drop the patch if upstream has an equivalent fix. A patch for a different version than
  the one in `Cargo.lock` is silently ignored by cargo, which prints a warning.
