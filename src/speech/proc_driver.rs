use super::{
    manager::Host,
    protocol::{
        AcceptedResult, BackendInfo, ClientCapabilities, ControlCapabilities, CurrentVoiceResult,
        MAX_JSON_SAFE_INTEGER, NORMAL_RATE, PauseResult, PitchResult, ProtocolRange, RateResult,
        SetVoiceParams, SettingCapabilities, SpeechCapabilities, SpeechEventNotification,
        StopSupport, UtteranceId, UtteranceParams, VoiceInfo, VoiceListResult, VolumeResult,
        rate_is_normalized,
    },
};
use crate::proc_server_common::{
    InitializeParams, InitializeResult, MAX_RPC_FRAME_BYTES, PeerInfo,
};
use anyhow::Result as DriverResult;
use mio::{Events, Interest, Poll, Token};
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(1);

const STDOUT_TOKEN: Token = Token(0);
const STDIN_TOKEN: Token = Token(1);

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("spawn proc driver {path}")]
    Spawn {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("capture proc driver stdin")]
    MissingStdin,
    #[error("capture proc driver stdout")]
    MissingStdout,
    #[error("serialize RPC request")]
    Serialize(#[source] serde_json::Error),
    #[error("RPC request frame is {size} bytes; maximum is {limit}")]
    RequestFrameTooLarge { size: usize, limit: usize },
    #[error("{operation}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("proc driver closed stdout while waiting for response")]
    Closed,
    #[error("RPC {method:?} timed out after {timeout:?}")]
    Timeout { method: String, timeout: Duration },
    #[error("RPC response frame exceeds {limit} bytes")]
    ResponseFrameTooLarge { limit: usize },
    #[error("parse RPC response")]
    Parse(#[source] serde_json::Error),
    #[error("proc driver returned unsupported JSON-RPC version {0:?}")]
    ProtocolVersion(String),
    #[error("invalid RPC response: {0}")]
    InvalidResponse(String),
    #[error("speech protocol version {actual:?} is incompatible; expected {expected:?}")]
    SpeechProtocolVersion {
        expected: &'static str,
        actual: String,
    },
    #[error("speech server did not advertise required capability {0:?}")]
    MissingCapability(&'static str),
    #[error("proc driver transport is no longer usable")]
    Unavailable,
    #[error("proc driver RPC error {code}: {message}{data}")]
    Rpc {
        code: i64,
        message: String,
        data: String,
    },
}

impl Error {
    /// Whether the process/transport must be replaced before another call.
    #[must_use]
    pub fn is_transport_failure(&self) -> bool {
        matches!(
            self,
            Self::Spawn { .. }
                | Self::MissingStdin
                | Self::MissingStdout
                | Self::Io { .. }
                | Self::Closed
                | Self::Timeout { .. }
                | Self::ResponseFrameTooLarge { .. }
                | Self::Parse(_)
                | Self::ProtocolVersion(_)
                | Self::InvalidResponse(_)
                | Self::SpeechProtocolVersion { .. }
                | Self::MissingCapability(_)
                | Self::Unavailable
        )
    }
}

fn io_error(operation: &'static str) -> impl FnOnce(std::io::Error) -> Error {
    move |source| Error::Io { operation, source }
}

#[derive(Clone, Copy, Debug)]
pub struct RpcTimeouts {
    pub initialize: Duration,
    pub call: Duration,
}

impl Default for RpcTimeouts {
    fn default() -> Self {
        Self {
            initialize: DEFAULT_INITIALIZE_TIMEOUT,
            call: DEFAULT_RPC_TIMEOUT,
        }
    }
}

#[derive(Serialize)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

pub struct ProcDriver {
    child: Arc<Mutex<Child>>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    poll: Poll,
    events: Events,
    request_buf: Vec<u8>,
    response_buf: ResponseFrames,
    next_id: u64,
    rate: f32,
    timeouts: RpcTimeouts,
    legacy_protocol: bool,
    selected_minor: u16,
    backend: Option<BackendInfo>,
    capabilities: SpeechCapabilities,
    event_inbox: EventInbox,
    next_compatibility_id: u64,
    last_compatibility_id: Option<UtteranceId>,
    unavailable: bool,
}

/// Newline-delimited response frames shared by synchronous calls and idle
/// notification reads. Limits include the newline and apply per frame, not
/// per pipe read. At most one read chunk beyond an incomplete frame is retained.
#[derive(Default)]
struct ResponseFrames {
    pending: Vec<u8>,
    scanned: usize,
}

impl ResponseFrames {
    fn next_frame(&mut self) -> Result<Option<Vec<u8>>> {
        if let Some(offset) = self.pending[self.scanned..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let end = self.scanned + offset + 1;
            if end > MAX_RPC_FRAME_BYTES {
                return Err(Error::ResponseFrameTooLarge {
                    limit: MAX_RPC_FRAME_BYTES,
                });
            }
            self.scanned = 0;
            return Ok(Some(self.pending.drain(..end).collect()));
        }
        if self.pending.len() >= MAX_RPC_FRAME_BYTES {
            return Err(Error::ResponseFrameTooLarge {
                limit: MAX_RPC_FRAME_BYTES,
            });
        }
        self.scanned = self.pending.len();
        Ok(None)
    }

    fn has_ready_work(&self) -> bool {
        self.pending.len() >= MAX_RPC_FRAME_BYTES
            || self
                .pending
                .get(self.scanned..)
                .is_some_and(|rest| rest.contains(&b'\n'))
    }

    /// Returns false when the nonblocking pipe has no more readable bytes.
    /// EOF, including a truncated final frame, remains a transport failure.
    fn read_from(&mut self, reader: &mut impl Read, operation: &'static str) -> Result<bool> {
        let mut chunk = [0u8; 8192];
        match reader.read(&mut chunk) {
            Ok(0) => Err(Error::Closed),
            Ok(read) => {
                self.pending.extend_from_slice(&chunk[..read]);
                Ok(true)
            }
            // Yield to the caller so synchronous reads recheck their deadline.
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(io_error(operation)(error)),
        }
    }
}

#[derive(Default)]
struct EventInbox {
    pending: VecDeque<SpeechEventNotification>,
    deferred_error: Option<Error>,
}

impl EventInbox {
    fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.deferred_error.is_none()
    }

    fn has_deferred_error(&self) -> bool {
        self.deferred_error.is_some()
    }

    fn push(&mut self, event: SpeechEventNotification) {
        self.pending.push_back(event);
    }

    fn defer_error(&mut self, error: Error) {
        self.deferred_error = Some(error);
    }

    /// Takes the next observable event-stream state, preserving wire order.
    ///
    /// A transport error can only be observed after every notification that
    /// was decoded before it. `None` means the caller must probe the pipe for
    /// more input.
    fn take_ready(&mut self) -> Option<Result<Vec<SpeechEventNotification>>> {
        if !self.pending.is_empty() {
            return Some(Ok(self.pending.drain(..).collect()));
        }
        self.deferred_error.take().map(Err)
    }
}

#[derive(Clone)]
pub struct TerminationHandle(Arc<Mutex<Child>>);

impl TerminationHandle {
    /// Interrupts a driver blocked in pipe I/O without waiting for its worker.
    pub fn terminate(&self) {
        // The worker may already hold this lock while reaping a child it has
        // killed after an RPC failure. Shutdown is a foreground operation and
        // must not wait behind that reap; in the contended case the child has
        // already received its terminating signal.
        match self.0.try_lock() {
            Ok(mut child) => {
                let _ = child.kill();
            }
            Err(std::sync::TryLockError::Poisoned(error)) => {
                let _ = error.into_inner().kill();
            }
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
    }

    /// Terminates and synchronously reaps the speech server process.
    pub fn terminate_and_reap(&self) -> std::io::Result<ExitStatus> {
        let mut child = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("proc driver child lock is poisoned"))?;
        let _ = child.kill();
        child.wait()
    }
}

impl ProcDriver {
    pub fn new(path: &Path) -> Result<Self> {
        Self::new_with_args_and_timeouts(path, std::iter::empty::<&OsStr>(), RpcTimeouts::default())
    }

    pub fn new_with_args<I, S>(path: &Path, args: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::new_with_args_and_timeouts(path, args, RpcTimeouts::default())
    }

    pub fn new_with_timeout(path: &Path, timeout: Duration) -> Result<Self> {
        Self::new_with_args_and_timeouts(
            path,
            std::iter::empty::<&OsStr>(),
            RpcTimeouts {
                initialize: timeout,
                call: timeout,
            },
        )
    }

    pub fn new_with_args_and_timeouts<I, S>(
        path: &Path,
        args: I,
        timeouts: RpcTimeouts,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::new_with_args_and_registration(path, args, timeouts, |_| {})
    }

    /// Spawns a driver and publishes its termination handle before initialize.
    ///
    /// The registration callback must not block. It runs after both child
    /// pipes are captured but before nonblocking setup and the initialize RPC,
    /// allowing another thread to interrupt a startup handshake during
    /// shutdown.
    pub fn new_with_args_and_registration<I, S, F>(
        path: &Path,
        args: I,
        timeouts: RpcTimeouts,
        register: F,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        F: FnOnce(TerminationHandle),
    {
        let mut child = Command::new(path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|source| Error::Spawn {
                path: path.display().to_string(),
                source,
            })?;
        let Some(stdin) = child.stdin.take() else {
            terminate_and_reap_child(&mut child);
            return Err(Error::MissingStdin);
        };
        let Some(stdout) = child.stdout.take() else {
            terminate_and_reap_child(&mut child);
            return Err(Error::MissingStdout);
        };
        let child = Arc::new(Mutex::new(child));
        register(TerminationHandle(Arc::clone(&child)));

        if let Err(error) = make_nonblocking(stdin.as_fd(), "make RPC stdin nonblocking") {
            terminate_and_reap_shared_child(&child);
            return Err(error);
        }
        if let Err(error) = make_nonblocking(stdout.as_fd(), "make RPC stdout nonblocking") {
            terminate_and_reap_shared_child(&child);
            return Err(error);
        }
        let poll = match Poll::new().map_err(io_error("create RPC poll")) {
            Ok(poll) => poll,
            Err(error) => {
                terminate_and_reap_shared_child(&child);
                return Err(error);
            }
        };
        let stdout_fd = stdout.as_raw_fd();
        if let Err(error) = poll
            .registry()
            .register(
                &mut mio::unix::SourceFd(&stdout_fd),
                STDOUT_TOKEN,
                Interest::READABLE,
            )
            .map_err(io_error("register RPC stdout"))
        {
            terminate_and_reap_shared_child(&child);
            return Err(error);
        }

        let mut driver = Self {
            child,
            stdin,
            stdout,
            poll,
            events: Events::with_capacity(4),
            request_buf: Vec::with_capacity(256),
            response_buf: ResponseFrames::default(),
            next_id: 1,
            rate: NORMAL_RATE,
            timeouts,
            legacy_protocol: false,
            selected_minor: 0,
            backend: None,
            capabilities: SpeechCapabilities::default(),
            event_inbox: EventInbox::default(),
            next_compatibility_id: 1,
            last_compatibility_id: None,
            unavailable: false,
        };
        driver.initialize()?;
        Ok(driver)
    }

    #[must_use]
    pub fn termination_handle(&self) -> TerminationHandle {
        TerminationHandle(Arc::clone(&self.child))
    }

    #[must_use]
    pub fn is_legacy_protocol(&self) -> bool {
        self.legacy_protocol
    }

    /// Compatibility convenience for direct process-driver tests and tools.
    /// Production sequencing uses [`Host`] through `SpeechManager`.
    pub fn speak(&mut self, text: &str, interrupt: bool) -> DriverResult<()> {
        let id = UtteranceId::new(format!("direct-{}", self.next_compatibility_id));
        self.next_compatibility_id = self.next_compatibility_id.wrapping_add(1);
        Host::speak(self, &id, text, interrupt)?;
        self.last_compatibility_id = Some(id);
        Ok(())
    }

    pub fn stop(&mut self) -> DriverResult<()> {
        let id = self
            .last_compatibility_id
            .take()
            .unwrap_or_else(|| UtteranceId::new("direct-none"));
        Host::stop(self, &id)
    }

    #[must_use]
    pub fn get_rate(&self) -> f32 {
        self.rate
    }

    pub fn set_rate(&mut self, rate: f32) -> DriverResult<()> {
        Host::set_rate(self, rate).map(|_| ())
    }

    fn initialize(&mut self) -> Result<()> {
        let result = match self.call_with_timeout(
            "initialize",
            Some(
                serde_json::to_value(InitializeParams {
                    protocol: ProtocolRange::normalized_rate(),
                    client: PeerInfo {
                        name: "lector".to_owned(),
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                    },
                    client_capabilities: ClientCapabilities::default(),
                })
                .map_err(Error::Serialize)?,
            ),
            self.timeouts.initialize,
        ) {
            Ok(result) => result,
            Err(Error::Rpc { code: -32601, .. }) => {
                return self.accept_unversioned_legacy();
            }
            Err(Error::Rpc { code: -32001, .. }) => {
                return self.initialize_version_one();
            }
            Err(error) => return Err(error),
        };
        let initialized: InitializeResult = serde_json::from_value(result).map_err(|error| {
            Error::InvalidResponse(format!("invalid initialize result: {error}"))
        })?;
        if !ProtocolRange::normalized_rate().supports(initialized.protocol) {
            return Err(Error::SpeechProtocolVersion {
                expected: "2.2",
                actual: format!(
                    "{}.{}",
                    initialized.protocol.major, initialized.protocol.minor
                ),
            });
        }
        if initialized.server.name.is_empty() || initialized.server.version.is_empty() {
            return Err(Error::InvalidResponse(
                "initialize result has an empty server name or version".to_owned(),
            ));
        }
        if initialized
            .backend
            .as_ref()
            .is_some_and(|backend| backend.id.is_empty() || backend.name.is_empty())
        {
            return Err(Error::InvalidResponse(
                "initialize result has an empty backend ID or name".to_owned(),
            ));
        }
        if !initialized.capabilities.controls.stop.is_supported() {
            return Err(Error::MissingCapability("controls.stop"));
        }
        self.selected_minor = initialized.protocol.minor;
        self.backend = initialized.backend;
        self.capabilities = initialized
            .capabilities
            .for_protocol_version(initialized.protocol);
        Ok(())
    }

    fn accept_unversioned_legacy(&mut self) -> Result<()> {
        self.legacy_protocol = true;
        self.capabilities = legacy_capabilities();
        Ok(())
    }

    fn initialize_version_one(&mut self) -> Result<()> {
        let result = self.call_with_timeout(
            "initialize",
            Some(json!({
                "protocol_version": "1.0",
                "client": {
                    "name": "lector",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            self.timeouts.initialize,
        )?;
        let protocol = result
            .get("protocol_version")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::InvalidResponse(
                    "version 1 initialize result is missing protocol_version".to_owned(),
                )
            })?;
        if protocol != "1.0" {
            return Err(Error::SpeechProtocolVersion {
                expected: "1.0",
                actual: protocol.to_owned(),
            });
        }
        let capabilities = result
            .get("capabilities")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                Error::InvalidResponse(
                    "version 1 initialize result is missing capabilities".to_owned(),
                )
            })?;
        for name in ["speak", "stop", "set_rate", "rpc_discover"] {
            if capabilities.get(name).and_then(Value::as_bool) != Some(true) {
                return Err(Error::MissingCapability(name));
            }
        }
        self.legacy_protocol = true;
        self.capabilities = legacy_capabilities();
        Ok(())
    }

    fn call(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.call_with_timeout(method, params, self.timeouts.call)
    }

    fn call_with_timeout(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        if self.unavailable {
            return Err(Error::Unavailable);
        }
        let result = self.call_inner(method, params, timeout);
        if result
            .as_ref()
            .is_err_and(|error| error.is_transport_failure())
        {
            self.fail_transport();
        }
        result
    }

    fn call_inner(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let started = Instant::now();
        let deadline = started.checked_add(timeout).unwrap_or(started);
        let id = self.next_id;
        self.next_id = if id >= MAX_JSON_SAFE_INTEGER {
            1
        } else {
            id + 1
        };
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        self.request_buf.clear();
        serde_json::to_writer(&mut self.request_buf, &request).map_err(Error::Serialize)?;
        self.request_buf.push(b'\n');
        if self.request_buf.len() > MAX_RPC_FRAME_BYTES {
            return Err(Error::RequestFrameTooLarge {
                size: self.request_buf.len(),
                limit: MAX_RPC_FRAME_BYTES,
            });
        }

        self.write_request(deadline, method, timeout)?;
        loop {
            let frame = self.read_response(deadline, method, timeout)?;
            let message: Value = serde_json::from_slice(&frame).map_err(Error::Parse)?;
            if message.get("method").is_some() {
                self.handle_notification(message)?;
                continue;
            }
            return parse_response_value(message, id);
        }
    }

    fn write_request(&mut self, deadline: Instant, method: &str, timeout: Duration) -> Result<()> {
        let mut written = 0;
        while written < self.request_buf.len() {
            check_deadline(deadline, method, timeout)?;
            match self.stdin.write(&self.request_buf[written..]) {
                Ok(0) => {
                    return Err(io_error("write RPC request")(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "speech server accepted zero bytes",
                    )));
                }
                Ok(count) => written += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    self.wait_for_stdin(deadline, method, timeout)?;
                }
                Err(error) => return Err(io_error("write RPC request")(error)),
            }
        }
        Ok(())
    }

    fn wait_for_stdin(&mut self, deadline: Instant, method: &str, timeout: Duration) -> Result<()> {
        let stdin_fd = self.stdin.as_raw_fd();
        self.poll
            .registry()
            .register(
                &mut mio::unix::SourceFd(&stdin_fd),
                STDIN_TOKEN,
                Interest::WRITABLE,
            )
            .map_err(io_error("register RPC stdin"))?;
        let waited = self.wait_for(STDIN_TOKEN, deadline, method, timeout);
        let deregistered = self
            .poll
            .registry()
            .deregister(&mut mio::unix::SourceFd(&stdin_fd))
            .map_err(io_error("deregister RPC stdin"));
        waited.and(deregistered)
    }

    fn read_response(
        &mut self,
        deadline: Instant,
        method: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        loop {
            check_deadline(deadline, method, timeout)?;
            if let Some(frame) = self.response_buf.next_frame()? {
                return Ok(frame);
            }
            if !self
                .response_buf
                .read_from(&mut self.stdout, "read RPC response")?
            {
                self.wait_for(STDOUT_TOKEN, deadline, method, timeout)?;
            }
        }
    }

    fn wait_for(
        &mut self,
        token: Token,
        deadline: Instant,
        method: &str,
        timeout: Duration,
    ) -> Result<()> {
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(Error::Timeout {
                    method: method.to_owned(),
                    timeout,
                });
            };
            match self.poll.poll(&mut self.events, Some(remaining)) {
                Ok(()) => {
                    if self.events.iter().any(|event| event.token() == token) {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout {
                            method: method.to_owned(),
                            timeout,
                        });
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error("poll RPC pipe")(error)),
            }
        }
    }

    fn handle_notification(&mut self, message: Value) -> Result<()> {
        let object = message.as_object().ok_or_else(|| {
            Error::InvalidResponse("server notification must be an object".to_owned())
        })?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(Error::InvalidResponse(
                "server notification jsonrpc must be 2.0".to_owned(),
            ));
        }
        if object.contains_key("id") {
            return Err(Error::InvalidResponse(
                "server-to-client requests are not supported".to_owned(),
            ));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Err(Error::InvalidResponse(
                "server notification is missing method".to_owned(),
            ));
        };
        if method != "speech.event" {
            // Additive notifications are deliberately ignorable.
            return Ok(());
        }
        let params = object.get("params").cloned().ok_or_else(|| {
            Error::InvalidResponse("speech.event notification is missing params".to_owned())
        })?;
        let event: SpeechEventNotification = serde_json::from_value(params).map_err(|error| {
            Error::InvalidResponse(format!("invalid speech.event notification: {error}"))
        })?;
        if !event.utterance_id.is_valid() {
            return Err(Error::InvalidResponse(
                "speech.event has an invalid utteranceId".to_owned(),
            ));
        }
        if event.sequence > MAX_JSON_SAFE_INTEGER {
            return Err(Error::InvalidResponse(
                "speech.event sequence exceeds the JSON safe-integer range".to_owned(),
            ));
        }
        self.event_inbox.push(event);
        Ok(())
    }

    fn read_available_notifications(&mut self) -> Result<()> {
        loop {
            while let Some(frame) = self.response_buf.next_frame()? {
                let message: Value = serde_json::from_slice(&frame).map_err(Error::Parse)?;
                if message.get("method").is_none() {
                    return Err(Error::InvalidResponse(
                        "received an RPC response with no outstanding request".to_owned(),
                    ));
                }
                self.handle_notification(message)?;
            }
            if !self
                .response_buf
                .read_from(&mut self.stdout, "read RPC notification")?
            {
                return Ok(());
            }
        }
    }
}

impl Host for ProcDriver {
    fn capabilities(&self) -> &SpeechCapabilities {
        &self.capabilities
    }

    fn supports_directional_overlay(&self) -> bool {
        self.selected_minor >= super::protocol::DIRECTIONAL_OVERLAY_PROTOCOL_MINOR
    }

    fn supports_program_status_cue(&self) -> bool {
        self.selected_minor >= super::protocol::PROGRAM_STATUS_CUE_PROTOCOL_MINOR
    }

    fn play_status_cue(&mut self) -> DriverResult<bool> {
        if self.selected_minor < super::protocol::IMMEDIATE_STATUS_CUE_PROTOCOL_MINOR {
            return Ok(false);
        }
        let result = match self.call("speech.playStatusCue", None) {
            Ok(result) => result,
            Err(Error::Rpc { .. }) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        result["played"].as_bool().ok_or_else(|| {
            self.invalid_response("speech.playStatusCue result must contain a boolean played")
        })
    }

    fn supports_link_exit(&self) -> bool {
        self.selected_minor >= super::protocol::LINK_EXIT_PROTOCOL_MINOR
    }

    fn supports_standalone_pair(&self) -> bool {
        self.selected_minor >= super::protocol::STANDALONE_CUE_PAIR_PROTOCOL_MINOR
    }

    fn backend_info(&self) -> Option<&BackendInfo> {
        self.backend.as_ref()
    }

    fn has_legacy_queue(&self) -> bool {
        self.legacy_protocol
    }

    fn speak(&mut self, id: &UtteranceId, text: &str, legacy_interrupt: bool) -> DriverResult<()> {
        self.speak_with_cues(id, text, legacy_interrupt, &[])
    }

    fn speak_with_cues(
        &mut self,
        id: &UtteranceId,
        text: &str,
        legacy_interrupt: bool,
        cues: &[super::protocol::SoundCueAt],
    ) -> DriverResult<()> {
        let (method, params) = if self.legacy_protocol {
            (
                "speak",
                json!({ "text": text, "interrupt": legacy_interrupt }),
            )
        } else if cues.is_empty() {
            ("speech.speak", json!({ "utteranceId": id, "text": text }))
        } else {
            (
                "speech.speak",
                json!({ "utteranceId": id, "text": text, "cues": cues }),
            )
        };
        let result = self.call(method, Some(params))?;
        if self.legacy_protocol {
            self.expect_null_result("speak", result)
        } else {
            self.expect_accepted_result("speech.speak", result)
        }
    }

    fn stop(&mut self, id: &UtteranceId) -> DriverResult<()> {
        let result = if self.legacy_protocol {
            self.call("stop", None)?
        } else {
            self.call(
                "speech.stop",
                Some(
                    serde_json::to_value(UtteranceParams {
                        utterance_id: id.clone(),
                    })
                    .map_err(Error::Serialize)?,
                ),
            )?
        };
        if self.legacy_protocol {
            self.expect_null_result("stop", result)
        } else {
            self.expect_accepted_result("speech.stop", result)
        }
    }

    fn pause(&mut self, id: &UtteranceId) -> DriverResult<PauseResult> {
        let result = self.call("speech.pause", Some(json!({ "utteranceId": id })))?;
        self.deserialize_result("speech.pause", result)
    }

    fn resume(&mut self, id: &UtteranceId) -> DriverResult<()> {
        let result = self.call("speech.resume", Some(json!({ "utteranceId": id })))?;
        self.expect_accepted_result("speech.resume", result)
    }

    fn get_rate(&mut self) -> DriverResult<f32> {
        if self.legacy_protocol {
            return Ok(self.rate);
        }
        let result = self.call("speech.getRate", None)?;
        self.parse_rate_result("speech.getRate", result)
    }

    fn set_rate(&mut self, rate: f32) -> DriverResult<f32> {
        if !rate_is_normalized(rate) {
            return Err(anyhow::anyhow!(
                "speech rate must be between 0 and 100 inclusive"
            ));
        }
        let method = if self.legacy_protocol {
            "set_rate"
        } else {
            "speech.setRate"
        };
        let result = self.call(method, Some(json!({ "rate": rate })))?;
        if self.legacy_protocol && result.is_null() {
            self.rate = rate;
            return Ok(rate);
        }
        self.parse_rate_result(method, result)
    }

    fn get_pitch(&mut self) -> DriverResult<f32> {
        let result = self.call("speech.getPitch", None)?;
        self.parse_finite_setting::<PitchResult>("speech.getPitch", "pitch", result, |r| r.pitch)
    }

    fn set_pitch(&mut self, pitch: f32) -> DriverResult<f32> {
        let result = self.call("speech.setPitch", Some(json!({ "pitch": pitch })))?;
        self.parse_finite_setting::<PitchResult>("speech.setPitch", "pitch", result, |r| r.pitch)
    }

    fn get_volume(&mut self) -> DriverResult<f32> {
        let result = self.call("speech.getVolume", None)?;
        self.parse_finite_setting::<VolumeResult>("speech.getVolume", "volume", result, |r| {
            r.volume
        })
    }

    fn set_volume(&mut self, volume: f32) -> DriverResult<f32> {
        let result = self.call("speech.setVolume", Some(json!({ "volume": volume })))?;
        self.parse_finite_setting::<VolumeResult>("speech.setVolume", "volume", result, |r| {
            r.volume
        })
    }

    fn list_voices(&mut self) -> DriverResult<Vec<VoiceInfo>> {
        let result = self.call("speech.listVoices", None)?;
        self.deserialize_result::<VoiceListResult>("speech.listVoices", result)
            .map(|result| result.voices)
    }

    fn current_voice(&mut self) -> DriverResult<CurrentVoiceResult> {
        let result = self.call("speech.getVoice", None)?;
        self.deserialize_result("speech.getVoice", result)
    }

    fn set_voice(&mut self, voice_id: &str) -> DriverResult<CurrentVoiceResult> {
        let result = self.call(
            "speech.setVoice",
            Some(
                serde_json::to_value(SetVoiceParams {
                    voice_id: voice_id.to_owned(),
                })
                .map_err(Error::Serialize)?,
            ),
        )?;
        self.deserialize_result("speech.setVoice", result)
    }

    fn event_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        (!self.unavailable).then(|| self.stdout.as_fd())
    }

    fn has_pending_events(&self) -> bool {
        self.unavailable || !self.event_inbox.is_empty() || self.response_buf.has_ready_work()
    }

    fn take_events(&mut self) -> DriverResult<Vec<SpeechEventNotification>> {
        if (self.event_inbox.has_deferred_error()
            || (self.unavailable && !self.event_inbox.pending.is_empty()))
            && let Some(result) = self.event_inbox.take_ready()
        {
            return result.map_err(Into::into);
        }
        if self.unavailable {
            return Err(Error::Unavailable.into());
        }

        if let Err(error) = self.read_available_notifications() {
            if error.is_transport_failure() {
                self.fail_transport();
            }
            self.event_inbox.defer_error(error);
        }

        self.event_inbox
            .take_ready()
            .unwrap_or_else(|| Ok(Vec::new()))
            .map_err(Into::into)
    }
}

impl ProcDriver {
    fn fail_transport(&mut self) {
        self.unavailable = true;
        if let Ok(mut child) = self.child.lock() {
            terminate_and_reap_child(&mut child);
        }
    }

    fn invalid_response(&mut self, msg: impl Into<String>) -> anyhow::Error {
        self.fail_transport();
        Error::InvalidResponse(msg.into()).into()
    }

    fn deserialize_result<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        result: Value,
    ) -> DriverResult<T> {
        match serde_json::from_value(result) {
            Ok(parsed) => Ok(parsed),
            Err(error) => Err(self.invalid_response(format!("invalid {method} result: {error}"))),
        }
    }

    fn expect_null_result(&mut self, method: &str, result: Value) -> DriverResult<()> {
        if result.is_null() {
            Ok(())
        } else {
            Err(self.invalid_response(format!("{method} result must be null")))
        }
    }

    fn expect_accepted_result(&mut self, method: &str, result: Value) -> DriverResult<()> {
        let accepted: AcceptedResult = self.deserialize_result(method, result)?;
        if accepted.accepted {
            Ok(())
        } else {
            Err(self.invalid_response(format!(
                "{method} returned accepted=false without an RPC error"
            )))
        }
    }

    fn parse_rate_result(&mut self, method: &str, result: Value) -> DriverResult<f32> {
        let Some(result) = serde_json::from_value::<RateResult>(result)
            .ok()
            .filter(|result| rate_is_normalized(result.rate))
        else {
            return Err(self.invalid_response(format!(
                "{method} result must contain a rate between 0 and 100 inclusive"
            )));
        };
        self.rate = result.rate;
        Ok(result.rate)
    }

    fn parse_finite_setting<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        field_name: &str,
        result: Value,
        extract: impl FnOnce(T) -> f32,
    ) -> DriverResult<f32> {
        let Some(value) = serde_json::from_value::<T>(result)
            .ok()
            .map(extract)
            .filter(|value| value.is_finite())
        else {
            return Err(self.invalid_response(format!(
                "{method} result must contain a finite {field_name}"
            )));
        };
        Ok(value)
    }
}

impl Drop for ProcDriver {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            terminate_and_reap_child(&mut child);
        }
    }
}

fn make_nonblocking(fd: std::os::fd::BorrowedFd<'_>, operation: &'static str) -> Result<()> {
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(|error| Error::Io {
        operation,
        source: error.into(),
    })?;
    fcntl(
        fd,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(|error| Error::Io {
        operation,
        source: error.into(),
    })?;
    Ok(())
}

fn terminate_and_reap_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn terminate_and_reap_shared_child(child: &Arc<Mutex<Child>>) {
    if let Ok(mut child) = child.lock() {
        terminate_and_reap_child(&mut child);
    }
}

fn check_deadline(deadline: Instant, method: &str, timeout: Duration) -> Result<()> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(Error::Timeout {
            method: method.to_owned(),
            timeout,
        })
    }
}

#[cfg(test)]
fn parse_response(frame: &[u8], expected_id: u64) -> Result<Value> {
    let response: Value = serde_json::from_slice(frame).map_err(Error::Parse)?;
    parse_response_value(response, expected_id)
}

fn parse_response_value(response: Value, expected_id: u64) -> Result<Value> {
    let object = response
        .as_object()
        .ok_or_else(|| Error::InvalidResponse("response must be an object".to_owned()))?;
    let version = object
        .get("jsonrpc")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::InvalidResponse("response is missing jsonrpc".to_owned()))?;
    if version != "2.0" {
        return Err(Error::ProtocolVersion(version.to_owned()));
    }
    let id = object.get("id").and_then(Value::as_u64).ok_or_else(|| {
        Error::InvalidResponse("response id must be an unsigned integer".to_owned())
    })?;
    if id != expected_id {
        return Err(Error::InvalidResponse(format!(
            "response id {id} does not match request id {expected_id}"
        )));
    }

    match (object.get("result"), object.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) => {
            let error = error
                .as_object()
                .ok_or_else(|| Error::InvalidResponse("error must be an object".to_owned()))?;
            let code = error.get("code").and_then(Value::as_i64).ok_or_else(|| {
                Error::InvalidResponse("error code must be an integer".to_owned())
            })?;
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::InvalidResponse("error message must be a string".to_owned()))?
                .to_owned();
            let data = error
                .get("data")
                .map(|value| format!(" ({value})"))
                .unwrap_or_default();
            Err(Error::Rpc {
                code,
                message,
                data,
            })
        }
        (Some(_), Some(_)) => Err(Error::InvalidResponse(
            "response must not contain both result and error".to_owned(),
        )),
        (None, None) => Err(Error::InvalidResponse(
            "response must contain result or error".to_owned(),
        )),
    }
}

fn legacy_capabilities() -> SpeechCapabilities {
    SpeechCapabilities {
        controls: ControlCapabilities {
            stop: StopSupport::BestEffort,
            ..Default::default()
        },
        settings: SettingCapabilities {
            rate: super::protocol::SettingSupport::WriteOnly,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Error, EventInbox, MAX_RPC_FRAME_BYTES, ResponseFrames, TerminationHandle, parse_response,
    };
    use serde_json::json;
    use std::{
        process::Command,
        sync::{Arc, Mutex, mpsc},
        thread,
        time::{Duration, Instant},
    };

    fn decode_chunks(wire: &[u8], chunk_size: usize) -> super::Result<Vec<Vec<u8>>> {
        let mut frames = ResponseFrames::default();
        let mut decoded = Vec::new();
        for mut chunk in wire.chunks(chunk_size) {
            while !chunk.is_empty() {
                assert!(frames.read_from(&mut chunk, "simulated read")?);
                while let Some(frame) = frames.next_frame()? {
                    decoded.push(frame);
                }
            }
        }
        Ok(decoded)
    }

    #[test]
    fn response_framing_is_independent_of_read_boundaries() {
        let wire = b"{}\n{\"value\":1}\n\ntrailing";
        for size in 1..=wire.len() {
            assert_eq!(
                decode_chunks(wire, size).unwrap(),
                [
                    b"{}\n".to_vec(),
                    b"{\"value\":1}\n".to_vec(),
                    b"\n".to_vec()
                ]
            );
        }
    }

    #[test]
    fn response_limits_include_newline_and_apply_to_each_frame() {
        let mut wire = vec![b'x'; MAX_RPC_FRAME_BYTES - 1];
        wire.extend_from_slice(b"\n{}\n");
        for size in [8191, 8192, wire.len()] {
            let decoded = decode_chunks(&wire, size).unwrap();
            assert_eq!(decoded.len(), 2);
            assert_eq!(decoded[0].len(), MAX_RPC_FRAME_BYTES);
            assert_eq!(decoded[1], b"{}\n");
        }
        for suffix in [b"".as_slice(), b"\n"] {
            let mut oversized = vec![b'x'; MAX_RPC_FRAME_BYTES];
            oversized.extend_from_slice(suffix);
            for size in [8191, oversized.len()] {
                assert!(matches!(
                    decode_chunks(&oversized, size),
                    Err(Error::ResponseFrameTooLarge { .. })
                ));
            }
        }
    }

    #[test]
    fn complete_frames_precede_later_oversize_or_eof() {
        let mut frames = ResponseFrames::default();
        let mut input = b"{}\npartial".as_slice();
        frames.read_from(&mut input, "simulated read").unwrap();
        assert_eq!(frames.next_frame().unwrap().unwrap(), b"{}\n");
        assert!(frames.next_frame().unwrap().is_none());
        assert!(matches!(
            frames.read_from(&mut input, "simulated read"),
            Err(Error::Closed)
        ));

        let mut input = vec![b'x'; MAX_RPC_FRAME_BYTES];
        input.splice(..0, b"{}\n".iter().copied());
        let mut input = input.as_slice();
        let mut frames = ResponseFrames::default();
        frames.read_from(&mut input, "simulated read").unwrap();
        assert_eq!(frames.next_frame().unwrap().unwrap(), b"{}\n");
        while !input.is_empty() {
            assert!(frames.next_frame().unwrap().is_none());
            frames.read_from(&mut input, "simulated read").unwrap();
        }
        assert!(matches!(
            frames.next_frame(),
            Err(Error::ResponseFrameTooLarge { .. })
        ));
    }

    #[test]
    fn response_reads_preserve_nonblocking_and_error_semantics() {
        struct Failure(std::io::ErrorKind);
        impl std::io::Read for Failure {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(self.0))
            }
        }
        let mut frames = ResponseFrames::default();
        assert!(
            !frames
                .read_from(
                    &mut Failure(std::io::ErrorKind::WouldBlock),
                    "simulated read"
                )
                .unwrap()
        );
        assert!(
            frames
                .read_from(
                    &mut Failure(std::io::ErrorKind::Interrupted),
                    "simulated read"
                )
                .unwrap()
        );
        assert!(
            matches!(frames.read_from(&mut Failure(std::io::ErrorKind::BrokenPipe), "simulated read"), Err(Error::Io { operation: "simulated read", source }) if source.kind() == std::io::ErrorKind::BrokenPipe)
        );
        assert!(matches!(
            frames.read_from(&mut b"".as_slice(), "simulated read"),
            Err(Error::Closed)
        ));
    }

    #[test]
    fn decoded_events_precede_a_later_transport_error() {
        let mut inbox = EventInbox::default();
        inbox.push(
            serde_json::from_value(json!({
                "utteranceId": "queued",
                "sequence": 0,
                "event": {"type": "started"},
            }))
            .expect("simulated speech event"),
        );
        inbox.defer_error(Error::Closed);

        let events = inbox
            .take_ready()
            .expect("queued state")
            .expect("event batch precedes EOF");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].utterance_id.as_str(), "queued");

        let error = inbox
            .take_ready()
            .expect("deferred EOF")
            .expect_err("EOF follows the decoded event batch");
        assert!(matches!(error, Error::Closed));
        assert!(inbox.take_ready().is_none());
    }

    #[test]
    fn asynchronous_termination_never_waits_for_a_worker_reap_lock() {
        let mut command = Command::new(std::env::current_exe().expect("resolve test binary"));
        command.args([
            "--ignored",
            "--exact",
            "speech::proc_driver::tests::stubborn_child_probe",
            "--nocapture",
        ]);
        let child = Arc::new(Mutex::new(command.spawn().expect("spawn test child")));
        let handle = TerminationHandle(Arc::clone(&child));
        let held_child = Arc::clone(&child);
        let (locked_tx, locked_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let holder = thread::spawn(move || {
            let _child = held_child.lock().expect("hold child lock");
            locked_tx.send(()).expect("report held child lock");
            release_rx.recv().expect("release child lock");
        });
        locked_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker acquired child lock");

        let started = Instant::now();
        handle.terminate();
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "foreground termination blocked for {:?}",
            started.elapsed()
        );

        release_tx.send(()).expect("release child lock");
        holder.join().expect("join child-lock holder");
        handle
            .terminate_and_reap()
            .expect("terminate and reap test child");
    }

    #[test]
    #[ignore = "helper process for asynchronous_termination_never_waits_for_a_worker_reap_lock"]
    fn stubborn_child_probe() {
        loop {
            thread::park();
        }
    }

    #[test]
    fn response_envelope_requires_exactly_one_result_or_error() {
        for response in [
            json!({"jsonrpc":"2.0", "id":1}),
            json!({"jsonrpc":"2.0", "id":1, "result":null, "error":{"code":-1,"message":"bad"}}),
        ] {
            let error = parse_response(response.to_string().as_bytes(), 1).unwrap_err();
            assert!(matches!(error, Error::InvalidResponse(_)));
            assert!(error.is_transport_failure());
        }
    }

    #[test]
    fn response_envelope_validates_version_id_and_error_shape() {
        for response in [
            json!({"jsonrpc":"1.0", "id":1, "result":null}),
            json!({"jsonrpc":"2.0", "id":2, "result":null}),
            json!({"jsonrpc":"2.0", "id":1, "error":{"code":"bad","message":"bad"}}),
            json!({"jsonrpc":"2.0", "id":1, "error":{"code":-1,"message":7}}),
        ] {
            assert!(parse_response(response.to_string().as_bytes(), 1).is_err());
        }
    }

    #[test]
    fn valid_rpc_errors_are_not_transport_failures() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32602, "message": "invalid params"},
        });
        let error = parse_response(response.to_string().as_bytes(), 1).unwrap_err();
        assert!(matches!(error, Error::Rpc { code: -32602, .. }));
        assert!(!error.is_transport_failure());
    }

    #[test]
    fn additive_response_and_error_members_are_ignored() {
        let result = parse_response(
            br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true},"future":7}"#,
            1,
        )
        .unwrap();
        assert_eq!(result, json!({"ok": true}));

        let error = parse_response(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"bad","future":7}}"#,
            1,
        )
        .unwrap_err();
        assert!(matches!(error, Error::Rpc { code: -1, .. }));
    }

    #[test]
    fn buffered_frames_and_inbox_state_report_pending_work_without_spinning() {
        let mut frames = ResponseFrames::default();
        assert!(!frames.has_ready_work());

        let mut partial = b"{\"jsonrpc\":\"2.0\"".as_slice();
        assert!(frames.read_from(&mut partial, "simulated read").unwrap());
        assert!(!frames.has_ready_work());
        assert!(frames.next_frame().unwrap().is_none());
        assert!(!frames.has_ready_work());

        let mut rest = b",\"method\":\"speech.event\"}\n".as_slice();
        assert!(frames.read_from(&mut rest, "simulated read").unwrap());
        assert!(frames.has_ready_work());
        assert!(frames.next_frame().unwrap().is_some());
        assert!(!frames.has_ready_work());

        let oversized = vec![b'x'; MAX_RPC_FRAME_BYTES];
        let mut oversized_slice = oversized.as_slice();
        while !oversized_slice.is_empty() {
            assert!(
                frames
                    .read_from(&mut oversized_slice, "simulated read")
                    .unwrap()
            );
        }
        assert!(frames.has_ready_work());

        let mut inbox = EventInbox::default();
        assert!(inbox.is_empty());
        assert!(!inbox.has_deferred_error());
        inbox.defer_error(Error::Closed);
        assert!(!inbox.is_empty());
        assert!(inbox.has_deferred_error());
        assert!(matches!(inbox.take_ready(), Some(Err(Error::Closed))));
        assert!(inbox.is_empty());
        assert!(!inbox.has_deferred_error());
    }
}
