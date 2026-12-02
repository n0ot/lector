//! Generic, application-authored terminal accessibility messages.
//!
//! The transport is a versioned APC payload. Applications may suppress
//! Lector's automatic presentation heuristics and provide a semantic spoken
//! replacement without Lector needing application-specific knowledge.

use std::{fmt::Write, ops::Range};
const CAPABILITIES_PREFIX: &[u8] = b"\x1b_Lector;A11y;1;capabilities;";
const ST: &[u8] = b"\x1b\\";
const TOKEN_CAPABILITIES: &[u8] = b";cue=blank;link=1;inline=link;token=";
const DISABLED_CAPABILITIES: &[u8] = b";disabled=1";
const TOKEN_BYTES: usize = 16;
pub(crate) const ENABLED_ANNOUNCEMENT: &str = "application accessibility enabled";
const PREFIX: &[u8] = b"Lector;A11y;1;";
pub(crate) const MAX_SPEECH_BYTES: usize = 2_000;
const MAX_LINKS: usize = 32;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ApplicationAccessibilityPolicy {
    pub(crate) suppress_auto_read: bool,
    pub(crate) suppress_cursor_tracking: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ApplicationAccessibilityCommand {
    Set(ApplicationAccessibilityPolicy),
    Speak(ApplicationAccessibilitySpeech),
    End,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ApplicationAccessibilitySpeech {
    pub(crate) text: String,
    pub(crate) links: Vec<Range<usize>>,
    pub(crate) cue: Option<crate::speech::protocol::SoundCue>,
    /// Application-provided indentation for semantic line content. Lector
    /// applies the user's indentation-reporting preference and tracks changes;
    /// the application does not decide whether it is spoken.
    pub(crate) indentation: Option<u16>,
}

impl ApplicationAccessibilitySpeech {
    pub(crate) fn heap_bytes(&self) -> usize {
        self.text.len().saturating_add(
            self.links
                .capacity()
                .saturating_mul(std::mem::size_of::<Range<usize>>()),
        )
    }
}

/// The user can block negotiation for this view. A terminal context change
/// discards its credential but preserves the user's choice and the enabled
/// state, so a client can negotiate a new credential without another notice.
#[derive(Default)]
pub(crate) struct ApplicationAccessibilitySession {
    permission: Permission,
    token: Option<String>,
    authenticated: bool,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Permission {
    #[default]
    Available,
    Enabled,
    Blocked,
}

pub(crate) enum SessionEvent {
    Activated,
    Command(ApplicationAccessibilityCommand),
}

impl ApplicationAccessibilitySession {
    pub(crate) fn receive(
        &mut self,
        content: &[u8],
        truncated: bool,
        replies: &mut Vec<u8>,
    ) -> Option<SessionEvent> {
        let body = content.strip_prefix(PREFIX).filter(|_| !truncated)?;
        if let Some(id) = body.strip_prefix(b"query;").filter(|id| valid_query_id(id)) {
            if self.permission == Permission::Blocked {
                append_capabilities(replies, id, None);
            } else {
                if self.token.is_none() {
                    self.token = new_token();
                }
                if let Some(token) = &self.token {
                    append_capabilities(replies, id, Some(token));
                }
            }
            return None;
        }

        // Authenticate before interpreting policy or speech fields. The
        // token is minted by the receiver and is never taken from output.
        let body = body
            .strip_prefix(self.token.as_ref()?.as_bytes())?
            .strip_prefix(b";")?;
        if body == b"enable" {
            self.authenticated = true;
            if self.permission == Permission::Available {
                self.permission = Permission::Enabled;
                return Some(SessionEvent::Activated);
            }
            return None;
        }
        if !self.authenticated {
            return None;
        }
        let command = parse_command(body)?;
        if matches!(command, ApplicationAccessibilityCommand::End) {
            self.permission = Permission::Available;
            self.reset_context();
        }
        Some(SessionEvent::Command(command))
    }

    pub(crate) fn inherit_permission(&mut self, previous: &Self) {
        self.permission = previous.permission;
    }

    fn block(&mut self) {
        self.permission = Permission::Blocked;
        self.reset_context();
    }

    pub(crate) fn toggle(&mut self) -> bool {
        if self.permission == Permission::Enabled {
            self.block();
            false
        } else {
            self.permission = Permission::Enabled;
            true
        }
    }

    pub(crate) fn reset_context(&mut self) {
        self.token = None;
        self.authenticated = false;
    }
}

pub(crate) fn is_protocol_message(content: &[u8]) -> bool {
    content.starts_with(PREFIX)
}

fn new_token() -> Option<String> {
    let mut bytes = [0; TOKEN_BYTES];
    getrandom::fill(&mut bytes).ok()?;
    let mut token = String::with_capacity(TOKEN_BYTES * 2);
    for byte in bytes {
        write!(&mut token, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Some(token)
}

fn parse_command(body: &[u8]) -> Option<ApplicationAccessibilityCommand> {
    if body == b"end" {
        return Some(ApplicationAccessibilityCommand::End);
    }
    if let Some(settings) = body.strip_prefix(b"set;") {
        return parse_settings(settings).map(ApplicationAccessibilityCommand::Set);
    }
    if let Some(encoded) = body.strip_prefix(b"say-link;") {
        return decode_speech(encoded).map(|text| {
            let link = 0..text.len();
            ApplicationAccessibilityCommand::Speak(ApplicationAccessibilitySpeech {
                text,
                links: std::iter::once(link).collect(),
                ..Default::default()
            })
        });
    }
    if let Some(body) = body.strip_prefix(b"cue;blank;") {
        let (indentation, encoded) = if let Some(line) = body.strip_prefix(b"indent=") {
            let (indentation, encoded) = parse_line(line)?;
            (Some(indentation), encoded)
        } else {
            (None, body)
        };
        let text = if encoded.is_empty() {
            String::new()
        } else {
            decode_speech(encoded)?
        };
        return Some(ApplicationAccessibilityCommand::Speak(
            ApplicationAccessibilitySpeech {
                text,
                indentation,
                cue: Some(crate::speech::protocol::SoundCue::Blank),
                ..Default::default()
            },
        ));
    }
    if let Some(encoded) = body.strip_prefix(b"say;") {
        return parse_annotated_speech(encoded, None);
    }
    let (indentation, encoded) = parse_line(body.strip_prefix(b"line;indent=")?)?;
    parse_annotated_speech(encoded, Some(indentation))
}

fn parse_annotated_speech(
    payload: &[u8],
    indentation: Option<u16>,
) -> Option<ApplicationAccessibilityCommand> {
    let (ranges, encoded) = if let Some(marked) = payload.strip_prefix(b"links=") {
        let (ranges, encoded) = marked.split_at(marked.iter().position(|byte| *byte == b';')?);
        (Some(ranges), &encoded[1..])
    } else {
        (None, payload)
    };
    let text = decode_speech(encoded)?;
    let mut links = Vec::new();
    if let Some(ranges) = ranges {
        for range in ranges.split(|byte| *byte == b',') {
            let (start, end) = std::str::from_utf8(range).ok()?.split_once('-')?;
            let start = parse_decimal(start.as_bytes())?;
            let end = parse_decimal(end.as_bytes())?;
            if links.len() == MAX_LINKS
                || start >= end
                || !text.is_char_boundary(start)
                || !text.is_char_boundary(end)
                || links
                    .last()
                    .is_some_and(|previous: &Range<usize>| previous.end > start)
            {
                return None;
            }
            links.push(start..end);
        }
    }
    Some(ApplicationAccessibilityCommand::Speak(
        ApplicationAccessibilitySpeech {
            text,
            indentation,
            links,
            ..Default::default()
        },
    ))
}

fn parse_decimal<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn parse_line(body: &[u8]) -> Option<(u16, &[u8])> {
    let separator = body.iter().position(|byte| *byte == b';')?;
    let (indentation, encoded) = body.split_at(separator);
    Some((parse_decimal(indentation)?, &encoded[1..]))
}

fn valid_query_id(id: &[u8]) -> bool {
    !id.is_empty() && id.len() <= 32 && id.iter().all(u8::is_ascii_digit)
}

fn append_capabilities(reply: &mut Vec<u8>, id: &[u8], token: Option<&str>) {
    reply.extend_from_slice(CAPABILITIES_PREFIX);
    reply.extend_from_slice(id);
    if let Some(token) = token {
        reply.extend_from_slice(TOKEN_CAPABILITIES);
        reply.extend_from_slice(token.as_bytes());
    } else {
        reply.extend_from_slice(DISABLED_CAPABILITIES);
    }
    reply.extend_from_slice(ST);
}

/// Extract our own replies from the pane's terminal replies. Tmux owns all
/// other reports except the color replies handled by its dedicated API.
pub(crate) fn capability_replies(replies: &[u8]) -> impl Iterator<Item = &[u8]> {
    replies
        .split_inclusive(|byte| *byte == b'\\')
        .filter_map(|part| {
            let start = part
                .windows(CAPABILITIES_PREFIX.len())
                .rposition(|window| window == CAPABILITIES_PREFIX)?;
            let reply = &part[start..];
            let body = reply.strip_prefix(CAPABILITIES_PREFIX)?.strip_suffix(ST)?;
            let id_end = body.iter().position(|byte| *byte == b';')?;
            let (id, capabilities) = body.split_at(id_end);
            let valid_capabilities = capabilities == DISABLED_CAPABILITIES
                || capabilities
                    .strip_prefix(TOKEN_CAPABILITIES)
                    .is_some_and(|token| {
                        token.len() == TOKEN_BYTES * 2
                            && token
                                .iter()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    });
            (valid_query_id(id) && valid_capabilities).then_some(reply)
        })
}

fn parse_settings(settings: &[u8]) -> Option<ApplicationAccessibilityPolicy> {
    let mut policy = ApplicationAccessibilityPolicy::default();
    let mut saw_auto = false;
    let mut saw_cursor = false;
    for setting in settings.split(|byte| *byte == b';') {
        match setting {
            b"auto=0" if !saw_auto => {
                policy.suppress_auto_read = true;
                saw_auto = true;
            }
            b"auto=1" if !saw_auto => saw_auto = true,
            b"cursor=0" if !saw_cursor => {
                policy.suppress_cursor_tracking = true;
                saw_cursor = true;
            }
            b"cursor=1" if !saw_cursor => saw_cursor = true,
            _ => return None,
        }
    }
    (saw_auto && saw_cursor).then_some(policy)
}

fn decode_speech(encoded: &[u8]) -> Option<String> {
    let (pairs, remainder) = encoded.as_chunks::<2>();
    if pairs.is_empty() || !remainder.is_empty() || pairs.len() > MAX_SPEECH_BYTES {
        return None;
    }
    let mut decoded = Vec::with_capacity(pairs.len());
    for pair in pairs {
        decoded.push(hex_digit(pair[0])?.checked_mul(16)? + hex_digit(pair[1])?);
    }
    let text = String::from_utf8(decoded).ok()?;
    (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApplicationAccessibilityCommand, ApplicationAccessibilityPolicy,
        ApplicationAccessibilitySpeech, MAX_SPEECH_BYTES, parse_command,
    };

    #[test]
    fn accepts_ordered_utf8_link_ranges_in_say_and_line_messages() {
        for (header, indentation) in [("say;", None), ("line;indent=3;", Some(3))] {
            let message = format!("{header}links=2-4,5-8;6120c3a920656e64");
            let expected = ApplicationAccessibilitySpeech {
                text: "a é end".into(),
                links: vec![2..4, 5..8],
                indentation,
                ..Default::default()
            };
            assert_eq!(
                parse_command(message.as_bytes()),
                Some(ApplicationAccessibilityCommand::Speak(expected))
            );
        }
        for ranges in ["", "3-4", "2-9", "4-4", "2-5,4-6", "5-8,2-4", "2-4,"] {
            let message = format!("say;links={ranges};6120c3a920656e64");
            assert_eq!(parse_command(message.as_bytes()), None, "{ranges}");
        }
    }

    #[test]
    fn parses_policy_speech_and_end() {
        assert_eq!(
            parse_command(b"set;auto=0;cursor=0"),
            Some(ApplicationAccessibilityCommand::Set(
                ApplicationAccessibilityPolicy {
                    suppress_auto_read: true,
                    suppress_cursor_tracking: true,
                }
            ))
        );
        assert_eq!(
            parse_command(b"say;68c3a96c6c6f"),
            Some(ApplicationAccessibilityCommand::Speak(
                ApplicationAccessibilitySpeech {
                    text: "h\u{e9}llo".into(),
                    indentation: None,
                    ..Default::default()
                }
            ))
        );
        assert_eq!(
            parse_command(b"line;indent=12;696e64656e746564"),
            Some(ApplicationAccessibilityCommand::Speak(
                ApplicationAccessibilitySpeech {
                    text: "indented".into(),
                    indentation: Some(12),
                    ..Default::default()
                }
            ))
        );
        assert_eq!(
            parse_command(b"end"),
            Some(ApplicationAccessibilityCommand::End)
        );
    }

    #[test]
    fn rejects_ambiguous_or_unsafe_messages() {
        for content in [
            b"set;auto=0".as_slice(),
            b"set;auto=0;auto=1;cursor=0",
            b"say;0",
            b"say;gg",
            b"say;0a",
            b"line;indent=;74657874",
            b"line;indent=-1;74657874",
            b"line;indent=+1;74657874",
            b"line;indent=65536;74657874",
            b"line;indent=1;0a",
        ] {
            assert_eq!(parse_command(content), None, "accepted {content:?}");
        }
        let oversized = format!("say;{}", "61".repeat(MAX_SPEECH_BYTES + 1));
        assert_eq!(parse_command(oversized.as_bytes()), None);
    }
}
