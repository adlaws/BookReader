# Handoff: Maximum-speed cloned-voice (Qwen3-TTS) export

## Goal

Make cloned-voice audiobook export in BookReader (Tauri/Rust) as fast as possible without overloading the machine
(no VRAM exhaustion, CPU oversubscription or unbounded buffering). Target: Windows, RTX 5070 Ti 16 GB, previously
~1.5x realtime at ~55% GPU utilisation. The user invoked `/plan-a-z` and wants autonomous execution of every phase
through `/ticket-a-z`, using `/code-optimisation` and `/ralph-loop`. Don't ask "shall I continue?" between phases.

## Authoritative artifacts (read these first)

* Plan: [.plans/qwen-clone-export-performance.md](../../.plans/qwen-clone-export-performance.md). It holds the
  findings, non-goals, constraints, phase table and status markers.
* Tickets:
  * [.tickets/001-add-cloned-voice-export-timing-summary.md](../../.tickets/001-add-cloned-voice-export-timing-summary.md)
    is done, verdict YES.
  * [.tickets/002-add-independent-qwen-export-worker-instances.md](../../.tickets/002-add-independent-qwen-export-worker-instances.md)
    is done. Its notes are filled in.
* Plan markers: Phases 1 and 2 are ✅. Phase 3 is 👷‍♂️ and already links ticket
  `003-parallel-ordered-cloned-voice-export-pipeline.md`, but **that ticket file has not been created yet**.
* Uncommitted diff: `git diff` plus the untracked `src-tauri/src/ordered_pool.rs` and `.devcontainer/`. No commits
  have been made, and none are authorised.

## Pre-existing user changes (preserve; do not reset or stash)

* `Cargo.toml`: release profile `lto = "fat"`.
* `exporter.rs`: originally a single background synthesis thread. It has since been replaced by the Phase 3 pool.
* `qwen_engine.rs`: debug chunk timing.
* `README.md`: +12 lines of user edits.

## State of the work

### Phase 3 (in progress): implementation done, ticket bookkeeping pending

* New `src-tauri/src/ordered_pool.rs`, registered in `lib.rs`:
  * `OrderedPool` / `PoolWorker`: ascending claims with a bounded lookahead window (Mutex + Condvar).
  * Results come back in order through a BTreeMap reorder buffer.
  * A worker panic becomes an error for that sentence. Dropping the pool stops the workers.
  * Three unit tests.
* `exporter.rs`:
  * `prepare_sentence` does the pipeline, synthesis, trim, pause boost and WSOLA inside the workers, so CPU
    post-processing overlaps with synthesis.
  * `ClonedExportJob::start(workers)`:
    * Worker 0 uses the shared engine.
    * Workers 1..N call `spawn_export_worker` in their own threads.
    * If an extra worker fails to load, it retires.
    * If it fails to synthesise, that sentence is retried on the shared engine and the worker retires.
    * Lookahead is 4 sentences per worker.
  * The writer only encodes.
  * Cancellation is reported as "cancelled".
  * `timings.workers` is set from `plan_export_workers`.
  * Ignored real-model test `parallel_cloned_export_delivers_every_sentence_in_order`; `BOOKREADER_QWEN_TEST_WORKERS`
    sets the worker count.
* Evidence so far:
  * `cargo test --lib`: 96 passed, 2 ignored.
  * Clippy: no findings in changed files.
  * Real 0.6B model on CPU (release build, LTO off): 1 worker took 78.71 s (RTF 0.164); 2 workers took 48.10 s
    (RTF 0.260), a 1.64x speedup.
  * Every sentence was delivered in order.
* Remaining for Phase 3:
  * Create ticket 003 via ticket-maker, ticket-planner and ticket-reviewer. Its content is retrospective for the
    implementation, as described above.
  * Fill in its notes, run `/ticket-yes-no`, mark ✅ in the plan, and update the SQL todo `p3`.

### Phase 2 summary (done; details in ticket 002)

`qwen_engine.rs` gained:

* `QwenAccel`.
* Pure `plan_export_worker_count`: CUDA defaults to 3 workers; CPU and Metal default to 1; hard cap 4; gated by
  free VRAM with a 1.5 GiB reserve and per-instance size = weights + 1 GiB; short exports limited to
  sentences/4.
* Env override `BOOKREADER_QWEN_EXPORT_WORKERS`.
* `LoadedQwen::{load_on_device, resolve_prompt, synthesize_text}`.
* `QwenExportWorker`. On CUDA it uses `Device::new_cuda_with_stream(0)` with cudarc event tracking disabled.
* `plan_export_workers` and `spawn_export_worker`.
* Stubs for builds without voice cloning.
* `test_support::real_model_paths`.

### Phase 4 (pending)

* `/code-optimisation` on the hot path via `/ralph-loop`.
* README section covering worker behaviour, the env override and how to read the "Cloned voice export timing
  summary" log line.
* Full test and clippy run plus benchmark evidence.
* Plan completion summary.
* Final plan-a-z report: status, phase/ticket/verdict table and limitations.

### Dev container GPU enablement (user request, in progress)

* Done:
  * `.devcontainer/devcontainer.json`: `runArgs: ["--gpus=all"]` and `containerEnv` with
    `NVIDIA_VISIBLE_DEVICES` / `NVIDIA_DRIVER_CAPABILITIES=compute,utility`.
  * `.devcontainer/Dockerfile`: CUDA 13.0 subset from NVIDIA's ubuntu2404 repo (`cuda-crt`, `cudart-dev`,
    `driver-dev`, `nvcc`, `nvrtc-dev`, `libcublas-dev`, `libcurand-dev`, all `-13-0`), plus `CUDA_HOME` /
    `PATH` / `LD_LIBRARY_PATH`.
* Host driver is 595.99.02. The user was told how to install the NVIDIA Container Toolkit, run
  `nvidia-ctk runtime configure --runtime=docker`, `systemctl restart docker` and rebuild the container.
* The Dockerfile's CUDA install steps were run in the old container and succeeded: nvcc 13.0.88 installed and
  `/usr/local/cuda/include/cuda.h` is present.

## Next steps (in order)

1. After the rebuild, verify the GPU: `nvidia-smi`, `nvcc --version`, `ls /usr/local/cuda/include/cuda.h`. If
   `--gpus` fails, the host toolkit isn't configured; tell the user.
2. Build for real:
   `cd src-tauri && CUDA_COMPUTE_CAP=<from nvidia-smi --query-gpu=compute_cap> cargo test --release --features qwen-cuda --lib ...`.
   Use `CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` to save compile time.
3. Run the ignored GPU tests:
   * `export_worker_matches_shared_engine_output`.
   * `parallel_cloned_export_delivers_every_sentence_in_order` with `BOOKREADER_QWEN_TEST_WORKERS` set to 1, 2,
     3 and 4.
   * Env vars: `BOOKREADER_QWEN_TEST_MODEL_DIR` and `BOOKREADER_QWEN_TEST_REF_WAV`.
   * The model and reference wav were in the old session's files dir
     (`~/.copilot/session-state/621b8605-.../files/qwen06`, `ref.wav`). That dir may not survive the rebuild. If
     it's gone, re-download `Qwen/Qwen3-TTS-12Hz-0.6B-Base` from Hugging Face, plus any 3–30 s mono clip.
   * The test text is only 8 sentences; use a longer list for GPU benchmarks.
4. Validate at runtime on the GPU:
   * The separate-stream path, and that disabling event tracking causes no corruption.
   * The VRAM query and the resulting planner choice.
   * Tune the default CUDA worker cap (3) and the reserve if the measurements argue for it.
   * Optionally profile with `nsys`; it isn't installed and the `nsight-systems-*` package is large.
5. Finish Phase 3 bookkeeping (see above), then Phase 4.
6. Remove temp dirs `/tmp/fakecuda`, `/tmp/cudachk` and `/tmp/reltest` if they still exist.

## Key technical notes

* There is no correct batched voice-clone API in qwen_tts 0.1.1. `generate_batch` ignores padding masks, so
  multi-instance parallelism is the chosen approach.
* Decoding is launch- and host-sync bound: each frame is 1 talker step plus 15 sampled code-predictor steps,
  each with a `to_vec1`.
* `qwen_tts::nn::mt_rng` is a global Mutex RNG. Use `set_seed` for deterministic comparisons.
* On CUDA, `QwenCloneEngine::detect_device_label`/`cuda_available` use `Device::new_cuda(0)` (legacy stream).
  Extra workers use `new_cuda_with_stream`, which puts the primary context into multi-stream mode.
* Without a toolkit, the `qwen-cuda` feature was type-checked earlier using a shim `nvcc` in `/tmp/fakecuda`
  (env `CUDARC_CUDA_VERSION=13000`, `CUDA_COMPUTE_CAP=120`). A real toolkit replaces this.
* Markdown rules for plans and tickets: no em-dashes; checkboxes are `* []` / `* [x]`; plan markers are
  👷‍♂️ / 🚧 / ✅ with `**Ticket:**` lines.

## Suggested skills

* `/plan-a-z`: resume the plan from Phase 3 bookkeeping.
* `/ticket-a-z`, including `/ticket-maker`, `/ticket-planner`, `/ticket-reviewer`, `/ticket-worker` and
  `/ticket-yes-no`: create, retrospectively plan and verify ticket 003, then ticket 004.
* `/code-optimisation` with `/ralph-loop`: Phase 4 hot-path review.
* `/diagnose`: if GPU runs show corruption, slowdowns or worker failures.
* `/devcontainer-setup`: if GPU passthrough in the rebuilt container needs fixes.
