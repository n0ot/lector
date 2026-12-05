//! Bounded asynchronous isolation for speech backends which may block.
//!
//! The terminal event loop owns all screen and tmux state.  A speech backend
//! is an external side effect and must never be allowed to stall that owner.

use super::protocol::{UtteranceId, rate_is_normalized};
use super::{
    CapabilityStatus, Driver, OptionState, SetOptionOutcome, SpeechCues, UtteranceBoundary,
    apply_rate_adjustment,
};
use anyhow::{Result as DriverResult, anyhow};
use mio::{Events, Interest, Poll, Token, Waker};
use std::{
    collections::VecDeque,
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use super::SpeechServerSpec;

const MAX_PENDING_SPEECH_BYTES: usize = 256 * 1024;
const MAX_SPEECH_ITEM_BYTES: usize = 64 * 1024;
const MAX_PENDING_RATE_ADJUSTMENTS: usize = 1024;
const WORKER_SHUTDOWN_GRACE: Duration = Duration::from_millis(100);
const REGISTRATION_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const WAKER_TOKEN: Token = Token(0);
const EVENT_SOURCE_TOKEN: Token = Token(1);
const WAKE_PIPE_TOKEN: Token = Token(2);

enum Request {
    Speak {
        id: UtteranceId,
        text: String,
        interrupt: bool,
        boundary: UtteranceBoundary,
        cues: SpeechCues,
    },
    StatusCue,
    Cancel,
    Pause,
    Resume,
    Toggle,
    SetRate {
        rate: f32,
        seq: u64,
    },
    AdjustRate {
        increase: bool,
        announcement: Option<UtteranceId>,
        seq: u64,
    },
    SetPitch {
        pitch: f32,
        seq: u64,
    },
    SetVolume {
        volume: f32,
        seq: u64,
    },
    SetVoice(String),
    ConfigureServer(SpeechServerSpec),
    Start(mpsc::SyncSender<std::result::Result<(), String>>),
}

impl Request {
    fn speech_bytes(&self) -> usize {
        match self {
            Self::Speak { id, text, cues, .. } => std::mem::size_of::<Self>()
                .saturating_add(id.as_str().len())
                .saturating_add(text.len())
                .saturating_add(cues.queue_bytes()),
            Self::StatusCue => std::mem::size_of::<Self>(),
            Self::Cancel
            | Self::Pause
            | Self::Resume
            | Self::Toggle
            | Self::SetRate { .. }
            | Self::AdjustRate { .. }
            | Self::SetPitch { .. }
            | Self::SetVolume { .. }
            | Self::SetVoice(_)
            | Self::ConfigureServer(_)
            | Self::Start(_) => 0,
        }
    }

    fn is_speech(&self) -> bool {
        matches!(self, Self::Speak { .. } | Self::StatusCue)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct OptionSeqs {
    rate: u64,
    pitch: u64,
    volume: u64,
}

#[derive(Default)]
struct MailboxState {
    requests: VecDeque<Request>,
    rate_announcement: Option<UtteranceId>,
    rate_adjustments: usize,
    next_seqs: OptionSeqs,
    speech_items: usize,
    speech_bytes: usize,
    dropped_speech_items: u64,
    shutdown: bool,
}

struct Mailbox {
    state: Mutex<MailboxState>,
    available: Condvar,
    waker: Option<Arc<Waker>>,
    wake_pipe_tx: Option<OwnedFd>,
    wake_failed: AtomicBool,
    wake_error_logged: AtomicBool,
    #[cfg(test)]
    force_wake_error: AtomicBool,
}

impl Mailbox {
    #[cfg(test)]
    fn new() -> Self {
        Self {
            state: Mutex::new(MailboxState::default()),
            available: Condvar::new(),
            waker: None,
            wake_pipe_tx: None,
            wake_failed: AtomicBool::new(false),
            wake_error_logged: AtomicBool::new(false),
            force_wake_error: AtomicBool::new(false),
        }
    }

    fn with_waker(waker: Arc<Waker>, wake_pipe_tx: Option<OwnedFd>) -> Self {
        Self {
            state: Mutex::new(MailboxState::default()),
            available: Condvar::new(),
            waker: Some(waker),
            wake_pipe_tx,
            wake_failed: AtomicBool::new(false),
            wake_error_logged: AtomicBool::new(false),
            #[cfg(test)]
            force_wake_error: AtomicBool::new(false),
        }
    }

    fn wake_failed(&self) -> bool {
        self.wake_failed.load(Ordering::Acquire)
    }

    fn signal_wake_pipe(&self) -> bool {
        let Some(tx) = &self.wake_pipe_tx else {
            return false;
        };
        loop {
            match nix::unistd::write(tx, &[1u8]) {
                Ok(_) | Err(nix::errno::Errno::EAGAIN) => return true,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(_) => return false,
            }
        }
    }

    fn wake_worker(&self) {
        let Some(waker) = &self.waker else {
            return;
        };
        loop {
            #[cfg(test)]
            let wake_result = if self.force_wake_error.load(Ordering::Acquire) {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            } else {
                waker.wake()
            };
            #[cfg(not(test))]
            let wake_result = waker.wake();

            match wake_result {
                Ok(()) => {
                    self.wake_failed.store(false, Ordering::Release);
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    // `Poll` lives until `run_worker` exits after `shut_down`.
                    // Unexpected errors (e.g. `EBADF` during teardown) are logged once.
                    if !self.wake_error_logged.swap(true, Ordering::Relaxed) {
                        crate::diagnostics::event(
                            "speech-worker",
                            "waker-error",
                            &format!("error={error}"),
                        );
                    }
                    if self.signal_wake_pipe() {
                        self.wake_failed.store(false, Ordering::Release);
                    } else {
                        self.wake_failed.store(true, Ordering::Release);
                    }
                    return;
                }
            }
        }
    }

    fn notify_one(&self) {
        self.available.notify_one();
        self.wake_worker();
    }

    fn notify_all(&self) {
        self.available.notify_all();
        self.wake_worker();
    }

    fn lock(&self) -> DriverResult<MutexGuard<'_, MailboxState>> {
        self.state
            .lock()
            .map_err(|_| anyhow!("speech worker mailbox is poisoned"))
    }

    fn remove_request(state: &mut MailboxState, index: usize) -> Option<Request> {
        let request = state.requests.remove(index)?;
        if matches!(request, Request::AdjustRate { .. }) {
            state.rate_adjustments -= 1;
        }
        if request.is_speech() {
            state.speech_items = state.speech_items.saturating_sub(1);
            state.speech_bytes = state.speech_bytes.saturating_sub(request.speech_bytes());
        }
        Some(request)
    }

    fn discard_speech(state: &mut MailboxState) -> usize {
        let mut discarded = 0usize;
        let mut discarded_bytes = 0usize;
        state.requests.retain_mut(|request| {
            if matches!(
                request,
                Request::Speak {
                    cues: SpeechCues::ProgramStatus,
                    ..
                }
            ) {
                // Navigation can supersede the words before the worker reaches them.
                let before = request.speech_bytes();
                *request = Request::StatusCue;
                discarded_bytes += before - request.speech_bytes();
                true
            } else if matches!(request, Request::Speak { .. }) {
                discarded += 1;
                discarded_bytes += request.speech_bytes();
                false
            } else {
                true
            }
        });
        state.speech_items = state.speech_items.saturating_sub(discarded);
        state.speech_bytes = state.speech_bytes.saturating_sub(discarded_bytes);
        discarded
    }

    fn enqueue_speech(&self, id: &UtteranceId, text: &str, interrupt: bool) -> DriverResult<()> {
        self.enqueue_speech_with_cues(
            id,
            text,
            interrupt,
            UtteranceBoundary::Immediate,
            SpeechCues::None,
        )
    }

    fn enqueue_speech_with_cues(
        &self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
        boundary: UtteranceBoundary,
        mut cues: SpeechCues,
    ) -> DriverResult<()> {
        anyhow::ensure!(cues.valid_for(text), "invalid speech cue offsets");
        let text = cues.bound_text(text, MAX_SPEECH_ITEM_BYTES);
        let request = Request::Speak {
            id: id.clone(),
            text,
            interrupt,
            boundary,
            cues,
        };
        let speech_bytes = request.speech_bytes();
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }

        if interrupt {
            state.rate_announcement = None;
            let _ = Self::discard_speech(&mut state);
            state.requests.retain(|request| {
                !matches!(
                    request,
                    Request::Cancel | Request::Pause | Request::Resume | Request::Toggle
                )
            });
        }
        let mut dropped = 0usize;
        while state.speech_bytes.saturating_add(speech_bytes) > MAX_PENDING_SPEECH_BYTES {
            let Some(index) = state.requests.iter().position(Request::is_speech) else {
                break;
            };
            let _ = Self::remove_request(&mut state, index);
            state.dropped_speech_items = state.dropped_speech_items.saturating_add(1);
            dropped = dropped.saturating_add(1);
        }

        state.speech_items = state.speech_items.saturating_add(1);
        state.speech_bytes = state.speech_bytes.saturating_add(speech_bytes);
        state.requests.push_back(request);
        let dropped_total = state.dropped_speech_items;
        drop(state);
        self.notify_one();

        if dropped != 0 && dropped_total.is_power_of_two() {
            crate::diagnostics::event(
                "speech-worker",
                "queue-saturated",
                &format!("dropped_total={dropped_total}"),
            );
        }
        Ok(())
    }

    fn enqueue_cancel(&self) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }
        state.rate_announcement = None;
        let _ = Self::discard_speech(&mut state);
        state.requests.retain(|request| {
            !matches!(
                request,
                Request::Cancel | Request::Pause | Request::Resume | Request::Toggle
            )
        });
        state.requests.push_front(Request::Cancel);
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn enqueue_pause(&self) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }
        state.rate_announcement = None;
        if state
            .requests
            .iter()
            .any(|request| matches!(request, Request::Cancel))
        {
            // A preceding cancellation makes this pause inert even if the
            // worker has not observed the cancellation yet.
            return Ok(());
        }
        if !matches!(state.requests.back(), Some(Request::Pause)) {
            state.requests.push_back(Request::Pause);
        }
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn enqueue_resume(&self) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }
        if state
            .requests
            .iter()
            .any(|request| matches!(request, Request::Cancel))
        {
            return Ok(());
        }
        if !matches!(state.requests.back(), Some(Request::Resume)) {
            state.requests.push_back(Request::Resume);
        }
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn enqueue_toggle(&self) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }
        if state
            .requests
            .iter()
            .any(|request| matches!(request, Request::Cancel))
        {
            return Ok(());
        }
        // Preserve request order so a toggle submitted just after speech sees
        // that speech rather than an apparently idle worker.
        state.requests.push_back(Request::Toggle);
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn enqueue_rate(&self, rate: f32) -> DriverResult<Option<u64>> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(None);
        }
        state.rate_announcement = None;
        state.next_seqs.rate = state.next_seqs.rate.wrapping_add(1);
        let seq = state.next_seqs.rate;
        let request = Request::SetRate { rate, seq };
        if let Some(last_adjustment) = state
            .requests
            .iter()
            .rposition(|request| matches!(request, Request::AdjustRate { .. }))
        {
            // Preserve the order of absolute and relative requests. Only an
            // absolute value after the last adjustment can be replaced.
            if let Some(last_set) = state
                .requests
                .iter()
                .rposition(|request| matches!(request, Request::SetRate { .. }))
                .filter(|index| *index > last_adjustment)
            {
                state.requests.remove(last_set);
            }
            state.requests.push_back(request);
        } else {
            state
                .requests
                .retain(|request| !matches!(request, Request::SetRate { .. }));
            state.requests.push_front(request);
        }
        drop(state);
        self.notify_one();
        Ok(Some(seq))
    }

    fn enqueue_rate_adjustment(
        &self,
        increase: bool,
        announcement: Option<UtteranceId>,
    ) -> DriverResult<Option<u64>> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(None);
        }
        if state.rate_adjustments == MAX_PENDING_RATE_ADJUSTMENTS {
            // Keep terminal input responsive if a stalled backend is flooded.
            return Ok(None);
        }
        if announcement.is_some() {
            let _ = Self::discard_speech(&mut state);
            state.requests.retain(|request| {
                !matches!(request, Request::Pause | Request::Resume | Request::Toggle)
            });
        }
        state.rate_announcement = announcement.clone();
        state.rate_adjustments += 1;
        state.next_seqs.rate = state.next_seqs.rate.wrapping_add(1);
        let seq = state.next_seqs.rate;
        state.requests.push_back(Request::AdjustRate {
            increase,
            announcement,
            seq,
        });
        drop(state);
        self.notify_one();
        Ok(Some(seq))
    }

    fn is_current_rate_announcement(&self, id: &UtteranceId) -> bool {
        self.lock()
            .is_ok_and(|state| state.rate_announcement.as_ref() == Some(id))
    }

    fn enqueue_pitch(&self, pitch: f32) -> DriverResult<Option<u64>> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(None);
        }
        state
            .requests
            .retain(|request| !matches!(request, Request::SetPitch { .. }));
        state.next_seqs.pitch = state.next_seqs.pitch.wrapping_add(1);
        let seq = state.next_seqs.pitch;
        state.requests.push_front(Request::SetPitch { pitch, seq });
        drop(state);
        self.notify_one();
        Ok(Some(seq))
    }

    fn enqueue_volume(&self, volume: f32) -> DriverResult<Option<u64>> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(None);
        }
        state
            .requests
            .retain(|request| !matches!(request, Request::SetVolume { .. }));
        state.next_seqs.volume = state.next_seqs.volume.wrapping_add(1);
        let seq = state.next_seqs.volume;
        state
            .requests
            .push_front(Request::SetVolume { volume, seq });
        drop(state);
        self.notify_one();
        Ok(Some(seq))
    }

    fn enqueue_voice(&self, voice_id: String) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }
        state
            .requests
            .retain(|request| !matches!(request, Request::SetVoice(_)));
        state.requests.push_front(Request::SetVoice(voice_id));
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn enqueue_server(&self, spec: SpeechServerSpec) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Ok(());
        }
        state
            .requests
            .retain(|request| !matches!(request, Request::ConfigureServer(_)));
        state.requests.push_front(Request::ConfigureServer(spec));
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn enqueue_start(
        &self,
        completed: mpsc::SyncSender<std::result::Result<(), String>>,
    ) -> DriverResult<()> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Err(anyhow!("speech worker has shut down"));
        }
        // Configuration and speech emitted while init.lua was loading must be
        // observed before this activation fence.
        state.requests.push_back(Request::Start(completed));
        drop(state);
        self.notify_one();
        Ok(())
    }

    fn try_next_request(&self) -> NextRequest {
        let Ok(mut state) = self.state.lock() else {
            return NextRequest::Shutdown;
        };
        if state.shutdown {
            return NextRequest::Shutdown;
        }
        match Self::remove_request(&mut state, 0) {
            Some(request) => NextRequest::Request(request),
            None => NextRequest::Idle,
        }
    }

    #[cfg(test)]
    fn next_request(&self, timeout: Duration) -> NextRequest {
        let Ok(mut state) = self.state.lock() else {
            return NextRequest::Shutdown;
        };
        if state.requests.is_empty() && !state.shutdown {
            let Ok((next, _)) = self.available.wait_timeout(state, timeout) else {
                return NextRequest::Shutdown;
            };
            state = next;
        }
        if state.shutdown {
            return NextRequest::Shutdown;
        }
        let Some(request) = Self::remove_request(&mut state, 0) else {
            return NextRequest::Idle;
        };
        NextRequest::Request(request)
    }

    fn shut_down(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.shutdown = true;
            state.requests.clear();
            state.rate_announcement = None;
            state.rate_adjustments = 0;
            state.speech_items = 0;
            state.speech_bytes = 0;
        }
        self.notify_all();
    }

    #[cfg(test)]
    fn usage(&self) -> (usize, usize, u64) {
        let state = self.state.lock().expect("speech mailbox lock");
        (
            state.speech_items,
            state.speech_bytes,
            state.dropped_speech_items,
        )
    }
}

enum NextRequest {
    Request(Request),
    Idle,
    Shutdown,
}

#[derive(Clone, Copy)]
enum OptionField {
    Rate,
    Pitch,
    Volume,
}

struct PublishedOptionSlot {
    snapshot: Arc<OptionState>,
    completed_seqs: OptionSeqs,
    pending_rate: Option<(u64, f32)>,
    pending_pitch: Option<(u64, f32)>,
    pending_volume: Option<(u64, f32)>,
}

impl PublishedOptionSlot {
    fn new(snapshot: Arc<OptionState>) -> Self {
        Self {
            snapshot,
            completed_seqs: OptionSeqs::default(),
            pending_rate: None,
            pending_pitch: None,
            pending_volume: None,
        }
    }

    fn overlay_pending(&mut self, mut base: Arc<OptionState>) -> Arc<OptionState> {
        self.pending_rate = self.pending_rate.filter(|(seq, _)| {
            *seq > self.completed_seqs.rate && base.rate_status == CapabilityStatus::Supported
        });
        self.pending_pitch = self.pending_pitch.filter(|(seq, _)| {
            *seq > self.completed_seqs.pitch && base.pitch_status == CapabilityStatus::Supported
        });
        self.pending_volume = self.pending_volume.filter(|(seq, _)| {
            *seq > self.completed_seqs.volume && base.volume_status == CapabilityStatus::Supported
        });

        if self.pending_rate.is_none()
            && self.pending_pitch.is_none()
            && self.pending_volume.is_none()
        {
            return base;
        }

        let state = Arc::make_mut(&mut base);
        if let Some((_, rate)) = self.pending_rate {
            state.rate = Some(rate);
        }
        if let Some((_, pitch)) = self.pending_pitch {
            state.pitch = Some(pitch);
        }
        if let Some((_, volume)) = self.pending_volume {
            state.volume = Some(volume);
        }
        base
    }

    fn record_optimistic(&mut self, field: OptionField, seq: u64, value: f32) {
        let (completed, field_status, pending) = match field {
            OptionField::Rate => (
                self.completed_seqs.rate,
                self.snapshot.rate_status,
                &mut self.pending_rate,
            ),
            OptionField::Pitch => (
                self.completed_seqs.pitch,
                self.snapshot.pitch_status,
                &mut self.pending_pitch,
            ),
            OptionField::Volume => (
                self.completed_seqs.volume,
                self.snapshot.volume_status,
                &mut self.pending_volume,
            ),
        };
        if seq <= completed || field_status != CapabilityStatus::Supported {
            return;
        }
        *pending = Some((seq, value));
        let state = Arc::make_mut(&mut self.snapshot);
        match field {
            OptionField::Rate => state.rate = Some(value),
            OptionField::Pitch => state.pitch = Some(value),
            OptionField::Volume => state.volume = Some(value),
        }
    }
}

/// Moves a potentially blocking speech driver off the terminal event loop.
///
/// The worker owns the backend. The foreground owns only a bounded mailbox and
/// never waits for backend I/O. Speech is lossy under overload by design:
/// controls are coalesced and the newest announcements replace stale queued
/// announcements.
pub struct BoundedAsyncDriver {
    mailbox: Arc<Mailbox>,
    ordered_utterances: Arc<AtomicBool>,
    option_state: Arc<Mutex<PublishedOptionSlot>>,
    initial_rate: f32,
    requested_rate: Option<(u64, f32)>,
    worker: Option<thread::JoinHandle<()>>,
    shutdown_backend: Option<Box<dyn FnOnce() + Send>>,
    next_compatibility_id: u64,
}

impl BoundedAsyncDriver {
    pub fn new<D>(driver: D) -> std::io::Result<Self>
    where
        D: Driver + Send + 'static,
    {
        Self::new_inner(driver, None)
    }

    pub fn new_with_shutdown<D, F>(driver: D, shutdown_backend: F) -> std::io::Result<Self>
    where
        D: Driver + Send + 'static,
        F: FnOnce() + Send + 'static,
    {
        Self::new_inner(driver, Some(Box::new(shutdown_backend)))
    }

    fn new_inner<D>(
        driver: D,
        shutdown_backend: Option<Box<dyn FnOnce() + Send>>,
    ) -> std::io::Result<Self>
    where
        D: Driver + Send + 'static,
    {
        Self::new_with_registrar(driver, shutdown_backend, register_event_source)
    }

    fn new_with_registrar<D, R>(
        driver: D,
        shutdown_backend: Option<Box<dyn FnOnce() + Send>>,
        register_source: R,
    ) -> std::io::Result<Self>
    where
        D: Driver + Send + 'static,
        R: FnMut(u64, &Poll, BorrowedFd<'_>) -> std::io::Result<OwnedFd> + Send + 'static,
    {
        let initial_rate = driver.get_rate();
        let initial_option_state = driver.option_state_snapshot();
        let initial_revision = driver.option_state_revision();
        let ordered_utterances = Arc::new(AtomicBool::new(driver.supports_ordered_utterances()));
        let option_state = Arc::new(Mutex::new(PublishedOptionSlot::new(Arc::clone(
            &initial_option_state,
        ))));
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKER_TOKEN)?);
        let (wake_pipe_rx, wake_pipe_tx) = create_wake_pipe()?;
        {
            let raw = wake_pipe_rx.as_raw_fd();
            poll.registry().register(
                &mut mio::unix::SourceFd(&raw),
                WAKE_PIPE_TOKEN,
                Interest::READABLE,
            )?;
        }
        let mailbox = Arc::new(Mailbox::with_waker(waker, Some(wake_pipe_tx)));
        let worker_mailbox = Arc::clone(&mailbox);
        let worker_ordered_utterances = Arc::clone(&ordered_utterances);
        let worker_option_state = Arc::clone(&option_state);
        let worker = thread::Builder::new()
            .name("lector-speech-driver".to_owned())
            .spawn(move || {
                run_worker(
                    driver,
                    &worker_mailbox,
                    &worker_ordered_utterances,
                    &worker_option_state,
                    initial_option_state,
                    initial_revision,
                    poll,
                    wake_pipe_rx,
                    register_source,
                );
            })?;
        Ok(Self {
            mailbox,
            ordered_utterances,
            option_state,
            initial_rate,
            requested_rate: None,
            worker: Some(worker),
            shutdown_backend,
            next_compatibility_id: 1,
        })
    }

    fn read_option_status(
        &self,
        get_status: impl FnOnce(&OptionState) -> CapabilityStatus,
    ) -> CapabilityStatus {
        self.option_state
            .lock()
            .map(|slot| get_status(&slot.snapshot))
            .unwrap_or(CapabilityStatus::Unknown)
    }

    fn apply_optimistic_option(
        &self,
        status: CapabilityStatus,
        field: OptionField,
        seq: u64,
        value: f32,
    ) {
        if status != CapabilityStatus::Supported {
            return;
        }
        if let Ok(mut slot) = self.option_state.lock() {
            slot.record_optimistic(field, seq, value);
        }
    }
}

impl Driver for BoundedAsyncDriver {
    fn speak(&mut self, text: &str, interrupt: bool) -> DriverResult<()> {
        let id = UtteranceId::new(format!("compat-{}", self.next_compatibility_id));
        self.next_compatibility_id = self.next_compatibility_id.wrapping_add(1);
        self.mailbox.enqueue_speech(&id, text, interrupt)
    }

    fn speak_utterance(
        &mut self,
        id: &UtteranceId,
        text: &str,
        interrupt: bool,
    ) -> DriverResult<()> {
        self.mailbox.enqueue_speech(id, text, interrupt)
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
        self.mailbox
            .enqueue_speech_with_cues(id, text, interrupt, boundary, cues)
    }

    fn stop(&mut self) -> DriverResult<()> {
        self.mailbox.enqueue_cancel()
    }

    fn pause(&mut self) -> DriverResult<()> {
        self.mailbox.enqueue_pause()
    }

    fn resume(&mut self) -> DriverResult<()> {
        self.mailbox.enqueue_resume()
    }

    fn toggle(&mut self) -> DriverResult<()> {
        self.mailbox.enqueue_toggle()
    }

    fn supports_ordered_utterances(&self) -> bool {
        self.ordered_utterances.load(Ordering::Acquire)
    }

    fn get_rate(&self) -> f32 {
        // Preserve the foreground snapshot of an absolute assignment while the
        // request is in flight. Once the worker completes that sequence, the
        // backend's published snapshot is authoritative (falling back to the
        // requested rate only before deferred startup establishes capabilities).
        self.option_state
            .lock()
            .ok()
            .and_then(|slot| {
                if let Some((seq, rate)) = self.requested_rate
                    && seq > slot.completed_seqs.rate
                {
                    return Some(rate);
                }
                slot.snapshot.rate.or_else(|| {
                    (slot.snapshot.rate_status == CapabilityStatus::Unknown)
                        .then(|| self.requested_rate.map(|(_, rate)| rate))
                        .flatten()
                })
            })
            .unwrap_or(self.initial_rate)
    }

    fn set_rate(&mut self, rate: f32) -> DriverResult<()> {
        if !rate_is_normalized(rate) {
            return Err(anyhow!("speech rate must be between 0 and 100 inclusive"));
        }
        if let Some(seq) = self.mailbox.enqueue_rate(rate)? {
            self.requested_rate = Some((seq, rate));
        }
        Ok(())
    }

    fn option_state(&self) -> OptionState {
        (*self.option_state_snapshot()).clone()
    }

    fn option_state_snapshot(&self) -> Arc<OptionState> {
        self.option_state
            .lock()
            .map(|slot| Arc::clone(&slot.snapshot))
            .unwrap_or_default()
    }

    fn set_rate_option(&mut self, rate: f32) -> DriverResult<SetOptionOutcome> {
        if !rate_is_normalized(rate) {
            return Err(anyhow!("speech rate must be between 0 and 100 inclusive"));
        }
        let status = self.read_option_status(|state| state.rate_status);
        if status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        if let Some(seq) = self.mailbox.enqueue_rate(rate)? {
            self.requested_rate = Some((seq, rate));
            self.apply_optimistic_option(status, OptionField::Rate, seq, rate);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn adjust_rate_and_announce(
        &mut self,
        increase: bool,
        announcement: Option<UtteranceId>,
    ) -> DriverResult<()> {
        let _ = self
            .mailbox
            .enqueue_rate_adjustment(increase, announcement)?;
        self.requested_rate = None;
        Ok(())
    }

    fn set_pitch_option(&mut self, pitch: f32) -> DriverResult<SetOptionOutcome> {
        if !pitch.is_finite() {
            return Err(anyhow!("speech pitch must be finite"));
        }
        let status = self.read_option_status(|state| state.pitch_status);
        if status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        if let Some(seq) = self.mailbox.enqueue_pitch(pitch)? {
            self.apply_optimistic_option(status, OptionField::Pitch, seq, pitch);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_volume_option(&mut self, volume: f32) -> DriverResult<SetOptionOutcome> {
        if !volume.is_finite() {
            return Err(anyhow!("speech volume must be finite"));
        }
        let status = self.read_option_status(|state| state.volume_status);
        if status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        if let Some(seq) = self.mailbox.enqueue_volume(volume)? {
            self.apply_optimistic_option(status, OptionField::Volume, seq, volume);
        }
        Ok(SetOptionOutcome::Accepted)
    }

    fn set_voice_option(&mut self, voice_id: &str) -> DriverResult<SetOptionOutcome> {
        if voice_id.is_empty() {
            return Err(anyhow!("speech voice ID must not be empty"));
        }
        let status = self.read_option_status(|state| state.voice_selection_status);
        if status == CapabilityStatus::Unsupported {
            return Ok(SetOptionOutcome::Unsupported);
        }
        self.mailbox.enqueue_voice(voice_id.to_owned())?;
        Ok(SetOptionOutcome::Accepted)
    }

    fn start(&mut self) -> DriverResult<()> {
        let (completed_tx, completed_rx) = mpsc::sync_channel(1);
        self.mailbox.enqueue_start(completed_tx)?;
        completed_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|error| anyhow!("wait for speech backend startup: {error}"))?
            .map_err(anyhow::Error::msg)
    }

    fn configure_server(&mut self, spec: SpeechServerSpec) -> DriverResult<()> {
        // Until the candidate commits, use the conservative one-utterance
        // presentation path. This prevents foreground speech from being split
        // according to capabilities that belonged to the old generation.
        self.ordered_utterances.store(false, Ordering::Release);
        self.mailbox.enqueue_server(spec)
    }

    fn shutdown(&mut self) {
        self.shutdown_inner();
    }
}

impl Drop for BoundedAsyncDriver {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

impl BoundedAsyncDriver {
    fn shutdown_inner(&mut self) {
        self.mailbox.shut_down();
        if let Some(shutdown_backend) = self.shutdown_backend.take() {
            shutdown_backend();
        }
        let Some(worker) = self.worker.take() else {
            return;
        };
        // A backend can be permanently stuck in foreign code or pipe I/O.
        // Never move that failure back onto the event loop during teardown.
        // Give a killed process backend a small, bounded window to unwind and
        // reap its child. A backend stuck in arbitrary foreign code is still
        // detached after the deadline, so shutdown cannot hang Lector.
        let deadline = std::time::Instant::now() + WORKER_SHUTDOWN_GRACE;
        while !worker.is_finished() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
}

enum PublishedOptionState {
    Revision(u64),
    Snapshot(Arc<OptionState>),
}

fn maybe_publish_option_state(
    driver: &impl Driver,
    option_state: &Mutex<PublishedOptionSlot>,
    processed_seqs: OptionSeqs,
    published_seqs: &mut OptionSeqs,
    published_state: &mut PublishedOptionState,
) {
    let seqs_changed = processed_seqs != *published_seqs;
    if let Some(revision) = driver.option_state_revision() {
        if !seqs_changed
            && matches!(published_state, PublishedOptionState::Revision(last) if *last == revision)
        {
            return;
        }
        let snapshot = driver.option_state_snapshot();
        if let Ok(mut published) = option_state.lock() {
            published.completed_seqs = processed_seqs;
            published.snapshot = published.overlay_pending(snapshot);
        }
        *published_seqs = processed_seqs;
        *published_state = PublishedOptionState::Revision(revision);
        return;
    }
    let current = driver.option_state();
    if !seqs_changed
        && let PublishedOptionState::Snapshot(last_published) = published_state
        && current == **last_published
    {
        return;
    }
    let snapshot = Arc::new(current);
    if let Ok(mut published) = option_state.lock() {
        published.completed_seqs = processed_seqs;
        published.snapshot = published.overlay_pending(Arc::clone(&snapshot));
    }
    *published_seqs = processed_seqs;
    *published_state = PublishedOptionState::Snapshot(snapshot);
}

fn register_event_source(
    _generation: u64,
    poll: &Poll,
    borrowed_fd: BorrowedFd<'_>,
) -> std::io::Result<OwnedFd> {
    let owned_fd = borrowed_fd.try_clone_to_owned()?;
    let raw = owned_fd.as_raw_fd();
    poll.registry().register(
        &mut mio::unix::SourceFd(&raw),
        EVENT_SOURCE_TOKEN,
        Interest::READABLE,
    )?;
    Ok(owned_fd)
}

enum EventSourceState {
    Unattached,
    Registered {
        generation: u64,
        fd: OwnedFd,
    },
    Fallback {
        generation: u64,
        next_poll_at: Instant,
    },
}

impl EventSourceState {
    fn fallback_deadline(&self) -> Option<Instant> {
        match self {
            Self::Fallback { next_poll_at, .. } => Some(*next_poll_at),
            Self::Unattached | Self::Registered { .. } => None,
        }
    }

    fn deregister(&mut self, poll: &Poll) {
        if let Self::Registered { fd, .. } = std::mem::replace(self, Self::Unattached) {
            let raw = fd.as_raw_fd();
            let _ = poll.registry().deregister(&mut mio::unix::SourceFd(&raw));
        }
    }
}

fn sync_event_source(
    driver: &impl Driver,
    poll: &Poll,
    state: &mut EventSourceState,
    pending_pipe_read: &mut bool,
    register_source: &mut impl FnMut(u64, &Poll, BorrowedFd<'_>) -> std::io::Result<OwnedFd>,
) {
    let desired = driver.event_source();
    match (&*state, desired) {
        (EventSourceState::Unattached, None) => return,
        (EventSourceState::Registered { generation, .. }, Some((desired_gen, _)))
            if *generation == desired_gen =>
        {
            return;
        }
        (EventSourceState::Fallback { generation, .. }, Some((desired_gen, _)))
            if *generation == desired_gen =>
        {
            return;
        }
        _ => {}
    }

    state.deregister(poll);
    *pending_pipe_read = false;

    let Some((generation, borrowed_fd)) = desired else {
        return;
    };

    match register_source(generation, poll, borrowed_fd) {
        Ok(fd) => {
            *state = EventSourceState::Registered { generation, fd };
            // Drain any bytes readable before edge-triggered registration
            // before the worker blocks in `Poll::poll`.
            *pending_pipe_read = true;
        }
        Err(_) => {
            *state = EventSourceState::Fallback {
                generation,
                next_poll_at: Instant::now() + REGISTRATION_RETRY_INTERVAL,
            };
            *pending_pipe_read = true;
        }
    }
}

fn refresh_fallback_registration(
    driver: &impl Driver,
    poll: &Poll,
    state: &mut EventSourceState,
    register_source: &mut impl FnMut(u64, &Poll, BorrowedFd<'_>) -> std::io::Result<OwnedFd>,
) {
    let EventSourceState::Fallback {
        generation,
        next_poll_at,
    } = state
    else {
        return;
    };
    let current_gen = *generation;
    if let Some((desired_gen, borrowed_fd)) = driver.event_source()
        && desired_gen == current_gen
        && let Ok(fd) = register_source(current_gen, poll, borrowed_fd)
    {
        *state = EventSourceState::Registered {
            generation: current_gen,
            fd,
        };
        return;
    }
    *next_poll_at = Instant::now() + REGISTRATION_RETRY_INTERVAL;
}

#[allow(clippy::too_many_arguments)]
fn dispatch_request(
    request: Request,
    driver: &mut impl Driver,
    mailbox: &Mailbox,
    ordered_utterances: &AtomicBool,
    option_state: &Mutex<PublishedOptionSlot>,
    processed_seqs: &mut OptionSeqs,
    published_seqs: &mut OptionSeqs,
    published_state: &mut PublishedOptionState,
    published_for_start: &mut bool,
) -> DriverResult<()> {
    match request {
        Request::Speak {
            id,
            text,
            interrupt,
            boundary,
            cues,
        } => driver.speak_utterance_with_cues(&id, &text, interrupt, boundary, cues),
        Request::StatusCue => driver.play_status_cue(),
        Request::Cancel => driver.stop(),
        Request::Pause => driver.pause(),
        Request::Resume => driver.resume(),
        Request::Toggle => driver.toggle(),
        Request::SetRate { rate, seq } => {
            processed_seqs.rate = seq;
            driver.set_rate(rate)
        }
        Request::AdjustRate {
            increase,
            announcement,
            seq,
        } => {
            processed_seqs.rate = seq;
            apply_rate_adjustment(driver, increase, announcement.as_ref(), |id| {
                mailbox.is_current_rate_announcement(id)
            })
        }
        Request::SetPitch { pitch, seq } => {
            processed_seqs.pitch = seq;
            driver.set_pitch_option(pitch).map(|_| ())
        }
        Request::SetVolume { volume, seq } => {
            processed_seqs.volume = seq;
            driver.set_volume_option(volume).map(|_| ())
        }
        Request::SetVoice(voice_id) => driver.set_voice_option(&voice_id).map(|_| ()),
        Request::ConfigureServer(spec) => driver.configure_server(spec),
        Request::Start(completed) => {
            let result = driver.start();
            ordered_utterances.store(driver.supports_ordered_utterances(), Ordering::Release);
            maybe_publish_option_state(
                driver,
                option_state,
                *processed_seqs,
                published_seqs,
                published_state,
            );
            *published_for_start = true;
            let report = match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(format!("{error:#}")),
            };
            let _ = completed.send(report);
            result
        }
    }
}

fn record_worker_error(failures: &mut u64, event_name: &'static str, error: &anyhow::Error) {
    *failures = failures.saturating_add(1);
    if failures.is_power_of_two() {
        crate::diagnostics::event(
            "speech-worker",
            event_name,
            &format!("failures={failures} error={error:#}"),
        );
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn set_nonblocking_cloexec(fd: &OwnedFd) -> std::io::Result<()> {
    use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(std::io::Error::from)?;
    fcntl(
        fd,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(std::io::Error::from)?;
    let fd_flags = fcntl(fd, FcntlArg::F_GETFD).map_err(std::io::Error::from)?;
    fcntl(
        fd,
        FcntlArg::F_SETFD(FdFlag::from_bits_truncate(fd_flags) | FdFlag::FD_CLOEXEC),
    )
    .map_err(std::io::Error::from)?;
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn create_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    use nix::fcntl::OFlag;
    nix::unistd::pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).map_err(std::io::Error::from)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn create_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let (rx, tx) = nix::unistd::pipe().map_err(std::io::Error::from)?;
    set_nonblocking_cloexec(&rx)?;
    set_nonblocking_cloexec(&tx)?;
    Ok((rx, tx))
}

fn drain_wake_pipe(wake_pipe_rx: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        match nix::unistd::read(wake_pipe_rx, &mut buf) {
            Ok(0) | Err(nix::errno::Errno::EAGAIN) => return,
            Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return,
        }
    }
}

fn wait_for_idle_wake(
    poll: &mut Poll,
    events: &mut Events,
    timeout: Option<Duration>,
    wake_pipe_rx: &OwnedFd,
    pending_pipe_read: &mut bool,
    failures: &mut u64,
) {
    match poll.poll(events, timeout) {
        Ok(()) => {
            for event in events.iter() {
                if event.token() == EVENT_SOURCE_TOKEN {
                    *pending_pipe_read = true;
                } else if event.token() == WAKE_PIPE_TOKEN {
                    drain_wake_pipe(wake_pipe_rx);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
        Err(error) => {
            let error = anyhow::Error::new(error);
            record_worker_error(failures, "poll-error", &error);
            thread::sleep(REGISTRATION_RETRY_INTERVAL);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    mut driver: impl Driver,
    mailbox: &Mailbox,
    ordered_utterances: &AtomicBool,
    option_state: &Mutex<PublishedOptionSlot>,
    initial_option_state: Arc<OptionState>,
    initial_revision: Option<u64>,
    mut poll: Poll,
    wake_pipe_rx: OwnedFd,
    mut register_source: impl FnMut(u64, &Poll, BorrowedFd<'_>) -> std::io::Result<OwnedFd>,
) {
    let mut failures = 0u64;
    let mut processed_seqs = OptionSeqs::default();
    let mut published_seqs = OptionSeqs::default();
    let mut published_state = match initial_revision {
        Some(revision) => PublishedOptionState::Revision(revision),
        None => PublishedOptionState::Snapshot(initial_option_state),
    };
    let mut events = Events::with_capacity(8);
    let mut event_source = EventSourceState::Unattached;
    let mut pending_pipe_read = false;

    loop {
        let mut published_for_start = false;
        let result = match mailbox.try_next_request() {
            NextRequest::Request(request) => {
                let result = dispatch_request(
                    request,
                    &mut driver,
                    mailbox,
                    ordered_utterances,
                    option_state,
                    &mut processed_seqs,
                    &mut published_seqs,
                    &mut published_state,
                    &mut published_for_start,
                );
                sync_event_source(
                    &driver,
                    &poll,
                    &mut event_source,
                    &mut pending_pipe_read,
                    &mut register_source,
                );
                result
            }
            NextRequest::Idle => {
                sync_event_source(
                    &driver,
                    &poll,
                    &mut event_source,
                    &mut pending_pipe_read,
                    &mut register_source,
                );
                let driver_deadline = driver.next_poll_deadline();
                let fallback_deadline = event_source.fallback_deadline();
                let deadline = match (driver_deadline, fallback_deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let now = Instant::now();
                let fallback_due = fallback_deadline.is_some_and(|due| now >= due);
                let deadline_due = deadline.is_some_and(|due| now >= due);
                if pending_pipe_read || driver.has_pending_events() || deadline_due {
                    pending_pipe_read = false;
                    if fallback_due {
                        refresh_fallback_registration(
                            &driver,
                            &poll,
                            &mut event_source,
                            &mut register_source,
                        );
                    }
                    let result = driver.poll();
                    sync_event_source(
                        &driver,
                        &poll,
                        &mut event_source,
                        &mut pending_pipe_read,
                        &mut register_source,
                    );
                    result
                } else {
                    let timeout = deadline.map(|due| due.saturating_duration_since(now));
                    let timeout = if mailbox.wake_failed() {
                        Some(timeout.map_or(REGISTRATION_RETRY_INTERVAL, |remaining| {
                            remaining.min(REGISTRATION_RETRY_INTERVAL)
                        }))
                    } else {
                        timeout
                    };
                    wait_for_idle_wake(
                        &mut poll,
                        &mut events,
                        timeout,
                        &wake_pipe_rx,
                        &mut pending_pipe_read,
                        &mut failures,
                    );
                    continue;
                }
            }
            NextRequest::Shutdown => break,
        };
        if !published_for_start {
            ordered_utterances.store(driver.supports_ordered_utterances(), Ordering::Release);
            maybe_publish_option_state(
                &driver,
                option_state,
                processed_seqs,
                &mut published_seqs,
                &mut published_state,
            );
        }
        if let Err(error) = result {
            record_worker_error(&mut failures, "backend-error", &error);
        }
    }

    event_source.deregister(&poll);
    let wake_rx_raw = wake_pipe_rx.as_raw_fd();
    let _ = poll
        .registry()
        .deregister(&mut mio::unix::SourceFd(&wake_rx_raw));
}

#[cfg(test)]
mod tests {
    use super::{
        BoundedAsyncDriver, CapabilityStatus, Driver, MAX_PENDING_SPEECH_BYTES,
        MAX_SPEECH_ITEM_BYTES, Mailbox, NextRequest, OptionState, Request, UtteranceId,
    };
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    struct BlockingDriver {
        started: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Driver for BlockingDriver {
        fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
            let _ = self.started.send(());
            let _ = self.release.recv();
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn get_rate(&self) -> f32 {
            50.0
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn discarding_interleaved_speech_preserves_controls_and_exact_accounting() {
        let mailbox = Mailbox::new();
        mailbox
            .enqueue_speech(&UtteranceId::new("one"), "first", false)
            .unwrap();
        mailbox.enqueue_pause().unwrap();
        mailbox
            .enqueue_speech(&UtteranceId::new("two"), "second", false)
            .unwrap();
        mailbox.enqueue_resume().unwrap();
        mailbox
            .enqueue_speech(&UtteranceId::new("three"), "third", false)
            .unwrap();
        let mut state = mailbox.lock().unwrap();
        assert_eq!(state.speech_items, 3);
        assert_eq!(
            state.speech_bytes,
            state
                .requests
                .iter()
                .map(Request::speech_bytes)
                .sum::<usize>()
        );
        assert_eq!(Mailbox::discard_speech(&mut state), 3);
        assert_eq!((state.speech_items, state.speech_bytes), (0, 0));
        assert!(matches!(state.requests.front(), Some(Request::Pause)));
        assert!(matches!(state.requests.back(), Some(Request::Resume)));
        assert_eq!(state.requests.len(), 2);
        assert_eq!(Mailbox::discard_speech(&mut state), 0);
        drop(state);
        mailbox
            .enqueue_speech(&UtteranceId::new("new"), "replacement", false)
            .unwrap();
        let state = mailbox.lock().unwrap();
        assert_eq!(state.speech_items, 1);
        assert_eq!(
            state.speech_bytes,
            state
                .requests
                .iter()
                .map(Request::speech_bytes)
                .sum::<usize>()
        );
    }

    #[test]
    fn blocked_backend_cannot_block_the_caller_or_grow_the_mailbox() {
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let (shutdown_tx, shutdown_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new_with_shutdown(
            BlockingDriver {
                started: started_tx,
                release: release_rx,
            },
            move || {
                let _ = release_tx.send(());
                let _ = shutdown_tx.send(());
            },
        )
        .unwrap();
        driver.speak("block", false).unwrap();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let start = Instant::now();
        for _ in 0..1_000 {
            driver
                .speak(&"x".repeat(MAX_SPEECH_ITEM_BYTES * 2), false)
                .unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        let (_, bytes, dropped) = driver.mailbox.usage();
        assert!(bytes <= MAX_PENDING_SPEECH_BYTES);
        assert!(dropped > 0);

        let drop_started = Instant::now();
        drop(driver);
        assert!(drop_started.elapsed() < Duration::from_millis(100));
        shutdown_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn blocked_backend_preserves_more_than_thirty_two_small_announcements() {
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(BlockingDriver {
            started: started_tx,
            release: release_rx,
        })
        .unwrap();
        driver.speak("block", false).unwrap();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        for index in 0..64 {
            driver.speak(&format!("message {index}"), false).unwrap();
        }
        let (items, bytes, dropped) = driver.mailbox.usage();
        assert_eq!(items, 64);
        assert!(bytes < MAX_PENDING_SPEECH_BYTES);
        assert_eq!(dropped, 0);

        release_tx.send(()).unwrap();
    }

    #[test]
    fn cancellation_retains_a_bounded_status_cue_without_the_words() {
        use crate::speech::{SpeechCues, UtteranceBoundary};
        let mailbox = Mailbox::new();
        mailbox
            .enqueue_speech_with_cues(
                &UtteranceId::new("status"),
                "finished",
                false,
                UtteranceBoundary::Immediate,
                SpeechCues::ProgramStatus,
            )
            .unwrap();
        mailbox.enqueue_cancel().unwrap();
        mailbox
            .enqueue_speech(&UtteranceId::new("next"), "line", true)
            .unwrap();
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::StatusCue)
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Speak { .. })
        ));
        let state = mailbox.lock().unwrap();
        assert_eq!((state.speech_items, state.speech_bytes), (0, 0));
    }

    #[test]
    fn interrupt_and_stop_discard_stale_speech_without_dropping_controls() {
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(BlockingDriver {
            started: started_tx,
            release: release_rx,
        })
        .unwrap();
        driver.speak("block", false).unwrap();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        driver.speak("stale one", false).unwrap();
        driver.speak("stale two", false).unwrap();
        driver.set_rate(75.0).unwrap();
        driver.speak("new", true).unwrap();
        assert_eq!(driver.mailbox.usage().0, 1);
        driver.stop().unwrap();
        assert_eq!(driver.mailbox.usage().0, 0);

        release_tx.send(()).unwrap();
        // Give the worker time to observe the queued controls before its owner
        // is dropped. This is not needed for correctness, only clean test exit.
        thread::sleep(Duration::from_millis(10));
    }

    #[test]
    fn pending_rate_requests_keep_every_step_and_only_the_latest_confirmation() {
        let mailbox = Mailbox::new();
        let older = UtteranceId::new("older");
        let latest = UtteranceId::new("latest");
        mailbox.enqueue_rate(52.0).unwrap();
        mailbox
            .enqueue_rate_adjustment(true, Some(older.clone()))
            .unwrap();
        mailbox.enqueue_rate(64.0).unwrap();
        mailbox.enqueue_rate(65.0).unwrap();
        mailbox
            .enqueue_rate_adjustment(false, Some(latest.clone()))
            .unwrap();

        assert!(!mailbox.is_current_rate_announcement(&older));
        assert!(mailbox.is_current_rate_announcement(&latest));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::SetRate { rate, .. }) if rate == 52.0
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::AdjustRate { increase: true, .. })
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::SetRate { rate, .. }) if rate == 65.0
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::AdjustRate {
                increase: false,
                ..
            })
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Idle
        ));
        assert_eq!(mailbox.lock().unwrap().rate_adjustments, 0);
    }

    #[test]
    fn truncation_preserves_utf8_and_numeric_setting_validation_is_local() {
        let mailbox = Mailbox::new();
        mailbox
            .enqueue_speech(
                &UtteranceId::new("long"),
                &"é".repeat(MAX_SPEECH_ITEM_BYTES),
                false,
            )
            .unwrap();
        let NextRequest::Request(Request::Speak { text, .. }) =
            mailbox.next_request(Duration::ZERO)
        else {
            panic!("bounded speech request was not queued");
        };
        assert!(text.len() <= MAX_SPEECH_ITEM_BYTES);
        assert!(text.is_char_boundary(text.len()));

        let (started_tx, _started_rx) = mpsc::sync_channel(1);
        let (_release_tx, release_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(BlockingDriver {
            started: started_tx,
            release: release_rx,
        })
        .unwrap();
        assert!(driver.set_rate(f32::NAN).is_err());
        assert!(driver.set_rate(-0.01).is_err());
        assert!(driver.set_rate(100.01).is_err());
        assert!(driver.set_pitch_option(f32::INFINITY).is_err());
        assert!(driver.set_volume_option(f32::NEG_INFINITY).is_err());
        assert_eq!(driver.get_rate(), 50.0);
    }

    #[test]
    fn ordered_utterance_capability_is_published_after_backend_start() {
        struct CapabilityDriver {
            started: bool,
        }

        impl Driver for CapabilityDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn supports_ordered_utterances(&self) -> bool {
                self.started
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }

            fn option_state(&self) -> OptionState {
                if self.started {
                    OptionState {
                        rate_status: CapabilityStatus::Unsupported,
                        voice_status: CapabilityStatus::Unsupported,
                        voice_selection_status: CapabilityStatus::Unsupported,
                        ..OptionState::default()
                    }
                } else {
                    OptionState::default()
                }
            }

            fn start(&mut self) -> anyhow::Result<()> {
                self.started = true;
                Ok(())
            }
        }

        let mut driver = BoundedAsyncDriver::new(CapabilityDriver { started: false }).unwrap();
        assert!(!driver.supports_ordered_utterances());
        assert_eq!(driver.option_state().rate_status, CapabilityStatus::Unknown);
        driver.start().unwrap();
        assert!(driver.supports_ordered_utterances());
        assert_eq!(
            driver.option_state().rate_status,
            CapabilityStatus::Unsupported
        );
    }

    #[test]
    fn cancellation_barriers_cannot_be_overtaken_by_pause_toggles() {
        let mailbox = Mailbox::new();
        mailbox.enqueue_cancel().unwrap();
        mailbox.enqueue_toggle().unwrap();
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Cancel)
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Idle
        ));

        let id = UtteranceId::new("new");
        mailbox.enqueue_speech(&id, "new words", true).unwrap();
        mailbox.enqueue_toggle().unwrap();
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Speak {
                interrupt: true,
                ..
            })
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Toggle)
        ));
    }

    #[test]
    fn playback_controls_observe_preceding_noninterrupting_speech() {
        let mailbox = Mailbox::new();
        let id = UtteranceId::new("new");
        mailbox.enqueue_speech(&id, "new words", false).unwrap();
        mailbox.enqueue_pause().unwrap();
        mailbox.enqueue_resume().unwrap();
        mailbox.enqueue_toggle().unwrap();

        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Speak {
                interrupt: false,
                ..
            })
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Pause)
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Resume)
        ));
        assert!(matches!(
            mailbox.next_request(Duration::ZERO),
            NextRequest::Request(Request::Toggle)
        ));
    }

    #[test]
    fn idle_worker_ticks_do_not_republish_or_clone_unchanged_option_state() {
        use crate::speech::{SetOptionOutcome, Speech, protocol::VoiceInfo};
        use std::{
            collections::BTreeMap,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize},
            },
        };

        const TEST_POLL_INTERVAL: Duration = Duration::from_millis(5);

        struct RevisionDriver {
            state: Arc<OptionState>,
            revision: u64,
            polls: Arc<AtomicUsize>,
            snapshot_reads: Arc<AtomicUsize>,
            pending_voice_publish: Arc<AtomicBool>,
            next_poll: Instant,
        }

        impl Driver for RevisionDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                self.next_poll = Instant::now() + TEST_POLL_INTERVAL;
                if self
                    .pending_voice_publish
                    .swap(false, super::Ordering::SeqCst)
                {
                    let next_voice = self
                        .state
                        .voices
                        .as_ref()
                        .and_then(|voices| voices.get(1))
                        .cloned();
                    Arc::make_mut(&mut self.state).voice = next_voice;
                    self.revision += 1;
                }
                Ok(())
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                Some(self.next_poll)
            }

            fn get_rate(&self) -> f32 {
                self.state.rate.unwrap_or(50.0)
            }

            fn set_rate(&mut self, rate: f32) -> anyhow::Result<()> {
                Arc::make_mut(&mut self.state).rate = Some(rate);
                self.revision += 1;
                Ok(())
            }

            fn option_state(&self) -> OptionState {
                self.snapshot_reads.fetch_add(1, super::Ordering::SeqCst);
                (*self.state).clone()
            }

            fn option_state_snapshot(&self) -> Arc<OptionState> {
                self.snapshot_reads.fetch_add(1, super::Ordering::SeqCst);
                Arc::clone(&self.state)
            }

            fn option_state_revision(&self) -> Option<u64> {
                Some(self.revision)
            }

            fn set_pitch_option(&mut self, pitch: f32) -> anyhow::Result<SetOptionOutcome> {
                Arc::make_mut(&mut self.state).pitch = Some(pitch);
                self.revision += 1;
                Ok(SetOptionOutcome::Accepted)
            }
        }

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
        let voices: Arc<[VoiceInfo]> = vec![voice_a.clone(), voice_b].into();
        let initial_state = Arc::new(OptionState {
            sound_cues: true,
            rate: Some(50.0),
            rate_status: CapabilityStatus::Supported,
            pitch: Some(1.0),
            pitch_status: CapabilityStatus::Supported,
            volume: Some(0.9),
            volume_status: CapabilityStatus::Supported,
            voice: Some(voice_a),
            voice_status: CapabilityStatus::Supported,
            voice_selection_status: CapabilityStatus::Supported,
            voices: Some(Arc::clone(&voices)),
            voice_list_pending: false,
        });
        let polls = Arc::new(AtomicUsize::new(0));
        let snapshot_reads = Arc::new(AtomicUsize::new(0));
        let pending_voice_publish = Arc::new(AtomicBool::new(false));
        let driver = BoundedAsyncDriver::new(RevisionDriver {
            state: initial_state,
            revision: 1,
            polls: Arc::clone(&polls),
            snapshot_reads: Arc::clone(&snapshot_reads),
            pending_voice_publish: Arc::clone(&pending_voice_publish),
            next_poll: Instant::now() + TEST_POLL_INTERVAL,
        })
        .unwrap();

        let initial_published = driver.option_state_snapshot();
        assert_eq!(snapshot_reads.load(super::Ordering::SeqCst), 1);

        let deadline = Instant::now() + Duration::from_secs(1);
        while polls.load(super::Ordering::SeqCst) < 5 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for idle polls"
            );
            thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(snapshot_reads.load(super::Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            &driver.option_state_snapshot(),
            &initial_published
        ));

        let mut speech = Speech::new(Box::new(driver));
        let strong_before = Arc::strong_count(&voices);
        assert!(speech.tones());
        assert_eq!(speech.rate(), Some(50.0));
        assert_eq!(speech.pitch(), Some(1.0));
        assert_eq!(speech.volume(), Some(0.9));
        assert_eq!(Arc::strong_count(&voices), strong_before);

        speech.set_pitch_option(0.75).unwrap();
        let wait_pitch = Instant::now() + Duration::from_secs(1);
        while snapshot_reads.load(super::Ordering::SeqCst) < 2 {
            assert!(
                Instant::now() < wait_pitch,
                "timed out waiting for pitch publication"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(speech.pitch(), Some(0.75));
        assert!(Arc::ptr_eq(
            speech.voices().as_ref().expect("voice list retained"),
            &voices
        ));

        pending_voice_publish.store(true, super::Ordering::SeqCst);
        let wait_voice = Instant::now() + Duration::from_secs(1);
        while speech.voice().as_ref().map(|voice| voice.id.as_str()) != Some("voice-b") {
            assert!(
                Instant::now() < wait_voice,
                "timed out waiting for async voice publication"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(snapshot_reads.load(super::Ordering::SeqCst), 3);
        assert!(Arc::ptr_eq(
            speech.voices().as_ref().expect("voice list still shared"),
            &voices
        ));

        let idle_after = polls.load(super::Ordering::SeqCst) + 5;
        let wait_idle = Instant::now() + Duration::from_secs(1);
        while polls.load(super::Ordering::SeqCst) < idle_after {
            assert!(
                Instant::now() < wait_idle,
                "timed out waiting for post-update idle polls"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(snapshot_reads.load(super::Ordering::SeqCst), 3);
    }

    #[test]
    fn unrevisioned_driver_idle_ticks_do_not_republish_unchanged_option_state() {
        use std::sync::{Arc, atomic::AtomicUsize};

        const TEST_POLL_INTERVAL: Duration = Duration::from_millis(5);

        struct UnrevisionedDriver {
            started: bool,
            polls: Arc<AtomicUsize>,
            next_poll: Instant,
        }

        impl Driver for UnrevisionedDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                self.next_poll = Instant::now() + TEST_POLL_INTERVAL;
                Ok(())
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                Some(self.next_poll)
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }

            fn option_state(&self) -> OptionState {
                if self.started {
                    OptionState {
                        rate: Some(50.0),
                        rate_status: CapabilityStatus::Supported,
                        ..OptionState::default()
                    }
                } else {
                    OptionState::default()
                }
            }

            fn start(&mut self) -> anyhow::Result<()> {
                self.started = true;
                Ok(())
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let mut driver = BoundedAsyncDriver::new(UnrevisionedDriver {
            started: false,
            polls: Arc::clone(&polls),
            next_poll: Instant::now() + TEST_POLL_INTERVAL,
        })
        .unwrap();
        let before = driver.option_state_snapshot();

        let deadline = Instant::now() + Duration::from_secs(1);
        while polls.load(super::Ordering::SeqCst) < 5 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for idle polls"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(Arc::ptr_eq(&driver.option_state_snapshot(), &before));

        driver.start().unwrap();
        let after = driver.option_state_snapshot();
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(after.rate_status, CapabilityStatus::Supported);
        assert_eq!(after.rate, Some(50.0));
    }

    #[test]
    fn optimistic_write_rolls_back_after_non_transport_error_or_unsupported_outcome() {
        use crate::speech::{SetOptionOutcome, protocol::VoiceInfo};
        use anyhow::anyhow;
        use std::{
            collections::BTreeMap,
            sync::{Arc, atomic::AtomicUsize},
        };

        const TEST_POLL_INTERVAL: Duration = Duration::from_millis(5);

        struct RejectingOptionDriver {
            state: Arc<OptionState>,
            revision: u64,
            use_revision: bool,
            pitch_attempts: Arc<AtomicUsize>,
            volume_attempts: Arc<AtomicUsize>,
            polls: Arc<AtomicUsize>,
            next_poll: Instant,
        }

        impl Driver for RejectingOptionDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                self.next_poll = Instant::now() + TEST_POLL_INTERVAL;
                Ok(())
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                Some(self.next_poll)
            }

            fn get_rate(&self) -> f32 {
                self.state.rate.unwrap_or(50.0)
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Err(anyhow!("rpc set_rate rejected"))
            }

            fn option_state(&self) -> OptionState {
                (*self.state).clone()
            }

            fn option_state_snapshot(&self) -> Arc<OptionState> {
                Arc::clone(&self.state)
            }

            fn option_state_revision(&self) -> Option<u64> {
                self.use_revision.then_some(self.revision)
            }

            fn set_pitch_option(&mut self, _pitch: f32) -> anyhow::Result<SetOptionOutcome> {
                self.pitch_attempts.fetch_add(1, super::Ordering::SeqCst);
                Err(anyhow!("rpc set_pitch rejected"))
            }

            fn set_volume_option(&mut self, _volume: f32) -> anyhow::Result<SetOptionOutcome> {
                self.volume_attempts.fetch_add(1, super::Ordering::SeqCst);
                Ok(SetOptionOutcome::Unsupported)
            }
        }

        let voices: Arc<[VoiceInfo]> = vec![VoiceInfo {
            id: "voice-a".to_owned(),
            name: "Voice A".to_owned(),
            language: "en-US".to_owned(),
            gender: None,
            extensions: BTreeMap::new(),
        }]
        .into();

        for use_revision in [true, false] {
            let pitch_attempts = Arc::new(AtomicUsize::new(0));
            let volume_attempts = Arc::new(AtomicUsize::new(0));
            let polls = Arc::new(AtomicUsize::new(0));
            let mut driver = BoundedAsyncDriver::new(RejectingOptionDriver {
                state: Arc::new(OptionState {
                    rate: Some(50.0),
                    rate_status: CapabilityStatus::Supported,
                    pitch: Some(1.0),
                    pitch_status: CapabilityStatus::Supported,
                    volume: Some(0.8),
                    volume_status: CapabilityStatus::Supported,
                    voices: Some(Arc::clone(&voices)),
                    ..OptionState::default()
                }),
                revision: 1,
                use_revision,
                pitch_attempts: Arc::clone(&pitch_attempts),
                volume_attempts: Arc::clone(&volume_attempts),
                polls: Arc::clone(&polls),
                next_poll: Instant::now() + TEST_POLL_INTERVAL,
            })
            .unwrap();

            assert_eq!(
                driver.set_rate_option(75.0).unwrap(),
                SetOptionOutcome::Accepted
            );
            assert_eq!(
                driver.set_pitch_option(0.25).unwrap(),
                SetOptionOutcome::Accepted
            );
            assert_eq!(
                driver.set_volume_option(0.3).unwrap(),
                SetOptionOutcome::Accepted
            );

            let deadline = Instant::now() + Duration::from_secs(1);
            while pitch_attempts.load(super::Ordering::SeqCst) < 1
                || volume_attempts.load(super::Ordering::SeqCst) < 1
            {
                assert!(Instant::now() < deadline, "timed out waiting for worker");
                thread::sleep(Duration::from_millis(2));
            }
            let target_polls = polls.load(super::Ordering::SeqCst) + 2;
            while polls.load(super::Ordering::SeqCst) < target_polls {
                assert!(Instant::now() < deadline, "timed out waiting for reconcile");
                thread::sleep(Duration::from_millis(2));
            }

            let snapshot = driver.option_state_snapshot();
            assert_eq!(snapshot.rate, Some(50.0));
            assert_eq!(driver.get_rate(), 50.0);
            assert_eq!(snapshot.pitch, Some(1.0));
            assert_eq!(snapshot.volume, Some(0.8));
            assert!(Arc::ptr_eq(
                snapshot.voices.as_ref().expect("voice list preserved"),
                &voices
            ));
        }
    }

    #[test]
    fn worker_ahead_rejected_or_clamped_write_never_leaks_to_snapshot_or_get_rate() {
        use super::OptionField;
        use crate::speech::SetOptionOutcome;
        use anyhow::anyhow;
        use std::sync::{Arc, atomic::AtomicUsize};

        const TEST_POLL_INTERVAL: Duration = Duration::from_millis(5);

        struct ClampAndRejectDriver {
            state: Arc<OptionState>,
            revision: u64,
            rate_calls: Arc<AtomicUsize>,
            pitch_calls: Arc<AtomicUsize>,
            polls: Arc<AtomicUsize>,
            next_poll: Instant,
        }

        impl Driver for ClampAndRejectDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                self.next_poll = Instant::now() + TEST_POLL_INTERVAL;
                Ok(())
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                Some(self.next_poll)
            }

            fn get_rate(&self) -> f32 {
                self.state.rate.unwrap_or(50.0)
            }

            fn set_rate(&mut self, rate: f32) -> anyhow::Result<()> {
                self.rate_calls.fetch_add(1, super::Ordering::SeqCst);
                if rate > 80.0 {
                    return Err(anyhow!("rpc set_rate rejected"));
                }
                let clamped = rate.clamp(20.0, 70.0);
                Arc::make_mut(&mut self.state).rate = Some(clamped);
                self.revision += 1;
                Ok(())
            }

            fn option_state(&self) -> OptionState {
                (*self.state).clone()
            }

            fn option_state_snapshot(&self) -> Arc<OptionState> {
                Arc::clone(&self.state)
            }

            fn option_state_revision(&self) -> Option<u64> {
                Some(self.revision)
            }

            fn set_pitch_option(&mut self, pitch: f32) -> anyhow::Result<SetOptionOutcome> {
                self.pitch_calls.fetch_add(1, super::Ordering::SeqCst);
                if pitch < 0.0 {
                    return Err(anyhow!("rpc set_pitch rejected"));
                }
                let clamped = pitch.clamp(0.5, 0.85);
                Arc::make_mut(&mut self.state).pitch = Some(clamped);
                self.revision += 1;
                Ok(SetOptionOutcome::Accepted)
            }
        }

        let rate_calls = Arc::new(AtomicUsize::new(0));
        let pitch_calls = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicUsize::new(0));
        let mut driver = BoundedAsyncDriver::new(ClampAndRejectDriver {
            state: Arc::new(OptionState {
                rate: Some(50.0),
                rate_status: CapabilityStatus::Supported,
                pitch: Some(0.6),
                pitch_status: CapabilityStatus::Supported,
                ..OptionState::default()
            }),
            revision: 1,
            rate_calls: Arc::clone(&rate_calls),
            pitch_calls: Arc::clone(&pitch_calls),
            polls: Arc::clone(&polls),
            next_poll: Instant::now() + TEST_POLL_INTERVAL,
        })
        .unwrap();

        // Simulate the worker rejecting a pitch write (leaving driver revision
        // unchanged!) BEFORE `apply_optimistic_option` runs on the foreground.
        let pitch_status = driver.read_option_status(|state| state.pitch_status);
        let pitch_seq = driver.mailbox.enqueue_pitch(-1.0).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while pitch_calls.load(super::Ordering::SeqCst) < 1
            || driver.option_state.lock().unwrap().completed_seqs.pitch < pitch_seq
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for worker pitch rejection"
            );
            thread::sleep(Duration::from_millis(2));
        }
        driver.apply_optimistic_option(pitch_status, OptionField::Pitch, pitch_seq, -1.0);
        assert_eq!(driver.option_state_snapshot().pitch, Some(0.6));

        // Same worker-ahead race for a rejected rate write: neither snapshot
        // nor `get_rate()` may retain the rejected value.
        let rate_status = driver.read_option_status(|state| state.rate_status);
        let rate_seq = driver.mailbox.enqueue_rate(90.0).unwrap().unwrap();
        while rate_calls.load(super::Ordering::SeqCst) < 1
            || driver.option_state.lock().unwrap().completed_seqs.rate < rate_seq
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for worker rate rejection"
            );
            thread::sleep(Duration::from_millis(2));
        }
        driver.requested_rate = Some((rate_seq, 90.0));
        driver.apply_optimistic_option(rate_status, OptionField::Rate, rate_seq, 90.0);
        assert_eq!(driver.option_state_snapshot().rate, Some(50.0));
        assert_eq!(driver.get_rate(), 50.0);

        // Simulate worker-ahead clamped pitch write before `apply_optimistic_option`.
        let pitch_seq_2 = driver.mailbox.enqueue_pitch(0.95).unwrap().unwrap();
        while pitch_calls.load(super::Ordering::SeqCst) < 2
            || driver.option_state_snapshot().pitch != Some(0.85)
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for clamped pitch publish"
            );
            thread::sleep(Duration::from_millis(2));
        }
        driver.apply_optimistic_option(pitch_status, OptionField::Pitch, pitch_seq_2, 0.95);
        assert_eq!(driver.option_state_snapshot().pitch, Some(0.85));

        // Normal foreground-first clamped writes for both pitch and rate
        // reconcile cleanly and keep `get_rate()` aligned with `snapshot.rate`.
        assert_eq!(
            driver.set_pitch_option(0.2).unwrap(),
            SetOptionOutcome::Accepted
        );
        assert_eq!(
            driver.set_rate_option(80.0).unwrap(),
            SetOptionOutcome::Accepted
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        while pitch_calls.load(super::Ordering::SeqCst) < 3
            || rate_calls.load(super::Ordering::SeqCst) < 2
            || driver.option_state_snapshot().pitch != Some(0.5)
            || driver.option_state_snapshot().rate != Some(70.0)
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for reconciled clamped rate/pitch"
            );
            thread::sleep(Duration::from_millis(2));
        }
        let target_polls = polls.load(super::Ordering::SeqCst) + 3;
        while polls.load(super::Ordering::SeqCst) < target_polls {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for idle polls"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(driver.option_state_snapshot().pitch, Some(0.5));
        assert_eq!(driver.option_state_snapshot().rate, Some(70.0));
        assert_eq!(driver.get_rate(), 70.0);
    }

    #[test]
    fn completing_one_option_request_preserves_later_still_pending_option_fields() {
        use crate::speech::SetOptionOutcome;
        use std::sync::{Arc, mpsc};

        struct GatedOptionDriver {
            state: Arc<OptionState>,
            revision: u64,
            pitch_entered: mpsc::SyncSender<()>,
            pitch_release: mpsc::Receiver<()>,
            volume_entered: mpsc::SyncSender<()>,
            volume_release: mpsc::Receiver<()>,
        }

        impl Driver for GatedOptionDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }

            fn option_state(&self) -> OptionState {
                (*self.state).clone()
            }

            fn option_state_snapshot(&self) -> Arc<OptionState> {
                Arc::clone(&self.state)
            }

            fn option_state_revision(&self) -> Option<u64> {
                Some(self.revision)
            }

            fn set_pitch_option(&mut self, pitch: f32) -> anyhow::Result<SetOptionOutcome> {
                let _ = self.pitch_entered.send(());
                let _ = self.pitch_release.recv();
                let clamped = pitch.clamp(0.5, 0.85);
                Arc::make_mut(&mut self.state).pitch = Some(clamped);
                self.revision += 1;
                Ok(SetOptionOutcome::Accepted)
            }

            fn set_volume_option(&mut self, volume: f32) -> anyhow::Result<SetOptionOutcome> {
                let _ = self.volume_entered.send(());
                let _ = self.volume_release.recv();
                let clamped = volume.clamp(0.0, 0.6);
                Arc::make_mut(&mut self.state).volume = Some(clamped);
                self.revision += 1;
                Ok(SetOptionOutcome::Accepted)
            }
        }

        let (pitch_entered_tx, pitch_entered_rx) = mpsc::sync_channel(1);
        let (pitch_release_tx, pitch_release_rx) = mpsc::sync_channel(1);
        let (volume_entered_tx, volume_entered_rx) = mpsc::sync_channel(1);
        let (volume_release_tx, volume_release_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(GatedOptionDriver {
            state: Arc::new(OptionState {
                pitch: Some(0.6),
                pitch_status: CapabilityStatus::Supported,
                volume: Some(0.5),
                volume_status: CapabilityStatus::Supported,
                ..OptionState::default()
            }),
            revision: 1,
            pitch_entered: pitch_entered_tx,
            pitch_release: pitch_release_rx,
            volume_entered: volume_entered_tx,
            volume_release: volume_release_rx,
        })
        .unwrap();

        assert_eq!(
            driver.set_pitch_option(0.95).unwrap(),
            SetOptionOutcome::Accepted
        );
        pitch_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker entered pitch setter");

        // While pitch is in flight, queue volume optimistically (`0.9`).
        assert_eq!(
            driver.set_volume_option(0.9).unwrap(),
            SetOptionOutcome::Accepted
        );
        assert_eq!(driver.option_state_snapshot().volume, Some(0.9));

        // Let pitch finish (`0.95` clamped to `0.85`). Worker then immediately
        // enters `set_volume_option` and blocks before completing volume.
        pitch_release_tx.send(()).unwrap();
        volume_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker entered volume setter");

        // Pitch completion must publish `0.85` WITHOUT erasing the pending
        // optimistic `volume = Some(0.9)`.
        let deadline = Instant::now() + Duration::from_secs(1);
        while driver.option_state_snapshot().pitch != Some(0.85) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pitch completion"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(driver.option_state_snapshot().volume, Some(0.9));

        // Release volume (`0.9` clamped to `0.6`) and verify final convergence.
        volume_release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while driver.option_state_snapshot().volume != Some(0.6) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for volume completion"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(driver.option_state_snapshot().pitch, Some(0.85));
    }

    #[test]
    fn capability_transition_to_unsupported_clears_and_blocks_optimistic_writes() {
        use super::{OptionField, PublishedOptionSlot};
        use crate::speech::{SetOptionOutcome, SpeechServerSpec};
        use std::sync::{Arc, mpsc};

        // 1. Unit check on `PublishedOptionSlot`: `overlay_pending` clears pending
        // entries whose capability became Unsupported, and `record_optimistic`
        // refuses to write when the slot capability is not Supported.
        let mut slot = PublishedOptionSlot::new(Arc::new(OptionState {
            rate: Some(50.0),
            rate_status: CapabilityStatus::Supported,
            pitch: Some(1.0),
            pitch_status: CapabilityStatus::Supported,
            volume: Some(0.8),
            volume_status: CapabilityStatus::Supported,
            ..OptionState::default()
        }));
        slot.record_optimistic(OptionField::Rate, 1, 75.0);
        slot.record_optimistic(OptionField::Pitch, 1, 0.5);
        slot.record_optimistic(OptionField::Volume, 1, 0.4);

        let downgraded = Arc::new(OptionState {
            rate_status: CapabilityStatus::Unsupported,
            pitch_status: CapabilityStatus::Unsupported,
            volume_status: CapabilityStatus::Unsupported,
            ..OptionState::default()
        });
        slot.snapshot = slot.overlay_pending(downgraded);
        assert_eq!(slot.snapshot.rate, None);
        assert_eq!(slot.snapshot.pitch, None);
        assert_eq!(slot.snapshot.volume, None);
        assert!(slot.pending_rate.is_none());
        assert!(slot.pending_pitch.is_none());
        assert!(slot.pending_volume.is_none());

        // Losing-the-lock ordering: `record_optimistic` arrives after the slot
        // has already transitioned to `Unsupported` (even with `seq > completed`).
        slot.record_optimistic(OptionField::Rate, 2, 80.0);
        slot.record_optimistic(OptionField::Pitch, 2, 0.6);
        slot.record_optimistic(OptionField::Volume, 2, 0.3);
        assert_eq!(slot.snapshot.rate, None);
        assert_eq!(slot.snapshot.pitch, None);
        assert_eq!(slot.snapshot.volume, None);
        assert!(slot.pending_rate.is_none());
        assert!(slot.pending_pitch.is_none());
        assert!(slot.pending_volume.is_none());

        // 2. End-to-end worker check: server reconfiguration drops capability
        // support while an option request is in flight (`configure_server`
        // uses `push_front`, so it executes before a queued `SetPitch`).
        struct ReconfiguringDriver {
            state: Arc<OptionState>,
            revision: u64,
            configure_entered: mpsc::SyncSender<()>,
            configure_release: mpsc::Receiver<()>,
        }

        impl Driver for ReconfiguringDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }

            fn option_state(&self) -> OptionState {
                (*self.state).clone()
            }

            fn option_state_snapshot(&self) -> Arc<OptionState> {
                Arc::clone(&self.state)
            }

            fn option_state_revision(&self) -> Option<u64> {
                Some(self.revision)
            }

            fn configure_server(&mut self, _spec: SpeechServerSpec) -> anyhow::Result<()> {
                let _ = self.configure_entered.send(());
                let _ = self.configure_release.recv();
                self.state = Arc::new(OptionState {
                    pitch_status: CapabilityStatus::Unsupported,
                    ..OptionState::default()
                });
                self.revision += 1;
                Ok(())
            }

            fn set_pitch_option(&mut self, _pitch: f32) -> anyhow::Result<SetOptionOutcome> {
                Ok(SetOptionOutcome::Unsupported)
            }
        }

        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(ReconfiguringDriver {
            state: Arc::new(OptionState {
                pitch: Some(1.0),
                pitch_status: CapabilityStatus::Supported,
                ..OptionState::default()
            }),
            revision: 1,
            configure_entered: entered_tx,
            configure_release: release_rx,
        })
        .unwrap();

        driver.configure_server(SpeechServerSpec::Native).unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker entered configure_server");

        // Foreground reads `Supported` before `configure_server` publishes,
        // enqueues `SetPitch`, and applies optimistic `0.4`.
        assert_eq!(
            driver.set_pitch_option(0.4).unwrap(),
            SetOptionOutcome::Accepted
        );
        assert_eq!(driver.option_state_snapshot().pitch, Some(0.4));

        // Let `configure_server` finish and downgrade `pitch_status` to
        // `Unsupported`: `overlay_pending` must drop the pending `0.4`.
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while driver.option_state_snapshot().pitch_status != CapabilityStatus::Unsupported {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Unsupported capability publication"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(driver.option_state_snapshot().pitch, None);
    }

    #[test]
    fn idle_worker_without_pipe_or_deadline_performs_zero_periodic_polls() {
        use std::sync::{Arc, atomic::AtomicUsize};

        struct IdleDriver {
            polls: Arc<AtomicUsize>,
            spoken: mpsc::SyncSender<()>,
            dropped: mpsc::SyncSender<()>,
        }

        impl Drop for IdleDriver {
            fn drop(&mut self) {
                let _ = self.dropped.send(());
            }
        }

        impl Driver for IdleDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                let _ = self.spoken.send(());
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                Ok(())
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let (spoken_tx, spoken_rx) = mpsc::sync_channel(1);
        let (dropped_tx, dropped_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(IdleDriver {
            polls: Arc::clone(&polls),
            spoken: spoken_tx,
            dropped: dropped_tx,
        })
        .unwrap();

        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), 0);

        driver.speak("wake", false).unwrap();
        spoken_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("mailbox request wakes idle worker promptly");

        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), 0);

        let shutdown_started = Instant::now();
        driver.shutdown();
        dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker thread must exit and drop driver on shutdown");
        assert!(shutdown_started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn backup_wake_pipe_breaks_sleeping_worker_when_waker_fails() {
        use std::sync::{Arc, atomic::AtomicUsize};

        struct ParkedDriver {
            polls: Arc<AtomicUsize>,
            idle_entered: mpsc::SyncSender<()>,
            spoken: mpsc::SyncSender<()>,
            dropped: mpsc::SyncSender<()>,
        }

        impl Drop for ParkedDriver {
            fn drop(&mut self) {
                let _ = self.dropped.send(());
            }
        }

        impl Driver for ParkedDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                let _ = self.spoken.send(());
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                Ok(())
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                let _ = self.idle_entered.try_send(());
                None
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let (idle_tx, idle_rx) = mpsc::sync_channel(4);
        let (spoken_tx, spoken_rx) = mpsc::sync_channel(2);
        let (dropped_tx, dropped_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(ParkedDriver {
            polls: Arc::clone(&polls),
            idle_entered: idle_tx,
            spoken: spoken_tx,
            dropped: dropped_tx,
        })
        .unwrap();

        idle_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker entered idle wait");
        thread::sleep(Duration::from_millis(30));
        while idle_rx.try_recv().is_ok() {}

        // Fail `Waker::wake()` AFTER the worker is already parked inside `Poll::poll(None)`.
        // The nonblocking backup wake pipe must wake the worker immediately.
        driver
            .mailbox
            .force_wake_error
            .store(true, super::Ordering::Release);
        driver.speak("wake via backup pipe", false).unwrap();
        spoken_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("backup wake pipe must break sleeping Poll::poll(None)");
        assert!(!driver.mailbox.wake_failed());

        idle_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker drained wake pipe and re-entered idle wait");
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), 0);

        // Shutdown must also break `Poll::poll(None)` via the backup pipe when `Waker` fails.
        driver.shutdown();
        dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker thread must exit and drop driver on shutdown via backup pipe");
    }

    #[test]
    fn wake_failure_bounds_idle_wait_and_recovers_to_zero_hz() {
        use std::sync::{Arc, Mutex, atomic::AtomicUsize};

        struct WakeFailDriver {
            polls: Arc<AtomicUsize>,
            mailbox_slot: Arc<Mutex<Option<Arc<Mailbox>>>>,
            arm_wake_failure: Arc<super::AtomicBool>,
            spoken: mpsc::SyncSender<()>,
            stopped: mpsc::SyncSender<()>,
        }

        impl Driver for WakeFailDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                if self.arm_wake_failure.swap(false, super::Ordering::SeqCst)
                    && let Some(mailbox) = self.mailbox_slot.lock().unwrap().as_ref()
                {
                    mailbox.wake_failed.store(true, super::Ordering::Release);
                }
                let _ = self.spoken.send(());
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                let _ = self.stopped.send(());
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                Ok(())
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let mailbox_slot = Arc::new(Mutex::new(None));
        let arm_wake_failure = Arc::new(super::AtomicBool::new(true));
        let (spoken_tx, spoken_rx) = mpsc::sync_channel(4);
        let (stopped_tx, stopped_rx) = mpsc::sync_channel(1);
        let mut driver = BoundedAsyncDriver::new(WakeFailDriver {
            polls: Arc::clone(&polls),
            mailbox_slot: Arc::clone(&mailbox_slot),
            arm_wake_failure,
            spoken: spoken_tx,
            stopped: stopped_tx,
        })
        .unwrap();
        *mailbox_slot.lock().unwrap() = Some(Arc::clone(&driver.mailbox));

        driver.speak("arm failed wake", false).unwrap();
        spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(driver.mailbox.wake_failed());

        // Simulate a request queued when `waker.wake()` failed (no waker notification).
        // The worker must still wake within bounded 10 ms fallback timeout, not hang forever.
        {
            let mut state = driver.mailbox.lock().unwrap();
            state.requests.push_back(Request::Cancel);
        }
        stopped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("queued request must not strand when wake_failed is true");
        assert!(driver.mailbox.wake_failed());

        // Next successful `wake_worker()` clears `wake_failed` and restores 0 Hz idle.
        driver.speak("recover wake", false).unwrap();
        spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!driver.mailbox.wake_failed());
        assert_eq!(polls.load(super::Ordering::SeqCst), 0);

        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), 0);

        driver.shutdown();
    }

    #[test]
    fn scheduled_deadline_wakes_worker_once_and_returns_to_zero_hz() {
        use std::sync::{Arc, atomic::AtomicUsize};

        struct DeadlineDriver {
            deadline: Option<Instant>,
            polls: Arc<AtomicUsize>,
            polled_at: mpsc::SyncSender<Instant>,
        }

        impl Driver for DeadlineDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                self.deadline = Some(Instant::now() + Duration::from_millis(45));
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                self.deadline = None;
                let _ = self.polled_at.send(Instant::now());
                Ok(())
            }

            fn next_poll_deadline(&self) -> Option<Instant> {
                self.deadline
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let (polled_tx, polled_rx) = mpsc::sync_channel(4);
        let mut driver = BoundedAsyncDriver::new(DeadlineDriver {
            deadline: None,
            polls: Arc::clone(&polls),
            polled_at: polled_tx,
        })
        .unwrap();

        thread::sleep(Duration::from_millis(80));
        assert_eq!(polls.load(super::Ordering::SeqCst), 0);

        let armed_at = Instant::now();
        driver.speak("arm deadline", false).unwrap();
        let fired_at = polled_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("deadline woke idle worker");
        assert!(fired_at.duration_since(armed_at) >= Duration::from_millis(35));
        assert_eq!(polls.load(super::Ordering::SeqCst), 1);

        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_event_source_registration_uses_bounded_backoff_and_clears_on_detach() {
        use std::{
            fs::File,
            os::fd::{AsFd, BorrowedFd},
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, AtomicUsize},
            },
        };

        struct FallbackSourceDriver {
            pipe_read: File,
            source: Arc<Mutex<Option<u64>>>,
            polls: Arc<AtomicUsize>,
            spoken: mpsc::SyncSender<()>,
        }

        impl Driver for FallbackSourceDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
                let _ = self.spoken.send(());
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn poll(&mut self) -> anyhow::Result<()> {
                self.polls.fetch_add(1, super::Ordering::SeqCst);
                Ok(())
            }

            fn event_source(&self) -> Option<(u64, BorrowedFd<'_>)> {
                self.source
                    .lock()
                    .unwrap()
                    .map(|gen_id| (gen_id, self.pipe_read.as_fd()))
            }

            fn get_rate(&self) -> f32 {
                50.0
            }

            fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }

        #[derive(Clone, Copy, Debug)]
        struct Attempt {
            generation: u64,
            succeeded: bool,
            at: Instant,
        }

        let fail_registration = Arc::new(AtomicBool::new(true));
        let (attempt_tx, attempt_rx) = mpsc::channel::<Attempt>();
        let (read_fd, _write_fd) = nix::unistd::pipe().expect("create pipe");
        let pipe_read = File::from(read_fd);
        let source = Arc::new(Mutex::new(Some(1)));
        let polls = Arc::new(AtomicUsize::new(0));
        let (spoken_tx, spoken_rx) = mpsc::sync_channel(4);

        let fail_in_reg = Arc::clone(&fail_registration);
        let mut driver = BoundedAsyncDriver::new_with_registrar(
            FallbackSourceDriver {
                pipe_read,
                source: Arc::clone(&source),
                polls: Arc::clone(&polls),
                spoken: spoken_tx,
            },
            None,
            move |gen_id, poll, fd| {
                if fail_in_reg.load(super::Ordering::SeqCst) {
                    let _ = attempt_tx.send(Attempt {
                        generation: gen_id,
                        succeeded: false,
                        at: Instant::now(),
                    });
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                let result = super::register_event_source(gen_id, poll, fd);
                let _ = attempt_tx.send(Attempt {
                    generation: gen_id,
                    succeeded: result.is_ok(),
                    at: Instant::now(),
                });
                result
            },
        )
        .unwrap();

        // Wait for initial gen-1 fallback registration, interrupt backoff mid-wait via Waker,
        // and verify retry backoff paces retries rather than tight-loop spinning using timestamps
        // captured inside the registrar closure.
        let first = attempt_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!((first.generation, first.succeeded), (1, false));
        driver.speak("interrupt backoff", false).unwrap();
        spoken_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("waker processed speak during backoff");
        let retry_deadline = Instant::now() + Duration::from_secs(1);
        let mut last_attempt = first;
        for _ in 0..2 {
            let Some(remaining) = retry_deadline.checked_duration_since(Instant::now()) else {
                panic!("fallback registration did not emit retries before deadline");
            };
            let attempt = attempt_rx.recv_timeout(remaining).unwrap();
            assert_eq!((attempt.generation, attempt.succeeded), (1, false));
            assert!(attempt.at <= retry_deadline);
            last_attempt = attempt;
        }
        assert!(
            last_attempt.at.duration_since(first.at) >= Duration::from_millis(12),
            "fallback registration retries must pace via 10 ms backoff, not spin"
        );
        assert!(polls.load(super::Ordering::SeqCst) >= 1);

        // Detaching the source (`None`) must clear fallback cleanly and freeze at 0 Hz.
        *source.lock().unwrap() = None;
        driver.speak("detach 1", false).unwrap();
        spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // A second request only runs after `sync_event_source` following the first.
        driver.speak("detach 2", false).unwrap();
        spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        while attempt_rx.try_recv().is_ok() {}
        let after_detach = polls.load(super::Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), after_detach);
        assert!(
            attempt_rx.try_recv().is_err(),
            "detaching source must stop fallback registration retries"
        );

        // Attaching gen 2 while failing enters fallback, then clearing failure
        // allows the 10 ms retry to reattach into `Registered` (0 Hz).
        *source.lock().unwrap() = Some(2);
        driver.speak("attach gen 2 failing", false).unwrap();
        spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let gen2_first = attempt_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!((gen2_first.generation, gen2_first.succeeded), (2, false));

        fail_registration.store(false, super::Ordering::SeqCst);
        let recovery_deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let Some(remaining) = recovery_deadline.checked_duration_since(Instant::now()) else {
                panic!("fallback did not recover to Registered on gen 2 before deadline");
            };
            match attempt_rx.recv_timeout(remaining) {
                Ok(Attempt {
                    generation: 2,
                    succeeded: true,
                    at,
                }) => {
                    assert!(
                        at <= recovery_deadline,
                        "gen 2 recovery timestamp exceeded outer deadline"
                    );
                    break;
                }
                Ok(Attempt {
                    generation: 2,
                    succeeded: false,
                    ..
                }) => continue,
                Ok(other) => {
                    panic!("unexpected registration attempt during gen 2 recovery: {other:?}")
                }
                Err(error) => panic!("fallback did not recover to Registered on gen 2: {error}"),
            }
        }
        // Barrier ensures the single poll tick accompanying `(2, true)` finished.
        driver.speak("after recover barrier", false).unwrap();
        spoken_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let after_recover = polls.load(super::Ordering::SeqCst);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(polls.load(super::Ordering::SeqCst), after_recover);
        assert!(
            attempt_rx.try_recv().is_err(),
            "recovered Registered source must stay at 0 Hz without retries"
        );

        driver.shutdown();
    }
}
