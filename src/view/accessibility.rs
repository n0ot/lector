use super::View;
use crate::{
    application_accessibility::{
        ApplicationAccessibilityCommand, ApplicationAccessibilityPolicy,
        ApplicationAccessibilitySession, ApplicationAccessibilitySpeech, SessionEvent,
        SessionStatus, is_protocol_message,
    },
    presentation::ViewRevision,
    terminal::{
        CellWriteBoundary, ScreenIdentity, TerminalEvent, TerminalGeometry, TerminalSnapshot,
        UpdateSummary,
    },
};
use std::collections::VecDeque;

pub(super) const APPLICATION_SPEECH_MAX_ENTRIES: usize = 32;
pub(super) const APPLICATION_SPEECH_MAX_BYTES: usize = 32 * 1024;

pub(super) struct PendingApplicationSpeech {
    pub(super) epoch_generation: u64,
    pub(super) revision: ViewRevision,
    pub(super) speech: ApplicationAccessibilitySpeech,
}

#[derive(Default)]
pub(super) struct ApplicationAccessibilityState {
    session: ApplicationAccessibilitySession,
    pending_announcement: Option<ViewRevision>,
    policy_floor: ViewRevision,
    live_policy: ApplicationAccessibilityPolicy,
    presented_policy: ApplicationAccessibilityPolicy,
    pub(super) pending_speech: VecDeque<PendingApplicationSpeech>,
    pub(super) pending_speech_bytes: usize,
    internal: bool,
    semantic_indent_level: u16,
}

impl ApplicationAccessibilityState {
    pub(super) fn active_policy(
        &self,
        presentation_tracking: bool,
    ) -> ApplicationAccessibilityPolicy {
        if !self.internal && self.session.status() != SessionStatus::Enabled {
            return ApplicationAccessibilityPolicy::default();
        }
        if presentation_tracking {
            self.presented_policy
        } else {
            self.live_policy
        }
    }

    pub(super) fn live_policy(&self) -> ApplicationAccessibilityPolicy {
        self.live_policy
    }

    pub(super) fn presented_policy(&self) -> ApplicationAccessibilityPolicy {
        self.presented_policy
    }

    pub(super) fn apply_presented_policy(
        &mut self,
        accessibility_epoch_is_current: bool,
        frame_revision: ViewRevision,
        policy: ApplicationAccessibilityPolicy,
    ) {
        self.presented_policy =
            if accessibility_epoch_is_current && frame_revision >= self.policy_floor {
                policy
            } else {
                ApplicationAccessibilityPolicy::default()
            };
    }

    pub(super) fn is_internal(&self) -> bool {
        self.internal
    }

    pub(super) fn set_internal_policy(&mut self, semantic: bool) {
        self.internal = true;
        self.live_policy = ApplicationAccessibilityPolicy {
            suppress_auto_read: semantic,
            suppress_cursor_tracking: semantic,
        };
    }

    pub(super) fn toggle(&mut self) -> SessionStatus {
        let status = self.session.toggle();
        if status == SessionStatus::Muted {
            self.pending_announcement = None;
            self.clear_speech();
        }
        status
    }

    pub(super) fn move_session_from(&mut self, shadow: &mut Self, live_revision: ViewRevision) {
        self.live_policy = shadow.live_policy;
        self.session = std::mem::take(&mut shadow.session);
        self.pending_announcement = shadow.pending_announcement.take().map(|_| live_revision);
    }

    pub(super) fn carry_pending_for_presentation_handoff(
        &mut self,
        epoch_generation: u64,
        presented_revision: ViewRevision,
    ) {
        if self.internal {
            // Internal views can describe their initial state before the
            // scheduler takes ownership. Carry those unpresented messages
            // into the new epoch; delivery still waits for a render receipt.
            for pending in &mut self.pending_speech {
                pending.epoch_generation = epoch_generation;
            }
        }
        if let Some(pending) = &mut self.pending_announcement {
            *pending = presented_revision;
        }
    }

    pub(super) fn take_announcement(&mut self, through_revision: ViewRevision) -> bool {
        if self
            .pending_announcement
            .is_some_and(|pending| pending <= through_revision)
        {
            self.pending_announcement = None;
            true
        } else {
            false
        }
    }

    pub(super) fn queue_internal_speech(
        &mut self,
        epoch_generation: u64,
        revision: ViewRevision,
        speech: ApplicationAccessibilitySpeech,
    ) {
        debug_assert!(self.internal);
        self.queue_application_speech(epoch_generation, revision, speech);
    }

    pub(super) fn take_presented_speech(
        &mut self,
        epoch_generation: u64,
        through_revision: ViewRevision,
    ) -> Vec<ApplicationAccessibilitySpeech> {
        let mut speech = Vec::new();
        while self.pending_speech.front().is_some_and(|pending| {
            pending.epoch_generation < epoch_generation
                || pending.epoch_generation == epoch_generation
                    && pending.revision <= through_revision
        }) {
            let pending = self.pending_speech.pop_front().expect("front was present");
            self.pending_speech_bytes = self
                .pending_speech_bytes
                .saturating_sub(pending.speech.heap_bytes());
            if pending.epoch_generation == epoch_generation {
                speech.push(pending.speech);
            }
        }
        speech
    }

    pub(super) fn consume_update(
        &mut self,
        update: &mut UpdateSummary,
        retain_speech: bool,
        epoch_generation: u64,
        revision: ViewRevision,
    ) {
        let mut replies = Vec::new();
        update.effects.events.retain(|event| {
            let (content, truncated) = match event {
                TerminalEvent::TerminalContextChanged => {
                    self.session.reset_context();
                    self.clear(revision);
                    // A token invalidated within this batch must never be
                    // sent as the response to an earlier query.
                    replies.clear();
                    return false;
                }
                TerminalEvent::UnknownSequence { content, truncated }
                    if is_protocol_message(content) =>
                {
                    (content, *truncated)
                }
                _ => return true,
            };
            if !self.internal {
                match self.session.receive(content, truncated, &mut replies) {
                    Some(SessionEvent::Activated) => {
                        self.pending_announcement = Some(revision);
                    }
                    Some(SessionEvent::Command(ApplicationAccessibilityCommand::Set(policy))) => {
                        self.live_policy = policy;
                    }
                    Some(SessionEvent::Command(ApplicationAccessibilityCommand::Speak(speech)))
                        if retain_speech && self.session.status() == SessionStatus::Enabled =>
                    {
                        self.queue_application_speech(epoch_generation, revision, speech);
                    }
                    Some(SessionEvent::Command(ApplicationAccessibilityCommand::End)) => {
                        self.clear(revision);
                        replies.clear();
                    }
                    _ => {}
                }
            }
            false
        });
        update.pty_replies.extend(replies);
    }

    pub(super) fn queue_application_speech(
        &mut self,
        epoch_generation: u64,
        revision: ViewRevision,
        speech: ApplicationAccessibilitySpeech,
    ) {
        self.pending_speech_bytes = self
            .pending_speech_bytes
            .saturating_add(speech.heap_bytes());
        self.pending_speech.push_back(PendingApplicationSpeech {
            epoch_generation,
            revision,
            speech,
        });
        while self.pending_speech.len() > APPLICATION_SPEECH_MAX_ENTRIES
            || self.pending_speech_bytes > APPLICATION_SPEECH_MAX_BYTES
        {
            let Some(discarded) = self.pending_speech.pop_front() else {
                break;
            };
            self.pending_speech_bytes = self
                .pending_speech_bytes
                .saturating_sub(discarded.speech.heap_bytes());
        }
    }

    pub(super) fn clear(&mut self, revision: ViewRevision) {
        self.pending_announcement = None;
        self.policy_floor = revision;
        self.presented_policy = ApplicationAccessibilityPolicy::default();
        self.live_policy = ApplicationAccessibilityPolicy::default();
        self.clear_speech();
    }

    fn clear_speech(&mut self) {
        self.pending_speech.clear();
        self.pending_speech_bytes = 0;
        self.semantic_indent_level = 0;
    }

    pub(super) fn semantic_indentation_changed(&mut self, level: u16) -> bool {
        let changed = level != self.semantic_indent_level;
        self.semantic_indent_level = level;
        changed
    }
}

#[derive(Clone)]
struct AccessibleDocumentCheckpoint {
    comparison_epoch: u64,
    snapshot: TerminalSnapshot,
}

/// The strongest comparison which can be made between the last accessible
/// document checkpoint and the document currently being presented.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AccessibleDocumentComparison {
    /// Retained history has continuous row identity, so the complete review
    /// document may be compared.
    CompleteDocument,
    /// Only fixed visible-grid coordinates remain comparable.
    VisibleGrid,
    /// There is no trustworthy mapping. Introduce the current visible grid.
    Reintroduce,
}

/// Tracks accessible document comparison epochs, primary/alternate screen
/// departure checkpoints, and deferred screen/context reintroduction flags.
pub(super) struct AccessibleDocumentState {
    screen_transition_pending: bool,
    comparison_epoch: u64,
    primary_checkpoint: Option<AccessibleDocumentCheckpoint>,
    alternate_checkpoint: Option<AccessibleDocumentCheckpoint>,
    document_screen: ScreenIdentity,
    context_active: bool,
    activation_unfinalized: bool,
    reintroduction_pending: bool,
}

impl AccessibleDocumentState {
    pub(super) fn new(document_screen: ScreenIdentity) -> Self {
        Self {
            screen_transition_pending: false,
            comparison_epoch: 1,
            primary_checkpoint: None,
            alternate_checkpoint: None,
            document_screen,
            context_active: false,
            activation_unfinalized: false,
            reintroduction_pending: false,
        }
    }

    pub(super) fn activation_unfinalized(&self) -> bool {
        self.activation_unfinalized
    }

    pub(super) fn clear_activation_unfinalized(&mut self) {
        self.activation_unfinalized = false;
    }

    fn select_restored_baseline(
        &mut self,
        screen: ScreenIdentity,
        current_geometry: TerminalGeometry,
        snapshot_with_history: impl FnOnce() -> TerminalSnapshot,
    ) -> TerminalSnapshot {
        let checkpoint = self.checkpoint(screen).cloned();
        let comparable = checkpoint.as_ref().is_some_and(|checkpoint| {
            checkpoint.comparison_epoch == self.comparison_epoch
                && checkpoint.snapshot.screen == screen
                && checkpoint.snapshot.geometry == current_geometry
        });
        if let Some(checkpoint) = checkpoint.filter(|_| comparable) {
            self.reintroduction_pending = false;
            checkpoint.snapshot
        } else {
            self.reintroduction_pending = true;
            snapshot_with_history()
        }
    }

    fn checkpoint(&self, screen: ScreenIdentity) -> Option<&AccessibleDocumentCheckpoint> {
        match screen {
            ScreenIdentity::Primary => self.primary_checkpoint.as_ref(),
            ScreenIdentity::Alternate => self.alternate_checkpoint.as_ref(),
        }
    }

    fn set_checkpoint(&mut self, screen: ScreenIdentity, checkpoint: AccessibleDocumentCheckpoint) {
        match screen {
            ScreenIdentity::Primary => {
                self.primary_checkpoint = Some(checkpoint);
            }
            ScreenIdentity::Alternate => {
                self.alternate_checkpoint = Some(checkpoint);
            }
        }
    }

    /// Whether retained history has a continuous row identity across the
    /// current accessibility boundary. A history-only gap prevents a complete
    /// document diff, but does not invalidate fixed visible-grid coordinates.
    fn document_is_continuous(previous: &TerminalSnapshot, current: &TerminalSnapshot) -> bool {
        let Some(previous_end) = previous
            .history_origin
            .checked_add(previous.scrollback_extent)
        else {
            return false;
        };
        let Some(current_end) = current
            .history_origin
            .checked_add(current.scrollback_extent)
        else {
            return false;
        };
        previous.history_origin <= current.history_origin
            && current.history_origin <= previous_end
            && current_end >= previous_end
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AccessibilityCellWriteBoundary {
    generation: u64,
    summary: CellWriteBoundary,
    revision: Option<ViewRevision>,
}

impl View {
    pub(crate) fn application_accessibility_policy(&self) -> ApplicationAccessibilityPolicy {
        self.application_accessibility
            .active_policy(self.presentation.tracking)
    }

    #[cfg(test)]
    pub(crate) fn query_application_accessibility_token(&mut self) -> String {
        let update = self.process_changes_with_batch(b"\x1b_Lector;A11y;1;query;1\x1b\\", true);
        std::str::from_utf8(&update.pty_replies)
            .unwrap()
            .split_once(";token=")
            .and_then(|(_, token)| token.strip_suffix("\x1b\\"))
            .expect("negotiation token")
            .to_owned()
    }

    pub(crate) fn toggle_application_accessibility(&mut self) -> SessionStatus {
        self.application_accessibility.toggle()
    }

    /// Buffered live output during tmux bootstrap is observed by a shadow
    /// parser. Keep the session that generated the replies the pane receives.
    pub(crate) fn move_application_accessibility_session_from(&mut self, shadow: &mut Self) {
        self.application_accessibility.move_session_from(
            &mut shadow.application_accessibility,
            self.presentation.live_revision,
        );
    }

    pub(crate) fn take_application_accessibility_announcement(&mut self) -> bool {
        let through_revision = if self.presentation.tracking {
            self.presentation.presented_revision
        } else {
            self.presentation.live_revision
        };
        self.application_accessibility
            .take_announcement(through_revision)
    }

    /// Internal views use the same bounded, revision-gated speech delivery as
    /// applications, but their explicit navigation is independent of auto-read.
    pub(crate) fn set_internal_accessibility_policy(&mut self, semantic: bool) {
        self.application_accessibility.set_internal_policy(semantic);
    }

    pub(crate) fn has_internal_accessibility(&self) -> bool {
        self.application_accessibility.is_internal()
    }

    pub(crate) fn queue_internal_speech(&mut self, speech: ApplicationAccessibilitySpeech) {
        self.application_accessibility.queue_internal_speech(
            self.presentation.live_accessibility_epoch.generation,
            self.presentation.live_revision,
            speech,
        );
    }

    /// Takes semantic speech whose owning view and presentation revision are
    /// currently active. Application messages are discarded when automatic
    /// reading is disabled; internal navigation remains explicit feedback.
    /// Unfocused messages are never replayed after focus returns.
    pub(crate) fn take_presented_application_speech(
        &mut self,
    ) -> Vec<ApplicationAccessibilitySpeech> {
        let (epoch_generation, through_revision) = self.presentation.speech_delivery_cursor();
        self.application_accessibility
            .take_presented_speech(epoch_generation, through_revision)
    }

    pub(crate) fn application_semantic_indentation_changed(&mut self, level: u16) -> bool {
        self.application_accessibility
            .semantic_indentation_changed(level)
    }

    /// Marks the document which existed before the compositor was created as
    /// already active. It must retain the ordinary startup diff baseline, not
    /// be introduced as though it were a newly pushed overlay.
    pub(crate) fn mark_accessible_document_context_active(&mut self) {
        self.accessible_document.document_screen = self.screen().screen;
        self.accessible_document.context_active = true;
        self.accessible_document.activation_unfinalized = false;
        self.accessible_document.reintroduction_pending = false;
    }

    /// Saves the exact document which was accessible when this context lost
    /// ownership. Output may continue changing the terminal model while it is
    /// hidden; that output is compared with this checkpoint on reactivation.
    pub(crate) fn deactivate_accessible_document_context(&mut self) -> bool {
        if !self.accessible_document.context_active {
            return false;
        }

        let current_screen = self.screen().screen;
        if self.accessible_document.document_screen != current_screen {
            let departure = AccessibleDocumentCheckpoint {
                comparison_epoch: self.accessible_document.comparison_epoch,
                snapshot: self.prev_screen.clone(),
            };
            self.accessible_document
                .set_checkpoint(self.accessible_document.document_screen, departure);
            self.accessible_document.document_screen = current_screen;
        }
        // Capture document ownership independently from speech finalization.
        // A compositor transition must not consume an outstanding
        // stabilization deadline merely because another context covered it.
        let snapshot = self.snapshot_with_history();
        let checkpoint = AccessibleDocumentCheckpoint {
            comparison_epoch: self.accessible_document.comparison_epoch,
            snapshot,
        };
        self.accessible_document
            .set_checkpoint(self.accessible_document.document_screen, checkpoint);
        self.accessible_document.context_active = false;
        self.accessible_document.activation_unfinalized = false;
        self.accessible_document.reintroduction_pending = false;
        true
    }

    /// Restores a context's departure checkpoint. A missing or invalidated
    /// checkpoint deliberately establishes the current document as a baseline
    /// and requests a visible introduction instead of guessing row identity.
    pub(crate) fn activate_accessible_document_context(&mut self) -> bool {
        if self.accessible_document.context_active {
            return false;
        }

        let screen = self.screen().screen;
        let current_geometry = self.screen().geometry;
        self.accessible_document.document_screen = screen;
        let use_committed = self.presentation.uses_committed_snapshot();
        let committed_snapshot = &self.presentation.committed_snapshot;
        let engine = &mut self.engine;
        let baseline =
            self.accessible_document
                .select_restored_baseline(screen, current_geometry, || {
                    if use_committed {
                        committed_snapshot.clone()
                    } else {
                        engine.snapshot_with_history()
                    }
                });
        self.install_accessible_document_baseline(baseline);
        self.discard_current_accessibility_evidence();
        self.accessible_document.context_active = true;
        // A presentation-tracked document may have been independently
        // finalized while it did not own accessibility. Its restored
        // departure baseline still needs one finalization after the catch-up
        // read even though no newer render receipt is outstanding.
        self.accessible_document.activation_unfinalized = true;
        true
    }

    pub(super) fn install_accessible_document_baseline(&mut self, snapshot: TerminalSnapshot) {
        self.prev_screen = snapshot;
        self.linear_record.invalidate();
        self.text_caches.invalidate_previous();
    }

    /// Selects the checkpoint belonging to a primary/alternate-screen context
    /// at the common document layer. The screen reader therefore need not know
    /// which terminal sequence caused the handoff.
    fn synchronize_accessible_document_screen(&mut self) {
        let current_screen = self.screen().screen;
        if self.accessible_document.document_screen == current_screen {
            return;
        }

        let departure = AccessibleDocumentCheckpoint {
            comparison_epoch: self.accessible_document.comparison_epoch,
            snapshot: self.prev_screen.clone(),
        };
        self.accessible_document
            .set_checkpoint(self.accessible_document.document_screen, departure);
        self.accessible_document.document_screen = current_screen;

        let current_geometry = self.screen().geometry;
        let use_committed = self.presentation.uses_committed_snapshot();
        let committed_snapshot = &self.presentation.committed_snapshot;
        let engine = &mut self.engine;
        let baseline = self.accessible_document.select_restored_baseline(
            current_screen,
            current_geometry,
            || {
                if use_committed {
                    committed_snapshot.clone()
                } else {
                    engine.snapshot_with_history()
                }
            },
        );
        self.install_accessible_document_baseline(baseline);
        // Output provenance cannot cross document ownership. Snapshot diffing
        // below remains exact even when the hidden document changed.
        self.discard_current_accessibility_evidence();
    }

    pub(super) fn invalidate_accessible_document_comparison(&mut self) {
        self.review_cursor.invalidate_all_navigation();
        self.accessible_document.comparison_epoch = self
            .accessible_document
            .comparison_epoch
            .wrapping_add(1)
            .max(1);
        self.accessible_document.reintroduction_pending = true;
    }

    /// Discards only evidence paired with the currently accessible snapshot.
    /// Parser revisions which have not reached the physical terminal remain
    /// journaled, so a context handoff cannot erase their stabilization wake.
    fn discard_current_accessibility_evidence(&mut self) {
        self.standalone_update = UpdateSummary::default();
        self.presentation.presented_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        self.linear_record.invalidate();
    }

    pub(crate) fn accessibility_screen_transition_pending(&self) -> bool {
        self.accessible_document.screen_transition_pending
    }

    pub(crate) fn defer_accessibility_screen_transition(&mut self) {
        self.accessible_document.screen_transition_pending = true;
    }

    pub(crate) fn complete_accessibility_screen_transition(&mut self) {
        self.accessible_document.screen_transition_pending = false;
    }

    /// Update metadata paired with [`Self::screen`]. This differs from
    /// [`Self::update_summary`] while the parser is ahead of the physical
    /// terminal: renderer/protocol consumers need the live summary, while
    /// accessibility must never consume hints from an unpresented frame.
    pub(crate) fn accessibility_update_summary(&self) -> &UpdateSummary {
        if self.presentation.tracking {
            &self.presentation.presented_update
        } else {
            &self.standalone_update
        }
    }

    pub(crate) fn accessibility_cell_write_boundary(&self) -> AccessibilityCellWriteBoundary {
        AccessibilityCellWriteBoundary {
            generation: self.accessibility_update_generation,
            summary: self.accessibility_update_summary().cell_write_boundary(),
            revision: self.input_intent_revision_boundary(),
        }
    }

    pub(crate) fn accessibility_wrote_cell_since(
        &self,
        boundary: AccessibilityCellWriteBoundary,
        row: u16,
        col: u16,
    ) -> bool {
        let summary_boundary = if boundary.generation == self.accessibility_update_generation {
            boundary.summary
        } else {
            CellWriteBoundary::default()
        };
        self.accessibility_update_summary().wrote_cell_at_since(
            summary_boundary,
            boundary.revision.map(|revision| revision.0),
            row,
            col,
        )
    }

    pub(super) fn advance_accessibility_update_generation(&mut self) {
        self.accessibility_update_generation =
            self.accessibility_update_generation.wrapping_add(1).max(1);
    }

    /// Resolves document identity before automatic reading. Context switches,
    /// resize, reset, and history continuity all reduce to one comparison
    /// contract; consumers only choose between complete-document comparison,
    /// visible-grid comparison, and visible introduction.
    pub(crate) fn prepare_accessible_document_comparison(
        &mut self,
    ) -> AccessibleDocumentComparison {
        self.synchronize_accessible_document_screen();
        let previous = &self.prev_screen;
        let current = self.presentation.screen(&self.engine);
        let reintroduce = self.accessible_document.reintroduction_pending
            || self.accessible_document.screen_transition_pending
            || previous.screen != current.screen
            || previous.geometry != current.geometry;
        if reintroduce {
            // `prepare_accessible_document_comparison` is the consumption
            // boundary: a context can already be physically finalized before
            // its deferred announcement runs, so ordinary revision
            // finalization cannot own this transition.
            self.accessible_document.reintroduction_pending = false;
            return AccessibleDocumentComparison::Reintroduce;
        }

        if AccessibleDocumentState::document_is_continuous(previous, current) {
            AccessibleDocumentComparison::CompleteDocument
        } else {
            AccessibleDocumentComparison::VisibleGrid
        }
    }

    pub(crate) fn accessibility_document_changed(&self) -> bool {
        let previous = &self.prev_screen;
        let current = self.screen();
        previous.history_origin != current.history_origin
            || previous.scrollback_extent != current.scrollback_extent
            || self.accessibility_update_summary().history_changed
    }
}
