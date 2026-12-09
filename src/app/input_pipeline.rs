use super::paste::{PASTE_START, PendingPaste, PhysicalPaste};
use super::protocol::{
    FOCUS_IN_EVENT, ModifyOtherKeysStatus, SequenceStatus, focus_event_status,
    is_invalid_ss3_prefix, modify_other_keys_status, osc_status_from,
};
use super::*;
use smallvec::{SmallVec, smallvec};

pub(super) type RawBytes = SmallVec<[u8; 64]>;
pub(super) type KeyId = (KeyCode, bool);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ForwardedInputTarget {
    RootPty,
    TmuxPane {
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ApplicationInputOwner {
    pub(super) route: ForwardedInputTarget,
    pub(super) view_id: ViewId,
    pub(super) application_context_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ApplicationKeyTarget {
    pub(super) owner: ApplicationInputOwner,
    pub(super) kitty_keyboard_flags: u8,
}

pub(super) struct ForwardedKeyPress {
    pub(super) target: ApplicationKeyTarget,
    pub(super) defer_release: bool,
}

pub(super) struct DeferredKittyRelease {
    pub(super) target: ApplicationKeyTarget,
    pub(super) bytes: Vec<u8>,
    pub(super) release_at_ms: u128,
}

#[derive(Clone, Copy)]
pub(super) struct KittyInputHandoff {
    pub(super) target: ForwardedInputTarget,
    pub(super) deadline_ms: u128,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputScope {
    Normal,
    PasteModal { popup: ViewId, active: ViewId },
    ReleasesOnly,
}

impl InputScope {
    pub(super) fn intersect(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::ReleasesOnly
        }
    }
}

pub(super) enum PendingInputStep {
    NeedMoreBytes,
    Focus {
        focused: bool,
    },
    Event {
        event: Event,
        raw: RawBytes,
        log_label: &'static str,
    },
    Raw {
        raw: RawBytes,
        log_label: &'static str,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConsumedKeyPress {
    Binding,
    Modal(InputScope),
}

pub(super) enum ReleaseTracking {
    SwallowConsumed,
    Forwarded(Option<ForwardedKeyPress>),
}

/// Owns buffered terminal input bytes, incremental OSC scan state, bracketed
/// paste state, paste confirmation tracking, and Kitty key-press/release
/// lifecycle state on behalf of `App`.
pub(super) struct InputPipeline {
    pending_input: VecDeque<u8>,
    input_scope: InputScope,
    pub(super) probe_input_scope: InputScope,
    osc_scan_cursor: usize,
    pending_input_last_at: Option<u128>,
    pending_input_timeout_ms: u128,
    physical_paste: Option<PhysicalPaste>,
    pub(super) pending_paste: Option<PendingPaste>,
    consumed_key_presses: HashMap<KeyId, ConsumedKeyPress>,
    view_transition_key_presses: HashSet<KeyId>,
    forwarded_key_presses: HashMap<KeyId, ForwardedKeyPress>,
    deferred_kitty_releases: VecDeque<DeferredKittyRelease>,
    kitty_ctrl_c_input_handoff: Option<KittyInputHandoff>,
    last_stdin_update: Option<u128>,
    #[cfg(test)]
    osc_scan_steps: usize,
}

impl InputPipeline {
    pub(super) fn new() -> Self {
        Self {
            pending_input: VecDeque::new(),
            input_scope: InputScope::Normal,
            probe_input_scope: InputScope::Normal,
            osc_scan_cursor: 0,
            pending_input_last_at: None,
            pending_input_timeout_ms: DEFAULT_LEGACY_ESCAPE_TIMEOUT_MS,
            physical_paste: None,
            pending_paste: None,
            consumed_key_presses: HashMap::new(),
            view_transition_key_presses: HashSet::new(),
            forwarded_key_presses: HashMap::new(),
            deferred_kitty_releases: VecDeque::new(),
            kitty_ctrl_c_input_handoff: None,
            last_stdin_update: None,
            #[cfg(test)]
            osc_scan_steps: 0,
        }
    }

    #[must_use]
    pub(super) fn pending_input_len(&self) -> usize {
        self.pending_input.len()
    }

    #[must_use]
    pub(super) fn has_pending_input(&self) -> bool {
        !self.pending_input.is_empty()
    }

    pub(super) fn refresh_pending_input_timestamp(&mut self, now_ms: u128) {
        if !self.pending_input.is_empty() {
            self.pending_input_last_at = Some(now_ms);
        }
    }

    #[must_use]
    pub(super) fn is_in_physical_paste(&self) -> bool {
        self.physical_paste.is_some()
    }

    pub(super) fn push_physical_paste_byte(
        &mut self,
        byte: u8,
    ) -> Option<std::result::Result<String, &'static str>> {
        let paste = self.physical_paste.as_mut()?;
        if !paste.push(byte) {
            return None;
        }
        let paste = self
            .physical_paste
            .take()
            .expect("physical paste completed");
        Some(paste.into_contents())
    }

    /// A partial sequence or paste frame keeps its original dispatch scope.
    /// When the scope changes mid-frame, only an owed key release is safe.
    pub(super) fn input_scope(&mut self, incoming: InputScope) -> InputScope {
        if self.pending_input.is_empty() && self.physical_paste.is_none() {
            self.input_scope = incoming;
        } else {
            self.input_scope = self.input_scope.intersect(incoming);
        }
        self.input_scope
    }

    pub(super) fn push_pending_byte(&mut self, byte: u8, now_ms: u128, timeout_ms: u128) {
        self.pending_input_last_at = Some(now_ms);
        self.pending_input_timeout_ms = timeout_ms;
        self.pending_input.push_back(byte);
    }

    pub(super) fn next_pending_step(&mut self) -> PendingInputStep {
        if self.pending_input.is_empty() {
            return PendingInputStep::NeedMoreBytes;
        }
        if self.pending_input.len() == 1 && self.pending_input[0] == b'\x1B' {
            return PendingInputStep::NeedMoreBytes;
        }

        let buf = self.pending_input.make_contiguous();
        match osc_status_from(
            buf,
            &mut self.osc_scan_cursor,
            #[cfg(test)]
            &mut self.osc_scan_steps,
        ) {
            SequenceStatus::Complete(osc_len) => {
                return PendingInputStep::Raw {
                    raw: self.drain_pending_bytes(osc_len),
                    log_label: "recognized OSC sequence",
                };
            }
            SequenceStatus::Incomplete => return PendingInputStep::NeedMoreBytes,
            SequenceStatus::None => {}
        }

        match focus_event_status(buf) {
            SequenceStatus::Complete(focused) => {
                self.consume_pending_prefix(FOCUS_IN_EVENT.len());
                return PendingInputStep::Focus { focused };
            }
            SequenceStatus::Incomplete => return PendingInputStep::NeedMoreBytes,
            SequenceStatus::None => {}
        }

        match modify_other_keys_status(buf) {
            ModifyOtherKeysStatus::Event(len, event) => {
                return PendingInputStep::Event {
                    event,
                    raw: self.drain_pending_bytes(len),
                    log_label: "parsed terminal event bytes",
                };
            }
            ModifyOtherKeysStatus::Raw(len) => {
                return PendingInputStep::Raw {
                    raw: self.drain_pending_bytes(len),
                    log_label: "recognized modifyOtherKeys sequence",
                };
            }
            ModifyOtherKeysStatus::Incomplete => return PendingInputStep::NeedMoreBytes,
            ModifyOtherKeysStatus::None => {}
        }

        if is_invalid_ss3_prefix(buf) {
            return PendingInputStep::Event {
                event: Event::Key(KeyEvent::new(KeyCode::Char('O')).modifiers(KeyModifiers::ALT)),
                raw: self.drain_pending_bytes(2),
                log_label: "reclassified partial SS3 as Alt-O",
            };
        }

        if buf == PASTE_START {
            self.clear_pending_input();
            self.physical_paste = Some(PhysicalPaste::new());
            return PendingInputStep::NeedMoreBytes;
        }

        match Event::parse_from(buf) {
            Ok(Some(event)) => {
                let raw = RawBytes::from_slice(buf);
                self.clear_pending_input();
                PendingInputStep::Event {
                    event,
                    raw,
                    log_label: "parsed terminal event bytes",
                }
            }
            Ok(None) => PendingInputStep::NeedMoreBytes,
            Err(_) => {
                let raw_byte = self
                    .pending_input
                    .pop_front()
                    .expect("pending input should not be empty");
                self.osc_scan_cursor = 0;
                if self.pending_input.is_empty() {
                    self.clear_pending_input();
                }
                PendingInputStep::Raw {
                    raw: smallvec![raw_byte],
                    log_label: "forwarding undecodable byte",
                }
            }
        }
    }

    pub(super) fn take_oversized_pending_input(&mut self) -> Option<Vec<u8>> {
        if self.pending_input.len() < MAX_PENDING_TERMINAL_INPUT_BYTES {
            return None;
        }
        let raw = self.pending_input.drain(..).collect::<Vec<_>>();
        self.clear_pending_input();
        Some(raw)
    }

    pub(super) fn take_timed_out_pending_input(&mut self, now_ms: u128) -> Option<RawBytes> {
        let last_at = self.pending_input_last_at?;
        if self.pending_input.is_empty() {
            self.clear_pending_input();
            return None;
        }
        if now_ms.saturating_sub(last_at) < self.pending_input_timeout_ms {
            return None;
        }
        let raw = self.pending_input.drain(..).collect();
        self.clear_pending_input();
        Some(raw)
    }

    fn consume_pending_prefix(&mut self, len: usize) {
        self.pending_input.drain(..len);
        self.osc_scan_cursor = 0;
        if self.pending_input.is_empty() {
            self.clear_pending_input();
        }
    }

    fn drain_pending_bytes(&mut self, len: usize) -> RawBytes {
        let raw = self.pending_input.drain(..len).collect();
        self.osc_scan_cursor = 0;
        if self.pending_input.is_empty() {
            self.clear_pending_input();
        }
        raw
    }

    fn clear_pending_input(&mut self) {
        self.pending_input.clear();
        self.osc_scan_cursor = 0;
        self.pending_input_last_at = None;
    }

    pub(super) fn mark_key_consumed(&mut self, key_id: KeyId) {
        self.consumed_key_presses
            .insert(key_id, ConsumedKeyPress::Binding);
    }

    pub(super) fn unmark_key_consumed(&mut self, key_id: KeyId) {
        self.consumed_key_presses.remove(&key_id);
    }

    pub(super) fn mark_view_transition_key(&mut self, key_id: KeyId) {
        self.view_transition_key_presses.insert(key_id);
    }

    pub(super) fn clear_view_transition_key(&mut self, key_id: KeyId) {
        self.view_transition_key_presses.remove(&key_id);
    }

    pub(super) fn clear_key_tracking(&mut self, key_id: KeyId) {
        self.consumed_key_presses.remove(&key_id);
        self.forwarded_key_presses.remove(&key_id);
        self.view_transition_key_presses.remove(&key_id);
    }

    pub(super) fn modal_key_scope(
        &self,
        key_id: KeyId,
        kind: KeyEventKind,
        scope: InputScope,
    ) -> InputScope {
        if kind == KeyEventKind::Press {
            return scope;
        }
        match self.consumed_key_presses.get(&key_id) {
            Some(ConsumedKeyPress::Modal(owner)) => *owner,
            _ => InputScope::ReleasesOnly,
        }
    }

    pub(super) fn consume_modal_key(
        &mut self,
        key_id: KeyId,
        kind: KeyEventKind,
        owner: InputScope,
    ) {
        if kind == KeyEventKind::Press {
            self.clear_key_tracking(key_id);
        }
        if !self.forwarded_key_presses.contains_key(&key_id) {
            self.consumed_key_presses
                .insert(key_id, ConsumedKeyPress::Modal(owner));
        }
    }

    /// A popup or discarded typeahead can still own a key after the input
    /// scope ends. A fresh press starts a new lifecycle.
    pub(super) fn suppress_modal_repeat(&mut self, key_id: KeyId, kind: KeyEventKind) -> bool {
        if !matches!(
            self.consumed_key_presses.get(&key_id),
            Some(ConsumedKeyPress::Modal(_))
        ) {
            return false;
        }
        if kind == KeyEventKind::Press {
            self.consumed_key_presses.remove(&key_id);
        }
        kind == KeyEventKind::Repeat
    }

    pub(super) fn record_forwarded_key_press(&mut self, key_id: KeyId, press: ForwardedKeyPress) {
        self.forwarded_key_presses.insert(key_id, press);
    }

    pub(super) fn take_key_release(&mut self, key_id: KeyId) -> ReleaseTracking {
        let forwarded_press = self.forwarded_key_presses.remove(&key_id);
        let command_consumed = self.consumed_key_presses.remove(&key_id).is_some();
        let transition_consumed = self.view_transition_key_presses.remove(&key_id);
        if command_consumed || transition_consumed {
            ReleaseTracking::SwallowConsumed
        } else {
            ReleaseTracking::Forwarded(forwarded_press)
        }
    }

    /// Buffers a deferred Kitty Ctrl-C release across a potential application
    /// exit handoff. Returns `true` if the oldest entry had to be evicted at
    /// `MAX_DEFERRED_KITTY_RELEASES`.
    pub(super) fn defer_kitty_release(
        &mut self,
        target: ApplicationKeyTarget,
        bytes: &[u8],
        now_ms: u128,
    ) -> bool {
        let evicted = if self.deferred_kitty_releases.len() == MAX_DEFERRED_KITTY_RELEASES {
            self.deferred_kitty_releases.pop_front();
            true
        } else {
            false
        };
        self.deferred_kitty_releases
            .push_back(DeferredKittyRelease {
                target,
                bytes: bytes.to_vec(),
                release_at_ms: now_ms.saturating_add(KITTY_CTRL_C_RELEASE_HANDOFF_MS),
            });
        evicted
    }

    #[must_use]
    pub(super) fn deferred_kitty_release_count(&self) -> usize {
        self.deferred_kitty_releases.len()
    }

    pub(super) fn pop_deferred_kitty_release(&mut self) -> Option<DeferredKittyRelease> {
        self.deferred_kitty_releases.pop_front()
    }

    pub(super) fn requeue_deferred_kitty_release(&mut self, release: DeferredKittyRelease) {
        self.deferred_kitty_releases.push_back(release);
    }

    pub(super) fn arm_kitty_ctrl_c_handoff(&mut self, target: ForwardedInputTarget, now_ms: u128) {
        self.kitty_ctrl_c_input_handoff = Some(KittyInputHandoff {
            target,
            deadline_ms: now_ms.saturating_add(KITTY_CTRL_C_INPUT_HANDOFF_MS),
        });
    }

    pub(super) fn clear_kitty_ctrl_c_handoff(&mut self, target: ForwardedInputTarget) {
        if self
            .kitty_ctrl_c_input_handoff
            .is_some_and(|handoff| handoff.target == target)
        {
            self.kitty_ctrl_c_input_handoff = None;
        }
    }

    #[must_use]
    pub(super) fn has_kitty_ctrl_c_handoff(&self) -> bool {
        self.kitty_ctrl_c_input_handoff.is_some()
    }

    pub(super) fn should_quarantine_kitty_ctrl_c(
        &mut self,
        now_ms: u128,
        current_target: Option<(ForwardedInputTarget, u8)>,
    ) -> bool {
        let Some(handoff) = self.kitty_ctrl_c_input_handoff else {
            return false;
        };
        if now_ms > handoff.deadline_ms {
            self.kitty_ctrl_c_input_handoff = None;
            return false;
        }
        current_target == Some((handoff.target, 0))
    }

    pub(super) fn record_stdin_update(&mut self, now_ms: u128) {
        self.last_stdin_update = Some(now_ms);
    }

    #[must_use]
    pub(super) fn last_stdin_update(&self) -> Option<u128> {
        self.last_stdin_update
    }

    /// Returns the earliest pending input escape timeout or deferred Kitty
    /// release deadline.
    #[must_use]
    pub(super) fn next_deadline_ms(&self, _now_ms: u128) -> Option<u128> {
        let pending_input_deadline = self
            .pending_input_last_at
            .map(|last_at| last_at.saturating_add(self.pending_input_timeout_ms));
        let deferred_release_deadline = self
            .deferred_kitty_releases
            .iter()
            .map(|release| release.release_at_ms)
            .min();
        match (pending_input_deadline, deferred_release_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    #[cfg(test)]
    pub(super) fn set_pending_input_deadline_for_test(
        &mut self,
        last_at: Option<u128>,
        timeout_ms: u128,
    ) {
        self.pending_input_last_at = last_at;
        self.pending_input_timeout_ms = timeout_ms;
    }

    #[cfg(test)]
    pub(super) fn push_deferred_kitty_release_for_test(&mut self, release: DeferredKittyRelease) {
        self.deferred_kitty_releases.push_back(release);
    }

    #[cfg(test)]
    pub(super) fn clear_deferred_kitty_releases_for_test(&mut self) {
        self.deferred_kitty_releases.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_osc_input_burst_scans_linearly_up_to_limit() {
        let mut pipeline = InputPipeline::new();
        let payload_len = MAX_PENDING_TERMINAL_INPUT_BYTES - 10;
        let mut burst = Vec::with_capacity(payload_len);
        burst.extend_from_slice(b"\x1B]0;");
        // Include standalone ESC bytes and consecutive ESC pairs that are not
        // followed by `\` to verify incremental cursor backtracking stays O(1)
        // per byte and preserves exact ST termination.
        for index in 4..payload_len - 2 {
            burst.push(if matches!(index % 97, 0 | 1) {
                b'\x1B'
            } else {
                b'a'
            });
        }
        burst.push(b'\x1B');
        burst.push(b'a');

        for (index, &byte) in burst.iter().enumerate() {
            pipeline.push_pending_byte(byte, 100, 30);
            if index == 0 {
                assert!(matches!(
                    pipeline.next_pending_step(),
                    PendingInputStep::NeedMoreBytes
                ));
                continue;
            }
            assert!(matches!(
                pipeline.next_pending_step(),
                PendingInputStep::NeedMoreBytes
            ));
        }

        // Total byte checks must stay strictly linear in payload size: each
        // ordinary byte is checked once, and each trailing standalone ESC is
        // checked at most twice (once when arriving, once when resolved by the
        // following byte), avoiding the quadratic O(N^2) prefix rescan (>2B
        // steps at 64 KiB).
        let embedded_escapes = burst.iter().filter(|&&b| b == b'\x1B').count();
        assert!(
            pipeline.osc_scan_steps <= burst.len() + embedded_escapes,
            "expected linear OSC scan steps, got {} for {} bytes ({} ESC bytes)",
            pipeline.osc_scan_steps,
            burst.len(),
            embedded_escapes
        );
        assert_eq!(pipeline.pending_input_len(), burst.len());

        // Completing the OSC with consecutive ESC followed by ST (`ESC ESC \`)
        // across split boundaries must keep cursor on the second ESC and then
        // emit the exact accumulated sequence.
        pipeline.push_pending_byte(b'\x1B', 101, 30);
        assert!(matches!(
            pipeline.next_pending_step(),
            PendingInputStep::NeedMoreBytes
        ));
        pipeline.push_pending_byte(b'\x1B', 101, 30);
        assert!(matches!(
            pipeline.next_pending_step(),
            PendingInputStep::NeedMoreBytes
        ));
        pipeline.push_pending_byte(b'\\', 101, 30);
        match pipeline.next_pending_step() {
            PendingInputStep::Raw { raw, .. } => {
                assert_eq!(raw.len(), burst.len() + 3);
                assert!(raw.starts_with(b"\x1B]0;"));
                assert!(raw.ends_with(b"\x1B\x1B\\"));
            }
            _ => panic!("expected completed OSC raw sequence"),
        }
        assert_eq!(pipeline.pending_input_len(), 0);
        assert_eq!(pipeline.osc_scan_cursor, 0);
        assert_eq!(pipeline.next_deadline_ms(101), None);

        // Subsequent BEL-terminated OSC still parses cleanly after cursor reset.
        let steps_before = pipeline.osc_scan_steps;
        for &byte in b"\x1B]2;ok\x07" {
            pipeline.push_pending_byte(byte, 200, 30);
            match pipeline.next_pending_step() {
                PendingInputStep::NeedMoreBytes => {}
                PendingInputStep::Raw { raw, .. } => {
                    assert_eq!(raw.as_slice(), b"\x1B]2;ok\x07");
                }
                _ => panic!("unexpected pending input step"),
            }
        }
        assert!(pipeline.osc_scan_steps - steps_before <= 8);
    }

    #[test]
    fn oversized_incomplete_osc_burst_flushes_and_resets_cursor() {
        let mut pipeline = InputPipeline::new();
        pipeline.push_pending_byte(b'\x1B', 10, 30);
        pipeline.push_pending_byte(b']', 10, 30);
        assert!(matches!(
            pipeline.next_pending_step(),
            PendingInputStep::NeedMoreBytes
        ));
        for _ in 2..MAX_PENDING_TERMINAL_INPUT_BYTES {
            pipeline.push_pending_byte(b'x', 10, 30);
            assert!(matches!(
                pipeline.next_pending_step(),
                PendingInputStep::NeedMoreBytes
            ));
        }

        assert!(
            pipeline.osc_scan_steps <= MAX_PENDING_TERMINAL_INPUT_BYTES + 4,
            "unexpected scan steps at 64 KiB limit: {}",
            pipeline.osc_scan_steps
        );
        let flushed = pipeline
            .take_oversized_pending_input()
            .expect("oversized sequence flushes at 64 KiB bound");
        assert_eq!(flushed.len(), MAX_PENDING_TERMINAL_INPUT_BYTES);
        assert_eq!(pipeline.osc_scan_cursor, 0);
        assert_eq!(pipeline.next_deadline_ms(10), None);
    }

    #[test]
    fn next_deadline_ms_tracks_pending_input_and_deferred_kitty_releases() {
        let mut pipeline = InputPipeline::new();
        assert_eq!(pipeline.next_deadline_ms(100), None);

        pipeline.push_pending_byte(b'\x1B', 100, 30);
        assert_eq!(pipeline.next_deadline_ms(100), Some(130));

        let target = ApplicationKeyTarget {
            owner: ApplicationInputOwner {
                route: ForwardedInputTarget::RootPty,
                view_id: ViewId(1),
                application_context_epoch: 1,
            },
            kitty_keyboard_flags: 1,
        };
        assert!(!pipeline.defer_kitty_release(target, b"\x1b[99;5:3u", 105));
        assert_eq!(
            pipeline.next_deadline_ms(105),
            Some(130.min(105 + KITTY_CTRL_C_RELEASE_HANDOFF_MS))
        );

        assert!(pipeline.take_timed_out_pending_input(129).is_none());
        let timed_out = pipeline
            .take_timed_out_pending_input(130)
            .expect("escape times out at boundary");
        assert_eq!(timed_out.as_slice(), b"\x1B");
        assert_eq!(
            pipeline.next_deadline_ms(130),
            Some(105 + KITTY_CTRL_C_RELEASE_HANDOFF_MS)
        );
    }

    #[test]
    fn kitty_ctrl_c_handoff_quarantine_honors_target_and_deadline() {
        let mut pipeline = InputPipeline::new();
        pipeline.arm_kitty_ctrl_c_handoff(ForwardedInputTarget::RootPty, 1_000);
        assert!(pipeline.should_quarantine_kitty_ctrl_c(
            1_000 + KITTY_CTRL_C_INPUT_HANDOFF_MS,
            Some((ForwardedInputTarget::RootPty, 0)),
        ));
        assert!(!pipeline.should_quarantine_kitty_ctrl_c(
            1_000 + KITTY_CTRL_C_INPUT_HANDOFF_MS,
            Some((ForwardedInputTarget::RootPty, 1)),
        ));
        assert!(!pipeline.should_quarantine_kitty_ctrl_c(
            1_001 + KITTY_CTRL_C_INPUT_HANDOFF_MS,
            Some((ForwardedInputTarget::RootPty, 0)),
        ));
        // Once expired, re-checking earlier timestamp stays cleared.
        assert!(
            !pipeline
                .should_quarantine_kitty_ctrl_c(1_000, Some((ForwardedInputTarget::RootPty, 0)),)
        );
    }
}
