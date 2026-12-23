use anyhow::Result as DriverResult;
use regex::Regex;
use std::{
    cell::RefCell,
    fmt::Write,
    ops::Range,
    rc::Rc,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

use protocol::{
    MAX_RATE, MIN_RATE, NORMAL_RATE, SoundCue, TextPosition, UtteranceId, VoiceInfo,
    rate_is_normalized,
};

pub mod proc_driver;
pub mod protocol;
pub mod supervisor;
pub mod symbols;
pub mod tts;
pub mod worker;

mod config;
mod cues;
pub use cues::{SpeechCues, SpeechLink};
pub mod manager;
pub use config::SpeechServerSpec;

const MIN_REPEAT_COUNT: usize = 4;
static EXPAND_START_CAPS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\p{Lowercase})(\p{Uppercase})").expect("camel-case pattern must be valid")
});
static EXPAND_END_CAPS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\p{Uppercase})(\p{Uppercase}\p{Lowercase})")
        .expect("capital boundary pattern must be valid")
});

pub type Result<T> = std::result::Result<T, Error>;

/// Additional silence between paragraph utterances unless Lua overrides it.
pub const DEFAULT_PARAGRAPH_PAUSE_MS: u64 = 100;

/// What the active speech-host generation has established about an optional
/// setting. Before the deferred host startup boundary there is deliberately no
/// guess: Lua getters return nil and setters are retained for the candidate to
/// apply after capability negotiation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CapabilityStatus {
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

/// Foreground-safe snapshot of optional speech-host state. Process-backed
/// drivers publish this from their worker; Lua never performs host I/O.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OptionState {
    pub sound_cues: bool,
    pub rate: Option<f32>,
    pub rate_status: CapabilityStatus,
    pub pitch: Option<f32>,
    pub pitch_status: CapabilityStatus,
    pub volume: Option<f32>,
    pub volume_status: CapabilityStatus,
    pub voice: Option<VoiceInfo>,
    pub voice_status: CapabilityStatus,
    pub voice_selection_status: CapabilityStatus,
    pub voices: Option<Arc<[VoiceInfo]>>,
    /// The host offers a voice list that has not finished loading yet.
    pub voice_list_pending: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetOptionOutcome {
    Accepted,
    Unsupported,
}

/// Foreground-safe description of the evidence a speech host can provide to
/// an interactive reader.  Reader acquisition is deliberately all-or-nothing:
/// guessing either completion or a spoken position would leave the review
/// cursor somewhere the user did not actually hear.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReaderSupport {
    /// Speech-host generation which established these guarantees.
    pub generation: u64,
    pub reliable_terminal_events: bool,
    pub utf8_word_progress: bool,
    pub confirmed_stop: bool,
}

impl ReaderSupport {
    #[must_use]
    pub const fn is_supported(self) -> bool {
        self.reliable_terminal_events && self.utf8_word_progress && self.confirmed_stop
    }
}

/// A validated, correlated speech-host event.  The supervisor publishes these
/// to the terminal thread without making that thread perform speech I/O.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderSpeechEvent {
    pub utterance_id: UtteranceId,
    pub kind: ReaderSpeechEventKind,
    pub position: Option<TextPosition>,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReaderSpeechEventKind {
    Progress,
    Ended,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("speech driver: {0}")]
    Driver(#[source] anyhow::Error),
    #[error("paragraph pause exceeds the platform timer range")]
    InvalidParagraphPause,
}

/// Internal timing relationship between adjacent utterances. This is Lector
/// presentation metadata and never crosses the speech-host protocol boundary.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UtteranceBoundary {
    #[default]
    Immediate,
    Paragraph(Duration),
}

/// The driver owns both application and feedback so the utterance can use a
/// confirmed rate without blocking the terminal thread.
fn apply_rate_adjustment(
    driver: &mut (impl Driver + ?Sized),
    increase: bool,
    announcement: Option<&UtteranceId>,
    is_current: impl Fn(&UtteranceId) -> bool,
) -> DriverResult<()> {
    // Cancel first so the host cannot release an older deferred replacement
    // at the new rate when submission drains terminal events.
    let stopped = if announcement.is_some() {
        driver.stop()
    } else {
        Ok(())
    };
    let step = if increase { 5.0 } else { -5.0 };
    let rate = (driver.get_rate() + step).clamp(MIN_RATE, MAX_RATE);
    let applied = driver.set_session_rate(rate);
    if let Some(id) = announcement.filter(|id| is_current(id)) {
        let text = match &applied {
            Ok(Some(rate)) => {
                let rounded = format!("{rate:.2}");
                let percentage = rounded.trim_end_matches('0').trim_end_matches('.');
                format!("{} percent", percentage.replace('.', " point "))
            }
            Ok(None) => "the current voice cannot change speech rate".to_owned(),
            Err(_) => "could not change speech rate".to_owned(),
        };
        driver.speak_rate_feedback(id, &text)?;
    }
    applied?;
    stopped
}

pub trait Driver {
    fn speak(&mut self, text: &str, interrupt: bool) -> DriverResult<()>;

    /// Submit an utterance carrying Lector's session-wide logical identifier.
    /// In-process test and compatibility drivers may ignore the identifier.
    fn speak_utterance(
        &mut self,
        _id: &UtteranceId,
        text: &str,
        interrupt: bool,
    ) -> DriverResult<()> {
        self.speak(text, interrupt)
    }

    /// Submit an identified utterance with host-independent timing metadata.
    /// Compatibility drivers can ignore the boundary and retain the ordinary
    /// identified-submission behavior.
    fn speak_utterance_with_boundary(
        &mut self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
        _boundary: UtteranceBoundary,
    ) -> DriverResult<()> {
        self.speak_utterance(id, text, interrupt)
    }

    /// Submit structured cues. Unmanaged drivers speak the fallback.
    fn speak_utterance_with_cues(
        &mut self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
        boundary: UtteranceBoundary,
        cues: SpeechCues,
    ) -> DriverResult<()> {
        anyhow::ensure!(cues.valid_for(text), "invalid speech cue offsets");
        let rendered = cues.render(text, false, false, false);
        if rendered.text.is_empty() {
            return Ok(());
        }
        self.speak_utterance_with_boundary(id, &rendered.text, interrupt, boundary)
    }

    fn play_status_cue(&mut self) -> DriverResult<()> {
        Ok(())
    }

    fn stop(&mut self) -> DriverResult<()>;

    /// Suspend speech without discarding retained work. Compatibility drivers
    /// have no retained state and degrade to a one-way backend stop.
    fn pause(&mut self) -> DriverResult<()> {
        self.stop()
    }

    /// Resume explicitly suspended speech. Compatibility drivers which cannot
    /// retain speech have nothing to resume.
    fn resume(&mut self) -> DriverResult<()> {
        Ok(())
    }

    /// Toggle explicit suspension. Managed drivers override this so the
    /// current logical state, rather than backend audio timing, is decisive.
    fn toggle(&mut self) -> DriverResult<()> {
        self.pause()
    }

    /// Let an asynchronous backend consume lifecycle events while idle.
    fn poll(&mut self) -> DriverResult<()> {
        Ok(())
    }

    /// Borrow a nonblocking OS descriptor whose readability signals idle
    /// backend activity or EOF, paired with a monotonic generation ID so
    /// workers detect replacement even if the OS reuses an fd number.
    fn event_source(&self) -> Option<(u64, std::os::fd::BorrowedFd<'_>)> {
        None
    }

    /// Whether buffered backend notifications or deferred failures are ready
    /// to consume immediately without waiting on `event_source`.
    fn has_pending_events(&self) -> bool {
        false
    }

    /// Earliest scheduled deadline at which idle `poll()` work should run, or
    /// `None` when completely idle without active timers.
    fn next_poll_deadline(&self) -> Option<Instant> {
        None
    }

    /// Whether separate non-interrupting submissions have an evidence-backed
    /// ordering mechanism. False is the conservative default: callers can
    /// still speak, but must keep one announcement in one utterance.
    fn supports_ordered_utterances(&self) -> bool {
        false
    }

    fn get_rate(&self) -> f32;
    fn set_rate(&mut self, rate: f32) -> DriverResult<()>;

    /// Return a nonblocking snapshot of negotiated optional settings. Simple
    /// in-process compatibility drivers support rate by construction.
    fn option_state(&self) -> OptionState {
        OptionState {
            rate: Some(self.get_rate()),
            rate_status: CapabilityStatus::Supported,
            ..OptionState::default()
        }
    }

    /// Return a shared snapshot of negotiated optional settings. Drivers that
    /// keep an `Arc<OptionState>` override this to avoid cloning `OptionState`
    /// on scalar reads.
    fn option_state_snapshot(&self) -> Arc<OptionState> {
        Arc::new(self.option_state())
    }

    /// Monotonic revision for `option_state`, when the driver tracks mutations.
    /// Workers skip polling and republishing `option_state` while unchanged.
    fn option_state_revision(&self) -> Option<u64> {
        None
    }

    /// Capability-aware option assignment. Callers decide how an unavailable
    /// capability is presented, while the driver guarantees it is a no-op.
    fn set_rate_option(&mut self, rate: f32) -> DriverResult<SetOptionOutcome> {
        self.set_rate(rate)?;
        Ok(SetOptionOutcome::Accepted)
    }

    /// Speak a rate command's feedback as an interrupting utterance.
    fn speak_rate_feedback(&mut self, id: &UtteranceId, text: &str) -> DriverResult<()> {
        self.speak_utterance(id, text, true)
    }

    /// Apply an interactive rate change and return the effective rate. None
    /// indicates that the active voice cannot change rate.
    fn set_session_rate(&mut self, rate: f32) -> DriverResult<Option<f32>> {
        match self.set_rate_option(rate)? {
            SetOptionOutcome::Accepted => Ok(Some(self.get_rate())),
            SetOptionOutcome::Unsupported => Ok(None),
        }
    }

    fn adjust_rate_and_announce(
        &mut self,
        increase: bool,
        announcement: Option<UtteranceId>,
    ) -> DriverResult<()> {
        apply_rate_adjustment(self, increase, announcement.as_ref(), |_| true)
    }

    fn set_pitch_option(&mut self, _pitch: f32) -> DriverResult<SetOptionOutcome> {
        Ok(SetOptionOutcome::Unsupported)
    }

    fn set_volume_option(&mut self, _volume: f32) -> DriverResult<SetOptionOutcome> {
        Ok(SetOptionOutcome::Unsupported)
    }

    fn set_voice_option(&mut self, _voice_id: &str) -> DriverResult<SetOptionOutcome> {
        Ok(SetOptionOutcome::Unsupported)
    }

    /// Finish starting a deferred backend.
    ///
    /// Ordinary drivers are already ready. Process-backed speech overrides
    /// this so Lua can select the exact server before any process or worker I/O
    /// is allowed to delay startup.
    fn start(&mut self) -> DriverResult<()> {
        Ok(())
    }

    /// Select or transactionally replace a process-backed speech server.
    fn configure_server(&mut self, _spec: SpeechServerSpec) -> DriverResult<()> {
        Err(anyhow::anyhow!(
            "this speech backend does not support server configuration"
        ))
    }

    /// Interrupt backend work during explicit lifecycle teardown.
    fn shutdown(&mut self) {}
}

pub struct Speech {
    driver: Box<dyn Driver>,
    symbol_level: symbols::Level,
    symbols_map: symbols::SymbolMap,
    processed: String,
    run: String,
    next_utterance_id: u64,
    paragraph_pause: Duration,
    tones: bool,
}

/// One reader submission plus the monotone relationship between byte offsets
/// in the normalized host text and byte offsets in the original view text.
pub(crate) struct ReaderSubmission {
    pub(crate) utterance_id: UtteranceId,
    source_offsets: Vec<usize>,
}

impl ReaderSubmission {
    pub(crate) fn source_offset(&self, spoken_offset: usize) -> usize {
        self.source_offsets
            .get(spoken_offset)
            .copied()
            .or_else(|| self.source_offsets.last().copied())
            .unwrap_or(0)
    }
}

struct SilentDriver;

impl Driver for SilentDriver {
    fn speak(&mut self, _text: &str, _interrupt: bool) -> DriverResult<()> {
        Ok(())
    }

    fn stop(&mut self) -> DriverResult<()> {
        Ok(())
    }

    fn get_rate(&self) -> f32 {
        NORMAL_RATE
    }

    fn set_rate(&mut self, _rate: f32) -> DriverResult<()> {
        Err(anyhow::anyhow!("speech is unavailable"))
    }

    fn option_state(&self) -> OptionState {
        OptionState {
            rate_status: CapabilityStatus::Unsupported,
            pitch_status: CapabilityStatus::Unsupported,
            volume_status: CapabilityStatus::Unsupported,
            voice_status: CapabilityStatus::Unsupported,
            voice_selection_status: CapabilityStatus::Unsupported,
            ..OptionState::default()
        }
    }

    fn set_rate_option(&mut self, _rate: f32) -> DriverResult<SetOptionOutcome> {
        Ok(SetOptionOutcome::Unsupported)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ConfiguredSpeechOptions {
    rate: Option<f32>,
    pitch: Option<f32>,
    volume: Option<f32>,
    voice: Option<String>,
}

/// Side-effect-free speech driver used while a replacement Lua configuration
/// is evaluated. It mirrors the active host's negotiated capabilities so the
/// ordinary Lua validation path remains authoritative, but records accepted
/// assignments instead of touching the live host.
struct ConfigurationDriver {
    state: Arc<OptionState>,
    fallback_rate: f32,
    configured: Rc<RefCell<ConfiguredSpeechOptions>>,
}

impl Driver for ConfigurationDriver {
    fn speak(&mut self, _text: &str, _interrupt: bool) -> DriverResult<()> {
        Ok(())
    }

    fn stop(&mut self) -> DriverResult<()> {
        Ok(())
    }

    fn get_rate(&self) -> f32 {
        self.state.rate.unwrap_or(self.fallback_rate)
    }

    fn set_rate(&mut self, rate: f32) -> DriverResult<()> {
        self.configured.borrow_mut().rate = Some(rate);
        Arc::make_mut(&mut self.state).rate = Some(rate);
        Ok(())
    }

    fn option_state(&self) -> OptionState {
        (*self.state).clone()
    }

    fn option_state_snapshot(&self) -> Arc<OptionState> {
        Arc::clone(&self.state)
    }

    fn set_rate_option(&mut self, rate: f32) -> DriverResult<SetOptionOutcome> {
        if self.state.rate_status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        self.configured.borrow_mut().rate = Some(rate);
        if self.state.rate_status == CapabilityStatus::Supported {
            Arc::make_mut(&mut self.state).rate = Some(rate);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_pitch_option(&mut self, pitch: f32) -> DriverResult<SetOptionOutcome> {
        if self.state.pitch_status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        self.configured.borrow_mut().pitch = Some(pitch);
        if self.state.pitch_status == CapabilityStatus::Supported {
            Arc::make_mut(&mut self.state).pitch = Some(pitch);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_volume_option(&mut self, volume: f32) -> DriverResult<SetOptionOutcome> {
        if self.state.volume_status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        self.configured.borrow_mut().volume = Some(volume);
        if self.state.volume_status == CapabilityStatus::Supported {
            Arc::make_mut(&mut self.state).volume = Some(volume);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_voice_option(&mut self, voice_id: &str) -> DriverResult<SetOptionOutcome> {
        if self.state.voice_selection_status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        self.configured.borrow_mut().voice = Some(voice_id.to_owned());
        if self.state.voice_status == CapabilityStatus::Supported {
            let selected = self
                .state
                .voices
                .as_ref()
                .and_then(|voices| voices.iter().find(|voice| voice.id == voice_id))
                .cloned();
            Arc::make_mut(&mut self.state).voice = selected;
        }
        Ok(SetOptionOutcome::Accepted)
    }
}

impl Speech {
    pub fn new(driver: Box<dyn Driver>) -> Speech {
        Speech {
            driver,
            symbol_level: symbols::Level::Some,
            symbols_map: symbols::SymbolMap::default_map(),
            processed: String::new(),
            run: String::new(),
            next_utterance_id: 1,
            paragraph_pause: Duration::from_millis(DEFAULT_PARAGRAPH_PAUSE_MS),
            tones: true,
        }
    }

    pub(crate) fn silent() -> Speech {
        Self::new(Box::new(SilentDriver))
    }

    pub(crate) fn configuration_candidate(&self) -> (Speech, Rc<RefCell<ConfiguredSpeechOptions>>) {
        let configured = Rc::new(RefCell::new(ConfiguredSpeechOptions::default()));
        let driver = ConfigurationDriver {
            state: self.driver.option_state_snapshot(),
            fallback_rate: self.driver.get_rate(),
            configured: Rc::clone(&configured),
        };
        let mut candidate = Speech::new(Box::new(driver));
        // These are user-visible runtime choices rather than replacement
        // tables. Preserve them unless the new init.lua explicitly assigns a
        // different value. Symbol definitions are rebuilt from Lector's
        // defaults so deleting a customization from init.lua removes it.
        candidate.symbol_level = self.symbol_level;
        candidate.paragraph_pause = self.paragraph_pause;
        candidate.tones = self.tones;
        (candidate, configured)
    }

    pub(crate) fn apply_configured_options(
        &mut self,
        configured: &ConfiguredSpeechOptions,
    ) -> Result<()> {
        if let Some(rate) = configured.rate {
            require_option("rate", self.set_rate_option(rate)?)?;
        }
        if let Some(pitch) = configured.pitch {
            require_option("pitch", self.set_pitch_option(pitch)?)?;
        }
        if let Some(volume) = configured.volume {
            require_option("volume", self.set_volume_option(volume)?)?;
        }
        if let Some(voice) = configured.voice.as_deref() {
            require_option("voice", self.set_voice_option(voice)?)?;
        }
        Ok(())
    }

    pub(crate) fn replace_lua_configuration_from(&mut self, candidate: &mut Speech) {
        self.symbol_level = candidate.symbol_level;
        self.symbols_map = std::mem::take(&mut candidate.symbols_map);
        self.paragraph_pause = candidate.paragraph_pause;
        self.tones = candidate.tones;
    }

    pub fn tones(&self) -> bool {
        self.tones && self.driver.option_state_snapshot().sound_cues
    }

    pub(crate) fn can_sequence_tones(&self) -> bool {
        self.tones() && self.driver.supports_ordered_utterances()
    }

    pub fn set_tones(&mut self, enabled: bool) {
        self.tones = enabled;
    }

    pub fn speak_cue(
        &mut self,
        cue: SoundCue,
        fallback: &str,
        interrupt: bool,
    ) -> Result<UtteranceId> {
        self.speak_standalone_cues(SpeechCues::Standalone(cue), fallback, interrupt)
    }

    pub(crate) fn speak_direction_and_blank(
        &mut self,
        direction: SoundCue,
        fallback: &str,
    ) -> Result<UtteranceId> {
        self.speak_standalone_cues(
            SpeechCues::StandaloneDirectionAndBlank(direction),
            fallback,
            false,
        )
    }

    fn speak_standalone_cues(
        &mut self,
        cues: SpeechCues,
        fallback: &str,
        interrupt: bool,
    ) -> Result<UtteranceId> {
        if !self.tones {
            return self.speak(fallback, interrupt);
        }
        let id = self.allocate_utterance_id();
        self.driver
            .speak_utterance_with_cues(&id, fallback, interrupt, UtteranceBoundary::Immediate, cues)
            .map_err(Error::Driver)?;
        Ok(id)
    }

    fn allocate_utterance_id(&mut self) -> UtteranceId {
        let id = UtteranceId::new(self.next_utterance_id.to_string());
        self.next_utterance_id = self.next_utterance_id.wrapping_add(1);
        id
    }

    pub fn speak(&mut self, text: &str, interrupt: bool) -> Result<UtteranceId> {
        self.speak_with_links(text, &[], interrupt)
    }

    pub fn speak_with_links(
        &mut self,
        text: &str,
        link_spans: &[Range<usize>],
        interrupt: bool,
    ) -> Result<UtteranceId> {
        self.speak_with_links_and_cue(text, link_spans, None, interrupt)
    }

    /// Speak text whose symbols and pauses have already been prepared by the caller.
    pub(crate) fn speak_prepared(&mut self, text: &str, links: Vec<SpeechLink>) -> Result<()> {
        let id = self.allocate_utterance_id();
        let cues = self.inline_cues(links, None);
        self.driver
            .speak_utterance_with_cues(&id, text, false, UtteranceBoundary::Immediate, cues)
            .map_err(Error::Driver)
    }

    pub(crate) fn speak_program_status(&mut self, text: &str) -> Result<UtteranceId> {
        self.speak_with_cues(text, &[], None, false, self.tones)
    }

    pub fn speak_with_links_and_cue(
        &mut self,
        text: &str,
        link_spans: &[Range<usize>],
        direction: Option<(SoundCue, &'static str)>,
        interrupt: bool,
    ) -> Result<UtteranceId> {
        self.speak_with_cues(text, link_spans, direction, interrupt, false)
    }

    fn speak_with_cues(
        &mut self,
        text: &str,
        link_spans: &[Range<usize>],
        direction: Option<(SoundCue, &'static str)>,
        interrupt: bool,
        program_status_cue: bool,
    ) -> Result<UtteranceId> {
        if let Some((cue, fallback)) = direction
            && text.trim().is_empty()
            && link_spans.is_empty()
        {
            return self.speak_cue(cue, fallback, interrupt);
        }
        let id = self.allocate_utterance_id();
        if text.is_empty() && link_spans.is_empty() {
            return Ok(id);
        }

        let mut processed = std::mem::take(&mut self.processed);
        let mut run_string = std::mem::take(&mut self.run);
        let source_offsets = expand_speech_text(
            text,
            self.symbol_level,
            &self.symbols_map,
            &mut processed,
            &mut run_string,
            !link_spans.is_empty(),
            link_spans,
        );

        let result = {
            let mut chunks = if let Some(source_offsets) = source_offsets {
                let (mapped_text, mapped_offsets) =
                    expand_case_with_offsets(processed.clone(), source_offsets);
                let spoken_links =
                    map_spoken_links(text, link_spans, &mapped_text, &mapped_offsets);
                split_paragraphs_with_links(&mapped_text, &spoken_links)
            } else {
                let expanded_start = EXPAND_START_CAPS.replace_all(&processed, "$1 $2");
                let expanded_end = EXPAND_END_CAPS.replace_all(&expanded_start, "$1 $2");
                split_paragraphs_with_links(&expanded_end, &[])
            };
            if chunks.len() > 1
                && (direction.is_some()
                    || program_status_cue
                    || !self.driver.supports_ordered_utterances())
            {
                let (mut joined, mut links) = chunks.remove(0);
                for (chunk, chunk_links) in chunks.drain(..) {
                    joined.push(' ');
                    links.extend(chunk_links.into_iter().map(|mut link| {
                        link.offset += joined.len();
                        link
                    }));
                    joined.push_str(&chunk);
                }
                chunks.push((joined, links));
            }
            let multiple = chunks.len() > 1;
            let mut result = Ok(());
            for (index, (chunk, links)) in chunks.into_iter().enumerate() {
                let chunk_id = if multiple {
                    id.chunk(index)
                } else {
                    id.clone()
                };
                let boundary = if index == 0 {
                    UtteranceBoundary::Immediate
                } else {
                    UtteranceBoundary::Paragraph(self.paragraph_pause)
                };
                let cues = if program_status_cue {
                    SpeechCues::ProgramStatus
                } else {
                    self.inline_cues(links, direction)
                };
                if let Err(error) = self.driver.speak_utterance_with_cues(
                    &chunk_id,
                    &chunk,
                    interrupt && index == 0,
                    boundary,
                    cues,
                ) {
                    result = Err(Error::Driver(error));
                    break;
                }
            }
            result
        };
        self.processed = processed;
        self.run = run_string;
        result.map(|()| id)
    }

    /// Normalize a coordinate-mapped utterance through the same symbol, emoji,
    /// and case pipeline as ordinary speech while retaining enough origin
    /// information to translate host progress back to the source view.
    #[cfg(test)]
    pub(crate) fn speak_for_reader(&mut self, text: &str) -> Result<ReaderSubmission> {
        self.speak_for_reader_with_links(text, &[])
    }

    pub(crate) fn speak_for_reader_with_links(
        &mut self,
        text: &str,
        link_spans: &[Range<usize>],
    ) -> Result<ReaderSubmission> {
        let id = self.allocate_utterance_id();
        let mut processed = std::mem::take(&mut self.processed);
        let mut run_string = std::mem::take(&mut self.run);
        let source_offsets = expand_speech_text(
            text,
            self.symbol_level,
            &self.symbols_map,
            &mut processed,
            &mut run_string,
            true,
            link_spans,
        )
        .expect("reader speech requests an offset map");
        let (processed, source_offsets) = expand_case_with_offsets(processed, source_offsets);
        let links = map_spoken_links(text, link_spans, &processed, &source_offsets);
        let cues = self.inline_cues(links, None);
        let result = if processed.is_empty() && cues == SpeechCues::None {
            Ok(())
        } else {
            self.driver
                .speak_utterance_with_cues(
                    &id,
                    &processed,
                    true,
                    UtteranceBoundary::Immediate,
                    cues,
                )
                .map_err(Error::Driver)
        };
        self.processed = processed;
        self.run = run_string;
        result?;
        Ok(ReaderSubmission {
            utterance_id: id,
            source_offsets,
        })
    }

    fn inline_cues(
        &self,
        links: Vec<SpeechLink>,
        direction: Option<(SoundCue, &'static str)>,
    ) -> SpeechCues {
        if links.is_empty() && direction.is_none() {
            SpeechCues::None
        } else {
            SpeechCues::Inline {
                direction,
                links,
                tones: self.tones,
            }
        }
    }

    pub fn cancel(&mut self) -> Result<()> {
        self.driver.stop().map_err(Error::Driver)
    }

    pub fn pause(&mut self) -> Result<()> {
        self.driver.pause().map_err(Error::Driver)
    }

    pub fn resume(&mut self) -> Result<()> {
        self.driver.resume().map_err(Error::Driver)
    }

    pub fn toggle(&mut self) -> Result<()> {
        self.driver.toggle().map_err(Error::Driver)
    }

    pub fn get_rate(&self) -> f32 {
        self.driver.get_rate()
    }

    pub fn rate(&self) -> Option<f32> {
        self.driver.option_state_snapshot().rate
    }

    pub fn set_rate(&mut self, rate: f32) -> Result<()> {
        ensure_normalized_rate(rate)?;
        self.driver.set_rate(rate).map_err(Error::Driver)
    }

    pub fn set_rate_option(&mut self, rate: f32) -> Result<SetOptionOutcome> {
        ensure_normalized_rate(rate)?;
        self.driver.set_rate_option(rate).map_err(Error::Driver)
    }

    pub(crate) fn adjust_rate(&mut self, increase: bool, announce: bool) -> Result<()> {
        let announcement = announce.then(|| self.allocate_utterance_id());
        self.driver
            .adjust_rate_and_announce(increase, announcement)
            .map_err(Error::Driver)
    }

    pub fn pitch(&self) -> Option<f32> {
        self.driver.option_state_snapshot().pitch
    }

    pub fn set_pitch_option(&mut self, pitch: f32) -> Result<SetOptionOutcome> {
        ensure_finite_option("pitch", pitch)?;
        self.driver.set_pitch_option(pitch).map_err(Error::Driver)
    }

    pub fn volume(&self) -> Option<f32> {
        self.driver.option_state_snapshot().volume
    }

    pub fn set_volume_option(&mut self, volume: f32) -> Result<SetOptionOutcome> {
        ensure_finite_option("volume", volume)?;
        self.driver.set_volume_option(volume).map_err(Error::Driver)
    }

    pub fn paragraph_pause_ms(&self) -> u64 {
        self.paragraph_pause
            .as_millis()
            .try_into()
            .expect("a paragraph pause created from milliseconds fits in u64")
    }

    /// Set the presentation delay carried by paragraph boundaries in future
    /// speech requests. Already submitted utterances retain their boundary
    /// timing so configuration changes cannot rewrite queued speech.
    pub fn set_paragraph_pause_ms(&mut self, milliseconds: u64) -> Result<()> {
        let pause = Duration::from_millis(milliseconds);
        if Instant::now().checked_add(pause).is_none() {
            return Err(Error::InvalidParagraphPause);
        }
        self.paragraph_pause = pause;
        Ok(())
    }

    pub fn voice(&self) -> Option<VoiceInfo> {
        self.driver.option_state_snapshot().voice.clone()
    }

    pub fn voices(&self) -> Option<Arc<[VoiceInfo]>> {
        self.driver.option_state_snapshot().voices.clone()
    }

    pub fn set_voice_option(&mut self, voice_id: &str) -> Result<SetOptionOutcome> {
        let state = self.driver.option_state_snapshot();
        if state.voice_selection_status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        if state.voice_list_pending {
            return Err(Error::Driver(anyhow::anyhow!(
                "speech voice list is loading; retry voice selection once it is available"
            )));
        }
        if let Some(voices) = state.voices.as_ref()
            && !voices.iter().any(|voice| voice.id == voice_id)
        {
            return Err(Error::Driver(anyhow::anyhow!(
                "speech voice ID is not available: {voice_id}"
            )));
        }
        self.driver
            .set_voice_option(voice_id)
            .map_err(Error::Driver)
    }

    pub fn start(&mut self) -> Result<()> {
        self.driver.start().map_err(Error::Driver)
    }

    pub fn configure_server(&mut self, spec: SpeechServerSpec) -> Result<()> {
        self.driver.configure_server(spec).map_err(Error::Driver)
    }

    pub fn shutdown(&mut self) {
        self.driver.shutdown();
    }

    pub fn symbol_level(&self) -> symbols::Level {
        self.symbol_level
    }

    pub fn set_symbol_level(&mut self, level: symbols::Level) {
        self.symbol_level = level;
    }

    pub fn cycle_symbol_level(&mut self) -> symbols::Level {
        use symbols::Level;
        self.symbol_level = match self.symbol_level {
            Level::None => Level::Some,
            Level::Some => Level::Most,
            Level::Most => Level::All,
            Level::All | Level::Character => Level::None,
        };
        self.symbol_level
    }

    pub fn symbol(&self, key: &str) -> Option<&symbols::SymbolDesc> {
        self.symbols_map.get(key)
    }

    pub fn symbols(&self) -> impl Iterator<Item = (&str, &symbols::SymbolDesc)> {
        self.symbols_map.iter()
    }

    pub fn set_symbol(
        &mut self,
        key: &str,
        replacement: &str,
        level: symbols::Level,
        include_original: symbols::IncludeOriginal,
        repeat: bool,
    ) {
        self.symbols_map
            .put(key, replacement, level, include_original, repeat);
    }

    pub fn remove_symbol(&mut self, key: &str) {
        self.symbols_map.remove(key);
    }

    pub fn clear_symbols(&mut self) {
        self.symbols_map.clear();
    }
}

fn expand_speech_text(
    source: &str,
    symbol_level: symbols::Level,
    symbols_map: &symbols::SymbolMap,
    processed: &mut String,
    run_string: &mut String,
    map_offsets: bool,
    link_spans: &[Range<usize>],
) -> Option<Vec<usize>> {
    processed.clear();
    processed.reserve(source.len());
    run_string.clear();

    let (text, source_base) = if source.chars().all(char::is_whitespace) {
        (source, 0)
    } else {
        let source_base = source.len().saturating_sub(source.trim_start().len());
        (source.trim(), source_base)
    };
    let level = match text.chars().count() {
        1 => symbols::Level::Character,
        _ => symbol_level,
    };
    let mut source_offsets = map_offsets.then(|| {
        let mut offsets = Vec::with_capacity(source.len().saturating_add(1));
        offsets.push(source_base);
        offsets
    });

    let mut link_boundaries = link_spans
        .iter()
        .flat_map(|link| [link.start, link.end])
        .collect::<Vec<_>>();
    link_boundaries.sort_unstable();
    link_boundaries.dedup();

    let mut previous: Option<(usize, &str)> = None;
    let mut run_count = 0usize;
    for current in UnicodeSegmentation::grapheme_indices(text, true)
        .map(Some)
        .chain(std::iter::once(None))
    {
        let current_grapheme = current.map(|(_, grapheme)| grapheme);
        if previous.is_none()
            || (previous.is_some_and(|(_, grapheme)| Some(grapheme) == current_grapheme)
                && current.is_some_and(|(offset, _)| {
                    link_boundaries
                        .binary_search(&(source_base + offset))
                        .is_err()
                }))
        {
            run_count = run_count.saturating_add(1);
            if previous.is_none() {
                previous = current;
            }
            continue;
        }

        let (run_start, grapheme) = previous.expect("a completed grapheme run has a source");
        let run_end = current.map_or(text.len(), |(offset, _)| offset);
        let mut collapse_repeated = run_count >= MIN_REPEAT_COUNT;
        run_string.clear();

        if let Some(symbol) = symbols_map.get(grapheme) {
            if level >= symbol.level {
                match symbol.include_original {
                    symbols::IncludeOriginal::Before
                        if !processed.is_empty() && level != symbols::Level::Character =>
                    {
                        write!(run_string, "{} {} ", grapheme, symbol.replacement)
                            .expect("writing to a String cannot fail")
                    }
                    symbols::IncludeOriginal::After
                        if level != symbols::Level::Character
                            && preserves_original_after(
                                grapheme,
                                !processed.is_empty(),
                                &text[run_end..],
                            ) =>
                    {
                        write!(run_string, " {}{} ", symbol.replacement, grapheme)
                            .expect("writing to a String cannot fail")
                    }
                    _ => write!(run_string, " {} ", symbol.replacement)
                        .expect("writing to a String cannot fail"),
                }
            } else {
                collapse_repeated = false;
            }
            if !symbol.repeat {
                collapse_repeated = false;
            }
        }

        if run_string.is_empty()
            && let Some(emoji) = emojis::get(grapheme)
        {
            write!(run_string, " {} ", emoji.name()).expect("writing to a String cannot fail");
        }
        if run_string.is_empty() {
            collapse_repeated = false;
            run_string.push_str(grapheme);
        }
        if run_string
            .chars()
            .all(|character| character.is_whitespace() || character.is_numeric())
        {
            collapse_repeated = false;
        }

        let absolute_start = source_base.saturating_add(run_start);
        let absolute_end = source_base.saturating_add(run_end);
        if collapse_repeated {
            let output_start = processed.len();
            write!(processed, " {} {} ", run_count, run_string)
                .expect("writing to a String cannot fail");
            map_generated_text(
                &mut source_offsets,
                output_start,
                processed.len(),
                absolute_start,
                absolute_end,
            );
        } else if run_string == grapheme {
            append_exact_text(
                processed,
                &mut source_offsets,
                &text[run_start..run_end],
                absolute_start,
            );
        } else {
            for occurrence in 0..run_count {
                let occurrence_start =
                    absolute_start.saturating_add(occurrence.saturating_mul(grapheme.len()));
                let occurrence_end = occurrence_start.saturating_add(grapheme.len());
                let output_start = processed.len();
                processed.push_str(run_string);
                map_generated_text(
                    &mut source_offsets,
                    output_start,
                    processed.len(),
                    occurrence_start,
                    occurrence_end,
                );
            }
        }

        previous = current;
        run_count = usize::from(current.is_some());
    }

    source_offsets
}

fn is_opening_punctuation(grapheme: &str) -> bool {
    matches!(
        grapheme,
        "(" | "[" | "{" | "¡" | "¿" | "“" | "‘" | "«" | "（" | "【" | "「" | "『"
    )
}

fn preserves_original_after(grapheme: &str, has_prefix: bool, trailing: &str) -> bool {
    if is_opening_punctuation(grapheme) {
        return true;
    }
    if !has_prefix {
        return false;
    }
    let rest = trailing.trim_start_matches(|ch| {
        matches!(
            ch,
            '"' | '\'' | ')' | ']' | '}' | '”' | '’' | '!' | '?' | '.' | '…'
        )
    });
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

fn append_exact_text(
    output: &mut String,
    source_offsets: &mut Option<Vec<usize>>,
    text: &str,
    source_start: usize,
) {
    let output_start = output.len();
    output.push_str(text);
    let Some(source_offsets) = source_offsets else {
        return;
    };
    debug_assert_eq!(source_offsets.len(), output_start.saturating_add(1));
    source_offsets.extend((1..=text.len()).map(|offset| source_start.saturating_add(offset)));
}

fn map_generated_text(
    source_offsets: &mut Option<Vec<usize>>,
    output_start: usize,
    output_end: usize,
    source_start: usize,
    source_end: usize,
) {
    let Some(source_offsets) = source_offsets else {
        return;
    };
    debug_assert_eq!(source_offsets.len(), output_start.saturating_add(1));
    source_offsets.resize(output_end.saturating_add(1), source_start);
    if let Some(last) = source_offsets.last_mut() {
        *last = source_end;
    }
}

fn expand_case_with_offsets(text: String, source_offsets: Vec<usize>) -> (String, Vec<usize>) {
    let (text, source_offsets) = insert_case_boundaries(text, source_offsets, &EXPAND_START_CAPS);
    insert_case_boundaries(text, source_offsets, &EXPAND_END_CAPS)
}

fn map_spoken_links(
    source: &str,
    links: &[Range<usize>],
    spoken: &str,
    source_offsets: &[usize],
) -> Vec<SpeechLink> {
    let mut mapped = Vec::with_capacity(links.len());
    for link in links {
        if link.start > link.end
            || !source.is_char_boundary(link.start)
            || !source.is_char_boundary(link.end)
        {
            continue;
        }
        let mut start = source_offsets.partition_point(|source_offset| *source_offset < link.start);
        while start < spoken.len() && !spoken.is_char_boundary(start) {
            start += 1;
        }
        let mut end = source_offsets.partition_point(|source_offset| *source_offset < link.end);
        while end < spoken.len() && !spoken.is_char_boundary(end) {
            end += 1;
        }
        let audible_offset = spoken
            .get(start..end.min(spoken.len()))
            .and_then(|text| {
                text.char_indices()
                    .find(|(_, character)| !character.is_whitespace())
            })
            .map(|(relative, _)| start + relative);
        mapped.push(SpeechLink {
            offset: audible_offset.unwrap_or_else(|| start.min(spoken.len())),
            audible: audible_offset.is_some(),
        });
    }
    mapped.sort_unstable();
    mapped.dedup();
    mapped
}

fn insert_case_boundaries(
    text: String,
    source_offsets: Vec<usize>,
    pattern: &Regex,
) -> (String, Vec<usize>) {
    let positions = pattern
        .captures_iter(&text)
        .filter_map(|captures| captures.get(2).map(|group| group.start()))
        .collect::<Vec<_>>();
    if positions.is_empty() {
        return (text, source_offsets);
    }

    debug_assert_eq!(source_offsets.len(), text.len().saturating_add(1));
    let mut expanded = String::with_capacity(text.len().saturating_add(positions.len()));
    let mut expanded_offsets =
        Vec::with_capacity(source_offsets.len().saturating_add(positions.len()));
    expanded_offsets.push(source_offsets[0]);
    let mut previous = 0usize;
    for position in positions {
        expanded.push_str(&text[previous..position]);
        expanded_offsets.extend_from_slice(&source_offsets[previous + 1..=position]);
        expanded.push(' ');
        expanded_offsets.push(source_offsets[position]);
        previous = position;
    }
    expanded.push_str(&text[previous..]);
    expanded_offsets.extend_from_slice(&source_offsets[previous + 1..]);
    (expanded, expanded_offsets)
}

fn require_option(name: &str, outcome: SetOptionOutcome) -> Result<()> {
    match outcome {
        SetOptionOutcome::Accepted => Ok(()),
        SetOptionOutcome::Unsupported => Err(Error::Driver(anyhow::anyhow!(
            "lector.o.speech.{name} became unavailable while committing configuration"
        ))),
    }
}

fn ensure_finite_option(name: &str, value: f32) -> Result<()> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(Error::Driver(anyhow::anyhow!(
            "speech {name} must be finite"
        )))
    }
}

fn ensure_normalized_rate(rate: f32) -> Result<()> {
    if rate_is_normalized(rate) {
        Ok(())
    } else {
        Err(Error::Driver(anyhow::anyhow!(
            "speech rate must be between 0 and 100 inclusive"
        )))
    }
}

/// Collapse one physical line boundary to a space and split a logical
/// paragraph boundary into independently sequenced utterances. CRLF is one
/// boundary; lone CR is accepted for terminal-originated text.
fn split_paragraphs_with_links(text: &str, links: &[SpeechLink]) -> Vec<(String, Vec<SpeechLink>)> {
    if text.is_empty() && links.is_empty() {
        return Vec::new();
    }
    if !text.contains(['\r', '\n']) {
        return vec![(text.to_owned(), links.to_vec())];
    }

    let mut chunks = Vec::new();
    let mut chunk = String::with_capacity(text.len());
    let mut chunk_links = Vec::new();
    let mut links = links.iter().copied().peekable();
    let mut newlines = 0usize;
    let mut characters = text.char_indices().peekable();
    while let Some((offset, character)) = characters.next() {
        if matches!(character, '\r' | '\n') {
            while links.next_if(|link| link.offset <= offset).is_some() {
                chunk_links.push(SpeechLink {
                    offset: chunk.len(),
                    audible: false,
                });
            }
            if character == '\r' && matches!(characters.peek(), Some((_, '\n'))) {
                characters.next();
            }
            newlines += 1;
            continue;
        }
        if newlines == 1 {
            chunk.push(' ');
        } else if newlines >= 2 {
            push_paragraph(&mut chunks, &mut chunk, &mut chunk_links);
        }
        newlines = 0;
        while let Some(link) = links.next_if(|link| link.offset <= offset) {
            chunk_links.push(SpeechLink {
                offset: chunk.len(),
                audible: link.audible,
            });
        }
        chunk.push(character);
    }
    chunk_links.extend(links.map(|_| SpeechLink {
        offset: chunk.len(),
        audible: false,
    }));
    push_paragraph(&mut chunks, &mut chunk, &mut chunk_links);
    chunks
}

fn push_paragraph(
    chunks: &mut Vec<(String, Vec<SpeechLink>)>,
    chunk: &mut String,
    links: &mut Vec<SpeechLink>,
) {
    let paragraph = chunk.trim();
    if !paragraph.is_empty() || !links.is_empty() {
        let trimmed_start = chunk.len() - chunk.trim_start().len();
        for link in links.iter_mut() {
            link.offset = link
                .offset
                .saturating_sub(trimmed_start)
                .min(paragraph.len());
        }
        links.sort_unstable();
        links.dedup();
        chunks.push((paragraph.to_owned(), std::mem::take(links)));
    }
    chunk.clear();
}

#[cfg(test)]
fn split_paragraphs(text: &str) -> Vec<String> {
    split_paragraphs_with_links(text, &[])
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_PARAGRAPH_PAUSE_MS, Driver, Error, Speech, UtteranceBoundary,
        protocol::{NORMAL_RATE, UtteranceId},
        split_paragraphs, symbols,
    };
    use std::{cell::RefCell, rc::Rc, time::Duration};

    struct RecordingDriver(Rc<RefCell<Vec<String>>>);

    impl Driver for RecordingDriver {
        fn speak(&mut self, text: &str, _interrupt: bool) -> anyhow::Result<()> {
            self.0.borrow_mut().push(text.to_string());
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn supports_ordered_utterances(&self) -> bool {
            true
        }

        fn get_rate(&self) -> f32 {
            1.0
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn recorder() -> (Speech, Rc<RefCell<Vec<String>>>) {
        let output = Rc::new(RefCell::new(Vec::new()));
        let speech = Speech::new(Box::new(RecordingDriver(Rc::clone(&output))));
        (speech, output)
    }

    #[test]
    fn normalizes_symbols_repetitions_casing_and_whitespace() {
        let (mut speech, output) = recorder();

        speech
            .speak("  camelCase HTTPServer ####  ", false)
            .unwrap();
        speech.speak(" ", false).unwrap();

        assert_eq!(
            output.borrow().as_slice(),
            ["camel Case HTTP Server  4  number  ", " space "]
        );
    }

    #[test]
    fn reader_normalization_maps_expanded_speech_back_to_source_bytes() {
        let (mut speech, output) = recorder();
        speech.set_symbol_level(symbols::Level::All);
        speech.set_symbol(
            "∩",
            "intersect",
            symbols::Level::Some,
            symbols::IncludeOriginal::Never,
            false,
        );
        let source = "A∩camelCase";

        let submission = speech.speak_for_reader(source).unwrap();

        let spoken = output.borrow()[0].clone();
        assert_eq!(spoken, "A intersect camel Case");
        let symbol_word = spoken.find("intersect").unwrap();
        assert_eq!(submission.source_offset(symbol_word), 1);
        let camel_word = spoken.find("camel").unwrap();
        assert_eq!(submission.source_offset(camel_word), "A∩".len());
        let case_word = spoken.find("Case").unwrap();
        assert_eq!(
            submission.source_offset(case_word),
            source.find("Case").unwrap()
        );
        assert_eq!(submission.source_offset(spoken.len()), source.len());
    }

    #[test]
    fn spoken_link_fallback_keeps_labels_at_their_source_position() {
        let (mut speech, output) = recorder();
        speech
            .speak_with_links("Release notes", std::slice::from_ref(&(0..13)), false)
            .unwrap();
        speech
            .speak_with_links("See Release notes", std::slice::from_ref(&(4..17)), false)
            .unwrap();
        speech
            .speak_with_links(
                "a \n\n café and news",
                std::slice::from_ref(&(5..10)),
                false,
            )
            .unwrap();
        speech
            .speak_with_links("Old new", std::slice::from_ref(&(3..4)), false)
            .unwrap();
        assert_eq!(
            output.borrow().as_slice(),
            [
                "link Release notes",
                "See link Release notes",
                "a",
                "link café and news",
                "Old link new",
            ]
        );
    }

    #[test]
    fn one_newline_is_space_and_paragraph_boundaries_are_separate_chunks() {
        assert_eq!(split_paragraphs("hello\nworld"), ["hello world"]);
        assert_eq!(
            split_paragraphs("first\n\nsecond\r\n\r\nthird"),
            ["first", "second", "third"]
        );
        assert_eq!(split_paragraphs("one\rline"), ["one line"]);
        assert_eq!(split_paragraphs("a\0b"), ["a\0b"]);

        let (mut speech, output) = recorder();
        speech.speak("hello\nworld", false).unwrap();
        speech.speak("first\n\nsecond", false).unwrap();
        assert_eq!(
            output.borrow().as_slice(),
            ["hello world", "first", "second"]
        );
    }

    type IdentifiedCall = (String, String, bool, UtteranceBoundary);

    struct IdDriver(Rc<RefCell<Vec<IdentifiedCall>>>);

    impl Driver for IdDriver {
        fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
            unreachable!("Speech submits identified utterances")
        }

        fn speak_utterance_with_boundary(
            &mut self,
            id: &UtteranceId,
            text: &str,
            interrupt: bool,
            boundary: UtteranceBoundary,
        ) -> anyhow::Result<()> {
            self.0.borrow_mut().push((
                id.as_str().to_owned(),
                text.to_owned(),
                interrupt,
                boundary,
            ));
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn supports_ordered_utterances(&self) -> bool {
            true
        }

        fn get_rate(&self) -> f32 {
            1.0
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn speak_returns_a_logical_id_and_chunks_have_stable_child_ids() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut speech = Speech::new(Box::new(IdDriver(Rc::clone(&calls))));
        assert_eq!(speech.paragraph_pause_ms(), DEFAULT_PARAGRAPH_PAUSE_MS);
        speech.set_paragraph_pause_ms(37).unwrap();

        let id = speech.speak("first\n\nsecond", true).unwrap();

        assert_eq!(id.as_str(), "1");
        assert_eq!(
            calls.borrow().as_slice(),
            [
                (
                    "1:0".to_owned(),
                    "first".to_owned(),
                    true,
                    UtteranceBoundary::Immediate,
                ),
                (
                    "1:1".to_owned(),
                    "second".to_owned(),
                    false,
                    UtteranceBoundary::Paragraph(Duration::from_millis(37)),
                ),
            ]
        );
    }

    #[test]
    fn host_without_terminal_evidence_receives_one_normalized_utterance() {
        struct Unsequenced(Rc<RefCell<Vec<String>>>);

        impl Driver for Unsequenced {
            fn speak(&mut self, text: &str, _interrupt: bool) -> anyhow::Result<()> {
                self.0.borrow_mut().push(text.to_owned());
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn get_rate(&self) -> f32 {
                1.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut speech = Speech::new(Box::new(Unsequenced(Rc::clone(&calls))));
        speech.speak("first\n\nsecond\nthird", false).unwrap();

        assert_eq!(calls.borrow().as_slice(), ["first second third"]);
    }

    #[test]
    fn empty_input_does_not_reach_the_driver() {
        let (mut speech, output) = recorder();

        speech.speak("", false).unwrap();

        assert!(output.borrow().is_empty());
    }

    struct FailsOnceDriver {
        failed: bool,
        output: Rc<RefCell<Vec<String>>>,
    }

    impl Driver for FailsOnceDriver {
        fn speak(&mut self, text: &str, _interrupt: bool) -> anyhow::Result<()> {
            if !self.failed {
                self.failed = true;
                anyhow::bail!("expected failure");
            }
            self.output.borrow_mut().push(text.to_string());
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn get_rate(&self) -> f32 {
            1.0
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn normalization_buffers_remain_usable_after_driver_error() {
        let output = Rc::new(RefCell::new(Vec::new()));
        let mut speech = Speech::new(Box::new(FailsOnceDriver {
            failed: false,
            output: Rc::clone(&output),
        }));

        assert!(speech.speak("firstValue", false).is_err());
        speech.speak("secondValue", false).unwrap();

        assert_eq!(output.borrow().as_slice(), ["second Value"]);
    }

    #[test]
    fn repetition_threshold_and_symbol_level_boundaries_are_exact() {
        let (mut speech, output) = recorder();

        speech.speak("###", false).unwrap();
        speech.speak("####", false).unwrap();
        speech.speak("1111", false).unwrap();
        speech.set_symbol_level(symbols::Level::None);
        speech.speak("####", false).unwrap();

        assert_eq!(
            output.borrow().as_slice(),
            [" number  number  number ", " 4  number  ", "1111", "####"]
        );
    }

    #[test]
    fn custom_symbols_support_original_placement_removal_and_clear() {
        let (mut speech, output) = recorder();
        speech.set_symbol(
            "!",
            "before",
            symbols::Level::Some,
            symbols::IncludeOriginal::Before,
            false,
        );
        speech.set_symbol(
            "?",
            "after",
            symbols::Level::Some,
            symbols::IncludeOriginal::After,
            false,
        );

        let before = speech.symbol("!").unwrap();
        assert_eq!(before.replacement, "before");
        assert!(before.level == symbols::Level::Some);
        assert_eq!(before.include_original.to_string(), "before");
        assert!(!before.repeat);

        speech.speak("a!", false).unwrap();
        speech.speak("a?", true).unwrap();
        speech.speak("!", false).unwrap();
        speech.remove_symbol("!");
        assert!(speech.symbol("!").is_none());
        speech.clear_symbols();
        assert!(speech.symbol("?").is_none());

        assert_eq!(
            output.borrow().as_slice(),
            ["a! before ", "a after? ", " before "]
        );
    }

    #[test]
    fn mid_token_punctuation_omits_fabricated_original_boundaries() {
        let (mut speech, output) = recorder();
        speech.set_symbol_level(symbols::Level::All);

        for sample in [
            "foo.com",
            ".gitignore",
            ". /etc/profile",
            "? help",
            "3.14",
            "1–2",
            "a – b",
            "Hello. Next.",
            "Are you sure?",
            "\"Hello?\"",
            "foo?bar",
            "println!(x)",
            "std::io",
            "a, b",
            "1,000",
            "foo()?.bar()",
        ] {
            speech.speak(sample, false).unwrap();
        }

        assert_eq!(
            output.borrow().as_slice(),
            [
                "foo dot com",
                " dot gitignore",
                " dot   slash etc slash profile",
                " question  help",
                "3 dot 14",
                "1 en dash 2",
                "a  en dash–  b",
                "Hello dot.  Next dot. ",
                "Are you sure question? ",
                " quote Hello question?  quote ",
                "foo question bar",
                "println bang  left paren( x) right paren ",
                "std colon  colon io",
                "a comma,  b",
                "1 comma 000",
                "foo left paren( ) right paren  question  dot bar left paren( ) right paren ",
            ]
        );
    }

    #[derive(Default)]
    struct DriverState {
        speaks: Vec<(String, bool)>,
        cancels: usize,
        pauses: usize,
        resumes: usize,
        toggles: usize,
        rate: f32,
    }

    struct StatefulDriver(Rc<RefCell<DriverState>>);

    impl Driver for StatefulDriver {
        fn speak(&mut self, text: &str, interrupt: bool) -> anyhow::Result<()> {
            self.0
                .borrow_mut()
                .speaks
                .push((text.to_owned(), interrupt));
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            self.0.borrow_mut().cancels += 1;
            Ok(())
        }

        fn pause(&mut self) -> anyhow::Result<()> {
            self.0.borrow_mut().pauses += 1;
            Ok(())
        }

        fn resume(&mut self) -> anyhow::Result<()> {
            self.0.borrow_mut().resumes += 1;
            Ok(())
        }

        fn toggle(&mut self) -> anyhow::Result<()> {
            self.0.borrow_mut().toggles += 1;
            Ok(())
        }

        fn get_rate(&self) -> f32 {
            self.0.borrow().rate
        }

        fn set_rate(&mut self, rate: f32) -> anyhow::Result<()> {
            self.0.borrow_mut().rate = rate;
            Ok(())
        }
    }

    #[test]
    fn control_operations_and_interrupt_flag_reach_the_driver() {
        let state = Rc::new(RefCell::new(DriverState {
            rate: NORMAL_RATE,
            ..DriverState::default()
        }));
        let mut speech = Speech::new(Box::new(StatefulDriver(Rc::clone(&state))));

        assert_eq!(speech.get_rate(), NORMAL_RATE);
        speech.set_rate(75.0).unwrap();
        speech.cancel().unwrap();
        speech.pause().unwrap();
        speech.resume().unwrap();
        speech.toggle().unwrap();
        speech.speak("hello", true).unwrap();

        assert_eq!(speech.get_rate(), 75.0);
        assert_eq!(state.borrow().cancels, 1);
        assert_eq!(state.borrow().pauses, 1);
        assert_eq!(state.borrow().resumes, 1);
        assert_eq!(state.borrow().toggles, 1);
        assert_eq!(state.borrow().speaks.as_slice(), [("hello".into(), true)]);

        speech.set_symbol_level(symbols::Level::Character);
        assert!(speech.cycle_symbol_level() == symbols::Level::None);
    }

    struct FailingControlDriver;

    impl Driver for FailingControlDriver {
        fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
            anyhow::bail!("speak failed")
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("cancel failed")
        }

        fn pause(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("pause failed")
        }

        fn resume(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("resume failed")
        }

        fn toggle(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("toggle failed")
        }

        fn get_rate(&self) -> f32 {
            NORMAL_RATE
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            anyhow::bail!("rate failed")
        }
    }

    #[test]
    fn every_driver_failure_is_wrapped_as_a_speech_error() {
        let mut speech = Speech::new(Box::new(FailingControlDriver));

        for error in [
            speech.speak("text", false).unwrap_err(),
            speech.cancel().unwrap_err(),
            speech.pause().unwrap_err(),
            speech.resume().unwrap_err(),
            speech.toggle().unwrap_err(),
            speech.set_rate(75.0).unwrap_err(),
        ] {
            assert!(matches!(error, Error::Driver(_)));
            assert!(error.to_string().starts_with("speech driver:"));
        }

        for rate in [-0.01, 100.01, f32::NAN] {
            let error = speech.set_rate(rate).unwrap_err();
            assert!(error.to_string().contains("between 0 and 100"));
        }
    }
}
