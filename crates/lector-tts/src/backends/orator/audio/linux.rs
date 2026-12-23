//! Pure-Rust `PulseAudio` / `PipeWire` (`pipewire-pulse`) native Unix-socket
//! playback sink for Linux.
//!
//! Uses only standard Unix domain sockets (`std::os::unix::net::UnixStream`) so
//! both dynamic glibc/Alpine builds and fully static musl PIE binaries work
//! with zero C audio library dependencies.

use std::{
    collections::VecDeque,
    env, fs,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::Error;

use super::{AudioOutput, PcmSink};
use crate::backends::orator::mixer::ORATOR_SAMPLE_RATE;

/// `PulseAudio` protocol version 16: supported universally by `PulseAudio` (>= 0.9.15)
/// and `PipeWire` (`pipewire-pulse`) with a fixed, compact stream-creation payload.
const PA_PROTOCOL_VERSION: u32 = 16;
const PA_INVALID_INDEX: u32 = u32::MAX;
const PA_CHANNEL_CONTROL: u32 = u32::MAX;
const PA_SAMPLE_S16LE: u8 = 3;
const PA_CHANNEL_POSITION_MONO: u8 = 0;
const PA_VOLUME_NORM: u32 = 0x0001_0000;
const PA_COOKIE_LEN: usize = 256;

const PA_COMMAND_ERROR: u32 = 0;
const PA_COMMAND_REPLY: u32 = 2;
const PA_COMMAND_CREATE_PLAYBACK_STREAM: u32 = 3;
const PA_COMMAND_DELETE_PLAYBACK_STREAM: u32 = 4;
const PA_COMMAND_AUTH: u32 = 8;
const PA_COMMAND_SET_CLIENT_NAME: u32 = 9;
const PA_COMMAND_DRAIN_PLAYBACK_STREAM: u32 = 12;
const PA_COMMAND_GET_PLAYBACK_LATENCY: u32 = 14;
const PA_COMMAND_CORK_PLAYBACK_STREAM: u32 = 41;
const PA_COMMAND_FLUSH_PLAYBACK_STREAM: u32 = 42;
const PA_COMMAND_REQUEST: u32 = 61;
const PA_COMMAND_PLAYBACK_STREAM_KILLED: u32 = 64;

const PA_TAG_STRING: u8 = b't';
const PA_TAG_STRING_NULL: u8 = b'N';
const PA_TAG_U32: u8 = b'L';
#[cfg(test)]
const PA_TAG_U8: u8 = b'B';
#[cfg(test)]
const PA_TAG_U64: u8 = b'R';
const PA_TAG_S64: u8 = b'r';
const PA_TAG_SAMPLE_SPEC: u8 = b'a';
const PA_TAG_ARBITRARY: u8 = b'x';
const PA_TAG_BOOLEAN_TRUE: u8 = b'1';
const PA_TAG_BOOLEAN_FALSE: u8 = b'0';
const PA_TAG_TIMEVAL: u8 = b'T';
const PA_TAG_USEC: u8 = b'U';
const PA_TAG_CHANNEL_MAP: u8 = b'm';
const PA_TAG_CVOLUME: u8 = b'v';
const PA_TAG_PROPLIST: u8 = b'P';

/// Buffer geometry in bytes for 24 kHz mono 16-bit PCM (48,000 bytes/sec).
const MAX_LENGTH_BYTES: u32 = 19_200; // 400 ms
const TARGET_LENGTH_BYTES: u32 = 4_800; // 100 ms
const PREBUF_BYTES: u32 = 1_920; // 40 ms
const MINREQ_BYTES: u32 = 960; // 20 ms

const SOCKET_IO_TIMEOUT: Duration = Duration::from_millis(250);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const LATENCY_POLL_INTERVAL: Duration = Duration::from_millis(15);
const DRAIN_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PULSE_PACKET_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct LinuxOutput {
    status_stream: Option<PulseStream>,
}

impl LinuxOutput {
    pub(super) fn new() -> Self {
        Self {
            status_stream: None,
        }
    }
}

impl AudioOutput for LinuxOutput {
    fn open_stream(&mut self) -> Result<Box<dyn PcmSink>, Error> {
        let stream = PulseStream::connect("Lector speech")?;
        Ok(Box::new(stream))
    }

    fn play_status_cue(&mut self, samples: &[i16]) -> Result<(), Error> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut stream = PulseStream::connect("Lector cue")?;
        let mut written = 0usize;
        let deadline = Instant::now() + Duration::from_millis(500);
        while written < samples.len() && Instant::now() < deadline {
            let n = stream.write(&samples[written..])?;
            written += n;
            if n == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        stream.finish_writing()?;
        self.status_stream = Some(stream);
        Ok(())
    }

    fn idle(&mut self) {
        if self
            .status_stream
            .as_mut()
            .is_some_and(|stream| !matches!(stream.is_drained(), Ok(false)))
        {
            self.status_stream = None;
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StreamLifecycle {
    Active,
    Drained,
    Killed,
    Closed,
}

struct PulseStream {
    conn: PulseConnection,
    channel: u32,
    requested_bytes: usize,
    total_written_samples: u64,
    last_played_samples: u64,
    last_latency_poll: Option<Instant>,
    paused: bool,
    drain_tag: Option<u32>,
    drain_started: Option<Instant>,
    lifecycle: StreamLifecycle,
}

impl PulseStream {
    fn connect(media_name: &str) -> Result<Self, Error> {
        let socket_path = discover_pulse_socket().ok_or(Error::BackendUnavailable(
            "no Linux audio server (PulseAudio/PipeWire) socket found",
        ))?;
        let stream = UnixStream::connect(&socket_path).map_err(|_| {
            Error::BackendUnavailable(
                "could not connect to Linux audio server (PulseAudio/PipeWire)",
            )
        })?;
        let mut conn = PulseConnection::new(stream)?;
        conn.authenticate()?;
        conn.set_client_name("lector-tts")?;
        let (channel, requested_bytes) = conn.create_playback_stream(media_name)?;
        Ok(Self {
            conn,
            channel,
            requested_bytes,
            total_written_samples: 0,
            last_played_samples: 0,
            last_latency_poll: None,
            paused: false,
            drain_tag: None,
            drain_started: None,
            lifecycle: StreamLifecycle::Active,
        })
    }

    fn pump_incoming(&mut self) -> Result<(), Error> {
        let packets = self.conn.poll_packets()?;
        for packet in &packets {
            self.handle_packet(packet)?;
        }
        Ok(())
    }

    fn handle_packet(&mut self, packet: &IncomingPacket) -> Result<(), Error> {
        if packet.channel != PA_CHANNEL_CONTROL {
            return Ok(());
        }
        let mut reader = TagReader::new(&packet.payload);
        let command = reader.read_u32()?;
        let tag = reader.read_u32()?;
        match command {
            PA_COMMAND_REQUEST => {
                let channel = reader.read_u32()?;
                let bytes = reader.read_u32()?;
                if channel == self.channel {
                    self.requested_bytes = self.requested_bytes.saturating_add(bytes as usize);
                }
            }
            PA_COMMAND_PLAYBACK_STREAM_KILLED => {
                let channel = reader.read_u32()?;
                if channel == self.channel {
                    self.lifecycle = StreamLifecycle::Killed;
                }
            }
            PA_COMMAND_REPLY if Some(tag) == self.drain_tag => {
                self.lifecycle = StreamLifecycle::Drained;
                self.last_played_samples = self.total_written_samples;
            }
            PA_COMMAND_ERROR if Some(tag) == self.drain_tag => {
                return Err(Error::OperationFailed("drain Linux audio stream"));
            }
            _ => {}
        }
        Ok(())
    }
}

impl PcmSink for PulseStream {
    fn write(&mut self, samples: &[i16]) -> Result<usize, Error> {
        if self.lifecycle == StreamLifecycle::Killed {
            return Err(Error::OperationFailed("write to killed Linux audio stream"));
        }
        self.pump_incoming()?;
        if self.lifecycle == StreamLifecycle::Killed {
            return Err(Error::OperationFailed("write to killed Linux audio stream"));
        }
        if samples.is_empty() || self.requested_bytes < 2 {
            return Ok(0);
        }
        let max_samples = (self.requested_bytes / 2).min(samples.len());
        let mut pcm_bytes = Vec::with_capacity(max_samples * 2);
        for &sample in &samples[..max_samples] {
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.conn.send_data(self.channel, &pcm_bytes)?;
        self.requested_bytes = self.requested_bytes.saturating_sub(pcm_bytes.len());
        self.total_written_samples = self
            .total_written_samples
            .saturating_add(max_samples as u64);
        Ok(max_samples)
    }

    fn played_samples(&mut self) -> Result<u64, Error> {
        if self.lifecycle == StreamLifecycle::Killed {
            return Err(Error::OperationFailed("query killed Linux audio stream"));
        }
        self.pump_incoming()?;
        if self.total_written_samples == 0 || self.lifecycle == StreamLifecycle::Drained {
            return Ok(self.last_played_samples.min(self.total_written_samples));
        }
        if self
            .last_latency_poll
            .is_some_and(|at| at.elapsed() < LATENCY_POLL_INTERVAL)
        {
            return Ok(self.last_played_samples.min(self.total_written_samples));
        }
        self.last_latency_poll = Some(Instant::now());
        let (sink_usec, read_index) = self.conn.get_playback_latency(self.channel)?;
        self.pump_incoming()?;
        let read_samples = u64::try_from(read_index.max(0)).unwrap_or(0) / 2;
        let latency_samples = sink_usec.saturating_mul(u64::from(ORATOR_SAMPLE_RATE)) / 1_000_000;
        let played = read_samples
            .saturating_sub(latency_samples)
            .min(self.total_written_samples);
        self.last_played_samples = self.last_played_samples.max(played);
        Ok(self.last_played_samples)
    }

    fn finish_writing(&mut self) -> Result<(), Error> {
        if self.drain_tag.is_none() && self.lifecycle == StreamLifecycle::Active {
            if self.total_written_samples == 0 {
                self.lifecycle = StreamLifecycle::Drained;
                return Ok(());
            }
            let tag = self.conn.send_drain(self.channel)?;
            self.drain_tag = Some(tag);
            self.drain_started = Some(Instant::now());
        }
        Ok(())
    }

    fn is_drained(&mut self) -> Result<bool, Error> {
        if self.lifecycle == StreamLifecycle::Drained {
            return Ok(true);
        }
        if self.lifecycle == StreamLifecycle::Killed {
            return Err(Error::OperationFailed("drain killed Linux audio stream"));
        }
        self.pump_incoming()?;
        if self.lifecycle == StreamLifecycle::Drained {
            return Ok(true);
        }
        if !self.paused
            && self
                .drain_started
                .is_some_and(|started| started.elapsed() >= DRAIN_STALL_TIMEOUT)
        {
            return Err(Error::OperationFailed("drain Linux audio stream"));
        }
        Ok(false)
    }

    fn pause(&mut self) -> Result<(), Error> {
        if !self.paused && self.lifecycle == StreamLifecycle::Active {
            self.conn.cork_stream(self.channel, true)?;
            self.pump_incoming()?;
            self.paused = true;
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<(), Error> {
        if self.paused && self.lifecycle == StreamLifecycle::Active {
            self.conn.cork_stream(self.channel, false)?;
            self.pump_incoming()?;
            self.paused = false;
            if self.drain_started.is_some() {
                self.drain_started = Some(Instant::now());
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Error> {
        if self.lifecycle != StreamLifecycle::Closed {
            let _ = self.conn.flush_stream(self.channel);
            let _ = self.conn.delete_stream(self.channel);
            self.lifecycle = StreamLifecycle::Closed;
        }
        Ok(())
    }
}

impl Drop for PulseStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct IncomingPacket {
    channel: u32,
    payload: Vec<u8>,
}

struct PulseConnection {
    stream: UnixStream,
    next_tag: u32,
    pending: VecDeque<IncomingPacket>,
}

impl PulseConnection {
    fn new(stream: UnixStream) -> Result<Self, Error> {
        stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT))?;
        stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT))?;
        Ok(Self {
            stream,
            next_tag: 1,
            pending: VecDeque::new(),
        })
    }

    fn allocate_tag(&mut self) -> u32 {
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1).max(1);
        tag
    }

    fn authenticate(&mut self) -> Result<(), Error> {
        let cookie = read_pulse_cookie();
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_AUTH, tag);
        msg.put_u32(PA_PROTOCOL_VERSION);
        msg.put_arbitrary(&cookie);
        self.send_control(&msg.finish())?;
        let reply = self.wait_for_reply(tag)?;
        let mut reader = TagReader::new(&reply);
        let server_version = reader.read_u32()? & 0xFFFF;
        if server_version < PA_PROTOCOL_VERSION {
            return Err(Error::BackendUnavailable(
                "Linux audio server protocol version is too old",
            ));
        }
        Ok(())
    }

    fn set_client_name(&mut self, name: &str) -> Result<(), Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_SET_CLIENT_NAME, tag);
        msg.put_proplist(&[("application.name", name)]);
        self.send_control(&msg.finish())?;
        let _ = self.wait_for_reply(tag)?;
        Ok(())
    }

    fn create_playback_stream(&mut self, media_name: &str) -> Result<(u32, usize), Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_CREATE_PLAYBACK_STREAM, tag);
        // Exact PulseAudio protocol version 16 field order (src/pulse/stream.c):
        msg.put_sample_spec(PA_SAMPLE_S16LE, 1, ORATOR_SAMPLE_RATE);
        msg.put_channel_map(&[PA_CHANNEL_POSITION_MONO]);
        msg.put_u32(PA_INVALID_INDEX); // sink index
        msg.put_string_null(); // default sink
        msg.put_u32(MAX_LENGTH_BYTES);
        msg.put_bool(false); // corked
        msg.put_u32(TARGET_LENGTH_BYTES);
        msg.put_u32(PREBUF_BYTES);
        msg.put_u32(MINREQ_BYTES);
        msg.put_u32(0); // syncid
        msg.put_cvolume(&[PA_VOLUME_NORM]);
        // v12 flags:
        msg.put_bool(false); // no_remap
        msg.put_bool(false); // no_remix
        msg.put_bool(false); // fix_format
        msg.put_bool(false); // fix_rate
        msg.put_bool(false); // fix_channels
        msg.put_bool(false); // dont_move
        msg.put_bool(false); // variable_rate
        // v13 fields:
        msg.put_bool(false); // start_muted
        msg.put_bool(true); // adjust_latency
        msg.put_proplist(&[("media.role", "accessibility"), ("media.name", media_name)]);
        // v14 fields:
        msg.put_bool(false); // volume_set (let desktop mixer manage stream volume)
        msg.put_bool(false); // early_requests
        // v15 fields:
        msg.put_bool(false); // muted_set
        msg.put_bool(false); // dont_inhibit_auto_suspend
        msg.put_bool(false); // fail_on_suspend

        self.send_control(&msg.finish())?;
        let reply = self.wait_for_reply(tag)?;
        let mut reader = TagReader::new(&reply);
        let channel = reader.read_u32()?;
        let _stream_index = reader.read_u32()?;
        let requested_bytes = reader.read_u32()? as usize;
        if channel == PA_INVALID_INDEX {
            return Err(Error::OperationFailed("create Linux audio playback stream"));
        }
        Ok((channel, requested_bytes))
    }

    fn get_playback_latency(&mut self, channel: u32) -> Result<(u64, i64), Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_GET_PLAYBACK_LATENCY, tag);
        msg.put_u32(channel);
        msg.put_timeval(0, 0);
        self.send_control(&msg.finish())?;
        let reply = self.wait_for_reply(tag)?;
        let mut reader = TagReader::new(&reply);
        let sink_usec = reader.read_usec()?;
        let _source_usec = reader.read_usec()?;
        let _playing = reader.read_bool()?;
        let _local = reader.read_timeval()?;
        let _remote = reader.read_timeval()?;
        let _write_index = reader.read_s64()?;
        let read_index = reader.read_s64()?;
        Ok((sink_usec, read_index))
    }

    fn send_drain(&mut self, channel: u32) -> Result<u32, Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_DRAIN_PLAYBACK_STREAM, tag);
        msg.put_u32(channel);
        self.send_control(&msg.finish())?;
        Ok(tag)
    }

    fn cork_stream(&mut self, channel: u32, cork: bool) -> Result<(), Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_CORK_PLAYBACK_STREAM, tag);
        msg.put_u32(channel);
        msg.put_bool(cork);
        self.send_control(&msg.finish())?;
        let _ = self.wait_for_reply(tag)?;
        Ok(())
    }

    fn flush_stream(&mut self, channel: u32) -> Result<(), Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_FLUSH_PLAYBACK_STREAM, tag);
        msg.put_u32(channel);
        self.send_control(&msg.finish())?;
        let _ = self.wait_for_reply(tag)?;
        Ok(())
    }

    fn delete_stream(&mut self, channel: u32) -> Result<(), Error> {
        let tag = self.allocate_tag();
        let mut msg = TagWriter::command(PA_COMMAND_DELETE_PLAYBACK_STREAM, tag);
        msg.put_u32(channel);
        self.send_control(&msg.finish())?;
        let _ = self.wait_for_reply(tag)?;
        Ok(())
    }

    fn send_control(&mut self, payload: &[u8]) -> Result<(), Error> {
        self.send_frame(PA_CHANNEL_CONTROL, payload)
    }

    fn send_data(&mut self, channel: u32, pcm_bytes: &[u8]) -> Result<(), Error> {
        self.send_frame(channel, pcm_bytes)
    }

    fn send_frame(&mut self, channel: u32, payload: &[u8]) -> Result<(), Error> {
        let len = u32::try_from(payload.len())
            .map_err(|_| Error::OperationFailed("size Linux audio packet"))?;
        let mut header = [0u8; 20];
        header[0..4].copy_from_slice(&len.to_be_bytes());
        header[4..8].copy_from_slice(&channel.to_be_bytes());
        // offset_hi (8..12), offset_lo (12..16), flags (16..20) are all 0 (PA_SEEK_RELATIVE).
        self.stream.write_all(&header)?;
        self.stream.write_all(payload)?;
        Ok(())
    }

    fn poll_packets(&mut self) -> Result<Vec<IncomingPacket>, Error> {
        let mut out: Vec<_> = self.pending.drain(..).collect();
        self.stream.set_nonblocking(true)?;
        let result = loop {
            match read_packet_from(&mut self.stream) {
                Ok(Some(packet)) => out.push(packet),
                Ok(None) => break Ok(()),
                Err(_) if !out.is_empty() => break Ok(()),
                Err(err) => break Err(err),
            }
        };
        let _ = self.stream.set_nonblocking(false);
        result?;
        Ok(out)
    }

    fn wait_for_reply(&mut self, expected_tag: u32) -> Result<Vec<u8>, Error> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let mut deferred = Vec::new();
        let result = loop {
            let packet = if let Some(queued) = self.pending.pop_front() {
                queued
            } else {
                if Instant::now() >= deadline {
                    break Err(Error::OperationFailed("await Linux audio server reply"));
                }
                match read_packet_blocking(&mut self.stream, deadline) {
                    Ok(packet) => packet,
                    Err(err) => break Err(err),
                }
            };
            if packet.channel == PA_CHANNEL_CONTROL {
                let mut reader = TagReader::new(&packet.payload);
                if let (Ok(command), Ok(tag)) = (reader.read_u32(), reader.read_u32())
                    && tag == expected_tag
                {
                    break match command {
                        PA_COMMAND_REPLY => Ok(packet.payload[reader.pos..].to_vec()),
                        PA_COMMAND_ERROR => Err(Error::OperationFailed("Linux audio command")),
                        _ => Err(Error::UnexpectedResponse),
                    };
                }
            }
            deferred.push(packet);
        };
        for packet in deferred.into_iter().rev() {
            self.pending.push_front(packet);
        }
        result
    }
}

fn read_packet_from(stream: &mut UnixStream) -> Result<Option<IncomingPacket>, Error> {
    let mut header = [0u8; 20];
    let mut read = 0usize;
    let partial_deadline = Instant::now() + REPLY_TIMEOUT;
    while read < header.len() {
        match stream.read(&mut header[read..]) {
            Ok(0) => {
                return if read == 0 {
                    Err(Error::BackendUnavailable(
                        "Linux audio server closed connection",
                    ))
                } else {
                    Err(Error::UnexpectedResponse)
                };
            }
            Ok(n) => read += n,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if read == 0 {
                    return Ok(None);
                }
                if Instant::now() >= partial_deadline {
                    return Err(Error::OperationFailed("read Linux audio header"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if length > MAX_PULSE_PACKET_BYTES {
        return Err(Error::UnexpectedResponse);
    }
    let channel = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let mut payload = vec![0u8; length];
    let mut pos = 0usize;
    while pos < length {
        match stream.read(&mut payload[pos..]) {
            Ok(0) => {
                return Err(Error::BackendUnavailable(
                    "Linux audio server closed connection",
                ));
            }
            Ok(n) => pos += n,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= partial_deadline {
                    return Err(Error::OperationFailed("read Linux audio payload"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(Some(IncomingPacket { channel, payload }))
}

fn read_exact_until(
    stream: &mut UnixStream,
    buf: &mut [u8],
    deadline: Instant,
) -> Result<(), Error> {
    let mut pos = 0usize;
    while pos < buf.len() {
        match stream.read(&mut buf[pos..]) {
            Ok(0) => {
                return Err(Error::BackendUnavailable(
                    "Linux audio server closed connection",
                ));
            }
            Ok(n) => pos += n,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(Error::OperationFailed("await Linux audio server reply"));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn read_packet_blocking(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<IncomingPacket, Error> {
    let mut header = [0u8; 20];
    read_exact_until(stream, &mut header, deadline)?;
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if length > MAX_PULSE_PACKET_BYTES {
        return Err(Error::UnexpectedResponse);
    }
    let channel = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let mut payload = vec![0u8; length];
    read_exact_until(stream, &mut payload, deadline)?;
    Ok(IncomingPacket { channel, payload })
}

fn discover_pulse_socket() -> Option<PathBuf> {
    if let Ok(server) = env::var("PULSE_SERVER") {
        let stripped = server.strip_prefix("unix:").unwrap_or(&server);
        let path = PathBuf::from(stripped);
        if path.exists() {
            return Some(path);
        }
    }
    if let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR") {
        let candidate = PathBuf::from(runtime_dir).join("pulse").join("native");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let uid = rustix::process::getuid().as_raw();
    let fallback = PathBuf::from(format!("/run/user/{uid}/pulse/native"));
    fallback.exists().then_some(fallback)
}

fn read_pulse_cookie() -> [u8; PA_COOKIE_LEN] {
    let mut candidates = Vec::new();
    if let Some(path) = env::var_os("PULSE_COOKIE") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(config) = env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(config).join("pulse").join("cookie"));
    }
    if let Some(home) = env::var_os("HOME") {
        let home = Path::new(&home);
        candidates.push(home.join(".config").join("pulse").join("cookie"));
        candidates.push(home.join(".pulse-cookie"));
    }
    for path in candidates {
        if let Ok(bytes) = fs::read(path)
            && bytes.len() == PA_COOKIE_LEN
        {
            let mut cookie = [0u8; PA_COOKIE_LEN];
            cookie.copy_from_slice(&bytes);
            return cookie;
        }
    }
    // PipeWire (`pipewire-pulse`) and local same-UID PulseAudio accept a zero cookie.
    [0u8; PA_COOKIE_LEN]
}

struct TagWriter {
    buf: Vec<u8>,
}

impl TagWriter {
    fn command(command: u32, tag: u32) -> Self {
        let mut writer = Self {
            buf: Vec::with_capacity(64),
        };
        writer.put_u32(command);
        writer.put_u32(tag);
        writer
    }

    fn put_u32(&mut self, value: u32) {
        self.buf.push(PA_TAG_U32);
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    fn put_bool(&mut self, value: bool) {
        self.buf.push(if value {
            PA_TAG_BOOLEAN_TRUE
        } else {
            PA_TAG_BOOLEAN_FALSE
        });
    }

    fn put_string(&mut self, value: &str) {
        self.buf.push(PA_TAG_STRING);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }

    fn put_string_null(&mut self) {
        self.buf.push(PA_TAG_STRING_NULL);
    }

    fn put_arbitrary(&mut self, bytes: &[u8]) {
        self.buf.push(PA_TAG_ARBITRARY);
        let len = u32::try_from(bytes.len()).expect("PulseAudio arbitrary payload fits in u32");
        self.buf.extend_from_slice(&len.to_be_bytes());
        self.buf.extend_from_slice(bytes);
    }

    fn put_sample_spec(&mut self, format: u8, channels: u8, rate: u32) {
        self.buf.push(PA_TAG_SAMPLE_SPEC);
        self.buf.push(format);
        self.buf.push(channels);
        self.buf.extend_from_slice(&rate.to_be_bytes());
    }

    fn put_channel_map(&mut self, positions: &[u8]) {
        self.buf.push(PA_TAG_CHANNEL_MAP);
        let len = u8::try_from(positions.len()).expect("channel map fits in u8");
        self.buf.push(len);
        self.buf.extend_from_slice(positions);
    }

    fn put_cvolume(&mut self, volumes: &[u32]) {
        self.buf.push(PA_TAG_CVOLUME);
        let len = u8::try_from(volumes.len()).expect("cvolume fits in u8");
        self.buf.push(len);
        for &volume in volumes {
            self.buf.extend_from_slice(&volume.to_be_bytes());
        }
    }

    fn put_timeval(&mut self, sec: u32, usec: u32) {
        self.buf.push(PA_TAG_TIMEVAL);
        self.buf.extend_from_slice(&sec.to_be_bytes());
        self.buf.extend_from_slice(&usec.to_be_bytes());
    }

    fn put_proplist(&mut self, entries: &[(&str, &str)]) {
        self.buf.push(PA_TAG_PROPLIST);
        for &(key, value) in entries {
            self.put_string(key);
            let mut nul_terminated = Vec::with_capacity(value.len() + 1);
            nul_terminated.extend_from_slice(value.as_bytes());
            nul_terminated.push(0);
            let len = u32::try_from(nul_terminated.len()).expect("proplist value fits in u32");
            self.put_u32(len);
            self.put_arbitrary(&nul_terminated);
        }
        self.put_string_null();
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct TagReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> TagReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::UnexpectedResponse)?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or(Error::UnexpectedResponse)?;
        self.pos = end;
        Ok(slice)
    }

    fn expect_tag(&mut self, expected: u8) -> Result<(), Error> {
        let tag = self.take(1)?[0];
        if tag == expected {
            Ok(())
        } else {
            Err(Error::UnexpectedResponse)
        }
    }

    fn read_u32(&mut self) -> Result<u32, Error> {
        self.expect_tag(PA_TAG_U32)?;
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_usec(&mut self) -> Result<u64, Error> {
        self.expect_tag(PA_TAG_USEC)?;
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_s64(&mut self) -> Result<i64, Error> {
        self.expect_tag(PA_TAG_S64)?;
        let bytes = self.take(8)?;
        Ok(i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_bool(&mut self) -> Result<bool, Error> {
        match self.take(1)?[0] {
            PA_TAG_BOOLEAN_TRUE => Ok(true),
            PA_TAG_BOOLEAN_FALSE => Ok(false),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    fn read_timeval(&mut self) -> Result<(u32, u32), Error> {
        self.expect_tag(PA_TAG_TIMEVAL)?;
        let bytes = self.take(8)?;
        let sec = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let usec = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        Ok((sec, usec))
    }

    #[cfg(test)]
    fn read_u8(&mut self) -> Result<u8, Error> {
        self.expect_tag(PA_TAG_U8)?;
        Ok(self.take(1)?[0])
    }

    #[cfg(test)]
    fn read_u64(&mut self) -> Result<u64, Error> {
        self.expect_tag(PA_TAG_U64)?;
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_tag_wire_encoding_round_trips_over_private_socket_pair() {
        let (mut server, client) = UnixStream::pair().expect("socket pair");
        let server_thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            // 1. AUTH
            let auth = read_packet_blocking(&mut server, deadline).expect("read auth");
            assert_eq!(auth.channel, PA_CHANNEL_CONTROL);
            let mut r = TagReader::new(&auth.payload);
            assert_eq!(r.read_u32().unwrap(), PA_COMMAND_AUTH);
            let auth_tag = r.read_u32().unwrap();
            assert_eq!(r.read_u32().unwrap(), PA_PROTOCOL_VERSION);
            let mut reply = TagWriter::command(PA_COMMAND_REPLY, auth_tag);
            reply.put_u32(PA_PROTOCOL_VERSION);
            let payload = reply.finish();
            send_raw(&mut server, PA_CHANNEL_CONTROL, &payload);

            // 2. SET_CLIENT_NAME
            let name_pkt = read_packet_blocking(&mut server, deadline).expect("read client name");
            let mut r = TagReader::new(&name_pkt.payload);
            assert_eq!(r.read_u32().unwrap(), PA_COMMAND_SET_CLIENT_NAME);
            let name_tag = r.read_u32().unwrap();
            let mut reply = TagWriter::command(PA_COMMAND_REPLY, name_tag);
            reply.put_u32(7);
            send_raw(&mut server, PA_CHANNEL_CONTROL, &reply.finish());

            // 3. CREATE_PLAYBACK_STREAM
            let create_pkt =
                read_packet_blocking(&mut server, deadline).expect("read create stream");
            let mut r = TagReader::new(&create_pkt.payload);
            assert_eq!(r.read_u32().unwrap(), PA_COMMAND_CREATE_PLAYBACK_STREAM);
            let create_tag = r.read_u32().unwrap();
            let mut reply = TagWriter::command(PA_COMMAND_REPLY, create_tag);
            reply.put_u32(3); // channel
            reply.put_u32(11); // stream_index
            reply.put_u32(4800); // requested_bytes
            send_raw(&mut server, PA_CHANNEL_CONTROL, &reply.finish());

            // 4. Receive PCM data frame
            let data = read_packet_blocking(&mut server, deadline).expect("read pcm");
            assert_eq!(data.channel, 3);
            assert_eq!(data.payload.len(), 8);

            // 5. GET_PLAYBACK_LATENCY
            let lat_pkt = read_packet_blocking(&mut server, deadline).expect("read latency");
            let mut r = TagReader::new(&lat_pkt.payload);
            assert_eq!(r.read_u32().unwrap(), PA_COMMAND_GET_PLAYBACK_LATENCY);
            let lat_tag = r.read_u32().unwrap();
            assert_eq!(r.read_u32().unwrap(), 3);
            let mut reply = TagWriter::command(PA_COMMAND_REPLY, lat_tag);
            reply.buf.push(PA_TAG_USEC);
            reply.buf.extend_from_slice(&0u64.to_be_bytes());
            reply.buf.push(PA_TAG_USEC);
            reply.buf.extend_from_slice(&0u64.to_be_bytes());
            reply.put_bool(true);
            reply.put_timeval(0, 0);
            reply.put_timeval(0, 0);
            reply.buf.push(PA_TAG_S64);
            reply.buf.extend_from_slice(&8i64.to_be_bytes());
            reply.buf.push(PA_TAG_S64);
            reply.buf.extend_from_slice(&6i64.to_be_bytes());
            send_raw(&mut server, PA_CHANNEL_CONTROL, &reply.finish());

            // 6. DRAIN
            let drain_pkt = read_packet_blocking(&mut server, deadline).expect("read drain");
            let mut r = TagReader::new(&drain_pkt.payload);
            assert_eq!(r.read_u32().unwrap(), PA_COMMAND_DRAIN_PLAYBACK_STREAM);
            let drain_tag = r.read_u32().unwrap();
            let reply = TagWriter::command(PA_COMMAND_REPLY, drain_tag);
            send_raw(&mut server, PA_CHANNEL_CONTROL, &reply.finish());
        });

        let mut conn = PulseConnection::new(client).unwrap();
        conn.authenticate().unwrap();
        conn.set_client_name("fixture").unwrap();
        let (channel, requested_bytes) = conn.create_playback_stream("fixture").unwrap();
        assert_eq!(channel, 3);
        assert_eq!(requested_bytes, 4800);

        let mut sink = PulseStream {
            conn,
            channel,
            requested_bytes,
            total_written_samples: 0,
            last_played_samples: 0,
            last_latency_poll: None,
            paused: false,
            drain_tag: None,
            drain_started: None,
            lifecycle: StreamLifecycle::Active,
        };
        assert_eq!(sink.write(&[100, -200, 300, -400]).unwrap(), 4);
        assert_eq!(sink.played_samples().unwrap(), 3);
        sink.finish_writing().unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert!(sink.is_drained().unwrap());
        sink.lifecycle = StreamLifecycle::Closed; // test closes without extra flush/delete exchange
        server_thread.join().unwrap();
    }

    fn send_raw(stream: &mut UnixStream, channel: u32, payload: &[u8]) {
        let len = u32::try_from(payload.len()).unwrap();
        let mut header = [0u8; 20];
        header[0..4].copy_from_slice(&len.to_be_bytes());
        header[4..8].copy_from_slice(&channel.to_be_bytes());
        stream.write_all(&header).unwrap();
        stream.write_all(payload).unwrap();
    }

    #[test]
    fn tag_reader_parses_u8_and_u64() {
        let bytes = [PA_TAG_U8, 42, PA_TAG_U64, 0, 0, 0, 0, 0, 0, 0x01, 0x02];
        let mut reader = TagReader::new(&bytes);
        assert_eq!(reader.read_u8().unwrap(), 42);
        assert_eq!(reader.read_u64().unwrap(), 0x0102);
    }
}
