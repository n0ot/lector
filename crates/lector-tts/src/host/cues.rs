//! Platform-specific audio cue scheduling, playback, and spoken-fallback orchestration.

use super::{BackendAttempt, NativeEvent, NativeUtteranceId, SpeechEventLog};
use crate::{Backends, Error as TtsError, Features, Tts, protocol::SoundCueAt, server::RpcError};
use anyhow::Result;
use std::{sync::mpsc, time::Duration};

pub(super) type CueStartResult = Option<(BackendAttempt<Option<NativeUtteranceId>>, bool)>;

pub(super) fn supported(backend: Backends, features: Features) -> bool {
    imp::supported(backend, features)
}

/// Per-utterance sound cue and spoken-fallback state.
pub(super) struct UtteranceCues(imp::Utterance);

impl UtteranceCues {
    pub(super) fn new(cues: Vec<SoundCueAt>) -> Self {
        Self(imp::Utterance::new(cues))
    }

    pub(super) fn save_on_pause(&mut self, current_word: usize) {
        self.0.save_on_pause(current_word);
    }
}

/// Coordinates platform-specific audio cues, live overlays, spoken fallback, and idle release.
pub(super) struct CueCoordinator(imp::Coordinator);

impl CueCoordinator {
    pub(super) fn new(
        backend: Backends,
        tts: &Tts,
        sound_cues: bool,
        event_log: Option<&SpeechEventLog>,
    ) -> Result<Self> {
        imp::Coordinator::new(backend, tts, sound_cues, event_log).map(Self)
    }

    pub(super) fn maintain(&mut self) {
        self.0.maintain();
    }

    pub(super) fn play_status_cue(&mut self, tts: &Tts) -> bool {
        self.0.play_status_cue(tts)
    }

    pub(super) fn stop_live_cues(&mut self) {
        self.0.stop_live_cues();
    }

    pub(super) fn on_voice_changed(&mut self) {
        self.0.on_voice_changed();
    }

    pub(super) fn has_active_playback(&self) -> bool {
        self.0.has_active_playback()
    }

    pub(super) fn pause_standalone(&mut self, text: &str) -> bool {
        self.0.pause_standalone(text)
    }

    pub(super) fn resume_standalone(&mut self, text: &str) -> Option<Result<(), RpcError>> {
        self.0.resume_standalone(text)
    }

    pub(super) fn stop_native(&mut self, stopping: Option<NativeUtteranceId>) -> bool {
        self.0.stop_native(stopping)
    }

    pub(super) fn start_speech(
        &mut self,
        tts: &Tts,
        selected_voice: Option<&str>,
        default_volume: f32,
        suffix: &str,
        base: usize,
        utterance: &mut UtteranceCues,
    ) -> Result<CueStartResult, RpcError> {
        self.0.start_speech(
            tts,
            selected_voice,
            default_volume,
            suffix,
            base,
            &mut utterance.0,
        )
    }

    pub(super) fn next_tick(&self, has_active: bool, active_unpaused: bool) -> Option<Duration> {
        self.0.next_tick(has_active, active_unpaused)
    }

    pub(super) fn advance_playback(
        &mut self,
        allow_start: bool,
        events: &mut Vec<NativeEvent>,
    ) -> Option<TtsError> {
        self.0.advance_playback(allow_start, events)
    }

    pub(super) fn fallback_to_spoken_labels(
        tts: &Tts,
        text: &str,
        base: usize,
        utterance: &mut UtteranceCues,
    ) -> Result<BackendAttempt<Option<NativeUtteranceId>>, RpcError> {
        imp::Coordinator::fallback_to_spoken_labels(tts, text, base, &mut utterance.0)
    }

    pub(super) fn observe_live_cue_clock(&mut self) {
        self.0.observe_live_cue_clock();
    }

    pub(super) fn take_batch_events(
        &mut self,
        tts: &Tts,
        native_events: &mpsc::Receiver<NativeEvent>,
        active: Option<(&str, usize, Option<NativeUtteranceId>, &mut UtteranceCues)>,
    ) -> Option<Vec<NativeEvent>> {
        let active = active.map(|(text, base, id, cues)| (text, base, id, &mut cues.0));
        self.0.take_batch_events(tts, native_events, active)
    }

    pub(super) fn before_batch_event(
        &mut self,
        tts: &Tts,
        event: NativeEvent,
        active_cues: Option<&mut UtteranceCues>,
    ) {
        self.0
            .before_batch_event(tts, event, active_cues.map(|cues| &mut cues.0));
    }

    pub(super) fn finish_batch_events(&mut self) {
        self.0.finish_batch_events();
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux", windows))]
    pub(super) fn on_word_range(
        &self,
        utterance: &mut UtteranceCues,
        text: &str,
        native_base: usize,
        start: usize,
        length: usize,
    ) -> Option<usize> {
        self.0
            .on_word_range(&mut utterance.0, text, native_base, start, length)
    }

    pub(super) fn complete_utterance(
        &mut self,
        tts: &Tts,
        utterance: &mut UtteranceCues,
        native_id: &mut Option<NativeUtteranceId>,
        paused: bool,
        allow_cue: bool,
    ) -> Result<bool, TtsError> {
        self.0
            .complete_utterance(tts, &mut utterance.0, native_id, paused, allow_cue)
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    use super::super::{
        BackendAttempt, NativeEvent, NativeUtteranceId, SpeechEventLog, classify_backend_attempt,
        cue_playback::{self, CuePlayback, PreparedCues, ReadbackCache, ReadbackKey},
        write_speech_event,
    };
    use super::CueStartResult;
    use crate::{
        Backends, Error as TtsError, Features, Tts,
        protocol::{SoundCue, SoundCueAt},
        server::RpcError,
        speech_fallback::{
            InsertedLink, MAX_LINK_ANNOUNCEMENT_BYTES, append_cue_announcement, canonical_offset,
        },
    };
    use anyhow::Result;
    use std::{sync::mpsc, time::Duration};

    pub(super) fn supported(backend: Backends, features: Features) -> bool {
        #[cfg(target_os = "macos")]
        if backend == Backends::Orator {
            return features.sound_cues;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = features;
        backend == Backends::AvFoundation && cue_playback::supported()
    }

    pub(super) struct SpokenFallback {
        text: String,
        announcements: Vec<InsertedLink>,
        playback_base: usize,
        word: usize,
    }

    impl SpokenFallback {
        fn new(text: &str, cues: &[SoundCueAt]) -> Self {
            let mut announcements = Vec::with_capacity(cues.len());
            let spoken_text = if let [cue] = cues
                && text.is_empty()
            {
                cue.cue.spoken_label().to_owned()
            } else {
                let mut spoken_text =
                    String::with_capacity(text.len() + cues.len() * MAX_LINK_ANNOUNCEMENT_BYTES);
                let mut previous = 0;
                for cue in cues {
                    spoken_text.push_str(&text[previous..cue.offset]);
                    announcements.push(append_cue_announcement(
                        &mut spoken_text,
                        text,
                        cue.offset,
                        cue.cue,
                    ));
                    previous = cue.offset;
                }
                spoken_text.push_str(&text[previous..]);
                spoken_text
            };
            Self {
                text: spoken_text,
                announcements,
                playback_base: 0,
                word: 0,
            }
        }

        fn report_word(&mut self, start: usize) -> Option<usize> {
            let absolute = self.playback_base.checked_add(start)?;
            if !self.text.is_char_boundary(absolute) {
                return None;
            }
            self.word = absolute;
            Some(canonical_offset(absolute, &self.announcements))
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DirectionPlayback {
        Pending,
        Played,
        Failed,
    }

    impl DirectionPlayback {
        fn needs_label(self, naturally_completed: bool) -> bool {
            naturally_completed && self != Self::Played
        }

        fn shows_missing_word_ranges(self, saw_range: bool) -> bool {
            self == Self::Pending && !saw_range
        }
    }

    fn have_live_link_onsets(text: &str, cues: &[SoundCueAt]) -> bool {
        use unicode_segmentation::UnicodeSegmentation;
        let mut words = text
            .unicode_word_indices()
            .map(|(offset, _)| offset)
            .peekable();
        !cues.is_empty()
            && cues.iter().all(|cue| {
                if cue.cue != SoundCue::Link {
                    return false;
                }
                while words.next_if(|offset| *offset < cue.offset).is_some() {}
                words.next_if_eq(&cue.offset).is_some()
            })
    }

    #[derive(Default)]
    struct LiveLinks {
        next: usize,
        missed: usize,
        saw_range: bool,
    }

    impl LiveLinks {
        fn skip_before(&mut self, cues: &[SoundCueAt], offset: usize) {
            let skipped = cues[self.next..].partition_point(|cue| cue.offset < offset);
            self.next += skipped;
            self.missed += skipped;
        }

        fn take_onset(&mut self, cues: &[SoundCueAt], offset: usize, current: bool) -> bool {
            self.skip_before(cues, offset);
            if current && cues.get(self.next).is_some_and(|cue| cue.offset == offset) {
                self.next += 1;
                return true;
            }
            false
        }
    }

    struct LiveCue {
        native_id: NativeUtteranceId,
        cue: SoundCue,
        playback: DirectionPlayback,
        clock_logged: bool,
        saw_range: bool,
        cache_key: Option<ReadbackKey>,
    }

    #[derive(Clone, Copy, Default)]
    struct NativeWordBatch {
        last_range: Option<usize>,
        ended: bool,
    }

    impl NativeWordBatch {
        fn inspect(events: &[NativeEvent], id: NativeUtteranceId) -> Self {
            let mut batch = Self::default();
            for event in events {
                match *event {
                    NativeEvent::Range {
                        id: native_id,
                        length,
                        start,
                    } if native_id == id && length != 0 => {
                        batch.last_range = Some(start);
                    }
                    NativeEvent::Completed(native_id) | NativeEvent::Cancelled(native_id)
                        if native_id == id =>
                    {
                        batch.ended = true;
                    }
                    _ => {}
                }
            }
            batch
        }
    }

    pub(super) struct Utterance {
        cues: Vec<SoundCueAt>,
        fallback: Option<SpokenFallback>,
        completion_label: Option<String>,
        live_links: Option<LiveLinks>,
        missed_links: usize,
    }

    impl Utterance {
        pub(super) fn new(cues: Vec<SoundCueAt>) -> Self {
            Self {
                cues,
                fallback: None,
                completion_label: None,
                live_links: None,
                missed_links: 0,
            }
        }

        pub(super) fn save_on_pause(&mut self, current_word: usize) {
            if let Some(mut links) = self.live_links.take() {
                links.skip_before(&self.cues, current_word);
                self.missed_links += links.missed;
                self.cues.drain(..links.next);
            }
        }

        fn cues_from(&self, base: usize) -> Vec<SoundCueAt> {
            self.cues
                .iter()
                .filter_map(|cue| {
                    Some(SoundCueAt {
                        cue: cue.cue,
                        offset: if cue.cue == SoundCue::Link {
                            cue.offset.checked_sub(base)?
                        } else {
                            // A retained direction has not announced yet. Its
                            // onset moves to the beginning of the resumed suffix.
                            0
                        },
                    })
                })
                .collect()
        }
    }

    pub(super) struct Coordinator {
        backend_managed_cues: bool,
        cue_playback: Option<CuePlayback>,
        prepared_cues: PreparedCues,
        readback_cache: ReadbackCache,
        live_cue: Option<LiveCue>,
        live_word_ranges: bool,
        cue_event_log: Option<SpeechEventLog>,
        pending_live_cue_batch: Option<(NativeUtteranceId, NativeWordBatch)>,
    }

    impl Coordinator {
        pub(super) fn new(
            backend: Backends,
            tts: &Tts,
            sound_cues: bool,
            event_log: Option<&SpeechEventLog>,
        ) -> Result<Self> {
            #[cfg(target_os = "macos")]
            let backend_managed_cues = backend == Backends::Orator;
            #[cfg(not(target_os = "macos"))]
            let backend_managed_cues = {
                let _ = backend;
                false
            };
            let prepared_cues = if sound_cues && !backend_managed_cues {
                PreparedCues::new(tts.get_volume()?)
            } else {
                PreparedCues::default()
            };
            Ok(Self {
                backend_managed_cues,
                cue_playback: None,
                prepared_cues,
                readback_cache: ReadbackCache::default(),
                live_cue: None,
                live_word_ranges: true,
                cue_event_log: event_log.cloned(),
                pending_live_cue_batch: None,
            })
        }

        pub(super) fn maintain(&mut self) {
            if self.backend_managed_cues {
                return;
            }
            if self.readback_cache.advance(&self.prepared_cues)
                && let Some(log) = &self.cue_event_log
            {
                write_speech_event(log, "directional-cue-cache-ready");
            }
            self.prepared_cues.idle();
        }

        pub(super) fn play_status_cue(&mut self, tts: &Tts) -> bool {
            #[cfg(target_os = "macos")]
            if self.backend_managed_cues {
                return tts.play_status_cue().unwrap_or(false);
            }
            tts.get_volume()
                .and_then(|volume| self.prepared_cues.play_status_notification(volume))
                .is_ok()
        }

        pub(super) fn stop_live_cues(&mut self) {
            if let Some(direction) = self.live_cue.take() {
                self.prepared_cues.stop(direction.cue);
            }
            self.prepared_cues.stop(SoundCue::Link);
        }

        pub(super) fn on_voice_changed(&mut self) {
            self.live_word_ranges = true;
        }

        pub(super) fn has_active_playback(&self) -> bool {
            self.cue_playback.is_some()
        }

        pub(super) fn pause_standalone(&mut self, text: &str) -> bool {
            if text.is_empty()
                && let Some(playback) = &mut self.cue_playback
            {
                playback.pause();
                return true;
            }
            false
        }

        pub(super) fn resume_standalone(&mut self, text: &str) -> Option<Result<(), RpcError>> {
            if text.is_empty()
                && let Some(playback) = &mut self.cue_playback
            {
                return Some(
                    playback
                        .resume()
                        .map_err(|error| RpcError::internal_error(error.to_string())),
                );
            }
            None
        }

        pub(super) fn stop_native(&mut self, stopping: Option<NativeUtteranceId>) -> bool {
            self.stop_live_cues();
            if self
                .cue_playback
                .as_ref()
                .is_some_and(|playback| Some(playback.id()) == stopping)
            {
                self.cue_playback.take();
                return true;
            }
            false
        }

        pub(super) fn start_speech(
            &mut self,
            tts: &Tts,
            selected_voice: Option<&str>,
            default_volume: f32,
            suffix: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<CueStartResult, RpcError> {
            #[cfg(target_os = "macos")]
            if self.backend_managed_cues {
                let cues = utterance.cues_from(base);
                if !cues.is_empty() {
                    let result = classify_backend_attempt(tts.speak_with_cues(suffix, &cues))?;
                    let update_base = matches!(result, BackendAttempt::Completed(_));
                    return Ok(Some((result, update_base)));
                }
                return Ok(None);
            }
            if let Some(label) = &utterance.completion_label {
                return Ok(Some((
                    classify_backend_attempt(tts.speak(label, false))?,
                    false,
                )));
            }
            if let Some(fallback) = &mut utterance.fallback {
                self.readback_cache.retain_request(None);
                let result =
                    classify_backend_attempt(tts.speak(&fallback.text[fallback.word..], false))?;
                if matches!(result, BackendAttempt::Completed(_)) {
                    fallback.playback_base = fallback.word;
                }
                return Ok(Some((result, false)));
            }
            let cues = utterance.cues_from(base);
            if suffix.is_empty() && !cues.is_empty() {
                return self
                    .start_standalone_cue(tts, default_volume, suffix, &cues, utterance)
                    .map(Some);
            }
            if let [cue] = cues.as_slice()
                && cue.cue != SoundCue::Link
            {
                return self
                    .start_live_cue(tts, selected_voice, suffix, base, utterance, cue)
                    .map(Some);
            }
            self.readback_cache.retain_request(None);
            if self.live_word_ranges && have_live_link_onsets(suffix, &cues) {
                let volume = tts
                    .get_volume()
                    .map_err(|error| RpcError::internal_error(error.to_string()))?;
                if let Err(error) = self.prepared_cues.prepare(SoundCue::Link, volume) {
                    eprintln!("lector-tts: {error}; speaking cue labels");
                    return Self::start_spoken_fallback(tts, suffix, &cues, utterance).map(Some);
                }
                let result = classify_backend_attempt(tts.speak(suffix, false))?;
                let update_base = matches!(result, BackendAttempt::Completed(Some(_)));
                if update_base {
                    utterance.cues.retain(|cue| cue.offset >= base);
                    utterance.live_links = Some(LiveLinks::default());
                }
                return Ok(Some((result, update_base)));
            }
            if !cues.is_empty() {
                match CuePlayback::new(tts, suffix, cues.clone(), selected_voice) {
                    Ok(playback) => {
                        let id = playback.id();
                        self.cue_playback = Some(playback);
                        return Ok(Some((BackendAttempt::Completed(Some(id)), true)));
                    }
                    Err(error) => {
                        eprintln!("lector-tts: {error}; speaking cue labels");
                        return Self::start_spoken_fallback(tts, suffix, &cues, utterance)
                            .map(Some);
                    }
                }
            }
            Ok(None)
        }

        fn start_live_cue(
            &mut self,
            tts: &Tts,
            selected_voice: Option<&str>,
            suffix: &str,
            base: usize,
            utterance: &mut Utterance,
            cue: &SoundCueAt,
        ) -> Result<(BackendAttempt<Option<NativeUtteranceId>>, bool), RpcError> {
            // Use labels when there is no evidence that this text and
            // voice will provide a word onset for live playback.
            if !suffix.chars().any(char::is_alphanumeric) {
                self.readback_cache.retain_request(None);
                return Self::start_spoken_fallback(
                    tts,
                    suffix,
                    &utterance.cues_from(base),
                    utterance,
                );
            }
            let cache_key = cue
                .cue
                .is_direction()
                .then(|| ReadbackKey::new(tts, suffix, cue.cue, selected_voice))
                .flatten();
            self.readback_cache.retain_request(cache_key.as_ref());
            let volume = tts
                .get_volume()
                .map_err(|error| RpcError::internal_error(error.to_string()))?;
            if let Some(key) = &cache_key
                && let Some(playback) = self.readback_cache.play(key, volume, &self.prepared_cues)
            {
                if let Some(log) = &self.cue_event_log {
                    write_speech_event(log, "directional-cue-cache-hit");
                    write_speech_event(log, "directional-cue-begin");
                }
                let id = playback.id();
                self.cue_playback = Some(playback);
                return Ok((BackendAttempt::Completed(Some(id)), true));
            }
            if !self.live_word_ranges {
                return Self::start_spoken_fallback(
                    tts,
                    suffix,
                    &utterance.cues_from(base),
                    utterance,
                );
            }
            if let Err(error) = self.prepared_cues.prepare(cue.cue, volume) {
                eprintln!("lector-tts: {error}; falling back to speech");
                return Self::start_spoken_fallback(
                    tts,
                    suffix,
                    &utterance.cues_from(base),
                    utterance,
                );
            }
            // The system mixes these live sources at their normal levels. The
            // host can inspect and limit peaks only on the rendered PCM route.
            let result = classify_backend_attempt(tts.speak(suffix, false))?;
            let update_base = matches!(result, BackendAttempt::Completed(Some(_)));
            if let BackendAttempt::Completed(Some(native_id)) = result {
                self.live_cue = Some(LiveCue {
                    native_id,
                    cue: cue.cue,
                    playback: DirectionPlayback::Pending,
                    clock_logged: false,
                    saw_range: false,
                    cache_key,
                });
            }
            Ok((result, update_base))
        }

        fn start_standalone_cue(
            &mut self,
            tts: &Tts,
            default_volume: f32,
            suffix: &str,
            cues: &[SoundCueAt],
            utterance: &mut Utterance,
        ) -> Result<(BackendAttempt<Option<NativeUtteranceId>>, bool), RpcError> {
            self.readback_cache.retain_request(None);
            match CuePlayback::standalone(cues, default_volume, &self.prepared_cues) {
                Ok(playback) => {
                    let id = playback.id();
                    self.cue_playback = Some(playback);
                    Ok((BackendAttempt::Completed(Some(id)), true))
                }
                Err(error) => {
                    eprintln!("lector-tts: {error}; speaking cue labels");
                    Self::start_spoken_fallback(tts, suffix, cues, utterance)
                }
            }
        }

        fn start_spoken_fallback(
            tts: &Tts,
            suffix: &str,
            cues: &[SoundCueAt],
            utterance: &mut Utterance,
        ) -> Result<(BackendAttempt<Option<NativeUtteranceId>>, bool), RpcError> {
            let fallback = SpokenFallback::new(suffix, cues);
            let result = classify_backend_attempt(tts.speak(&fallback.text, false))?;
            let update_base = matches!(result, BackendAttempt::Completed(_));
            if update_base {
                utterance.fallback = Some(fallback);
                utterance.cues.clear();
            }
            Ok((result, update_base))
        }

        pub(super) fn next_tick(
            &self,
            has_active: bool,
            active_unpaused: bool,
        ) -> Option<Duration> {
            // Sample-clock playback and render deadlines still need a timed
            // check while active. Native speech itself wakes through callbacks.
            let playback_active = self.cue_playback.is_some() && active_unpaused;
            let observing_live_cue = self.cue_event_log.is_some()
                && has_active
                && self.live_cue.as_ref().is_some_and(|direction| {
                    direction.playback == DirectionPlayback::Played && !direction.clock_logged
                });
            if playback_active || observing_live_cue || self.readback_cache.needs_poll() {
                return Some(Duration::from_millis(10));
            }
            self.prepared_cues.idle_timeout()
        }

        pub(super) fn advance_playback(
            &mut self,
            allow_start: bool,
            events: &mut Vec<NativeEvent>,
        ) -> Option<TtsError> {
            let mut playback = self.cue_playback.take()?;
            if let Some(log) = &self.cue_event_log
                && playback.observe_cached_clock()
            {
                write_speech_event(log, "directional-cue-playing");
            }
            let advanced =
                playback.advance(allow_start, &self.prepared_cues, |event| events.push(event));
            match advanced {
                Ok(false) => {
                    self.cue_playback = Some(playback);
                    None
                }
                Ok(true) => None,
                Err(error) => Some(error),
            }
        }

        pub(super) fn fallback_to_spoken_labels(
            tts: &Tts,
            text: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<BackendAttempt<Option<NativeUtteranceId>>, RpcError> {
            let cues = utterance.cues_from(base);
            let (result, _) = Self::start_spoken_fallback(tts, &text[base..], &cues, utterance)?;
            Ok(result)
        }

        pub(super) fn observe_live_cue_clock(&mut self) {
            if let (Some(log), Some(direction)) = (&self.cue_event_log, &mut self.live_cue)
                && direction.playback == DirectionPlayback::Played
                && !direction.clock_logged
                && self.prepared_cues.clock_is_advancing(direction.cue)
            {
                direction.clock_logged = true;
                let event = if direction.cue == SoundCue::ProgramStatus {
                    "program-status-cue-playing"
                } else {
                    "directional-cue-playing"
                };
                write_speech_event(log, event);
            }
        }

        pub(super) fn take_batch_events(
            &mut self,
            tts: &Tts,
            native_events: &mpsc::Receiver<NativeEvent>,
            active: Option<(&str, usize, Option<NativeUtteranceId>, &mut Utterance)>,
        ) -> Option<Vec<NativeEvent>> {
            if let Some((text, native_base, Some(id), utterance)) = active
                && utterance.live_links.is_some()
            {
                let events: Vec<_> = native_events.try_iter().collect();
                let batch = NativeWordBatch::inspect(&events, id);
                if let Some(start) = batch.last_range
                    && let Some(links) = &mut utterance.live_links
                    && text.is_char_boundary(native_base.saturating_add(start))
                    && links.take_onset(&utterance.cues, native_base + start, !batch.ended)
                {
                    if tts.is_speaking().unwrap_or(false)
                        && let Ok(volume) = tts.get_volume()
                        && self.prepared_cues.play_link(volume).is_ok()
                    {
                        if let Some(log) = &self.cue_event_log {
                            write_speech_event(log, "link-cue-begin");
                        }
                    } else {
                        links.missed += 1;
                    }
                }
                self.pending_live_cue_batch = None;
                return Some(events);
            }
            if let Some(direction) = &mut self.live_cue
                && direction.playback == DirectionPlayback::Pending
            {
                let id = direction.native_id;
                let events: Vec<_> = native_events.try_iter().collect();
                // A short utterance can report a word and completion between ticks.
                // Never start a directional sound once speech has ended.
                let batch = NativeWordBatch::inspect(&events, id);
                direction.saw_range |= batch.last_range.is_some();
                self.pending_live_cue_batch = Some((id, batch));
                return Some(events);
            }
            None
        }

        pub(super) fn before_batch_event(
            &mut self,
            tts: &Tts,
            event: NativeEvent,
            active_cues: Option<&mut Utterance>,
        ) {
            if let Some((id, batch)) = self.pending_live_cue_batch
                && !batch.ended
                && let NativeEvent::Range {
                    id: native_id,
                    length,
                    start,
                } = event
                && native_id == id
                && length != 0
            {
                if batch.last_range == Some(start) {
                    self.play_live_cue(tts, id, active_cues);
                } else if let Some(cue) = &mut self.live_cue
                    && cue.playback == DirectionPlayback::Pending
                {
                    // The matching word has already passed. Keep the spoken fallback.
                    cue.playback = DirectionPlayback::Failed;
                }
            }
        }

        pub(super) fn finish_batch_events(&mut self) {
            self.pending_live_cue_batch = None;
        }

        fn play_live_cue(
            &mut self,
            tts: &Tts,
            id: NativeUtteranceId,
            active_cues: Option<&mut Utterance>,
        ) {
            if let Some(direction) = &mut self.live_cue
                && direction.native_id == id
                && direction.playback == DirectionPlayback::Pending
                && tts.is_speaking().unwrap_or(false)
            {
                match self.prepared_cues.play(direction.cue) {
                    Ok(()) => {
                        direction.playback = DirectionPlayback::Played;
                        if let Some(utterance) = active_cues {
                            utterance.cues.clear();
                        }
                        if let Some(key) = direction.cache_key.take() {
                            self.readback_cache.request(key);
                        }
                        if let Some(log) = &self.cue_event_log {
                            write_speech_event(
                                log,
                                match direction.cue {
                                    SoundCue::ProgramStatus => "program-status-cue-begin",
                                    SoundCue::LinkExit => "link-cue-begin",
                                    _ => "directional-cue-begin",
                                },
                            );
                        }
                    }
                    Err(error) => {
                        direction.playback = DirectionPlayback::Failed;
                        eprintln!("lector-tts: {error}");
                    }
                }
            }
        }

        pub(super) fn on_word_range(
            &self,
            utterance: &mut Utterance,
            text: &str,
            native_base: usize,
            start: usize,
            length: usize,
        ) -> Option<usize> {
            if utterance.completion_label.is_some() {
                return None;
            }
            let start = if let Some(fallback) = &mut utterance.fallback {
                fallback.report_word(start)?
            } else {
                start
            };
            if text.is_empty() {
                return None;
            }
            let position = native_base.saturating_add(start);
            if position > text.len() || !text.is_char_boundary(position) {
                return None;
            }
            // Mixed playback has reached this word, so its cues have fired.
            let direction_pending = self
                .live_cue
                .as_ref()
                .is_some_and(|direction| direction.playback != DirectionPlayback::Played);
            if let Some(links) = &mut utterance.live_links {
                links.saw_range |= length != 0;
            } else if !direction_pending {
                utterance
                    .cues
                    .retain(|cue| cue.offset >= position.saturating_add(length));
            }
            Some(position)
        }

        pub(super) fn complete_utterance(
            &mut self,
            tts: &Tts,
            utterance: &mut Utterance,
            native_id: &mut Option<NativeUtteranceId>,
            paused: bool,
            allow_cue: bool,
        ) -> Result<bool, TtsError> {
            if let Some(links) = utterance.live_links.take() {
                if allow_cue && !paused && !links.saw_range {
                    self.live_word_ranges = false;
                }
                utterance.missed_links += links.missed + utterance.cues.len() - links.next;
            }
            if allow_cue && !paused && utterance.missed_links > 0 {
                let total = std::mem::take(&mut utterance.missed_links);
                let label = if total == 1 {
                    "link".into()
                } else {
                    format!("{total} links")
                };
                return Self::speak_completion_label(tts, utterance, native_id, label);
            }
            if !self.live_cue.as_ref().is_some_and(|direction| {
                direction.playback != DirectionPlayback::Played
                    && Some(direction.native_id) == *native_id
            }) {
                return Ok(false);
            }
            let direction = self.live_cue.take().expect("unfinished direction checked");
            if !direction.playback.needs_label(allow_cue && !paused) {
                return Ok(false);
            }
            // Only missing word ranges establish that this voice cannot supply a
            // live onset. Delayed delivery or a player failure affects this cue.
            if direction
                .playback
                .shows_missing_word_ranges(direction.saw_range)
            {
                self.live_word_ranges = false;
            }
            if direction.saw_range
                && let Some(key) = direction.cache_key
            {
                self.readback_cache.request(key);
            }
            let label = direction.cue.spoken_label();
            if label.is_empty() {
                return Ok(false);
            }
            Self::speak_completion_label(tts, utterance, native_id, label.into())
        }

        fn speak_completion_label(
            tts: &Tts,
            utterance: &mut Utterance,
            native_id: &mut Option<NativeUtteranceId>,
            label: String,
        ) -> Result<bool, TtsError> {
            let id = tts
                .speak(&label, false)?
                .ok_or(TtsError::OperationFailed("identify spoken cue fallback"))?;
            *native_id = Some(id);
            utterance.completion_label = Some(label);
            utterance.cues.clear();
            Ok(true)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{
            DirectionPlayback, LiveLinks, NativeWordBatch, SpokenFallback, Utterance,
            have_live_link_onsets,
        };
        use crate::{
            UtteranceId as NativeUtteranceId,
            host::NativeEvent,
            protocol::{SoundCue, SoundCueAt},
        };

        #[test]
        fn late_or_missing_native_ranges_keep_the_direction_pending_for_spoken_fallback() {
            let id = NativeUtteranceId::AvFoundation(1);
            let unrelated = NativeUtteranceId::AvFoundation(2);
            let range = NativeEvent::Range {
                id,
                start: 0,
                length: 3,
            };

            let live = NativeWordBatch::inspect(&[range, NativeEvent::Completed(unrelated)], id);
            assert!(live.last_range.is_some() && !live.ended);
            let later = NativeEvent::Range {
                id,
                start: 4,
                length: 2,
            };
            let last = NativeEvent::Range {
                id,
                start: 7,
                length: 3,
            };
            let queued = NativeWordBatch::inspect(&[range, later, last], id);
            assert_eq!(queued.last_range, Some(7));
            let coalesced = NativeWordBatch::inspect(&[range, NativeEvent::Completed(id)], id);
            assert!(coalesced.last_range.is_some() && coalesced.ended);
            let absent = NativeWordBatch::inspect(&[NativeEvent::Completed(id)], id);
            assert!(absent.last_range.is_none() && absent.ended);
            assert!(DirectionPlayback::Pending.needs_label(true));
            assert!(DirectionPlayback::Failed.needs_label(true));
            assert!(!DirectionPlayback::Played.needs_label(true));
            assert!(!DirectionPlayback::Pending.needs_label(false));
            assert!(!DirectionPlayback::Failed.needs_label(false));

            // A coalesced range or failed audio output on A does not disable
            // its voice's live route when B reports a usable range.
            for playback in [DirectionPlayback::Pending, DirectionPlayback::Failed] {
                assert!(!playback.shows_missing_word_ranges(coalesced.last_range.is_some()));
            }
            assert!(
                DirectionPlayback::Pending.shows_missing_word_ranges(absent.last_range.is_some())
            );
        }

        #[test]
        fn live_links_skip_stale_onsets_and_keep_the_remaining_cue_on_pause() {
            let text = "one two three four";
            let cues = [0, 4, 8, 14].map(|offset| SoundCueAt {
                cue: SoundCue::Link,
                offset,
            });
            assert!(have_live_link_onsets(text, &cues));
            assert!(!have_live_link_onsets(
                text,
                &[SoundCueAt {
                    cue: SoundCue::Link,
                    offset: 5
                }]
            ));
            let mut links = LiveLinks::default();
            // A batch with callbacks for "one" and then "two" can play only
            // "two", and a repeated callback must not replay that cue.
            assert!(links.take_onset(&cues, 4, true));
            assert!(!links.take_onset(&cues, 4, true));
            assert_eq!(links.missed, 1);
            assert!(!links.take_onset(&cues, 8, false));

            let mut utterance = Utterance {
                cues: cues.to_vec(),
                fallback: None,
                completion_label: None,
                live_links: Some(links),
                missed_links: 0,
            };
            utterance.save_on_pause(8);
            utterance.save_on_pause(8);
            assert_eq!(utterance.missed_links, 1);
            assert_eq!(
                utterance
                    .cues_from(8)
                    .iter()
                    .map(|cue| cue.offset)
                    .collect::<Vec<_>>(),
                [0, 6]
            );
        }

        #[test]
        fn spoken_cues_map_native_offsets_across_pause_and_resume() {
            let mut fallback = SpokenFallback::new(
                "éclair and apple",
                &[
                    SoundCueAt {
                        cue: SoundCue::Link,
                        offset: 0,
                    },
                    SoundCueAt {
                        cue: SoundCue::Link,
                        offset: 12,
                    },
                ],
            );
            assert_eq!(fallback.text, "link éclair and link apple");
            assert_eq!(fallback.report_word(0), Some(0));
            assert_eq!(fallback.report_word(5), Some(0));
            assert_eq!(fallback.report_word(6), None);
            assert_eq!(fallback.report_word(13), Some(8));

            fallback.playback_base = fallback.word;
            assert_eq!(&fallback.text[fallback.word..], "and link apple");
            assert_eq!(fallback.report_word(0), Some(8));
            assert_eq!(fallback.report_word(4), Some(12));
            assert_eq!(fallback.report_word(9), Some(12));

            let blank = SpokenFallback::new(
                "",
                &[SoundCueAt {
                    cue: SoundCue::Blank,
                    offset: 0,
                }],
            );
            assert_eq!(blank.text, "blank");
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::super::{
        BackendAttempt, NativeEvent, NativeUtteranceId, SpeechEventLog, classify_backend_attempt,
    };
    use super::CueStartResult;
    use crate::{
        Backends, Error as TtsError, Features, Tts, protocol::SoundCueAt, server::RpcError,
    };
    use anyhow::Result;
    use std::{sync::mpsc, time::Duration};

    pub(super) fn supported(_backend: Backends, features: Features) -> bool {
        features.sound_cues
    }

    pub(super) struct Utterance {
        cues: Vec<SoundCueAt>,
    }

    #[allow(clippy::unused_self)]
    impl Utterance {
        pub(super) fn new(cues: Vec<SoundCueAt>) -> Self {
            Self { cues }
        }

        pub(super) fn save_on_pause(&mut self, current_word: usize) {
            let _ = current_word;
        }

        fn cues_from(&self, base: usize) -> Vec<SoundCueAt> {
            self.cues
                .iter()
                .filter_map(|cue| {
                    Some(SoundCueAt {
                        cue: cue.cue,
                        offset: if cue.cue == crate::protocol::SoundCue::Link {
                            cue.offset.checked_sub(base)?
                        } else {
                            0
                        },
                    })
                })
                .collect()
        }
    }

    pub(super) struct Coordinator {
        backend: Backends,
        notification_audio: Option<crate::backends::NotificationAudio>,
    }

    #[allow(clippy::unused_self)]
    impl Coordinator {
        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn new(
            backend: Backends,
            tts: &Tts,
            sound_cues: bool,
            event_log: Option<&SpeechEventLog>,
        ) -> Result<Self> {
            let _ = (tts, sound_cues, event_log);
            Ok(Self {
                backend,
                notification_audio: None,
            })
        }

        pub(super) fn maintain(&mut self) {}

        pub(super) fn play_status_cue(&mut self, tts: &Tts) -> bool {
            if self.backend == Backends::Orator {
                return tts.play_status_cue().unwrap_or(false);
            }
            if self.notification_audio.is_none() {
                self.notification_audio = crate::backends::NotificationAudio::new().ok();
            }
            self.notification_audio.as_mut().is_some_and(|audio| {
                audio
                    .play(&[crate::protocol::SoundCue::ProgramStatus])
                    .is_ok()
            })
        }

        pub(super) fn stop_live_cues(&mut self) {}

        pub(super) fn on_voice_changed(&mut self) {}

        pub(super) fn has_active_playback(&self) -> bool {
            false
        }

        pub(super) fn pause_standalone(&mut self, text: &str) -> bool {
            let _ = text;
            false
        }

        pub(super) fn resume_standalone(&mut self, text: &str) -> Option<Result<(), RpcError>> {
            let _ = text;
            None
        }

        pub(super) fn stop_native(&mut self, stopping: Option<NativeUtteranceId>) -> bool {
            let _ = stopping;
            false
        }

        pub(super) fn start_speech(
            &mut self,
            tts: &Tts,
            selected_voice: Option<&str>,
            default_volume: f32,
            suffix: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<CueStartResult, RpcError> {
            let _ = (selected_voice, default_volume);
            if self.backend == Backends::Orator {
                let cues = utterance.cues_from(base);
                if !cues.is_empty() {
                    let result = classify_backend_attempt(tts.speak_with_cues(suffix, &cues))?;
                    let update_base = matches!(result, BackendAttempt::Completed(_));
                    return Ok(Some((result, update_base)));
                }
                return Ok(None);
            }
            if !utterance.cues.is_empty() {
                // NVDA restarts at the beginning. Its markers use offsets in the original text.
                debug_assert_eq!(base, 0);
                return Ok(Some((
                    classify_backend_attempt(tts.speak_with_cues(suffix, &utterance.cues))?,
                    false,
                )));
            }
            Ok(None)
        }

        pub(super) fn next_tick(
            &self,
            has_active: bool,
            active_unpaused: bool,
        ) -> Option<Duration> {
            let _ = (has_active, active_unpaused);
            self.notification_audio
                .is_some()
                .then_some(Duration::from_millis(10))
        }

        pub(super) fn advance_playback(
            &mut self,
            allow_start: bool,
            events: &mut Vec<NativeEvent>,
        ) -> Option<TtsError> {
            let _ = events;
            if allow_start
                && self
                    .notification_audio
                    .as_ref()
                    .is_some_and(|audio| !matches!(audio.is_playing(), Ok(true)))
            {
                // Release finished or invalidated streams. The next notification
                // opens the current default endpoint independently of speech.
                self.notification_audio = None;
            }
            None
        }

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn fallback_to_spoken_labels(
            tts: &Tts,
            text: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<BackendAttempt<Option<NativeUtteranceId>>, RpcError> {
            let _ = (tts, text, base, utterance);
            Ok(BackendAttempt::Completed(None))
        }

        pub(super) fn observe_live_cue_clock(&mut self) {}

        pub(super) fn take_batch_events(
            &mut self,
            tts: &Tts,
            native_events: &mpsc::Receiver<NativeEvent>,
            active: Option<(&str, usize, Option<NativeUtteranceId>, &mut Utterance)>,
        ) -> Option<Vec<NativeEvent>> {
            let _ = (tts, native_events, active);
            None
        }

        pub(super) fn before_batch_event(
            &mut self,
            tts: &Tts,
            event: NativeEvent,
            active_cues: Option<&mut Utterance>,
        ) {
            let _ = (tts, event, active_cues);
        }

        pub(super) fn finish_batch_events(&mut self) {}

        pub(super) fn on_word_range(
            &self,
            utterance: &mut Utterance,
            text: &str,
            native_base: usize,
            start: usize,
            length: usize,
        ) -> Option<usize> {
            if text.is_empty() {
                return None;
            }
            let position = native_base.saturating_add(start);
            if position > text.len() || !text.is_char_boundary(position) {
                return None;
            }
            utterance
                .cues
                .retain(|cue| cue.offset >= position.saturating_add(length));
            Some(position)
        }

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn complete_utterance(
            &mut self,
            tts: &Tts,
            utterance: &mut Utterance,
            native_id: &mut Option<NativeUtteranceId>,
            paused: bool,
            allow_cue: bool,
        ) -> Result<bool, TtsError> {
            let _ = (tts, utterance, native_id, paused, allow_cue);
            Ok(false)
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::super::{
        BackendAttempt, NativeEvent, NativeUtteranceId, SpeechEventLog, classify_backend_attempt,
    };
    use super::CueStartResult;
    use crate::{
        Backends, Error as TtsError, Features, Tts,
        protocol::{SoundCue, SoundCueAt},
        server::RpcError,
    };
    use anyhow::Result;
    use std::{sync::mpsc, time::Duration};

    pub(super) fn supported(_backend: Backends, features: Features) -> bool {
        features.sound_cues
    }

    pub(super) struct Utterance {
        cues: Vec<SoundCueAt>,
    }

    #[allow(clippy::unused_self)]
    impl Utterance {
        pub(super) fn new(cues: Vec<SoundCueAt>) -> Self {
            Self { cues }
        }

        pub(super) fn save_on_pause(&mut self, current_word: usize) {
            let _ = current_word;
        }

        fn cues_from(&self, base: usize) -> Vec<SoundCueAt> {
            self.cues
                .iter()
                .filter_map(|cue| {
                    Some(SoundCueAt {
                        cue: cue.cue,
                        offset: if cue.cue == SoundCue::Link {
                            cue.offset.checked_sub(base)?
                        } else {
                            0
                        },
                    })
                })
                .collect()
        }
    }

    pub(super) struct Coordinator;

    #[allow(clippy::unused_self)]
    impl Coordinator {
        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn new(
            backend: Backends,
            tts: &Tts,
            sound_cues: bool,
            event_log: Option<&SpeechEventLog>,
        ) -> Result<Self> {
            let _ = (backend, tts, sound_cues, event_log);
            Ok(Self)
        }

        pub(super) fn maintain(&mut self) {}

        pub(super) fn play_status_cue(&mut self, tts: &Tts) -> bool {
            tts.play_status_cue().unwrap_or(false)
        }

        pub(super) fn stop_live_cues(&mut self) {}

        pub(super) fn on_voice_changed(&mut self) {}

        pub(super) fn has_active_playback(&self) -> bool {
            false
        }

        pub(super) fn pause_standalone(&mut self, text: &str) -> bool {
            let _ = text;
            false
        }

        pub(super) fn resume_standalone(&mut self, text: &str) -> Option<Result<(), RpcError>> {
            let _ = text;
            None
        }

        pub(super) fn stop_native(&mut self, stopping: Option<NativeUtteranceId>) -> bool {
            let _ = stopping;
            false
        }

        pub(super) fn start_speech(
            &mut self,
            tts: &Tts,
            selected_voice: Option<&str>,
            default_volume: f32,
            suffix: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<CueStartResult, RpcError> {
            let _ = (selected_voice, default_volume);
            let cues = utterance.cues_from(base);
            if !cues.is_empty() {
                let result = classify_backend_attempt(tts.speak_with_cues(suffix, &cues))?;
                let update_base = matches!(result, BackendAttempt::Completed(_));
                return Ok(Some((result, update_base)));
            }
            Ok(None)
        }

        pub(super) fn next_tick(
            &self,
            has_active: bool,
            active_unpaused: bool,
        ) -> Option<Duration> {
            let _ = (has_active, active_unpaused);
            None
        }

        pub(super) fn advance_playback(
            &mut self,
            allow_start: bool,
            events: &mut Vec<NativeEvent>,
        ) -> Option<TtsError> {
            let _ = (allow_start, events);
            None
        }

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn fallback_to_spoken_labels(
            tts: &Tts,
            text: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<BackendAttempt<Option<NativeUtteranceId>>, RpcError> {
            let _ = (tts, text, base, utterance);
            Ok(BackendAttempt::Completed(None))
        }

        pub(super) fn observe_live_cue_clock(&mut self) {}

        pub(super) fn take_batch_events(
            &mut self,
            tts: &Tts,
            native_events: &mpsc::Receiver<NativeEvent>,
            active: Option<(&str, usize, Option<NativeUtteranceId>, &mut Utterance)>,
        ) -> Option<Vec<NativeEvent>> {
            let _ = (tts, native_events, active);
            None
        }

        pub(super) fn before_batch_event(
            &mut self,
            tts: &Tts,
            event: NativeEvent,
            active_cues: Option<&mut Utterance>,
        ) {
            let _ = (tts, event, active_cues);
        }

        pub(super) fn finish_batch_events(&mut self) {}

        pub(super) fn on_word_range(
            &self,
            utterance: &mut Utterance,
            text: &str,
            native_base: usize,
            start: usize,
            length: usize,
        ) -> Option<usize> {
            if text.is_empty() {
                return None;
            }
            let position = native_base.saturating_add(start);
            if position > text.len() || !text.is_char_boundary(position) {
                return None;
            }
            utterance
                .cues
                .retain(|cue| cue.offset >= position.saturating_add(length));
            Some(position)
        }

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn complete_utterance(
            &mut self,
            tts: &Tts,
            utterance: &mut Utterance,
            native_id: &mut Option<NativeUtteranceId>,
            paused: bool,
            allow_cue: bool,
        ) -> Result<bool, TtsError> {
            let _ = (tts, utterance, native_id, paused, allow_cue);
            Ok(false)
        }
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", windows)))]
mod imp {
    use super::super::{BackendAttempt, NativeEvent, NativeUtteranceId, SpeechEventLog};
    use super::CueStartResult;
    use crate::{
        Backends, Error as TtsError, Features, Tts, protocol::SoundCueAt, server::RpcError,
    };
    use anyhow::Result;
    use std::{sync::mpsc, time::Duration};

    pub(super) fn supported(_backend: Backends, _features: Features) -> bool {
        false
    }

    pub(super) struct Utterance;

    #[allow(clippy::unused_self)]
    impl Utterance {
        #[allow(clippy::needless_pass_by_value)]
        pub(super) fn new(cues: Vec<SoundCueAt>) -> Self {
            let _ = cues;
            Self
        }

        pub(super) fn save_on_pause(&mut self, current_word: usize) {
            let _ = current_word;
        }
    }

    pub(super) struct Coordinator;

    #[allow(clippy::unused_self)]
    impl Coordinator {
        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn new(
            backend: Backends,
            tts: &Tts,
            sound_cues: bool,
            event_log: Option<&SpeechEventLog>,
        ) -> Result<Self> {
            let _ = (backend, tts, sound_cues, event_log);
            Ok(Self)
        }

        pub(super) fn maintain(&mut self) {}

        pub(super) fn play_status_cue(&mut self, tts: &Tts) -> bool {
            let _ = tts;
            false
        }

        pub(super) fn stop_live_cues(&mut self) {}

        pub(super) fn on_voice_changed(&mut self) {}

        pub(super) fn has_active_playback(&self) -> bool {
            false
        }

        pub(super) fn pause_standalone(&mut self, text: &str) -> bool {
            let _ = text;
            false
        }

        pub(super) fn resume_standalone(&mut self, text: &str) -> Option<Result<(), RpcError>> {
            let _ = text;
            None
        }

        pub(super) fn stop_native(&mut self, stopping: Option<NativeUtteranceId>) -> bool {
            let _ = stopping;
            false
        }

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn start_speech(
            &mut self,
            tts: &Tts,
            selected_voice: Option<&str>,
            default_volume: f32,
            suffix: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<CueStartResult, RpcError> {
            let _ = (tts, selected_voice, default_volume, suffix, base, utterance);
            Ok(None)
        }

        pub(super) fn next_tick(
            &self,
            has_active: bool,
            active_unpaused: bool,
        ) -> Option<Duration> {
            let _ = (has_active, active_unpaused);
            None
        }

        pub(super) fn advance_playback(
            &mut self,
            allow_start: bool,
            events: &mut Vec<NativeEvent>,
        ) -> Option<TtsError> {
            let _ = (allow_start, events);
            None
        }

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn fallback_to_spoken_labels(
            tts: &Tts,
            text: &str,
            base: usize,
            utterance: &mut Utterance,
        ) -> Result<BackendAttempt<Option<NativeUtteranceId>>, RpcError> {
            let _ = (tts, text, base, utterance);
            Ok(BackendAttempt::Completed(None))
        }

        pub(super) fn observe_live_cue_clock(&mut self) {}

        pub(super) fn take_batch_events(
            &mut self,
            tts: &Tts,
            native_events: &mpsc::Receiver<NativeEvent>,
            active: Option<(&str, usize, Option<NativeUtteranceId>, &mut Utterance)>,
        ) -> Option<Vec<NativeEvent>> {
            let _ = (tts, native_events, active);
            None
        }

        pub(super) fn before_batch_event(
            &mut self,
            tts: &Tts,
            event: NativeEvent,
            active_cues: Option<&mut Utterance>,
        ) {
            let _ = (tts, event, active_cues);
        }

        pub(super) fn finish_batch_events(&mut self) {}

        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn complete_utterance(
            &mut self,
            tts: &Tts,
            utterance: &mut Utterance,
            native_id: &mut Option<NativeUtteranceId>,
            paused: bool,
            allow_cue: bool,
        ) -> Result<bool, TtsError> {
            let _ = (tts, utterance, native_id, paused, allow_cue);
            Ok(false)
        }
    }
}
