//! 24 kHz sound-cue resampling, streaming cue mixing, and sample-clock word tracking.

use std::{collections::VecDeque, f64::consts::PI, sync::Arc};

use crate::{
    Error,
    cue_pcm::{Clips, SAMPLE_RATE as CUE_SOURCE_RATE},
    protocol::{SoundCue, SoundCueAt},
};

use super::ffi::PlaybackMark;

pub(super) const ORATOR_SAMPLE_RATE: u32 = 24_000;

/// Maximum leading speech silence (200 ms) before an offset-0 cue fires even if
/// no word mark has arrived yet (e.g. punctuation-only text).
const MAX_LEADING_ONSET_WAIT_SAMPLES: usize = 4_800;

/// Soft-limiter knee for mixed speech + cue output. Below this threshold,
/// samples pass through bit-exact; above it, a smooth hyperbolic knee prevents
/// harsh digital clipping when a cue overlaps loud speech.
const SOFT_LIMIT_KNEE: f32 = 30_000.0;
const SOFT_LIMIT_HEADROOM: f32 = 32_767.0 - SOFT_LIMIT_KNEE;

const ALL_CUES: [SoundCue; 8] = [
    SoundCue::Top,
    SoundCue::Bottom,
    SoundCue::Left,
    SoundCue::Right,
    SoundCue::Blank,
    SoundCue::Link,
    SoundCue::LinkExit,
    SoundCue::ProgramStatus,
];

/// Pre-decoded embedded cues resampled from 44.1 kHz to Orator's native 24 kHz.
#[derive(Clone, Debug)]
pub(super) struct CueBank24k {
    cues: Vec<(SoundCue, Arc<[i16]>)>,
}

impl CueBank24k {
    pub(super) fn new() -> Result<Self, Error> {
        let clips = Clips::new()?;
        let mut cues = Vec::with_capacity(ALL_CUES.len());
        for cue in ALL_CUES {
            let source = clips.select(&[cue])?;
            let resampled = resample_44100_to_24000(&source);
            cues.push((cue, Arc::from(resampled)));
        }
        Ok(Self { cues })
    }

    pub(super) fn get(&self, cue: SoundCue) -> Result<Arc<[i16]>, Error> {
        self.cues
            .iter()
            .find(|(kind, _)| *kind == cue)
            .map(|(_, pcm)| Arc::clone(pcm))
            .ok_or(Error::OperationFailed("select Orator sound cue"))
    }

    /// Mixes standalone cue(s) starting together at sample 0, scaled by `volume`,
    /// preserving relative levels and full tails.
    pub(super) fn render_standalone(
        &self,
        cues: &[SoundCueAt],
        volume: f32,
    ) -> Result<Vec<i16>, Error> {
        if cues.is_empty() {
            return Ok(Vec::new());
        }
        let mut clips = Vec::with_capacity(cues.len());
        let mut total_len = 0usize;
        for entry in cues {
            let clip = self.get(entry.cue)?;
            total_len = total_len.max(clip.len());
            clips.push(clip);
        }
        let gain = volume.clamp(0.0, 2.0);
        if gain == 0.0 {
            return Ok(vec![0; total_len]);
        }
        let mut sum = vec![0.0_f32; total_len];
        let mut peak = 0.0_f32;
        for clip in &clips {
            for (dst, &sample) in sum.iter_mut().zip(clip.iter()) {
                *dst += f32::from(sample) * gain;
            }
        }
        for &sample in &sum {
            peak = peak.max(sample.abs());
        }
        let scale = if peak > 32_767.0 {
            32_767.0 / peak
        } else {
            1.0
        };
        Ok(sum
            .into_iter()
            .map(|sample| quantize_i16(sample * scale))
            .collect())
    }
}

struct ActiveOverlay {
    samples: Arc<[i16]>,
    /// Start sample offset in the global utterance timeline.
    start_sample: usize,
}

/// Mixes scheduled [`SoundCueAt`] overlays directly into Orator's streaming
/// 24 kHz PCM chunks without extra lookahead latency.
pub(super) struct StreamMixer {
    bank: Arc<CueBank24k>,
    pending: VecDeque<SoundCueAt>,
    active: Vec<ActiveOverlay>,
    cue_gain: f32,
    saw_any_mark: bool,
    eof_flushed: bool,
}

impl StreamMixer {
    pub(super) fn new(bank: Arc<CueBank24k>, cues: &[SoundCueAt], volume: f32) -> Self {
        Self {
            bank,
            pending: cues.iter().copied().collect(),
            active: Vec::new(),
            cue_gain: volume.clamp(0.0, 2.0),
            saw_any_mark: false,
            eof_flushed: false,
        }
    }

    /// Schedules any pending cues whose word marks fell into this chunk, then
    /// overlays all active cues onto `chunk` (covering `[chunk_start, chunk_start + chunk.len())`).
    pub(super) fn mix_chunk(
        &mut self,
        chunk_start: usize,
        chunk: &mut [i16],
        chunk_marks: &[PlaybackMark],
    ) -> Result<(), Error> {
        let chunk_end = chunk_start.saturating_add(chunk.len());
        if !chunk_marks.is_empty() {
            self.saw_any_mark = true;
        }
        self.schedule_for_chunk(chunk_start, chunk_end, chunk_marks)?;
        self.overlay_into(chunk_start, chunk);
        Ok(())
    }

    /// Places any cues that did not match a word mark before speech EOF, then
    /// writes the next chunk of any remaining cue tails and returns the sample
    /// count written (or `Ok(0)` once all overlays have finished).
    pub(super) fn drain_tail(
        &mut self,
        tail_start: usize,
        buf: &mut [i16],
    ) -> Result<usize, Error> {
        if !self.eof_flushed {
            self.eof_flushed = true;
            while let Some(cue) = self.pending.pop_front() {
                let samples = self.bank.get(cue.cue)?;
                self.active.push(ActiveOverlay {
                    samples,
                    start_sample: tail_start,
                });
            }
        }
        let max_end = self
            .active
            .iter()
            .map(|overlay| overlay.start_sample.saturating_add(overlay.samples.len()))
            .max()
            .unwrap_or(0);
        if max_end <= tail_start {
            self.active.clear();
            return Ok(0);
        }
        let len = (max_end - tail_start).min(buf.len());
        let slice = &mut buf[..len];
        slice.fill(0);
        self.overlay_into(tail_start, slice);
        Ok(len)
    }

    fn schedule_for_chunk(
        &mut self,
        chunk_start: usize,
        chunk_end: usize,
        chunk_marks: &[PlaybackMark],
    ) -> Result<(), Error> {
        while let Some(&next) = self.pending.front() {
            let placement = if next.offset == 0 {
                if let Some(first) = chunk_marks.first() {
                    Some(first.sample_offset.clamp(chunk_start, chunk_end))
                } else if !self.saw_any_mark && chunk_end >= MAX_LEADING_ONSET_WAIT_SAMPLES {
                    Some(chunk_start)
                } else {
                    None
                }
            } else {
                chunk_marks
                    .iter()
                    .find(|mark| mark.start_byte >= next.offset || mark.end_byte > next.offset)
                    .map(|mark| mark.sample_offset.clamp(chunk_start, chunk_end))
            };
            let Some(start_sample) = placement else {
                break;
            };
            self.pending.pop_front();
            let samples = self.bank.get(next.cue)?;
            self.active.push(ActiveOverlay {
                samples,
                start_sample,
            });
        }
        Ok(())
    }

    fn overlay_into(&mut self, chunk_start: usize, chunk: &mut [i16]) {
        if self.active.is_empty() {
            return;
        }
        let chunk_end = chunk_start.saturating_add(chunk.len());
        if self.cue_gain > 0.0 {
            for (local_idx, sample) in chunk.iter_mut().enumerate() {
                let global_idx = chunk_start + local_idx;
                let mut cue_sum = 0.0_f32;
                for overlay in &self.active {
                    if let Some(offset) = global_idx.checked_sub(overlay.start_sample)
                        && let Some(&cue_sample) = overlay.samples.get(offset)
                    {
                        cue_sum += f32::from(cue_sample) * self.cue_gain;
                    }
                }
                if cue_sum != 0.0 {
                    *sample = soft_limit_i16(f32::from(*sample) + cue_sum);
                }
            }
        }
        self.active.retain(|overlay| {
            overlay.start_sample.saturating_add(overlay.samples.len()) > chunk_end
        });
    }
}

/// Emits validated UTF-8 word ranges as the hardware playback clock advances.
pub(super) struct WordTracker {
    text_len: usize,
    char_boundaries: Vec<bool>,
    marks: Vec<PlaybackMark>,
    next_index: usize,
    last_start: Option<usize>,
}

impl WordTracker {
    pub(super) fn new(text: &str) -> Self {
        let mut char_boundaries = vec![false; text.len() + 1];
        for (index, _) in text.char_indices() {
            char_boundaries[index] = true;
        }
        char_boundaries[text.len()] = true;
        Self {
            text_len: text.len(),
            char_boundaries,
            marks: Vec::new(),
            next_index: 0,
            last_start: None,
        }
    }

    pub(super) fn push_marks(&mut self, marks: &[PlaybackMark]) {
        self.marks.extend_from_slice(marks);
    }

    pub(super) fn advance(&mut self, played_samples: u64, mut emit: impl FnMut(usize, usize)) {
        while let Some(&mark) = self.marks.get(self.next_index) {
            if (mark.sample_offset as u64) > played_samples {
                break;
            }
            self.next_index += 1;
            if mark.start_byte < mark.end_byte
                && mark.end_byte <= self.text_len
                && self.char_boundaries[mark.start_byte]
                && self.char_boundaries[mark.end_byte]
                && self.last_start.is_none_or(|prev| mark.start_byte >= prev)
            {
                self.last_start = Some(mark.start_byte);
                emit(mark.start_byte, mark.end_byte - mark.start_byte);
            }
        }
    }
}

/// Resamples mono 16-bit PCM from 44.1 kHz to 24 kHz using a Hann-windowed sinc
/// low-pass filter (`half_width = 8` source taps).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap
)]
fn resample_44100_to_24000(input: &[i16]) -> Vec<i16> {
    if input.is_empty() {
        return Vec::new();
    }
    let ratio = f64::from(ORATOR_SAMPLE_RATE) / f64::from(CUE_SOURCE_RATE);
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let inv_ratio = f64::from(CUE_SOURCE_RATE) / f64::from(ORATOR_SAMPLE_RATE);
    let cutoff = ratio * 0.95;
    let half_width: isize = 8;
    let mut output = Vec::with_capacity(out_len);

    for out_idx in 0..out_len {
        let center = (out_idx as f64) * inv_ratio;
        let center_floor = center.floor() as isize;
        let mut acc = 0.0_f64;
        let mut weight_sum = 0.0_f64;
        for tap in -half_width..=half_width {
            let src_idx = center_floor + tap;
            if src_idx < 0 || (src_idx as usize) >= input.len() {
                continue;
            }
            let dist = center - (src_idx as f64);
            let x = dist * cutoff;
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                (PI * x).sin() / (PI * x)
            };
            let norm = (dist / (half_width as f64)).clamp(-1.0, 1.0);
            let window = f64::midpoint(1.0, (PI * norm).cos());
            let weight = sinc * window;
            acc += f64::from(input[src_idx as usize]) * weight;
            weight_sum += weight;
        }
        let sample = if weight_sum.abs() > 1e-9 {
            acc / weight_sum
        } else {
            0.0
        };
        output.push(quantize_i16(sample as f32));
    }
    output
}

fn soft_limit_i16(value: f32) -> i16 {
    let abs = value.abs();
    let limited = if abs <= SOFT_LIMIT_KNEE {
        value
    } else {
        let excess = (abs - SOFT_LIMIT_KNEE) / SOFT_LIMIT_HEADROOM;
        value.signum() * (SOFT_LIMIT_KNEE + SOFT_LIMIT_HEADROOM * excess.tanh())
    };
    quantize_i16(limited)
}

#[allow(clippy::cast_possible_truncation)]
fn quantize_i16(value: f32) -> i16 {
    value
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_all_embedded_cues_to_24khz_without_audio_device() {
        let bank = CueBank24k::new().expect("prepare 24 kHz cues");
        for cue in ALL_CUES {
            let pcm = bank.get(cue).expect("lookup cue");
            assert!(!pcm.is_empty());
            assert!(pcm.iter().any(|&s| s != 0));
        }
        let standalone = bank
            .render_standalone(
                &[
                    SoundCueAt {
                        cue: SoundCue::Top,
                        offset: 0,
                    },
                    SoundCueAt {
                        cue: SoundCue::Blank,
                        offset: 0,
                    },
                ],
                1.0,
            )
            .expect("render standalone pair");
        assert_eq!(
            standalone.len(),
            bank.get(SoundCue::Top)
                .unwrap()
                .len()
                .max(bank.get(SoundCue::Blank).unwrap().len())
        );

        let muted = bank
            .render_standalone(
                &[SoundCueAt {
                    cue: SoundCue::Blank,
                    offset: 0,
                }],
                0.0,
            )
            .expect("muted cue");
        assert!(muted.iter().all(|&s| s == 0));
    }

    #[test]
    fn mixer_places_cues_at_word_mark_sample_offsets_and_drains_tails() {
        let bank = Arc::new(CueBank24k::new().expect("prepare 24 kHz cues"));
        let link_pcm = bank.get(SoundCue::Link).unwrap();
        let cues = [SoundCueAt {
            cue: SoundCue::Link,
            offset: 6,
        }];
        let mut mixer = StreamMixer::new(Arc::clone(&bank), &cues, 1.0);

        // First chunk has word "hello" at offset 0..5 — link cue at offset 6 must not fire yet.
        let mut chunk1 = vec![0i16; 512];
        mixer
            .mix_chunk(
                0,
                &mut chunk1,
                &[PlaybackMark {
                    start_byte: 0,
                    end_byte: 5,
                    sample_offset: 0,
                }],
            )
            .unwrap();
        assert!(chunk1.iter().all(|&s| s == 0));

        // Second chunk has word "world" at offset 6..11 starting at sample 600.
        let mut chunk2 = vec![0i16; 512];
        mixer
            .mix_chunk(
                512,
                &mut chunk2,
                &[PlaybackMark {
                    start_byte: 6,
                    end_byte: 11,
                    sample_offset: 600,
                }],
            )
            .unwrap();
        // Before sample 600 (index 88 in chunk2), output is still silent.
        assert!(chunk2[..88].iter().all(|&s| s == 0));
        // From sample 600 onward, link cue samples match.
        let overlap = chunk2.len() - 88;
        let expected_slice = &link_pcm[..overlap.min(link_pcm.len())];
        assert_eq!(&chunk2[88..88 + expected_slice.len()], expected_slice);

        // Drain the rest of the cue tail after speech EOF at sample 1024.
        let mut drained = Vec::new();
        let mut cursor = 1024;
        let mut buf = [0i16; 256];
        loop {
            let n = mixer.drain_tail(cursor, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            drained.extend_from_slice(&buf[..n]);
            cursor += n;
        }
        assert_eq!(cursor, 600 + link_pcm.len());
        assert_eq!(drained, link_pcm[overlap..]);
    }

    #[test]
    fn word_tracker_emits_monotonic_utf8_boundaries_on_clock_advance() {
        let text = "éclair world";
        let mut tracker = WordTracker::new(text);
        tracker.push_marks(&[
            PlaybackMark {
                start_byte: 0,
                end_byte: 7,
                sample_offset: 100,
            },
            PlaybackMark {
                // Invalid mid-codepoint offset must be ignored safely.
                start_byte: 1,
                end_byte: 7,
                sample_offset: 200,
            },
            PlaybackMark {
                start_byte: 8,
                end_byte: 13,
                sample_offset: 500,
            },
        ]);
        let mut seen = Vec::new();
        tracker.advance(99, |s, l| seen.push((s, l)));
        assert_eq!(seen, []);
        tracker.advance(250, |s, l| seen.push((s, l)));
        assert_eq!(seen, vec![(0, 7)]);
        tracker.advance(500, |s, l| seen.push((s, l)));
        assert_eq!(seen, vec![(0, 7), (8, 5)]);
    }

    #[test]
    fn soft_limiter_is_transparent_below_knee_and_bounded_above() {
        assert_eq!(soft_limit_i16(12_345.0), 12_345);
        assert_eq!(soft_limit_i16(-29_999.0), -29_999);
        let high = soft_limit_i16(60_000.0);
        assert!(high > 30_000);
        let low = soft_limit_i16(-60_000.0);
        assert!(low < -30_000);
    }
}
