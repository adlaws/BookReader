//! Groups very short neighbouring sentences (e.g. `"Run!" she shouted.` or `Yes. Of course.`)
//! into one synthesis pass so the model reads them with shared prosodic context, then splits
//! the resulting audio back into per-sentence segments for playback, highlighting and pauses.

use crate::models::{PauseSettings, SentenceItem};
use crate::text_pipeline::{ProcessedSentence, TextPipeline};
use crate::tts::alignment::align_words;
use crate::tts::audio::MODEL_SAMPLE_RATE;
use crate::tts::pauses::{apply_clause_pause_boost, trim_and_fade};

/// Sentences with at most this many spoken words are considered too short to read in isolation.
pub const SHORT_SENTENCE_WORDS: usize = 3;
/// Upper bound on sentences synthesized together.
pub const MAX_GROUP_SENTENCES: usize = 3;
/// Upper bound on combined spoken characters, kept well under the Qwen sub-chunking limit.
pub const MAX_GROUP_CHARS: usize = 220;

const BOUNDARY_SEARCH_RADIUS_MS: usize = 350;
/// Long enough to skip over brief inter-word gaps and land in the inter-sentence pause.
const BOUNDARY_RMS_WINDOW_MS: usize = 60;
const MIN_PIECE_MS: usize = 120;
/// ~ -46 dBFS, matching the speech activity threshold used when trimming.
const SPEECH_RMS_THRESHOLD: f32 = 0.005;

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

fn is_short(spoken: &str) -> bool {
    word_count(spoken) <= SHORT_SENTENCE_WORDS
}

/// Whether two adjacent sentences belong to the same flowing passage and may be read together.
fn can_join(prev: &SentenceItem, next: &SentenceItem) -> bool {
    !prev.is_paragraph_end
        && !prev.is_section_break
        && !next.is_section_break
        && prev.paragraph_idx == next.paragraph_idx
        && prev.chapter_idx == next.chapter_idx
        && prev.page == next.page
}

/// Returns how many leading `candidates` (sentence + its cleaned spoken text) to synthesize
/// together; always at least 1 when `candidates` is non-empty.
///
/// The group keeps absorbing short sentences (e.g. a trailing dialogue tag), and while it is
/// made up only of short sentences it also absorbs one following sentence for context.
pub fn plan_group_len(candidates: &[(&SentenceItem, &str)]) -> usize {
    let Some((_, first_spoken)) = candidates.first() else {
        return 0;
    };
    let mut len = 1;
    let mut chars = first_spoken.chars().count();
    let mut all_short = is_short(first_spoken);
    while len < candidates.len().min(MAX_GROUP_SENTENCES) {
        let (prev, _) = candidates[len - 1];
        let (next, next_spoken) = candidates[len];
        let next_short = is_short(next_spoken);
        if !can_join(prev, next) || !(all_short || next_short) {
            break;
        }
        let next_chars = chars + 1 + next_spoken.chars().count();
        if next_chars > MAX_GROUP_CHARS {
            break;
        }
        chars = next_chars;
        all_short &= next_short;
        len += 1;
    }
    len
}

/// Splits PCM synthesized from `parts.join(" ")` into one slice per part, cutting at the
/// quietest stretch near each estimated sentence boundary.
///
/// Returns `None` when a confident split is impossible (e.g. a piece would be implausibly
/// short), so callers can fall back to synthesizing each sentence on its own.
pub fn split_merged_pcm(pcm: &[f32], parts: &[&str], sample_rate: u32) -> Option<Vec<Vec<f32>>> {
    if parts.len() <= 1 {
        return Some(vec![pcm.to_vec()]);
    }
    let counts: Vec<usize> = parts.iter().map(|p| word_count(p)).collect();
    if counts.contains(&0) {
        return None;
    }
    let combined = parts.join(" ");
    let timings = align_words(&combined, pcm, sample_rate);
    if timings.len() != counts.iter().sum::<usize>() {
        return None;
    }

    let sr = sample_rate.max(8000) as usize;
    let radius = sr * BOUNDARY_SEARCH_RADIUS_MS / 1000;
    let win = sr * BOUNDARY_RMS_WINDOW_MS / 1000;
    let min_piece = sr * MIN_PIECE_MS / 1000;
    // Leading/trailing room tone is quieter than any pause, so keep searches inside speech.
    let (speech_start, speech_end) = speech_bounds(pcm, sr / 100)?;

    let mut cuts = Vec::with_capacity(parts.len() + 1);
    cuts.push(0usize);
    let mut word_cursor = 0;
    for count in &counts[..counts.len() - 1] {
        word_cursor += count;
        let approx = (timings[word_cursor - 1].end_sample + timings[word_cursor].start_sample) / 2;
        let lo = approx
            .saturating_sub(radius)
            .max(speech_start + min_piece)
            .max(cuts[cuts.len() - 1] + min_piece);
        let hi = (approx + radius).min(speech_end.saturating_sub(min_piece));
        cuts.push(quietest_window_center(pcm, lo, hi, win)?);
    }
    cuts.push(pcm.len());

    Some(cuts.windows(2).map(|w| pcm[w[0]..w[1]].to_vec()).collect())
}

/// A sentence paired with its pre-TTS processed text.
#[derive(Clone, Debug)]
pub struct PlannedSentence {
    pub idx: usize,
    pub sentence: SentenceItem,
    pub processed: ProcessedSentence,
}

/// Picks the sentences starting at `start` to synthesize together (always at least one when
/// `start` is in range). `is_free` rejects indices already claimed elsewhere; skipped
/// sentences are never merged.
pub fn plan_group(
    sentences: &[SentenceItem],
    pipe: &TextPipeline,
    start: usize,
    mut is_free: impl FnMut(usize) -> bool,
) -> Vec<PlannedSentence> {
    let mut candidates = Vec::with_capacity(MAX_GROUP_SENTENCES);
    for (idx, sentence) in sentences
        .iter()
        .enumerate()
        .skip(start)
        .take(MAX_GROUP_SENTENCES)
    {
        if idx != start && !is_free(idx) {
            break;
        }
        let processed = pipe.process(&sentence.text);
        let is_skip = matches!(processed, ProcessedSentence::Skip { .. });
        if is_skip && idx != start {
            break;
        }
        candidates.push(PlannedSentence {
            idx,
            sentence: sentence.clone(),
            processed,
        });
        if is_skip {
            break;
        }
    }

    let spoken: Vec<(&SentenceItem, &str)> = candidates
        .iter()
        .map_while(|c| match &c.processed {
            ProcessedSentence::Speak(text) => Some((&c.sentence, text.as_str())),
            ProcessedSentence::Skip { .. } => None,
        })
        .collect();
    candidates.truncate(plan_group_len(&spoken).max(1));
    candidates
}

/// Partitions every sentence into consecutive synthesis groups (used by export).
pub fn plan_all_groups(
    sentences: &[SentenceItem],
    pipe: &TextPipeline,
) -> Vec<Vec<PlannedSentence>> {
    let mut groups = Vec::new();
    let mut start = 0;
    while start < sentences.len() {
        let group = plan_group(sentences, pipe, start, |_| true);
        start += group.len().max(1);
        groups.push(group);
    }
    groups
}

/// One sentence's audio from a synthesized group.
pub struct SpokenPiece {
    pub idx: usize,
    /// The sentence whose text and flags drive word alignment and the trailing pause.
    pub pause_sent: SentenceItem,
    /// Trimmed, faded and clause-pause-boosted 24 kHz speech; empty for skipped sentences.
    pub pcm: Vec<f32>,
}

/// Synthesizes a planned group into per-sentence pieces.
///
/// Multi-sentence groups are read in one pass for shared prosodic context and then split
/// back per sentence; if the split looks unreliable each sentence is synthesized alone.
pub fn synthesize_group(
    group: Vec<PlannedSentence>,
    pauses: &PauseSettings,
    synth: &mut dyn FnMut(&str) -> Result<Vec<f32>, String>,
) -> Result<Vec<SpokenPiece>, String> {
    let finish = |spoken: &str, raw_pcm: &[f32]| {
        apply_clause_pause_boost(
            trim_and_fade(raw_pcm, MODEL_SAMPLE_RATE),
            spoken,
            pauses.comma_extra_ms,
            pauses.semicolon_extra_ms,
            MODEL_SAMPLE_RATE,
        )
    };

    if group.len() > 1 {
        let parts: Vec<&str> = group
            .iter()
            .filter_map(|c| match &c.processed {
                ProcessedSentence::Speak(text) => Some(text.as_str()),
                ProcessedSentence::Skip { .. } => None,
            })
            .collect();
        if parts.len() == group.len() {
            let raw_pcm = synth(&parts.join(" "))?;
            if let Some(pieces) = split_merged_pcm(&raw_pcm, &parts, MODEL_SAMPLE_RATE) {
                let spoken: Vec<SpokenPiece> = group
                    .iter()
                    .zip(parts.iter().zip(pieces.iter()))
                    .map(|(c, (text, piece))| SpokenPiece {
                        idx: c.idx,
                        pause_sent: c.sentence.clone(),
                        pcm: finish(text, piece),
                    })
                    .collect();
                if spoken.iter().all(|p| !p.pcm.is_empty()) {
                    return Ok(spoken);
                }
            }
            tracing::debug!(
                first_idx = group[0].idx,
                sentences = group.len(),
                "Merged synthesis split was unreliable; synthesizing sentences individually"
            );
        }
    }

    let mut out = Vec::with_capacity(group.len());
    for PlannedSentence {
        idx,
        mut sentence,
        processed,
    } in group
    {
        let pcm = match processed {
            ProcessedSentence::Skip { is_section_break } => {
                sentence.is_section_break |= is_section_break;
                Vec::new()
            }
            ProcessedSentence::Speak(text) => finish(&text, &synth(&text)?),
        };
        out.push(SpokenPiece {
            idx,
            pause_sent: sentence,
            pcm,
        });
    }
    Ok(out)
}

fn window_rms(slice: &[f32]) -> f32 {
    if slice.is_empty() {
        return 0.0;
    }
    (slice.iter().map(|&s| s * s).sum::<f32>() / slice.len() as f32).sqrt()
}

/// Sample range from the first to the last 10 ms window containing speech.
fn speech_bounds(pcm: &[f32], win: usize) -> Option<(usize, usize)> {
    let win = win.max(1);
    let active = |start: &usize| {
        window_rms(&pcm[*start..(*start + win).min(pcm.len())]) >= SPEECH_RMS_THRESHOLD
    };
    let first = (0..pcm.len()).step_by(win).find(active)?;
    let last = (0..pcm.len()).step_by(win).rev().find(active)?;
    Some((first, (last + win).min(pcm.len())))
}

/// Centre of the lowest-RMS `win`-long window fully inside `lo..hi`, if one fits.
fn quietest_window_center(pcm: &[f32], lo: usize, hi: usize, win: usize) -> Option<usize> {
    let win = win.max(1);
    if hi > pcm.len() || hi < lo + win {
        return None;
    }
    let step = (win / 4).max(1);
    (lo..=hi - win)
        .step_by(step)
        .map(|pos| (window_rms(&pcm[pos..pos + win]), pos + win / 2))
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, center)| center)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentence(paragraph_idx: usize, is_paragraph_end: bool) -> SentenceItem {
        SentenceItem {
            paragraph_idx,
            is_paragraph_end,
            ..SentenceItem::default()
        }
    }

    #[test]
    fn groups_short_sentences_with_neighbours_in_the_same_paragraph() {
        let a = sentence(0, false);
        let b = sentence(0, false);
        let c = sentence(0, true);
        let d = sentence(1, false);

        // Long sentence followed by a short dialogue tag merges forward.
        let long = "I cannot believe you would ever do that to me!";
        assert_eq!(
            plan_group_len(&[(&a, long), (&b, "she said."), (&c, long)]),
            2
        );
        // Short sentence borrows context from the following long one.
        assert_eq!(plan_group_len(&[(&a, "Yes."), (&b, long), (&c, long)]), 2);
        // Two long sentences stay separate.
        assert_eq!(plan_group_len(&[(&a, long), (&b, long)]), 1);
        // Never crosses a paragraph end.
        assert_eq!(plan_group_len(&[(&c, "No."), (&d, "Yes.")]), 1);
        // Caps the group size.
        assert_eq!(
            plan_group_len(&[(&a, "One."), (&b, "Two."), (&b, "Three."), (&b, "Four.")]),
            MAX_GROUP_SENTENCES
        );
    }

    #[test]
    fn group_respects_character_budget() {
        let a = sentence(0, false);
        let long = "word ".repeat(MAX_GROUP_CHARS / 5);
        assert_eq!(plan_group_len(&[(&a, "Yes."), (&a, long.trim())]), 1);
    }

    #[test]
    fn splits_at_the_inter_sentence_pause() {
        let sr = 24_000u32;
        let tone = |ms: usize| -> Vec<f32> {
            (0..sr as usize * ms / 1000)
                .map(|i| (i as f32 * 0.07).sin() * 0.5)
                .collect()
        };
        // Leading room tone, "Yes." (~300 ms), a 250 ms pause, then a four-word sentence with
        // short gaps. The leading silence must not be mistaken for the sentence boundary.
        let mut pcm = vec![0.0; sr as usize * 400 / 1000];
        pcm.extend(tone(300));
        let pause_start = pcm.len();
        pcm.extend(vec![0.0; sr as usize / 4]);
        let pause_end = pcm.len();
        for _ in 0..4 {
            pcm.extend(tone(220));
            pcm.extend(vec![0.0; sr as usize * 30 / 1000]);
        }

        let pieces = split_merged_pcm(&pcm, &["Yes.", "Of course he did."], sr).unwrap();
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].len() + pieces[1].len(), pcm.len());
        let cut = pieces[0].len();
        assert!(
            cut > pause_start && cut < pause_end,
            "cut {cut} outside pause"
        );
    }

    #[test]
    fn refuses_implausible_splits() {
        let pcm = vec![0.1_f32; 24_000 / 20];
        assert!(split_merged_pcm(&pcm, &["Yes.", "No."], 24_000).is_none());
    }
}
