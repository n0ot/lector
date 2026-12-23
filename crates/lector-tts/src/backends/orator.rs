//! Built-in Orator speech synthesizer backend.
//!
//! Statically links Orator's pure-Zig C ABI and streams 24 kHz mono PCM with
//! exact UTF-8 byte-offset word progress, synchronized sound cues, instant
//! cancellation, and cross-platform playback on macOS, Windows, and Linux.

mod audio;
mod ffi;
mod mixer;

use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

use hound::{SampleFormat, WavSpec, WavWriter};
use parking_lot::Mutex;
use tracing::{instrument, warn};

use crate::{
    Backend, Callbacks, Error, Features, SynthesizedAudio, UtteranceId, Voice,
    protocol::{SoundCue, SoundCueAt},
};

use self::{
    audio::{AudioOutput, PcmSink, platform_output},
    ffi::{
        Bounds, OratorHandle, OratorStream, Params, PlaybackMark, StreamCancelHandle, StreamChunk,
    },
    mixer::{CueBank24k, ORATOR_SAMPLE_RATE, StreamMixer, WordTracker},
};

static NEXT_UTTERANCE_ID: AtomicU64 = AtomicU64::new(1);

const FIRST_STREAM_CHUNK_SAMPLES: usize = 1024;
const STREAM_CHUNK_SAMPLES: usize = 2048;
const MAX_PUMP_CHUNKS_PER_STEP: usize = 16;
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(5);
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);

struct SharedBounds {
    rate: Bounds,
    pitch: Bounds,
    volume: Bounds,
}

struct ActiveCancel {
    cancelled: AtomicBool,
    stream: Mutex<Option<StreamCancelHandle>>,
}

impl ActiveCancel {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            stream: Mutex::new(None),
        }
    }

    fn set_stream(&self, handle: StreamCancelHandle) {
        let mut slot = self.stream.lock();
        if self.cancelled.load(Ordering::Acquire) {
            handle.cancel();
        } else {
            *slot = Some(handle);
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(handle) = self.stream.lock().as_ref() {
            handle.cancel();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

struct OratorState {
    handle: OratorHandle,
    params: Params,
    voice_id: String,
    pending_utterances: usize,
    paused: bool,
    active_cancel: Option<Arc<ActiveCancel>>,
}

struct QueuedUtterance {
    id: UtteranceId,
    text: String,
    cues: Vec<SoundCueAt>,
    params: Params,
    voice_id: String,
    cancel: Arc<ActiveCancel>,
}

enum WorkerCommand {
    Speak(QueuedUtterance),
    PlayStatusCue {
        volume: f32,
        reply: Sender<Result<bool, Error>>,
    },
    Stop(Sender<()>),
    Pause(Sender<Result<(), Error>>),
    Resume(Sender<Result<(), Error>>),
    Shutdown,
}

struct WorkerShutdown {
    state: Arc<Mutex<OratorState>>,
    commands: Sender<WorkerCommand>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for WorkerShutdown {
    fn drop(&mut self) {
        if let Some(cancel) = self.state.lock().active_cancel.clone() {
            cancel.cancel();
        }
        let _ = self.commands.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.thread.lock().take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Orator {
    state: Arc<Mutex<OratorState>>,
    bounds: Arc<SharedBounds>,
    callbacks: Arc<Mutex<Callbacks>>,
    commands: Sender<WorkerCommand>,
    _shutdown: Arc<WorkerShutdown>,
}

impl Orator {
    pub(crate) const NAME: &str = "Orator";

    /// Always available on supported desktop targets: Orator is statically linked.
    #[instrument(level = "debug", ret)]
    pub(crate) fn is_available() -> bool {
        true
    }

    #[instrument(level = "info", skip(callbacks), err)]
    pub(crate) fn new(callbacks: Arc<Mutex<Callbacks>>) -> Result<Self, Error> {
        Self::with_output_factory(callbacks, Box::new(platform_output))
    }

    fn with_output_factory(
        callbacks: Arc<Mutex<Callbacks>>,
        output_factory: Box<dyn FnOnce() -> Box<dyn AudioOutput> + Send>,
    ) -> Result<Self, Error> {
        let handle = OratorHandle::open()?;
        let worker_handle = OratorHandle::open()?;
        let params = handle.get_params()?;
        let voice_id = handle
            .voice()?
            .map_or_else(|| "cedar".to_owned(), |voice| voice.id);
        let cues = Arc::new(CueBank24k::new()?);
        let bounds = Arc::new(SharedBounds {
            rate: OratorHandle::rate_bounds(),
            pitch: OratorHandle::pitch_bounds(),
            volume: OratorHandle::volume_bounds(),
        });
        let state = Arc::new(Mutex::new(OratorState {
            handle,
            params,
            voice_id,
            pending_utterances: 0,
            paused: false,
            active_cancel: None,
        }));
        let (commands, receiver) = mpsc::channel();
        let worker_state = Arc::clone(&state);
        let worker_callbacks = Arc::clone(&callbacks);
        let worker_thread = thread::Builder::new()
            .name("lector-orator-audio".to_owned())
            .spawn(move || {
                let output = output_factory();
                run_worker(
                    worker_handle,
                    cues,
                    output,
                    worker_state,
                    worker_callbacks,
                    &receiver,
                );
            })?;
        let shutdown = Arc::new(WorkerShutdown {
            state: Arc::clone(&state),
            commands: commands.clone(),
            thread: Mutex::new(Some(worker_thread)),
        });
        Ok(Self {
            state,
            bounds,
            callbacks,
            commands,
            _shutdown: shutdown,
        })
    }

    fn enqueue(
        &mut self,
        text: &str,
        cues: &[SoundCueAt],
        interrupt: bool,
    ) -> Result<UtteranceId, Error> {
        if interrupt {
            self.stop()?;
        }
        let id = UtteranceId::Orator(NEXT_UTTERANCE_ID.fetch_add(1, Ordering::Relaxed));
        let cancel = Arc::new(ActiveCancel::new());
        let (params, voice_id) = {
            let mut state = self.state.lock();
            state.pending_utterances = state.pending_utterances.saturating_add(1);
            if state.active_cancel.is_none() {
                state.active_cancel = Some(Arc::clone(&cancel));
            }
            (state.params, state.voice_id.clone())
        };
        let utterance = QueuedUtterance {
            id,
            text: text.to_owned(),
            cues: cues.to_vec(),
            params,
            voice_id,
            cancel,
        };
        if self.commands.send(WorkerCommand::Speak(utterance)).is_err() {
            finish_utterances(&self.state, 1);
            return Err(Error::BackendUnavailable("Orator audio worker stopped"));
        }
        Ok(id)
    }
}

impl Backend for Orator {
    #[instrument(level = "trace", skip(self))]
    fn supported_features(&self) -> Features {
        Features {
            stop: true,
            pause: true,
            rate: true,
            pitch: true,
            volume: true,
            is_speaking: true,
            voice: true,
            get_voice: true,
            utterance_callbacks: true,
            synthesis: true,
            sound_cues: true,
        }
    }

    #[instrument(level = "debug", skip(self), err)]
    fn speak(&mut self, text: &str, interrupt: bool) -> Result<Option<UtteranceId>, Error> {
        self.enqueue(text, &[], interrupt).map(Some)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn speak_with_cues(
        &mut self,
        text: &str,
        cues: &[SoundCueAt],
    ) -> Result<Option<UtteranceId>, Error> {
        self.enqueue(text, cues, false).map(Some)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn play_status_cue(&mut self) -> Result<bool, Error> {
        let volume = self.state.lock().params.volume;
        let (reply, rx) = mpsc::channel();
        self.commands
            .send(WorkerCommand::PlayStatusCue { volume, reply })
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?;
        rx.recv()
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?
    }

    #[instrument(level = "debug", skip(self), err)]
    fn synthesize(&mut self, text: &str) -> Result<SynthesizedAudio, Error> {
        let id = UtteranceId::Orator(NEXT_UTTERANCE_ID.fetch_add(1, Ordering::Relaxed));
        self.callbacks.lock().synthesis_begin(id);
        let (sample_rate, pcm) = {
            let mut state = self.state.lock();
            let params = state.params;
            let sample_rate = state.handle.sample_rate();
            let pcm = state.handle.synthesize(text, Some(params))?;
            (sample_rate, pcm)
        };
        let wav = encode_wav(sample_rate, &pcm)?;
        let audio = SynthesizedAudio::from_wav(wav)?;
        self.callbacks.lock().synthesis_complete(id);
        Ok(audio)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn stop(&mut self) -> Result<(), Error> {
        if let Some(cancel) = self.state.lock().active_cancel.clone() {
            cancel.cancel();
        }
        let (ack_tx, ack_rx) = mpsc::channel();
        self.commands
            .send(WorkerCommand::Stop(ack_tx))
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?;
        ack_rx
            .recv()
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?;
        Ok(())
    }

    #[instrument(level = "debug", skip(self), err)]
    fn pause(&mut self) -> Result<(), Error> {
        let (reply, rx) = mpsc::channel();
        self.commands
            .send(WorkerCommand::Pause(reply))
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?;
        rx.recv()
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?
    }

    #[instrument(level = "debug", skip(self), err)]
    fn resume(&mut self) -> Result<(), Error> {
        let (reply, rx) = mpsc::channel();
        self.commands
            .send(WorkerCommand::Resume(reply))
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?;
        rx.recv()
            .map_err(|_| Error::BackendUnavailable("Orator audio worker stopped"))?
    }

    #[instrument(level = "trace", skip(self), err, ret)]
    fn is_paused(&self) -> Result<bool, Error> {
        Ok(self.state.lock().paused)
    }

    #[instrument(level = "trace", skip(self))]
    fn min_rate(&self) -> f32 {
        self.bounds.rate.min
    }

    #[instrument(level = "trace", skip(self))]
    fn max_rate(&self) -> f32 {
        self.bounds.rate.max
    }

    #[instrument(level = "trace", skip(self))]
    fn normal_rate(&self) -> f32 {
        self.bounds.rate.normal
    }

    #[instrument(level = "debug", skip(self), err, ret)]
    fn get_rate(&self) -> Result<f32, Error> {
        Ok(self.state.lock().params.rate)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn set_rate(&mut self, rate: f32) -> Result<(), Error> {
        let mut state = self.state.lock();
        let next = Params {
            rate,
            ..state.params
        };
        state.handle.set_params(next)?;
        state.params = next;
        Ok(())
    }

    #[instrument(level = "trace", skip(self))]
    fn min_pitch(&self) -> f32 {
        self.bounds.pitch.min
    }

    #[instrument(level = "trace", skip(self))]
    fn max_pitch(&self) -> f32 {
        self.bounds.pitch.max
    }

    #[instrument(level = "trace", skip(self))]
    fn normal_pitch(&self) -> f32 {
        self.bounds.pitch.normal
    }

    #[instrument(level = "debug", skip(self), err, ret)]
    fn get_pitch(&self) -> Result<f32, Error> {
        Ok(self.state.lock().params.pitch)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn set_pitch(&mut self, pitch: f32) -> Result<(), Error> {
        let mut state = self.state.lock();
        let next = Params {
            pitch,
            ..state.params
        };
        state.handle.set_params(next)?;
        state.params = next;
        Ok(())
    }

    #[instrument(level = "trace", skip(self))]
    fn min_volume(&self) -> f32 {
        self.bounds.volume.min
    }

    #[instrument(level = "trace", skip(self))]
    fn max_volume(&self) -> f32 {
        self.bounds.volume.max
    }

    #[instrument(level = "trace", skip(self))]
    fn normal_volume(&self) -> f32 {
        self.bounds.volume.normal
    }

    #[instrument(level = "debug", skip(self), err, ret)]
    fn get_volume(&self) -> Result<f32, Error> {
        Ok(self.state.lock().params.volume)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn set_volume(&mut self, volume: f32) -> Result<(), Error> {
        let mut state = self.state.lock();
        let next = Params {
            volume,
            ..state.params
        };
        state.handle.set_params(next)?;
        state.params = next;
        Ok(())
    }

    #[instrument(level = "trace", skip(self), err, ret)]
    fn is_speaking(&self) -> Result<bool, Error> {
        Ok(self.state.lock().pending_utterances > 0)
    }

    #[instrument(level = "debug", skip(self), err)]
    fn voices(&self) -> Result<Vec<Voice>, Error> {
        self.state.lock().handle.voices()
    }

    #[instrument(level = "debug", skip(self), err, ret)]
    fn voice(&self) -> Result<Option<Voice>, Error> {
        self.state.lock().handle.voice()
    }

    #[instrument(level = "debug", skip(self), err)]
    fn set_voice(&mut self, voice: &Voice) -> Result<(), Error> {
        let mut state = self.state.lock();
        state.handle.set_voice(&voice.id)?;
        state.voice_id.clone_from(&voice.id);
        Ok(())
    }
}

enum PlaybackSource {
    Stream {
        stream: OratorStream,
        mixer: StreamMixer,
        emitted_samples: usize,
        speech_eof: bool,
    },
    StandaloneDone,
}

struct ActivePlayback {
    id: UtteranceId,
    cancel: Arc<ActiveCancel>,
    sink: Box<dyn PcmSink>,
    source: PlaybackSource,
    tracker: WordTracker,
    pending_pcm: Vec<i16>,
    pending_pos: usize,
    total_emitted: u64,
    source_eof: bool,
    finish_notified: bool,
    paused: bool,
}

#[allow(clippy::needless_pass_by_value)]
fn run_worker(
    mut handle: OratorHandle,
    cues: Arc<CueBank24k>,
    mut output: Box<dyn AudioOutput>,
    state: Arc<Mutex<OratorState>>,
    callbacks: Arc<Mutex<Callbacks>>,
    commands: &Receiver<WorkerCommand>,
) {
    let mut queue: VecDeque<QueuedUtterance> = VecDeque::new();
    let mut active: Option<ActivePlayback> = None;
    let mut current_voice = handle
        .voice()
        .ok()
        .flatten()
        .map_or_else(|| "cedar".to_owned(), |v| v.id);

    loop {
        let mut just_started = false;
        if active.is_none()
            && let Some(next) = queue.pop_front()
        {
            active = start_utterance(
                next,
                &mut handle,
                &mut current_voice,
                &cues,
                &mut *output,
                &state,
                &callbacks,
            );
            if active.is_some() {
                just_started = true;
            } else {
                finish_utterances(&state, 1);
            }
        }

        let Some(pending_commands) = poll_worker_commands(commands, just_started, active.is_some())
        else {
            break;
        };

        let mut shutdown = false;
        for cmd in pending_commands {
            if handle_worker_command(
                cmd,
                &mut active,
                &mut queue,
                &cues,
                &mut *output,
                &state,
                &callbacks,
            ) {
                shutdown = true;
            }
        }
        if shutdown {
            break;
        }

        if let Some(mut playback) = active.take() {
            if playback.cancel.is_cancelled() {
                let _ = playback.sink.stop();
                callbacks.lock().utterance_stop(playback.id);
                finish_utterances(&state, 1);
            } else if playback.paused {
                active = Some(playback);
            } else {
                match step_playback(&mut playback, &callbacks) {
                    PlaybackStep::Continue => {
                        active = Some(playback);
                    }
                    PlaybackStep::Completed => {
                        callbacks.lock().utterance_end(playback.id);
                        finish_utterances(&state, 1);
                    }
                    PlaybackStep::Cancelled => {
                        let _ = playback.sink.stop();
                        callbacks.lock().utterance_stop(playback.id);
                        finish_utterances(&state, 1);
                    }
                    PlaybackStep::Failed(error) => {
                        warn!(%error, "Orator playback failed");
                        let _ = playback.sink.stop();
                        callbacks.lock().utterance_failure(playback.id);
                        finish_utterances(&state, 1);
                    }
                }
            }
        } else {
            output.idle();
        }
    }
}

fn poll_worker_commands(
    commands: &Receiver<WorkerCommand>,
    just_started: bool,
    has_active: bool,
) -> Option<Vec<WorkerCommand>> {
    let first = if just_started {
        match commands.try_recv() {
            Ok(cmd) => Some(cmd),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => return None,
        }
    } else {
        let timeout = if has_active {
            WORKER_POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        };
        match commands.recv_timeout(timeout) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    };
    let mut pending = Vec::new();
    if let Some(cmd) = first {
        pending.push(cmd);
    }
    while let Ok(cmd) = commands.try_recv() {
        pending.push(cmd);
    }
    Some(pending)
}

fn handle_worker_command(
    cmd: WorkerCommand,
    active: &mut Option<ActivePlayback>,
    queue: &mut VecDeque<QueuedUtterance>,
    cues: &CueBank24k,
    output: &mut dyn AudioOutput,
    state: &Mutex<OratorState>,
    callbacks: &Mutex<Callbacks>,
) -> bool {
    match cmd {
        WorkerCommand::Speak(utterance) => {
            queue.push_back(utterance);
        }
        WorkerCommand::PlayStatusCue { volume, reply } => {
            let result = cues
                .render_standalone(
                    &[SoundCueAt {
                        cue: SoundCue::ProgramStatus,
                        offset: 0,
                    }],
                    volume,
                )
                .and_then(|pcm| output.play_status_cue(&pcm))
                .map(|()| true);
            let _ = reply.send(result);
        }
        WorkerCommand::Stop(ack) => {
            stop_all(active, queue, state, callbacks);
            let _ = ack.send(());
        }
        WorkerCommand::Pause(reply) => {
            let result = if let Some(playback) = active {
                if playback.paused {
                    Ok(())
                } else {
                    let res = playback.sink.pause();
                    if res.is_ok() {
                        playback.paused = true;
                        state.lock().paused = true;
                        callbacks.lock().utterance_pause(playback.id);
                    }
                    res
                }
            } else {
                Ok(())
            };
            let _ = reply.send(result);
        }
        WorkerCommand::Resume(reply) => {
            let result = if let Some(playback) = active {
                if playback.paused {
                    let res = playback.sink.resume();
                    if res.is_ok() {
                        playback.paused = false;
                        state.lock().paused = false;
                        callbacks.lock().utterance_resume(playback.id);
                    }
                    res
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
            let _ = reply.send(result);
        }
        WorkerCommand::Shutdown => {
            stop_all(active, queue, state, callbacks);
            return true;
        }
    }
    false
}

fn finish_utterances(state: &Mutex<OratorState>, count: usize) {
    let mut guard = state.lock();
    guard.pending_utterances = guard.pending_utterances.saturating_sub(count);
    if guard.pending_utterances == 0 {
        guard.paused = false;
        guard.active_cancel = None;
    }
}

fn stop_all(
    active: &mut Option<ActivePlayback>,
    queue: &mut VecDeque<QueuedUtterance>,
    state: &Mutex<OratorState>,
    callbacks: &Mutex<Callbacks>,
) {
    let mut stopped_ids = Vec::new();
    if let Some(mut playback) = active.take() {
        playback.cancel.cancel();
        let _ = playback.sink.stop();
        stopped_ids.push(playback.id);
    }
    while let Some(queued) = queue.pop_front() {
        queued.cancel.cancel();
        stopped_ids.push(queued.id);
    }
    finish_utterances(state, stopped_ids.len());
    if !stopped_ids.is_empty() {
        let mut cb = callbacks.lock();
        for id in stopped_ids {
            cb.utterance_stop(id);
        }
    }
}

fn start_utterance(
    utterance: QueuedUtterance,
    handle: &mut OratorHandle,
    current_voice: &mut String,
    cues: &Arc<CueBank24k>,
    output: &mut dyn AudioOutput,
    state: &Mutex<OratorState>,
    callbacks: &Mutex<Callbacks>,
) -> Option<ActivePlayback> {
    if utterance.cancel.is_cancelled() {
        callbacks.lock().utterance_stop(utterance.id);
        return None;
    }
    {
        let mut guard = state.lock();
        guard.paused = false;
        guard.active_cancel = Some(Arc::clone(&utterance.cancel));
    }

    if utterance.text.is_empty() && utterance.cues.is_empty() {
        let mut cb = callbacks.lock();
        cb.utterance_begin(utterance.id);
        cb.utterance_end(utterance.id);
        return None;
    }

    let mut sink = match output.open_stream() {
        Ok(sink) => sink,
        Err(error) => {
            warn!(%error, "Failed to open Orator audio stream");
            callbacks.lock().utterance_failure(utterance.id);
            return None;
        }
    };

    if utterance.text.is_empty() {
        let pcm = match cues.render_standalone(&utterance.cues, utterance.params.volume) {
            Ok(pcm) => pcm,
            Err(error) => {
                warn!(%error, "Failed to render Orator standalone cue");
                let _ = sink.stop();
                callbacks.lock().utterance_failure(utterance.id);
                return None;
            }
        };
        let total = pcm.len() as u64;
        callbacks.lock().utterance_begin(utterance.id);
        let finish_notified = if total == 0 {
            let _ = sink.finish_writing();
            true
        } else {
            false
        };
        return Some(ActivePlayback {
            id: utterance.id,
            cancel: utterance.cancel,
            sink,
            source: PlaybackSource::StandaloneDone,
            tracker: WordTracker::new(""),
            pending_pcm: pcm,
            pending_pos: 0,
            total_emitted: total,
            source_eof: true,
            finish_notified,
            paused: false,
        });
    }

    if *current_voice != utterance.voice_id {
        if let Err(error) = handle.set_voice(&utterance.voice_id) {
            warn!(%error, voice = %utterance.voice_id, "Failed to switch Orator worker voice");
            let _ = sink.stop();
            callbacks.lock().utterance_failure(utterance.id);
            return None;
        }
        *current_voice = utterance.voice_id;
    }

    let stream = match handle.start_stream_indexed(&utterance.text, Some(utterance.params)) {
        Ok(stream) => stream,
        Err(error) => {
            warn!(%error, "Failed to start Orator synthesis stream");
            let _ = sink.stop();
            callbacks.lock().utterance_failure(utterance.id);
            return None;
        }
    };
    utterance.cancel.set_stream(stream.cancel_handle());
    let mixer = StreamMixer::new(Arc::clone(cues), &utterance.cues, utterance.params.volume);
    let tracker = WordTracker::new(&utterance.text);

    callbacks.lock().utterance_begin(utterance.id);
    Some(ActivePlayback {
        id: utterance.id,
        cancel: utterance.cancel,
        sink,
        source: PlaybackSource::Stream {
            stream,
            mixer,
            emitted_samples: 0,
            speech_eof: false,
        },
        tracker,
        pending_pcm: Vec::new(),
        pending_pos: 0,
        total_emitted: 0,
        source_eof: false,
        finish_notified: false,
        paused: false,
    })
}

enum PlaybackStep {
    Continue,
    Completed,
    Cancelled,
    Failed(Error),
}

fn step_playback(playback: &mut ActivePlayback, callbacks: &Mutex<Callbacks>) -> PlaybackStep {
    if let Some(early) = pump_playback_pcm(playback) {
        return early;
    }

    if playback.source_eof
        && playback.pending_pos >= playback.pending_pcm.len()
        && !playback.finish_notified
    {
        if let Err(error) = playback.sink.finish_writing() {
            return PlaybackStep::Failed(error);
        }
        playback.finish_notified = true;
    }

    // Advance word-range callbacks from the hardware playback clock.
    match playback.sink.played_samples() {
        Ok(played) => {
            emit_word_progress(playback, played, callbacks);
        }
        Err(error) => return PlaybackStep::Failed(error),
    }

    if playback.source_eof && playback.pending_pos >= playback.pending_pcm.len() {
        match playback.sink.is_drained() {
            Ok(true) => {
                emit_word_progress(playback, playback.total_emitted, callbacks);
                return PlaybackStep::Completed;
            }
            Ok(false) => {}
            Err(error) => return PlaybackStep::Failed(error),
        }
    }

    PlaybackStep::Continue
}

fn pump_playback_pcm(playback: &mut ActivePlayback) -> Option<PlaybackStep> {
    for _ in 0..MAX_PUMP_CHUNKS_PER_STEP {
        if playback.cancel.is_cancelled() {
            return Some(PlaybackStep::Cancelled);
        }

        if playback.pending_pos >= playback.pending_pcm.len()
            && !playback.source_eof
            && let Some(early) = pull_next_chunk(playback)
        {
            return Some(early);
        }

        if playback.pending_pos < playback.pending_pcm.len() {
            match playback
                .sink
                .write(&playback.pending_pcm[playback.pending_pos..])
            {
                Ok(0) => break,
                Ok(written) => {
                    playback.pending_pos += written;
                    if playback.pending_pos >= playback.pending_pcm.len() {
                        playback.pending_pcm.clear();
                        playback.pending_pos = 0;
                    }
                }
                Err(error) => return Some(PlaybackStep::Failed(error)),
            }
        } else if playback.source_eof {
            break;
        }
    }
    None
}

fn pull_next_chunk(playback: &mut ActivePlayback) -> Option<PlaybackStep> {
    playback.pending_pcm.clear();
    playback.pending_pos = 0;
    let PlaybackSource::Stream {
        stream,
        mixer,
        emitted_samples,
        speech_eof,
    } = &mut playback.source
    else {
        return None;
    };

    let chunk_size = if *emitted_samples == 0 {
        FIRST_STREAM_CHUNK_SAMPLES
    } else {
        STREAM_CHUNK_SAMPLES
    };
    if !*speech_eof {
        let mut chunk = vec![0i16; chunk_size];
        let mut marks: Vec<PlaybackMark> = Vec::new();
        match stream.next_chunk(&mut chunk, &mut marks) {
            Ok(StreamChunk::Samples(n)) => {
                if let Err(error) = mixer.mix_chunk(*emitted_samples, &mut chunk[..n], &marks) {
                    return Some(PlaybackStep::Failed(error));
                }
                playback.tracker.push_marks(&marks);
                *emitted_samples = emitted_samples.saturating_add(n);
                playback.total_emitted = *emitted_samples as u64;
                chunk.truncate(n);
                playback.pending_pcm = chunk;
            }
            Ok(StreamChunk::Eof) => {
                *speech_eof = true;
            }
            Ok(StreamChunk::Cancelled) => return Some(PlaybackStep::Cancelled),
            Err(error) => return Some(PlaybackStep::Failed(error)),
        }
    }
    if *speech_eof && playback.pending_pcm.is_empty() {
        let mut chunk = vec![0i16; STREAM_CHUNK_SAMPLES];
        match mixer.drain_tail(*emitted_samples, &mut chunk) {
            Ok(0) => {
                playback.source_eof = true;
            }
            Ok(n) => {
                *emitted_samples = emitted_samples.saturating_add(n);
                playback.total_emitted = *emitted_samples as u64;
                chunk.truncate(n);
                playback.pending_pcm = chunk;
            }
            Err(error) => return Some(PlaybackStep::Failed(error)),
        }
    }
    None
}

fn emit_word_progress(
    playback: &mut ActivePlayback,
    played_samples: u64,
    callbacks: &Mutex<Callbacks>,
) {
    let mut ranges = Vec::new();
    playback
        .tracker
        .advance(played_samples, |start, len| ranges.push((start, len)));
    if !ranges.is_empty() {
        let mut cb = callbacks.lock();
        for (start, len) in ranges {
            cb.utterance_range(playback.id, start, len);
        }
    }
}

fn encode_wav(sample_rate: u32, pcm: &[i16]) -> Result<Vec<u8>, Error> {
    let spec = WavSpec {
        channels: 1,
        sample_rate: if sample_rate == 0 {
            ORATOR_SAMPLE_RATE
        } else {
            sample_rate
        },
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::with_capacity(44 + pcm.len() * 2));
    {
        let mut writer = WavWriter::new(&mut cursor, spec)?;
        for &sample in pcm {
            writer.write_sample(sample)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone)]
    struct SimulatedLog {
        written_samples: Arc<Mutex<Vec<i16>>>,
        status_cues: Arc<AtomicUsize>,
        fail_open: Arc<AtomicBool>,
        hold_drain: Arc<AtomicBool>,
    }

    impl SimulatedLog {
        fn new() -> Self {
            Self {
                written_samples: Arc::new(Mutex::new(Vec::new())),
                status_cues: Arc::new(AtomicUsize::new(0)),
                fail_open: Arc::new(AtomicBool::new(false)),
                hold_drain: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    struct SimulatedOutput {
        log: SimulatedLog,
    }

    impl AudioOutput for SimulatedOutput {
        fn open_stream(&mut self) -> Result<Box<dyn PcmSink>, Error> {
            if self.log.fail_open.load(Ordering::Acquire) {
                return Err(Error::BackendUnavailable("simulated audio unavailable"));
            }
            Ok(Box::new(SimulatedSink {
                log: self.log.clone(),
                written: 0,
                finished: false,
                paused: false,
            }))
        }

        fn play_status_cue(&mut self, samples: &[i16]) -> Result<(), Error> {
            assert!(!samples.is_empty(), "status cue PCM must not be empty");
            self.log.status_cues.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    struct SimulatedSink {
        log: SimulatedLog,
        written: u64,
        finished: bool,
        paused: bool,
    }

    impl PcmSink for SimulatedSink {
        fn write(&mut self, samples: &[i16]) -> Result<usize, Error> {
            self.log.written_samples.lock().extend_from_slice(samples);
            self.written += samples.len() as u64;
            Ok(samples.len())
        }

        fn played_samples(&mut self) -> Result<u64, Error> {
            Ok(self.written)
        }

        fn finish_writing(&mut self) -> Result<(), Error> {
            self.finished = true;
            Ok(())
        }

        fn is_drained(&mut self) -> Result<bool, Error> {
            Ok(self.finished && !self.paused && !self.log.hold_drain.load(Ordering::Acquire))
        }

        fn pause(&mut self) -> Result<(), Error> {
            self.paused = true;
            Ok(())
        }

        fn resume(&mut self) -> Result<(), Error> {
            self.paused = false;
            Ok(())
        }

        fn stop(&mut self) -> Result<(), Error> {
            self.finished = true;
            Ok(())
        }
    }

    fn simulated_backend(log: SimulatedLog, callbacks: Arc<Mutex<Callbacks>>) -> Orator {
        Orator::with_output_factory(
            callbacks,
            Box::new(move || Box::new(SimulatedOutput { log })),
        )
        .expect("construct simulated Orator backend")
    }

    #[test]
    fn simulated_playback_emits_begin_word_ranges_and_end_and_plays_status_cues() {
        let log = SimulatedLog::new();
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let callbacks = Arc::new(Mutex::new(Callbacks::default()));
        {
            let mut cb = callbacks.lock();
            let ev = Arc::clone(&events);
            cb.begin = Some(Box::new(move |_| ev.lock().push("begin".into())));
            let ev = Arc::clone(&events);
            cb.range = Some(Box::new(move |_, start, len| {
                ev.lock().push(format!("range:{start}:{len}"));
            }));
            let ev = Arc::clone(&events);
            cb.end = Some(Box::new(move |_| ev.lock().push("end".into())));
        }

        let mut backend = simulated_backend(log.clone(), callbacks);
        let id = backend
            .speak_with_cues(
                "Alpha beta gamma.",
                &[SoundCueAt {
                    cue: SoundCue::Link,
                    offset: 6,
                }],
            )
            .expect("speak with cues")
            .expect("utterance id");
        assert!(matches!(id, UtteranceId::Orator(_)));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !events.lock().iter().any(|e| e == "end") {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for end"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let recorded = events.lock().clone();
        assert_eq!(recorded.first().map(String::as_str), Some("begin"));
        assert_eq!(recorded.last().map(String::as_str), Some("end"));
        assert!(recorded.iter().filter(|e| e.starts_with("range:")).count() >= 3);
        assert!(log.written_samples.lock().len() > 2_000);

        assert!(backend.play_status_cue().expect("play status cue"));
        assert_eq!(log.status_cues.load(Ordering::Acquire), 1);
    }

    #[test]
    fn simulated_stop_pause_resume_and_failure_emit_expected_callbacks() {
        let log = SimulatedLog::new();
        log.hold_drain.store(true, Ordering::Release);
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let callbacks = Arc::new(Mutex::new(Callbacks::default()));
        {
            let mut cb = callbacks.lock();
            let ev = Arc::clone(&events);
            cb.begin = Some(Box::new(move |_| ev.lock().push("begin".into())));
            let ev = Arc::clone(&events);
            cb.pause = Some(Box::new(move |_| ev.lock().push("pause".into())));
            let ev = Arc::clone(&events);
            cb.resume = Some(Box::new(move |_| ev.lock().push("resume".into())));
            let ev = Arc::clone(&events);
            cb.stop = Some(Box::new(move |_| ev.lock().push("stop".into())));
            let ev = Arc::clone(&events);
            cb.failure = Some(Box::new(move |_| ev.lock().push("failure".into())));
        }

        let mut backend = simulated_backend(log.clone(), callbacks);
        backend.speak("Pause and stop check.", false).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !events.lock().iter().any(|e| e == "begin") {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }

        backend.pause().unwrap();
        assert!(backend.is_paused().unwrap());
        backend.resume().unwrap();
        assert!(!backend.is_paused().unwrap());
        backend.stop().unwrap();
        assert!(!backend.is_speaking().unwrap());
        assert!(events.lock().iter().any(|e| e == "pause"));
        assert!(events.lock().iter().any(|e| e == "resume"));
        assert!(events.lock().iter().any(|e| e == "stop"));

        // Failure path when output device cannot be opened.
        log.fail_open.store(true, Ordering::Release);
        backend.speak("Failing playback.", false).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !events.lock().iter().any(|e| e == "failure") {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn step_playback_pumps_multiple_chunks_until_sink_backpressure() {
        struct BoundedSink {
            max_writes: usize,
            writes: usize,
            written_samples: Arc<AtomicUsize>,
        }
        impl PcmSink for BoundedSink {
            fn write(&mut self, samples: &[i16]) -> Result<usize, Error> {
                if self.writes >= self.max_writes {
                    return Ok(0);
                }
                self.writes += 1;
                self.written_samples
                    .fetch_add(samples.len(), Ordering::AcqRel);
                Ok(samples.len())
            }
            fn played_samples(&mut self) -> Result<u64, Error> {
                Ok(0)
            }
            fn finish_writing(&mut self) -> Result<(), Error> {
                Ok(())
            }
            fn is_drained(&mut self) -> Result<bool, Error> {
                Ok(false)
            }
            fn pause(&mut self) -> Result<(), Error> {
                Ok(())
            }
            fn resume(&mut self) -> Result<(), Error> {
                Ok(())
            }
            fn stop(&mut self) -> Result<(), Error> {
                Ok(())
            }
        }

        let mut handle = OratorHandle::open().expect("open Orator");
        let text = "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda.";
        let stream = handle
            .start_stream_indexed(text, None)
            .expect("start Orator stream");
        let cues = Arc::new(CueBank24k::new().expect("cue bank"));
        let callbacks = Arc::new(Mutex::new(Callbacks::default()));
        let written_samples = Arc::new(AtomicUsize::new(0));
        let mut playback = ActivePlayback {
            id: UtteranceId::Orator(999),
            cancel: Arc::new(ActiveCancel::new()),
            sink: Box::new(BoundedSink {
                max_writes: 6,
                writes: 0,
                written_samples: Arc::clone(&written_samples),
            }),
            source: PlaybackSource::Stream {
                stream,
                mixer: StreamMixer::new(cues, &[], 1.0),
                emitted_samples: 0,
                speech_eof: false,
            },
            tracker: WordTracker::new(text),
            pending_pcm: Vec::new(),
            pending_pos: 0,
            total_emitted: 0,
            source_eof: false,
            finish_notified: false,
            paused: false,
        };

        assert!(matches!(
            step_playback(&mut playback, &callbacks),
            PlaybackStep::Continue
        ));
        // Must fill multiple chunks in a single worker pass instead of sleeping
        // between every chunk (1024 first chunk + 5 * 2048 steady chunks = 11264).
        let written = written_samples.load(Ordering::Acquire);
        assert!(
            written >= FIRST_STREAM_CHUNK_SAMPLES + STREAM_CHUNK_SAMPLES * 4,
            "expected multi-chunk prefill into sink, got {written} samples"
        );
    }

    #[test]
    fn synthesize_produces_valid_24khz_mono_wav_without_audio_device() {
        let log = SimulatedLog::new();
        log.fail_open.store(true, Ordering::Release);
        let callbacks = Arc::new(Mutex::new(Callbacks::default()));
        let mut backend = simulated_backend(log, callbacks);
        let audio = backend
            .synthesize("Neutral synthesis check.")
            .expect("synthesize WAV");
        assert_eq!(
            audio.spec(),
            WavSpec {
                channels: 1,
                sample_rate: 24_000,
                bits_per_sample: 16,
                sample_format: SampleFormat::Int,
            }
        );
        assert!(audio.as_bytes().len() > 4_000);
    }
}
