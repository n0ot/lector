//! Deferred process-speech lifecycle and crash supervision.
//!
//! [`Supervisor`] is deliberately synchronous. It is intended to live below
//! [`super::worker::BoundedAsyncDriver`], which keeps every process spawn and
//! RPC call on the speech worker while the terminal event loop interacts only
//! with [`SupervisorHandle`].

use super::{
    CapabilityStatus, Driver, OptionState, ReaderSpeechEvent, ReaderSupport, SetOptionOutcome,
    SpeechCues, SpeechServerSpec, UtteranceBoundary,
    manager::{Host, SpeechManager},
    proc_driver,
    protocol::{NORMAL_RATE, SettingSupport, UtteranceId, VoiceInfo, rate_is_normalized},
};
use anyhow::{Context, Result as DriverResult, anyhow};
use mio::Waker;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

// Keep voice metadata RPCs out of the initial speech and rapid navigation burst.
// This deadline only gates optional work during the worker's existing idle poll.
const VOICE_DISCOVERY_QUIET: Duration = Duration::from_millis(250);

struct VoiceDiscovery {
    after: Instant,
    current: bool,
}

const CRASH_WINDOW: Duration = Duration::from_secs(30);
const MAX_EVENTS: usize = 32;
const MAX_PENDING_SPEECH_BYTES: usize = 256 * 1024;
const MAX_PENDING_SPEECH_ITEM_BYTES: usize = 64 * 1024;

/// A lifecycle transition for the main event loop to consume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SupervisorEvent {
    /// Speech cannot safely continue and Lector should leave its event loop.
    Fatal(String),
    /// A runtime server replacement committed successfully.
    Reconfigured(SpeechServerSpec),
    /// A runtime replacement failed and the previous server remains active.
    ReconfigureFailed(String),
}

type Notifier = Arc<dyn Fn() + Send + Sync + 'static>;
type Terminator = Arc<dyn Fn() + Send + Sync + 'static>;

#[derive(Default)]
struct HandleState {
    events: VecDeque<SupervisorEvent>,
    owned_terminators: BTreeMap<u64, Terminator>,
    notifier: Option<Notifier>,
    shutting_down: bool,
    reader_support: ReaderSupport,
    reader_events: VecDeque<ReaderSpeechEvent>,
}

struct HandleInner {
    state: Mutex<HandleState>,
}

/// Cloneable, nonblocking control plane for a speech [`Supervisor`].
///
/// This handle never performs speech RPC. `terminate` only sends the current
/// child a kill request so a worker blocked in pipe I/O can unwind promptly.
#[derive(Clone)]
pub struct SupervisorHandle {
    inner: Arc<HandleInner>,
}

impl SupervisorHandle {
    /// Attach the event-loop waker used for lifecycle notifications.
    ///
    /// If events were queued before attachment, the newly attached waker is
    /// fired once immediately. Replacing a waker is safe and does not discard
    /// queued events.
    pub fn set_waker(&self, waker: Arc<Waker>) {
        self.set_notifier(Arc::new(move || {
            let _ = waker.wake();
        }));
    }

    /// Attach an event callback instead of a mio waker.
    ///
    /// The callback can run on the speech worker and must return promptly. A
    /// panic is contained so a notification cannot kill that worker.
    pub fn set_notifier(&self, notifier: Notifier) {
        let has_events = {
            let mut state = self.lock();
            state.notifier = Some(Arc::clone(&notifier));
            !state.events.is_empty()
        };
        if has_events {
            notify(&notifier);
        }
    }

    /// Drain all currently queued lifecycle events in emission order.
    #[must_use]
    pub fn take_events(&self) -> Vec<SupervisorEvent> {
        self.lock().events.drain(..).collect()
    }

    /// Return the latest negotiated reader capability without speech-host I/O.
    #[must_use]
    pub fn reader_support(&self) -> ReaderSupport {
        self.lock().reader_support
    }

    /// Drain validated progress and terminal events in host order.
    #[must_use]
    pub fn take_reader_events(&self) -> Vec<ReaderSpeechEvent> {
        self.lock().reader_events.drain(..).collect()
    }

    /// Terminate the currently active direct child, if any.
    ///
    /// Reaping remains the speech worker's responsibility.
    pub fn terminate(&self) {
        let terminators: Vec<_> = {
            let mut state = self.lock();
            state.shutting_down = true;
            state.owned_terminators.values().cloned().collect()
        };
        for terminator in terminators {
            terminator();
        }
    }

    fn new() -> Self {
        Self {
            inner: Arc::new(HandleInner {
                state: Mutex::new(HandleState::default()),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HandleState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register_child(&self, generation: u64, terminator: Terminator) {
        let terminate_immediately = {
            let mut state = self.lock();
            if state.shutting_down {
                true
            } else {
                state
                    .owned_terminators
                    .insert(generation, terminator.clone());
                false
            }
        };
        if terminate_immediately {
            terminator();
        }
    }

    fn unregister_child(&self, generation: u64) {
        self.lock().owned_terminators.remove(&generation);
    }

    fn is_shutting_down(&self) -> bool {
        self.lock().shutting_down
    }

    fn push_event(&self, event: SupervisorEvent) {
        let notifier = {
            let mut state = self.lock();
            if state.events.len() == MAX_EVENTS {
                let _ = state.events.pop_front();
            }
            state.events.push_back(event);
            state.notifier.clone()
        };
        if let Some(notifier) = notifier {
            notify(&notifier);
        }
    }

    fn publish_reader_state(
        &self,
        support: ReaderSupport,
        events: impl IntoIterator<Item = ReaderSpeechEvent>,
    ) {
        const MAX_READER_EVENTS: usize = 256;
        let notifier = {
            let mut state = self.lock();
            state.reader_support = support;
            let mut changed = false;
            for event in events {
                if state.reader_events.len() == MAX_READER_EVENTS {
                    let _ = state.reader_events.pop_front();
                }
                state.reader_events.push_back(event);
                changed = true;
            }
            changed.then(|| state.notifier.clone()).flatten()
        };
        if let Some(notifier) = notifier {
            notify(&notifier);
        }
    }
}

fn notify(notifier: &Notifier) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| notifier()));
}

struct ManagedProcess {
    host: Box<dyn Host + Send>,
    terminator: Terminator,
    _ownership: ChildOwnership,
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        // ProcDriver's Drop performs the synchronous reap immediately after
        // this kill request. Both happen only on the speech worker.
        (self.terminator)();
    }
}

struct ChildOwnership {
    generation: u64,
    handle: SupervisorHandle,
}

impl ChildOwnership {
    fn register(&self, terminator: Terminator) {
        self.handle.register_child(self.generation, terminator);
    }
}

impl Drop for ChildOwnership {
    fn drop(&mut self) {
        self.handle.unregister_child(self.generation);
    }
}

trait ProcessFactory: Send {
    fn spawn(
        &mut self,
        spec: &SpeechServerSpec,
        ownership: ChildOwnership,
    ) -> DriverResult<ManagedProcess>;
}

struct ProcFactory;

impl ProcessFactory for ProcFactory {
    fn spawn(
        &mut self,
        spec: &SpeechServerSpec,
        ownership: ChildOwnership,
    ) -> DriverResult<ManagedProcess> {
        let command = command_for_spec(spec)?;
        let mut registered_terminator = None;
        let host = proc_driver::ProcDriver::new_with_args_and_registration(
            &command.program,
            &command.args,
            proc_driver::RpcTimeouts::default(),
            |termination| {
                let terminator: Terminator = Arc::new(move || termination.terminate());
                ownership.register(Arc::clone(&terminator));
                registered_terminator = Some(terminator);
            },
        )
        .with_context(|| format!("start speech server {}", command.program.display()))?;
        let terminator = registered_terminator
            .expect("ProcDriver registers its termination handle before returning");
        Ok(ManagedProcess {
            host: Box::new(host),
            terminator,
            _ownership: ownership,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
struct ServerCommand {
    program: PathBuf,
    args: Vec<String>,
}

fn command_for_spec(spec: &SpeechServerSpec) -> DriverResult<ServerCommand> {
    match spec {
        SpeechServerSpec::Native => Ok(ServerCommand {
            program: std::env::current_exe().context("locate Lector native speech host")?,
            args: vec![
                "tts".to_owned(),
                "--parent-pid".to_owned(),
                std::process::id().to_string(),
            ],
        }),
        SpeechServerSpec::Process { program, args } => Ok(ServerCommand {
            program: PathBuf::from(program),
            args: args.clone(),
        }),
    }
}

#[derive(Debug)]
struct PendingSpeech {
    id: UtteranceId,
    text: String,
    interrupt: bool,
    boundary: UtteranceBoundary,
    cues: SpeechCues,
}

impl PendingSpeech {
    fn queue_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.id.as_str().len())
            .saturating_add(self.text.len())
            .saturating_add(self.cues.queue_bytes())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfiguredSpeechOption {
    Rate,
    Pitch,
    Volume,
    Voice,
}

impl ConfiguredSpeechOption {
    const fn lua_name(self) -> &'static str {
        match self {
            Self::Rate => "lector.o.speech.rate",
            Self::Pitch => "lector.o.speech.pitch",
            Self::Volume => "lector.o.speech.volume",
            Self::Voice => "lector.o.speech.voice",
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ConfiguredSpeechOptionError {
    #[error("{option_name} is unavailable: speech host does not support {operation}", option_name = .option.lua_name())]
    Unsupported {
        option: ConfiguredSpeechOption,
        operation: &'static str,
    },
    #[error("speech host rejected {option_name} value {value:?}", option_name = .option.lua_name())]
    Rejected {
        option: ConfiguredSpeechOption,
        value: String,
        #[source]
        source: anyhow::Error,
    },
}

impl ConfiguredSpeechOptionError {
    const fn option(&self) -> ConfiguredSpeechOption {
        match self {
            Self::Unsupported { option, .. } | Self::Rejected { option, .. } => *option,
        }
    }
}

/// Owns the selected process-backed speech server and its recovery policy.
///
/// Construction is deferred: no process is created until [`Driver::start`].
/// Put this driver underneath [`super::worker::BoundedAsyncDriver`] so all of
/// its methods except [`Self::handle`] execute on the speech worker.
pub struct Supervisor {
    spec: SpeechServerSpec,
    active: Option<ManagedProcess>,
    effective_rate: Option<f32>,
    configured_rate: Option<f32>,
    session_rate: Option<f32>,
    rate_feedback: Option<UtteranceId>,
    pending_rate: Option<f32>,
    desired_pitch: Option<f32>,
    pending_pitch: Option<f32>,
    desired_volume: Option<f32>,
    pending_volume: Option<f32>,
    desired_voice: Option<String>,
    pending_voice: Option<String>,
    option_state: Arc<OptionState>,
    option_state_revision: u64,
    voice_discovery: Option<VoiceDiscovery>,
    pending_speech: VecDeque<PendingSpeech>,
    pending_speech_bytes: usize,
    pending_speech_paused: bool,
    manager: SpeechManager,
    next_compatibility_id: u64,
    started: bool,
    startup_error: Option<String>,
    fatal_error: Option<String>,
    last_crash: Option<Instant>,
    handle: SupervisorHandle,
    next_generation: u64,
    factory: Box<dyn ProcessFactory>,
    clock: SupervisorClock,
}

enum SupervisorClock {
    Real,
    #[cfg(test)]
    Custom(Box<dyn Fn() -> Instant + Send>),
}

impl Supervisor {
    /// Create a deferred supervisor for `spec` without spawning it.
    #[must_use]
    pub fn new(spec: SpeechServerSpec) -> Self {
        Self::new_with_clock(spec, Box::new(ProcFactory), SupervisorClock::Real)
    }

    /// Return the nonblocking event-loop/shutdown handle.
    #[must_use]
    pub fn handle(&self) -> SupervisorHandle {
        self.handle.clone()
    }

    /// Return the currently selected server specification.
    #[must_use]
    pub fn server_spec(&self) -> &SpeechServerSpec {
        &self.spec
    }

    fn new_with_clock(
        spec: SpeechServerSpec,
        factory: Box<dyn ProcessFactory>,
        clock: SupervisorClock,
    ) -> Self {
        Self {
            spec,
            active: None,
            effective_rate: None,
            configured_rate: None,
            session_rate: None,
            rate_feedback: None,
            pending_rate: None,
            desired_pitch: None,
            pending_pitch: None,
            desired_volume: None,
            pending_volume: None,
            desired_voice: None,
            pending_voice: None,
            option_state: Arc::new(OptionState::default()),
            option_state_revision: 0,
            voice_discovery: None,
            pending_speech: VecDeque::new(),
            pending_speech_bytes: 0,
            pending_speech_paused: false,
            manager: SpeechManager::default(),
            next_compatibility_id: 1,
            started: false,
            startup_error: None,
            fatal_error: None,
            last_crash: None,
            handle: SupervisorHandle::new(),
            next_generation: 1,
            factory,
            clock,
        }
    }

    #[cfg(test)]
    fn new_inner(
        spec: SpeechServerSpec,
        factory: Box<dyn ProcessFactory>,
        now: Box<dyn Fn() -> Instant + Send>,
    ) -> Self {
        Self::new_with_clock(spec, factory, SupervisorClock::Custom(now))
    }

    fn now(&self) -> Instant {
        match &self.clock {
            SupervisorClock::Real => Instant::now(),
            #[cfg(test)]
            SupervisorClock::Custom(now) => now(),
        }
    }

    fn spawn_ready(
        &mut self,
        spec: &SpeechServerSpec,
    ) -> DriverResult<(ManagedProcess, Option<f32>)> {
        if self.handle.is_shutting_down() {
            return Err(anyhow!("speech supervisor is shutting down"));
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let ownership = ChildOwnership {
            generation,
            handle: self.handle.clone(),
        };
        let mut candidate = self.factory.spawn(spec, ownership)?;
        if self.handle.is_shutting_down() {
            drop(candidate);
            return Err(anyhow!("speech supervisor is shutting down"));
        }
        let legacy = candidate.host.has_legacy_queue();
        let writable = legacy || candidate.host.capabilities().settings.rate.can_write();
        let configured_rate = self.pending_rate.or(self.configured_rate);
        if configured_rate.is_some() && !writable {
            return Err(ConfiguredSpeechOptionError::Unsupported {
                option: ConfiguredSpeechOption::Rate,
                operation: "setting rate",
            }
            .into());
        }

        // A keyboard override can carry across hosts that accept it, but
        // cannot veto a restart or replacement as a configured rate can.
        let mut applied_rate = None;
        let session_rate = self.session_rate.filter(|_| self.pending_rate.is_none());
        if let Some(rate) = session_rate.filter(|_| writable) {
            match candidate.host.set_rate(rate) {
                Ok(actual) => applied_rate = Some(actual),
                Err(error) if is_transport_failure(&error) => return Err(error),
                Err(error) => warn_option_failure("restoring the session rate", &error),
            }
        }
        if applied_rate.is_none()
            && let Some(rate) = configured_rate.or_else(|| {
                legacy.then(|| session_rate.map_or_else(|| self.get_rate(), |_| NORMAL_RATE))
            })
        {
            applied_rate = Some(candidate.host.set_rate(rate).map_err(|source| {
                ConfiguredSpeechOptionError::Rejected {
                    option: ConfiguredSpeechOption::Rate,
                    value: rate.to_string(),
                    source,
                }
            })?);
        }
        let requested_pitch = self.pending_pitch.or(self.desired_pitch);
        let applied_pitch = if let Some(pitch) = requested_pitch {
            if candidate.host.capabilities().settings.pitch.can_write() {
                Some(candidate.host.set_pitch(pitch).map_err(|source| {
                    anyhow::Error::new(ConfiguredSpeechOptionError::Rejected {
                        option: ConfiguredSpeechOption::Pitch,
                        value: pitch.to_string(),
                        source,
                    })
                })?)
            } else {
                return Err(ConfiguredSpeechOptionError::Unsupported {
                    option: ConfiguredSpeechOption::Pitch,
                    operation: "setting pitch",
                }
                .into());
            }
        } else {
            None
        };
        let requested_volume = self.pending_volume.or(self.desired_volume);
        let applied_volume = if let Some(volume) = requested_volume {
            if candidate.host.capabilities().settings.volume.can_write() {
                Some(candidate.host.set_volume(volume).map_err(|source| {
                    anyhow::Error::new(ConfiguredSpeechOptionError::Rejected {
                        option: ConfiguredSpeechOption::Volume,
                        value: volume.to_string(),
                        source,
                    })
                })?)
            } else {
                return Err(ConfiguredSpeechOptionError::Unsupported {
                    option: ConfiguredSpeechOption::Volume,
                    operation: "setting volume",
                }
                .into());
            }
        } else {
            None
        };
        let requested_voice = self
            .pending_voice
            .as_deref()
            .or(self.desired_voice.as_deref());
        if let Some(voice_id) = requested_voice {
            if candidate.host.capabilities().voices.select {
                candidate.host.set_voice(voice_id).map_err(|source| {
                    anyhow::Error::new(ConfiguredSpeechOptionError::Rejected {
                        option: ConfiguredSpeechOption::Voice,
                        value: voice_id.to_owned(),
                        source,
                    })
                })?;
            } else {
                return Err(ConfiguredSpeechOptionError::Unsupported {
                    option: ConfiguredSpeechOption::Voice,
                    operation: "selecting a voice",
                }
                .into());
            }
        }
        if self.pending_rate.take().is_some() {
            self.configured_rate = applied_rate;
            self.session_rate = None;
        }
        if self.pending_pitch.take().is_some() || self.desired_pitch.is_some() {
            self.desired_pitch = applied_pitch;
        }
        if self.pending_volume.take().is_some() || self.desired_volume.is_some() {
            self.desired_volume = applied_volume;
        }
        if let Some(voice_id) = self.pending_voice.take() {
            self.desired_voice = Some(voice_id);
        }
        Ok((candidate, applied_rate))
    }

    fn install_active(&mut self, process: (ManagedProcess, Option<f32>)) -> Option<ManagedProcess> {
        let (process, rate) = process;
        self.effective_rate = rate;
        self.active.replace(process)
    }

    fn set_option_state(&mut self, state: OptionState) {
        self.option_state = Arc::new(state);
        self.option_state_revision = self.option_state_revision.wrapping_add(1);
    }

    fn update_option_state(&mut self, update: impl FnOnce(&mut OptionState)) {
        update(Arc::make_mut(&mut self.option_state));
        self.option_state_revision = self.option_state_revision.wrapping_add(1);
    }

    fn clear_active(&mut self) -> Option<ManagedProcess> {
        self.set_option_state(OptionState::default());
        self.voice_discovery = None;
        let old = self.active.take();
        self.publish_reader_state();
        old
    }

    fn reader_support(&self) -> ReaderSupport {
        let Some(process) = self.active.as_ref() else {
            return ReaderSupport::default();
        };
        let capabilities = process.host.capabilities();
        let terminal = &capabilities.lifecycle.terminal;
        ReaderSupport {
            generation: process._ownership.generation,
            reliable_terminal_events: terminal.delivery.is_reliable()
                && terminal
                    .distinguishes
                    .iter()
                    .any(|reason| reason == "completed")
                && terminal
                    .distinguishes
                    .iter()
                    .any(|reason| reason == "cancelled"),
            utf8_word_progress: capabilities.progress.supports_utf8_word_offsets(),
            confirmed_stop: capabilities.controls.stop == super::protocol::StopSupport::Confirmed,
        }
    }

    fn publish_reader_state(&mut self) {
        let support = self.reader_support();
        let events = self.manager.take_reader_events();
        self.handle.publish_reader_state(support, events);
    }

    fn refresh_option_state(&mut self) {
        let Some(process) = self.active.as_mut() else {
            self.set_option_state(OptionState::default());
            return;
        };
        let legacy = process.host.has_legacy_queue();
        let capabilities = process.host.capabilities().clone();
        let rate_supported = legacy || capabilities.settings.rate.can_write();
        let pitch_supported = capabilities.settings.pitch.can_write();
        let volume_supported = capabilities.settings.volume.can_write();
        let mut state = OptionState {
            sound_cues: process.host.supports_sound_cues(),
            rate: self.effective_rate,
            rate_status: if rate_supported {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            pitch: self.desired_pitch,
            pitch_status: if pitch_supported {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            volume: self.desired_volume,
            volume_status: if volume_supported {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            voice_status: if capabilities.voices.current {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            voice_selection_status: if capabilities.voices.select {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            ..OptionState::default()
        };
        if !legacy && capabilities.settings.rate == SettingSupport::ReadWrite {
            match process.host.get_rate() {
                Ok(rate) => {
                    self.effective_rate = Some(rate);
                    state.rate = Some(rate);
                }
                Err(error) => warn_option_failure("reading rate", &error),
            }
        }
        if capabilities.settings.pitch == SettingSupport::ReadWrite {
            match process.host.get_pitch() {
                Ok(pitch) => state.pitch = Some(pitch),
                Err(error) => warn_option_failure("reading pitch", &error),
            }
        }
        if capabilities.settings.volume == SettingSupport::ReadWrite {
            match process.host.get_volume() {
                Ok(volume) => state.volume = Some(volume),
                Err(error) => warn_option_failure("reading volume", &error),
            }
        }
        state.voice_list_pending = capabilities.voices.list;
        let now = self.now();
        self.voice_discovery =
            (capabilities.voices.list || capabilities.voices.current).then(|| VoiceDiscovery {
                after: now + VOICE_DISCOVERY_QUIET,
                current: capabilities.voices.current,
            });
        self.set_option_state(state);
        self.publish_reader_state();
    }

    /// Return to queued speech and controls between the two metadata RPCs.
    fn discover_next_voice_option(&mut self) -> DriverResult<()> {
        let now = self.now();
        let Some(discovery) = &mut self.voice_discovery else {
            return Ok(());
        };
        if now < discovery.after {
            return Ok(());
        }
        let list = self.option_state.voice_list_pending;
        if !list || !discovery.current {
            self.voice_discovery = None;
        }
        if list {
            self.update_option_state(|state| state.voice_list_pending = false);
            let voices = self.call_host("list voices", |host| host.list_voices())?;
            self.update_option_state(|state| state.voices = Some(Arc::from(voices)));
        } else {
            let voice = self
                .call_host("read current voice", |host| host.current_voice())?
                .voice;
            self.update_option_state(|state| state.voice = voice);
        }
        Ok(())
    }

    fn startup(&mut self) -> DriverResult<()> {
        if self.started {
            return self.ensure_available();
        }
        if let Some(error) = &self.startup_error {
            return Err(anyhow!(error.clone()));
        }

        let spec = self.spec.clone();
        let first_error = match self.spawn_ready(&spec) {
            Ok(process) => {
                let _ = self.install_active(process);
                self.started = true;
                self.refresh_option_state();
                return self.flush_pending_speech_if_playing();
            }
            Err(error) => error,
        };
        if let Some(option_error) = first_error.downcast_ref::<ConfiguredSpeechOptionError>() {
            match option_error.option() {
                ConfiguredSpeechOption::Rate => self.pending_rate = None,
                ConfiguredSpeechOption::Pitch => self.pending_pitch = None,
                ConfiguredSpeechOption::Volume => self.pending_volume = None,
                ConfiguredSpeechOption::Voice => self.pending_voice = None,
            }
            let message = format!("speech option configuration failed: {first_error:#}");
            self.startup_error = Some(message.clone());
            return Err(anyhow!(message));
        }
        let second_error = match self.spawn_ready(&spec) {
            Ok(process) => {
                let _ = self.install_active(process);
                self.started = true;
                self.refresh_option_state();
                return self.flush_pending_speech_if_playing();
            }
            Err(error) => error,
        };
        let message = format!(
            "speech server startup failed twice; first attempt: {first_error:#}; retry: {second_error:#}"
        );
        self.startup_error = Some(message.clone());
        Err(anyhow!(message))
    }

    fn flush_pending_speech(&mut self) -> DriverResult<()> {
        while let Some(pending) = self.pending_speech.pop_front() {
            self.pending_speech_bytes = self
                .pending_speech_bytes
                .saturating_sub(pending.queue_bytes());
            if let Err(error) = self.call_managed("speak", move |manager, host| {
                manager.submit_with_cues(
                    host,
                    pending.id,
                    pending.text,
                    pending.interrupt,
                    pending.boundary,
                    pending.cues,
                )
            }) {
                if self.fatal_error.is_some() {
                    self.pending_speech.clear();
                    self.pending_speech_bytes = 0;
                    return Err(error);
                }
                crate::diagnostics::event(
                    "speech-supervisor",
                    "buffered-speech-error",
                    &format!("{error:#}"),
                );
            }
        }
        Ok(())
    }

    fn flush_pending_speech_if_playing(&mut self) -> DriverResult<()> {
        if !self.started || self.pending_speech_paused {
            Ok(())
        } else {
            self.flush_pending_speech()
        }
    }

    fn buffer_speech(
        &mut self,
        id: UtteranceId,
        text: &str,
        interrupt: bool,
        boundary: UtteranceBoundary,
        mut cues: SpeechCues,
    ) {
        if interrupt {
            self.pending_speech.clear();
            self.pending_speech_bytes = 0;
            self.pending_speech_paused = false;
        }
        let text = cues.bound_text(text, MAX_PENDING_SPEECH_ITEM_BYTES);
        let pending = PendingSpeech {
            id,
            text,
            interrupt,
            boundary,
            cues,
        };
        let pending_bytes = pending.queue_bytes();
        while self.pending_speech_bytes.saturating_add(pending_bytes) > MAX_PENDING_SPEECH_BYTES {
            let Some(stale) = self.pending_speech.pop_front() else {
                break;
            };
            self.pending_speech_bytes = self
                .pending_speech_bytes
                .saturating_sub(stale.queue_bytes());
        }
        self.pending_speech_bytes = self.pending_speech_bytes.saturating_add(pending_bytes);
        self.pending_speech.push_back(pending);
    }

    fn ensure_available(&self) -> DriverResult<()> {
        if let Some(error) = &self.fatal_error {
            return Err(anyhow!(error.clone()));
        }
        if self.active.is_none() {
            return Err(anyhow!("speech server is not active"));
        }
        Ok(())
    }

    fn call_host<T>(
        &mut self,
        operation: &'static str,
        call: impl FnOnce(&mut dyn Host) -> DriverResult<T>,
    ) -> DriverResult<T> {
        self.ensure_available()?;
        let result = {
            let process = self.active.as_mut().expect("active checked above");
            call(process.host.as_mut())
        };
        let Err(error) = result else {
            return result;
        };
        if !is_transport_failure(&error) {
            return Err(error);
        }

        // The request may have reached the failed process, so recovery never
        // calls `call` again. Only a fresh generation and desired rate are
        // established for later requests.
        let failure = format!("speech {operation} transport failure: {error:#}");
        self.recover_after_transport_failure(failure)?;
        Err(error)
    }

    fn apply_rate(&mut self, rate: f32) -> DriverResult<Option<f32>> {
        self.ensure_available()?;
        if self.active.as_ref().is_some_and(|process| {
            !process.host.has_legacy_queue()
                && !process.host.capabilities().settings.rate.can_write()
        }) {
            return Ok(None);
        }
        let mut actual = rate;
        self.call_host("set_rate", |host| {
            actual = host.set_rate(rate)?;
            Ok(())
        })?;
        self.effective_rate = Some(actual);
        self.update_option_state(|state| state.rate = Some(actual));
        Ok(Some(actual))
    }

    fn call_managed(
        &mut self,
        operation: &'static str,
        call: impl FnOnce(&mut SpeechManager, &mut dyn Host) -> DriverResult<()>,
    ) -> DriverResult<()> {
        self.ensure_available()?;
        let result = {
            let manager = &mut self.manager;
            let process = self.active.as_mut().expect("active checked above");
            call(manager, process.host.as_mut())
        };
        self.publish_reader_state();
        let Err(error) = result else {
            return Ok(());
        };
        if !is_transport_failure(&error) {
            return Err(error);
        }
        let failure = format!("speech {operation} transport failure: {error:#}");
        self.recover_after_transport_failure(failure)?;
        Err(error)
    }

    fn discard_rate_feedback(&mut self) {
        if let Some(id) = self.rate_feedback.take() {
            self.manager.discard_waiting_utterance(&id);
        }
    }

    fn recover_after_transport_failure(&mut self, failure: String) -> DriverResult<()> {
        let now = self.now();
        let may_restart = restart_allowed(self.last_crash, now);
        self.discard_rate_feedback();
        self.manager.host_lost();
        let failed = self.clear_active();
        drop(failed);

        if !may_restart {
            let message =
                format!("{failure}; a second speech transport failure occurred within 30 seconds");
            self.enter_fatal(message.clone());
            return Err(anyhow!(message));
        }
        self.last_crash = Some(now);

        let spec = self.spec.clone();
        match self.spawn_ready(&spec) {
            Ok((mut process, rate)) => {
                if let Err(error) = self.manager.host_ready(process.host.as_mut()) {
                    let message = format!(
                        "{failure}; resume pending speech on restarted server failed: {error:#}"
                    );
                    self.enter_fatal(message.clone());
                    return Err(anyhow!(message));
                }
                let _ = self.install_active((process, rate));
                self.refresh_option_state();
                Ok(())
            }
            Err(error) => {
                let message = format!("{failure}; restarting the speech server failed: {error:#}");
                self.enter_fatal(message.clone());
                Err(anyhow!(message))
            }
        }
    }

    fn enter_fatal(&mut self, message: String) {
        if self.fatal_error.is_some() {
            return;
        }
        self.fatal_error = Some(message.clone());
        self.handle.push_event(SupervisorEvent::Fatal(message));
    }

    fn reconfigure(&mut self, spec: SpeechServerSpec) -> DriverResult<()> {
        if !self.started {
            self.startup_error = None;
            self.spec = spec;
            return Ok(());
        }
        self.ensure_available()?;

        match self.spawn_ready(&spec) {
            Ok((mut candidate, rate)) => {
                // Prepare the candidate from a clone so failure leaves both
                // the old process and its evidence-backed manager state
                // untouched. Active speech is never replayed; only work that
                // had not yet reached the old host may cross generations.
                let mut candidate_manager = self.manager.clone();
                if let Some(id) = &self.rate_feedback {
                    candidate_manager.discard_waiting_utterance(id);
                }
                candidate_manager.host_lost();
                if let Err(error) = candidate_manager.host_ready(candidate.host.as_mut()) {
                    let message = format!(
                        "replace speech server: resume pending speech on candidate: {error:#}"
                    );
                    self.handle
                        .push_event(SupervisorEvent::ReconfigureFailed(message.clone()));
                    return Err(anyhow!(message));
                }
                let old = self.install_active((candidate, rate));
                self.manager = candidate_manager;
                self.rate_feedback = None;
                self.spec = spec.clone();
                self.refresh_option_state();
                // An intentional replacement is not itself a crash. Preserve
                // any real crash timestamp so changing servers cannot bypass
                // the rolling 30-second failure policy.
                drop(old);
                self.handle.push_event(SupervisorEvent::Reconfigured(spec));
                Ok(())
            }
            Err(error) => {
                let message = format!("replace speech server: {error:#}");
                self.handle
                    .push_event(SupervisorEvent::ReconfigureFailed(message.clone()));
                Err(anyhow!(message))
            }
        }
    }
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new(SpeechServerSpec::default())
    }
}

impl Driver for Supervisor {
    fn speak(&mut self, text: &str, interrupt: bool) -> DriverResult<()> {
        let id = UtteranceId::new(format!("compat-{}", self.next_compatibility_id));
        self.next_compatibility_id = self.next_compatibility_id.wrapping_add(1);
        self.speak_utterance(&id, text, interrupt)
    }

    fn speak_utterance(
        &mut self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
    ) -> DriverResult<()> {
        self.speak_utterance_with_boundary(id, text, interrupt, UtteranceBoundary::Immediate)
    }

    fn speak_utterance_with_boundary(
        &mut self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
        boundary: UtteranceBoundary,
    ) -> DriverResult<()> {
        self.speak_utterance_with_cues(id, text, interrupt, boundary, SpeechCues::None)
    }

    fn speak_utterance_with_cues(
        &mut self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
        boundary: UtteranceBoundary,
        cues: SpeechCues,
    ) -> DriverResult<()> {
        anyhow::ensure!(cues.valid_for(text), "invalid speech cue offsets");
        if text.is_empty() && cues == SpeechCues::None {
            return Ok(());
        }
        if !self.started {
            if let Some(error) = &self.startup_error {
                return Err(anyhow!(error.clone()));
            }
            if self.pending_speech_paused {
                self.pending_speech.clear();
                self.pending_speech_bytes = 0;
                self.pending_speech_paused = false;
            }
            self.buffer_speech(id.clone(), text, interrupt, boundary, cues);
            return Ok(());
        }
        if self.pending_speech_paused {
            self.pending_speech.clear();
            self.pending_speech_bytes = 0;
            self.pending_speech_paused = false;
        }
        let now = self.now();
        if let Some(discovery) = &mut self.voice_discovery {
            discovery.after = now + VOICE_DISCOVERY_QUIET;
        }
        self.call_managed("speak", |manager, host| {
            manager.submit_with_cues(host, id.clone(), text.to_owned(), interrupt, boundary, cues)
        })
    }

    fn play_status_cue(&mut self) -> DriverResult<()> {
        self.call_host("play status cue", |host| {
            if host.supports_sound_cues() {
                host.play_status_cue()?;
            }
            Ok(())
        })
    }

    fn stop(&mut self) -> DriverResult<()> {
        self.pending_speech.clear();
        self.pending_speech_bytes = 0;
        self.pending_speech_paused = false;
        if !self.started {
            return Ok(());
        }
        self.call_managed("cancel", SpeechManager::cancel)
    }

    fn pause(&mut self) -> DriverResult<()> {
        if self.pending_speech_paused {
            return Ok(());
        }
        if !self.started {
            self.pending_speech_paused = !self.pending_speech.is_empty();
            return Ok(());
        }
        self.call_managed("pause", SpeechManager::pause)
    }

    fn resume(&mut self) -> DriverResult<()> {
        if self.pending_speech_paused {
            self.pending_speech_paused = false;
            return self.flush_pending_speech_if_playing();
        }
        if !self.started {
            return Ok(());
        }
        self.call_managed("resume", SpeechManager::resume)
    }

    fn toggle(&mut self) -> DriverResult<()> {
        if self.pending_speech_paused {
            return self.resume();
        }
        if !self.started {
            self.pending_speech_paused = !self.pending_speech.is_empty();
            return Ok(());
        }
        self.call_managed("toggle", SpeechManager::toggle)
    }

    fn supports_ordered_utterances(&self) -> bool {
        self.active.as_ref().is_some_and(|process| {
            process
                .host
                .capabilities()
                .lifecycle
                .terminal
                .delivery
                .is_reliable()
        })
    }

    fn poll(&mut self) -> DriverResult<()> {
        if !self.started || self.active.is_none() {
            return Ok(());
        }
        self.call_managed("event", SpeechManager::poll)?;
        self.discover_next_voice_option()
    }

    fn event_source(&self) -> Option<(u64, std::os::fd::BorrowedFd<'_>)> {
        if !self.started {
            return None;
        }
        self.active.as_ref().and_then(|process| {
            process
                .host
                .event_fd()
                .map(|fd| (process._ownership.generation, fd))
        })
    }

    fn has_pending_events(&self) -> bool {
        self.started
            && self.active.as_ref().is_some_and(|process| {
                process.host.has_pending_events()
                    || self.manager.has_runnable_work()
                    || self.manager.has_pending_reader_events()
            })
    }

    fn next_poll_deadline(&self) -> Option<Instant> {
        if !self.started || self.active.is_none() {
            return None;
        }
        let manager_deadline = self.manager.next_deadline();
        let discovery_deadline = self
            .voice_discovery
            .as_ref()
            .map(|discovery| match &self.clock {
                SupervisorClock::Real => discovery.after,
                #[cfg(test)]
                SupervisorClock::Custom(now) => {
                    let remaining = discovery.after.saturating_duration_since(now());
                    Instant::now() + remaining
                }
            });
        match (manager_deadline, discovery_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn get_rate(&self) -> f32 {
        self.effective_rate.unwrap_or(NORMAL_RATE)
    }

    fn set_rate(&mut self, rate: f32) -> DriverResult<()> {
        match self.set_rate_option(rate)? {
            SetOptionOutcome::Accepted => Ok(()),
            SetOptionOutcome::Unsupported => Err(anyhow!(
                "lector.o.speech.rate is unavailable: speech host does not support setting rate"
            )),
        }
    }

    fn set_rate_option(&mut self, rate: f32) -> DriverResult<SetOptionOutcome> {
        if !rate_is_normalized(rate) {
            return Err(anyhow!("speech rate must be between 0 and 100 inclusive"));
        }
        if !self.started {
            self.pending_rate = Some(rate);
            return Ok(SetOptionOutcome::Accepted);
        }
        self.discard_rate_feedback();
        let Some(actual) = self.apply_rate(rate)? else {
            return Ok(SetOptionOutcome::Unsupported);
        };
        self.configured_rate = Some(actual);
        self.session_rate = None;
        Ok(SetOptionOutcome::Accepted)
    }

    fn speak_rate_feedback(&mut self, id: &UtteranceId, text: &str) -> DriverResult<()> {
        self.ensure_available()?;
        self.speak_utterance(id, text, true)?;
        self.rate_feedback = Some(id.clone());
        Ok(())
    }

    fn set_session_rate(&mut self, rate: f32) -> DriverResult<Option<f32>> {
        if !rate_is_normalized(rate) {
            return Err(anyhow!("speech rate must be between 0 and 100 inclusive"));
        }
        let applied = self.apply_rate(rate)?;
        if applied.is_some() {
            self.session_rate = applied;
        }
        Ok(applied)
    }

    fn option_state(&self) -> OptionState {
        (*self.option_state).clone()
    }

    fn option_state_snapshot(&self) -> Arc<OptionState> {
        Arc::clone(&self.option_state)
    }

    fn option_state_revision(&self) -> Option<u64> {
        Some(self.option_state_revision)
    }

    fn set_pitch_option(&mut self, pitch: f32) -> DriverResult<SetOptionOutcome> {
        if !pitch.is_finite() {
            return Err(anyhow!("speech pitch must be finite"));
        }
        if !self.started {
            self.pending_pitch = Some(pitch);
            return Ok(SetOptionOutcome::Accepted);
        }
        if self
            .active
            .as_ref()
            .is_some_and(|process| !process.host.capabilities().settings.pitch.can_write())
        {
            return Ok(SetOptionOutcome::Unsupported);
        }
        let mut actual = pitch;
        self.call_host("set_pitch", |host| {
            actual = host.set_pitch(pitch)?;
            Ok(())
        })?;
        self.desired_pitch = Some(actual);
        self.update_option_state(|state| state.pitch = Some(actual));
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_volume_option(&mut self, volume: f32) -> DriverResult<SetOptionOutcome> {
        if !volume.is_finite() {
            return Err(anyhow!("speech volume must be finite"));
        }
        if !self.started {
            self.pending_volume = Some(volume);
            return Ok(SetOptionOutcome::Accepted);
        }
        if self
            .active
            .as_ref()
            .is_some_and(|process| !process.host.capabilities().settings.volume.can_write())
        {
            return Ok(SetOptionOutcome::Unsupported);
        }
        let mut actual = volume;
        self.call_host("set_volume", |host| {
            actual = host.set_volume(volume)?;
            Ok(())
        })?;
        self.desired_volume = Some(actual);
        self.update_option_state(|state| state.volume = Some(actual));
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_voice_option(&mut self, voice_id: &str) -> DriverResult<SetOptionOutcome> {
        if voice_id.is_empty() {
            return Err(anyhow!("speech voice ID must not be empty"));
        }
        if !self.started {
            self.pending_voice = Some(voice_id.to_owned());
            return Ok(SetOptionOutcome::Accepted);
        }
        if self
            .active
            .as_ref()
            .is_some_and(|process| !process.host.capabilities().voices.select)
        {
            return Ok(SetOptionOutcome::Unsupported);
        }
        if let Some(voices) = self.option_state.voices.as_ref()
            && !voices.iter().any(|voice| voice.id == voice_id)
        {
            return Err(anyhow!("speech voice ID is not available: {voice_id}"));
        }
        let mut selected: Option<VoiceInfo> = None;
        self.call_host("set_voice", |host| {
            selected = host.set_voice(voice_id)?.voice;
            Ok(())
        })?;
        self.desired_voice = Some(voice_id.to_owned());
        if self.option_state.voice_status == CapabilityStatus::Supported {
            self.update_option_state(|state| state.voice = selected);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn start(&mut self) -> DriverResult<()> {
        self.startup()
    }

    fn configure_server(&mut self, spec: SpeechServerSpec) -> DriverResult<()> {
        self.reconfigure(spec)
    }

    fn shutdown(&mut self) {
        self.handle.terminate();
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let active = self.clear_active();
        drop(active);
    }
}

fn is_transport_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<proc_driver::Error>()
            .is_some_and(proc_driver::Error::is_transport_failure)
    })
}

fn restart_allowed(last_crash: Option<Instant>, now: Instant) -> bool {
    last_crash.is_none_or(|last_crash| {
        now.checked_duration_since(last_crash)
            .is_some_and(|elapsed| elapsed >= CRASH_WINDOW)
    })
}

fn warn_option_failure(operation: &str, error: &anyhow::Error) {
    crate::diagnostics::event(
        "speech-options",
        "warning",
        &format!("speech host failed while {operation}: {error:#}"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Condvar,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Call {
        Speak(String, bool),
        Stop,
        GetRate,
        SetRate(u32),
        GetPitch,
        SetPitch(u32),
        GetVolume,
        SetVolume(u32),
        ListVoices,
        GetVoice,
        SetVoice(String),
        Terminate,
    }

    struct FakeState {
        calls: Vec<Call>,
        speak_results: VecDeque<DriverResult<()>>,
        stop_results: VecDeque<DriverResult<()>>,
        rate_results: VecDeque<DriverResult<f32>>,
        events: Vec<crate::speech::protocol::SpeechEventNotification>,
        rate: f32,
        pitch: f32,
        volume: f32,
        legacy: bool,
        capabilities: crate::speech::protocol::SpeechCapabilities,
        voices: Vec<VoiceInfo>,
        current_voice: Option<VoiceInfo>,
        list_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl Default for FakeState {
        fn default() -> Self {
            Self {
                calls: Vec::new(),
                speak_results: VecDeque::new(),
                stop_results: VecDeque::new(),
                rate_results: VecDeque::new(),
                events: Vec::new(),
                rate: NORMAL_RATE,
                pitch: 1.0,
                volume: 1.0,
                legacy: true,
                capabilities: Default::default(),
                voices: Vec::new(),
                current_voice: None,
                list_gate: None,
            }
        }
    }

    struct FakeDriver {
        state: Arc<Mutex<FakeState>>,
        capabilities: crate::speech::protocol::SpeechCapabilities,
    }

    impl Host for FakeDriver {
        fn capabilities(&self) -> &crate::speech::protocol::SpeechCapabilities {
            &self.capabilities
        }

        fn has_legacy_queue(&self) -> bool {
            self.state.lock().unwrap().legacy
        }

        fn speak(&mut self, _id: &UtteranceId, text: &str, interrupt: bool) -> DriverResult<()> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Speak(text.to_owned(), interrupt));
            state.speak_results.pop_front().unwrap_or(Ok(()))
        }

        fn stop(&mut self, _id: &UtteranceId) -> DriverResult<()> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::Stop);
            state.stop_results.pop_front().unwrap_or(Ok(()))
        }

        fn pause(
            &mut self,
            _id: &UtteranceId,
        ) -> DriverResult<crate::speech::protocol::PauseResult> {
            Ok(crate::speech::protocol::PauseResult {
                paused: false,
                position: None,
            })
        }

        fn resume(&mut self, _id: &UtteranceId) -> DriverResult<()> {
            Ok(())
        }

        fn get_rate(&mut self) -> DriverResult<f32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::GetRate);
            Ok(state.rate)
        }

        fn set_rate(&mut self, rate: f32) -> DriverResult<f32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::SetRate(rate.to_bits()));
            let actual = state.rate_results.pop_front().unwrap_or(Ok(rate))?;
            state.rate = actual;
            Ok(actual)
        }

        fn get_pitch(&mut self) -> DriverResult<f32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::GetPitch);
            Ok(state.pitch)
        }

        fn set_pitch(&mut self, pitch: f32) -> DriverResult<f32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::SetPitch(pitch.to_bits()));
            state.pitch = pitch;
            Ok(pitch)
        }

        fn get_volume(&mut self) -> DriverResult<f32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::GetVolume);
            Ok(state.volume)
        }

        fn set_volume(&mut self, volume: f32) -> DriverResult<f32> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::SetVolume(volume.to_bits()));
            state.volume = volume;
            Ok(volume)
        }

        fn list_voices(&mut self) -> DriverResult<Vec<VoiceInfo>> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::ListVoices);
            if let Some((entered, release)) = state.list_gate.take() {
                entered.send(()).unwrap();
                release
                    .recv_timeout(Duration::from_secs(3))
                    .expect("release voice lookup");
            }
            Ok(state.voices.clone())
        }

        fn current_voice(&mut self) -> DriverResult<crate::speech::protocol::CurrentVoiceResult> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::GetVoice);
            Ok(crate::speech::protocol::CurrentVoiceResult {
                voice: state.current_voice.clone(),
            })
        }

        fn set_voice(
            &mut self,
            voice_id: &str,
        ) -> DriverResult<crate::speech::protocol::CurrentVoiceResult> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(Call::SetVoice(voice_id.to_owned()));
            let voice = state
                .voices
                .iter()
                .find(|voice| voice.id == voice_id)
                .cloned()
                .ok_or_else(|| anyhow!("voice not found: {voice_id}"))?;
            state.current_voice = Some(voice.clone());
            Ok(crate::speech::protocol::CurrentVoiceResult { voice: Some(voice) })
        }

        fn take_events(
            &mut self,
        ) -> DriverResult<Vec<crate::speech::protocol::SpeechEventNotification>> {
            Ok(std::mem::take(&mut self.state.lock().unwrap().events))
        }
    }

    enum SpawnStep {
        Driver(Arc<Mutex<FakeState>>),
        Error(&'static str),
    }

    struct FakeFactory {
        steps: Arc<Mutex<VecDeque<SpawnStep>>>,
        specs: Arc<Mutex<Vec<SpeechServerSpec>>>,
        spawns: Arc<AtomicUsize>,
    }

    impl ProcessFactory for FakeFactory {
        fn spawn(
            &mut self,
            spec: &SpeechServerSpec,
            ownership: ChildOwnership,
        ) -> DriverResult<ManagedProcess> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            self.specs.lock().unwrap().push(spec.clone());
            let step = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted spawn step");
            match step {
                SpawnStep::Error(message) => Err(anyhow!(message)),
                SpawnStep::Driver(state) => {
                    let capabilities = state.lock().unwrap().capabilities.clone();
                    let terminated = Arc::clone(&state);
                    let terminator: Terminator = Arc::new(move || {
                        terminated.lock().unwrap().calls.push(Call::Terminate);
                    });
                    ownership.register(Arc::clone(&terminator));
                    Ok(ManagedProcess {
                        host: Box::new(FakeDriver {
                            state,
                            capabilities,
                        }),
                        terminator,
                        _ownership: ownership,
                    })
                }
            }
        }
    }

    struct BlockingCandidateFactory {
        spawn_count: usize,
        active: Arc<Mutex<FakeState>>,
        candidate_started: mpsc::SyncSender<()>,
        candidate_release: Arc<(Mutex<bool>, Condvar)>,
        candidate_terminations: Arc<AtomicUsize>,
    }

    impl ProcessFactory for BlockingCandidateFactory {
        fn spawn(
            &mut self,
            _spec: &SpeechServerSpec,
            ownership: ChildOwnership,
        ) -> DriverResult<ManagedProcess> {
            self.spawn_count += 1;
            if self.spawn_count == 1 {
                let terminated = Arc::clone(&self.active);
                let terminator: Terminator = Arc::new(move || {
                    terminated.lock().unwrap().calls.push(Call::Terminate);
                });
                ownership.register(Arc::clone(&terminator));
                return Ok(ManagedProcess {
                    host: Box::new(FakeDriver {
                        state: Arc::clone(&self.active),
                        capabilities: Default::default(),
                    }),
                    terminator,
                    _ownership: ownership,
                });
            }

            let release = Arc::clone(&self.candidate_release);
            let terminations = Arc::clone(&self.candidate_terminations);
            let terminator: Terminator = Arc::new(move || {
                terminations.fetch_add(1, Ordering::SeqCst);
                let (released, available) = &*release;
                *released.lock().unwrap() = true;
                available.notify_all();
            });
            ownership.register(terminator);
            self.candidate_started.send(()).unwrap();
            let (released, available) = &*self.candidate_release;
            let mut released = released.lock().unwrap();
            while !*released {
                released = available.wait(released).unwrap();
            }
            Err(anyhow!("candidate initialization was interrupted"))
        }
    }

    struct Harness {
        supervisor: Supervisor,
        steps: Arc<Mutex<VecDeque<SpawnStep>>>,
        specs: Arc<Mutex<Vec<SpeechServerSpec>>>,
        spawns: Arc<AtomicUsize>,
        now: Arc<Mutex<Instant>>,
    }

    impl Harness {
        fn new() -> Self {
            let steps = Arc::new(Mutex::new(VecDeque::new()));
            let specs = Arc::new(Mutex::new(Vec::new()));
            let spawns = Arc::new(AtomicUsize::new(0));
            let now = Arc::new(Mutex::new(Instant::now()));
            let clock = Arc::clone(&now);
            let supervisor = Supervisor::new_inner(
                SpeechServerSpec::Native,
                Box::new(FakeFactory {
                    steps: Arc::clone(&steps),
                    specs: Arc::clone(&specs),
                    spawns: Arc::clone(&spawns),
                }),
                Box::new(move || *clock.lock().unwrap()),
            );
            Self {
                supervisor,
                steps,
                specs,
                spawns,
                now,
            }
        }

        fn push_driver(&self, state: Arc<Mutex<FakeState>>) {
            self.steps
                .lock()
                .unwrap()
                .push_back(SpawnStep::Driver(state));
        }

        fn push_error(&self, message: &'static str) {
            self.steps
                .lock()
                .unwrap()
                .push_back(SpawnStep::Error(message));
        }

        fn advance(&self, duration: Duration) {
            let mut now = self.now.lock().unwrap();
            *now += duration;
        }
    }

    fn fake_state() -> Arc<Mutex<FakeState>> {
        Arc::new(Mutex::new(FakeState::default()))
    }

    fn transport_failure() -> anyhow::Error {
        proc_driver::Error::Closed.into()
    }

    #[test]
    fn process_command_preserves_program_and_exact_arguments() {
        let spec = SpeechServerSpec::Process {
            program: "/tmp/server with spaces".to_owned(),
            args: vec![
                "two words".to_owned(),
                "'quotes'".to_owned(),
                "$not-expanded".to_owned(),
            ],
        };
        assert_eq!(
            command_for_spec(&spec).unwrap(),
            ServerCommand {
                program: PathBuf::from("/tmp/server with spaces"),
                args: vec![
                    "two words".to_owned(),
                    "'quotes'".to_owned(),
                    "$not-expanded".to_owned(),
                ],
            }
        );
    }

    #[test]
    fn native_command_self_execs_with_parent_pid() {
        let command = command_for_spec(&SpeechServerSpec::Native).unwrap();
        assert_eq!(command.program, std::env::current_exe().unwrap());
        assert_eq!(
            command.args,
            ["tts", "--parent-pid", &std::process::id().to_string(),]
        );
    }

    #[test]
    fn startup_is_deferred_retries_once_and_restores_rate() {
        let mut harness = Harness::new();
        let active = fake_state();
        harness.push_error("first initialize failed");
        harness.push_driver(Arc::clone(&active));

        harness.supervisor.set_rate(75.0).unwrap();
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 0);
        harness.supervisor.start().unwrap();

        assert_eq!(harness.spawns.load(Ordering::SeqCst), 2);
        assert_eq!(
            active.lock().unwrap().calls,
            [Call::SetRate(75.0f32.to_bits())]
        );
    }

    #[test]
    fn interactive_rate_confirms_applied_value_and_keeps_it_after_rejection() {
        let actual_with_rounding_noise = 78.000_01_f32;
        let next_requested_rate = (actual_with_rounding_noise + 5.0).to_bits();
        let mut harness = Harness::new();
        let host = fake_state();
        {
            let mut state = host.lock().unwrap();
            state.legacy = false;
            state.capabilities.settings.rate = SettingSupport::ReadWrite;
            state.rate = 73.25;
            state.rate_results.extend([
                Ok(actual_with_rounding_noise),
                Err(anyhow!("rate rejected")),
                Ok(83.0),
            ]);
        }
        harness.push_driver(Arc::clone(&host));
        let supervisor = &mut harness.supervisor;
        supervisor.start().unwrap();

        supervisor
            .adjust_rate_and_announce(true, Some(UtteranceId::new("first")))
            .unwrap();
        assert!(
            supervisor
                .adjust_rate_and_announce(true, Some(UtteranceId::new("rejected")))
                .is_err()
        );
        assert_eq!(
            supervisor.option_state().rate,
            Some(actual_with_rounding_noise)
        );
        supervisor
            .adjust_rate_and_announce(true, Some(UtteranceId::new("next")))
            .unwrap();
        let calls = &host.lock().unwrap().calls;
        let rate_and_speech: Vec<_> = calls
            .iter()
            .filter(|call| matches!(call, Call::SetRate(_) | Call::Speak(..)))
            .cloned()
            .collect();
        assert_eq!(
            rate_and_speech,
            [
                Call::SetRate(78.25f32.to_bits()),
                Call::Speak("78 percent".to_owned(), false),
                Call::SetRate(next_requested_rate),
                Call::Speak("could not change speech rate".to_owned(), false),
                Call::SetRate(next_requested_rate),
                Call::Speak("83 percent".to_owned(), false),
            ]
        );
    }

    #[test]
    fn new_rate_discards_the_previous_confirmation_waiting_for_stop_evidence() {
        use crate::speech::protocol::{
            DeliveryGuarantee, SpeechEventNotification, SpeechEventPayload, StopSupport,
        };

        let mut harness = Harness::new();
        let host = fake_state();
        {
            let mut state = host.lock().unwrap();
            state.legacy = false;
            state.capabilities.settings.rate = SettingSupport::ReadWrite;
            state.capabilities.controls.stop = StopSupport::BestEffort;
            state.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
        }
        harness.push_driver(Arc::clone(&host));
        let supervisor = &mut harness.supervisor;
        supervisor.start().unwrap();
        let current = UtteranceId::new("current");
        supervisor
            .speak_utterance(&current, "current text", false)
            .unwrap();
        supervisor
            .adjust_rate_and_announce(true, Some(UtteranceId::new("older")))
            .unwrap();
        host.lock().unwrap().events.push(SpeechEventNotification {
            utterance_id: current,
            sequence: 1,
            event: SpeechEventPayload {
                kind: "ended".to_owned(),
                position: None,
                reason: Some("cancelled".to_owned()),
                message: None,
                extensions: Default::default(),
            },
        });
        supervisor
            .adjust_rate_and_announce(true, Some(UtteranceId::new("latest")))
            .unwrap();

        assert_eq!(
            host.lock().unwrap().calls,
            [
                Call::GetRate,
                Call::Speak("current text".to_owned(), false),
                Call::Stop,
                Call::SetRate(55.0f32.to_bits()),
                Call::SetRate(60.0f32.to_bits()),
                Call::Speak("60 percent".to_owned(), false),
            ]
        );
    }

    #[test]
    fn absolute_rate_discards_only_waiting_keyboard_feedback() {
        use crate::speech::protocol::{
            DeliveryGuarantee, SpeechEventNotification, SpeechEventPayload, StopSupport,
        };

        for unrelated in [None, Some("unrelated text")] {
            let mut harness = Harness::new();
            let host = fake_state();
            {
                let mut state = host.lock().unwrap();
                state.legacy = false;
                state.capabilities.settings.rate = SettingSupport::ReadWrite;
                state.capabilities.controls.stop = StopSupport::BestEffort;
                state.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
            }
            harness.push_driver(Arc::clone(&host));
            let supervisor = &mut harness.supervisor;
            supervisor.start().unwrap();
            let current = UtteranceId::new("current");
            supervisor
                .speak_utterance(&current, "current text", false)
                .unwrap();
            supervisor
                .adjust_rate_and_announce(true, Some(UtteranceId::new("rate-feedback")))
                .unwrap();
            if let Some(text) = unrelated {
                supervisor
                    .speak_utterance(&UtteranceId::new("ordinary"), text, true)
                    .unwrap();
            }
            supervisor.set_rate(65.0).unwrap();

            host.lock().unwrap().events.push(SpeechEventNotification {
                utterance_id: current,
                sequence: 1,
                event: SpeechEventPayload {
                    kind: "ended".to_owned(),
                    position: None,
                    reason: Some("cancelled".to_owned()),
                    message: None,
                    extensions: Default::default(),
                },
            });
            supervisor.poll().unwrap();

            let mut expected = vec![
                Call::GetRate,
                Call::Speak("current text".to_owned(), false),
                Call::Stop,
                Call::SetRate(55.0f32.to_bits()),
                Call::SetRate(65.0f32.to_bits()),
            ];
            if let Some(text) = unrelated {
                expected.push(Call::Speak(text.to_owned(), false));
            }
            assert_eq!(host.lock().unwrap().calls, expected);
        }
    }

    #[test]
    fn host_generation_change_retires_waiting_rate_feedback_only() {
        use crate::speech::protocol::{DeliveryGuarantee, StopSupport};

        for crash in [false, true] {
            for ordinary in [false, true] {
                let harness = Harness::new();
                let old = fake_state();
                {
                    let mut state = old.lock().unwrap();
                    state.legacy = false;
                    state.capabilities.settings.rate = SettingSupport::ReadWrite;
                    state.capabilities.controls.stop = StopSupport::BestEffort;
                    state.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
                }
                let replacement = fake_state();
                replacement.lock().unwrap().legacy = false;
                harness.push_driver(old);
                harness.push_driver(Arc::clone(&replacement));
                let mut supervisor = harness.supervisor;
                supervisor.start().unwrap();
                supervisor
                    .speak_utterance(&UtteranceId::new("current"), "current text", false)
                    .unwrap();
                supervisor
                    .adjust_rate_and_announce(true, Some(UtteranceId::new("rate-feedback")))
                    .unwrap();
                if ordinary {
                    supervisor
                        .speak_utterance(&UtteranceId::new("ordinary"), "ordinary text", true)
                        .unwrap();
                }

                if crash {
                    supervisor
                        .recover_after_transport_failure("fixture loss".into())
                        .unwrap();
                } else {
                    supervisor
                        .configure_server(SpeechServerSpec::Process {
                            program: "fixture".into(),
                            args: vec![],
                        })
                        .unwrap();
                }
                let expected = if ordinary {
                    vec![Call::Speak("ordinary text".into(), false)]
                } else {
                    Vec::new()
                };
                assert_eq!(replacement.lock().unwrap().calls, expected);
                assert_eq!(supervisor.rate_feedback, None);
            }
        }
    }

    #[test]
    fn keyboard_rate_does_not_require_rate_support_on_a_replacement_host() {
        let mut harness = Harness::new();
        let writable = fake_state();
        let unsupported = fake_state();
        unsupported.lock().unwrap().legacy = false;
        harness.push_driver(writable);
        harness.push_driver(Arc::clone(&unsupported));
        let supervisor = &mut harness.supervisor;
        supervisor.start().unwrap();
        assert_eq!(supervisor.set_session_rate(67.0).unwrap(), Some(67.0));

        let replacement = SpeechServerSpec::Process {
            program: "replacement".to_owned(),
            args: vec![],
        };
        supervisor.configure_server(replacement).unwrap();
        assert_eq!(supervisor.option_state().rate, None);
        assert_eq!(supervisor.set_session_rate(72.0).unwrap(), None);
        assert!(unsupported.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn configured_unsupported_rate_fails_startup_without_committing_the_value() {
        let mut harness = Harness::new();
        let active = fake_state();
        active.lock().unwrap().legacy = false;
        harness.push_driver(Arc::clone(&active));

        harness.supervisor.set_rate(75.0).unwrap();
        let error = harness.supervisor.start().unwrap_err();

        assert!(format!("{error:#}").contains("speech.rate is unavailable"));
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(active.lock().unwrap().calls, [Call::Terminate]);
        assert_eq!(harness.supervisor.effective_rate, None);
        assert_eq!(harness.supervisor.pending_rate, None);
    }

    #[test]
    fn negotiated_numeric_settings_preserve_independent_read_and_write_support() {
        let mut harness = Harness::new();
        let active = fake_state();
        {
            let mut state = active.lock().unwrap();
            state.legacy = false;
            state.capabilities.settings.rate = SettingSupport::ReadWrite;
            state.capabilities.settings.pitch = SettingSupport::WriteOnly;
            state.capabilities.settings.volume = SettingSupport::ReadWrite;
            state.rate = 60.0;
            state.volume = 0.9;
        }
        harness.push_driver(Arc::clone(&active));

        assert_eq!(
            harness.supervisor.set_pitch_option(0.75).unwrap(),
            SetOptionOutcome::Accepted
        );
        harness.supervisor.start().unwrap();

        let options = harness.supervisor.option_state();
        assert_eq!(options.rate_status, CapabilityStatus::Supported);
        assert_eq!(options.rate, Some(60.0));
        assert_eq!(options.pitch_status, CapabilityStatus::Supported);
        assert_eq!(options.pitch, Some(0.75));
        assert_eq!(options.volume_status, CapabilityStatus::Supported);
        assert_eq!(options.volume, Some(0.9));
        assert_eq!(
            active.lock().unwrap().calls,
            [
                Call::SetPitch(0.75f32.to_bits()),
                Call::GetRate,
                Call::GetVolume,
            ]
        );
    }

    #[test]
    fn negotiated_write_only_rate_is_unknown_until_lector_sets_it() {
        let mut harness = Harness::new();
        let active = fake_state();
        {
            let mut state = active.lock().unwrap();
            state.legacy = false;
            state.capabilities.settings.rate = SettingSupport::WriteOnly;
            state.rate = 60.0;
        }
        harness.push_driver(Arc::clone(&active));

        harness.supervisor.start().unwrap();

        let options = harness.supervisor.option_state();
        assert_eq!(options.rate_status, CapabilityStatus::Supported);
        assert_eq!(options.rate, None);
        assert!(active.lock().unwrap().calls.is_empty());

        harness.supervisor.set_rate(65.0).unwrap();
        assert_eq!(harness.supervisor.option_state().rate, Some(65.0));
        assert_eq!(
            active.lock().unwrap().calls,
            [Call::SetRate(65.0f32.to_bits())]
        );
    }

    #[test]
    fn negotiated_speech_options_do_not_invent_numeric_values_or_current_voice() {
        let mut harness = Harness::new();
        let active = fake_state();
        {
            let mut state = active.lock().unwrap();
            state.legacy = false;
            state.capabilities.voices.list = true;
            state.capabilities.voices.current = false;
            state.capabilities.voices.select = true;
            state.voices = vec![VoiceInfo {
                id: "voice-a".to_owned(),
                name: "Voice A".to_owned(),
                language: "en-US".to_owned(),
                gender: None,
                extensions: Default::default(),
            }];
        }
        harness.push_driver(Arc::clone(&active));

        assert_eq!(
            harness.supervisor.set_voice_option("voice-a").unwrap(),
            SetOptionOutcome::Accepted
        );
        harness.supervisor.start().unwrap();

        harness.supervisor.poll().unwrap();
        assert!(harness.supervisor.option_state().voice_list_pending);
        assert_eq!(
            active.lock().unwrap().calls,
            [Call::SetVoice("voice-a".to_owned())]
        );
        harness.advance(VOICE_DISCOVERY_QUIET);
        harness.supervisor.poll().unwrap();
        harness.supervisor.poll().unwrap();
        let options = harness.supervisor.option_state();
        assert_eq!(options.rate_status, CapabilityStatus::Unsupported);
        assert_eq!(options.rate, None);
        assert_eq!(options.pitch_status, CapabilityStatus::Unsupported);
        assert_eq!(options.pitch, None);
        assert_eq!(options.volume_status, CapabilityStatus::Unsupported);
        assert_eq!(options.volume, None);
        assert_eq!(options.voice_status, CapabilityStatus::Unsupported);
        assert_eq!(options.voice, None);
        assert_eq!(options.voice_selection_status, CapabilityStatus::Supported);
        assert_eq!(options.voices.as_ref().unwrap()[0].id, "voice-a");
        assert_eq!(
            harness.supervisor.set_pitch_option(1.0).unwrap(),
            SetOptionOutcome::Unsupported
        );
        assert_eq!(
            harness.supervisor.set_volume_option(1.0).unwrap(),
            SetOptionOutcome::Unsupported
        );
        assert_eq!(
            active.lock().unwrap().calls,
            [Call::SetVoice("voice-a".to_owned()), Call::ListVoices,]
        );
    }

    #[test]
    fn voice_queries_yield_between_reads_and_discard_work_for_a_replaced_host() {
        let mut harness = Harness::new();
        let first = fake_state();
        first.lock().unwrap().capabilities.voices.list = true;
        first.lock().unwrap().capabilities.voices.current = true;
        harness.push_driver(Arc::clone(&first));
        harness.supervisor.start().unwrap();
        harness.advance(VOICE_DISCOVERY_QUIET);
        harness.supervisor.poll().unwrap();
        assert_eq!(
            harness.supervisor.option_state().voices.as_deref(),
            Some(&[][..])
        );
        assert!(!first.lock().unwrap().calls.contains(&Call::GetVoice));

        let second = fake_state();
        second.lock().unwrap().capabilities.voices.current = true;
        harness.push_driver(Arc::clone(&second));
        harness
            .supervisor
            .configure_server(SpeechServerSpec::Native)
            .unwrap();
        assert!(harness.supervisor.option_state().voices.is_none());
        harness.advance(VOICE_DISCOVERY_QUIET);
        harness.supervisor.poll().unwrap();
        harness.supervisor.poll().unwrap();
        assert_eq!(
            second
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|call| **call == Call::GetVoice)
                .count(),
            1
        );
        assert!(!first.lock().unwrap().calls.contains(&Call::GetVoice));
    }

    #[test]
    fn stalled_voice_discovery_leaves_foreground_settings_and_speech_nonblocking() {
        let harness = Harness::new();
        let host = fake_state();
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        {
            let mut state = host.lock().unwrap();
            state.capabilities.voices.list = true;
            state.capabilities.voices.select = true;
            state.list_gate = Some((entered, gate));
        }
        harness.push_driver(host);
        let worker = crate::speech::worker::BoundedAsyncDriver::new(harness.supervisor).unwrap();
        let mut speech = crate::speech::Speech::new(Box::new(worker));
        speech.start().unwrap();
        *harness.now.lock().unwrap() += VOICE_DISCOVERY_QUIET;
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("worker entered voice lookup");
        assert!(speech.voices().is_none());
        assert!(speech.voice().is_none());
        assert!(
            speech
                .set_voice_option("sample")
                .unwrap_err()
                .to_string()
                .contains("loading")
        );
        let (candidate, _) = speech.configuration_candidate();
        assert!(candidate.voices().is_none());
        speech.speak("sample", true).unwrap();
        release.send(()).unwrap();
    }

    #[test]
    fn rejected_startup_voice_is_discarded_and_prior_valid_rate_survives_retry() {
        let mut harness = Harness::new();
        let rejected = fake_state();
        {
            let mut state = rejected.lock().unwrap();
            state.capabilities.voices.list = true;
            state.capabilities.voices.select = true;
            state.voices = vec![VoiceInfo {
                id: "voice-a".to_owned(),
                name: "Voice A".to_owned(),
                language: "en-US".to_owned(),
                gender: None,
                extensions: Default::default(),
            }];
        }
        harness.push_driver(Arc::clone(&rejected));
        harness.supervisor.set_rate(75.0).unwrap();
        harness
            .supervisor
            .set_voice_option("missing-voice")
            .unwrap();

        let error = harness.supervisor.start().unwrap_err();

        assert!(format!("{error:#}").contains("speech host rejected lector.o.speech.voice"));
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(harness.supervisor.pending_voice, None);
        assert_eq!(harness.supervisor.desired_voice, None);
        assert_eq!(harness.supervisor.pending_rate, Some(75.0));

        let accepted = fake_state();
        harness.push_driver(Arc::clone(&accepted));
        harness
            .supervisor
            .configure_server(SpeechServerSpec::Native)
            .unwrap();
        harness.supervisor.start().unwrap();

        assert_eq!(harness.supervisor.effective_rate, Some(75.0));
        assert_eq!(harness.supervisor.pending_rate, None);
        assert_eq!(
            accepted.lock().unwrap().calls,
            [Call::SetRate(75.0f32.to_bits())]
        );
    }

    #[test]
    fn startup_stops_after_two_failures() {
        let mut harness = Harness::new();
        harness.push_error("first");
        harness.push_error("second");
        let error = harness.supervisor.start().unwrap_err();
        assert!(format!("{error:#}").contains("startup failed twice"));
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 2);

        assert!(harness.supervisor.start().is_err());
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn prestart_speech_preserves_more_than_thirty_two_items_and_is_cleared_by_cancel() {
        let mut harness = Harness::new();
        for index in 0..64 {
            harness
                .supervisor
                .speak(&format!("message {index}"), false)
                .unwrap();
        }
        assert_eq!(harness.supervisor.pending_speech.len(), 64);
        harness.supervisor.stop().unwrap();
        assert!(harness.supervisor.pending_speech.is_empty());

        harness.supervisor.speak("kept", false).unwrap();
        let active = fake_state();
        harness.push_driver(Arc::clone(&active));
        harness.supervisor.start().unwrap();
        assert_eq!(
            active.lock().unwrap().calls,
            [
                Call::SetRate(NORMAL_RATE.to_bits()),
                Call::Speak("kept".to_owned(), false),
            ]
        );
    }

    #[test]
    fn prestart_pause_holds_buffered_speech_until_resume() {
        let mut harness = Harness::new();
        harness.supervisor.speak("held", false).unwrap();
        harness.supervisor.pause().unwrap();
        let active = fake_state();
        harness.push_driver(Arc::clone(&active));

        harness.supervisor.start().unwrap();
        assert_eq!(
            active.lock().unwrap().calls,
            [Call::SetRate(NORMAL_RATE.to_bits())]
        );

        harness.supervisor.resume().unwrap();
        assert_eq!(
            active.lock().unwrap().calls,
            [
                Call::SetRate(NORMAL_RATE.to_bits()),
                Call::Speak("held".to_owned(), false),
            ]
        );
    }

    #[test]
    fn noninterrupting_prestart_speech_replaces_a_suspended_buffer() {
        let mut harness = Harness::new();
        harness.supervisor.speak("discarded", false).unwrap();
        harness.supervisor.pause().unwrap();
        harness.supervisor.speak("replacement", false).unwrap();
        let active = fake_state();
        harness.push_driver(Arc::clone(&active));

        harness.supervisor.start().unwrap();

        assert_eq!(
            active.lock().unwrap().calls,
            [
                Call::SetRate(NORMAL_RATE.to_bits()),
                Call::Speak("replacement".to_owned(), false),
            ]
        );
    }

    #[test]
    fn linked_blank_reaches_an_unordered_host_in_one_utterance() {
        let harness = Harness::new();
        let host = fake_state();
        host.lock().unwrap().legacy = false;
        harness.push_driver(host.clone());
        let mut speech = crate::speech::Speech::new(Box::new(harness.supervisor));
        speech.start().unwrap();
        let mut reader = crate::screen_reader::ScreenReader::new(speech);
        reader
            .speak_linked_review_cue(crate::speech::protocol::SoundCue::Blank, true)
            .unwrap();
        assert!(
            host.lock()
                .unwrap()
                .calls
                .contains(&Call::Speak("link blank".into(), false))
        );
    }

    #[test]
    fn tone_availability_follows_the_active_host() {
        let harness = Harness::new();
        let host = fake_state();
        {
            let mut state = host.lock().unwrap();
            state.legacy = false;
            state.capabilities.sound_cues = true;
        }
        harness.push_driver(host.clone());
        harness.push_driver(fake_state());
        harness.push_driver(host);
        let mut speech = crate::speech::Speech::new(Box::new(harness.supervisor));
        speech.set_tones(true);
        assert!(!speech.tones());
        speech.start().unwrap();
        assert!(speech.tones());
        speech
            .configure_server(SpeechServerSpec::Process {
                program: "fixture".into(),
                args: vec![],
            })
            .unwrap();
        assert!(!speech.tones());
        speech.configure_server(SpeechServerSpec::Native).unwrap();
        assert!(speech.tones());
    }

    #[test]
    fn legacy_queue_is_not_paragraph_ordering_evidence() {
        let mut harness = Harness::new();
        let active = fake_state();
        harness.push_driver(active);

        harness.supervisor.start().unwrap();

        assert!(!harness.supervisor.supports_ordered_utterances());
    }

    #[test]
    fn runtime_failure_restarts_without_replaying_uncertain_request() {
        let mut harness = Harness::new();
        let failed = fake_state();
        failed
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(transport_failure()));
        let restarted = fake_state();
        harness.push_driver(Arc::clone(&failed));
        harness.push_driver(Arc::clone(&restarted));
        harness.supervisor.set_rate(70.0).unwrap();
        harness.supervisor.start().unwrap();

        assert!(harness.supervisor.speak("uncertain", false).is_err());
        harness.supervisor.speak("later", true).unwrap();
        assert_eq!(
            failed.lock().unwrap().calls,
            [
                Call::SetRate(70.0f32.to_bits()),
                Call::Speak("uncertain".to_owned(), false),
                Call::Terminate,
            ]
        );
        assert_eq!(
            restarted.lock().unwrap().calls,
            [
                Call::SetRate(70.0f32.to_bits()),
                Call::Speak("later".to_owned(), false),
            ]
        );
        assert!(harness.supervisor.handle().take_events().is_empty());
    }

    #[test]
    fn rpc_operation_error_does_not_restart_or_emit_fatal() {
        let mut harness = Harness::new();
        let active = fake_state();
        active
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(proc_driver::Error::Rpc {
                code: -32603,
                message: "backend rejected speech".to_owned(),
                data: String::new(),
            }
            .into()));
        harness.push_driver(Arc::clone(&active));
        harness.supervisor.start().unwrap();

        assert!(harness.supervisor.speak("rejected", false).is_err());
        harness.supervisor.speak("still active", false).unwrap();
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 1);
        assert!(!active.lock().unwrap().calls.contains(&Call::Terminate));
        assert!(harness.supervisor.handle().take_events().is_empty());
    }

    #[test]
    fn second_crash_before_window_is_fatal_without_restart() {
        let mut harness = Harness::new();
        let first = fake_state();
        first
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(transport_failure()));
        let second = fake_state();
        second
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(transport_failure()));
        harness.push_driver(first);
        harness.push_driver(second);
        harness.supervisor.start().unwrap();
        assert!(harness.supervisor.speak("one", false).is_err());
        harness.advance(CRASH_WINDOW - Duration::from_nanos(1));
        assert!(harness.supervisor.speak("two", false).is_err());

        assert_eq!(harness.spawns.load(Ordering::SeqCst), 2);
        assert!(matches!(
            harness.supervisor.handle().take_events().as_slice(),
            [SupervisorEvent::Fatal(message)] if message.contains("within 30 seconds")
        ));
    }

    #[test]
    fn crash_window_allows_exact_boundary_and_later() {
        let base = Instant::now();
        assert!(!restart_allowed(
            Some(base),
            base + CRASH_WINDOW - Duration::from_nanos(1)
        ));
        assert!(restart_allowed(Some(base), base + CRASH_WINDOW));
        assert!(restart_allowed(
            Some(base),
            base + CRASH_WINDOW + Duration::from_nanos(1)
        ));
    }

    #[test]
    fn failed_restart_is_fatal() {
        let mut harness = Harness::new();
        let failed = fake_state();
        failed
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(transport_failure()));
        harness.push_driver(failed);
        harness.push_error("restart initialize failed");
        harness.supervisor.start().unwrap();
        assert!(harness.supervisor.speak("crash", false).is_err());
        assert!(matches!(
            harness.supervisor.handle().take_events().as_slice(),
            [SupervisorEvent::Fatal(message)] if message.contains("restarting")
        ));
    }

    #[test]
    fn reconfiguration_is_transactional_and_preserves_the_crash_window() {
        let mut harness = Harness::new();
        let old = fake_state();
        harness.push_driver(Arc::clone(&old));
        harness.supervisor.start().unwrap();

        harness.push_error("candidate failed");
        let rejected = SpeechServerSpec::Process {
            program: "rejected".to_owned(),
            args: vec![],
        };
        assert!(
            harness
                .supervisor
                .configure_server(rejected.clone())
                .is_err()
        );
        harness.supervisor.speak("still old", false).unwrap();
        assert_eq!(harness.supervisor.server_spec(), &SpeechServerSpec::Native);

        let recorded_crash = *harness.now.lock().unwrap();
        harness.supervisor.last_crash = Some(recorded_crash);
        let replacement = fake_state();
        harness.push_driver(replacement);
        let accepted = SpeechServerSpec::Process {
            program: "accepted".to_owned(),
            args: vec!["exact argument".to_owned()],
        };
        harness
            .supervisor
            .configure_server(accepted.clone())
            .unwrap();
        assert_eq!(harness.supervisor.server_spec(), &accepted);
        assert_eq!(harness.supervisor.last_crash, Some(recorded_crash));
        assert!(old.lock().unwrap().calls.contains(&Call::Terminate));
        assert_eq!(
            harness.supervisor.handle().take_events(),
            [
                SupervisorEvent::ReconfigureFailed(
                    "replace speech server: candidate failed".to_owned()
                ),
                SupervisorEvent::Reconfigured(accepted),
            ]
        );
    }

    #[test]
    fn intentional_reconfiguration_cannot_bypass_a_recent_crash() {
        let mut harness = Harness::new();
        let first = fake_state();
        first
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(transport_failure()));
        let recovered = fake_state();
        let replacement = fake_state();
        replacement
            .lock()
            .unwrap()
            .speak_results
            .push_back(Err(transport_failure()));
        harness.push_driver(first);
        harness.push_driver(recovered);
        harness.push_driver(replacement);
        harness.supervisor.start().unwrap();

        harness.supervisor.speak("first crash", false).unwrap_err();
        harness
            .supervisor
            .configure_server(SpeechServerSpec::Process {
                program: "intentional replacement".to_owned(),
                args: vec![],
            })
            .unwrap();
        harness.supervisor.speak("second crash", false).unwrap_err();

        assert_eq!(harness.spawns.load(Ordering::SeqCst), 3);
        assert!(matches!(
            harness.supervisor.handle().take_events().as_slice(),
            [SupervisorEvent::Reconfigured(_), SupervisorEvent::Fatal(message)]
                if message.contains("within 30 seconds")
        ));
    }

    #[test]
    fn queued_events_survive_notifier_attachment_and_handle_terminates() {
        let mut harness = Harness::new();
        let active = fake_state();
        harness.push_driver(Arc::clone(&active));
        harness.supervisor.start().unwrap();
        harness.push_error("candidate failed");
        let _ = harness
            .supervisor
            .configure_server(SpeechServerSpec::Native);

        let notifications = Arc::new(AtomicUsize::new(0));
        let notified = Arc::clone(&notifications);
        let handle = harness.supervisor.handle();
        handle.set_notifier(Arc::new(move || {
            notified.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert_eq!(handle.take_events().len(), 1);

        handle.terminate();
        assert!(active.lock().unwrap().calls.contains(&Call::Terminate));
    }

    #[test]
    fn shutdown_immediately_terminates_children_registered_after_the_race() {
        let handle = SupervisorHandle::new();
        handle.terminate();
        let terminations = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&terminations);

        handle.register_child(
            7,
            Arc::new(move || {
                observed.fetch_add(1, Ordering::SeqCst);
            }),
        );

        assert_eq!(terminations.load(Ordering::SeqCst), 1);
        assert!(handle.lock().owned_terminators.is_empty());
    }

    #[test]
    fn terminate_interrupts_active_and_initializing_candidate() {
        let active = fake_state();
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let candidate_release = Arc::new((Mutex::new(false), Condvar::new()));
        let candidate_terminations = Arc::new(AtomicUsize::new(0));
        let mut supervisor = Supervisor::new_inner(
            SpeechServerSpec::Native,
            Box::new(BlockingCandidateFactory {
                spawn_count: 0,
                active: Arc::clone(&active),
                candidate_started: started_tx,
                candidate_release,
                candidate_terminations: Arc::clone(&candidate_terminations),
            }),
            Box::new(Instant::now),
        );
        supervisor.start().unwrap();
        let handle = supervisor.handle();
        let worker = thread::spawn(move || {
            let result = supervisor.configure_server(SpeechServerSpec::Process {
                program: "candidate".to_owned(),
                args: vec![],
            });
            (supervisor, result)
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("candidate registered before blocking");

        handle.terminate();
        let (supervisor, result) = worker.join().unwrap();
        assert!(result.is_err());
        assert_eq!(candidate_terminations.load(Ordering::SeqCst), 1);
        assert_eq!(
            active
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|call| **call == Call::Terminate)
                .count(),
            1
        );
        drop(supervisor);
    }

    #[test]
    fn configuration_before_start_only_changes_selection() {
        let mut harness = Harness::new();
        let spec = SpeechServerSpec::Process {
            program: "server".to_owned(),
            args: vec!["one".to_owned(), "two words".to_owned()],
        };
        harness.supervisor.configure_server(spec.clone()).unwrap();
        assert_eq!(harness.spawns.load(Ordering::SeqCst), 0);
        let active = fake_state();
        harness.push_driver(active);
        harness.supervisor.start().unwrap();
        assert_eq!(harness.specs.lock().unwrap().as_slice(), [spec]);
        assert!(harness.supervisor.handle().take_events().is_empty());
    }

    #[test]
    fn idle_polls_do_not_advance_option_state_revision_or_clone_voice_lists() {
        let mut harness = Harness::new();
        let active = fake_state();
        let voice_a = VoiceInfo {
            id: "voice-a".to_owned(),
            name: "Voice A".to_owned(),
            language: "en-US".to_owned(),
            gender: None,
            extensions: BTreeMap::new(),
        };
        let voice_b = VoiceInfo {
            id: "voice-b".to_owned(),
            name: "Voice B".to_owned(),
            language: "en-GB".to_owned(),
            gender: None,
            extensions: BTreeMap::new(),
        };
        {
            let mut state = active.lock().unwrap();
            state.legacy = false;
            state.capabilities.settings.rate = SettingSupport::ReadWrite;
            state.capabilities.settings.pitch = SettingSupport::ReadWrite;
            state.capabilities.settings.volume = SettingSupport::ReadWrite;
            state.capabilities.voices.list = true;
            state.capabilities.voices.current = true;
            state.capabilities.voices.select = true;
            state.rate = 55.0;
            state.pitch = 1.0;
            state.volume = 0.8;
            state.voices = vec![voice_a.clone(), voice_b];
            state.current_voice = Some(voice_a);
        }
        harness.push_driver(active);

        let rev0 = harness.supervisor.option_state_revision();
        let snap0 = harness.supervisor.option_state_snapshot();
        assert_eq!(rev0, Some(0));

        harness.supervisor.start().unwrap();
        let rev1 = harness.supervisor.option_state_revision();
        let snap1 = harness.supervisor.option_state_snapshot();
        assert!(rev1 > rev0);
        assert!(!Arc::ptr_eq(&snap0, &snap1));
        assert!(snap1.voice_list_pending);

        for _ in 0..10 {
            harness.supervisor.poll().unwrap();
            assert_eq!(harness.supervisor.option_state_revision(), rev1);
            assert!(Arc::ptr_eq(
                &harness.supervisor.option_state_snapshot(),
                &snap1
            ));
        }

        harness.advance(VOICE_DISCOVERY_QUIET);
        harness.supervisor.poll().unwrap();
        let rev2 = harness.supervisor.option_state_revision();
        let snap2 = harness.supervisor.option_state_snapshot();
        assert!(rev2 > rev1);
        let voices_arc = snap2.voices.as_ref().expect("voice list discovered");
        assert_eq!(voices_arc.len(), 2);

        harness.supervisor.poll().unwrap();
        let rev3 = harness.supervisor.option_state_revision();
        let snap3 = harness.supervisor.option_state_snapshot();
        assert!(rev3 > rev2);
        assert_eq!(
            snap3.voice.as_ref().map(|voice| voice.id.as_str()),
            Some("voice-a")
        );
        assert!(Arc::ptr_eq(
            voices_arc,
            snap3.voices.as_ref().expect("voice list retained")
        ));

        for _ in 0..10 {
            harness.supervisor.poll().unwrap();
            assert_eq!(harness.supervisor.option_state_revision(), rev3);
            assert!(Arc::ptr_eq(
                &harness.supervisor.option_state_snapshot(),
                &snap3
            ));
        }

        harness.supervisor.set_rate(72.0).unwrap();
        let rev4 = harness.supervisor.option_state_revision();
        let snap4 = harness.supervisor.option_state_snapshot();
        assert!(rev4 > rev3);
        assert_eq!(snap4.rate, Some(72.0));
        assert!(Arc::ptr_eq(
            voices_arc,
            snap4.voices.as_ref().expect("voice list shared")
        ));

        assert_eq!(
            harness.supervisor.set_pitch_option(0.75).unwrap(),
            SetOptionOutcome::Accepted
        );
        assert_eq!(
            harness.supervisor.set_volume_option(0.6).unwrap(),
            SetOptionOutcome::Accepted
        );
        assert_eq!(
            harness.supervisor.set_voice_option("voice-b").unwrap(),
            SetOptionOutcome::Accepted
        );
        let rev5 = harness.supervisor.option_state_revision();
        let snap5 = harness.supervisor.option_state_snapshot();
        assert!(rev5 > rev4);
        assert_eq!(snap5.pitch, Some(0.75));
        assert_eq!(snap5.volume, Some(0.6));
        assert_eq!(
            snap5.voice.as_ref().map(|voice| voice.id.as_str()),
            Some("voice-b")
        );
        assert!(Arc::ptr_eq(
            voices_arc,
            snap5.voices.as_ref().expect("voice list still shared")
        ));

        for _ in 0..10 {
            harness.supervisor.poll().unwrap();
            assert_eq!(harness.supervisor.option_state_revision(), rev5);
            assert!(Arc::ptr_eq(
                &harness.supervisor.option_state_snapshot(),
                &snap5
            ));
        }
    }

    #[test]
    fn supervisor_aggregates_paragraph_delay_and_voice_discovery_deadlines() {
        use crate::speech::protocol::{DeliveryGuarantee, StopSupport};

        let mut harness = Harness::new();
        assert_eq!(harness.supervisor.next_poll_deadline(), None);

        let host = fake_state();
        {
            let mut state = host.lock().unwrap();
            state.legacy = false;
            state.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
            state.capabilities.controls.stop = StopSupport::Confirmed;
            state.capabilities.voices.list = true;
            state.capabilities.voices.current = false;
        }
        harness.push_driver(Arc::clone(&host));
        harness.supervisor.start().unwrap();

        let discovery_deadline = harness
            .supervisor
            .next_poll_deadline()
            .expect("voice discovery arms a deadline");
        assert!(discovery_deadline > Instant::now());

        let first = UtteranceId::new("first");
        let second = UtteranceId::new("second");
        harness
            .supervisor
            .speak_utterance(&first, "first paragraph", false)
            .unwrap();
        let pause = Duration::from_millis(60);
        harness
            .supervisor
            .speak_utterance_with_boundary(
                &second,
                "second paragraph",
                false,
                UtteranceBoundary::Paragraph(pause),
            )
            .unwrap();
        host.lock()
            .unwrap()
            .events
            .push(crate::speech::protocol::SpeechEventNotification {
                utterance_id: first,
                sequence: 1,
                event: crate::speech::protocol::SpeechEventPayload {
                    kind: "ended".to_owned(),
                    position: None,
                    reason: Some("completed".to_owned()),
                    message: None,
                    extensions: Default::default(),
                },
            });
        harness.supervisor.poll().unwrap();

        let expected_paragraph_deadline = harness
            .supervisor
            .manager
            .next_deadline()
            .expect("paragraph delay armed");
        let aggregated = harness
            .supervisor
            .next_poll_deadline()
            .expect("paragraph deadline is active");
        assert_eq!(aggregated, expected_paragraph_deadline);

        harness.advance(VOICE_DISCOVERY_QUIET);
        harness.supervisor.poll().unwrap();
        assert_eq!(
            harness.supervisor.next_poll_deadline(),
            Some(expected_paragraph_deadline)
        );

        thread::sleep(pause + Duration::from_millis(10));
        harness.supervisor.poll().unwrap();
        assert_eq!(harness.supervisor.next_poll_deadline(), None);
        assert!(
            host.lock()
                .unwrap()
                .calls
                .contains(&Call::Speak("second paragraph".to_owned(), false))
        );
    }

    #[test]
    fn supervisor_under_worker_wakes_immediately_on_pipe_notification_and_eof_restart() {
        use crate::speech::{
            ReaderSpeechEventKind,
            protocol::{DeliveryGuarantee, SpeechEventNotification, StopSupport},
            worker::BoundedAsyncDriver,
        };
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        use std::{
            fs::File,
            io::{Read, Write},
            os::fd::{AsFd, BorrowedFd},
        };

        struct PipeHost {
            reader: File,
            buffer: Vec<u8>,
            closed: bool,
            capabilities: crate::speech::protocol::SpeechCapabilities,
            spoken: Arc<Mutex<Vec<(UtteranceId, String)>>>,
            spoken_tx: mpsc::Sender<UtteranceId>,
        }

        impl Host for PipeHost {
            fn capabilities(&self) -> &crate::speech::protocol::SpeechCapabilities {
                &self.capabilities
            }

            fn speak(
                &mut self,
                id: &UtteranceId,
                text: &str,
                _legacy_interrupt: bool,
            ) -> DriverResult<()> {
                self.spoken
                    .lock()
                    .unwrap()
                    .push((id.clone(), text.to_owned()));
                let _ = self.spoken_tx.send(id.clone());
                Ok(())
            }

            fn stop(&mut self, _id: &UtteranceId) -> DriverResult<()> {
                Ok(())
            }

            fn pause(
                &mut self,
                _id: &UtteranceId,
            ) -> DriverResult<crate::speech::protocol::PauseResult> {
                Ok(crate::speech::protocol::PauseResult {
                    paused: false,
                    position: None,
                })
            }

            fn resume(&mut self, _id: &UtteranceId) -> DriverResult<()> {
                Ok(())
            }

            fn set_rate(&mut self, rate: f32) -> DriverResult<f32> {
                Ok(rate)
            }

            fn event_fd(&self) -> Option<BorrowedFd<'_>> {
                (!self.closed).then(|| self.reader.as_fd())
            }

            fn take_events(&mut self) -> DriverResult<Vec<SpeechEventNotification>> {
                if self.closed {
                    return Err(proc_driver::Error::Unavailable.into());
                }
                let mut events = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = self.buffer.drain(..=newline).collect();
                        let notification: SpeechEventNotification = serde_json::from_slice(&line)?;
                        events.push(notification);
                    }
                    match self.reader.read(&mut chunk) {
                        Ok(0) => {
                            self.closed = true;
                            if events.is_empty() {
                                return Err(proc_driver::Error::Closed.into());
                            }
                            return Ok(events);
                        }
                        Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            return Ok(events);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }

        struct PipeFactory {
            pipes: Mutex<VecDeque<File>>,
            spoken: Arc<Mutex<Vec<(UtteranceId, String)>>>,
            spoken_tx: mpsc::Sender<UtteranceId>,
        }

        impl ProcessFactory for PipeFactory {
            fn spawn(
                &mut self,
                _spec: &SpeechServerSpec,
                ownership: ChildOwnership,
            ) -> DriverResult<ManagedProcess> {
                let reader = self
                    .pipes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted pipe reader");
                let mut capabilities = crate::speech::protocol::SpeechCapabilities::default();
                capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
                capabilities.lifecycle.terminal.distinguishes =
                    vec!["completed".to_owned(), "cancelled".to_owned()];
                capabilities.progress.modes = vec![crate::speech::protocol::ProgressMode {
                    kind: "utf8ByteOffset".to_owned(),
                    granularity: vec!["word".to_owned()],
                    extensions: Default::default(),
                }];
                capabilities.controls.stop = StopSupport::Confirmed;
                let terminator: Terminator = Arc::new(|| {});
                ownership.register(Arc::clone(&terminator));
                Ok(ManagedProcess {
                    host: Box::new(PipeHost {
                        reader,
                        buffer: Vec::new(),
                        closed: false,
                        capabilities,
                        spoken: Arc::clone(&self.spoken),
                        spoken_tx: self.spoken_tx.clone(),
                    }),
                    terminator,
                    _ownership: ownership,
                })
            }
        }

        struct CountingSupervisor {
            inner: Supervisor,
            polls: Arc<AtomicUsize>,
            polled_tx: mpsc::Sender<usize>,
        }

        impl Driver for CountingSupervisor {
            fn speak(&mut self, text: &str, interrupt: bool) -> DriverResult<()> {
                self.inner.speak(text, interrupt)
            }

            fn speak_utterance(
                &mut self,
                id: &UtteranceId,
                text: &str,
                interrupt: bool,
            ) -> DriverResult<()> {
                self.inner.speak_utterance(id, text, interrupt)
            }

            fn speak_utterance_with_boundary(
                &mut self,
                id: &UtteranceId,
                text: &str,
                interrupt: bool,
                boundary: UtteranceBoundary,
            ) -> DriverResult<()> {
                self.inner
                    .speak_utterance_with_boundary(id, text, interrupt, boundary)
            }

            fn speak_utterance_with_cues(
                &mut self,
                id: &UtteranceId,
                text: &str,
                interrupt: bool,
                boundary: UtteranceBoundary,
                cues: SpeechCues,
            ) -> DriverResult<()> {
                self.inner
                    .speak_utterance_with_cues(id, text, interrupt, boundary, cues)
            }

            fn stop(&mut self) -> DriverResult<()> {
                self.inner.stop()
            }

            fn poll(&mut self) -> DriverResult<()> {
                let count = self.polls.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = self.polled_tx.send(count);
                self.inner.poll()
            }

            fn event_source(&self) -> Option<(u64, BorrowedFd<'_>)> {
                self.inner.event_source()
            }

            fn has_pending_events(&self) -> bool {
                self.inner.has_pending_events()
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                self.inner.next_poll_deadline()
            }

            fn supports_ordered_utterances(&self) -> bool {
                self.inner.supports_ordered_utterances()
            }

            fn get_rate(&self) -> f32 {
                self.inner.get_rate()
            }

            fn set_rate(&mut self, rate: f32) -> DriverResult<()> {
                self.inner.set_rate(rate)
            }

            fn option_state(&self) -> OptionState {
                self.inner.option_state()
            }

            fn option_state_snapshot(&self) -> Arc<OptionState> {
                self.inner.option_state_snapshot()
            }

            fn option_state_revision(&self) -> Option<u64> {
                self.inner.option_state_revision()
            }

            fn start(&mut self) -> DriverResult<()> {
                self.inner.start()
            }

            fn shutdown(&mut self) {
                self.inner.shutdown();
            }
        }

        let make_nonblocking_pipe = || -> (File, File) {
            let (read_fd, write_fd) = nix::unistd::pipe().expect("create test pipe");
            let flags = fcntl(&read_fd, FcntlArg::F_GETFL).expect("get pipe flags");
            fcntl(
                &read_fd,
                FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
            )
            .expect("set pipe nonblocking");
            (File::from(read_fd), File::from(write_fd))
        };

        let (read1, mut write1) = make_nonblocking_pipe();
        let (read2, mut write2) = make_nonblocking_pipe();
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let (spoken_tx, spoken_rx) = mpsc::channel();
        let supervisor = Supervisor::new_with_clock(
            SpeechServerSpec::Native,
            Box::new(PipeFactory {
                pipes: Mutex::new(VecDeque::from([read1, read2])),
                spoken: Arc::clone(&spoken),
                spoken_tx,
            }),
            SupervisorClock::Real,
        );
        let handle = supervisor.handle();
        let (notified_tx, notified_rx) = mpsc::channel();
        handle.set_notifier(Arc::new(move || {
            let _ = notified_tx.send(Instant::now());
        }));
        let polls = Arc::new(AtomicUsize::new(0));
        let (polled_tx, polled_rx) = mpsc::channel();
        let mut driver = BoundedAsyncDriver::new(CountingSupervisor {
            inner: supervisor,
            polls: Arc::clone(&polls),
            polled_tx,
        })
        .unwrap();

        driver.start().unwrap();
        polled_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("initial registration drain");
        let baseline = polls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(Ordering::SeqCst), baseline);

        let first_id = UtteranceId::new("first");
        driver.speak_utterance(&first_id, "one", false).unwrap();
        assert_eq!(
            spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            first_id
        );
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(Ordering::SeqCst), baseline);

        let sent_at = Instant::now();
        let mut frame = serde_json::to_string(&serde_json::json!({
            "utteranceId": "first",
            "sequence": 1,
            "event": {"type": "ended", "reason": "completed"}
        }))
        .unwrap();
        frame.push('\n');
        write1.write_all(frame.as_bytes()).unwrap();

        let _ = sent_at;
        notified_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("pipe readability wakes idle worker immediately");
        let reader_events = handle.take_reader_events();
        assert_eq!(reader_events.len(), 1);
        assert_eq!(reader_events[0].utterance_id, first_id);
        assert_eq!(reader_events[0].kind, ReaderSpeechEventKind::Ended);

        let after_event = polls.load(Ordering::SeqCst);
        assert_eq!(after_event, baseline + 1);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(Ordering::SeqCst), after_event);

        // Close generation 1's pipe while completely idle -> immediate EOF -> restart to gen 2.
        drop(write1);
        let gen2_drain = polled_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("EOF woke idle worker for restart");
        let _ = gen2_drain;
        // Wait for gen 2's initial registration drain if it arrived on the next tick.
        let settle_deadline = Instant::now() + Duration::from_secs(1);
        while handle.reader_support().generation != 2 {
            assert!(
                Instant::now() < settle_deadline,
                "timed out waiting for gen 2"
            );
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(120));
        let gen2_baseline = polls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(Ordering::SeqCst), gen2_baseline);

        let second_id = UtteranceId::new("second");
        driver.speak_utterance(&second_id, "two", true).unwrap();
        assert_eq!(
            spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            second_id
        );
        let mut frame2 = serde_json::to_string(&serde_json::json!({
            "utteranceId": "second",
            "sequence": 1,
            "event": {"type": "ended", "reason": "completed"}
        }))
        .unwrap();
        frame2.push('\n');
        write2.write_all(frame2.as_bytes()).unwrap();
        notified_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("gen 2 pipe wakes worker promptly");
        assert!(
            handle
                .take_reader_events()
                .iter()
                .any(|ev| ev.utterance_id == second_id && ev.kind == ReaderSpeechEventKind::Ended)
        );

        // Second EOF within 30s -> Fatal, fd deregistered, zero EOF busy-spin.
        drop(write2);
        notified_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("second EOF notifies fatal event");
        assert!(matches!(
            handle.take_events().as_slice(),
            [SupervisorEvent::Fatal(message)] if message.contains("within 30 seconds")
        ));
        let fatal_polls = polls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(Ordering::SeqCst), fatal_polls);

        let shutdown_started = Instant::now();
        driver.shutdown();
        assert!(shutdown_started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn reader_events_drained_during_queued_command_are_published_without_extra_poll() {
        use crate::speech::{
            ReaderSpeechEventKind,
            protocol::{
                DeliveryGuarantee, ProgressMode, SpeechEventNotification, SpeechEventPayload,
                StopSupport,
            },
            worker::BoundedAsyncDriver,
        };

        let harness = Harness::new();
        let host = fake_state();
        {
            let mut state = host.lock().unwrap();
            state.legacy = false;
            state.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
            state.capabilities.lifecycle.terminal.distinguishes =
                vec!["completed".to_owned(), "cancelled".to_owned()];
            state.capabilities.progress.modes = vec![ProgressMode {
                kind: "utf8ByteOffset".to_owned(),
                granularity: vec!["word".to_owned()],
                extensions: Default::default(),
            }];
            state.capabilities.controls.stop = StopSupport::Confirmed;
        }
        harness.push_driver(Arc::clone(&host));
        let handle = harness.supervisor.handle();
        let (notified_tx, notified_rx) = mpsc::channel();
        handle.set_notifier(Arc::new(move || {
            let _ = notified_tx.send(());
        }));
        let mut driver = BoundedAsyncDriver::new(harness.supervisor).unwrap();
        driver.start().unwrap();

        let first = UtteranceId::new("first");
        driver.speak_utterance(&first, "first", false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while host.lock().unwrap().calls.is_empty() {
            assert!(Instant::now() < deadline, "timed out waiting for speak");
            thread::sleep(Duration::from_millis(2));
        }

        // Queue completion on an unpiped 0 Hz host, then submit `pause()`.
        // `pause()` drains `Ended` inside `call_managed`, which must publish
        // immediately without waiting for any poll, command, or timer.
        host.lock().unwrap().events.push(SpeechEventNotification {
            utterance_id: first.clone(),
            sequence: 1,
            event: SpeechEventPayload {
                kind: "ended".to_owned(),
                position: None,
                reason: Some("completed".to_owned()),
                message: None,
                extensions: Default::default(),
            },
        });
        driver.pause().unwrap();

        notified_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("reader event published immediately after pause command");
        let events = handle.take_reader_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].utterance_id, first);
        assert_eq!(events[0].kind, ReaderSpeechEventKind::Ended);
        driver.shutdown();
    }

    #[test]
    fn rejected_queued_utterance_advances_remaining_queue_without_idle_polling() {
        use crate::speech::{
            ReaderSpeechEventKind,
            protocol::{DeliveryGuarantee, ProgressMode, SpeechEventNotification, StopSupport},
            worker::BoundedAsyncDriver,
        };
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        use std::{
            fs::File,
            io::{Read, Write},
            os::fd::{AsFd, BorrowedFd},
        };

        struct RejectingPipeHost {
            reader: File,
            buffer: Vec<u8>,
            closed: bool,
            capabilities: crate::speech::protocol::SpeechCapabilities,
            speak_results: VecDeque<DriverResult<()>>,
            spoken_tx: mpsc::Sender<UtteranceId>,
        }

        impl Host for RejectingPipeHost {
            fn capabilities(&self) -> &crate::speech::protocol::SpeechCapabilities {
                &self.capabilities
            }

            fn speak(
                &mut self,
                id: &UtteranceId,
                _text: &str,
                _legacy_interrupt: bool,
            ) -> DriverResult<()> {
                let _ = self.spoken_tx.send(id.clone());
                self.speak_results.pop_front().unwrap_or(Ok(()))
            }

            fn stop(&mut self, _id: &UtteranceId) -> DriverResult<()> {
                Ok(())
            }

            fn pause(
                &mut self,
                _id: &UtteranceId,
            ) -> DriverResult<crate::speech::protocol::PauseResult> {
                Ok(crate::speech::protocol::PauseResult {
                    paused: false,
                    position: None,
                })
            }

            fn resume(&mut self, _id: &UtteranceId) -> DriverResult<()> {
                Ok(())
            }

            fn set_rate(&mut self, rate: f32) -> DriverResult<f32> {
                Ok(rate)
            }

            fn event_fd(&self) -> Option<BorrowedFd<'_>> {
                (!self.closed).then(|| self.reader.as_fd())
            }

            fn take_events(&mut self) -> DriverResult<Vec<SpeechEventNotification>> {
                if self.closed {
                    return Err(proc_driver::Error::Unavailable.into());
                }
                let mut events = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = self.buffer.drain(..=newline).collect();
                        let notification: SpeechEventNotification = serde_json::from_slice(&line)?;
                        events.push(notification);
                    }
                    match self.reader.read(&mut chunk) {
                        Ok(0) => {
                            self.closed = true;
                            if events.is_empty() {
                                return Err(proc_driver::Error::Closed.into());
                            }
                            return Ok(events);
                        }
                        Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            return Ok(events);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }

        struct SinglePipeFactory {
            host: Mutex<Option<RejectingPipeHost>>,
        }

        impl ProcessFactory for SinglePipeFactory {
            fn spawn(
                &mut self,
                _spec: &SpeechServerSpec,
                ownership: ChildOwnership,
            ) -> DriverResult<ManagedProcess> {
                let host = self.host.lock().unwrap().take().expect("single pipe host");
                let terminator: Terminator = Arc::new(|| {});
                ownership.register(terminator.clone());
                Ok(ManagedProcess {
                    host: Box::new(host),
                    terminator,
                    _ownership: ownership,
                })
            }
        }

        let (read_fd, write_fd) = nix::unistd::pipe().expect("create test pipe");
        let flags = fcntl(&read_fd, FcntlArg::F_GETFL).expect("get pipe flags");
        fcntl(
            &read_fd,
            FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
        )
        .expect("set pipe nonblocking");
        let reader = File::from(read_fd);
        let mut writer = File::from(write_fd);

        let mut capabilities = crate::speech::protocol::SpeechCapabilities::default();
        capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
        capabilities.lifecycle.terminal.distinguishes =
            vec!["completed".to_owned(), "cancelled".to_owned()];
        capabilities.progress.modes = vec![ProgressMode {
            kind: "utf8ByteOffset".to_owned(),
            granularity: vec!["word".to_owned()],
            extensions: Default::default(),
        }];
        capabilities.controls.stop = StopSupport::Confirmed;

        let (spoken_tx, spoken_rx) = mpsc::channel();
        let supervisor = Supervisor::new_with_clock(
            SpeechServerSpec::Native,
            Box::new(SinglePipeFactory {
                host: Mutex::new(Some(RejectingPipeHost {
                    reader,
                    buffer: Vec::new(),
                    closed: false,
                    capabilities,
                    speak_results: VecDeque::from([
                        Ok(()),
                        Err(proc_driver::Error::Rpc {
                            code: -32602,
                            message: "rejected".to_owned(),
                            data: String::new(),
                        }
                        .into()),
                        Ok(()),
                    ]),
                    spoken_tx,
                })),
            }),
            SupervisorClock::Real,
        );
        let handle = supervisor.handle();
        let mut driver = BoundedAsyncDriver::new(supervisor).unwrap();
        driver.start().unwrap();

        let id_a = UtteranceId::new("a");
        let id_b = UtteranceId::new("b");
        let id_c = UtteranceId::new("c");
        driver.speak_utterance(&id_a, "first", false).unwrap();
        driver.speak_utterance(&id_b, "rejected", false).unwrap();
        driver.speak_utterance(&id_c, "third", false).unwrap();
        // `start()` acts as a mailbox barrier after A, B, and C so B and C are
        // confirmed inside `SpeechManager::pending` before `Ended(A)` arrives.
        driver.start().unwrap();

        assert_eq!(
            spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            id_a
        );

        let mut ended_a = serde_json::to_string(&serde_json::json!({
            "utteranceId": "a",
            "sequence": 1,
            "event": {"type": "ended", "reason": "completed"}
        }))
        .unwrap();
        ended_a.push('\n');
        writer.write_all(ended_a.as_bytes()).unwrap();

        // Worker attempts B (non-transport RPC error) and must advance directly to C.
        assert_eq!(
            spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            id_b
        );
        assert_eq!(
            spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            id_c
        );
        assert!(handle.take_events().is_empty());

        let mut ended_c = serde_json::to_string(&serde_json::json!({
            "utteranceId": "c",
            "sequence": 1,
            "event": {"type": "ended", "reason": "completed"}
        }))
        .unwrap();
        ended_c.push('\n');
        writer.write_all(ended_c.as_bytes()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut ended = Vec::new();
        while ended.len() < 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for A and C completion"
            );
            for ev in handle.take_reader_events() {
                if ev.kind == ReaderSpeechEventKind::Ended {
                    ended.push(ev.utterance_id);
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ended, [id_a, id_c]);
        driver.shutdown();
    }

    #[test]
    fn submitting_utterance_that_drains_ended_and_rejects_queued_item_advances_new_submission() {
        use crate::speech::{
            ReaderSpeechEventKind,
            protocol::{
                DeliveryGuarantee, ProgressMode, SpeechEventNotification, SpeechEventPayload,
                StopSupport,
            },
            worker::BoundedAsyncDriver,
        };

        let harness = Harness::new();
        let host = fake_state();
        {
            let mut state = host.lock().unwrap();
            state.legacy = false;
            state.capabilities.lifecycle.terminal.delivery = DeliveryGuarantee::Reliable;
            state.capabilities.lifecycle.terminal.distinguishes =
                vec!["completed".to_owned(), "cancelled".to_owned()];
            state.capabilities.progress.modes = vec![ProgressMode {
                kind: "utf8ByteOffset".to_owned(),
                granularity: vec!["word".to_owned()],
                extensions: Default::default(),
            }];
            state.capabilities.controls.stop = StopSupport::Confirmed;
            state.speak_results.extend([
                Ok(()),
                Err(proc_driver::Error::Rpc {
                    code: -32602,
                    message: "rejected".to_owned(),
                    data: String::new(),
                }
                .into()),
                Ok(()),
            ]);
        }
        harness.push_driver(Arc::clone(&host));
        let handle = harness.supervisor.handle();
        let mut driver = BoundedAsyncDriver::new(harness.supervisor).unwrap();
        driver.start().unwrap();

        let id_a = UtteranceId::new("a");
        let id_b = UtteranceId::new("b");
        let id_c = UtteranceId::new("c");
        driver.speak_utterance(&id_a, "first", false).unwrap();
        driver.speak_utterance(&id_b, "rejected", false).unwrap();
        driver.start().unwrap();

        host.lock().unwrap().events.push(SpeechEventNotification {
            utterance_id: id_a.clone(),
            sequence: 1,
            event: SpeechEventPayload {
                kind: "ended".to_owned(),
                position: None,
                reason: Some("completed".to_owned()),
                message: None,
                extensions: Default::default(),
            },
        });

        // Submitting C drains Ended(A) and attempts B (which rejects). C must
        // remain queued and advance immediately via `has_runnable_work()`.
        driver.speak_utterance(&id_c, "third", false).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let calls = host.lock().unwrap().calls.clone();
            if calls.len() >= 3 {
                assert_eq!(
                    calls,
                    [
                        Call::Speak("first".to_owned(), false),
                        Call::Speak("rejected".to_owned(), false),
                        Call::Speak("third".to_owned(), false),
                    ]
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for C after B rejection (calls={calls:?})"
            );
            thread::sleep(Duration::from_millis(2));
        }

        let reader_events = handle.take_reader_events();
        assert!(
            reader_events
                .iter()
                .any(|ev| ev.utterance_id == id_a && ev.kind == ReaderSpeechEventKind::Ended)
        );
        assert!(handle.take_events().is_empty());
        driver.shutdown();
    }
}
