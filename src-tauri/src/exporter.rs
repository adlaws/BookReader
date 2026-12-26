//! Background streaming audio exporter (WAV & MP3) with progress, ETA, cancel, and sleep prevention.

use crate::models::{
    AppLanguage, ClonedVoiceMeta, ExportChapter, ExportFormat, ExportProgressEvent, ExportRequest,
    ExportScope, PauseSettings, QwenModelVariant, SentenceItem,
};
use crate::ordered_pool::{OrderedPool, PoolWorker};
use crate::paths::AppPaths;
use crate::storage::Storage;
use crate::text_pipeline::TextPipeline;
use crate::tts::audio::MODEL_SAMPLE_RATE;
use crate::tts::context_merge::{PlannedSentence, plan_all_groups, plan_group, synthesize_group};
use crate::tts::engine::PhononEngine;
use crate::tts::pauses::compute_trailing_pause_ms;
use crate::tts::wsola::WsolaStretcher;
use mp3lame_encoder::{Bitrate, Builder as LameBuilder, FlushNoGap, MonoPcm, Quality};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;
use tauri::{AppHandle, Emitter};

struct ActiveExport {
    job_id: String,
    voice_id: String,
    cancel: Arc<AtomicBool>,
    latest: ExportProgressEvent,
}

/// Manages background audio export jobs (one export at a time to keep CPU/RAM clean).
pub struct ExportManager {
    storage: Arc<Storage>,
    engine: Arc<PhononEngine>,
    active: Arc<Mutex<Option<ActiveExport>>>,
}

impl ExportManager {
    pub fn new(storage: Arc<Storage>, engine: Arc<PhononEngine>) -> Self {
        Self {
            storage,
            engine,
            active: Arc::new(Mutex::new(None)),
        }
    }

    pub fn current_progress(&self) -> Option<ExportProgressEvent> {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .map(|a| a.latest.clone())
    }

    pub fn is_active(&self) -> bool {
        self.active.lock().unwrap().as_ref().is_some_and(|existing| {
            matches!(
                existing.latest.status.as_str(),
                "preparing" | "running" | "finalizing"
            )
        })
    }

    pub fn is_exporting_voice(&self, voice_id: &str) -> bool {
        self.active.lock().unwrap().as_ref().is_some_and(|existing| {
            existing.voice_id == voice_id
                && matches!(
                    existing.latest.status.as_str(),
                    "preparing" | "running" | "finalizing"
                )
        })
    }

    pub fn is_exporting_cloned_voice(&self) -> bool {
        is_exporting_cloned_voice_in(&self.active)
    }

    pub fn is_exporting_phonon(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|existing| {
                !AppPaths::is_cloned_voice_id(&existing.voice_id)
                    && AppPaths::parse_pocket_voice_id(&existing.voice_id).is_none()
                    && matches!(
                        existing.latest.status.as_str(),
                        "preparing" | "running" | "finalizing"
                    )
            })
    }

    pub fn is_exporting_pocket(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|existing| {
                AppPaths::parse_pocket_voice_id(&existing.voice_id).is_some()
                    && matches!(
                        existing.latest.status.as_str(),
                        "preparing" | "running" | "finalizing"
                    )
            })
    }

    pub fn cancel(&self) -> Result<(), String> {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = guard.as_ref() {
            job.cancel.store(true, Ordering::Release);
            Ok(())
        } else {
            Err("No export job is currently running".to_string())
        }
    }

    pub fn start_export(&self, app: AppHandle, req: ExportRequest) -> Result<String, String> {
        if req.sentences.is_empty() {
            return Err("No sentences available to export".to_string());
        }

        let (start, end) = match req.scope {
            ExportScope::EntireBook | ExportScope::Chapters => (0, req.sentences.len() - 1),
            ExportScope::Range => {
                let s = req.start_sentence.min(req.sentences.len() - 1);
                let e = req.end_sentence.clamp(s, req.sentences.len() - 1);
                (s, e)
            }
        };
        let split = req.scope == ExportScope::Chapters;
        if split && req.output_path.trim().starts_with("content://") {
            return Err(
                "Chapter-by-chapter export needs a folder on this device; choose a regular file location"
                    .to_string(),
            );
        }
        let mut segments = plan_chapter_segments(&req.chapters, start, end, &req.book_title);
        if split && segments.is_empty() {
            segments.push(ChapterSegment {
                title: req.book_title.clone(),
                start: 0,
                level: 1,
            });
        }

        let slice: Vec<SentenceItem> = req.sentences[start..=end].to_vec();
        let total = slice.len();
        let job_id = uuid::Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));

        let initial = ExportProgressEvent {
            job_id: job_id.clone(),
            book_title: req.book_title.clone(),
            format: req.format,
            status: "preparing".to_string(),
            completed_sentences: 0,
            total_sentences: total,
            percent: 0.0,
            elapsed_sec: 0.0,
            eta_sec: None,
            realtime_factor: 0.0,
            bytes_written: 0,
            output_path: req.output_path.clone(),
            error: None,
        };

        {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.as_ref()
                && matches!(
                    existing.latest.status.as_str(),
                    "preparing" | "running" | "finalizing"
                )
            {
                return Err("Another audio export is already in progress".to_string());
            }
            *guard = Some(ActiveExport {
                job_id: job_id.clone(),
                voice_id: req.voice_id.clone(),
                cancel: Arc::clone(&cancel),
                latest: initial.clone(),
            });
        }
        let _ = app.emit("export:progress", &initial);

        let storage = Arc::clone(&self.storage);
        let engine = Arc::clone(&self.engine);
        let active_ref = Arc::clone(&self.active);
        let ret_job_id = job_id.clone();
        let worker_app = app.clone();

        if let Err(e) = std::thread::Builder::new()
            .name("bookreader-export".to_string())
            .spawn(move || {
                run_export_worker(
                    worker_app, storage, engine, active_ref, job_id, cancel, req, slice, segments,
                );
            })
        {
            let mut err_evt = initial;
            err_evt.status = "error".to_string();
            err_evt.error = Some(format!("Failed starting export thread: {e}"));
            if let Some(slot) = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                && slot.job_id == ret_job_id
            {
                slot.latest = err_evt.clone();
            }
            let _ = app.emit("export:progress", &err_evt);
            return Err(format!("Failed starting export thread: {e}"));
        }

        Ok(ret_job_id)
    }
}

fn is_exporting_cloned_voice_in(active: &Mutex<Option<ActiveExport>>) -> bool {
    active.lock().unwrap().as_ref().is_some_and(|existing| {
        AppPaths::is_cloned_voice_id(&existing.voice_id)
            && matches!(
                existing.latest.status.as_str(),
                "preparing" | "running" | "finalizing"
            )
    })
}

fn maybe_unload_qwen_if_unused(
    storage: &Storage,
    engine: &PhononEngine,
    active: &Mutex<Option<ActiveExport>>,
) {
    if !AppPaths::is_cloned_voice_id(&storage.settings().voice_id)
        && !is_exporting_cloned_voice_in(active)
    {
        engine.unload_qwen();
    }
}

struct ExportWorkerGuard {
    app: AppHandle,
    storage: Arc<Storage>,
    engine: Arc<PhononEngine>,
    active_ref: Arc<Mutex<Option<ActiveExport>>>,
    job_id: String,
    was_cloned_export: bool,
}

impl Drop for ExportWorkerGuard {
    fn drop(&mut self) {
        let mut fallback_evt: Option<ExportProgressEvent> = None;
        if let Some(slot) = self
            .active_ref
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            && slot.job_id == self.job_id
            && matches!(
                slot.latest.status.as_str(),
                "preparing" | "running" | "finalizing"
            )
        {
            slot.latest.status = "error".to_string();
            slot.latest.error = Some("Audio export terminated unexpectedly".to_string());
            fallback_evt = Some(slot.latest.clone());
        }
        if let Some(evt) = fallback_evt {
            let _ = self.app.emit("export:progress", &evt);
        }
        if self.was_cloned_export {
            maybe_unload_qwen_if_unused(&self.storage, &self.engine, &self.active_ref);
        }
    }
}

/// Wall-clock breakdown of a cloned-voice export, logged once on completion.
#[derive(Default)]
struct CloneExportTimings {
    workers: usize,
    synth_secs: f64,
    writer_wait_secs: f64,
    post_secs: f64,
    encode_secs: f64,
}

impl CloneExportTimings {
    fn log_summary(&self, sentences: usize, wall_secs: f64, audio_secs: f64) {
        tracing::info!(
            workers = self.workers,
            sentences,
            wall_secs = format!("{wall_secs:.2}"),
            audio_secs = format!("{audio_secs:.2}"),
            realtime_factor = format!("{:.3}", audio_secs / wall_secs.max(0.001)),
            synth_secs_total = format!("{:.2}", self.synth_secs),
            writer_wait_secs = format!("{:.2}", self.writer_wait_secs),
            post_process_secs = format!("{:.2}", self.post_secs),
            encode_secs = format!("{:.2}", self.encode_secs),
            "Cloned voice export timing summary"
        );
    }
}

/// A sentence ready for the writer: final post-processed PCM plus the sentence whose
/// flags drive the trailing pause.
pub(crate) struct PreparedSentence {
    pause_sent: SentenceItem,
    speech: Vec<f32>,
    synth_secs: f64,
    post_secs: f64,
}

/// Synthesizes one planned group (short neighbouring sentences are read together, see
/// [`synthesize_group`]) and applies per-sentence WSOLA. Group timings land on the first entry.
fn prepare_group(
    group: Vec<PlannedSentence>,
    pauses: &PauseSettings,
    stretcher: &WsolaStretcher,
    speed: f32,
    synth: &mut dyn FnMut(&str) -> Result<Vec<f32>, String>,
) -> Result<Vec<PreparedSentence>, String> {
    let started = Instant::now();
    let mut synth_secs = 0.0;
    let pieces = synthesize_group(group, pauses, &mut |text| {
        let synth_started = Instant::now();
        let raw = synth(text);
        synth_secs += synth_started.elapsed().as_secs_f64();
        raw
    })?;
    let mut prepared: Vec<PreparedSentence> = pieces
        .into_iter()
        .map(|piece| PreparedSentence {
            speech: if piece.pcm.is_empty() {
                Vec::new()
            } else {
                stretcher.stretch(&piece.pcm, speed).0
            },
            pause_sent: piece.pause_sent,
            synth_secs: 0.0,
            post_secs: 0.0,
        })
        .collect();
    if let Some(first) = prepared.first_mut() {
        first.synth_secs = synth_secs;
        first.post_secs = (started.elapsed().as_secs_f64() - synth_secs).max(0.0);
    }
    Ok(prepared)
}

/// Sentence groups a single synthesis worker may claim ahead of the writer; bounds buffered PCM.
const CLONED_EXPORT_LOOKAHEAD_PER_WORKER: usize = 4;

/// Everything cloned-voice synthesis workers need, independent of the Tauri app.
pub(crate) struct ClonedExportJob {
    pub(crate) engine: Arc<PhononEngine>,
    pub(crate) paths: AppPaths,
    pub(crate) sentences: Arc<Vec<SentenceItem>>,
    pub(crate) pipeline: TextPipeline,
    pub(crate) pauses: PauseSettings,
    pub(crate) speed: f32,
    pub(crate) language: AppLanguage,
    pub(crate) variant: QwenModelVariant,
    pub(crate) voice_meta: Option<ClonedVoiceMeta>,
    pub(crate) voice_id: String,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl ClonedExportJob {
    fn shared_synth(&self, text: &str) -> Result<Vec<f32>, String> {
        self.engine.synthesize(
            &self.paths,
            self.language,
            self.variant,
            self.voice_meta.as_ref(),
            text,
            &self.voice_id,
        )
    }

    /// Worker 0: synthesizes on the shared engine (locked per synthesis call).
    fn run_shared_worker(
        &self,
        groups: &[Vec<PlannedSentence>],
        worker: &PoolWorker<Vec<PreparedSentence>>,
    ) {
        let stretcher = WsolaStretcher::new(MODEL_SAMPLE_RATE);
        while !self.cancel.load(Ordering::Acquire)
            && let Some(idx) = worker.claim()
        {
            let done = worker.complete(idx, || {
                prepare_group(
                    groups[idx].clone(),
                    &self.pauses,
                    &stretcher,
                    self.speed,
                    &mut |text| self.shared_synth(text),
                )
            });
            if !done {
                break;
            }
        }
    }

    /// Workers 1..N: load a private Qwen3-TTS instance, then synthesize concurrently with
    /// worker 0. A load failure retires the worker; a synthesis failure retries that text on
    /// the shared engine and then retires the worker, releasing its memory.
    fn run_extra_worker(
        &self,
        worker_index: usize,
        groups: &[Vec<PlannedSentence>],
        worker: &PoolWorker<Vec<PreparedSentence>>,
    ) {
        let load_started = Instant::now();
        let mut instance = match self
            .engine
            .qwen()
            .spawn_export_worker(&self.paths, self.variant)
        {
            Ok(instance) => instance,
            Err(err) => {
                tracing::warn!(worker_index, error = %err, "Qwen3-TTS export worker failed to load; continuing without it");
                return;
            }
        };
        tracing::info!(
            worker_index,
            device = instance.device_label(),
            load_secs = format!("{:.2}", load_started.elapsed().as_secs_f64()),
            "Qwen3-TTS export worker ready"
        );
        let stretcher = WsolaStretcher::new(MODEL_SAMPLE_RATE);
        while !self.cancel.load(Ordering::Acquire)
            && let Some(idx) = worker.claim()
        {
            let mut failed = false;
            let done = worker.complete(idx, || {
                prepare_group(
                    groups[idx].clone(),
                    &self.pauses,
                    &stretcher,
                    self.speed,
                    &mut |text| {
                        instance
                            .synthesize(
                                &self.paths,
                                self.language,
                                text,
                                &self.voice_id,
                                self.voice_meta.as_ref(),
                            )
                            .or_else(|err| {
                                tracing::warn!(worker_index, error = %err, "Qwen3-TTS export worker failed; retrying sentence on the shared engine and retiring worker");
                                failed = true;
                                self.shared_synth(text)
                            })
                    },
                )
            });
            if !done || failed {
                break;
            }
        }
    }

    /// Starts `workers` synthesis threads (worker 0 on the shared engine) and returns the
    /// pool that yields each sentence group's prepared sentences in order.
    pub(crate) fn start(self: Arc<Self>, workers: usize) -> OrderedPool<Vec<PreparedSentence>> {
        let workers = workers.max(1);
        let groups = Arc::new(plan_all_groups(&self.sentences, &self.pipeline));
        let (pool, worker) =
            OrderedPool::new(groups.len(), workers * CLONED_EXPORT_LOOKAHEAD_PER_WORKER);
        for worker_index in 0..workers {
            let job = Arc::clone(&self);
            let groups = Arc::clone(&groups);
            let worker = worker.clone();
            thread::spawn(move || {
                if worker_index == 0 {
                    job.run_shared_worker(&groups, &worker);
                } else {
                    job.run_extra_worker(worker_index, &groups, &worker);
                }
            });
        }
        pool
    }
}

#[allow(clippy::too_many_arguments)]
fn run_export_worker(
    app: AppHandle,
    storage: Arc<Storage>,
    engine: Arc<PhononEngine>,
    active_ref: Arc<Mutex<Option<ActiveExport>>>,
    job_id: String,
    cancel: Arc<AtomicBool>,
    req: ExportRequest,
    sentences: Vec<SentenceItem>,
    segments: Vec<ChapterSegment>,
) {
    let _guard = ExportWorkerGuard {
        app: app.clone(),
        storage: Arc::clone(&storage),
        engine: Arc::clone(&engine),
        active_ref: Arc::clone(&active_ref),
        job_id: job_id.clone(),
        was_cloned_export: AppPaths::is_cloned_voice_id(&req.voice_id),
    };
    run_export_worker_inner(
        app,
        storage,
        engine,
        active_ref,
        job_id,
        cancel,
        req,
        sentences,
        segments,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_export_worker_inner(
    app: AppHandle,
    storage: Arc<Storage>,
    engine: Arc<PhononEngine>,
    active_ref: Arc<Mutex<Option<ActiveExport>>>,
    job_id: String,
    cancel: Arc<AtomicBool>,
    req: ExportRequest,
    sentences: Vec<SentenceItem>,
    segments: Vec<ChapterSegment>,
) {
    let _sleep_guard = SleepInhibitor::acquire();
    let started = Instant::now();
    let total = sentences.len();
    let split = req.scope == ExportScope::Chapters;
    let chapter_paths: Vec<String> = if split {
        segments
            .iter()
            .enumerate()
            .map(|(i, seg)| {
                chapter_output_path(&req.output_path, req.format, i + 1, segments.len(), &seg.title)
            })
            .collect()
    } else {
        Vec::new()
    };
    // "Open folder" only needs a path inside the output directory.
    let progress_output_path = chapter_paths
        .first()
        .cloned()
        .unwrap_or_else(|| req.output_path.clone());

    let emit_state = |status: &str,
                      done: usize,
                      eta: Option<f64>,
                      rt: f64,
                      bytes: u64,
                      error: Option<String>| {
        let pct = if total == 0 {
            100.0
        } else {
            ((done as f32 / total as f32) * 100.0).min(100.0)
        };
        let evt = ExportProgressEvent {
            job_id: job_id.clone(),
            book_title: req.book_title.clone(),
            format: req.format,
            status: status.to_string(),
            completed_sentences: done,
            total_sentences: total,
            percent: pct,
            elapsed_sec: started.elapsed().as_secs_f64(),
            eta_sec: eta,
            realtime_factor: rt,
            bytes_written: bytes,
            output_path: progress_output_path.clone(),
            error,
        };
        if let Some(slot) = active_ref.lock().unwrap().as_mut()
            && slot.job_id == job_id
        {
            slot.latest = evt.clone();
        }
        let _ = app.emit("export:progress", &evt);
    };

    let settings = storage.settings();
    let qwen_variant = settings.qwen_model_variant;
    let export_lang = AppPaths::parse_pocket_voice_id(&req.voice_id)
        .map(|(l, _)| l)
        .unwrap_or(settings.tts_language);
    let cloned_meta = AppPaths::is_cloned_voice_id(&req.voice_id)
        .then(|| storage.get_cloned_voice(&req.voice_id))
        .flatten();

    if let Err(err) = engine.ensure_engine_for_voice(storage.paths(), qwen_variant, &req.voice_id) {
        emit_state("error", 0, None, 0.0, 0, Some(err));
        return;
    }

    let data_dir = storage.paths().data_dir.clone();
    let segments = match (split, req.format) {
        (true, _) => segments,
        (false, ExportFormat::Mp3) => limit_chapter_markers(segments),
        (false, ExportFormat::Wav) => Vec::new(),
    };
    let mut output: Option<ExportOutput> = None;
    if !split {
        match ExportOutput::open(
            &req,
            &req.output_path,
            &data_dir,
            &job_id,
            TrackTags::book(&req.book_title),
            segments.iter().map(|s| s.title.clone()).collect(),
        ) {
            Ok(out) => output = Some(out),
            Err(err) => {
                emit_state("error", 0, None, 0.0, 0, Some(err));
                return;
            }
        }
    }

    let pipeline = TextPipeline::compile(
        &settings.sanitizer,
        &storage.ignore_rules(),
        &storage.pronunciations(),
    );
    let stretcher = WsolaStretcher::new(MODEL_SAMPLE_RATE);
    let speed = if req.speed.is_finite() {
        req.speed.clamp(0.5, 3.0)
    } else {
        1.0
    };
    let mut total_audio_samples: u64 = 0;
    let mut timings = CloneExportTimings {
        workers: 1,
        ..Default::default()
    };

    let mut cloned_pool = if AppPaths::is_cloned_voice_id(&req.voice_id) {
        let workers = engine
            .qwen()
            .plan_export_workers(storage.paths(), qwen_variant, sentences.len())
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "Could not plan Qwen3-TTS export workers; using one");
                1
            });
        timings.workers = workers;
        let job = Arc::new(ClonedExportJob {
            engine: Arc::clone(&engine),
            paths: storage.paths().clone(),
            sentences: Arc::new(sentences.clone()),
            pipeline: pipeline.clone(),
            pauses: settings.pauses.clone(),
            speed,
            language: export_lang,
            variant: qwen_variant,
            voice_meta: cloned_meta.clone(),
            voice_id: req.voice_id.clone(),
            cancel: Arc::clone(&cancel),
        });
        Some(job.start(workers))
    } else {
        None
    };
    let is_cloned_export = cloned_pool.is_some();

    let mut finished_bytes: u64 = 0;
    let mut next_segment = 0usize;
    let mut pending: VecDeque<PreparedSentence> = VecDeque::new();
    let result = (|| -> Result<(), ExportStop> {
        for idx in 0..total {
            if cancel.load(Ordering::Acquire) {
                return Err(ExportStop::Cancelled(idx));
            }

            if segments.get(next_segment).is_some_and(|seg| seg.start == idx) {
                if split {
                    if let Some(done) = output.take() {
                        finished_bytes += done.finish().map_err(|e| ExportStop::Failed(idx, e))?;
                    }
                    let seg = &segments[next_segment];
                    let tags = TrackTags {
                        title: seg.title.clone(),
                        album: req.book_title.clone(),
                        track: Some((next_segment + 1, segments.len())),
                    };
                    let part_id = format!("{job_id}-{}", next_segment + 1);
                    let opened = ExportOutput::open(
                        &req,
                        &chapter_paths[next_segment],
                        &data_dir,
                        &part_id,
                        tags,
                        Vec::new(),
                    )
                    .map_err(|e| ExportStop::Failed(idx, e))?;
                    output = Some(opened);
                } else if let Some(out) = output.as_mut() {
                    out.sink.begin_chapter();
                }
                next_segment += 1;
            }
            let Some(out) = output.as_mut() else {
                return Err(ExportStop::Failed(idx, "Export output was not opened".to_string()));
            };

            if pending.is_empty() {
                let group = if let Some(pool) = cloned_pool.as_mut() {
                    let wait_started = Instant::now();
                    let next = pool.next();
                    timings.writer_wait_secs += wait_started.elapsed().as_secs_f64();
                    match next {
                        Some(result) => result,
                        None if cancel.load(Ordering::Acquire) => {
                            return Err(ExportStop::Cancelled(idx));
                        }
                        None => {
                            Err("Cloned voice synthesis workers stopped unexpectedly".to_string())
                        }
                    }
                } else {
                    prepare_group(
                        plan_group(&sentences, &pipeline, idx, |_| true),
                        &settings.pauses,
                        &stretcher,
                        speed,
                        &mut |text| {
                            engine.synthesize(
                                storage.paths(),
                                export_lang,
                                qwen_variant,
                                cloned_meta.as_ref(),
                                text,
                                &req.voice_id,
                            )
                        },
                    )
                };
                pending.extend(group.map_err(|e| ExportStop::Failed(idx, e))?);
            }
            let Some(PreparedSentence {
                pause_sent,
                speech: speech_pcm,
                synth_secs,
                post_secs,
            }) = pending.pop_front()
            else {
                return Err(ExportStop::Failed(
                    idx,
                    "Sentence synthesis produced no result".to_string(),
                ));
            };
            timings.synth_secs += synth_secs;
            timings.post_secs += post_secs;

            let encode_started = Instant::now();
            out.sink
                .write_f32_chunk(&speech_pcm)
                .map_err(|e| ExportStop::Failed(idx, e))?;
            total_audio_samples += speech_pcm.len() as u64;

            let pause_ms = compute_trailing_pause_ms(&pause_sent, &settings.pauses, speed);
            let pause_samples = ((MODEL_SAMPLE_RATE as u64 * pause_ms as u64) / 1000) as usize;
            if pause_samples > 0 {
                out.sink
                    .write_silence(pause_samples)
                    .map_err(|e| ExportStop::Failed(idx, e))?;
                total_audio_samples += pause_samples as u64;
            }
            timings.encode_secs += encode_started.elapsed().as_secs_f64();

            let done = idx + 1;
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let audio_sec = total_audio_samples as f64 / MODEL_SAMPLE_RATE as f64;
            let rt = audio_sec / elapsed;
            let avg_per_sent = elapsed / done as f64;
            let eta = if done < total {
                Some(avg_per_sent * (total - done) as f64)
            } else {
                Some(0.0)
            };
            let bytes = finished_bytes + out.working_bytes();
            emit_state("running", done, eta, rt, bytes, None);
        }
        Ok(())
    })();

    if let Err(stop) = result {
        if let Some(out) = output.take() {
            out.abort();
        }
        match stop {
            ExportStop::Cancelled(idx) => emit_state("cancelled", idx, None, 0.0, 0, None),
            ExportStop::Failed(idx, err) => emit_state("error", idx, None, 0.0, 0, Some(err)),
        }
        return;
    }

    emit_state("finalizing", total, Some(0.0), 0.0, 0, None);
    let final_bytes = match output.take().map(ExportOutput::finish).transpose() {
        Ok(bytes) => finished_bytes + bytes.unwrap_or(0),
        Err(err) => {
            emit_state("error", total, None, 0.0, 0, Some(err));
            return;
        }
    };

    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let audio_sec = total_audio_samples as f64 / MODEL_SAMPLE_RATE as f64;
    if is_cloned_export {
        timings.log_summary(total, elapsed, audio_sec);
    }
    emit_state(
        "completed",
        total,
        Some(0.0),
        audio_sec / elapsed,
        final_bytes,
        None,
    );
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExportDestination {
    ContentUri {
        uri: String,
        staging_path: PathBuf,
    },
    Filesystem {
        final_path: PathBuf,
        tmp_path: PathBuf,
    },
}

impl ExportDestination {
    pub(crate) fn working_path(&self) -> &Path {
        match self {
            Self::ContentUri { staging_path, .. } => staging_path,
            Self::Filesystem { tmp_path, .. } => tmp_path,
        }
    }

    /// Moves the finished working file to its destination, returning the final size in bytes.
    fn finalize(self) -> Result<u64, String> {
        match self {
            Self::Filesystem {
                final_path,
                tmp_path,
            } => {
                if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(format!("Failed moving exported audio to destination: {err}"));
                }
                Ok(std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0))
            }
            Self::ContentUri { uri, staging_path } => {
                #[cfg(target_os = "android")]
                {
                    let res = crate::media_keys::write_file_to_android_content_uri(&staging_path, &uri);
                    let _ = std::fs::remove_file(&staging_path);
                    res
                }
                #[cfg(not(target_os = "android"))]
                {
                    let _ = uri;
                    let _ = std::fs::remove_file(&staging_path);
                    Err("Content URI export destinations are only supported on Android".to_string())
                }
            }
        }
    }
}

/// One output file being written: the encoder sink plus where it lands when finished.
struct ExportOutput {
    sink: AudioExportSink,
    dest: ExportDestination,
}

impl ExportOutput {
    fn open(
        req: &ExportRequest,
        output_path: &str,
        data_dir: &Path,
        part_id: &str,
        tags: TrackTags,
        chapter_titles: Vec<String>,
    ) -> Result<Self, String> {
        let dest = resolve_export_destination(
            output_path,
            data_dir,
            part_id,
            req.format,
            cfg!(target_os = "android"),
        )?;
        match AudioExportSink::create_tagged(req.format, dest.working_path(), tags, chapter_titles) {
            Ok(sink) => Ok(Self { sink, dest }),
            Err(err) => {
                let _ = std::fs::remove_file(dest.working_path());
                Err(err)
            }
        }
    }

    fn working_bytes(&self) -> u64 {
        std::fs::metadata(self.dest.working_path())
            .map(|m| m.len())
            .unwrap_or(0)
    }

    fn abort(self) {
        let path = self.dest.working_path().to_path_buf();
        drop(self.sink);
        let _ = std::fs::remove_file(path);
    }

    fn finish(self) -> Result<u64, String> {
        if let Err(err) = self.sink.finish() {
            let _ = std::fs::remove_file(self.dest.working_path());
            return Err(err);
        }
        self.dest.finalize()
    }
}

enum ExportStop {
    Cancelled(usize),
    Failed(usize, String),
}

pub(crate) fn resolve_export_destination(
    output_path: &str,
    data_dir: &Path,
    job_id: &str,
    format: ExportFormat,
    is_android: bool,
) -> Result<ExportDestination, String> {
    let trimmed = output_path.trim();
    if trimmed.is_empty() {
        return Err("Export output path cannot be empty".to_string());
    }

    if trimmed.starts_with("content://") {
        if !is_android {
            return Err("Content URI export destinations are only supported on Android".to_string());
        }
        let export_tmp = data_dir.join("export_tmp");
        std::fs::create_dir_all(&export_tmp)
            .map_err(|e| format!("Failed creating temporary export directory: {e}"))?;
        cleanup_stale_export_parts(&export_tmp);
        let ext = match format {
            ExportFormat::Mp3 => "mp3",
            ExportFormat::Wav => "wav",
        };
        let staging_path = export_tmp.join(format!("export.{job_id}.{ext}.part"));
        return Ok(ExportDestination::ContentUri {
            uri: trimmed.to_string(),
            staging_path,
        });
    }

    let raw_path = Path::new(trimmed);
    let final_path = if is_android && !raw_path.is_absolute() {
        let fallback_name = raw_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("audiobook");
        data_dir.join("exports").join(fallback_name)
    } else {
        raw_path.to_path_buf()
    };

    if final_path.is_dir() {
        return Err("Export output path is a directory, not a file".to_string());
    }
    if let Some(parent) = final_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating output directory: {e}"))?;
    }

    let tmp_name = format!(
        "{}.{}.part",
        final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("export"),
        job_id
    );
    let tmp_path = final_path.with_file_name(tmp_name);
    Ok(ExportDestination::Filesystem {
        final_path,
        tmp_path,
    })
}

fn cleanup_stale_export_parts(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("part") {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Maximum CHAP entries a single ID3v2 CTOC frame can list (its entry count is one byte).
const MAX_ID3_CHAPTERS: usize = 255;
const ID3_ARTIST: &str = "BookReader (Phonon 31M)";

/// A chapter start inside the exported sentence slice (`start` is slice-relative).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChapterSegment {
    pub(crate) title: String,
    pub(crate) start: usize,
    pub(crate) level: usize,
}

/// Maps TOC entries onto the exported sentence range `start..=end`. The first segment always
/// starts at 0: it takes the title of the chapter already in progress at `start`, or
/// `fallback_title` for front matter preceding the first TOC entry. Returns no segments when
/// the book has no usable TOC.
pub(crate) fn plan_chapter_segments(
    chapters: &[ExportChapter],
    start: usize,
    end: usize,
    fallback_title: &str,
) -> Vec<ChapterSegment> {
    let mut sorted: Vec<&ExportChapter> = chapters.iter().filter(|c| c.sentence_idx <= end).collect();
    sorted.sort_by_key(|c| c.sentence_idx);
    sorted.dedup_by_key(|c| c.sentence_idx);
    if sorted.is_empty() {
        return Vec::new();
    }

    let tidy = |title: &str, n: usize| {
        let t = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if t.is_empty() { format!("Chapter {n}") } else { t }
    };
    let in_progress = sorted.iter().rposition(|c| c.sentence_idx <= start);
    let mut segments = vec![ChapterSegment {
        title: match in_progress {
            Some(i) => tidy(&sorted[i].title, i + 1),
            None => tidy(fallback_title, 1),
        },
        start: 0,
        level: in_progress.map_or(1, |i| sorted[i].level),
    }];
    for (i, c) in sorted.iter().enumerate().filter(|(_, c)| c.sentence_idx > start) {
        segments.push(ChapterSegment {
            title: tidy(&c.title, i + 1),
            start: c.sentence_idx - start,
            level: c.level,
        });
    }
    segments
}

/// Fits chapter markers into one ID3 CTOC frame by dropping the deepest TOC levels first, then
/// truncating if a flat TOC is still too long.
fn limit_chapter_markers(mut segments: Vec<ChapterSegment>) -> Vec<ChapterSegment> {
    while segments.len() > MAX_ID3_CHAPTERS {
        let deepest = segments[1..].iter().map(|s| s.level).max().unwrap_or(0);
        let shallowest = segments[1..].iter().map(|s| s.level).min().unwrap_or(0);
        if deepest == shallowest {
            tracing::warn!(chapters = segments.len(), "Too many chapters for ID3 markers; truncating");
            segments.truncate(MAX_ID3_CHAPTERS);
            break;
        }
        let mut first = true;
        segments.retain(|s| std::mem::take(&mut first) || s.level != deepest);
    }
    segments
}

fn sanitize_filename_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(80).collect();
    truncated.trim_matches(|c: char| c == '.' || c.is_whitespace()).to_string()
}

/// Per-chapter output path beside the user's chosen file: `<stem> - 01 - <title>.<ext>`.
pub(crate) fn chapter_output_path(
    base: &str,
    format: ExportFormat,
    number: usize,
    total: usize,
    title: &str,
) -> String {
    let base = Path::new(base.trim());
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("audiobook");
    let ext = match format {
        ExportFormat::Mp3 => "mp3",
        ExportFormat::Wav => "wav",
    };
    let width = total.to_string().len().max(2);
    let safe = sanitize_filename_component(title);
    let name = if safe.is_empty() {
        format!("{stem} - {number:0width$}.{ext}")
    } else {
        format!("{stem} - {number:0width$} - {safe}.{ext}")
    };
    base.with_file_name(name).to_string_lossy().into_owned()
}

/// Metadata written into each exported MP3's ID3v2 tag.
#[derive(Clone, Debug, Default)]
pub struct TrackTags {
    pub title: String,
    pub album: String,
    /// `(track number, track count)` for chapter-split exports.
    pub track: Option<(usize, usize)>,
}

impl TrackTags {
    pub fn book(title: &str) -> Self {
        Self {
            title: title.to_string(),
            album: title.to_string(),
            track: None,
        }
    }
}

fn id3_frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(10 + body.len());
    frame.extend_from_slice(id);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(body);
    frame
}

/// ID3v2.3 text frame: ISO-8859-1 when possible, otherwise UTF-16 with BOM.
fn id3_text_frame(id: &[u8; 4], text: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(text.len() * 2 + 3);
    if text.chars().all(|c| (c as u32) < 0x100) {
        body.push(0);
        body.extend(text.chars().map(|c| c as u8));
    } else {
        body.extend_from_slice(&[1, 0xFF, 0xFE]);
        body.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    }
    id3_frame(id, &body)
}

/// Builds an ID3v2.3 tag with track metadata plus CHAP/CTOC chapter frames. Its length depends
/// only on the text, never on the chapter times, so a zero-time placeholder can be patched in
/// place once the real times are known.
fn build_id3v2_tag(tags: &TrackTags, chapters: &[(&str, u32, u32)]) -> Vec<u8> {
    let mut frames = Vec::new();
    frames.extend(id3_text_frame(b"TIT2", &tags.title));
    frames.extend(id3_text_frame(b"TPE1", ID3_ARTIST));
    frames.extend(id3_text_frame(b"TALB", &tags.album));
    if let Some((n, total)) = tags.track {
        frames.extend(id3_text_frame(b"TRCK", &format!("{n}/{total}")));
    }
    if !chapters.is_empty() {
        let mut ctoc = b"toc\0".to_vec();
        ctoc.push(0x03); // top-level, ordered
        ctoc.push(chapters.len() as u8);
        for i in 0..chapters.len() {
            ctoc.extend_from_slice(format!("chp{i}\0").as_bytes());
        }
        frames.extend(id3_frame(b"CTOC", &ctoc));
        for (i, (title, start_ms, end_ms)) in chapters.iter().enumerate() {
            let mut chap = format!("chp{i}\0").into_bytes();
            chap.extend_from_slice(&start_ms.to_be_bytes());
            chap.extend_from_slice(&end_ms.to_be_bytes());
            chap.extend_from_slice(&u32::MAX.to_be_bytes());
            chap.extend_from_slice(&u32::MAX.to_be_bytes());
            chap.extend(id3_text_frame(b"TIT2", title));
            frames.extend(id3_frame(b"CHAP", &chap));
        }
    }
    let size = frames.len() as u32;
    let mut tag = Vec::with_capacity(10 + frames.len());
    tag.extend_from_slice(b"ID3\x03\x00\x00");
    tag.extend_from_slice(&[
        ((size >> 21) & 0x7F) as u8,
        ((size >> 14) & 0x7F) as u8,
        ((size >> 7) & 0x7F) as u8,
        (size & 0x7F) as u8,
    ]);
    tag.extend(frames);
    tag
}

fn samples_to_ms(samples: u64) -> u32 {
    (samples * 1000 / MODEL_SAMPLE_RATE as u64).min(u32::MAX as u64) as u32
}

pub enum AudioExportSink {
    Wav(hound::WavWriter<BufWriter<File>>),
    Mp3 {
        encoder: mp3lame_encoder::Encoder,
        writer: BufWriter<File>,
        buf: Vec<u8>,
        tags: TrackTags,
        chapter_titles: Vec<String>,
        chapter_starts: Vec<u64>,
        samples_written: u64,
    },
}

impl AudioExportSink {
    pub fn create(format: ExportFormat, path: &Path, title: &str) -> Result<Self, String> {
        Self::create_tagged(format, path, TrackTags::book(title), Vec::new())
    }

    /// Creates a sink whose MP3 output carries `tags` and one ID3 chapter per entry in
    /// `chapter_titles`; call [`Self::begin_chapter`] as each chapter's audio starts.
    pub fn create_tagged(
        format: ExportFormat,
        path: &Path,
        tags: TrackTags,
        chapter_titles: Vec<String>,
    ) -> Result<Self, String> {
        match format {
            ExportFormat::Wav => {
                let spec = hound::WavSpec {
                    channels: 1,
                    sample_rate: MODEL_SAMPLE_RATE,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                };
                let writer = hound::WavWriter::create(path, spec)
                    .map_err(|e| format!("Failed creating WAV file: {e}"))?;
                Ok(Self::Wav(writer))
            }
            ExportFormat::Mp3 => {
                let mut builder = LameBuilder::new()
                    .ok_or_else(|| "Failed creating LAME MP3 encoder".to_string())?;
                builder
                    .set_num_channels(1)
                    .map_err(|e| format!("LAME channels error: {e:?}"))?;
                builder
                    .set_sample_rate(MODEL_SAMPLE_RATE)
                    .map_err(|e| format!("LAME sample rate error: {e:?}"))?;
                builder
                    .set_brate(Bitrate::Kbps128)
                    .map_err(|e| format!("LAME bitrate error: {e:?}"))?;
                builder
                    .set_quality(Quality::Good)
                    .map_err(|e| format!("LAME quality error: {e:?}"))?;
                let encoder = builder
                    .build()
                    .map_err(|e| format!("Failed initializing LAME encoder: {e:?}"))?;
                let file = File::create(path)
                    .map_err(|e| format!("Failed creating MP3 file: {e}"))?;
                let mut writer = BufWriter::new(file);
                let placeholder: Vec<(&str, u32, u32)> =
                    chapter_titles.iter().map(|t| (t.as_str(), 0, 0)).collect();
                writer
                    .write_all(&build_id3v2_tag(&tags, &placeholder))
                    .map_err(|e| format!("MP3 write failed: {e}"))?;
                Ok(Self::Mp3 {
                    encoder,
                    writer,
                    buf: Vec::with_capacity(32_768),
                    tags,
                    chapter_starts: Vec::with_capacity(chapter_titles.len()),
                    chapter_titles,
                    samples_written: 0,
                })
            }
        }
    }

    /// Marks the start of the next chapter at the current audio position (MP3 only).
    pub fn begin_chapter(&mut self) {
        if let Self::Mp3 {
            chapter_titles,
            chapter_starts,
            samples_written,
            ..
        } = self
            && chapter_starts.len() < chapter_titles.len()
        {
            chapter_starts.push(*samples_written);
        }
    }

    pub fn write_f32_chunk(&mut self, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        match self {
            Self::Wav(w) => {
                for &s in samples {
                    let i = (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
                    w.write_sample(i)
                        .map_err(|e| format!("WAV write failed: {e}"))?;
                }
                Ok(())
            }
            Self::Mp3 {
                encoder,
                writer,
                buf,
                samples_written,
                ..
            } => {
                *samples_written += samples.len() as u64;
                let pcm: Vec<i16> = samples
                    .iter()
                    .map(|&s| (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16)
                    .collect();
                buf.clear();
                let needed = mp3lame_encoder::max_required_buffer_size(pcm.len());
                buf.reserve(needed);
                encoder
                    .encode_to_vec(MonoPcm(&pcm), buf)
                    .map_err(|e| format!("MP3 encode failed: {e:?}"))?;
                writer
                    .write_all(buf)
                    .map_err(|e| format!("MP3 write failed: {e}"))
            }
        }
    }

    pub fn write_silence(&mut self, sample_count: usize) -> Result<(), String> {
        const CHUNK: usize = 4096;
        let zeros = vec![0.0_f32; CHUNK];
        let mut remaining = sample_count;
        while remaining > 0 {
            let take = remaining.min(CHUNK);
            self.write_f32_chunk(&zeros[..take])?;
            remaining -= take;
        }
        Ok(())
    }

    pub fn finish(self) -> Result<(), String> {
        match self {
            Self::Wav(w) => w.finalize().map_err(|e| format!("WAV finalize error: {e}")),
            Self::Mp3 {
                mut encoder,
                mut writer,
                mut buf,
                tags,
                chapter_titles,
                chapter_starts,
                samples_written,
            } => {
                buf.clear();
                buf.reserve(8192);
                encoder
                    .flush_to_vec::<FlushNoGap>(&mut buf)
                    .map_err(|e| format!("MP3 flush failed: {e:?}"))?;
                writer
                    .write_all(&buf)
                    .map_err(|e| format!("MP3 write failed: {e}"))?;
                writer
                    .flush()
                    .map_err(|e| format!("MP3 file flush failed: {e}"))?;
                if chapter_titles.is_empty() {
                    return Ok(());
                }

                let start_of = |i: usize| chapter_starts.get(i).copied().unwrap_or(samples_written);
                let chapters: Vec<(&str, u32, u32)> = chapter_titles
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let end = if i + 1 < chapter_titles.len() { start_of(i + 1) } else { samples_written };
                        (t.as_str(), samples_to_ms(start_of(i)), samples_to_ms(end))
                    })
                    .collect();
                let mut file = writer
                    .into_inner()
                    .map_err(|e| format!("MP3 file flush failed: {e}"))?;
                file.seek(SeekFrom::Start(0))
                    .and_then(|_| file.write_all(&build_id3v2_tag(&tags, &chapters)))
                    .and_then(|_| file.flush())
                    .map_err(|e| format!("Failed writing MP3 chapter markers: {e}"))
            }
        }
    }
}

/// Keeps the OS awake while a multi-minute export runs, restoring normal sleep policy on Drop.
pub struct SleepInhibitor {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    child: Option<std::process::Child>,
}

impl SleepInhibitor {
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        #[cfg(target_os = "macos")]
        let child = std::process::Command::new("caffeinate")
            .args(["-i", "-w", &std::process::id().to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
        // Linux: hold a logind sleep/idle inhibitor for the export's lifetime.
        // `systemd-inhibit` runs the given command while holding the lock, so
        // killing the child on Drop releases it. If systemd/logind is absent
        // (containers, non-systemd distros) the spawn simply fails and the
        // export proceeds without an inhibitor, matching the macOS fallback.
        #[cfg(target_os = "linux")]
        let child = std::process::Command::new("systemd-inhibit")
            .args([
                "--what=sleep:idle",
                "--who=BookReader",
                "--why=Audio export in progress",
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
        #[cfg(target_os = "android")]
        crate::media_keys::set_android_wake_lock(true);

        Self {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            child,
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
            SetThreadExecutionState(ES_CONTINUOUS);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(target_os = "android")]
        crate::media_keys::set_android_wake_lock(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_valid_wav_and_mp3_and_exercises_sleep_inhibitor() {
        let root = std::env::temp_dir().join(format!("bookreader_exp_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        let _sleep = SleepInhibitor::acquire();
        let tone: Vec<f32> = (0..12_000)
            .map(|i| 0.25 * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / 24_000.0).sin())
            .collect();

        let wav_path = root.join("test.wav");
        let mut wav_sink = AudioExportSink::create(ExportFormat::Wav, &wav_path, "Test Book").unwrap();
        wav_sink.write_f32_chunk(&tone).unwrap();
        wav_sink.write_silence(2400).unwrap();
        wav_sink.finish().unwrap();
        let wav_bytes = std::fs::read(&wav_path).unwrap();
        assert!(wav_bytes.len() > 44);
        assert_eq!(&wav_bytes[0..4], b"RIFF");
        assert_eq!(&wav_bytes[8..12], b"WAVE");

        let mp3_path = root.join("test.mp3");
        let mut mp3_sink = AudioExportSink::create(ExportFormat::Mp3, &mp3_path, "Test Book").unwrap();
        mp3_sink.write_f32_chunk(&tone).unwrap();
        mp3_sink.write_silence(2400).unwrap();
        mp3_sink.finish().unwrap();
        let mp3_bytes = std::fs::read(&mp3_path).unwrap();
        assert!(mp3_bytes.len() > 256);

        let _ = std::fs::remove_dir_all(root);
    }

    /// Real-model check of the parallel cloned export path. Workers default to 2 and can be
    /// set with `BOOKREADER_QWEN_TEST_WORKERS`; `BOOKREADER_QWEN_TEST_REPEAT` repeats the text
    /// for longer benchmarks. The timing line compares worker counts.
    #[cfg(all(feature = "voice-cloning", not(target_os = "android")))]
    #[test]
    #[ignore = "needs BOOKREADER_QWEN_TEST_MODEL_DIR and BOOKREADER_QWEN_TEST_REF_WAV"]
    fn parallel_cloned_export_delivers_every_sentence_in_order() {
        use crate::tts::qwen_engine::test_support::{
            TEST_VOICE_ID, real_model_paths, test_variant, test_voice_meta,
        };
        let Some((paths, root)) = real_model_paths("export-pool") else {
            panic!("set BOOKREADER_QWEN_TEST_MODEL_DIR and BOOKREADER_QWEN_TEST_REF_WAV");
        };
        let workers: usize = std::env::var("BOOKREADER_QWEN_TEST_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let repeat: usize = std::env::var("BOOKREADER_QWEN_TEST_REPEAT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
            .max(1);
        let variant = test_variant();
        let storage = Storage::load(paths.clone()).unwrap();
        let settings = storage.settings();
        let texts = [
            "It was a bright cold day in April.",
            "The clocks were striking thirteen.",
            "---",
            "She opened the door slowly.",
            "Nobody was there, only the wind.",
            "He laughed, then fell silent.",
            "Rain began to fall on the old roof.",
            "They walked home together.",
        ];
        let sentences: Vec<SentenceItem> = texts
            .iter()
            .cycle()
            .take(texts.len() * repeat)
            .enumerate()
            .map(|(id, text)| SentenceItem {
                id,
                text: (*text).to_string(),
                ..Default::default()
            })
            .collect();
        let engine = Arc::new(PhononEngine::new());
        engine
            .qwen()
            .ensure_loaded(&paths, variant)
            .unwrap();
        let job = Arc::new(ClonedExportJob {
            engine: Arc::clone(&engine),
            paths: paths.clone(),
            sentences: Arc::new(sentences.clone()),
            pipeline: TextPipeline::compile(
                &settings.sanitizer,
                &storage.ignore_rules(),
                &storage.pronunciations(),
            ),
            pauses: settings.pauses.clone(),
            speed: 1.0,
            language: AppLanguage::En,
            variant,
            voice_meta: test_voice_meta(),
            voice_id: TEST_VOICE_ID.to_string(),
            cancel: Arc::new(AtomicBool::new(false)),
        });

        let started = Instant::now();
        let mut pool = job.start(workers);
        let mut audio_samples = 0usize;
        let (mut synth_secs, mut post_secs) = (0.0, 0.0);
        let all_prepared: Vec<PreparedSentence> = std::iter::from_fn(|| pool.next())
            .flat_map(|group| group.expect("synthesis failed"))
            .collect();
        assert_eq!(all_prepared.len(), sentences.len(), "missing sentences");
        for (sent, prepared) in sentences.iter().zip(all_prepared) {
            assert_eq!(prepared.pause_sent.id, sent.id);
            let speakable = sent.text.chars().any(char::is_alphanumeric);
            assert_eq!(!prepared.speech.is_empty(), speakable, "sentence {}", sent.id);
            audio_samples += prepared.speech.len();
            synth_secs += prepared.synth_secs;
            post_secs += prepared.post_secs;
        }
        let wall = started.elapsed().as_secs_f64();
        let audio = audio_samples as f64 / MODEL_SAMPLE_RATE as f64;
        eprintln!(
            "workers={workers} wall_secs={wall:.2} audio_secs={audio:.2} realtime_factor={:.3} \
             synth_secs={synth_secs:.2} post_secs={post_secs:.2}",
            audio / wall
        );
        drop(pool);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn qwen_auto_unload_safeguard_respects_active_voice_and_active_export() {
        let root = std::env::temp_dir().join(format!("bookreader_unload_test_{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_roots(root.join("appdata"), root.join("data")).unwrap();
        let storage = Storage::load(paths).unwrap();
        let engine = PhononEngine::new();
        let active: Mutex<Option<ActiveExport>> = Mutex::new(None);

        // Non-cloned active voice + no active export -> safe to invoke unload_qwen()
        maybe_unload_qwen_if_unused(&storage, &engine, &active);
        assert!(!engine.qwen().is_loaded());

        // Active cloned export -> is_exporting_cloned_voice_in returns true
        *active.lock().unwrap() = Some(ActiveExport {
            job_id: "job1".to_string(),
            voice_id: "clone_abc".to_string(),
            cancel: Arc::new(AtomicBool::new(false)),
            latest: ExportProgressEvent {
                job_id: "job1".to_string(),
                book_title: "Book".to_string(),
                format: ExportFormat::Mp3,
                status: "running".to_string(),
                completed_sentences: 0,
                total_sentences: 10,
                percent: 0.0,
                elapsed_sec: 0.0,
                eta_sec: None,
                realtime_factor: 0.0,
                bytes_written: 0,
                output_path: "out.mp3".to_string(),
                error: None,
            },
        });
        assert!(is_exporting_cloned_voice_in(&active));

        // Once export completes, is_exporting_cloned_voice_in returns false
        active.lock().unwrap().as_mut().unwrap().latest.status = "completed".to_string();
        assert!(!is_exporting_cloned_voice_in(&active));
        maybe_unload_qwen_if_unused(&storage, &engine, &active);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn plans_chapter_segments_for_whole_book_and_ranges() {
        let ch = |title: &str, sentence_idx: usize, level: usize| ExportChapter {
            title: title.to_string(),
            sentence_idx,
            level,
        };
        let toc = vec![
            ch("Part One", 10, 1),
            ch("Chapter 1", 10, 2),
            ch("  Chapter\n 2 ", 40, 2),
            ch("Cover", 0, 1),
            ch("", 70, 1),
            ch("Past the end", 500, 1),
        ];
        let titles = |segs: &[ChapterSegment]| {
            segs.iter().map(|s| (s.title.clone(), s.start)).collect::<Vec<_>>()
        };

        // Sorted, same-start entries deduped (first wins), whitespace tidied, blank titles named.
        let whole = plan_chapter_segments(&toc, 0, 99, "Book");
        assert_eq!(
            titles(&whole),
            vec![
                ("Cover".into(), 0),
                ("Part One".into(), 10),
                ("Chapter 2".into(), 40),
                ("Chapter 4".into(), 70),
            ]
        );

        // Range starting mid-chapter inherits that chapter's title; starts are slice-relative.
        let range = plan_chapter_segments(&toc, 25, 60, "Book");
        assert_eq!(titles(&range), vec![("Part One".into(), 0), ("Chapter 2".into(), 15)]);

        // Front matter before the first TOC entry uses the fallback title.
        let late_toc = vec![ch("Chapter 1", 5, 1)];
        assert_eq!(
            titles(&plan_chapter_segments(&late_toc, 0, 9, "My Book")),
            vec![("My Book".into(), 0), ("Chapter 1".into(), 5)]
        );
        assert!(plan_chapter_segments(&[], 0, 9, "My Book").is_empty());
    }

    #[test]
    fn limits_chapter_markers_by_dropping_deepest_levels_first() {
        let seg = |start: usize, level: usize| ChapterSegment {
            title: format!("s{start}"),
            start,
            level,
        };
        let nested: Vec<_> = (0..400).map(|i| seg(i, if i % 4 == 0 { 1 } else { 2 })).collect();
        let limited = limit_chapter_markers(nested);
        assert_eq!(limited.len(), 100);
        assert!(limited.iter().all(|s| s.level == 1));

        let flat: Vec<_> = (0..300).map(|i| seg(i, 1)).collect();
        assert_eq!(limit_chapter_markers(flat).len(), MAX_ID3_CHAPTERS);
    }

    #[test]
    fn builds_numbered_sanitized_chapter_paths_beside_the_chosen_file() {
        let base = Path::new("out").join("My Book.mp3");
        let base = base.to_str().unwrap();
        assert_eq!(
            chapter_output_path(base, ExportFormat::Mp3, 3, 12, "Ch. 3: What?/Why*"),
            Path::new("out").join("My Book - 03 - Ch. 3_ What__Why_.mp3").to_string_lossy()
        );
        assert_eq!(
            chapter_output_path(base, ExportFormat::Wav, 7, 120, " ... "),
            Path::new("out").join("My Book - 007.wav").to_string_lossy()
        );
    }

    #[test]
    fn mp3_chapter_markers_are_patched_with_real_times() {
        let root = std::env::temp_dir().join(format!("bookreader_chap_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("chapters.mp3");
        let titles = vec!["Opening".to_string(), "Zweites Kapitel – Ü".to_string()];
        let mut sink =
            AudioExportSink::create_tagged(ExportFormat::Mp3, &path, TrackTags::book("Book"), titles)
                .unwrap();
        sink.begin_chapter();
        sink.write_silence(24_000).unwrap(); // 1s
        sink.begin_chapter();
        sink.write_silence(12_000).unwrap(); // 0.5s
        sink.finish().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..4], b"ID3\x03");
        let size = bytes[6..10].iter().fold(0usize, |acc, b| (acc << 7) | *b as usize);
        // The first MPEG frame sync immediately follows the tag.
        assert_eq!(bytes[10 + size], 0xFF);
        assert_eq!(bytes[11 + size] & 0xE0, 0xE0);

        let tag = &bytes[10..10 + size];
        let ctoc = tag.windows(4).position(|w| w == b"CTOC").unwrap() + 10;
        assert_eq!(&tag[ctoc..ctoc + 6], b"toc\0\x03\x02");
        let chap_times: Vec<(u32, u32)> = tag
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == b"CHAP")
            .map(|(at, _)| {
                let body = at + 10 + b"chpN\0".len();
                let rd = |o: usize| u32::from_be_bytes(tag[body + o..body + o + 4].try_into().unwrap());
                (rd(0), rd(4))
            })
            .collect();
        assert_eq!(chap_times, vec![(0, 1000), (1000, 1500)]);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_export_destinations_for_android_content_uri_and_desktop_paths() {
        let root = std::env::temp_dir().join(format!("bookreader_exp_dest_{}", uuid::Uuid::new_v4()));
        let data_dir = root.join("BookReader_Data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // Empty output path rejected
        assert!(resolve_export_destination("   ", &data_dir, "j1", ExportFormat::Mp3, true).is_err());

        // Android content:// URI stages cleanly in data_dir/export_tmp and sweeps stale .part files
        let export_tmp = data_dir.join("export_tmp");
        std::fs::create_dir_all(&export_tmp).unwrap();
        let stale = export_tmp.join("stale.part");
        std::fs::write(&stale, b"old").unwrap();

        let android_uri = "content://com.android.externalstorage.documents/document/primary%3AMusic%2Fbook.mp3";
        let android_dest =
            resolve_export_destination(android_uri, &data_dir, "job42", ExportFormat::Mp3, true)
                .unwrap();
        assert!(!stale.exists());
        match android_dest {
            ExportDestination::ContentUri { uri, staging_path } => {
                assert_eq!(uri, android_uri);
                assert_eq!(staging_path, export_tmp.join("export.job42.mp3.part"));
            }
            ExportDestination::Filesystem { .. } => panic!("Expected ContentUri destination"),
        }

        // Non-Android rejects content:// URI
        assert!(
            resolve_export_destination(android_uri, &data_dir, "job42", ExportFormat::Mp3, false)
                .is_err()
        );

        // Android relative path falls back inside writable data_dir/exports/ (never read-only /)
        let rel_android =
            resolve_export_destination("book.wav", &data_dir, "job43", ExportFormat::Wav, true)
                .unwrap();
        assert_eq!(
            rel_android,
            ExportDestination::Filesystem {
                final_path: data_dir.join("exports").join("book.wav"),
                tmp_path: data_dir.join("exports").join("book.wav.job43.part"),
            }
        );

        // Desktop bare filename (empty parent) does not call create_dir_all("")
        let bare_desktop =
            resolve_export_destination("audiobook.mp3", &data_dir, "job44", ExportFormat::Mp3, false)
                .unwrap();
        assert_eq!(
            bare_desktop,
            ExportDestination::Filesystem {
                final_path: PathBuf::from("audiobook.mp3"),
                tmp_path: PathBuf::from("audiobook.mp3.job44.part"),
            }
        );

        // Desktop nested path creates parent dirs
        let nested_out = root.join("nested").join("dir").join("out.mp3");
        let nested_desktop = resolve_export_destination(
            nested_out.to_str().unwrap(),
            &data_dir,
            "job45",
            ExportFormat::Mp3,
            false,
        )
        .unwrap();
        assert!(nested_out.parent().unwrap().is_dir());
        assert_eq!(nested_desktop.working_path(), root.join("nested").join("dir").join("out.mp3.job45.part"));

        // Existing directory path rejected
        assert!(
            resolve_export_destination(
                root.to_str().unwrap(),
                &data_dir,
                "job46",
                ExportFormat::Mp3,
                false
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(root);
    }
}
