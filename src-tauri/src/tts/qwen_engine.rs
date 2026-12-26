//! Native Rust Qwen3-TTS Base voice-cloning engine built on `qwen_tts` + `candle-core`
//! (compiled when the `voice-cloning` feature is enabled; lightweight stub otherwise).

use crate::models::{AppLanguage, AudioClipProbe, CloneVoiceRequest, ClonedVoiceMeta, QwenModelVariant};
use crate::paths::AppPaths;
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use crate::storage::now_unix_secs;
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use candle_core::{DType, Device, Tensor};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use hound::{SampleFormat, WavSpec, WavWriter};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use qwen_tts::audio::utils::{AudioInput, load_audio};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use qwen_tts::io::voice_prompt::{load_voice_prompt, save_voice_prompt};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use qwen_tts::model::Model;
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use qwen_tts::model::loader::{LoaderConfig, ModelLoader};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use qwen_tts::model::options::VoiceCloneOptions;
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use qwen_tts::model::voice_clone::VoiceClonePromptItem;
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use std::collections::{HashMap, HashSet};
use std::path::Path;
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use std::sync::{Mutex, OnceLock, RwLock};
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
use std::time::Instant;

pub const QWEN_SAMPLE_RATE: u32 = 24_000;
pub const MIN_REF_DURATION_SEC: f32 = 3.0;
pub const RECOMMENDED_MAX_REF_SEC: f32 = 15.0;
pub const HARD_MAX_REF_SEC: f32 = 30.0;
pub const QWEN_MAX_CHUNK_CHARS: usize = crate::documents::sentence_split::MAX_SENTENCE_CHARS;
const QWEN_INTER_CHUNK_SILENCE_MS: usize = 70;
const REF_TRAILING_SILENCE_MS: usize = 120;
const REF_EDGE_FADE_MS: usize = 10;

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
static CUDA_AVAILABLE: OnceLock<bool> = OnceLock::new();
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
static METAL_AVAILABLE: OnceLock<bool> = OnceLock::new();

#[cfg(all(feature = "voice-cloning", not(target_os = "android"), target_os = "windows", feature = "qwen-cuda"))]
fn cuda_dlls_present() -> bool {
    let runtime_dlls = option_env!("BOOKREADER_CUDA_DLLS")
        .unwrap_or("cublas64_13.dll,cublasLt64_13.dll,curand64_10.dll,nvrtc64_130_0.dll");
    let candidates = std::iter::once("nvcuda.dll").chain(
        runtime_dlls
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    );

    for dll in candidates {
        let wide: Vec<u16> = dll.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer for the duration of `LoadLibraryW`;
        // a non-null handle is immediately balanced by `FreeLibrary`.
        let handle =
            unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: `handle` was just returned non-null by `LoadLibraryW`.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(handle) };
    }
    true
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn cuda_available() -> bool {
    *CUDA_AVAILABLE.get_or_init(|| {
        #[cfg(feature = "qwen-cuda")]
        {
            #[cfg(target_os = "windows")]
            if !cuda_dlls_present() {
                tracing::info!(
                    "CUDA runtime DLLs not found on this machine; Qwen3-TTS will use CPU fallback"
                );
                return false;
            }
            Device::new_cuda(0).is_ok()
        }
        #[cfg(not(feature = "qwen-cuda"))]
        {
            false
        }
    })
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn metal_available() -> bool {
    *METAL_AVAILABLE.get_or_init(|| {
        #[cfg(feature = "qwen-metal")]
        {
            Device::new_metal(0).is_ok()
        }
        #[cfg(not(feature = "qwen-metal"))]
        {
            false
        }
    })
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn cpu_device_label() -> &'static str {
    if cfg!(feature = "qwen-accelerate") {
        "CPU + Apple Accelerate (F32)"
    } else {
        "CPU Fallback (F32)"
    }
}

/// Compute backend that a loaded Qwen3-TTS instance runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QwenAccel {
    Cpu,
    Cuda,
    Metal,
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
impl QwenAccel {
    fn of(device: &Device) -> Self {
        match device {
            Device::Cpu => Self::Cpu,
            Device::Cuda(_) => Self::Cuda,
            Device::Metal(_) => Self::Metal,
        }
    }
}

/// Hard upper bound on concurrent Qwen3-TTS instances used by one export.
pub const QWEN_EXPORT_MAX_WORKERS: usize = 4;
/// Default instance count on every backend. Batch-1 decoding is bound by host-side kernel
/// launches, and the CUDA driver serialises launches within one context, so extra in-process
/// CUDA instances measured slower (RTX PRO 2000: 1.45x realtime with one worker, 1.35x with
/// two). Extra workers stay available through [`QWEN_EXPORT_WORKERS_ENV`] for benchmarking.
const QWEN_EXPORT_DEFAULT_WORKERS: usize = 1;
/// Environment override for the export worker count (`1..=QWEN_EXPORT_MAX_WORKERS`).
pub const QWEN_EXPORT_WORKERS_ENV: &str = "BOOKREADER_QWEN_EXPORT_WORKERS";
/// VRAM kept free for the primary instance's activations, the desktop and other apps.
const QWEN_EXPORT_VRAM_RESERVE_BYTES: u64 = 1536 * 1024 * 1024;
/// Per-instance allowance on top of the weight files for KV cache, activations and workspaces.
const QWEN_EXPORT_INSTANCE_HEADROOM_BYTES: u64 = 1024 * 1024 * 1024;
/// Minimum sentences per worker; shorter exports do not amortise an extra model load.
const QWEN_EXPORT_MIN_SENTENCES_PER_WORKER: usize = 4;

/// Decides how many Qwen3-TTS instances an export should use (always at least 1).
///
/// Every backend defaults to one instance; an explicit override can request more. Extra CUDA
/// instances are only planned when `free_vram` is known and each one fits after the reserve.
pub(crate) fn plan_export_worker_count(
    accel: QwenAccel,
    free_vram: Option<u64>,
    per_instance_bytes: u64,
    override_workers: Option<usize>,
    speakable_sentences: usize,
) -> usize {
    let cap = override_workers
        .unwrap_or(QWEN_EXPORT_DEFAULT_WORKERS)
        .clamp(1, QWEN_EXPORT_MAX_WORKERS)
        .min((speakable_sentences / QWEN_EXPORT_MIN_SENTENCES_PER_WORKER).max(1));
    if cap <= 1 {
        return 1;
    }
    let extra_fit = match accel {
        QwenAccel::Cuda => free_vram.map_or(0, |free| {
            let usable = free.saturating_sub(QWEN_EXPORT_VRAM_RESERVE_BYTES);
            usize::try_from(usable / per_instance_bytes.max(1)).unwrap_or(usize::MAX)
        }),
        QwenAccel::Cpu | QwenAccel::Metal => usize::MAX,
    };
    1 + (cap - 1).min(extra_fit)
}

/// Parses the export worker override; unset, empty, zero or invalid values mean "automatic".
pub(crate) fn parse_export_workers_override(raw: Option<&str>) -> Option<usize> {
    raw.map(str::trim)
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .map(|n| n.min(QWEN_EXPORT_MAX_WORKERS))
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn qwen_instance_bytes(paths: &AppPaths, variant: QwenModelVariant) -> u64 {
    let dir = paths.qwen_model_dir(variant);
    let weights: u64 = ["model.safetensors", "speech_tokenizer/model.safetensors"]
        .iter()
        .filter_map(|rel| std::fs::metadata(dir.join(rel)).ok())
        .map(|m| m.len())
        .sum();
    weights + QWEN_EXPORT_INSTANCE_HEADROOM_BYTES
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn free_device_memory(device: &Device) -> Option<u64> {
    #[cfg(feature = "qwen-cuda")]
    if let Ok(cuda) = device.as_cuda_device() {
        cuda.cuda_stream().context().bind_to_thread().ok()?;
        let (free, _total) = candle_core::cuda::cudarc::driver::result::mem_get_info().ok()?;
        return u64::try_from(free).ok();
    }
    let _ = device;
    None
}

/// Creates a device for an extra export instance matching the primary instance's backend.
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn new_export_worker_device(accel: QwenAccel) -> Result<(Device, DType, String), String> {
    match accel {
        QwenAccel::Cpu => Ok((Device::Cpu, DType::F32, cpu_device_label().to_string())),
        #[cfg(feature = "qwen-cuda")]
        QwenAccel::Cuda => {
            // A dedicated non-blocking stream lets this instance's kernels and host syncs run
            // independently of the primary instance on the legacy default stream.
            let device = Device::new_cuda_with_stream(0)
                .map_err(|e| format!("Failed creating CUDA stream for export worker: {e}"))?;
            let cuda = device
                .as_cuda_device()
                .map_err(|e| format!("Export worker CUDA device unavailable: {e}"))?;
            // SAFETY: every tensor of this instance is allocated, used and freed on this device's
            // single stream by one worker thread, so cudarc's cross-stream event tracking (which
            // would add event records/waits to every kernel launch) is unnecessary.
            unsafe { cuda.cuda_stream().context().disable_event_tracking() };
            Ok((device, DType::BF16, "CUDA GPU (BF16)".to_string()))
        }
        #[cfg(feature = "qwen-metal")]
        QwenAccel::Metal => {
            let device = Device::new_metal(0)
                .map_err(|e| format!("Failed creating Metal device for export worker: {e}"))?;
            Ok((device, DType::F32, "Apple Metal GPU (F32)".to_string()))
        }
        #[allow(unreachable_patterns)]
        other => Err(format!("{other:?} export workers are not supported in this build")),
    }
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
struct LoadedQwen {
    variant: QwenModelVariant,
    model: Model,
    device: Device,
    dtype: DType,
    device_label: String,
    prompt_cache: HashMap<String, VoiceClonePromptItem>,
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
impl LoadedQwen {
    fn open_loader(paths: &AppPaths, variant: QwenModelVariant) -> Result<ModelLoader, String> {
        if !paths.qwen_model_ready_for(variant) {
            return Err(format!(
                "{} model files are not downloaded yet. Download them in Voice Cloning.",
                variant.display_name()
            ));
        }
        ModelLoader::from_local_dir(paths.qwen_model_dir(variant))
            .map_err(|e| format!("Failed opening {} model directory: {e}", variant.display_name()))
    }

    fn loader_config(dtype: DType) -> LoaderConfig {
        LoaderConfig {
            dtype,
            load_tokenizer: true,
            load_text_tokenizer: true,
            load_generate_config: true,
            use_flash_attn: false,
        }
    }

    /// Loads `variant` on exactly `device` (no fallback).
    fn load_on_device(
        paths: &AppPaths,
        variant: QwenModelVariant,
        device: Device,
        dtype: DType,
        device_label: String,
    ) -> Result<Self, String> {
        let loader = Self::open_loader(paths, variant)?;
        let model = loader
            .load_tts_model(&device, &Self::loader_config(dtype))
            .map_err(|e| format!("Failed loading {} model: {e}", variant.display_name()))?;
        Ok(Self {
            variant,
            model,
            device,
            dtype,
            device_label,
            prompt_cache: HashMap::new(),
        })
    }

    /// Returns the voice-clone prompt for `voice_id` on this instance's device, loading the
    /// saved prompt (or rebuilding it from the reference WAV) on first use.
    fn resolve_prompt(
        &mut self,
        paths: &AppPaths,
        voice_id: &str,
        voice_meta: Option<&ClonedVoiceMeta>,
    ) -> Result<VoiceClonePromptItem, String> {
        if let Some(cached) = self.prompt_cache.get(voice_id) {
            return Ok(cached.clone());
        }
        let variant = self.variant;
        let variant_prompt_path = paths.cloned_voice_prompt_path_for(voice_id, variant)?;
        let legacy_prompt_path = (variant == QwenModelVariant::Quality1_7B)
            .then(|| paths.cloned_voice_prompt_path(voice_id).ok())
            .flatten();

        let loaded_prompt = if variant_prompt_path.is_file() {
            load_voice_prompt(&variant_prompt_path, &self.device, self.dtype)
                .map_err(|e| format!("Failed loading cloned voice {voice_id}: {e}"))?
        } else if let Some(ref legacy) = legacy_prompt_path
            && legacy.is_file()
        {
            load_voice_prompt(legacy, &self.device, self.dtype)
                .map_err(|e| format!("Failed loading legacy cloned voice {voice_id}: {e}"))?
        } else {
            let ref_wav_path = paths.cloned_voice_ref_wav_path(voice_id)?;
            if !ref_wav_path.is_file() {
                return Err(format!("Cloned voice files are missing for {voice_id}"));
            }
            let audio = load_audio(
                AudioInput::FilePath(ref_wav_path.to_string_lossy().into_owned()),
                Some(QWEN_SAMPLE_RATE),
            )
            .map_err(|e| format!("Failed reading cloned reference audio for {voice_id}: {e}"))?;
            let sample_len = audio.samples.len();
            let ref_tensor = Tensor::from_vec(audio.samples, (sample_len,), &self.device)
                .map_err(|e| format!("Failed preparing reference tensor for {voice_id}: {e}"))?;
            let clean_ref_text = voice_meta
                .filter(|m| m.icl_mode)
                .and_then(|m| m.ref_text.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let x_vector_only = clean_ref_text.is_none();
            let prompt = self
                .model
                .create_voice_clone_prompt_from_audio(&ref_tensor, clean_ref_text, x_vector_only)
                .map_err(|e| {
                    format!(
                        "Failed rebuilding cloned voice {voice_id} for {}: {e}",
                        variant.display_name()
                    )
                })?;
            let _ = save_voice_prompt(
                &prompt,
                &variant_prompt_path,
                prompt.x_vector_only_mode,
                prompt.ref_text.as_deref(),
            );
            prompt
        };
        self.prompt_cache
            .insert(voice_id.to_string(), loaded_prompt.clone());
        Ok(loaded_prompt)
    }

    /// Synthesizes text into 24 kHz mono PCM, sub-chunking oversized inputs so Qwen3-TTS never
    /// truncates against its token cap.
    fn synthesize_text(
        &mut self,
        paths: &AppPaths,
        language: AppLanguage,
        text: &str,
        voice_id: &str,
        voice_meta: Option<&ClonedVoiceMeta>,
    ) -> Result<Vec<f32>, String> {
        let chunks = chunk_text_for_qwen(text);
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        let prompt = self.resolve_prompt(paths, voice_id, voice_meta)?;

        let mut chunk_pcms = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            let est_tokens = chunk.chars().count().saturating_mul(6).clamp(160, 1024);
            let opts = VoiceCloneOptions {
                max_new_tokens: Some(est_tokens),
                ..Default::default()
            };

            let generate_started = Instant::now();
            let result = self
                .model
                .generate_voice_clone_from_text(chunk, &prompt, language.qwen_language(), Some(opts))
                .map_err(|e| format!("Qwen3-TTS synthesis failed: {e}"))?;
            let generate_ms = generate_started.elapsed().as_secs_f64() * 1000.0;

            let copy_started = Instant::now();
            let samples = result
                .audio
                .flatten_all()
                .and_then(|t| t.to_dtype(DType::F32))
                .and_then(|t| t.to_vec1::<f32>())
                .map_err(|e| format!("Failed reading Qwen3-TTS audio output: {e}"))?;
            let copy_ms = copy_started.elapsed().as_secs_f64() * 1000.0;

            let resampled = if result.sample_rate != QWEN_SAMPLE_RATE as usize && result.sample_rate > 0
            {
                resample_linear(&samples, result.sample_rate as u32, QWEN_SAMPLE_RATE)
            } else {
                samples
            };
            tracing::debug!(
                chars = chunk.chars().count(),
                generate_ms,
                copy_ms,
                output_samples = resampled.len(),
                "Qwen3-TTS cloned voice chunk timing"
            );
            chunk_pcms.push(resampled);
        }

        Ok(stitch_qwen_chunks(chunk_pcms, QWEN_SAMPLE_RATE))
    }
}

/// An independent Qwen3-TTS instance owned by one export worker thread.
///
/// It has private weights, prompt cache and (on CUDA) its own stream, so it synthesizes
/// concurrently with the shared engine without taking the engine lock.
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
pub struct QwenExportWorker {
    loaded: LoadedQwen,
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
impl QwenExportWorker {
    pub fn device_label(&self) -> &str {
        &self.loaded.device_label
    }

    pub fn synthesize(
        &mut self,
        paths: &AppPaths,
        language: AppLanguage,
        text: &str,
        voice_id: &str,
        voice_meta: Option<&ClonedVoiceMeta>,
    ) -> Result<Vec<f32>, String> {
        self.loaded
            .synthesize_text(paths, language, text, voice_id, voice_meta)
    }
}

/// Thread-safe lazy wrapper around the Qwen3-TTS Base voice-cloning model.
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
pub struct QwenCloneEngine {
    inner: Mutex<Option<LoadedQwen>>,
    loaded: AtomicBool,
    loaded_variant: RwLock<Option<QwenModelVariant>>,
    active_device_label: RwLock<Option<String>>,
    active_accel: RwLock<Option<QwenAccel>>,
    pending_evictions: Mutex<HashSet<String>>,
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
impl QwenCloneEngine {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            loaded: AtomicBool::new(false),
            loaded_variant: RwLock::new(None),
            active_device_label: RwLock::new(None),
            active_accel: RwLock::new(None),
            pending_evictions: Mutex::new(HashSet::new()),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::Acquire)
    }

    pub fn loaded_variant(&self) -> Option<QwenModelVariant> {
        *self
            .loaded_variant
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_variant_loaded(&self, variant: QwenModelVariant) -> bool {
        self.is_loaded() && self.loaded_variant() == Some(variant)
    }

    pub fn detect_device_label() -> String {
        if cuda_available() {
            "CUDA GPU (BF16)".to_string()
        } else if metal_available() {
            "Apple Metal GPU (F32)".to_string()
        } else {
            cpu_device_label().to_string()
        }
    }

    pub fn device_label(&self) -> String {
        if let Some(label) = self
            .active_device_label
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return label.clone();
        }
        Self::detect_device_label()
    }

    fn select_device_and_dtype() -> (Device, DType, String) {
        #[cfg(feature = "qwen-cuda")]
        if cuda_available() {
            match Device::new_cuda(0) {
                Ok(dev) => return (dev, DType::BF16, "CUDA GPU (BF16)".to_string()),
                Err(err) => {
                    tracing::warn!(error = %err, "CUDA unavailable for Qwen3-TTS; falling back");
                }
            }
        }
        #[cfg(feature = "qwen-metal")]
        if metal_available() {
            match Device::new_metal(0) {
                Ok(dev) => return (dev, DType::F32, "Apple Metal GPU (F32)".to_string()),
                Err(err) => {
                    tracing::warn!(error = %err, "Apple Metal unavailable for Qwen3-TTS; falling back to CPU F32");
                }
            }
        }
        (Device::Cpu, DType::F32, cpu_device_label().to_string())
    }

    fn mark_loaded(&self, variant: QwenModelVariant, label: &str, accel: QwenAccel) {
        *self
            .active_accel
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(accel);
        *self
            .loaded_variant
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(variant);
        *self
            .active_device_label
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(label.to_string());
        self.loaded.store(true, Ordering::Release);
    }

    fn mark_unloaded(&self) {
        self.loaded.store(false, Ordering::Release);
        *self
            .loaded_variant
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .active_device_label
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .active_accel
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn drain_evictions(&self, loaded: &mut LoadedQwen) {
        let mut pending = self
            .pending_evictions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for id in pending.drain() {
            loaded.prompt_cache.remove(&id);
        }
    }

    fn load_unlocked(paths: &AppPaths, variant: QwenModelVariant) -> Result<LoadedQwen, String> {
        let (device, dtype, device_label) = Self::select_device_and_dtype();
        if matches!(device, Device::Cpu) {
            return LoadedQwen::load_on_device(paths, variant, device, dtype, device_label);
        }
        LoadedQwen::load_on_device(paths, variant, device, dtype, device_label.clone()).or_else(
            |gpu_err| {
                if !paths.qwen_model_ready_for(variant) {
                    return Err(gpu_err);
                }
                tracing::warn!(
                    error = %gpu_err,
                    device = %device_label,
                    "Failed loading Qwen3-TTS on GPU; retrying on CPU F32"
                );
                LoadedQwen::load_on_device(
                    paths,
                    variant,
                    Device::Cpu,
                    DType::F32,
                    cpu_device_label().to_string(),
                )
            },
        )
    }

    fn ensure_loaded_locked<'a>(
        &self,
        guard: &'a mut Option<LoadedQwen>,
        paths: &AppPaths,
        variant: QwenModelVariant,
    ) -> Result<&'a mut LoadedQwen, String> {
        if guard.as_ref().is_some_and(|l| l.variant != variant) {
            // Release old model weights & VRAM before allocating the newly selected model size.
            *guard = None;
            self.mark_unloaded();
        }
        if guard.is_none() {
            let loaded = Self::load_unlocked(paths, variant)?;
            self.mark_loaded(variant, &loaded.device_label, QwenAccel::of(&loaded.device));
            *guard = Some(loaded);
        }
        let loaded = guard.as_mut().ok_or("Qwen3-TTS engine is not loaded")?;
        self.drain_evictions(loaded);
        Ok(loaded)
    }

    /// Ensures the requested Qwen3-TTS variant is loaded into memory/VRAM.
    pub fn ensure_loaded(&self, paths: &AppPaths, variant: QwenModelVariant) -> Result<(), String> {
        if self.is_variant_loaded(variant) {
            return Ok(());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.ensure_loaded_locked(&mut guard, paths, variant)?;
        Ok(())
    }

    /// Drops any loaded Qwen3-TTS model weights & prompt cache to reclaim VRAM/RAM.
    pub fn unload(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        self.mark_unloaded();
        self.pending_evictions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Creates a reusable Qwen3-TTS voice-clone prompt from a reference audio clip.
    pub fn clone_voice(
        &self,
        paths: &AppPaths,
        variant: QwenModelVariant,
        req: &CloneVoiceRequest,
    ) -> Result<ClonedVoiceMeta, String> {
        let clean_name = req.name.trim().to_string();
        if clean_name.is_empty() || clean_name.chars().count() > 48 {
            return Err("Voice name must be between 1 and 48 characters.".to_string());
        }

        let clean_ref_text = req
            .ref_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let src_path = Path::new(&req.audio_path);
        let (normalized, duration_sec) = decode_reference_slice(
            src_path,
            req.trim_start_sec,
            req.trim_end_sec,
        )?;

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = self.ensure_loaded_locked(&mut guard, paths, variant)?;

        let ref_tensor = Tensor::from_vec(normalized.clone(), (normalized.len(),), &loaded.device)
            .map_err(|e| format!("Failed transferring reference audio tensor: {e}"))?;

        let x_vector_only = clean_ref_text.is_none();
        let prompt = loaded
            .model
            .create_voice_clone_prompt_from_audio(&ref_tensor, clean_ref_text.clone(), x_vector_only)
            .map_err(|e| format!("Voice cloning extraction failed: {e}"))?;

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let voice_id = format!("clone_{short_id}");

        let prompt_path = paths.cloned_voice_prompt_path_for(&voice_id, variant)?;
        let ref_wav_path = paths.cloned_voice_ref_wav_path(&voice_id)?;

        write_mono_wav_f32(&ref_wav_path, &normalized, QWEN_SAMPLE_RATE)?;
        save_voice_prompt(
            &prompt,
            &prompt_path,
            prompt.x_vector_only_mode,
            prompt.ref_text.as_deref(),
        )
        .map_err(|e| {
            let _ = std::fs::remove_file(&ref_wav_path);
            format!("Failed saving cloned voice prompt: {e}")
        })?;

        let icl_mode = prompt.icl_mode;
        loaded.prompt_cache.insert(voice_id.clone(), prompt);

        let src_name = src_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("clip");
        let description = format!(
            "Cloned via Qwen3-TTS ({}, {duration_sec:.1}s from {src_name}).",
            if icl_mode { "ICL" } else { "X-Vector" }
        );

        Ok(ClonedVoiceMeta {
            voice_id,
            name: clean_name,
            description,
            ref_text: clean_ref_text,
            icl_mode,
            duration_sec,
            created_at: now_unix_secs(),
        })
    }

    /// Synthesizes text into 24 kHz mono PCM using a saved cloned voice, automatically
    /// sub-chunking oversized inputs so Qwen3-TTS never truncates against its token cap.
    pub fn synthesize(
        &self,
        paths: &AppPaths,
        variant: QwenModelVariant,
        language: AppLanguage,
        text: &str,
        voice_id: &str,
        voice_meta: Option<&ClonedVoiceMeta>,
    ) -> Result<Vec<f32>, String> {
        if chunk_text_for_qwen(text).is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = self.ensure_loaded_locked(&mut guard, paths, variant)?;
        loaded.synthesize_text(paths, language, text, voice_id, voice_meta)
    }

    /// Loads `variant` (if needed) and returns how many Qwen3-TTS instances an export of
    /// `speakable_sentences` sentences should use, including this shared engine.
    ///
    /// Honours [`QWEN_EXPORT_WORKERS_ENV`] and, on CUDA, only plans extra instances that fit
    /// in the currently free VRAM.
    pub fn plan_export_workers(
        &self,
        paths: &AppPaths,
        variant: QwenModelVariant,
        speakable_sentences: usize,
    ) -> Result<usize, String> {
        let override_workers =
            parse_export_workers_override(std::env::var(QWEN_EXPORT_WORKERS_ENV).ok().as_deref());
        let (accel, free_vram) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let loaded = self.ensure_loaded_locked(&mut guard, paths, variant)?;
            let accel = QwenAccel::of(&loaded.device);
            let free = (accel == QwenAccel::Cuda)
                .then(|| free_device_memory(&loaded.device))
                .flatten();
            (accel, free)
        };
        let per_instance = qwen_instance_bytes(paths, variant);
        let workers = plan_export_worker_count(
            accel,
            free_vram,
            per_instance,
            override_workers,
            speakable_sentences,
        );
        tracing::info!(
            ?accel,
            free_vram_mib = free_vram.map(|b| b / (1024 * 1024)),
            per_instance_mib = per_instance / (1024 * 1024),
            ?override_workers,
            speakable_sentences,
            workers,
            "Planned Qwen3-TTS export workers"
        );
        Ok(workers)
    }

    /// Loads an independent instance of `variant` on the same backend as the shared engine.
    /// Unlike the shared engine there is no CPU fallback: a failed extra instance is skipped.
    pub fn spawn_export_worker(
        &self,
        paths: &AppPaths,
        variant: QwenModelVariant,
    ) -> Result<QwenExportWorker, String> {
        let accel = (*self
            .active_accel
            .read()
            .unwrap_or_else(|e| e.into_inner()))
        .unwrap_or(QwenAccel::Cpu);
        let (device, dtype, label) = new_export_worker_device(accel)?;
        let loaded = LoadedQwen::load_on_device(paths, variant, device, dtype, label)?;
        Ok(QwenExportWorker { loaded })
    }

    pub fn evict_cached_voice(&self, voice_id: &str) {
        if let Ok(mut guard) = self.inner.try_lock() {
            if let Some(loaded) = guard.as_mut() {
                loaded.prompt_cache.remove(voice_id);
            }
            self.pending_evictions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(voice_id);
        } else {
            self.pending_evictions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(voice_id.to_string());
        }
    }
}

/// Decodes, trims, normalizes, and fades a reference audio slice to 24 kHz mono PCM.
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
pub fn decode_reference_slice(
    path: &Path,
    start_sec: Option<f32>,
    end_sec: Option<f32>,
) -> Result<(Vec<f32>, f32), String> {
    if !path.is_file() {
        return Err(format!("Reference audio file not found: {}", path.display()));
    }
    let path_str = path.to_string_lossy().into_owned();
    let audio = load_audio(AudioInput::FilePath(path_str), Some(QWEN_SAMPLE_RATE))
        .map_err(|e| format!("Failed decoding reference audio: {e}"))?;
    slice_and_normalize_reference(&audio.samples, audio.sample_rate, start_sec, end_sec)
}

/// Decodes an audio file and computes recommended clip bounds.
#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
pub fn probe_audio_clip(path: &Path) -> Result<AudioClipProbe, String> {
    if !path.is_file() {
        return Err(format!("Audio file not found: {}", path.display()));
    }
    let path_str = path.to_string_lossy().into_owned();
    let audio = load_audio(AudioInput::FilePath(path_str.clone()), Some(QWEN_SAMPLE_RATE))
        .map_err(|e| format!("Could not decode audio file: {e}"))?;

    let duration_sec = audio.duration_secs();
    let (status, start, end, message) = classify_clip_duration(duration_sec);
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio")
        .to_string();

    Ok(AudioClipProbe {
        path: path_str,
        filename,
        duration_sec,
        sample_rate: audio.sample_rate,
        recommended_start_sec: start,
        recommended_end_sec: end,
        status: status.to_string(),
        message,
    })
}

/// Lightweight stub when `voice-cloning` feature is disabled (e.g. Android).
#[cfg(not(all(feature = "voice-cloning", not(target_os = "android"))))]
pub struct QwenCloneEngine;

#[cfg(not(all(feature = "voice-cloning", not(target_os = "android"))))]
#[allow(dead_code)]
impl QwenCloneEngine {
    pub fn new() -> Self {
        Self
    }

    pub fn is_loaded(&self) -> bool {
        false
    }

    pub fn loaded_variant(&self) -> Option<QwenModelVariant> {
        None
    }

    pub fn is_variant_loaded(&self, _variant: QwenModelVariant) -> bool {
        false
    }

    pub fn detect_device_label() -> String {
        "Disabled".to_string()
    }

    pub fn device_label(&self) -> String {
        "Disabled".to_string()
    }

    pub fn ensure_loaded(&self, _paths: &AppPaths, _variant: QwenModelVariant) -> Result<(), String> {
        Err("Voice cloning is disabled on this platform".to_string())
    }

    pub fn unload(&self) {}

    pub fn clone_voice(
        &self,
        _paths: &AppPaths,
        _variant: QwenModelVariant,
        _req: &CloneVoiceRequest,
    ) -> Result<ClonedVoiceMeta, String> {
        Err("Voice cloning is disabled on this platform".to_string())
    }

    pub fn synthesize(
        &self,
        _paths: &AppPaths,
        _variant: QwenModelVariant,
        _language: AppLanguage,
        _text: &str,
        _voice_id: &str,
        _voice_meta: Option<&ClonedVoiceMeta>,
    ) -> Result<Vec<f32>, String> {
        Err("Voice cloning is disabled on this platform".to_string())
    }

    pub fn evict_cached_voice(&self, _voice_id: &str) {}

    pub fn plan_export_workers(
        &self,
        _paths: &AppPaths,
        _variant: QwenModelVariant,
        _speakable_sentences: usize,
    ) -> Result<usize, String> {
        Err("Voice cloning is disabled on this platform".to_string())
    }

    pub fn spawn_export_worker(
        &self,
        _paths: &AppPaths,
        _variant: QwenModelVariant,
    ) -> Result<QwenExportWorker, String> {
        Err("Voice cloning is disabled on this platform".to_string())
    }
}

/// Stub export worker when `voice-cloning` is disabled; it can never be constructed.
#[cfg(not(all(feature = "voice-cloning", not(target_os = "android"))))]
pub struct QwenExportWorker {
    _never: std::convert::Infallible,
}

#[cfg(not(all(feature = "voice-cloning", not(target_os = "android"))))]
#[allow(dead_code)]
impl QwenExportWorker {
    pub fn device_label(&self) -> &str {
        match self._never {}
    }

    pub fn synthesize(
        &mut self,
        _paths: &AppPaths,
        _language: AppLanguage,
        _text: &str,
        _voice_id: &str,
        _voice_meta: Option<&ClonedVoiceMeta>,
    ) -> Result<Vec<f32>, String> {
        match self._never {}
    }
}

#[cfg(not(all(feature = "voice-cloning", not(target_os = "android"))))]
pub fn decode_reference_slice(
    _path: &Path,
    _start_sec: Option<f32>,
    _end_sec: Option<f32>,
) -> Result<(Vec<f32>, f32), String> {
    Err("Voice cloning is disabled on this platform".to_string())
}

#[cfg(not(all(feature = "voice-cloning", not(target_os = "android"))))]
pub fn probe_audio_clip(_path: &Path) -> Result<AudioClipProbe, String> {
    Err("Voice cloning is disabled on this platform".to_string())
}

/// Classifies clip duration relative to Qwen3-TTS's 5–15s sweet spot (3s min, 30s max).
pub fn classify_clip_duration(duration_sec: f32) -> (&'static str, f32, f32, String) {
    if duration_sec < MIN_REF_DURATION_SEC {
        (
            "too_short",
            0.0,
            duration_sec,
            format!(
                "Clip is {duration_sec:.1}s. Needs at least 3.0s (5–15s clean speech recommended)."
            ),
        )
    } else if duration_sec <= RECOMMENDED_MAX_REF_SEC {
        (
            "optimal",
            0.0,
            duration_sec,
            format!(
                "Optimal length ({duration_sec:.1}s). Full clip selected."
            ),
        )
    } else if duration_sec <= HARD_MAX_REF_SEC {
        (
            "optimal",
            0.0,
            duration_sec,
            format!(
                "Clip is {duration_sec:.1}s. Full clip selected (5–15s is fastest, up to 30s supported)."
            ),
        )
    } else {
        (
            "will_trim",
            0.0,
            RECOMMENDED_MAX_REF_SEC,
            format!(
                "Clip is {duration_sec:.1}s (exceeds 30s max). First 15.0s selected — match any transcript to that exact slice."
            ),
        )
    }
}

/// Trims to the chosen window, removes DC offset, rejects silence, peak-normalizes to 0.92,
/// and adds soft edge fades plus trailing silence for clean ICL continuation boundaries.
pub fn slice_and_normalize_reference(
    samples: &[f32],
    sample_rate: u32,
    start_sec: Option<f32>,
    end_sec: Option<f32>,
) -> Result<(Vec<f32>, f32), String> {
    if sample_rate == 0 || samples.is_empty() {
        return Err("Reference audio contains no samples.".to_string());
    }

    let total_sec = samples.len() as f32 / sample_rate as f32;
    let start = start_sec.unwrap_or(0.0).max(0.0);
    let end = end_sec
        .unwrap_or_else(|| total_sec.min(HARD_MAX_REF_SEC))
        .min(total_sec);

    let span_sec = end - start;
    if span_sec < MIN_REF_DURATION_SEC - 0.01 {
        return Err(format!(
            "Selected audio range is too short ({span_sec:.2}s). Please use at least 3.0s (5–15s recommended)."
        ));
    }
    if span_sec > HARD_MAX_REF_SEC + 0.05 {
        return Err(format!(
            "Selected audio range is too long ({span_sec:.2}s). Please trim to 30.0s or less (5–15s recommended)."
        ));
    }

    let start_idx = ((start * sample_rate as f32).round() as usize).min(samples.len());
    let end_idx = ((end * sample_rate as f32).round() as usize)
        .max(start_idx)
        .min(samples.len());

    let slice = &samples[start_idx..end_idx];
    if slice.len() < (sample_rate as usize * 3).saturating_sub(240) {
        return Err("Reference audio has fewer than 3 seconds of samples.".to_string());
    }
    if slice.iter().any(|s| !s.is_finite()) {
        return Err("Reference audio contains invalid non-finite samples.".to_string());
    }

    let mean = slice.iter().map(|&s| f64::from(s)).sum::<f64>() / slice.len() as f64;
    let mut out: Vec<f32> = slice.iter().map(|&s| (f64::from(s) - mean) as f32).collect();

    let peak = out.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    if !peak.is_finite() || peak < 1e-4 {
        return Err("Reference audio is silent. Please pick a clip with clear speech.".to_string());
    }

    let gain = (0.92 / peak).min(20.0);
    for s in &mut out {
        *s = (*s * gain).clamp(-1.0, 1.0);
    }

    let actual_dur = out.len() as f32 / sample_rate as f32;
    let fade_len = ((sample_rate as usize) * REF_EDGE_FADE_MS / 1000).min(out.len() / 4);
    if fade_len > 0 {
        for (i, sample) in out.iter_mut().take(fade_len).enumerate() {
            *sample *= (i as f32 + 1.0) / (fade_len as f32 + 1.0);
        }
        let len = out.len();
        for i in 0..fade_len {
            out[len - 1 - i] *= (i as f32 + 1.0) / (fade_len as f32 + 1.0);
        }
    }

    let silence_samples = (sample_rate as usize * REF_TRAILING_SILENCE_MS) / 1000;
    out.resize(out.len() + silence_samples, 0.0);

    Ok((out, actual_dur))
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn write_mono_wav_f32(path: &Path, samples: &[f32], sample_rate: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating voice dir {}: {e}", parent.display()))?;
    }
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer =
        WavWriter::create(path, spec).map_err(|e| format!("Failed creating WAV: {e}"))?;
    for &s in samples {
        let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        writer
            .write_sample(q)
            .map_err(|e| format!("Failed writing WAV sample: {e}"))?;
    }
    writer
        .finalize()
        .map_err(|e| format!("Failed finalizing WAV: {e}"))
}

/// Splits oversized text into safe Qwen3-TTS chunks (`<= QWEN_MAX_CHUNK_CHARS`), leaving
/// normal-length inputs untouched.
#[cfg_attr(not(all(feature = "voice-cloning", not(target_os = "android"))), allow(dead_code))]
pub fn chunk_text_for_qwen(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.chars().count() <= QWEN_MAX_CHUNK_CHARS {
        return vec![trimmed.to_string()];
    }
    crate::documents::sentence_split::split_sentences_with_max_chars(
        trimmed,
        QWEN_MAX_CHUNK_CHARS,
    )
}

/// Stitches synthesized Qwen3-TTS chunks cleanly with brief inter-chunk silence, leaving
/// single-chunk outputs untouched.
#[cfg_attr(not(all(feature = "voice-cloning", not(target_os = "android"))), allow(dead_code))]
pub fn stitch_qwen_chunks(mut chunks: Vec<Vec<f32>>, sample_rate: u32) -> Vec<f32> {
    if chunks.is_empty() {
        return Vec::new();
    }
    if chunks.len() == 1 {
        return chunks.pop().unwrap_or_default();
    }

    let gap_samples = (sample_rate.max(8000) as usize * QWEN_INTER_CHUNK_SILENCE_MS) / 1000;
    let mut out = Vec::new();
    for chunk in chunks {
        let cleaned = crate::tts::pauses::trim_and_fade(&chunk, sample_rate);
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() && gap_samples > 0 {
            out.resize(out.len() + gap_samples, 0.0);
        }
        out.extend_from_slice(&cleaned);
    }
    out
}

#[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
fn resample_linear(input: &[f32], from_sr: u32, to_sr: u32) -> Vec<f32> {
    if input.is_empty() || from_sr == 0 || from_sr == to_sr {
        return input.to_vec();
    }
    let ratio = f64::from(to_sr) / f64::from(from_sr);
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = (i as f64) / ratio;
        let idx = (src_pos.floor() as usize).min(input.len() - 1);
        let next = (idx + 1).min(input.len() - 1);
        let frac = (src_pos - idx as f64) as f32;
        out.push(input[idx] * (1.0 - frac) + input[next] * frac);
    }
    out
}

/// Headless real-model fixtures for ignored tests. Set `BOOKREADER_QWEN_TEST_MODEL_DIR` to a
/// downloaded Qwen3-TTS Base directory and `BOOKREADER_QWEN_TEST_REF_WAV` to a 3-30 s mono
/// reference clip. The directory holds the 0.6B model unless `BOOKREADER_QWEN_TEST_VARIANT=1.7b`.
#[cfg(all(test, feature = "voice-cloning", not(target_os = "android")))]
pub(crate) mod test_support {
    use super::*;
    use std::path::PathBuf;

    pub(crate) const TEST_VOICE_ID: &str = "clone_perftest";

    /// The model variant held in `BOOKREADER_QWEN_TEST_MODEL_DIR`.
    pub(crate) fn test_variant() -> QwenModelVariant {
        match std::env::var("BOOKREADER_QWEN_TEST_VARIANT").as_deref() {
            Ok("1.7b" | "1.7B") => QwenModelVariant::Quality1_7B,
            _ => QwenModelVariant::Fast0_6B,
        }
    }

    /// ICL voice metadata when `BOOKREADER_QWEN_TEST_REF_TEXT` holds the clip's transcript,
    /// otherwise `None` (X-Vector cloning).
    pub(crate) fn test_voice_meta() -> Option<ClonedVoiceMeta> {
        let ref_text = std::env::var("BOOKREADER_QWEN_TEST_REF_TEXT").ok()?;
        Some(ClonedVoiceMeta {
            voice_id: TEST_VOICE_ID.to_string(),
            name: "Perf test".to_string(),
            description: String::new(),
            ref_text: Some(ref_text),
            icl_mode: true,
            duration_sec: 0.0,
            created_at: 0,
        })
    }

    /// Builds throwaway `AppPaths` whose `test_variant()` model dir links to the real model and
    /// whose cloned voice `TEST_VOICE_ID` uses the reference clip. Returns `None` when unconfigured.
    pub(crate) fn real_model_paths(tag: &str) -> Option<(AppPaths, PathBuf)> {
        let model_dir = PathBuf::from(std::env::var_os("BOOKREADER_QWEN_TEST_MODEL_DIR")?);
        let ref_wav = PathBuf::from(std::env::var_os("BOOKREADER_QWEN_TEST_REF_WAV")?);
        let root = std::env::temp_dir().join(format!(
            "bookreader-qwen-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let paths = AppPaths::from_roots(root.join("appdata"), root.join("data")).ok()?;
        let target = paths.qwen_model_dir(test_variant()).to_path_buf();
        for entry in std::fs::read_dir(&model_dir).ok()? {
            let entry = entry.ok()?;
            link_or_copy(&entry.path(), &target.join(entry.file_name()))?;
        }
        std::fs::copy(&ref_wav, paths.cloned_voice_ref_wav_path(TEST_VOICE_ID).ok()?).ok()?;
        Some((paths, root))
    }

    fn link_or_copy(src: &Path, dst: &Path) -> Option<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).ok()
        }
        #[cfg(not(unix))]
        {
            if src.is_dir() {
                std::fs::create_dir_all(dst).ok()?;
                for entry in std::fs::read_dir(src).ok()? {
                    let entry = entry.ok()?;
                    link_or_copy(&entry.path(), &dst.join(entry.file_name()))?;
                }
                Some(())
            } else {
                std::fs::copy(src, dst).ok().map(|_| ())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_worker_plan_respects_backend_vram_and_sentence_count() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let per = 3 * GIB;
        // Every backend defaults to one instance, even with plenty of free VRAM.
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(64 * GIB), per, None, 100), 1);
        // An override is limited by what fits after the reserve.
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(16 * GIB), per, Some(3), 100), 3);
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(5 * GIB), per, Some(3), 100), 2);
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(4 * GIB), per, Some(3), 100), 1);
        // Unknown free VRAM never risks an extra CUDA instance, even when overridden.
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, None, per, Some(4), 100), 1);
        // Override raises CUDA up to the hard cap, still VRAM gated.
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(64 * GIB), per, Some(9), 100), 4);
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(8 * GIB), per, Some(4), 100), 3);
        // Short exports do not pay for extra model loads.
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(64 * GIB), per, Some(4), 7), 1);
        assert_eq!(plan_export_worker_count(QwenAccel::Cuda, Some(64 * GIB), per, Some(4), 8), 2);
        // CPU/Metal are not VRAM gated, so an explicit override is honoured.
        assert_eq!(plan_export_worker_count(QwenAccel::Cpu, None, per, None, 100), 1);
        assert_eq!(plan_export_worker_count(QwenAccel::Metal, None, per, None, 100), 1);
        assert_eq!(plan_export_worker_count(QwenAccel::Cpu, None, per, Some(2), 100), 2);
    }

    #[test]
    fn export_worker_override_parsing() {
        assert_eq!(parse_export_workers_override(None), None);
        assert_eq!(parse_export_workers_override(Some("")), None);
        assert_eq!(parse_export_workers_override(Some("0")), None);
        assert_eq!(parse_export_workers_override(Some("abc")), None);
        assert_eq!(parse_export_workers_override(Some(" 2 ")), Some(2));
        assert_eq!(parse_export_workers_override(Some("12")), Some(QWEN_EXPORT_MAX_WORKERS));
    }

    #[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
    #[test]
    #[ignore = "needs BOOKREADER_QWEN_TEST_MODEL_DIR and BOOKREADER_QWEN_TEST_REF_WAV"]
    fn export_worker_matches_shared_engine_output() {
        use test_support::{TEST_VOICE_ID, real_model_paths, test_variant, test_voice_meta};
        let Some((paths, root)) = real_model_paths("worker-identity") else {
            panic!("set BOOKREADER_QWEN_TEST_MODEL_DIR and BOOKREADER_QWEN_TEST_REF_WAV");
        };
        let variant = test_variant();
        let engine = QwenCloneEngine::new();
        let text = "The quick brown fox jumps over the lazy dog.";
        let meta = test_voice_meta();

        qwen_tts::nn::mt_rng::set_seed(1234);
        let primary = engine
            .synthesize(&paths, variant, AppLanguage::En, text, TEST_VOICE_ID, meta.as_ref())
            .unwrap();
        assert!(engine.plan_export_workers(&paths, variant, 100).unwrap() >= 1);

        // The worker loads the prompt the primary saved, on its own device instance.
        let mut worker = engine.spawn_export_worker(&paths, variant).unwrap();
        qwen_tts::nn::mt_rng::set_seed(1234);
        let from_worker = worker
            .synthesize(&paths, AppLanguage::En, text, TEST_VOICE_ID, meta.as_ref())
            .unwrap();
        let _ = std::fs::remove_dir_all(root);

        assert!(!primary.is_empty());
        assert_eq!(primary.len(), from_worker.len());
        let max_diff = primary
            .iter()
            .zip(&from_worker)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 1e-4, "max sample difference {max_diff}");
    }

    fn sine_wave(secs: f32, sr: u32, amp: f32, dc: f32) -> Vec<f32> {
        let n = (secs * sr as f32) as usize;
        (0..n)
            .map(|i| dc + amp * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / sr as f32).sin())
            .collect()
    }

    #[test]
    fn rejects_short_silent_and_overlong_reference_clips() {
        let short = sine_wave(2.0, QWEN_SAMPLE_RATE, 0.4, 0.0);
        assert!(slice_and_normalize_reference(&short, QWEN_SAMPLE_RATE, None, None).is_err());

        let silent = vec![0.0f32; QWEN_SAMPLE_RATE as usize * 5];
        assert!(slice_and_normalize_reference(&silent, QWEN_SAMPLE_RATE, None, None).is_err());

        let long = sine_wave(35.0, QWEN_SAMPLE_RATE, 0.4, 0.0);
        assert!(
            slice_and_normalize_reference(&long, QWEN_SAMPLE_RATE, Some(0.0), Some(32.0)).is_err()
        );
    }

    #[test]
    fn slices_removes_dc_and_normalizes_valid_clip() {
        let clip = sine_wave(14.0, QWEN_SAMPLE_RATE, 0.2, 0.15);
        let (out, dur) =
            slice_and_normalize_reference(&clip, QWEN_SAMPLE_RATE, Some(1.0), Some(7.5)).unwrap();
        assert!((dur - 6.5).abs() < 0.05);
        let pad_len = (QWEN_SAMPLE_RATE as usize * REF_TRAILING_SILENCE_MS) / 1000;
        assert_eq!(out.len(), (6.5 * QWEN_SAMPLE_RATE as f32) as usize + pad_len);
        assert!(out[out.len() - pad_len..].iter().all(|&s| s == 0.0));
        let speech = &out[..out.len() - pad_len];
        let mean: f32 = speech.iter().sum::<f32>() / speech.len() as f32;
        let peak = speech.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(mean.abs() < 1e-3);
        assert!((peak - 0.92).abs() < 0.02);
    }

    #[test]
    fn classifies_clip_durations_accurately() {
        assert_eq!(classify_clip_duration(1.8).0, "too_short");
        assert_eq!(classify_clip_duration(12.5).0, "optimal");
        assert_eq!(classify_clip_duration(12.5).1, 0.0);
        assert!((classify_clip_duration(12.5).2 - 12.5).abs() < 1e-4);
        assert_eq!(classify_clip_duration(18.0).0, "optimal");
        assert!((classify_clip_duration(18.0).2 - 18.0).abs() < 1e-4);
        let (status, start, end, _) = classify_clip_duration(45.0);
        assert_eq!(status, "will_trim");
        assert_eq!((start, end), (0.0, 15.0));
    }

    #[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
    #[test]
    fn metadata_and_eviction_do_not_block_while_engine_mutex_is_held() {
        let engine = QwenCloneEngine::new();
        let _busy_guard = engine.inner.lock().unwrap();

        assert!(!engine.is_loaded());
        assert_eq!(engine.loaded_variant(), None);
        assert!(!engine.is_variant_loaded(QwenModelVariant::Fast0_6B));
        assert!(!engine.is_variant_loaded(QwenModelVariant::Quality1_7B));
        let label = engine.device_label();
        assert!(!label.is_empty());

        engine.evict_cached_voice("clone_abc123");
        let pending = engine.pending_evictions.lock().unwrap();
        assert!(pending.contains("clone_abc123"));
    }

    #[test]
    fn chunks_oversized_text_and_keeps_short_text_intact() {
        assert!(chunk_text_for_qwen("   ").is_empty());

        let short = "First sentence. Second sentence.";
        assert_eq!(chunk_text_for_qwen(short), vec![short.to_string()]);

        let long = std::iter::repeat_n("narration", 50)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(long.chars().count() > QWEN_MAX_CHUNK_CHARS);
        let chunks = chunk_text_for_qwen(&long);
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= QWEN_MAX_CHUNK_CHARS));
        assert_eq!(chunks.join(" "), long);
    }

    #[test]
    fn stitches_qwen_chunks_with_silence_and_leaves_single_chunk_untouched() {
        assert!(stitch_qwen_chunks(Vec::new(), QWEN_SAMPLE_RATE).is_empty());

        let single = vec![0.12_f32, -0.34, 0.56];
        assert_eq!(
            stitch_qwen_chunks(vec![single.clone()], QWEN_SAMPLE_RATE),
            single
        );

        let a = sine_wave(0.25, QWEN_SAMPLE_RATE, 0.3, 0.0);
        let b = sine_wave(0.25, QWEN_SAMPLE_RATE, 0.3, 0.0);
        let stitched = stitch_qwen_chunks(vec![a.clone(), b.clone()], QWEN_SAMPLE_RATE);
        let gap_len = (QWEN_SAMPLE_RATE as usize * QWEN_INTER_CHUNK_SILENCE_MS) / 1000;
        assert!(stitched.len() > a.len() + gap_len);
    }
}
