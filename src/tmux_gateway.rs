//! Routes a direct PTY source across an embedded top-level `tmux -CC` stream.

use crate::tmux_control::{ControlEvent, ControlParseError, TmuxControlParser};
use thiserror::Error;

pub const TMUX_CONTROL_START_MARKER: &[u8] = b"\x1bP1000p";
const MAX_RECOVERY_RECORD_BYTES: usize = 64 * 1024;
const MAX_RETAINED_RECORD_CAPACITY: usize = 4 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GatewayEvent {
    DirectOutput(Vec<u8>),
    ConnectionStarted {
        connection_id: u64,
    },
    Control {
        connection_id: u64,
        event: ControlEvent,
    },
    ConnectionEnded {
        connection_id: u64,
    },
    ConnectionFailed {
        connection_id: u64,
        reason: GatewayFailure,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GatewayFailure {
    TransportEof,
    MissingExit,
    MissingTerminator,
    TerminatorTimeout,
    Protocol(String),
}

impl std::fmt::Display for GatewayFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TransportEof => formatter.write_str("transport ended unexpectedly"),
            Self::MissingExit => formatter.write_str("control stream ended without %exit"),
            Self::MissingTerminator => {
                formatter.write_str("ordinary output arrived before the final terminator")
            }
            Self::TerminatorTimeout => {
                formatter.write_str("timed out waiting for the final terminator")
            }
            Self::Protocol(error) => write!(formatter, "invalid control protocol: {error}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayLifecycleState {
    Direct,
    Control,
    AwaitingTerminator,
    Recovering,
}

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("tmux connection id space is exhausted")]
    ConnectionIdExhausted,
    #[error("tmux control connection {connection_id} failed: {source}")]
    Control {
        connection_id: u64,
        #[source]
        source: ControlParseError,
    },
    #[error("tmux control connection {connection_id} ended before its ST marker: {source}")]
    UnterminatedControl {
        connection_id: u64,
        #[source]
        source: ControlParseError,
    },
}

#[derive(Debug)]
struct ActiveControl {
    connection_id: u64,
    parser: TmuxControlParser,
    current_record: Vec<u8>,
    saw_exit: bool,
    terminator_escape_seen: bool,
    recovering: bool,
    recovery_record_truncated: bool,
}

impl ActiveControl {
    fn clear_current_record(&mut self) {
        self.current_record.clear();
        if self.current_record.capacity() > MAX_RETAINED_RECORD_CAPACITY {
            self.current_record.shrink_to(MAX_RETAINED_RECORD_CAPACITY);
        }
    }
}

#[derive(Debug)]
pub struct TmuxGatewayRouter {
    marker_prefix: Vec<u8>,
    active: Option<ActiveControl>,
    next_connection_id: u64,
}

impl Default for TmuxGatewayRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl TmuxGatewayRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_first_connection_id(1)
    }

    /// Creates a source router with a caller-assigned first connection ID.
    /// The ID becomes available again after that connection fully ends.
    #[must_use]
    pub fn with_first_connection_id(first_connection_id: u64) -> Self {
        Self {
            marker_prefix: Vec::with_capacity(TMUX_CONTROL_START_MARKER.len()),
            active: None,
            next_connection_id: first_connection_id,
        }
    }

    #[must_use]
    pub fn active_connection(&self) -> Option<u64> {
        self.active.as_ref().map(|active| active.connection_id)
    }

    #[must_use]
    pub fn lifecycle_state(&self) -> GatewayLifecycleState {
        match self.active.as_ref() {
            None => GatewayLifecycleState::Direct,
            Some(active) if active.recovering => GatewayLifecycleState::Recovering,
            Some(active) if active.saw_exit => GatewayLifecycleState::AwaitingTerminator,
            Some(_) => GatewayLifecycleState::Control,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<GatewayEvent>, GatewayError> {
        let mut events = Vec::new();
        let mut direct = Vec::new();
        let mut index = 0;

        while index < bytes.len() {
            if self.active.as_ref().is_some_and(|active| active.recovering) {
                let byte = bytes[index];
                index += 1;
                let active = self
                    .active
                    .as_mut()
                    .expect("recovering connection checked above");
                if active.terminator_escape_seen && byte == b'\\' {
                    let connection_id = active.connection_id;
                    self.active = None;
                    self.next_connection_id = connection_id;
                    events.push(GatewayEvent::ConnectionEnded { connection_id });
                    continue;
                }
                if active.terminator_escape_seen {
                    if active.current_record.len() < MAX_RECOVERY_RECORD_BYTES {
                        active.current_record.push(b'\x1b');
                    } else {
                        active.recovery_record_truncated = true;
                    }
                    active.terminator_escape_seen = false;
                }
                if byte == b'\x1b' {
                    active.terminator_escape_seen = true;
                    continue;
                }
                if active.current_record.len() < MAX_RECOVERY_RECORD_BYTES {
                    active.current_record.push(byte);
                } else {
                    active.recovery_record_truncated = true;
                }
                if byte == b'\n' {
                    let ordinary_parent_record = !active.recovery_record_truncated
                        && active
                            .current_record
                            .first()
                            .is_some_and(|byte| *byte != b'%' && *byte != b'\x1b');
                    if ordinary_parent_record {
                        let recovered = self
                            .active
                            .take()
                            .expect("recovery record belongs to an active connection");
                        self.next_connection_id = recovered.connection_id;
                        events.push(GatewayEvent::ConnectionEnded {
                            connection_id: recovered.connection_id,
                        });
                        direct.extend_from_slice(&recovered.current_record);
                    } else {
                        active.clear_current_record();
                        active.recovery_record_truncated = false;
                    }
                }
                continue;
            }

            if self.active.is_some() {
                self.push_control_bytes(bytes, &mut index, &mut events, &mut direct);
                continue;
            }

            if self.marker_prefix.is_empty() {
                let rest = &bytes[index..];
                if let Some(escape_offset) = rest.iter().position(|&byte| byte == b'\x1b') {
                    direct.extend_from_slice(&rest[..escape_offset]);
                    self.marker_prefix.push(b'\x1b');
                    index += escape_offset + 1;
                } else {
                    direct.extend_from_slice(rest);
                    index = bytes.len();
                }
                continue;
            }

            let byte = bytes[index];
            let expected = TMUX_CONTROL_START_MARKER[self.marker_prefix.len()];
            if byte == expected {
                self.marker_prefix.push(byte);
                index += 1;
                if self.marker_prefix.len() == TMUX_CONTROL_START_MARKER.len() {
                    emit_direct(&mut events, &mut direct);
                    self.marker_prefix.clear();
                    self.start_connection(&mut events)?;
                }
                continue;
            }

            direct.append(&mut self.marker_prefix);
            // Reconsider this byte. It may itself begin the marker.
        }

        emit_direct(&mut events, &mut direct);
        Ok(events)
    }

    /// Finishes an ordinary direct stream, releasing a partial marker lookalike.
    /// An active control stream must instead end with its explicit ST marker.
    pub fn finish_direct(&mut self) -> Result<Vec<u8>, GatewayError> {
        if let Some(active) = self.active.as_mut() {
            let connection_id = active.connection_id;
            if active.recovering {
                return Err(GatewayError::UnterminatedControl {
                    connection_id,
                    source: ControlParseError::ParserPoisoned,
                });
            }
            return active
                .parser
                .finish()
                .map(|_| Vec::new())
                .map_err(|source| GatewayError::UnterminatedControl {
                    connection_id,
                    source,
                });
        }
        Ok(std::mem::take(&mut self.marker_prefix))
    }

    /// Finishes the underlying transport and resets the router to a reusable
    /// direct state. Unlike `finish_direct`, abrupt control EOF is a routed
    /// lifecycle event rather than a fatal parser error.
    pub fn finish_transport(&mut self) -> Vec<GatewayEvent> {
        let mut events = Vec::new();
        if let Some(active) = self.active.take() {
            self.next_connection_id = active.connection_id;
            if active.recovering {
                events.push(GatewayEvent::ConnectionEnded {
                    connection_id: active.connection_id,
                });
            } else {
                events.push(GatewayEvent::ConnectionFailed {
                    connection_id: active.connection_id,
                    reason: if active.saw_exit {
                        GatewayFailure::MissingTerminator
                    } else {
                        GatewayFailure::TransportEof
                    },
                });
            }
        } else if !self.marker_prefix.is_empty() {
            events.push(GatewayEvent::DirectOutput(std::mem::take(
                &mut self.marker_prefix,
            )));
        }
        self.marker_prefix.clear();
        events
    }

    /// Ends a connection which emitted `%exit` but never completed DCS ST.
    pub fn expire_termination(&mut self) -> Vec<GatewayEvent> {
        let Some(active) = self.active.as_ref() else {
            return Vec::new();
        };
        if !active.saw_exit {
            return Vec::new();
        }
        let connection_id = active.connection_id;
        self.active = None;
        self.next_connection_id = connection_id;
        vec![GatewayEvent::ConnectionFailed {
            connection_id,
            reason: GatewayFailure::TerminatorTimeout,
        }]
    }

    fn start_connection(&mut self, events: &mut Vec<GatewayEvent>) -> Result<(), GatewayError> {
        let connection_id = self.next_connection_id;
        self.next_connection_id = self
            .next_connection_id
            .checked_add(1)
            .ok_or(GatewayError::ConnectionIdExhausted)?;
        let mut parser = TmuxControlParser::new();
        let parsed =
            parser
                .push(TMUX_CONTROL_START_MARKER)
                .map_err(|source| GatewayError::Control {
                    connection_id,
                    source,
                })?;
        events.push(GatewayEvent::ConnectionStarted { connection_id });
        events.extend(parsed.into_iter().map(|event| GatewayEvent::Control {
            connection_id,
            event,
        }));
        self.active = Some(ActiveControl {
            connection_id,
            parser,
            current_record: Vec::new(),
            saw_exit: false,
            terminator_escape_seen: false,
            recovering: false,
            recovery_record_truncated: false,
        });
        Ok(())
    }

    fn push_control_bytes(
        &mut self,
        bytes: &[u8],
        index: &mut usize,
        events: &mut Vec<GatewayEvent>,
        direct: &mut Vec<u8>,
    ) {
        let rest = &bytes[*index..];
        let active = self
            .active
            .as_mut()
            .expect("active control connection checked before push_control_bytes");
        if active.saw_exit {
            if !active.terminator_escape_seen {
                if rest[0] != b'\x1b' {
                    let connection_id = self
                        .active
                        .take()
                        .expect("active connection checked above")
                        .connection_id;
                    self.next_connection_id = connection_id;
                    events.push(GatewayEvent::ConnectionFailed {
                        connection_id,
                        reason: GatewayFailure::MissingTerminator,
                    });
                    // Reconsider this byte as ordinary parent-terminal output.
                    return;
                }
                active.terminator_escape_seen = true;
                if rest.starts_with(b"\x1b\\") && !active.parser.is_poisoned() {
                    *index += 2;
                    self.feed_control_slice(&rest[..2], false, false, events, direct);
                } else {
                    *index += 1;
                    self.feed_control_slice(&rest[..1], false, true, events, direct);
                }
                return;
            }
            *index += 1;
            self.feed_control_slice(&rest[..1], false, true, events, direct);
            return;
        }

        if active.parser.is_poisoned() || active.parser.is_awaiting_string_terminator() {
            *index += 1;
            self.feed_control_slice(&rest[..1], false, true, events, direct);
            return;
        }

        if active.current_record.is_empty()
            && !active.parser.is_pending_command()
            && rest[0] == b'\x1b'
        {
            if rest.starts_with(b"\x1b\\") {
                *index += 2;
                self.feed_control_slice(&rest[..2], false, false, events, direct);
            } else {
                *index += 1;
                self.feed_control_slice(&rest[..1], false, true, events, direct);
            }
            return;
        }

        let remaining = active.parser.remaining_line_bytes();
        let scan = &rest[..rest.len().min(remaining.saturating_add(1))];
        let (chunk, ends_line) = match scan.iter().position(|&byte| byte == b'\n') {
            Some(pos) => (&rest[..pos + 1], true),
            None if rest.len() > remaining => (&rest[..remaining + 1], false),
            None => (rest, false),
        };
        *index += chunk.len();
        self.feed_control_slice(chunk, ends_line, !ends_line, events, direct);
    }

    fn feed_control_slice(
        &mut self,
        chunk: &[u8],
        ends_line: bool,
        record_on_ok: bool,
        events: &mut Vec<GatewayEvent>,
        direct: &mut Vec<u8>,
    ) {
        let active = self
            .active
            .as_mut()
            .expect("active control connection checked before feed_control_slice");
        let connection_id = active.connection_id;
        let parsed = match active.parser.push(chunk) {
            Ok(parsed) => parsed,
            Err(source) => {
                let mut failed = self.active.take().expect("active parser failed");
                failed.current_record.extend_from_slice(chunk);
                events.push(GatewayEvent::ConnectionFailed {
                    connection_id,
                    reason: if failed.saw_exit {
                        GatewayFailure::MissingTerminator
                    } else {
                        GatewayFailure::Protocol(source.to_string())
                    },
                });
                let returned_to_direct_transport = failed.saw_exit
                    || failed
                        .current_record
                        .first()
                        .is_some_and(|byte| *byte != b'%' && *byte != b'\x1b');
                if returned_to_direct_transport {
                    self.next_connection_id = connection_id;
                    direct.extend_from_slice(&failed.current_record);
                } else {
                    // A protocol-looking record failed while the DCS
                    // transport is still live. Do not expose the rest
                    // of that control channel as terminal text. The
                    // application will terminate the client while this
                    // bounded recovery state drains through DCS ST.
                    failed.clear_current_record();
                    failed.recovering = true;
                    failed.recovery_record_truncated = false;
                    failed.saw_exit = false;
                    failed.terminator_escape_seen = false;
                    self.active = Some(failed);
                }
                return;
            }
        };

        let ended = parsed
            .iter()
            .any(|event| matches!(event, ControlEvent::Ended));
        let saw_exit = parsed
            .iter()
            .any(|event| matches!(event, ControlEvent::Exit { .. }));
        if saw_exit {
            active.saw_exit = true;
        }
        if ends_line {
            active.clear_current_record();
        } else if record_on_ok {
            active.current_record.extend_from_slice(chunk);
        }
        events.extend(parsed.into_iter().map(|event| GatewayEvent::Control {
            connection_id,
            event,
        }));
        if ended {
            let active = self.active.take().expect("parser just ended");
            self.next_connection_id = connection_id;
            if active.saw_exit {
                events.push(GatewayEvent::ConnectionEnded { connection_id });
            } else {
                events.push(GatewayEvent::ConnectionFailed {
                    connection_id,
                    reason: GatewayFailure::MissingExit,
                });
            }
        }
    }
}

fn emit_direct(events: &mut Vec<GatewayEvent>, direct: &mut Vec<u8>) {
    if !direct.is_empty() {
        events.push(GatewayEvent::DirectOutput(std::mem::take(direct)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_all<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Vec<GatewayEvent> {
        let mut router = TmuxGatewayRouter::new();
        let mut events = Vec::new();
        for chunk in chunks {
            for event in router.push(chunk).unwrap() {
                match (events.last_mut(), event) {
                    (Some(GatewayEvent::DirectOutput(prev)), GatewayEvent::DirectOutput(next)) => {
                        prev.extend_from_slice(&next)
                    }
                    (_, event) => events.push(event),
                }
            }
        }
        events
    }

    #[test]
    fn current_record_caps_retained_capacity_after_oversized_partial_line() {
        let mut router = TmuxGatewayRouter::new();
        router.push(b"\x1bP1000p%message ").unwrap();
        let huge = vec![b'x'; MAX_RETAINED_RECORD_CAPACITY + 2048];
        router.push(&huge).unwrap();
        assert!(
            router.active.as_ref().unwrap().current_record.capacity()
                > MAX_RETAINED_RECORD_CAPACITY
        );
        router.push(b"\n").unwrap();
        assert!(
            router.active.as_ref().unwrap().current_record.capacity()
                <= MAX_RETAINED_RECORD_CAPACITY
        );
    }

    #[test]
    fn bulk_scanning_matches_byte_by_byte_routing_across_boundaries() {
        let oversized_direct = [
            b"\x1bP1000p".as_slice(),
            &vec![b'D'; 64 * 1024 + 5],
            b"\nnormal direct".as_slice(),
        ]
        .concat();
        let streams: [&[u8]; 5] = [
            b"lead\x1bP100x\x1b\x1bP1000p%begin 1 2 0\n\x1b[32mhi\x1b[0m\n%end 1 2 0\n%output %0 a\\033b\n%exit\n\x1b\\tail",
            b"\x1bP1000p%exit\n\x1b[31merr\x1b[0m\n",
            b"\x1bP1000p%exit\ndirect-without-st\n",
            b"\x1bP1000p\x1b\\after-missing-exit",
            &oversized_direct,
        ];

        for stream in streams {
            let whole = route_all([stream]);
            let one_byte = route_all(stream.iter().map(std::slice::from_ref));
            assert_eq!(whole, one_byte);
        }
    }

    #[test]
    fn poisoned_parser_recovers_st_and_trailing_direct_bytes_identically_to_byte_by_byte() {
        fn route_after_finish_direct<'a>(
            chunks: impl IntoIterator<Item = &'a [u8]>,
        ) -> (Vec<GatewayEvent>, GatewayLifecycleState) {
            let mut router = TmuxGatewayRouter::new();
            let mut events = router.push(b"\x1bP1000p").unwrap();
            assert!(router.finish_direct().is_err());
            for chunk in chunks {
                for event in router.push(chunk).unwrap() {
                    match (events.last_mut(), event) {
                        (
                            Some(GatewayEvent::DirectOutput(prev)),
                            GatewayEvent::DirectOutput(next),
                        ) => prev.extend_from_slice(&next),
                        (_, event) => events.push(event),
                    }
                }
            }
            (events, router.lifecycle_state())
        }

        let tail = b"%\x1b\\tail";
        let (whole_events, whole_state) = route_after_finish_direct([tail.as_slice()]);
        let (byte_events, byte_state) =
            route_after_finish_direct(tail.iter().map(std::slice::from_ref));
        assert_eq!(whole_events, byte_events);
        assert_eq!(whole_state, GatewayLifecycleState::Direct);
        assert_eq!(byte_state, GatewayLifecycleState::Direct);
        assert!(whole_events.iter().any(|event| matches!(
            event,
            GatewayEvent::ConnectionFailed {
                connection_id: 1,
                reason: GatewayFailure::Protocol(_),
            }
        )));
        assert!(
            whole_events
                .iter()
                .any(|event| matches!(event, GatewayEvent::ConnectionEnded { connection_id: 1 }))
        );
        assert!(
            whole_events.iter().any(
                |event| matches!(event, GatewayEvent::DirectOutput(bytes) if bytes == b"tail")
            )
        );
    }
}
