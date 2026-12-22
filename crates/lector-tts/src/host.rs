//! Built-in implementation of the versioned speech-host protocol.
//!
//! Native identifiers, callback threads, and platform indexing never cross
//! this boundary. The host accepts one Lector utterance at a time and emits
//! correlated lifecycle events; Lector owns all queueing.

#[cfg(target_vendor = "apple")]
mod cue_playback;
mod cues;
#[cfg(unix)]
mod parent_watchdog;

use cues::{CueCoordinator, UtteranceCues};

use crate::{
    Backends, Error as TtsError, Features, Gender, Tts, UtteranceId as NativeUtteranceId, Voice,
    protocol::{
        AcceptedResult, BackendInfo, ControlCapabilities, CurrentVoiceResult, DeliveryGuarantee,
        EventCapability, LifecycleCapabilities, MAX_UTTERANCE_TEXT_BYTES, NORMAL_RATE,
        NORMALIZED_RATE_PROTOCOL_MINOR, PauseResult, PauseResumeSupport, PitchResult,
        ProgressCapabilities, ProgressMode, ProtocolVersion, RateResult, SetVoiceParams,
        SettingCapabilities, SettingSupport, SoundCueAt, SpeakParams, SpeechCapabilities,
        SpeechEventNotification, SpeechEventPayload, StopSupport, TerminalCapability, TextPosition,
        UtteranceId, UtteranceParams, VoiceCapabilities, VoiceInfo, VoiceListResult, VolumeResult,
        rate_is_normalized,
    },
    server::{
        InitializeResult, Request, RpcError, ServerNotification, Waiter, Wake, run_server_with_wake,
    },
};
use anyhow::Result;
use clap::Args;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    fs::{File, OpenOptions},
    io::{self, Write},
    str::FromStr,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Args, Clone, Debug)]
pub struct Options {
    /// Backend ID, or `auto` for the first currently available backend.
    #[arg(long, default_value = "auto")]
    pub backend: String,
    /// Select a backend voice by its stable backend-provided ID.
    #[arg(long)]
    pub voice: Option<String>,
    /// Print every backend compiled for this platform and exit.
    #[arg(long, conflicts_with = "list_voices")]
    pub list_backends: bool,
    /// Print voices exposed by the selected backend and exit.
    #[arg(long, conflicts_with = "list_backends")]
    pub list_voices: bool,
    /// Exit if this local parent process is no longer the host's parent.
    #[arg(long, hide = true)]
    pub parent_pid: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            backend: "auto".to_owned(),
            voice: None,
            list_backends: false,
            list_voices: false,
            parent_pid: None,
        }
    }
}

type SpeechEventLog = Arc<Mutex<File>>;

#[derive(Clone, Copy, Debug)]
enum NativeEvent {
    Started(NativeUtteranceId),
    Completed(NativeUtteranceId),
    Cancelled(NativeUtteranceId),
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    Failed(NativeUtteranceId),
    #[cfg(any(target_vendor = "apple", target_os = "linux", windows))]
    Range {
        id: NativeUtteranceId,
        start: usize,
        length: usize,
    },
}

impl NativeEvent {
    fn id(self) -> NativeUtteranceId {
        match self {
            Self::Started(id) | Self::Completed(id) | Self::Cancelled(id) => id,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Self::Failed(id) => id,
            #[cfg(any(target_vendor = "apple", target_os = "linux", windows))]
            Self::Range { id, .. } => id,
        }
    }
}

struct ActiveUtterance {
    logical_id: UtteranceId,
    native_id: Option<NativeUtteranceId>,
    text: String,
    cues: UtteranceCues,
    /// UTF-8 offset represented by byte zero of the current native utterance.
    native_base: usize,
    current_word: usize,
    next_sequence: u64,
    awaiting_stop: bool,
    started: bool,
    paused: bool,
}

impl ActiveUtterance {
    fn completion_reason(&self) -> &'static str {
        if self.awaiting_stop {
            return "cancelled";
        }
        "completed"
    }
}

struct State<'a> {
    tts: Tts,
    cues: CueCoordinator,
    backend: Backends,
    backend_info: BackendInfo,
    rate: Option<RateState>,
    pitch: Option<SettingState>,
    volume: Option<SettingState>,
    selected_voice: Option<String>,
    initialized: bool,
    protocol: Option<ProtocolVersion>,
    capabilities: SpeechCapabilities,
    rpc_log: Option<File>,
    active: Option<ActiveUtterance>,
    native_events: mpsc::Receiver<NativeEvent>,
    waiter: &'a Waiter,
    notifications: VecDeque<ServerNotification>,
}

#[derive(Clone, Copy)]
struct SettingState {
    current: f32,
    min: f32,
    max: f32,
}

#[derive(Clone, Copy)]
struct RateState {
    current: f32,
    scale: RateScale,
}

/// Piecewise-linear translation between Lector's normalized rate and one
/// backend's native domain. A normal rate strictly inside the native bounds is
/// anchored at 50 even when it is not their arithmetic midpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateScale {
    min: f32,
    normal: f32,
    max: f32,
    split_at_normal: bool,
}

impl RateScale {
    #[must_use]
    pub fn new(min: f32, normal: f32, max: f32) -> Option<Self> {
        (min.is_finite()
            && normal.is_finite()
            && max.is_finite()
            && min < max
            && (min..=max).contains(&normal))
        .then_some(Self {
            min,
            normal,
            max,
            split_at_normal: normal > min && normal < max,
        })
    }

    #[must_use]
    pub fn normalize(self, native: f32) -> f32 {
        let native = native.clamp(self.min, self.max);
        if !self.split_at_normal {
            return crate::protocol::MAX_RATE * (native - self.min) / (self.max - self.min);
        }
        if native <= self.normal {
            NORMAL_RATE * (native - self.min) / (self.normal - self.min)
        } else {
            NORMAL_RATE + NORMAL_RATE * (native - self.normal) / (self.max - self.normal)
        }
    }

    #[must_use]
    pub fn to_native(self, normalized: f32) -> f32 {
        let normalized = normalized.clamp(crate::protocol::MIN_RATE, crate::protocol::MAX_RATE);
        if !self.split_at_normal {
            return self.min + (self.max - self.min) * normalized / crate::protocol::MAX_RATE;
        }
        if normalized <= NORMAL_RATE {
            self.min + (self.normal - self.min) * normalized / NORMAL_RATE
        } else {
            self.normal + (self.max - self.normal) * (normalized - NORMAL_RATE) / NORMAL_RATE
        }
    }
}

#[derive(serde::Deserialize)]
struct RateParams {
    rate: f32,
}

#[derive(serde::Deserialize)]
struct PitchParams {
    pitch: f32,
}

#[derive(serde::Deserialize)]
struct VolumeParams {
    volume: f32,
}

/// A transient external endpoint is a backend state, not a host transport
/// failure. Keeping that distinction here prevents every caller from making a
/// different restart or replay decision.
#[derive(Debug)]
enum BackendAttempt<T> {
    Completed(T),
    Unavailable(String),
}

/// Run the host with default backend selection and an optional parent guard.
///
/// # Errors
///
/// Returns an error when the backend cannot be constructed or protocol I/O
/// fails.
pub fn run(expected_parent_pid: Option<u32>) -> Result<()> {
    run_with_options(&Options {
        parent_pid: expected_parent_pid,
        ..Options::default()
    })
}

/// Run a listing command or serve the speech protocol with `options`.
///
/// # Errors
///
/// Returns an error when selection, backend initialization, listing, parent
/// monitoring, or protocol I/O fails.
pub fn run_with_options(options: &Options) -> Result<()> {
    if options.list_backends {
        let stdout = io::stdout();
        let mut stdout = stdout.lock();
        for backend in Tts::compiled_backends() {
            writeln!(
                stdout,
                "{}\t{}\t{}",
                backend.id(),
                backend.name(),
                if backend.is_available() {
                    "available"
                } else {
                    "unavailable"
                }
            )?;
        }
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(expected_parent_pid) = options.parent_pid {
        parent_watchdog::start(expected_parent_pid)?;
    }
    let backend = select_backend(&options.backend)?;
    if options.list_voices {
        let tts = Tts::new(backend).map_err(|error| anyhow::anyhow!(error))?;
        for voice in tts.voices().map_err(|error| anyhow::anyhow!(error))? {
            let voice = voice_info(&voice);
            writeln!(
                io::stdout().lock(),
                "{}\t{}\t{}",
                voice.id,
                voice.name,
                voice.language
            )?;
        }
        return Ok(());
    }
    let waiter = Waiter::new()?;
    let state = RefCell::new(State::new(backend, options.voice.as_deref(), &waiter)?);
    run_server_with_wake(
        &waiter,
        |request| handle_request(request, &mut state.borrow_mut()),
        || {
            let mut borrowed = state.borrow_mut();
            let state = &mut *borrowed;
            state.cues.maintain();
            state.advance();
            let timeout = state.next_tick();
            (state.notifications.drain(..).collect(), timeout)
        },
    )?;
    Ok(())
}

fn select_backend(value: &str) -> Result<Backends> {
    if value == "auto" {
        return Tts::backends()
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no speech backend is currently available"));
    }
    Backends::from_str(value).map_err(Into::into)
}

impl<'a> State<'a> {
    fn new(backend: Backends, voice_id: Option<&str>, waiter: &'a Waiter) -> Result<Self> {
        let tts = Tts::new(backend).map_err(|error| anyhow::anyhow!(error))?;
        let features = tts.supported_features();
        let test_event_log = configure_test_observation(&tts)?;
        let rate = if features.rate {
            let min = tts.min_rate().map_err(|error| anyhow::anyhow!(error))?;
            let max = tts.max_rate().map_err(|error| anyhow::anyhow!(error))?;
            let normal = tts.normal_rate().map_err(|error| anyhow::anyhow!(error))?;
            let current = tts.get_rate().map_err(|error| anyhow::anyhow!(error))?;
            if !current.is_finite() {
                return Err(anyhow::anyhow!(
                    "speech backend returned a non-finite current rate"
                ));
            }
            let scale = RateScale::new(min, normal, max).ok_or_else(|| {
                anyhow::anyhow!(
                    "speech backend returned invalid rate bounds: min={min}, normal={normal}, max={max}"
                )
            })?;
            Some(RateState { current, scale })
        } else {
            None
        };
        let pitch = if features.pitch {
            let min = tts.min_pitch().map_err(|error| anyhow::anyhow!(error))?;
            let max = tts.max_pitch().map_err(|error| anyhow::anyhow!(error))?;
            let current = tts.get_pitch().map_err(|error| anyhow::anyhow!(error))?;
            Some(SettingState { current, min, max })
        } else {
            None
        };
        let volume = if features.volume {
            let min = tts.min_volume().map_err(|error| anyhow::anyhow!(error))?;
            let max = tts.max_volume().map_err(|error| anyhow::anyhow!(error))?;
            let current = tts.get_volume().map_err(|error| anyhow::anyhow!(error))?;
            Some(SettingState { current, min, max })
        } else {
            None
        };
        let selected_voice = voice_id
            .map(|voice_id| select_voice(&tts, voice_id).map(|voice| voice.id))
            .transpose()?;
        let capabilities = native_capabilities(backend, features);
        let cues = CueCoordinator::new(
            backend,
            &tts,
            capabilities.sound_cues,
            test_event_log.as_ref(),
        )?;
        let (native_event_tx, native_events) = mpsc::channel();
        install_native_callbacks(
            &tts,
            &native_event_tx,
            &waiter.wake(),
            features.utterance_callbacks,
            test_event_log,
        )
        .map_err(|error| anyhow::anyhow!(error))?;
        let rpc_log = std::env::var_os("LECTOR_SPEECH_RPC_LOG")
            .map(|path| OpenOptions::new().create(true).append(true).open(path))
            .transpose()?;
        Ok(Self {
            tts,
            cues,
            backend,
            backend_info: BackendInfo {
                id: backend.id().to_owned(),
                name: backend.name().to_owned(),
                extensions: BTreeMap::new(),
            },
            rate,
            pitch,
            volume,
            selected_voice,
            initialized: false,
            protocol: None,
            capabilities,
            rpc_log,
            active: None,
            native_events,
            waiter,
            notifications: VecDeque::new(),
        })
    }

    fn play_status_cue(&mut self) -> Result<bool, RpcError> {
        if !self.capabilities.sound_cues
            || !self.protocol.is_some_and(|version| {
                version.minor >= crate::protocol::IMMEDIATE_STATUS_CUE_PROTOCOL_MINOR
            })
        {
            return Err(RpcError::method_not_found("speech.playStatusCue"));
        }
        Ok(self.cues.play_status_cue(&self.tts))
    }

    fn speak(&mut self, params: SpeakParams) -> Result<(), RpcError> {
        let SpeakParams {
            utterance_id: id,
            text,
            cues,
        } = params;
        self.advance();
        if self.active.is_some() {
            return Err(RpcError::invalid_request(
                "speech.speak received while another utterance is active",
            ));
        }
        if !id.is_valid()
            || text.len() > MAX_UTTERANCE_TEXT_BYTES
            || !self
                .protocol
                .is_some_and(|version| SoundCueAt::valid_for_protocol(&text, &cues, version))
        {
            return Err(RpcError::invalid_params(
                "utteranceId, text, or sound cues are invalid",
            ));
        }
        if !cues.is_empty() && !self.capabilities.sound_cues {
            return Err(RpcError::invalid_params(
                "sound cues are unavailable for this session",
            ));
        }
        self.cues.stop_live_cues();
        let mut active = ActiveUtterance {
            logical_id: id,
            native_id: None,
            text,
            cues: UtteranceCues::new(cues),
            native_base: 0,
            current_word: 0,
            next_sequence: 0,
            awaiting_stop: false,
            started: false,
            paused: false,
        };
        active.native_id = match self.start_native(&mut active, 0)? {
            BackendAttempt::Completed(native_id) => native_id,
            BackendAttempt::Unavailable(message) => {
                // The selected backend remains authoritative while its external
                // service is absent. Provide correlated terminal evidence.
                self.emit_for(&active, "ended", None, Some("failed"), Some(message));
                return Ok(());
            }
        };
        self.active = Some(active);
        Ok(())
    }

    fn start_native(
        &mut self,
        active: &mut ActiveUtterance,
        base: usize,
    ) -> Result<BackendAttempt<Option<NativeUtteranceId>>, RpcError> {
        let text = resumable_suffix(&active.text, base).ok_or_else(|| {
            RpcError::internal_error("native word position is not a UTF-8 boundary")
        })?;
        let default_volume = self.volume.as_ref().map_or(1.0, |volume| volume.current);
        if let Some((result, update_base)) = self.cues.start_speech(
            &self.tts,
            self.selected_voice.as_deref(),
            default_volume,
            text,
            base,
            &mut active.cues,
        )? {
            if update_base {
                active.native_base = base;
            }
            return Ok(result);
        }
        let result = classify_backend_attempt(self.tts.speak(text, false))?;
        if matches!(result, BackendAttempt::Completed(_)) {
            active.native_base = base;
        }
        Ok(result)
    }

    fn stop(&mut self, id: &UtteranceId) -> Result<(), RpcError> {
        self.advance_for_control(id);
        #[cfg(windows)]
        if let Some(active) = &mut self.active
            && active.logical_id == *id
            && matches!(active.native_id, Some(NativeUtteranceId::Nvda(_)))
        {
            // NVDA accepts cancellation before its synchronous speech call returns.
            // Keep the logical ID until the worker reports its terminal outcome.
            if !active.awaiting_stop {
                self.tts
                    .stop()
                    .map_err(|e| RpcError::internal_error(e.to_string()))?;
                active.awaiting_stop = true;
            }
            return Ok(());
        }
        let Some(active) = self.active.take() else {
            self.cues.stop_live_cues();
            return Ok(());
        };
        if active.logical_id != *id {
            self.active = Some(active);
            return Err(RpcError::invalid_params(
                "utteranceId does not identify the active utterance",
            ));
        }
        let suspended_cue = active.text.is_empty() && self.cues.has_active_playback();
        if (!active.paused || suspended_cue)
            && let Err(error) = self.stop_native(active.native_id)
        {
            self.active = Some(active);
            return Err(error);
        }
        self.emit_for(&active, "ended", None, Some("cancelled"), None);
        Ok(())
    }

    fn pause(&mut self, id: &UtteranceId) -> Result<PauseResult, RpcError> {
        self.advance_for_control(id);
        if !self.capabilities.supports_resumable_pause() {
            return Err(RpcError::method_not_found("speech.pause"));
        }
        let Some(mut active) = self.active.take() else {
            return Ok(PauseResult {
                paused: false,
                position: None,
            });
        };
        if active.logical_id != *id {
            self.active = Some(active);
            return Err(RpcError::invalid_params(
                "utteranceId does not identify the active utterance",
            ));
        }
        if active.paused {
            let result = PauseResult {
                paused: true,
                position: Some(TextPosition::Utf8ByteOffset {
                    offset: active.current_word,
                }),
            };
            self.active = Some(active);
            return Ok(result);
        }
        let position = active.current_word;
        active.paused = true;
        let pause = self.pause_native(&active);
        if let Err(error) = pause {
            active.paused = false;
            self.active = Some(active);
            return Err(error);
        }
        active.cues.save_on_pause(active.current_word);
        self.active = Some(active);
        self.emit_active(
            "paused",
            Some(TextPosition::Utf8ByteOffset { offset: position }),
            None,
            None,
        );
        Ok(PauseResult {
            paused: true,
            position: Some(TextPosition::Utf8ByteOffset { offset: position }),
        })
    }

    fn pause_native(&mut self, active: &ActiveUtterance) -> Result<(), RpcError> {
        if self.cues.pause_standalone(&active.text) {
            return Ok(());
        }
        self.stop_native(active.native_id)
    }

    /// Stop the native utterance and make the backend ready for another one.
    /// `AVFoundation` has historically returned from `stop` without always
    /// issuing its cancellation callback. In that state it may silently drop
    /// the next utterance, so lack of terminal evidence causes a conservative
    /// synthesizer replacement.
    fn stop_native(&mut self, stopping: Option<NativeUtteranceId>) -> Result<(), RpcError> {
        if self.cues.stop_native(stopping) {
            return Ok(());
        }
        match classify_backend_attempt(self.tts.stop())? {
            BackendAttempt::Completed(()) => {}
            BackendAttempt::Unavailable(_) => return Ok(()),
        }
        let Some(stopping) = stopping else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_millis(30);
        loop {
            let mut confirmed = false;
            for event in self.native_events.try_iter() {
                confirmed |= matches!(
                    event,
                    NativeEvent::Completed(id) | NativeEvent::Cancelled(id) if id == stopping
                );
            }
            if confirmed {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.replace_synthesizer()?;
                break;
            }
            self.waiter.wait(Some(remaining));
        }
        Ok(())
    }

    fn replace_synthesizer(&mut self) -> Result<(), RpcError> {
        let tts =
            Tts::new(self.backend).map_err(|error| RpcError::internal_error(error.to_string()))?;
        let test_event_log = configure_test_observation(&tts)
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        if let Some(rate) = self.rate {
            tts.set_rate(rate.current)
                .map_err(|error| RpcError::internal_error(error.to_string()))?;
        }
        if let Some(pitch) = self.pitch {
            tts.set_pitch(pitch.current)
                .map_err(|error| RpcError::internal_error(error.to_string()))?;
        }
        if let Some(volume) = self.volume {
            tts.set_volume(volume.current)
                .map_err(|error| RpcError::internal_error(error.to_string()))?;
        }
        if let Some(voice_id) = &self.selected_voice {
            select_voice(&tts, voice_id)
                .map_err(|error| RpcError::internal_error(error.to_string()))?;
        }
        let features = tts.supported_features();
        let (native_event_tx, native_events) = mpsc::channel();
        install_native_callbacks(
            &tts,
            &native_event_tx,
            &self.waiter.wake(),
            features.utterance_callbacks,
            test_event_log,
        )
        .map_err(|error| RpcError::internal_error(error.to_string()))?;
        self.tts = tts;
        self.native_events = native_events;
        Ok(())
    }

    fn resume(&mut self, id: &UtteranceId) -> Result<(), RpcError> {
        self.advance();
        let Some(mut active) = self.active.take() else {
            return Err(RpcError::invalid_request("there is no paused utterance"));
        };
        if active.logical_id != *id || !active.paused {
            self.active = Some(active);
            return Err(RpcError::invalid_params(
                "utteranceId does not identify a paused utterance",
            ));
        }
        let result = self.resume_native(&mut active);
        let start = active.current_word;
        self.active = Some(active);
        result?;
        self.emit_active(
            "resumed",
            Some(TextPosition::Utf8ByteOffset { offset: start }),
            None,
            None,
        );
        Ok(())
    }

    fn resume_native(&mut self, active: &mut ActiveUtterance) -> Result<(), RpcError> {
        if let Some(resumed) = self.cues.resume_standalone(&active.text) {
            resumed?;
            active.paused = false;
            return Ok(());
        }
        let start = active.current_word;
        active.native_id = match self.start_native(active, start)? {
            BackendAttempt::Completed(id) => id,
            BackendAttempt::Unavailable(message) => return Err(RpcError::internal_error(message)),
        };
        active.paused = false;
        Ok(())
    }

    fn next_tick(&self) -> Option<Duration> {
        self.cues.next_tick(
            self.active.is_some(),
            self.active.as_ref().is_some_and(|active| !active.paused),
        )
    }

    fn advance(&mut self) {
        self.advance_cues(true);
        self.drain_native_events(true);
        self.cues.observe_live_cue_clock();
    }

    fn advance_for_control(&mut self, id: &UtteranceId) {
        if self
            .active
            .as_ref()
            .is_none_or(|active| &active.logical_id != id)
        {
            self.advance();
            return;
        }
        // Keep progress current, but a stop or pause that arrived during
        // rendering must not start a player even if rendering just finished.
        self.advance_cues(false);
        self.drain_native_events(false);
    }

    fn advance_cues(&mut self, allow_start: bool) {
        let mut events = Vec::new();
        let error = self.cues.advance_playback(allow_start, &mut events);
        for event in events {
            self.handle_native_event(event, allow_start);
        }
        if let Some(error) = error
            && let Some(mut active) = self.active.take()
        {
            eprintln!("lector-tts: {error}; speaking cue labels");
            let failure = match CueCoordinator::fallback_to_spoken_labels(
                &self.tts,
                &active.text,
                active.native_base,
                &mut active.cues,
            ) {
                Ok(BackendAttempt::Completed(id)) => {
                    active.native_id = id;
                    self.active = Some(active);
                    return;
                }
                Ok(BackendAttempt::Unavailable(message)) => message,
                Err(error) => error.message,
            };
            self.emit_for(&active, "ended", None, Some("failed"), Some(failure));
        }
    }

    fn drain_native_events(&mut self, allow_cue: bool) {
        if allow_cue
            && let Some(events) = self.cues.take_batch_events(
                &self.tts,
                &self.native_events,
                self.active.as_mut().map(|active| {
                    (
                        active.text.as_str(),
                        active.native_base,
                        active.native_id,
                        &mut active.cues,
                    )
                }),
            )
        {
            for event in events {
                self.cues.before_batch_event(
                    &self.tts,
                    event,
                    self.active.as_mut().map(|active| &mut active.cues),
                );
                self.handle_native_event(event, true);
            }
            self.cues.finish_batch_events();
            return;
        }
        while let Ok(event) = self.native_events.try_recv() {
            self.handle_native_event(event, allow_cue);
        }
    }

    fn voices(&self) -> Result<VoiceListResult, RpcError> {
        if !self.capabilities.voices.list {
            return Err(RpcError::method_not_found("speech.listVoices"));
        }
        let voices = self
            .tts
            .voices()
            .map_err(|error| RpcError::internal_error(error.to_string()))?
            .iter()
            .map(voice_info)
            .collect();
        Ok(VoiceListResult { voices })
    }

    fn current_voice(&self) -> Result<CurrentVoiceResult, RpcError> {
        if !self.capabilities.voices.current {
            return Err(RpcError::method_not_found("speech.getVoice"));
        }
        let voice = self
            .tts
            .voice()
            .map_err(|error| RpcError::internal_error(error.to_string()))?
            .as_ref()
            .map(voice_info);
        Ok(CurrentVoiceResult { voice })
    }

    fn current_rate(&mut self) -> Result<RateResult, RpcError> {
        if self.capabilities.settings.rate != SettingSupport::ReadWrite {
            return Err(RpcError::method_not_found("speech.getRate"));
        }
        let Some(mut rate) = self.rate else {
            return Err(RpcError::method_not_found("speech.getRate"));
        };
        rate.current = self
            .tts
            .get_rate()
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        if !rate.current.is_finite() {
            return Err(RpcError::internal_error(
                "speech backend returned a non-finite rate",
            ));
        }
        self.rate = Some(rate);
        Ok(RateResult {
            rate: if self.uses_normalized_rate() {
                rate.scale.normalize(rate.current)
            } else {
                rate.current
            },
        })
    }

    fn set_rate(&mut self, rate: f32) -> Result<RateResult, RpcError> {
        if !self.capabilities.settings.rate.can_write() {
            return Err(RpcError::method_not_found("speech.setRate"));
        }
        let normalized = self.uses_normalized_rate();
        if normalized && !rate_is_normalized(rate) {
            return Err(RpcError::invalid_params(
                "rate must be between 0 and 100 inclusive",
            ));
        } else if !normalized && !rate.is_finite() {
            return Err(RpcError::invalid_params("rate must be finite"));
        }
        let Some(mut effective) = self.rate else {
            return Err(RpcError::method_not_found("speech.setRate"));
        };
        let requested = if normalized {
            effective.scale.to_native(rate)
        } else {
            rate.clamp(effective.scale.min, effective.scale.max)
        };
        self.tts
            .set_rate(requested)
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        effective.current = self
            .tts
            .get_rate()
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        if !effective.current.is_finite() {
            return Err(RpcError::internal_error(
                "speech backend returned a non-finite rate",
            ));
        }
        self.rate = Some(effective);
        Ok(RateResult {
            rate: if normalized {
                effective.scale.normalize(effective.current)
            } else {
                effective.current
            },
        })
    }

    fn uses_normalized_rate(&self) -> bool {
        self.protocol
            .is_some_and(|version| version.minor >= NORMALIZED_RATE_PROTOCOL_MINOR)
    }

    fn current_pitch(&mut self) -> Result<PitchResult, RpcError> {
        if self.capabilities.settings.pitch != SettingSupport::ReadWrite {
            return Err(RpcError::method_not_found("speech.getPitch"));
        }
        let Some(mut pitch) = self.pitch else {
            return Err(RpcError::method_not_found("speech.getPitch"));
        };
        pitch.current = self
            .tts
            .get_pitch()
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        if !pitch.current.is_finite() {
            return Err(RpcError::internal_error(
                "speech backend returned a non-finite pitch",
            ));
        }
        self.pitch = Some(pitch);
        Ok(PitchResult {
            pitch: pitch.current,
        })
    }

    fn set_pitch(&mut self, pitch: f32) -> Result<PitchResult, RpcError> {
        if !self.capabilities.settings.pitch.can_write() {
            return Err(RpcError::method_not_found("speech.setPitch"));
        }
        if !pitch.is_finite() {
            return Err(RpcError::invalid_params("pitch must be finite"));
        }
        let Some(mut effective) = self.pitch else {
            return Err(RpcError::method_not_found("speech.setPitch"));
        };
        effective.current = pitch.clamp(effective.min, effective.max);
        self.tts
            .set_pitch(effective.current)
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        self.pitch = Some(effective);
        Ok(PitchResult {
            pitch: effective.current,
        })
    }

    fn current_volume(&mut self) -> Result<VolumeResult, RpcError> {
        if self.capabilities.settings.volume != SettingSupport::ReadWrite {
            return Err(RpcError::method_not_found("speech.getVolume"));
        }
        let Some(mut volume) = self.volume else {
            return Err(RpcError::method_not_found("speech.getVolume"));
        };
        volume.current = self
            .tts
            .get_volume()
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        if !volume.current.is_finite() {
            return Err(RpcError::internal_error(
                "speech backend returned a non-finite volume",
            ));
        }
        self.volume = Some(volume);
        Ok(VolumeResult {
            volume: volume.current,
        })
    }

    fn set_volume(&mut self, volume: f32) -> Result<VolumeResult, RpcError> {
        if !self.capabilities.settings.volume.can_write() {
            return Err(RpcError::method_not_found("speech.setVolume"));
        }
        if !volume.is_finite() {
            return Err(RpcError::invalid_params("volume must be finite"));
        }
        let Some(mut effective) = self.volume else {
            return Err(RpcError::method_not_found("speech.setVolume"));
        };
        effective.current = volume.clamp(effective.min, effective.max);
        self.tts
            .set_volume(effective.current)
            .map_err(|error| RpcError::internal_error(error.to_string()))?;
        self.volume = Some(effective);
        Ok(VolumeResult {
            volume: effective.current,
        })
    }

    fn set_voice(&mut self, voice_id: &str) -> Result<CurrentVoiceResult, RpcError> {
        if !self.capabilities.voices.select {
            return Err(RpcError::method_not_found("speech.setVoice"));
        }
        let voice = select_voice(&self.tts, voice_id)
            .map_err(|error| RpcError::invalid_params(error.to_string()))?;
        self.selected_voice = Some(voice.id.clone());
        self.cues.on_voice_changed();
        Ok(CurrentVoiceResult { voice: Some(voice) })
    }

    fn handle_native_event(&mut self, event: NativeEvent, allow_cue: bool) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.native_id != Some(event.id()) {
            return;
        }

        match event {
            NativeEvent::Started(_) => {
                if active.started {
                    return;
                }
                active.started = true;
                self.emit_active("started", None, None, None);
            }
            #[cfg(any(target_vendor = "apple", target_os = "linux", windows))]
            NativeEvent::Range { start, length, .. } => {
                let Some(position) = self.cues.on_word_range(
                    &mut active.cues,
                    &active.text,
                    active.native_base,
                    start,
                    length,
                ) else {
                    return;
                };
                active.current_word = position;
                self.emit_active(
                    "progress",
                    Some(TextPosition::Utf8ByteOffset { offset: position }),
                    None,
                    None,
                );
            }
            NativeEvent::Completed(_) => {
                let mut active = self.active.take().expect("active checked");
                match self.cues.complete_utterance(
                    &self.tts,
                    &mut active.cues,
                    &mut active.native_id,
                    active.paused,
                    allow_cue,
                ) {
                    Ok(true) => {
                        self.active = Some(active);
                        return;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        self.emit_for(
                            &active,
                            "ended",
                            None,
                            Some("failed"),
                            Some(error.to_string()),
                        );
                        return;
                    }
                }
                let reason = active.completion_reason();
                self.emit_for(&active, "ended", None, Some(reason), None);
            }
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            NativeEvent::Failed(_) => {
                let active = self.active.take().expect("active checked");
                self.emit_for(
                    &active,
                    "ended",
                    None,
                    Some("failed"),
                    Some("Native speech failed".to_owned()),
                );
            }
            NativeEvent::Cancelled(_) => {
                if active.paused {
                    return;
                }
                self.cues.stop_live_cues();
                let active = self.active.take().expect("active checked");
                self.emit_for(&active, "ended", None, Some("cancelled"), None);
            }
        }
    }

    fn emit_for(
        &mut self,
        active: &ActiveUtterance,
        kind: &str,
        position: Option<TextPosition>,
        reason: Option<&str>,
        message: Option<String>,
    ) {
        let sequence = active.next_sequence;
        self.emit(
            active.logical_id.clone(),
            sequence,
            kind,
            position,
            reason,
            message,
        );
    }

    fn emit_active(
        &mut self,
        kind: &str,
        position: Option<TextPosition>,
        reason: Option<&str>,
        message: Option<String>,
    ) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let logical_id = active.logical_id.clone();
        let sequence = active.next_sequence;
        active.next_sequence = active.next_sequence.saturating_add(1);
        self.emit(logical_id, sequence, kind, position, reason, message);
    }

    fn emit(
        &mut self,
        logical_id: UtteranceId,
        sequence: u64,
        kind: &str,
        position: Option<TextPosition>,
        reason: Option<&str>,
        message: Option<String>,
    ) {
        let notification = SpeechEventNotification {
            utterance_id: logical_id,
            sequence,
            event: SpeechEventPayload {
                kind: kind.to_owned(),
                position,
                reason: reason.map(str::to_owned),
                message,
                extensions: BTreeMap::new(),
            },
        };
        match serde_json::to_value(notification) {
            Ok(params) => self
                .notifications
                .push_back(ServerNotification::new("speech.event", params)),
            Err(error) => eprintln!("lector-tts: serialize speech event: {error}"),
        }
    }
}

fn resumable_suffix(text: &str, offset: usize) -> Option<&str> {
    (offset <= text.len() && text.is_char_boundary(offset)).then(|| &text[offset..])
}

fn native_lifecycle_with_failures(
    callbacks: bool,
    controller_markers: bool,
    reports_failure: bool,
) -> LifecycleCapabilities {
    if !callbacks {
        return LifecycleCapabilities::default();
    }
    let mut reasons = vec!["completed".to_owned(), "cancelled".to_owned()];
    if controller_markers || reports_failure {
        reasons.push("failed".to_owned());
    }
    let started = if controller_markers {
        DeliveryGuarantee::BestEffort
    } else {
        DeliveryGuarantee::Reliable
    };
    LifecycleCapabilities {
        started: EventCapability {
            delivery: started,
            ..Default::default()
        },
        terminal: TerminalCapability {
            delivery: DeliveryGuarantee::Reliable,
            distinguishes: reasons,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
fn native_lifecycle(callbacks: bool, controller_markers: bool) -> LifecycleCapabilities {
    native_lifecycle_with_failures(callbacks, controller_markers, false)
}

fn is_orator_backend(backend: Backends) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        backend == Backends::Orator
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = backend;
        false
    }
}

fn is_av_foundation_backend(backend: Backends) -> bool {
    #[cfg(target_vendor = "apple")]
    {
        backend == Backends::AvFoundation
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = backend;
        false
    }
}

fn native_capabilities(backend: Backends, features: Features) -> SpeechCapabilities {
    let sound_cues = cues::supported(backend, features);
    #[cfg(windows)]
    let controller_markers = backend == Backends::Nvda;
    #[cfg(not(windows))]
    let controller_markers = false;
    let is_orator = is_orator_backend(backend);
    let has_word_tracking = is_av_foundation_backend(backend) || is_orator;
    SpeechCapabilities {
        sound_cues,
        lifecycle: native_lifecycle_with_failures(
            features.utterance_callbacks,
            controller_markers,
            is_orator,
        ),
        progress: ProgressCapabilities {
            modes: if has_word_tracking && features.utterance_callbacks {
                vec![ProgressMode {
                    kind: "utf8ByteOffset".to_owned(),
                    granularity: vec!["word".to_owned()],
                    extensions: BTreeMap::new(),
                }]
            } else {
                Vec::new()
            },
            ..Default::default()
        },
        controls: ControlCapabilities {
            stop: if features.stop {
                if has_word_tracking {
                    StopSupport::Confirmed
                } else {
                    StopSupport::BestEffort
                }
            } else {
                StopSupport::Unsupported
            },
            pause_resume: if has_word_tracking && features.stop && features.utterance_callbacks {
                PauseResumeSupport::RestartFromWord
            } else {
                PauseResumeSupport::Unsupported
            },
            ..Default::default()
        },
        settings: SettingCapabilities {
            rate: if features.rate {
                SettingSupport::ReadWrite
            } else {
                SettingSupport::Unsupported
            },
            pitch: if features.pitch {
                SettingSupport::ReadWrite
            } else {
                SettingSupport::Unsupported
            },
            volume: if features.volume {
                SettingSupport::ReadWrite
            } else {
                SettingSupport::Unsupported
            },
            ..Default::default()
        },
        voices: VoiceCapabilities {
            list: features.voice,
            current: features.get_voice,
            select: features.voice,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn classify_backend_attempt<T>(
    result: std::result::Result<T, TtsError>,
) -> Result<BackendAttempt<T>, RpcError> {
    match result {
        Ok(value) => Ok(BackendAttempt::Completed(value)),
        Err(error @ TtsError::BackendUnavailable(_)) => {
            Ok(BackendAttempt::Unavailable(error.to_string()))
        }
        Err(error) => Err(RpcError::internal_error(error.to_string())),
    }
}

fn voice_info(voice: &Voice) -> VoiceInfo {
    VoiceInfo {
        id: voice.id().to_owned(),
        name: voice.name().to_owned(),
        language: voice.language().to_string(),
        gender: voice.gender().map(|gender| match gender {
            Gender::Male => "male".to_owned(),
            Gender::Female => "female".to_owned(),
        }),
        extensions: BTreeMap::new(),
    }
}

fn select_voice(tts: &Tts, voice_id: &str) -> Result<VoiceInfo> {
    let voice = tts
        .voices()
        .map_err(|error| anyhow::anyhow!(error))?
        .into_iter()
        .find(|voice| voice.id() == voice_id)
        .ok_or_else(|| anyhow::anyhow!("voice not found: {voice_id}"))?;
    tts.set_voice(&voice)
        .map_err(|error| anyhow::anyhow!(error))?;
    Ok(voice_info(&voice))
}

fn install_native_callbacks(
    tts: &Tts,
    events: &mpsc::Sender<NativeEvent>,
    wake: &Wake,
    supported: bool,
    event_log: Option<SpeechEventLog>,
) -> std::result::Result<(), TtsError> {
    if !supported {
        return Ok(());
    }
    let send = {
        let events = events.clone();
        let wake = wake.clone();
        move |event| {
            if events.send(event).is_ok() {
                wake.notify();
            }
        }
    };
    let started = send.clone();
    tts.on_utterance_begin(move |id| {
        if let Some(log) = &event_log {
            write_speech_event(log, "begin");
        }
        started(NativeEvent::Started(id));
    })?;
    let completed = send.clone();
    tts.on_utterance_end(move |id| completed(NativeEvent::Completed(id)))?;
    let cancelled = send.clone();
    tts.on_utterance_stop(move |id| cancelled(NativeEvent::Cancelled(id)))?;
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        let failed = send.clone();
        tts.on_utterance_failure(move |id| failed(NativeEvent::Failed(id)))?;
    }
    #[cfg(any(target_vendor = "apple", target_os = "linux", windows))]
    {
        tts.on_utterance_range(move |id, start, length| {
            send(NativeEvent::Range { id, start, length });
        })?;
    }
    Ok(())
}

fn handle_request(request: Request, state: &mut State<'_>) -> Result<Value, RpcError> {
    log_request(&request, state)?;
    if request.method == "initialize" && state.initialized {
        return Err(RpcError::invalid_request(
            "speech server is already initialized",
        ));
    }
    if let Some(result) = crate::server::handle_protocol_request(
        &request,
        "lector-tts",
        env!("CARGO_PKG_VERSION"),
        Some(&state.backend_info),
        &state.capabilities,
    ) {
        if request.method == "initialize"
            && let Ok(value) = &result
        {
            let initialized: InitializeResult = serde_json::from_value(value.clone())
                .map_err(|error| RpcError::internal_error(error.to_string()))?;
            state.capabilities = initialized.capabilities;
            state.protocol = Some(initialized.protocol);
            state.initialized = true;
        }
        return result;
    }
    if request.method.starts_with("speech.") && !state.initialized {
        return Err(RpcError::invalid_request(
            "speech server is not initialized",
        ));
    }
    match request.method.as_str() {
        "speech.speak" => {
            let params: SpeakParams = params(request.params)?;
            state.speak(params)?;
            value(AcceptedResult { accepted: true })
        }
        "speech.playStatusCue" => Ok(json!({ "played": state.play_status_cue()? })),
        "speech.stop" => {
            let params: UtteranceParams = params(request.params)?;
            state.stop(&params.utterance_id)?;
            value(AcceptedResult { accepted: true })
        }
        "speech.pause" => {
            let params: UtteranceParams = params(request.params)?;
            value(state.pause(&params.utterance_id)?)
        }
        "speech.resume" => {
            let params: UtteranceParams = params(request.params)?;
            state.resume(&params.utterance_id)?;
            value(AcceptedResult { accepted: true })
        }
        "speech.getRate" => value(state.current_rate()?),
        "speech.setRate" => {
            let rate = params::<RateParams>(request.params)?.rate;
            value(state.set_rate(rate)?)
        }
        "speech.getPitch" => value(state.current_pitch()?),
        "speech.setPitch" => {
            let pitch = params::<PitchParams>(request.params)?.pitch;
            value(state.set_pitch(pitch)?)
        }
        "speech.getVolume" => value(state.current_volume()?),
        "speech.setVolume" => {
            let volume = params::<VolumeParams>(request.params)?.volume;
            value(state.set_volume(volume)?)
        }
        "speech.listVoices" => value(state.voices()?),
        "speech.getVoice" => value(state.current_voice()?),
        "speech.setVoice" => {
            let params: SetVoiceParams = params(request.params)?;
            if params.voice_id.is_empty() {
                return Err(RpcError::invalid_params("voiceId must not be empty"));
            }
            value(state.set_voice(&params.voice_id)?)
        }
        _ => Err(RpcError::method_not_found(request.method)),
    }
}

fn params<T: DeserializeOwned>(value: Option<Value>) -> Result<T, RpcError> {
    serde_json::from_value(value.ok_or_else(|| RpcError::invalid_params("missing params"))?)
        .map_err(|error| RpcError::invalid_params(error.to_string()))
}

fn value<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|error| RpcError::internal_error(error.to_string()))
}

fn log_request(request: &Request, state: &mut State<'_>) -> Result<(), RpcError> {
    let Some(log) = &mut state.rpc_log else {
        return Ok(());
    };
    let time_unix_us = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
    )
    .unwrap_or(u64::MAX);
    serde_json::to_writer(
        &mut *log,
        &json!({
            "time_unix_us": time_unix_us,
            "id": request.id,
            "method": &request.method,
            "params": &request.params,
        }),
    )
    .map_err(|error| RpcError::internal_error(format!("write speech RPC log: {error}")))?;
    writeln!(log)
        .and_then(|()| log.flush())
        .map_err(|error| RpcError::internal_error(format!("write speech RPC log: {error}")))
}

/// Ensure a native speech host cannot survive an abruptly terminated Lector.
fn configure_test_observation(tts: &Tts) -> Result<Option<SpeechEventLog>> {
    if std::env::var_os("LECTOR_SPEECH_TEST_MUTE").is_some() && tts.supported_features().volume {
        tts.set_volume(0.0)
            .map_err(|error| anyhow::anyhow!(error))?;
    }
    if let Some(path) = std::env::var_os("LECTOR_SPEECH_EVENT_LOG") {
        let log: SpeechEventLog = Arc::new(Mutex::new(
            OpenOptions::new().create(true).append(true).open(path)?,
        ));
        return Ok(Some(log));
    }
    Ok(None)
}

fn write_speech_event(log: &Mutex<File>, event: &str) {
    let Ok(mut log) = log.lock() else {
        return;
    };
    let time_unix_us = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
    )
    .unwrap_or(u64::MAX);
    if serde_json::to_writer(
        &mut *log,
        &json!({"time_unix_us": time_unix_us, "event": event}),
    )
    .is_ok()
    {
        let _ = writeln!(log).and_then(|()| log.flush());
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackendAttempt, RateScale, classify_backend_attempt, native_capabilities, resumable_suffix,
    };
    use crate::{Error, Features, protocol::SettingSupport};

    #[test]
    fn resume_suffix_starts_at_the_reported_utf8_word_boundary() {
        assert_eq!(resumable_suffix("héllo world", 7), Some("world"));
        assert_eq!(resumable_suffix("héllo world", 2), None);
        assert_eq!(resumable_suffix("héllo world", 99), None);
    }

    #[test]
    fn normalized_rate_scale_anchors_both_extremes_and_backend_normal() {
        let scale = RateScale::new(0.1, 0.5, 2.0).expect("valid backend rate domain");
        for (normalized, native) in [(0.0, 0.1), (50.0, 0.5), (100.0, 2.0)] {
            assert!((scale.to_native(normalized) - native).abs() < f32::EPSILON);
            assert!((scale.normalize(native) - normalized).abs() < f32::EPSILON);
        }
        let native = scale.to_native(75.0);
        assert!((scale.normalize(native) - 75.0).abs() < 1.0e-5);
    }

    #[test]
    fn normalized_rate_scale_handles_endpoint_normal_and_rejects_invalid_domains() {
        let endpoint_normal = RateScale::new(1.0, 1.0, 2.0).expect("valid endpoint normal");
        assert!(endpoint_normal.normalize(1.0).abs() < f32::EPSILON);
        assert!((endpoint_normal.to_native(100.0) - 2.0).abs() < f32::EPSILON);
        assert!(RateScale::new(0.0, 1.0, f32::INFINITY).is_none());
        assert!(RateScale::new(2.0, 1.0, 0.0).is_none());
    }

    #[test]
    fn controller_starts_need_a_marker_but_terminal_events_do_not() {
        let lifecycle = super::native_lifecycle(true, true);
        assert_eq!(
            lifecycle.started.delivery,
            super::DeliveryGuarantee::BestEffort
        );
        assert!(lifecycle.terminal.delivery.is_reliable());
        assert!(
            lifecycle
                .terminal
                .distinguishes
                .iter()
                .any(|reason| reason == "failed")
        );
        assert_eq!(
            super::native_lifecycle(false, true),
            super::LifecycleCapabilities::default()
        );
    }

    #[test]
    fn native_capabilities_do_not_invent_settings_or_voice_controls() {
        let backend = crate::Backends::compiled()[0];
        let unsupported = native_capabilities(backend, Features::default());
        assert_eq!(unsupported.settings.rate, SettingSupport::Unsupported);
        assert_eq!(unsupported.settings.pitch, SettingSupport::Unsupported);
        assert_eq!(unsupported.settings.volume, SettingSupport::Unsupported);
        assert!(!unsupported.voices.list);
        assert!(!unsupported.voices.current);
        assert!(!unsupported.voices.select);

        let independent_voice_operations = native_capabilities(
            backend,
            Features {
                voice: true,
                get_voice: false,
                ..Features::default()
            },
        );
        assert!(independent_voice_operations.voices.list);
        assert!(!independent_voice_operations.voices.current);
        assert!(independent_voice_operations.voices.select);

        let configurable = native_capabilities(
            backend,
            Features {
                rate: true,
                pitch: true,
                volume: true,
                get_voice: true,
                ..Features::default()
            },
        );
        assert_eq!(configurable.settings.rate, SettingSupport::ReadWrite);
        assert_eq!(configurable.settings.pitch, SettingSupport::ReadWrite);
        assert_eq!(configurable.settings.volume, SettingSupport::ReadWrite);
        assert!(!configurable.voices.list);
        assert!(configurable.voices.current);
        assert!(!configurable.voices.select);
    }

    #[test]
    fn transient_backend_absence_is_not_a_host_transport_failure() {
        let unavailable = classify_backend_attempt::<()>(Err(Error::BackendUnavailable(
            "external service stopped",
        )))
        .expect("transient absence remains an ordinary host result");
        assert!(matches!(unavailable, BackendAttempt::Unavailable(_)));

        let failure = classify_backend_attempt::<()>(Err(Error::OperationFailed("speak")))
            .expect_err("a real backend failure remains an RPC error");
        assert_eq!(failure.code, -32603);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn orator_is_compiled_as_fallback_and_advertises_full_capabilities() {
        let compiled = crate::Backends::compiled();
        assert_eq!(compiled.last(), Some(&crate::Backends::Orator));
        assert!(compiled.len() >= 2);

        let tts = crate::Tts::new(crate::Backends::Orator).expect("construct Orator");
        let caps = native_capabilities(crate::Backends::Orator, tts.supported_features());
        assert!(caps.sound_cues);
        assert!(caps.lifecycle.started.delivery.is_reliable());
        assert!(caps.lifecycle.terminal.delivery.is_reliable());
        assert!(
            caps.lifecycle
                .terminal
                .distinguishes
                .iter()
                .any(|reason| reason == "failed")
        );
        assert_eq!(caps.progress.modes.len(), 1);
        assert_eq!(caps.progress.modes[0].kind, "utf8ByteOffset");
        assert_eq!(caps.progress.modes[0].granularity, vec!["word"]);
        assert_eq!(caps.controls.stop, super::StopSupport::Confirmed);
        assert_eq!(
            caps.controls.pause_resume,
            super::PauseResumeSupport::RestartFromWord
        );
        assert_eq!(caps.settings.rate, SettingSupport::ReadWrite);
        assert_eq!(caps.settings.pitch, SettingSupport::ReadWrite);
        assert_eq!(caps.settings.volume, SettingSupport::ReadWrite);
        assert!(caps.voices.list && caps.voices.current && caps.voices.select);
    }
}
