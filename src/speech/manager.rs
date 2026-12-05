//! Lector-owned speech sequencing and resumable-pause state.
//!
//! A host accepts at most one active utterance from this manager. Hosts never
//! own Lector's queue. All transitions are driven by accepted commands and
//! correlated host events; stale or malformed events cannot advance speech.

use super::protocol::{
    BackendInfo, CurrentVoiceResult, KnownEventKind, MAX_JSON_SAFE_INTEGER,
    MAX_UTTERANCE_TEXT_BYTES, PauseResult, SoundCueAt, SpeechCapabilities, SpeechEventNotification,
    TextPosition, UtteranceId, VoiceInfo,
};
use super::{
    ReaderSpeechEvent, ReaderSpeechEventKind, SpeechCues, UtteranceBoundary,
    cues::{InsertedLink, canonical_position},
};
use anyhow::{Result, anyhow};
use std::{collections::VecDeque, time::Instant};

const MAX_PENDING_BYTES: usize = 256 * 1024;
const MAX_READER_EVENTS: usize = 256;

pub trait Host {
    fn capabilities(&self) -> &SpeechCapabilities;

    fn supports_sound_cues(&self) -> bool {
        self.capabilities().sound_cues && !self.has_legacy_queue()
    }

    fn supports_program_status_cue(&self) -> bool {
        false
    }

    /// Returns false when the cue should stay attached to the queued words.
    fn play_status_cue(&mut self) -> Result<bool> {
        Ok(false)
    }

    fn supports_link_exit(&self) -> bool {
        false
    }

    fn supports_directional_overlay(&self) -> bool {
        false
    }

    fn supports_standalone_pair(&self) -> bool {
        false
    }

    fn backend_info(&self) -> Option<&BackendInfo> {
        None
    }

    /// Version 1 hosts retain their historical backend-owned queue. This is a
    /// compatibility exception and is never enabled by a version 2 capability.
    fn has_legacy_queue(&self) -> bool {
        false
    }

    fn speak(&mut self, id: &UtteranceId, text: &str, legacy_interrupt: bool) -> Result<()>;
    fn speak_with_cues(
        &mut self,
        id: &UtteranceId,
        text: &str,
        legacy_interrupt: bool,
        cues: &[SoundCueAt],
    ) -> Result<()> {
        anyhow::ensure!(cues.is_empty(), "speech host cannot play sound cues");
        self.speak(id, text, legacy_interrupt)
    }

    fn stop(&mut self, id: &UtteranceId) -> Result<()>;
    fn pause(&mut self, id: &UtteranceId) -> Result<PauseResult>;
    fn resume(&mut self, id: &UtteranceId) -> Result<()>;
    fn get_rate(&mut self) -> Result<f32> {
        Err(anyhow!("speech host cannot report its current rate"))
    }
    /// Set and return a rate in Lector's normalized inclusive 0..100 domain.
    /// Host adapters own conversion to backend-native units.
    fn set_rate(&mut self, rate: f32) -> Result<f32>;
    fn get_pitch(&mut self) -> Result<f32> {
        Err(anyhow!("speech host cannot report its current pitch"))
    }
    fn set_pitch(&mut self, _pitch: f32) -> Result<f32> {
        Err(anyhow!("speech host cannot set pitch"))
    }
    fn get_volume(&mut self) -> Result<f32> {
        Err(anyhow!("speech host cannot report its current volume"))
    }
    fn set_volume(&mut self, _volume: f32) -> Result<f32> {
        Err(anyhow!("speech host cannot set volume"))
    }
    fn list_voices(&mut self) -> Result<Vec<VoiceInfo>> {
        Err(anyhow!("speech host cannot list voices"))
    }
    fn current_voice(&mut self) -> Result<CurrentVoiceResult> {
        Err(anyhow!("speech host cannot report its current voice"))
    }
    fn set_voice(&mut self, _voice_id: &str) -> Result<CurrentVoiceResult> {
        Err(anyhow!("speech host cannot select voices"))
    }
    fn take_events(&mut self) -> Result<Vec<SpeechEventNotification>>;

    /// Borrow the nonblocking OS descriptor whose readability signals
    /// asynchronous host events or EOF, if this host is backed by one.
    fn event_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }

    /// Whether buffered notifications, complete frames, or a deferred
    /// transport failure can be drained immediately without waiting on
    /// `event_fd`.
    fn has_pending_events(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Utterance {
    id: UtteranceId,
    text: String,
    boundary: UtteranceBoundary,
    cues: SpeechCues,
}

impl Utterance {
    fn queue_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.id.as_str().len())
            .saturating_add(self.text.len())
            .saturating_add(self.cues.queue_bytes())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PlaybackState {
    Speaking,
    Paused,
    Stopping(AfterStop),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AfterStop {
    SuspendCurrent,
    ResumeCurrent,
    Replace(Utterance),
    SuspendReplacement(Utterance),
    Cancel,
}

#[derive(Clone, Debug)]
struct ActiveUtterance {
    utterance: Utterance,
    state: PlaybackState,
    last_sequence: Option<u64>,
    last_position: Option<TextPosition>,
    wire_text: Option<String>,
    inserted_links: Vec<InsertedLink>,
}

impl ActiveUtterance {
    fn canonical_position(&self, position: TextPosition) -> Option<TextPosition> {
        let text = self.wire_text.as_deref().unwrap_or(&self.utterance.text);
        position
            .valid_for(text)
            .then(|| canonical_position(position, &self.inserted_links))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeferredStart {
    ParagraphDelay { ready_at: Instant },
    PausedBeforeNext,
}

/// The host-independent state machine for one speech-server generation.
#[derive(Clone, Default)]
pub struct SpeechManager {
    active: Option<ActiveUtterance>,
    pending: VecDeque<Utterance>,
    pending_bytes: usize,
    paused_restart: Option<Utterance>,
    deferred_start: Option<DeferredStart>,
    next_restart_id: u64,
    reader_events: VecDeque<ReaderSpeechEvent>,
}

impl SpeechManager {
    /// Drain the bounded foreground observation stream. Only events which
    /// matched the active utterance and passed sequence validation enter it.
    pub fn take_reader_events(&mut self) -> Vec<ReaderSpeechEvent> {
        self.reader_events.drain(..).collect()
    }

    /// Return the next timer deadline requiring idle polling, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        match self.deferred_start {
            Some(DeferredStart::ParagraphDelay { ready_at }) => Some(ready_at),
            Some(DeferredStart::PausedBeforeNext) | None => None,
        }
    }

    /// Whether queued speech can start or arm its boundary delay immediately.
    #[must_use]
    pub fn has_runnable_work(&self) -> bool {
        self.active.is_none()
            && self.paused_restart.is_none()
            && self.deferred_start.is_none()
            && !self.pending.is_empty()
    }

    /// Whether validated reader events are buffered and awaiting publication.
    #[must_use]
    pub fn has_pending_reader_events(&self) -> bool {
        !self.reader_events.is_empty()
    }

    pub fn submit(
        &mut self,
        host: &mut dyn Host,
        id: UtteranceId,
        text: String,
        interrupt: bool,
    ) -> Result<()> {
        self.submit_with_boundary(host, id, text, interrupt, UtteranceBoundary::Immediate)
    }

    pub fn submit_with_boundary(
        &mut self,
        host: &mut dyn Host,
        id: UtteranceId,
        text: String,
        interrupt: bool,
        boundary: UtteranceBoundary,
    ) -> Result<()> {
        self.submit_with_cues(host, id, text, interrupt, boundary, SpeechCues::None)
    }

    pub fn submit_with_cues(
        &mut self,
        host: &mut dyn Host,
        id: UtteranceId,
        text: String,
        interrupt: bool,
        boundary: UtteranceBoundary,
        cues: SpeechCues,
    ) -> Result<()> {
        self.submit_with_cues_at(host, id, text, interrupt, boundary, cues, Instant::now())
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_with_cues_at(
        &mut self,
        host: &mut dyn Host,
        id: UtteranceId,
        text: String,
        interrupt: bool,
        boundary: UtteranceBoundary,
        cues: SpeechCues,
        now: Instant,
    ) -> Result<()> {
        let standalone = matches!(
            cues,
            SpeechCues::Standalone(_) | SpeechCues::StandaloneDirectionAndBlank(_)
        );
        if !id.is_valid()
            || (cues == SpeechCues::None && text.is_empty())
            || text.len() > MAX_UTTERANCE_TEXT_BYTES
        {
            return Err(anyhow!(
                "speech utterance must have a valid ID and 1 through {MAX_UTTERANCE_TEXT_BYTES} UTF-8 bytes or a standalone cue"
            ));
        }
        anyhow::ensure!(cues.valid_for(&text), "invalid speech cue offsets");
        if let UtteranceBoundary::Paragraph(pause) = boundary
            && now.checked_add(pause).is_none()
        {
            return Err(anyhow!("paragraph pause exceeds the platform timer range"));
        }

        // Drain incoming host events without advancing `pending` yet so
        // `interrupt` never starts queued work it is about to discard, and
        // a non-transport rejection on an earlier item cannot drop this one.
        self.process_host_events(host, now, false)?;

        if standalone
            && text.is_empty()
            && (!host.supports_sound_cues()
                || matches!(cues, SpeechCues::StandaloneDirectionAndBlank(_))
                    && !host.supports_standalone_pair())
        {
            return self.start_due(host, now);
        }
        let (text, cues) = if matches!(cues, SpeechCues::Inline { .. }) {
            // Direct callers may bypass the worker. Leave enough room for
            // fallback speech even when a later host must play this item.
            let mut cues = cues;
            let bounded = cues.bound_text(&text, MAX_UTTERANCE_TEXT_BYTES);
            (bounded, cues)
        } else {
            (text, cues)
        };
        let mut utterance = Utterance {
            id,
            text,
            boundary,
            cues,
        };

        let playing_or_queued =
            self.is_playing() || (!self.is_suspended() && !self.pending.is_empty());
        if utterance.cues == SpeechCues::ProgramStatus
            && !interrupt
            && playing_or_queued
            && host.supports_sound_cues()
        {
            match host.play_status_cue() {
                Ok(true) => utterance.cues = SpeechCues::None,
                Ok(false) => {}
                Err(error) => {
                    // The tone may have started. Only the words are safe to
                    // deliver when the supervisor replaces the failed host.
                    utterance.cues = SpeechCues::None;
                    self.enqueue(utterance);
                    return Err(error);
                }
            }
        }

        if interrupt {
            return self.replace_with(host, utterance);
        }

        // Non-interrupting speech appends while logical playback is active,
        // but replaces speech the user explicitly suspended. Silence caused
        // by a paragraph deadline is still active playback, not suspension.
        if self.is_suspended()
            || self.active.as_ref().is_some_and(|active| {
                matches!(active.state, PlaybackState::Stopping(_))
                    && (!self.is_playing() || !self.can_sequence(host))
            })
        {
            return self.replace_with(host, utterance);
        }

        if self.active.is_none()
            && self.paused_restart.is_none()
            && self.deferred_start.is_none()
            && self.pending.is_empty()
        {
            return self.start(host, utterance, false);
        }
        if host.has_legacy_queue() {
            let rendered = utterance.cues.render(&utterance.text, false, false, false);
            return host.speak(&utterance.id, &rendered.text, false);
        }
        if !self.can_sequence(host) {
            self.start_due(host, now)?;
            return Err(anyhow!(
                "speech host cannot sequence another utterance without reliable terminal events"
            ));
        }
        if let Err(error) = self.start_due(host, now) {
            self.enqueue(utterance);
            return Err(error);
        }
        if self.active.is_none()
            && self.paused_restart.is_none()
            && self.deferred_start.is_none()
            && self.pending.is_empty()
        {
            return self.start(host, utterance, false);
        }
        self.enqueue(utterance);
        if self.has_runnable_work() {
            self.start_due(host, now)?;
        }
        Ok(())
    }

    /// Stop the active host utterance and discard every retained or queued
    /// item. Cancellation is the only transition which deliberately leaves
    /// no speech resumable.
    pub fn cancel(&mut self, host: &mut dyn Host) -> Result<()> {
        self.clear_waiting();
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        if matches!(&active.state, PlaybackState::Stopping(_)) {
            if self.has_reliable_terminal(host) {
                active.state = PlaybackState::Stopping(AfterStop::Cancel);
                self.active = Some(active);
            }
            return Ok(());
        }
        self.stop_for(host, active, AfterStop::Cancel)
    }

    /// Discard a particular waiting utterance without stopping active audio.
    pub(super) fn discard_waiting_utterance(&mut self, id: &UtteranceId) {
        if let Some(index) = self.pending.iter().position(|item| item.id == *id) {
            let removed = self.pending.remove(index).expect("waiting utterance index");
            self.pending_bytes -= removed.queue_bytes();
            if self.pending.is_empty() {
                self.deferred_start = None;
            }
        }
        if self
            .paused_restart
            .as_ref()
            .is_some_and(|item| item.id == *id)
        {
            self.paused_restart = None;
            self.deferred_start =
                (!self.pending.is_empty()).then_some(DeferredStart::PausedBeforeNext);
        }
        if let Some(active) = &mut self.active
            && let PlaybackState::Stopping(after) = &mut active.state
        {
            match after {
                AfterStop::Replace(item) if item.id == *id => *after = AfterStop::Cancel,
                AfterStop::SuspendReplacement(item) if item.id == *id => {
                    *after = AfterStop::Cancel;
                    self.deferred_start =
                        (!self.pending.is_empty()).then_some(DeferredStart::PausedBeforeNext);
                }
                _ => {}
            }
        }
    }

    /// Suspend playback without discarding the active or queued speech.
    pub fn pause(&mut self, host: &mut dyn Host) -> Result<()> {
        self.drain_events(host)?;
        self.pause_ready(host)
    }

    /// Resume speech only when it was explicitly suspended.
    pub fn resume(&mut self, host: &mut dyn Host) -> Result<()> {
        self.drain_events(host)?;
        self.resume_ready(host)
    }

    /// Toggle between explicit suspension and active playback. Natural idle
    /// has no retained speech and is therefore inert.
    pub fn toggle(&mut self, host: &mut dyn Host) -> Result<()> {
        self.drain_events(host)?;
        if self.is_suspended() {
            self.resume_ready(host)
        } else if self.is_playing() {
            self.pause_ready(host)
        } else {
            Ok(())
        }
    }

    fn pause_ready(&mut self, host: &mut dyn Host) -> Result<()> {
        match self.deferred_start {
            Some(DeferredStart::ParagraphDelay { .. }) => {
                self.deferred_start = Some(DeferredStart::PausedBeforeNext);
                return Ok(());
            }
            Some(DeferredStart::PausedBeforeNext) => return Ok(()),
            None => {}
        }
        if self.paused_restart.is_some() {
            return Ok(());
        }

        let Some(mut active) = self.active.take() else {
            return Ok(());
        };

        match &mut active.state {
            PlaybackState::Paused => {
                self.active = Some(active);
                return Ok(());
            }
            PlaybackState::Stopping(after) => {
                *after = match std::mem::replace(after, AfterStop::Cancel) {
                    AfterStop::ResumeCurrent => AfterStop::SuspendCurrent,
                    AfterStop::Replace(next) => AfterStop::SuspendReplacement(next),
                    other => other,
                };
                self.active = Some(active);
                return Ok(());
            }
            PlaybackState::Speaking => {}
        }

        if !host.capabilities().supports_resumable_pause() {
            return self.stop_for(host, active, AfterStop::SuspendCurrent);
        }

        let PauseResult { paused, position } = match host.pause(&active.utterance.id) {
            Ok(result) => result,
            Err(pause_error) => {
                return match self.stop_for(host, active, AfterStop::SuspendCurrent) {
                    Ok(()) => Err(pause_error),
                    Err(stop_error) => Err(stop_error.context(format!(
                        "speech pause failed ({pause_error:#}) and stopping it for restart also failed"
                    ))),
                };
            }
        };
        if !paused {
            return self.stop_for(host, active, AfterStop::SuspendCurrent);
        }
        let Some(position) = position.and_then(|position| active.canonical_position(position))
        else {
            let error = anyhow!("speech host paused without a valid UTF-8 resume position");
            return match self.stop_for(host, active, AfterStop::SuspendCurrent) {
                Ok(()) => Err(error),
                Err(stop_error) => {
                    Err(stop_error
                        .context(format!("{error:#}; stopping it for restart also failed")))
                }
            };
        };
        active.state = PlaybackState::Paused;
        active.last_position = Some(position);
        self.active = Some(active);
        Ok(())
    }

    fn resume_ready(&mut self, host: &mut dyn Host) -> Result<()> {
        if self.deferred_start == Some(DeferredStart::PausedBeforeNext) {
            self.deferred_start = None;
            return self.start_next_now(host);
        }
        if let Some(utterance) = self.paused_restart.take() {
            let utterance = self.restarted(utterance)?;
            return self.start(host, utterance, false);
        }

        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        match &mut active.state {
            PlaybackState::Paused => {
                if let Err(resume_error) = host.resume(&active.utterance.id) {
                    return match self.stop_for(host, active, AfterStop::ResumeCurrent) {
                        Ok(()) => Err(resume_error),
                        Err(stop_error) => Err(stop_error.context(format!(
                            "speech resume failed ({resume_error:#}) and stopping it for restart also failed"
                        ))),
                    };
                }
                active.state = PlaybackState::Speaking;
            }
            PlaybackState::Stopping(after) => {
                *after = match std::mem::replace(after, AfterStop::Cancel) {
                    AfterStop::SuspendCurrent => AfterStop::ResumeCurrent,
                    AfterStop::SuspendReplacement(next) => AfterStop::Replace(next),
                    other => other,
                };
            }
            PlaybackState::Speaking => {}
        }
        self.active = Some(active);
        Ok(())
    }

    pub fn poll(&mut self, host: &mut dyn Host) -> Result<()> {
        self.poll_at(host, Instant::now())
    }

    /// Abandon only work whose delivery is now uncertain. Pending utterances
    /// were never sent and can be started on a replacement host.
    pub fn host_lost(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        match active.state {
            PlaybackState::Stopping(AfterStop::Replace(next)) => self.enqueue_front(next),
            PlaybackState::Stopping(AfterStop::SuspendReplacement(next)) => {
                self.enqueue_front(next);
                self.deferred_start = Some(DeferredStart::PausedBeforeNext);
            }
            PlaybackState::Paused | PlaybackState::Stopping(AfterStop::SuspendCurrent)
                if !self.pending.is_empty() =>
            {
                self.deferred_start = Some(DeferredStart::PausedBeforeNext);
            }
            PlaybackState::Speaking
            | PlaybackState::Paused
            | PlaybackState::Stopping(
                AfterStop::SuspendCurrent | AfterStop::ResumeCurrent | AfterStop::Cancel,
            ) => {}
        }
    }

    pub fn host_ready(&mut self, host: &mut dyn Host) -> Result<()> {
        self.start_due(host, Instant::now())
    }

    fn drain_events(&mut self, host: &mut dyn Host) -> Result<()> {
        self.poll_at(host, Instant::now())
    }

    fn poll_at(&mut self, host: &mut dyn Host, now: Instant) -> Result<()> {
        self.process_host_events(host, now, true)?;
        self.start_due(host, now)
    }

    fn process_host_events(
        &mut self,
        host: &mut dyn Host,
        now: Instant,
        advance_queue: bool,
    ) -> Result<()> {
        for event in host.take_events()? {
            self.handle_event(host, event, now, advance_queue)?;
        }
        Ok(())
    }

    fn handle_event(
        &mut self,
        host: &mut dyn Host,
        event: SpeechEventNotification,
        now: Instant,
        advance_queue: bool,
    ) -> Result<()> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        if active.utterance.id != event.utterance_id
            || event.sequence > MAX_JSON_SAFE_INTEGER
            || active
                .last_sequence
                .is_some_and(|sequence| event.sequence <= sequence)
        {
            return Ok(());
        }
        active.last_sequence = Some(event.sequence);
        let Some(kind) = event.event.known_kind() else {
            return Ok(());
        };

        let canonical = event
            .event
            .position
            .clone()
            .and_then(|position| active.canonical_position(position));
        match kind {
            KnownEventKind::Progress => record_reader_event(
                &mut self.reader_events,
                ReaderSpeechEvent {
                    utterance_id: event.utterance_id.clone(),
                    kind: ReaderSpeechEventKind::Progress,
                    position: canonical.clone(),
                    reason: None,
                },
            ),
            KnownEventKind::Ended => record_reader_event(
                &mut self.reader_events,
                ReaderSpeechEvent {
                    utterance_id: event.utterance_id.clone(),
                    kind: ReaderSpeechEventKind::Ended,
                    position: canonical.clone().or_else(|| active.last_position.clone()),
                    reason: event.event.reason.clone(),
                },
            ),
            KnownEventKind::Started | KnownEventKind::Paused | KnownEventKind::Resumed => {}
        }

        match kind {
            KnownEventKind::Progress | KnownEventKind::Paused => {
                if let Some(position) = canonical {
                    active.last_position = Some(position);
                }
            }
            KnownEventKind::Started | KnownEventKind::Resumed => {}
            KnownEventKind::Ended => {
                let ended = self
                    .active
                    .take()
                    .expect("active utterance was validated above");
                match ended.state {
                    PlaybackState::Paused => {
                        self.paused_restart = Some(ended.utterance);
                    }
                    PlaybackState::Stopping(after) => {
                        self.apply_after_stop(host, ended.utterance, after, advance_queue)?;
                    }
                    PlaybackState::Speaking => {
                        if advance_queue {
                            self.start_due(host, now)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn start(
        &mut self,
        host: &mut dyn Host,
        utterance: Utterance,
        legacy_interrupt: bool,
    ) -> Result<()> {
        let rendered = utterance.cues.render(
            &utterance.text,
            host.supports_sound_cues()
                && (!utterance.cues.uses_link_exit() || host.supports_link_exit())
                && (utterance.cues != SpeechCues::ProgramStatus
                    || host.supports_program_status_cue()),
            host.supports_directional_overlay(),
            host.supports_standalone_pair(),
        );
        if rendered.text.is_empty() && rendered.cues.is_empty() {
            return self.start_due(host, Instant::now());
        }
        host.speak_with_cues(
            &utterance.id,
            &rendered.text,
            legacy_interrupt,
            &rendered.cues,
        )?;
        let inserted_links = rendered.inserted_links;
        let wire_text = match rendered.text {
            std::borrow::Cow::Owned(text) => Some(text),
            std::borrow::Cow::Borrowed("") => Some(String::new()),
            std::borrow::Cow::Borrowed(_) => None,
        };
        self.active = Some(ActiveUtterance {
            utterance,
            state: PlaybackState::Speaking,
            last_sequence: None,
            last_position: None,
            wire_text,
            inserted_links,
        });
        Ok(())
    }

    fn replace_with(&mut self, host: &mut dyn Host, utterance: Utterance) -> Result<()> {
        self.clear_waiting();
        let Some(mut active) = self.active.take() else {
            return self.start(host, utterance, false);
        };
        if matches!(&active.state, PlaybackState::Stopping(_)) {
            if self.has_reliable_terminal(host) {
                active.state = PlaybackState::Stopping(AfterStop::Replace(utterance));
                self.active = Some(active);
                return Ok(());
            }
            return self.start(host, utterance, false);
        }
        self.stop_for(host, active, AfterStop::Replace(utterance))
    }

    fn stop_for(
        &mut self,
        host: &mut dyn Host,
        mut active: ActiveUtterance,
        after: AfterStop,
    ) -> Result<()> {
        if let Err(error) = host.stop(&active.utterance.id) {
            self.active = Some(active);
            return Err(error);
        }
        active.utterance.boundary = UtteranceBoundary::Immediate;
        let confirmed =
            host.capabilities().controls.stop == super::protocol::StopSupport::Confirmed;
        let may_apply_without_evidence =
            matches!(&after, AfterStop::Replace(_) | AfterStop::Cancel)
                && !self.has_reliable_terminal(host);
        if confirmed || may_apply_without_evidence {
            self.apply_after_stop(host, active.utterance, after, true)
        } else {
            // A best-effort stop response cannot prove that old audio is gone.
            // Reliable terminal evidence makes suspension and replay safe;
            // without it a suspended item deliberately remains held. Hard
            // cancellation and replacement retain their legacy best-effort
            // behavior so basic speech cannot deadlock.
            active.state = PlaybackState::Stopping(after);
            self.active = Some(active);
            Ok(())
        }
    }

    fn apply_after_stop(
        &mut self,
        host: &mut dyn Host,
        current: Utterance,
        after: AfterStop,
        advance_queue: bool,
    ) -> Result<()> {
        match after {
            AfterStop::ResumeCurrent if advance_queue => {
                let restarted = self.restarted(current)?;
                self.start(host, restarted, false)
            }
            AfterStop::Replace(next) if advance_queue => self.start(host, next, false),
            other => self.defer_after_stop(current, other),
        }
    }

    fn defer_after_stop(&mut self, current: Utterance, after: AfterStop) -> Result<()> {
        match after {
            AfterStop::SuspendCurrent => {
                self.paused_restart = Some(current);
                Ok(())
            }
            AfterStop::ResumeCurrent => {
                let restarted = self.restarted(current)?;
                self.enqueue_front(restarted);
                Ok(())
            }
            AfterStop::Replace(mut next) => {
                next.boundary = UtteranceBoundary::Immediate;
                self.enqueue_front(next);
                Ok(())
            }
            AfterStop::SuspendReplacement(next) => {
                self.enqueue_front(next);
                self.deferred_start = Some(DeferredStart::PausedBeforeNext);
                Ok(())
            }
            AfterStop::Cancel => Ok(()),
        }
    }

    fn restarted(&mut self, mut utterance: Utterance) -> Result<Utterance> {
        self.next_restart_id = self
            .next_restart_id
            .checked_add(1)
            .ok_or_else(|| anyhow!("speech restart identifier space exhausted"))?;
        utterance.id = UtteranceId::new(format!("lector-resume:{}", self.next_restart_id));
        utterance.boundary = UtteranceBoundary::Immediate;
        Ok(utterance)
    }

    fn start_due(&mut self, host: &mut dyn Host, now: Instant) -> Result<()> {
        if self.active.is_some() || self.paused_restart.is_some() {
            return Ok(());
        }
        match self.deferred_start {
            Some(DeferredStart::PausedBeforeNext) => return Ok(()),
            Some(DeferredStart::ParagraphDelay { ready_at }) if now < ready_at => return Ok(()),
            Some(DeferredStart::ParagraphDelay { .. }) => {
                self.deferred_start = None;
                return self.start_next_now(host);
            }
            None => {}
        }

        let Some(boundary) = self.pending.front().map(|next| next.boundary) else {
            return Ok(());
        };
        let UtteranceBoundary::Paragraph(pause) = boundary else {
            return self.start_next_now(host);
        };
        let Some(ready_at) = now.checked_add(pause) else {
            let _ = self.pop_pending();
            return Err(anyhow!("paragraph pause exceeds the platform timer range"));
        };
        self.deferred_start = Some(DeferredStart::ParagraphDelay { ready_at });
        Ok(())
    }

    fn start_next_now(&mut self, host: &mut dyn Host) -> Result<()> {
        let Some(next) = self.pop_pending() else {
            return Ok(());
        };
        self.start(host, next, false)
    }

    fn has_reliable_terminal(&self, host: &dyn Host) -> bool {
        host.capabilities()
            .lifecycle
            .terminal
            .delivery
            .is_reliable()
    }

    fn can_sequence(&self, host: &dyn Host) -> bool {
        host.has_legacy_queue() || self.has_reliable_terminal(host)
    }

    fn is_suspended(&self) -> bool {
        self.paused_restart.is_some()
            || self.deferred_start == Some(DeferredStart::PausedBeforeNext)
            || self.active.as_ref().is_some_and(|active| {
                matches!(
                    &active.state,
                    PlaybackState::Paused
                        | PlaybackState::Stopping(
                            AfterStop::SuspendCurrent | AfterStop::SuspendReplacement(_)
                        )
                )
            })
    }

    fn is_playing(&self) -> bool {
        matches!(
            self.deferred_start,
            Some(DeferredStart::ParagraphDelay { .. })
        ) || self.active.as_ref().is_some_and(|active| {
            matches!(
                &active.state,
                PlaybackState::Speaking
                    | PlaybackState::Stopping(AfterStop::ResumeCurrent | AfterStop::Replace(_))
            )
        })
    }

    fn enqueue(&mut self, utterance: Utterance) {
        let utterance_bytes = utterance.queue_bytes();
        let mut evicted_front = false;
        while self.pending_bytes.saturating_add(utterance_bytes) > MAX_PENDING_BYTES {
            let Some(stale) = self.pending.pop_front() else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(stale.queue_bytes());
            evicted_front = true;
        }
        if evicted_front
            && matches!(
                self.deferred_start,
                Some(DeferredStart::ParagraphDelay { .. })
            )
        {
            self.deferred_start = None;
        }
        self.pending_bytes = self.pending_bytes.saturating_add(utterance_bytes);
        self.pending.push_back(utterance);
    }

    fn pop_pending(&mut self) -> Option<Utterance> {
        let next = self.pending.pop_front()?;
        self.pending_bytes = self.pending_bytes.saturating_sub(next.queue_bytes());
        Some(next)
    }

    fn enqueue_front(&mut self, utterance: Utterance) {
        let utterance_bytes = utterance.queue_bytes();
        while self.pending_bytes.saturating_add(utterance_bytes) > MAX_PENDING_BYTES {
            let Some(stale) = self.pending.pop_back() else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(stale.queue_bytes());
        }
        self.pending_bytes = self.pending_bytes.saturating_add(utterance_bytes);
        self.pending.push_front(utterance);
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    fn clear_waiting(&mut self) {
        self.clear_pending();
        self.paused_restart = None;
        self.deferred_start = None;
    }
}

fn record_reader_event(events: &mut VecDeque<ReaderSpeechEvent>, event: ReaderSpeechEvent) {
    if events.len() == MAX_READER_EVENTS {
        let _ = events.pop_front();
    }
    events.push_back(event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speech::SpeechLink;
    use crate::speech::protocol::{
        ControlCapabilities, DeliveryGuarantee, EventCapability, LifecycleCapabilities,
        PauseResumeSupport, ProgressCapabilities, ProgressMode, SoundCue, SpeechEventPayload,
        StopSupport, TerminalCapability,
    };
    use std::{collections::BTreeMap, time::Duration};

    const PARAGRAPH_PAUSE: Duration = Duration::from_millis(100);

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Call {
        Speak(UtteranceId, String),
        SpeakWithCues(UtteranceId, String, Vec<SoundCueAt>),
        StatusCue,
        Stop(UtteranceId),
        Pause(UtteranceId),
        Resume(UtteranceId),
    }

    struct FakeHost {
        capabilities: SpeechCapabilities,
        calls: Vec<Call>,
        events: Vec<SpeechEventNotification>,
        pause_result: PauseResult,
        fail_pause: bool,
        fail_resume: bool,
        fail_next_speak: bool,
        legacy: bool,
        standalone_pair: bool,
        program_status_cue: bool,
        immediate_status_cue: bool,
    }

    impl FakeHost {
        fn full() -> Self {
            Self {
                capabilities: SpeechCapabilities {
                    lifecycle: LifecycleCapabilities {
                        started: EventCapability {
                            delivery: DeliveryGuarantee::Reliable,
                            ..Default::default()
                        },
                        terminal: TerminalCapability {
                            delivery: DeliveryGuarantee::Reliable,
                            distinguishes: vec![
                                "completed".to_owned(),
                                "cancelled".to_owned(),
                                "failed".to_owned(),
                            ],
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    progress: ProgressCapabilities {
                        modes: vec![ProgressMode {
                            kind: "utf8ByteOffset".to_owned(),
                            granularity: vec!["word".to_owned()],
                            extensions: BTreeMap::new(),
                        }],
                        ..Default::default()
                    },
                    controls: ControlCapabilities {
                        stop: StopSupport::Confirmed,
                        pause_resume: PauseResumeSupport::RestartFromWord,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                calls: Vec::new(),
                events: Vec::new(),
                pause_result: PauseResult {
                    paused: true,
                    position: Some(TextPosition::Utf8ByteOffset { offset: 6 }),
                },
                fail_pause: false,
                fail_resume: false,
                fail_next_speak: false,
                legacy: false,
                standalone_pair: false,
                program_status_cue: false,
                immediate_status_cue: false,
            }
        }

        fn ended(id: &UtteranceId, sequence: u64) -> SpeechEventNotification {
            SpeechEventNotification {
                utterance_id: id.clone(),
                sequence,
                event: SpeechEventPayload {
                    kind: "ended".to_owned(),
                    position: None,
                    reason: Some("completed".to_owned()),
                    message: None,
                    extensions: BTreeMap::new(),
                },
            }
        }
    }

    impl Host for FakeHost {
        fn capabilities(&self) -> &SpeechCapabilities {
            &self.capabilities
        }

        fn play_status_cue(&mut self) -> Result<bool> {
            if self.immediate_status_cue {
                self.calls.push(Call::StatusCue);
            }
            Ok(self.immediate_status_cue)
        }

        fn supports_program_status_cue(&self) -> bool {
            self.program_status_cue
        }

        fn supports_standalone_pair(&self) -> bool {
            self.standalone_pair
        }

        fn has_legacy_queue(&self) -> bool {
            self.legacy
        }

        fn speak(&mut self, id: &UtteranceId, text: &str, _: bool) -> Result<()> {
            self.calls.push(Call::Speak(id.clone(), text.to_owned()));
            if self.fail_next_speak {
                self.fail_next_speak = false;
                return Err(anyhow!("rejected utterance"));
            }
            Ok(())
        }

        fn speak_with_cues(
            &mut self,
            id: &UtteranceId,
            text: &str,
            interrupt: bool,
            cues: &[SoundCueAt],
        ) -> Result<()> {
            if cues.is_empty() {
                return self.speak(id, text, interrupt);
            }
            self.calls.push(Call::SpeakWithCues(
                id.clone(),
                text.to_owned(),
                cues.to_vec(),
            ));
            Ok(())
        }

        fn stop(&mut self, id: &UtteranceId) -> Result<()> {
            self.calls.push(Call::Stop(id.clone()));
            Ok(())
        }

        fn pause(&mut self, id: &UtteranceId) -> Result<PauseResult> {
            self.calls.push(Call::Pause(id.clone()));
            if self.fail_pause {
                Err(anyhow!("pause failed"))
            } else {
                Ok(self.pause_result.clone())
            }
        }

        fn resume(&mut self, id: &UtteranceId) -> Result<()> {
            self.calls.push(Call::Resume(id.clone()));
            if self.fail_resume {
                Err(anyhow!("resume failed"))
            } else {
                Ok(())
            }
        }

        fn set_rate(&mut self, rate: f32) -> Result<f32> {
            Ok(rate)
        }

        fn take_events(&mut self) -> Result<Vec<SpeechEventNotification>> {
            Ok(std::mem::take(&mut self.events))
        }
    }

    #[test]
    fn program_status_keeps_the_same_words_on_older_cue_hosts() {
        for supports_status in [true, false] {
            let mut host = FakeHost::full();
            host.capabilities.sound_cues = true;
            host.program_status_cue = supports_status;
            let mut manager = SpeechManager::default();
            let id = UtteranceId::new("status");
            let text = "Fixture is done".to_owned();
            manager
                .submit_with_cues(
                    &mut host,
                    id.clone(),
                    text.clone(),
                    false,
                    UtteranceBoundary::Immediate,
                    SpeechCues::ProgramStatus,
                )
                .unwrap();

            let expected = if supports_status {
                Call::SpeakWithCues(
                    id,
                    text,
                    vec![SoundCueAt {
                        cue: SoundCue::ProgramStatus,
                        offset: 0,
                    }],
                )
            } else {
                Call::Speak(id, text)
            };
            assert_eq!(host.calls, [expected]);
        }
    }

    #[test]
    fn queued_status_plays_its_tone_before_completion_or_interruption() {
        for cancel in [false, true] {
            let mut host = FakeHost::full();
            host.capabilities.sound_cues = true;
            host.program_status_cue = true;
            host.immediate_status_cue = true;
            let mut manager = SpeechManager::default();
            let reading = UtteranceId::new("reading");
            let status = UtteranceId::new("status");
            manager
                .submit(&mut host, reading.clone(), "line".into(), false)
                .unwrap();
            manager
                .submit_with_cues(
                    &mut host,
                    status.clone(),
                    "finished".into(),
                    false,
                    UtteranceBoundary::Immediate,
                    SpeechCues::ProgramStatus,
                )
                .unwrap();
            assert_eq!(
                host.calls,
                [Call::Speak(reading.clone(), "line".into()), Call::StatusCue]
            );
            host.calls.clear();
            if cancel {
                manager.cancel(&mut host).unwrap();
            }
            host.events.push(FakeHost::ended(&reading, 1));
            manager.poll(&mut host).unwrap();
            let expected = if cancel {
                Call::Stop(reading)
            } else {
                Call::Speak(status, "finished".into())
            };
            assert_eq!(host.calls, [expected]);
        }
    }

    #[test]
    fn status_waits_for_the_selected_line_during_a_best_effort_stop() {
        let mut host = FakeHost::full();
        host.capabilities.controls.stop = StopSupport::BestEffort;
        host.capabilities.sound_cues = true;
        host.immediate_status_cue = true;
        let mut manager = SpeechManager::default();
        let old = UtteranceId::new("old");
        let selected = UtteranceId::new("selected");
        let status = UtteranceId::new("status");
        manager
            .submit(&mut host, old.clone(), "old".into(), false)
            .unwrap();
        manager
            .submit(&mut host, selected.clone(), "selected".into(), true)
            .unwrap();
        manager
            .submit_with_cues(
                &mut host,
                status.clone(),
                "finished".into(),
                false,
                UtteranceBoundary::Immediate,
                SpeechCues::ProgramStatus,
            )
            .unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(old.clone(), "old".into()),
                Call::Stop(old.clone()),
                Call::StatusCue
            ]
        );
        host.calls.clear();
        host.events.push(FakeHost::ended(&old, 1));
        manager.poll(&mut host).unwrap();
        host.events.push(FakeHost::ended(&selected, 1));
        manager.poll(&mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(selected, "selected".into()),
                Call::Speak(status, "finished".into())
            ]
        );
    }

    #[test]
    fn blank_edge_pair_uses_one_host_request_with_or_without_pair_support() {
        for direction in [
            SoundCue::Top,
            SoundCue::Bottom,
            SoundCue::Left,
            SoundCue::Right,
        ] {
            let label = format!("{} blank", direction.spoken_label());
            for (sound_cues, standalone_pair) in [(false, false), (true, false), (true, true)] {
                let mut manager = SpeechManager::default();
                let mut host = FakeHost::full();
                host.capabilities.sound_cues = sound_cues;
                host.standalone_pair = standalone_pair;
                let id = UtteranceId::new("boundary");
                manager
                    .submit_with_cues(
                        &mut host,
                        id.clone(),
                        label.clone(),
                        false,
                        UtteranceBoundary::Immediate,
                        SpeechCues::StandaloneDirectionAndBlank(direction),
                    )
                    .unwrap();

                let announcement = if standalone_pair {
                    Call::SpeakWithCues(
                        id,
                        String::new(),
                        vec![
                            SoundCueAt {
                                cue: direction,
                                offset: 0,
                            },
                            SoundCueAt {
                                cue: SoundCue::Blank,
                                offset: 0,
                            },
                        ],
                    )
                } else {
                    Call::Speak(id, label.clone())
                };
                assert_eq!(host.calls, [announcement]);
            }
        }
    }

    #[test]
    fn standalone_boundary_replaces_paused_speech_with_one_host_request() {
        for sound_cues in [false, true] {
            let mut manager = SpeechManager::default();
            let mut host = FakeHost::full();
            host.capabilities.sound_cues = sound_cues;
            host.pause_result.position = Some(TextPosition::Utf8ByteOffset { offset: 0 });
            let original = UtteranceId::new("original");
            let boundary = UtteranceId::new("boundary");
            manager
                .submit(&mut host, original.clone(), "text".into(), false)
                .unwrap();
            manager.pause(&mut host).unwrap();
            manager
                .submit_with_cues(
                    &mut host,
                    boundary.clone(),
                    "bottom".into(),
                    false,
                    UtteranceBoundary::Immediate,
                    SpeechCues::Standalone(SoundCue::Bottom),
                )
                .unwrap();

            let announcement = if sound_cues {
                Call::SpeakWithCues(
                    boundary,
                    String::new(),
                    vec![SoundCueAt {
                        cue: SoundCue::Bottom,
                        offset: 0,
                    }],
                )
            } else {
                Call::Speak(boundary, "bottom".into())
            };
            assert_eq!(
                host.calls,
                [
                    Call::Speak(original.clone(), "text".into()),
                    Call::Pause(original.clone()),
                    Call::Stop(original),
                    announcement,
                ],
            );
        }
    }

    #[test]
    fn native_cues_follow_speech_interruption_and_leave_link_text_intact() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.sound_cues = true;
        let cue_id = UtteranceId::new("cue");
        let link_id = UtteranceId::new("linked");
        manager
            .submit_with_cues(
                &mut host,
                cue_id.clone(),
                "top".to_owned(),
                false,
                UtteranceBoundary::Immediate,
                SpeechCues::Standalone(SoundCue::Top),
            )
            .unwrap();
        manager
            .submit_with_cues(
                &mut host,
                link_id.clone(),
                "See café".to_owned(),
                true,
                UtteranceBoundary::Immediate,
                SpeechCues::Inline {
                    direction: None,
                    links: vec![SpeechLink {
                        offset: 4,
                        audible: true,
                    }],
                    tones: true,
                },
            )
            .unwrap();
        manager.cancel(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::SpeakWithCues(
                    cue_id.clone(),
                    "".to_owned(),
                    vec![SoundCueAt {
                        cue: SoundCue::Top,
                        offset: 0
                    }]
                ),
                Call::Stop(cue_id),
                Call::SpeakWithCues(
                    link_id.clone(),
                    "See café".to_owned(),
                    vec![SoundCueAt {
                        cue: SoundCue::Link,
                        offset: 4
                    }]
                ),
                Call::Stop(link_id),
            ]
        );
    }

    #[test]
    fn spoken_link_labels_preserve_canonical_reader_progress() {
        for support in [false, true] {
            let mut manager = SpeechManager::default();
            let mut host = FakeHost::full();
            host.capabilities.sound_cues = support;
            let id = UtteranceId::new("linked");
            manager
                .submit_with_cues(
                    &mut host,
                    id.clone(),
                    "See café now".to_owned(),
                    false,
                    UtteranceBoundary::Immediate,
                    SpeechCues::Inline {
                        direction: None,
                        links: vec![SpeechLink {
                            offset: 4,
                            audible: true,
                        }],
                        tones: false,
                    },
                )
                .unwrap();
            assert_eq!(
                host.calls[0],
                Call::Speak(id.clone(), "See link café now".to_owned())
            );

            let mut progress = FakeHost::ended(&id, 1);
            progress.event.kind = "progress".to_owned();
            progress.event.reason = None;
            progress.event.position = Some(TextPosition::Utf8ByteOffset { offset: 15 });
            host.events.push(progress);
            manager.poll(&mut host).unwrap();
            assert_eq!(
                manager.take_reader_events()[0].position,
                Some(TextPosition::Utf8ByteOffset { offset: 10 })
            );
        }
    }

    #[test]
    fn reliable_terminal_event_advances_exactly_one_queued_utterance() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let one = UtteranceId::new("one");
        let two = UtteranceId::new("two");
        manager
            .submit(&mut host, one.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, two.clone(), "second".to_owned(), false)
            .unwrap();
        assert_eq!(host.calls, [Call::Speak(one.clone(), "first".to_owned())]);

        host.events.push(FakeHost::ended(&one, 1));
        manager.poll(&mut host).unwrap();
        assert_eq!(
            manager.take_reader_events(),
            [ReaderSpeechEvent {
                utterance_id: one.clone(),
                kind: ReaderSpeechEventKind::Ended,
                position: None,
                reason: Some("completed".to_owned()),
            }]
        );
        assert_eq!(
            host.calls,
            [
                Call::Speak(one, "first".to_owned()),
                Call::Speak(two, "second".to_owned())
            ]
        );
    }

    #[test]
    fn pause_preserves_the_queue_and_resume_continues_it() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.pause_result.position = Some(TextPosition::Utf8ByteOffset { offset: 0 });
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, second.clone(), "second".to_owned(), false)
            .unwrap();

        manager.pause(&mut host).unwrap();
        manager.pause(&mut host).unwrap();
        manager.resume(&mut host).unwrap();
        manager.resume(&mut host).unwrap();
        host.events.push(FakeHost::ended(&first, 1));
        manager.poll(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(first.clone(), "first".to_owned()),
                Call::Pause(first.clone()),
                Call::Resume(first),
                Call::Speak(second, "second".to_owned()),
            ]
        );
    }

    #[test]
    fn playback_controls_are_inert_at_natural_idle() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();

        manager.pause(&mut host).unwrap();
        manager.resume(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        manager.cancel(&mut host).unwrap();

        assert!(host.calls.is_empty());
    }

    #[test]
    fn noninterrupting_speech_replaces_suspended_speech_and_its_queue() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.pause_result.position = Some(TextPosition::Utf8ByteOffset { offset: 0 });
        let old = UtteranceId::new("old");
        let queued = UtteranceId::new("queued");
        let replacement = UtteranceId::new("replacement");
        manager
            .submit(&mut host, old.clone(), "old".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, queued, "queued".to_owned(), false)
            .unwrap();
        manager.pause(&mut host).unwrap();

        manager
            .submit(
                &mut host,
                replacement.clone(),
                "replacement".to_owned(),
                false,
            )
            .unwrap();
        host.events.push(FakeHost::ended(&old, 1));
        host.events.push(FakeHost::ended(&replacement, 1));
        manager.poll(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(old.clone(), "old".to_owned()),
                Call::Pause(old.clone()),
                Call::Stop(old),
                Call::Speak(replacement, "replacement".to_owned()),
            ]
        );
    }

    #[test]
    fn pending_queue_preserves_more_than_thirty_two_utterances_within_its_byte_budget() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let active = UtteranceId::new("active");
        manager
            .submit(&mut host, active.clone(), "active".to_owned(), false)
            .unwrap();

        for index in 0..64 {
            manager
                .submit(
                    &mut host,
                    UtteranceId::new(format!("pending-{index}")),
                    format!("pending {index}"),
                    false,
                )
                .unwrap();
        }
        assert_eq!(manager.pending.len(), 64);
        assert_eq!(manager.pending.front().unwrap().id.as_str(), "pending-0");
        assert_eq!(manager.pending.back().unwrap().id.as_str(), "pending-63");
        host.events.push(FakeHost::ended(&active, 1));
        manager.poll(&mut host).unwrap();

        assert_eq!(
            host.calls[1],
            Call::Speak(UtteranceId::new("pending-0"), "pending 0".to_owned())
        );
    }

    #[test]
    fn pending_queue_remains_byte_bounded_and_evicts_the_oldest_text() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        manager
            .submit(
                &mut host,
                UtteranceId::new("active"),
                "active".to_owned(),
                false,
            )
            .unwrap();

        let text = "x".repeat(MAX_UTTERANCE_TEXT_BYTES);
        for index in 0..5 {
            manager
                .submit(
                    &mut host,
                    UtteranceId::new(format!("pending-{index}")),
                    text.clone(),
                    false,
                )
                .unwrap();
        }

        assert!(manager.pending.len() < 5);
        assert!(manager.pending_bytes <= MAX_PENDING_BYTES);
        assert_ne!(manager.pending.front().unwrap().id.as_str(), "pending-0");
        assert_eq!(manager.pending.back().unwrap().id.as_str(), "pending-4");
    }

    #[test]
    fn interrupting_speech_replaces_active_speech_and_its_queue() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let old = UtteranceId::new("old");
        let replacement = UtteranceId::new("replacement");
        manager
            .submit(&mut host, old.clone(), "old".to_owned(), false)
            .unwrap();
        manager
            .submit(
                &mut host,
                UtteranceId::new("queued"),
                "queued".to_owned(),
                false,
            )
            .unwrap();

        manager
            .submit(
                &mut host,
                replacement.clone(),
                "replacement".to_owned(),
                true,
            )
            .unwrap();
        host.events.push(FakeHost::ended(&replacement, 1));
        manager.poll(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(old.clone(), "old".to_owned()),
                Call::Stop(old),
                Call::Speak(replacement, "replacement".to_owned()),
            ]
        );
    }

    #[test]
    fn stale_and_duplicate_terminal_events_cannot_advance_the_queue() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let one = UtteranceId::new("one");
        let two = UtteranceId::new("two");
        let three = UtteranceId::new("three");
        manager
            .submit(&mut host, one.clone(), "one".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, two.clone(), "two".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, three, "three".to_owned(), false)
            .unwrap();

        host.events.push(FakeHost::ended(&one, 4));
        host.events.push(FakeHost::ended(&one, 4));
        manager.poll(&mut host).unwrap();
        assert_eq!(host.calls.len(), 2);
        assert_eq!(host.calls[1], Call::Speak(two, "two".to_owned()));
    }

    #[test]
    fn pause_then_resume_retains_the_utterance_and_uses_word_position() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello world again".to_owned(), false)
            .unwrap();
        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello world again".to_owned()),
                Call::Pause(id.clone()),
                Call::Resume(id)
            ]
        );
    }

    #[test]
    fn unsupported_pause_restarts_the_whole_utterance_with_a_fresh_id() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.controls.pause_resume = PauseResumeSupport::Unsupported;
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello".to_owned(), false)
            .unwrap();
        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello".to_owned()),
                Call::Stop(id),
                Call::Speak(UtteranceId::new("lector-resume:1"), "hello".to_owned(),),
                Call::Stop(UtteranceId::new("lector-resume:1")),
                Call::Speak(UtteranceId::new("lector-resume:2"), "hello".to_owned(),),
            ]
        );
    }

    #[test]
    fn whole_utterance_restart_preserves_later_paragraphs() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.controls.pause_resume = PauseResumeSupport::Unsupported;
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        let now = Instant::now();
        manager
            .submit(&mut host, first.clone(), "first words".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                second.clone(),
                "second words".to_owned(),
                false,
                UtteranceBoundary::Paragraph(PARAGRAPH_PAUSE),
            )
            .unwrap();

        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        let restarted = UtteranceId::new("lector-resume:1");
        host.events.push(FakeHost::ended(&restarted, 1));
        manager.poll_at(&mut host, now).unwrap();
        manager.poll_at(&mut host, now + PARAGRAPH_PAUSE).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(first.clone(), "first words".to_owned()),
                Call::Stop(first),
                Call::Speak(restarted, "first words".to_owned()),
                Call::Speak(second, "second words".to_owned()),
            ]
        );
    }

    #[test]
    fn best_effort_stop_waits_for_terminal_evidence_before_restart() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.controls.pause_resume = PauseResumeSupport::Unsupported;
        host.capabilities.controls.stop = StopSupport::BestEffort;
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello".to_owned(), false)
            .unwrap();

        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello".to_owned()),
                Call::Stop(id.clone())
            ]
        );

        host.events.push(FakeHost::ended(&id, 1));
        manager.poll(&mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello".to_owned()),
                Call::Stop(id),
                Call::Speak(UtteranceId::new("lector-resume:1"), "hello".to_owned(),),
            ]
        );
    }

    #[test]
    fn stop_without_confirmation_or_terminal_evidence_never_guesses_restart_safety() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.controls.pause_resume = PauseResumeSupport::Unsupported;
        host.capabilities.controls.stop = StopSupport::BestEffort;
        host.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Unsupported;
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello".to_owned(), false)
            .unwrap();

        manager.toggle(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        manager.poll(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [Call::Speak(id.clone(), "hello".to_owned()), Call::Stop(id)]
        );
    }

    #[test]
    fn failed_or_declined_pause_falls_back_to_a_whole_utterance_restart() {
        for fail_pause in [false, true] {
            let mut manager = SpeechManager::default();
            let mut host = FakeHost::full();
            host.fail_pause = fail_pause;
            if !fail_pause {
                host.pause_result = PauseResult {
                    paused: false,
                    position: None,
                };
            }
            let id = UtteranceId::new(if fail_pause { "failed" } else { "declined" });
            manager
                .submit(&mut host, id.clone(), "hello world".to_owned(), false)
                .unwrap();

            let result = manager.toggle(&mut host);
            assert_eq!(result.is_err(), fail_pause);
            manager.toggle(&mut host).unwrap();
            assert_eq!(
                host.calls,
                [
                    Call::Speak(id.clone(), "hello world".to_owned()),
                    Call::Pause(id.clone()),
                    Call::Stop(id),
                    Call::Speak(
                        UtteranceId::new("lector-resume:1"),
                        "hello world".to_owned(),
                    ),
                ]
            );
        }
    }

    #[test]
    fn failed_resume_falls_back_to_a_whole_utterance_restart() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello world".to_owned(), false)
            .unwrap();
        manager.pause(&mut host).unwrap();
        host.fail_resume = true;

        assert!(manager.resume(&mut host).is_err());
        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello world".to_owned()),
                Call::Pause(id.clone()),
                Call::Resume(id.clone()),
                Call::Stop(id),
                Call::Speak(
                    UtteranceId::new("lector-resume:1"),
                    "hello world".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn cancellation_discards_host_paused_state_and_pending_speech() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello world".to_owned(), false)
            .unwrap();
        manager
            .submit(
                &mut host,
                UtteranceId::new("queued"),
                "later".to_owned(),
                false,
            )
            .unwrap();
        manager.toggle(&mut host).unwrap();
        manager.cancel(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello world".to_owned()),
                Call::Pause(id.clone()),
                Call::Stop(id)
            ]
        );
    }

    #[test]
    fn cancellation_discards_actively_playing_speech_and_its_queue() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let active = UtteranceId::new("active");
        manager
            .submit(&mut host, active.clone(), "active".to_owned(), false)
            .unwrap();
        manager
            .submit(
                &mut host,
                UtteranceId::new("queued"),
                "queued".to_owned(),
                false,
            )
            .unwrap();

        manager.cancel(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(active.clone(), "active".to_owned()),
                Call::Stop(active),
            ]
        );
    }

    #[test]
    fn cancellation_discards_whole_utterance_restart_state() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.controls.pause_resume = PauseResumeSupport::Unsupported;
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "hello world".to_owned(), false)
            .unwrap();

        manager.toggle(&mut host).unwrap();
        manager.cancel(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "hello world".to_owned()),
                Call::Stop(id),
            ]
        );
    }

    #[test]
    fn interrupting_speech_discards_paused_resume_state() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let old = UtteranceId::new("old");
        let new = UtteranceId::new("new");
        manager
            .submit(&mut host, old.clone(), "old words".to_owned(), false)
            .unwrap();
        manager.toggle(&mut host).unwrap();
        manager
            .submit(&mut host, new.clone(), "new words".to_owned(), true)
            .unwrap();
        manager.toggle(&mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(old.clone(), "old words".to_owned()),
                Call::Pause(old.clone()),
                Call::Stop(old),
                Call::Speak(new.clone(), "new words".to_owned()),
                Call::Pause(new)
            ]
        );
    }

    #[test]
    fn new_hosts_without_reliable_completion_reject_ambiguous_queueing() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Unsupported;
        manager
            .submit(&mut host, UtteranceId::new("one"), "one".to_owned(), false)
            .unwrap();
        let error = manager
            .submit(&mut host, UtteranceId::new("two"), "two".to_owned(), false)
            .unwrap_err();
        assert!(error.to_string().contains("reliable terminal events"));
    }

    #[test]
    fn invalid_utf8_pause_position_is_stopped_instead_of_guessed() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        host.pause_result.position = Some(TextPosition::Utf8ByteOffset { offset: 2 });
        let id = UtteranceId::new("u");
        manager
            .submit(&mut host, id.clone(), "aé word".to_owned(), false)
            .unwrap();

        let error = manager.toggle(&mut host).unwrap_err();
        assert!(error.to_string().contains("valid UTF-8 resume position"));
        manager.toggle(&mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(id.clone(), "aé word".to_owned()),
                Call::Pause(id.clone()),
                Call::Stop(id),
                Call::Speak(UtteranceId::new("lector-resume:1"), "aé word".to_owned(),),
            ]
        );
    }

    #[test]
    fn paragraph_boundary_waits_for_a_nonblocking_deadline() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        let configured_pause = Duration::from_millis(37);
        let now = Instant::now();
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                second.clone(),
                "second".to_owned(),
                false,
                UtteranceBoundary::Paragraph(configured_pause),
            )
            .unwrap();

        host.events.push(FakeHost::ended(&first, 1));
        manager.poll_at(&mut host, now).unwrap();
        manager
            .poll_at(&mut host, now + Duration::from_millis(36))
            .unwrap();
        assert_eq!(host.calls, [Call::Speak(first, "first".to_owned())]);

        manager.poll_at(&mut host, now + configured_pause).unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(UtteranceId::new("first"), "first".to_owned()),
                Call::Speak(second, "second".to_owned()),
            ]
        );
    }

    #[test]
    fn zero_paragraph_pause_starts_the_next_utterance_in_the_completion_poll() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                second.clone(),
                "second".to_owned(),
                false,
                UtteranceBoundary::Paragraph(Duration::ZERO),
            )
            .unwrap();

        host.events.push(FakeHost::ended(&first, 1));
        manager.poll_at(&mut host, Instant::now()).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(first, "first".to_owned()),
                Call::Speak(second, "second".to_owned()),
            ]
        );
    }

    #[test]
    fn noninterrupting_speech_appends_during_a_paragraph_delay() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        let third = UtteranceId::new("third");
        let now = Instant::now() + Duration::from_secs(60);
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                second.clone(),
                "second".to_owned(),
                false,
                UtteranceBoundary::Paragraph(PARAGRAPH_PAUSE),
            )
            .unwrap();
        host.events.push(FakeHost::ended(&first, 1));
        manager.poll_at(&mut host, now).unwrap();

        manager
            .submit(&mut host, third.clone(), "third".to_owned(), false)
            .unwrap();
        manager.poll_at(&mut host, now + PARAGRAPH_PAUSE).unwrap();
        host.events.push(FakeHost::ended(&second, 1));
        manager.poll_at(&mut host, now + PARAGRAPH_PAUSE).unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(first, "first".to_owned()),
                Call::Speak(second, "second".to_owned()),
                Call::Speak(third, "third".to_owned()),
            ]
        );
    }

    #[test]
    fn pause_during_paragraph_gap_holds_then_starts_the_next_paragraph() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        let now = Instant::now() + Duration::from_secs(60);
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                second.clone(),
                "second".to_owned(),
                false,
                UtteranceBoundary::Paragraph(PARAGRAPH_PAUSE),
            )
            .unwrap();
        host.events.push(FakeHost::ended(&first, 1));
        manager.poll_at(&mut host, now).unwrap();

        manager.toggle(&mut host).unwrap();
        manager
            .poll_at(&mut host, now + Duration::from_secs(120))
            .unwrap();
        assert_eq!(host.calls, [Call::Speak(first, "first".to_owned())]);

        manager.toggle(&mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                Call::Speak(UtteranceId::new("first"), "first".to_owned()),
                Call::Speak(second, "second".to_owned()),
            ]
        );
    }

    #[test]
    fn cancellation_during_paragraph_gap_discards_remaining_paragraphs() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let now = Instant::now() + Duration::from_secs(60);
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                UtteranceId::new("second"),
                "second".to_owned(),
                false,
                UtteranceBoundary::Paragraph(PARAGRAPH_PAUSE),
            )
            .unwrap();
        host.events.push(FakeHost::ended(&first, 1));
        manager.poll_at(&mut host, now).unwrap();

        manager.cancel(&mut host).unwrap();
        manager.toggle(&mut host).unwrap();
        manager
            .poll_at(&mut host, now + Duration::from_secs(120))
            .unwrap();
        assert_eq!(host.calls, [Call::Speak(first, "first".to_owned())]);
    }

    #[test]
    fn out_of_range_event_sequence_cannot_advance_the_queue() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let one = UtteranceId::new("one");
        manager
            .submit(&mut host, one.clone(), "one".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, UtteranceId::new("two"), "two".to_owned(), false)
            .unwrap();
        host.events
            .push(FakeHost::ended(&one, MAX_JSON_SAFE_INTEGER + 1));

        manager.poll(&mut host).unwrap();
        assert_eq!(host.calls, [Call::Speak(one, "one".to_owned())]);
    }

    #[test]
    fn next_deadline_tracks_paragraph_delay_pause_and_cancellation() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        let base = Instant::now();

        assert_eq!(manager.next_deadline(), None);
        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                second.clone(),
                "second".to_owned(),
                false,
                UtteranceBoundary::Paragraph(PARAGRAPH_PAUSE),
            )
            .unwrap();
        assert_eq!(manager.next_deadline(), None);

        host.events.push(FakeHost::ended(&first, 1));
        manager.poll_at(&mut host, base).unwrap();
        assert_eq!(manager.next_deadline(), Some(base + PARAGRAPH_PAUSE));

        manager.pause(&mut host).unwrap();
        assert_eq!(manager.next_deadline(), None);

        manager.resume(&mut host).unwrap();
        assert_eq!(manager.next_deadline(), None);
        assert_eq!(
            host.calls,
            [
                Call::Speak(first.clone(), "first".to_owned()),
                Call::Speak(second.clone(), "second".to_owned()),
            ]
        );

        let third = UtteranceId::new("third");
        manager
            .submit_with_boundary(
                &mut host,
                third,
                "third".to_owned(),
                false,
                UtteranceBoundary::Paragraph(PARAGRAPH_PAUSE),
            )
            .unwrap();
        host.events.push(FakeHost::ended(&second, 1));
        manager.poll_at(&mut host, base + PARAGRAPH_PAUSE).unwrap();
        assert_eq!(manager.next_deadline(), Some(base + PARAGRAPH_PAUSE * 2));

        manager.cancel(&mut host).unwrap();
        assert_eq!(manager.next_deadline(), None);
        assert!(!manager.has_runnable_work());
    }

    #[test]
    fn rejected_queued_utterance_exposes_remaining_queue_as_runnable_work() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let first = UtteranceId::new("first");
        let rejected = UtteranceId::new("rejected");
        let third = UtteranceId::new("third");

        manager
            .submit(&mut host, first.clone(), "first".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, rejected.clone(), "rejected".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, third.clone(), "third".to_owned(), false)
            .unwrap();
        assert!(!manager.has_runnable_work());

        host.fail_next_speak = true;
        host.events.push(FakeHost::ended(&first, 1));

        assert!(manager.poll(&mut host).is_err());
        assert!(manager.has_pending_reader_events());
        assert!(manager.has_runnable_work());
        assert_eq!(manager.next_deadline(), None);

        manager.poll(&mut host).unwrap();
        assert!(!manager.has_runnable_work());
        assert_eq!(
            host.calls,
            [
                Call::Speak(first, "first".to_owned()),
                Call::Speak(rejected, "rejected".to_owned()),
                Call::Speak(third, "third".to_owned()),
            ]
        );
    }

    #[test]
    fn submit_draining_ended_and_failing_queued_item_preserves_new_submission() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let a = UtteranceId::new("a");
        let b = UtteranceId::new("b");
        let c = UtteranceId::new("c");

        manager
            .submit(&mut host, a.clone(), "a".to_owned(), false)
            .unwrap();
        manager
            .submit(&mut host, b.clone(), "b".to_owned(), false)
            .unwrap();

        host.fail_next_speak = true;
        host.events.push(FakeHost::ended(&a, 1));
        // Submitting C drains A.Ended, enqueues C, then attempts B which fails.
        // C must remain safely queued as runnable work rather than being dropped.
        assert!(
            manager
                .submit(&mut host, c.clone(), "c".to_owned(), false)
                .is_err()
        );
        assert!(manager.has_runnable_work());
        assert!(manager.has_pending_reader_events());

        manager.poll(&mut host).unwrap();
        assert!(!manager.has_runnable_work());
        assert_eq!(
            host.calls,
            [
                Call::Speak(a, "a".to_owned()),
                Call::Speak(b, "b".to_owned()),
                Call::Speak(c, "c".to_owned()),
            ]
        );
    }

    #[test]
    fn interrupting_submit_discards_queued_item_instead_of_starting_it_on_ended() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let a = UtteranceId::new("a");
        let b = UtteranceId::new("b");
        let c = UtteranceId::new("c");

        manager
            .submit(&mut host, a.clone(), "a".to_owned(), false)
            .unwrap();
        manager.submit(&mut host, b, "b".to_owned(), false).unwrap();

        host.events.push(FakeHost::ended(&a, 1));
        manager
            .submit(&mut host, c.clone(), "c".to_owned(), true)
            .unwrap();

        assert_eq!(
            host.calls,
            [
                Call::Speak(a, "a".to_owned()),
                Call::Speak(c, "c".to_owned()),
            ]
        );
    }

    #[test]
    fn unrepresentable_paragraph_deadline_is_discarded_without_leaving_runnable_work() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let a = UtteranceId::new("a");
        let overflow = UtteranceId::new("overflow");

        manager
            .submit(&mut host, a.clone(), "a".to_owned(), false)
            .unwrap();
        assert!(
            manager
                .submit_with_boundary(
                    &mut host,
                    overflow.clone(),
                    "overflow".to_owned(),
                    false,
                    UtteranceBoundary::Paragraph(Duration::MAX),
                )
                .is_err()
        );
        assert!(!manager.has_runnable_work());

        // Also cover the `start_due` overflow invariant directly if a boundary
        // only overflows once `now` has advanced.
        host.events.push(FakeHost::ended(&a, 1));
        manager.poll(&mut host).unwrap();
        manager.enqueue(Utterance {
            id: overflow,
            text: "overflow".to_owned(),
            boundary: UtteranceBoundary::Paragraph(Duration::MAX),
            cues: SpeechCues::None,
        });
        assert!(manager.start_due(&mut host, Instant::now()).is_err());
        assert!(!manager.has_runnable_work());
        assert_eq!(manager.next_deadline(), None);
    }

    #[test]
    fn noninterrupting_submit_starts_ready_queued_item_before_checking_pending_byte_budget() {
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let a = UtteranceId::new("a");
        manager
            .submit(&mut host, a.clone(), "a".to_owned(), false)
            .unwrap();

        let item_bytes = Utterance {
            id: UtteranceId::new("b0"),
            text: String::new(),
            boundary: UtteranceBoundary::Immediate,
            cues: SpeechCues::None,
        }
        .queue_bytes();
        let chunk_len = (MAX_PENDING_BYTES / 4 - item_bytes).min(MAX_UTTERANCE_TEXT_BYTES);
        let chunk = "x".repeat(chunk_len);
        for index in 0..4 {
            manager
                .submit(
                    &mut host,
                    UtteranceId::new(format!("b{index}")),
                    chunk.clone(),
                    false,
                )
                .unwrap();
        }
        assert_eq!(manager.pending.len(), 4);

        let c = UtteranceId::new("c");
        let tail = "y".repeat(chunk_len);
        host.events.push(FakeHost::ended(&a, 1));
        manager
            .submit(&mut host, c.clone(), tail.clone(), false)
            .unwrap();

        // `Ended(a)` must start `b0` cleanly before `c` enters `pending`, never evicting `b0`.
        assert_eq!(
            host.calls,
            [
                Call::Speak(a, "a".to_owned()),
                Call::Speak(UtteranceId::new("b0"), chunk.clone()),
            ]
        );
        let queued_ids: Vec<&str> = manager
            .pending
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(queued_ids, ["b1", "b2", "b3", "c"]);

        for (index, seq) in [("b0", 2u64), ("b1", 3), ("b2", 4), ("b3", 5)] {
            host.events
                .push(FakeHost::ended(&UtteranceId::new(index), seq));
            manager.poll(&mut host).unwrap();
        }
        assert_eq!(host.calls.last(), Some(&Call::Speak(c, tail)));
    }

    #[test]
    fn evicting_deferred_paragraph_head_restarts_immediate_or_rearms_paragraph_successor() {
        // Case 1: Evicting a ParagraphDelay front reveals an Immediate successor -> starts immediately.
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        let a = UtteranceId::new("a");
        manager
            .submit(&mut host, a.clone(), "a".to_owned(), false)
            .unwrap();

        let item_bytes = Utterance {
            id: UtteranceId::new("b0"),
            text: String::new(),
            boundary: UtteranceBoundary::Immediate,
            cues: SpeechCues::None,
        }
        .queue_bytes();
        let chunk_len = (MAX_PENDING_BYTES / 4 - item_bytes).min(MAX_UTTERANCE_TEXT_BYTES);
        let chunk = "x".repeat(chunk_len);
        manager
            .submit_with_boundary(
                &mut host,
                UtteranceId::new("b0"),
                chunk.clone(),
                false,
                UtteranceBoundary::Paragraph(Duration::from_millis(500)),
            )
            .unwrap();
        for index in 1..4 {
            manager
                .submit(
                    &mut host,
                    UtteranceId::new(format!("b{index}")),
                    chunk.clone(),
                    false,
                )
                .unwrap();
        }

        // `Ended(a)` arms `ParagraphDelay` for `b0`. Submitting `c` evicts `b0`,
        // clearing `b0`'s stale deadline so immediate `b1` starts right away.
        host.events.push(FakeHost::ended(&a, 1));
        manager.poll(&mut host).unwrap();
        assert!(manager.next_deadline().is_some());

        let c = UtteranceId::new("c");
        manager
            .submit(&mut host, c.clone(), "y".repeat(chunk_len), false)
            .unwrap();
        assert_eq!(manager.next_deadline(), None);
        assert_eq!(
            host.calls,
            [
                Call::Speak(a.clone(), "a".to_owned()),
                Call::Speak(UtteranceId::new("b1"), chunk.clone()),
            ]
        );

        // Case 2: Evicting a 500ms ParagraphDelay head reveals a shorter 50ms Paragraph successor
        // -> clears stale 500ms deadline and rearms the fresh 50ms deadline for the new head.
        let mut manager = SpeechManager::default();
        let mut host = FakeHost::full();
        manager
            .submit(&mut host, a.clone(), "a".to_owned(), false)
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                UtteranceId::new("p0"),
                chunk.clone(),
                false,
                UtteranceBoundary::Paragraph(Duration::from_millis(500)),
            )
            .unwrap();
        manager
            .submit_with_boundary(
                &mut host,
                UtteranceId::new("p1"),
                chunk.clone(),
                false,
                UtteranceBoundary::Paragraph(Duration::from_millis(50)),
            )
            .unwrap();
        for index in 2..4 {
            manager
                .submit(
                    &mut host,
                    UtteranceId::new(format!("p{index}")),
                    chunk.clone(),
                    false,
                )
                .unwrap();
        }

        let base = Instant::now();
        host.events.push(FakeHost::ended(&a, 1));
        manager.poll_at(&mut host, base).unwrap();
        assert_eq!(
            manager.next_deadline(),
            Some(base + Duration::from_millis(500)),
            "p0 should arm a 500 ms paragraph delay"
        );

        manager
            .submit_with_cues_at(
                &mut host,
                c,
                "z".repeat(chunk_len),
                false,
                UtteranceBoundary::Immediate,
                SpeechCues::None,
                base + Duration::from_millis(10),
            )
            .unwrap();
        assert_eq!(
            manager.next_deadline(),
            Some(base + Duration::from_millis(60)),
            "evicting p0 must rearm p1's shorter 50 ms paragraph deadline relative to submission time"
        );
    }
}
