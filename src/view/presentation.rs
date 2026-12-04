use super::{
    View,
    accessibility::ApplicationAccessibilityState,
    history::{
        HistoryState, apply_history_delta_chain, build_presented_history_delta,
        fit_snapshot_to_geometry, snapshot_at_scrollback, validate_history_delta_chain,
    },
    journal::{
        AccessibilityJournal, snapshot_diff_provenance, take_normalized_accessibility_evidence,
    },
    review_cursor::ReviewCursorState,
};
use crate::{
    application_accessibility::ApplicationAccessibilityPolicy,
    presentation::{
        AccessibilityEpoch, LocationProgram, PresentedHistoryBasis, PresentedHistoryDelta,
        PresentedViewFrame, SurfaceId, ViewId, ViewRevision,
    },
    terminal::{
        GhosttyEngine, HistoryPosition, LinearOutputEffect, TerminalSnapshot, UpdateSummary,
        Viewport,
    },
};
use std::sync::Arc;

pub(super) enum AccessibilityReadState {
    Live,
    /// Accessibility keeps reading the last committed model while the parser
    /// and renderer continue to mutate the live Ghostty engine behind it.
    ///
    /// Without presentation tracking this is used only for an open
    /// synchronized-output transaction. With tracking enabled it also spans
    /// the interval between parsing any output and flushing its exact render.
    Frozen {
        screen: Box<TerminalSnapshot>,
        review_scrollback: usize,
        review_mark: Option<HistoryPosition>,
        review_mark_changed: bool,
        history_changed: bool,
    },
}

impl AccessibilityReadState {
    pub(super) fn screen<'a>(&'a self, engine: &'a GhosttyEngine) -> &'a TerminalSnapshot {
        match self {
            AccessibilityReadState::Frozen { screen, .. } => screen,
            AccessibilityReadState::Live => engine.snapshot(),
        }
    }
}

/// Tracks presentation-receipt revisions, accessibility epochs, the bounded
/// evidence journal, the incremental history-delta chain, and the committed
/// accessibility snapshot/read state.
pub(super) struct PresentationReceiptTracker {
    pub(super) tracking: bool,
    pub(super) live_revision: ViewRevision,
    pub(super) presented_revision: ViewRevision,
    pub(super) finalized_presented_revision: ViewRevision,
    pub(super) live_accessibility_epoch: AccessibilityEpoch,
    accessibility_epoch_floor_generation: u64,
    pub(super) presented_accessibility_epoch: AccessibilityEpoch,
    presented_accessibility_evidence_revision: ViewRevision,
    presented_accessibility_evidence_exact: bool,
    presented_accessibility_requires_snapshot_diff: bool,
    pub(super) journal: AccessibilityJournal,
    live_revision_synchronized_output_closed: bool,
    presented_revision_synchronized_output_closed: bool,
    live_revision_cursor_restored: bool,
    pub(super) presented_revision_cursor_restored: bool,
    live_history_revision: u64,
    pub(super) presented_history_revision: u64,
    presented_history_basis: PresentedHistoryBasis,
    shared_live_history: Option<Arc<PresentedHistoryDelta>>,
    unpresented_synchronized_output: bool,
    pub(super) committed_snapshot: TerminalSnapshot,
    pub(super) read_state: AccessibilityReadState,
    presented_location_program: LocationProgram,
    /// Parser metadata which is safe to use with the currently presented
    /// accessibility snapshot. Snapshot-diff fallbacks retain only fixed-size
    /// structural provenance; transient printed text remains excluded.
    pub(super) presented_update: UpdateSummary,
}

impl PresentationReceiptTracker {
    pub(super) fn new(committed_snapshot: TerminalSnapshot) -> Self {
        let presented_history_basis = PresentedHistoryBasis::from_snapshot(&committed_snapshot);
        let initial_epoch = AccessibilityEpoch {
            generation: 1,
            start_revision: ViewRevision(0),
        };
        Self {
            tracking: false,
            live_revision: ViewRevision(0),
            presented_revision: ViewRevision(0),
            finalized_presented_revision: ViewRevision(0),
            live_accessibility_epoch: initial_epoch,
            accessibility_epoch_floor_generation: 1,
            presented_accessibility_epoch: initial_epoch,
            presented_accessibility_evidence_revision: ViewRevision(0),
            presented_accessibility_evidence_exact: true,
            presented_accessibility_requires_snapshot_diff: false,
            journal: AccessibilityJournal::default(),
            live_revision_synchronized_output_closed: false,
            presented_revision_synchronized_output_closed: false,
            live_revision_cursor_restored: false,
            presented_revision_cursor_restored: false,
            live_history_revision: 0,
            presented_history_revision: 0,
            presented_history_basis,
            shared_live_history: None,
            unpresented_synchronized_output: false,
            committed_snapshot,
            read_state: AccessibilityReadState::Live,
            presented_location_program: LocationProgram::default(),
            presented_update: UpdateSummary::default(),
        }
    }

    pub(super) fn is_frozen(&self) -> bool {
        matches!(self.read_state, AccessibilityReadState::Frozen { .. })
    }

    pub(super) fn uses_committed_snapshot(&self) -> bool {
        self.tracking || self.is_frozen()
    }

    pub(super) fn screen<'a>(&'a self, engine: &'a GhosttyEngine) -> &'a TerminalSnapshot {
        self.read_state.screen(engine)
    }

    pub(super) fn next_application_revision(&self) -> ViewRevision {
        if self.tracking {
            ViewRevision(self.live_revision.0.saturating_add(1))
        } else {
            self.live_revision
        }
    }

    pub(super) fn linear_record_cache_key(
        &self,
    ) -> Option<(AccessibilityEpoch, ViewRevision, ViewRevision)> {
        self.tracking.then_some((
            self.presented_accessibility_epoch,
            self.presented_revision,
            self.finalized_presented_revision,
        ))
    }

    pub(super) fn has_unfinalized_presentation(&self) -> bool {
        self.tracking && self.finalized_presented_revision != self.presented_revision
    }

    pub(super) fn capture_navigation_is_current(&self) -> bool {
        if self.tracking {
            self.live_revision == self.presented_revision
        } else {
            !self.is_frozen()
        }
    }

    pub(super) fn speech_delivery_cursor(&self) -> (u64, ViewRevision) {
        if self.tracking {
            (
                self.presented_accessibility_epoch.generation,
                self.presented_revision,
            )
        } else {
            (self.live_accessibility_epoch.generation, self.live_revision)
        }
    }

    pub(super) fn scrollback_len(&self, retained_history_len: usize) -> usize {
        if self.is_frozen() {
            self.committed_snapshot.scrollback_extent
        } else {
            retained_history_len
        }
    }

    pub(super) fn advance_live_revision(&mut self) {
        self.live_revision = ViewRevision(
            self.live_revision
                .0
                .checked_add(1)
                .expect("view presentation revision exhausted"),
        );
    }

    pub(super) fn advance_live_history_revision(&mut self) {
        self.live_history_revision = self
            .live_history_revision
            .checked_add(1)
            .expect("view history presentation revision exhausted");
    }

    pub(super) fn invalidate_live_history_after_resize(&mut self) {
        self.advance_live_revision();
        self.advance_live_history_revision();
        self.shared_live_history = None;
    }

    pub(super) fn begin_accessibility_epoch(&mut self) {
        self.live_accessibility_epoch = AccessibilityEpoch {
            generation: self
                .live_accessibility_epoch
                .generation
                .checked_add(1)
                .expect("view accessibility epoch exhausted"),
            start_revision: self.live_revision,
        };
    }

    pub(super) fn reset_journal_for_handoff(&mut self) {
        self.journal
            .reset_for_handoff(self.live_revision, self.finalized_presented_revision);
        self.begin_accessibility_epoch();
        self.accessibility_epoch_floor_generation = self.live_accessibility_epoch.generation;
        self.presented_accessibility_epoch = self.live_accessibility_epoch;
        self.presented_accessibility_evidence_revision = self.presented_revision;
        self.presented_accessibility_evidence_exact = true;
        self.presented_accessibility_requires_snapshot_diff = false;
    }

    fn append_accessibility_evidence(
        &mut self,
        update: UpdateSummary,
        requires_snapshot_diff: bool,
    ) {
        self.journal.insert(
            self.live_accessibility_epoch,
            self.live_revision,
            update,
            requires_snapshot_diff,
        );
    }

    pub(super) fn record_live_batch(
        &mut self,
        synchronized_output_closed: bool,
        cursor_visibility_restored: bool,
        synchronized_transaction_activity: bool,
        accessibility_evidence: Option<UpdateSummary>,
    ) {
        self.live_revision_synchronized_output_closed = synchronized_output_closed;
        self.live_revision_cursor_restored = cursor_visibility_restored;
        self.advance_live_revision();
        self.unpresented_synchronized_output |= synchronized_transaction_activity;
        if let Some(evidence) = accessibility_evidence {
            self.append_accessibility_evidence(evidence, synchronized_transaction_activity);
        } else {
            // A non-accessible shadow update deliberately has no retained
            // parser facts. Mark the hole so a later receipt can use the
            // exact snapshot but cannot mistake surrounding facts for a
            // complete summary.
            self.journal.note_gap(self.live_revision);
        }
    }

    /// Consumes journal evidence up to `revision` for `epoch`, returning whether
    /// `presented_update` was reset or downgraded and the caller should advance
    /// its update generation.
    fn publish_accessibility_evidence(
        &mut self,
        epoch: AccessibilityEpoch,
        revision: ViewRevision,
    ) -> bool {
        let mut reset_generation = false;
        if epoch.generation < self.accessibility_epoch_floor_generation {
            // An ownership handoff invalidated this parser context after its
            // frame was captured. The physical snapshot may still flush, but
            // its old facts must never move the accessibility epoch backwards.
            self.presented_update = UpdateSummary::default();
            return true;
        }
        if self.presented_accessibility_epoch != epoch {
            self.presented_accessibility_epoch = epoch;
            self.presented_accessibility_evidence_revision = epoch.start_revision;
            self.presented_accessibility_evidence_exact = true;
            self.presented_accessibility_requires_snapshot_diff = false;
            self.presented_update = UpdateSummary::default();
            reset_generation = true;
        }

        let required_after = self
            .presented_accessibility_evidence_revision
            .max(epoch.start_revision);
        if revision < required_after {
            // A committed compositor transition may deliberately carry an
            // older snapshot after an ownership reset. It has no parser facts
            // in the new context and must not revive the previous summary.
            self.presented_update = UpdateSummary::default();
            self.presented_accessibility_evidence_revision = revision;
            return true;
        }
        self.presented_accessibility_evidence_exact &=
            !self.journal.has_gap(required_after, revision);
        if !self.presented_accessibility_evidence_exact {
            self.presented_update = snapshot_diff_provenance(&self.presented_update);
            reset_generation = true;
        }

        while let Some(entry) = self
            .journal
            .pop_matching_through(epoch, required_after, revision)
        {
            self.presented_accessibility_requires_snapshot_diff |= entry.requires_snapshot_diff;
            if self.presented_accessibility_evidence_exact
                && !self.presented_accessibility_requires_snapshot_diff
            {
                self.presented_update.merge(entry.update);
            } else {
                if entry.requires_snapshot_diff {
                    self.presented_update = snapshot_diff_provenance(&self.presented_update);
                    reset_generation = true;
                }
                self.presented_update
                    .merge(snapshot_diff_provenance(&entry.update));
            }
        }
        self.presented_accessibility_evidence_revision = revision;
        reset_generation
    }

    pub(super) fn finalize(&mut self) {
        self.presented_update = UpdateSummary::default();
        if self.tracking {
            self.finalized_presented_revision = self.presented_revision;
            self.presented_revision_synchronized_output_closed = false;
            self.presented_revision_cursor_restored = false;
            self.presented_accessibility_evidence_revision = self.presented_revision;
            self.presented_accessibility_evidence_exact = true;
            self.presented_accessibility_requires_snapshot_diff = false;
            self.journal.discard_through(self.presented_revision);
        }
    }

    pub(super) fn enable(
        &mut self,
        live_snapshot: Option<TerminalSnapshot>,
        location_program: LocationProgram,
        application_accessibility: &mut ApplicationAccessibilityState,
    ) {
        self.tracking = true;
        self.reset_journal_for_handoff();
        application_accessibility.carry_pending_for_presentation_handoff(
            self.live_accessibility_epoch.generation,
            self.presented_revision,
        );
        if let Some(snapshot) = live_snapshot {
            self.committed_snapshot = snapshot;
        } else {
            // A synchronized transaction was already open. Its working model
            // is one revision ahead of the accessibility snapshot which was
            // visible when tracking took ownership.
            self.advance_live_revision();
            self.live_history_revision = 1;
            self.shared_live_history = None;
            self.unpresented_synchronized_output = true;
            self.append_accessibility_evidence(UpdateSummary::default(), true);
        }
        self.presented_history_basis =
            PresentedHistoryBasis::from_snapshot(&self.committed_snapshot);
        self.presented_revision = ViewRevision(0);
        self.presented_location_program = location_program;
    }

    pub(super) fn can_apply_frame(&self, view_id: ViewId, frame: &PresentedViewFrame) -> bool {
        if !self.tracking
            || frame.view_id != view_id
            || frame.revision > self.live_revision
            || frame.revision < self.presented_revision
        {
            return false;
        }
        frame.history_revision >= self.presented_history_revision
            && (frame.history_revision == self.presented_history_revision
                || frame
                    .history
                    .as_ref()
                    .is_some_and(|history| history.revision == frame.history_revision))
    }

    /// Validates and installs a physically flushed presentation receipt.
    /// Returns `None` if validation fails, or `Some(reset_generation)` when
    /// installed so the caller can advance its update generation if needed.
    pub(super) fn install_presented_frame(
        &mut self,
        frame: PresentedViewFrame,
        engine: &mut GhosttyEngine,
        review_cursor: &mut ReviewCursorState,
        application_accessibility: &mut ApplicationAccessibilityState,
    ) -> Option<bool> {
        let caught_up = frame.revision == self.live_revision;
        let accessibility_epoch = frame.accessibility_epoch;
        let frame_revision = frame.revision;
        let mut snapshot = frame.snapshot;
        if snapshot.screen != frame.history_basis.screen
            || snapshot.history_origin != frame.history_basis.origin
            || snapshot.scrollback_extent != frame.history_basis.extent
            // A committed compositor transition may fit the old viewport to
            // live geometry without reflowing its committed history. Every
            // advancing application frame must use one geometry for both.
            || (frame.revision != self.presented_revision
                && snapshot.geometry != frame.history_basis.geometry)
        {
            return None;
        }
        if frame.history_revision == self.presented_history_revision {
            if frame.history_basis != self.presented_history_basis {
                return None;
            }
            snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
        } else {
            let history = frame
                .history
                .expect("a validated newer history revision carries its rows");
            let presented = HistoryState::from_snapshot_with_revision(
                &self.committed_snapshot,
                self.presented_history_revision,
            );
            let target = validate_history_delta_chain(&history, presented)?;
            if target.revision != frame.history_revision || target.basis != frame.history_basis {
                return None;
            }
            snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
            let applied = apply_history_delta_chain(&mut snapshot.scrollback, &history, presented);
            debug_assert_eq!(applied, target);
            self.presented_history_revision = frame.history_revision;
            self.presented_history_basis = target.basis;
        }
        self.presented_revision = frame.revision;
        self.presented_location_program = frame.location_program.clone();
        let accessibility_epoch_is_current =
            accessibility_epoch.generation >= self.accessibility_epoch_floor_generation;
        self.presented_revision_synchronized_output_closed =
            accessibility_epoch_is_current && frame.synchronized_output_closed;
        self.presented_revision_cursor_restored =
            accessibility_epoch_is_current && frame.cursor_visibility_restored;
        application_accessibility.apply_presented_policy(
            accessibility_epoch_is_current,
            frame_revision,
            ApplicationAccessibilityPolicy {
                suppress_auto_read: frame.application_auto_read_suppressed,
                suppress_cursor_tracking: frame.application_cursor_tracking_suppressed,
            },
        );
        self.install_presented_snapshot(snapshot, caught_up, engine, review_cursor);
        let reset_generation =
            self.publish_accessibility_evidence(accessibility_epoch, frame_revision);
        if self.unpresented_synchronized_output {
            // Exact journal entries from an atomic transaction already require
            // snapshot diffing. Keep the parser-ahead marker set until the
            // receipt catches up so no later partial generation is mistaken for
            // an ordinary print stream.
            if caught_up {
                self.unpresented_synchronized_output = false;
            }
        }
        if self
            .shared_live_history
            .as_ref()
            .is_some_and(|history| history.revision <= self.presented_history_revision)
        {
            self.shared_live_history = None;
        }
        Some(reset_generation)
    }

    pub(super) fn freeze_current_accessibility(
        &mut self,
        engine: &GhosttyEngine,
        review_cursor: &ReviewCursorState,
    ) {
        if self.is_frozen() {
            return;
        }

        let screen = engine.snapshot().clone();
        let review_scrollback = review_cursor.scrollback();
        let review_mark = review_cursor.mark_position(&self.read_state, engine);
        // `committed_snapshot` was installed by the last render receipt (or
        // when tracking was enabled) and already owns the same full history.
        // Re-cloning up to the scrollback limit on every PTY batch would make
        // presentation tracking needlessly proportional to history size.
        self.read_state = AccessibilityReadState::Frozen {
            screen: Box::new(screen),
            review_scrollback,
            review_mark,
            review_mark_changed: false,
            history_changed: false,
        };
    }

    fn install_presented_snapshot(
        &mut self,
        snapshot: TerminalSnapshot,
        caught_up: bool,
        engine: &mut GhosttyEngine,
        review_cursor: &mut ReviewCursorState,
    ) {
        let old_presented_cursor = self.committed_snapshot.cursor_position();
        let old_presented_screen = self.committed_snapshot.screen;
        let state = std::mem::replace(&mut self.read_state, AccessibilityReadState::Live);
        let (review_scrollback, review_mark, review_mark_changed, history_changed) = match state {
            AccessibilityReadState::Frozen {
                review_scrollback,
                review_mark,
                review_mark_changed,
                history_changed,
                ..
            } => (
                review_scrollback,
                review_mark,
                review_mark_changed,
                history_changed,
            ),
            AccessibilityReadState::Live => (
                review_cursor.scrollback(),
                review_cursor.mark_position(&AccessibilityReadState::Live, engine),
                false,
                false,
            ),
        };
        let (review_scrollback, review_cursor_position) =
            ReviewCursorState::translate_review_selection(
                review_scrollback,
                review_cursor.position(),
                &self.committed_snapshot,
                &snapshot,
            );
        let review_mark = review_mark.and_then(|position| {
            ReviewCursorState::translate_history_position(
                position,
                &self.committed_snapshot,
                &snapshot,
            )
        });
        let history_changed = history_changed
            || snapshot.scrollback_extent != self.committed_snapshot.scrollback_extent
            || snapshot.history_origin != self.committed_snapshot.history_origin;
        self.committed_snapshot = snapshot;
        review_cursor.set_position(review_cursor_position);

        if review_mark_changed {
            review_cursor.clear_live_mark();
        }
        let cursor_or_screen_changed = self.committed_snapshot.cursor_position()
            != old_presented_cursor
            || self.committed_snapshot.screen != old_presented_screen;
        if caught_up {
            review_cursor.set_scrollback(review_scrollback.min(engine.scrollback_extent()));
            engine.select_viewport(Viewport::Scrollback(review_cursor.scrollback()));
            self.read_state = AccessibilityReadState::Live;
            review_cursor.set_follow_pending(
                cursor_or_screen_changed || review_cursor.screen_transition_pending(),
            );
        } else {
            let screen = snapshot_at_scrollback(&self.committed_snapshot, review_scrollback);
            self.read_state = AccessibilityReadState::Frozen {
                screen: Box::new(screen),
                review_scrollback,
                review_mark: if review_mark_changed {
                    None
                } else {
                    review_mark
                },
                review_mark_changed,
                history_changed,
            };
            // This cursor belongs to the frame which is now physically
            // visible even though the parser has moved on. Follow consecutive
            // presented frames, never cursor hints from the newer live model.
            review_cursor.set_follow_pending(cursor_or_screen_changed);
        }

        let size = self.read_state.screen(engine).size();
        review_cursor.clamp_and_clear_displaced_mark(size, &mut self.read_state);
    }

    pub(super) fn mark_frozen_history_changed(&mut self, changed: bool) {
        if let AccessibilityReadState::Frozen {
            history_changed, ..
        } = &mut self.read_state
        {
            *history_changed |= changed;
        }
    }

    pub(super) fn hydrate_open_snapshot(
        &mut self,
        mut snapshot: TerminalSnapshot,
    ) -> TerminalSnapshot {
        if snapshot.scrollback.len() == snapshot.scrollback_extent {
            return snapshot;
        }

        debug_assert_eq!(
            self.committed_snapshot.scrollback.len(),
            snapshot.scrollback_extent,
            "the adapter must include history when it changes before a synchronized-output opener"
        );
        debug_assert_eq!(
            self.committed_snapshot.history_origin, snapshot.history_origin,
            "the adapter must include history when its lineage advances before a synchronized-output opener"
        );
        let expected_extent = snapshot.scrollback_extent;
        if self.committed_snapshot.scrollback.len() == snapshot.scrollback_extent
            && self.committed_snapshot.history_origin == snapshot.history_origin
            && self.committed_snapshot.screen == snapshot.screen
        {
            snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
        }
        // Preserve safe addressing if a future backend violates the
        // debug-checked boundary contract.
        snapshot.scrollback_extent = snapshot.scrollback.len();
        if snapshot.scrollback_extent != expected_extent {
            snapshot.history_origin = snapshot
                .history_origin
                .saturating_add(expected_extent.saturating_sub(snapshot.scrollback_extent));
        }
        snapshot
    }

    pub(super) fn update_committed_snapshot(
        &mut self,
        mut live_snapshot: TerminalSnapshot,
        history_changed: bool,
    ) {
        if !history_changed
            && self.committed_snapshot.scrollback.len() == live_snapshot.scrollback_extent
            && self.committed_snapshot.history_origin == live_snapshot.history_origin
            && self.committed_snapshot.screen == live_snapshot.screen
        {
            live_snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
        }
        // When history changed, retain only the cheap visible state here. The
        // adapter remembers that history is dirty across PTY batches and
        // supplies one coherent full-history copy at the next real opener.
        self.committed_snapshot = live_snapshot;
    }

    pub(super) fn prepare_live_screen_borrow(&mut self) -> bool {
        let restore_frozen_review = matches!(
            self.read_state,
            AccessibilityReadState::Frozen {
                review_scrollback,
                ..
            } if review_scrollback != 0
        );
        if restore_frozen_review {
            let presented_live = snapshot_at_scrollback(&self.committed_snapshot, 0);
            if let AccessibilityReadState::Frozen { screen, .. } = &mut self.read_state {
                **screen = presented_live;
            }
        }
        restore_frozen_review
    }

    pub(super) fn refresh_frozen_screen(&mut self) {
        let scrollback = match self.read_state {
            AccessibilityReadState::Frozen {
                review_scrollback, ..
            } => review_scrollback,
            AccessibilityReadState::Live => return,
        };
        let refreshed = snapshot_at_scrollback(&self.committed_snapshot, scrollback);
        if let AccessibilityReadState::Frozen { screen, .. } = &mut self.read_state {
            **screen = refreshed;
        }
    }

    pub(super) fn set_frozen_scrollback(&mut self, scrollback: usize) -> bool {
        if let AccessibilityReadState::Frozen {
            review_scrollback, ..
        } = &mut self.read_state
        {
            *review_scrollback = scrollback.min(self.committed_snapshot.scrollback_extent);
            self.refresh_frozen_screen();
            true
        } else {
            false
        }
    }

    pub(super) fn follow_frozen_cursor(&mut self, review_cursor: &mut ReviewCursorState) -> bool {
        if let AccessibilityReadState::Frozen {
            review_scrollback, ..
        } = &mut self.read_state
        {
            *review_scrollback = 0;
            review_cursor.set_position(self.committed_snapshot.cursor_position());
            self.refresh_frozen_screen();
            true
        } else {
            false
        }
    }

    pub(super) fn partition_tracked_batch(
        update: &mut UpdateSummary,
        capture_batch: bool,
        retain_for_accessibility: bool,
    ) -> Option<UpdateSummary> {
        if capture_batch {
            if retain_for_accessibility {
                Some(take_normalized_accessibility_evidence(update, true))
            } else {
                update.printed_runs.clear();
                update.cell_writes.clear();
                update.linear_output_effect = LinearOutputEffect::Preserve;
                None
            }
        } else {
            Some(take_normalized_accessibility_evidence(update, false))
        }
    }
}

impl View {
    /// Makes accessibility publication follow successful physical-terminal
    /// flushes instead of parser progress.
    ///
    /// The application enables this once for views which participate in its
    /// render scheduler. Standalone views intentionally retain their immediate
    /// parser-to-accessibility behavior.
    pub(crate) fn enable_presentation_tracking(&mut self) {
        if self.presentation.tracking {
            return;
        }

        // Any metadata accumulated before the scheduler took ownership is
        // represented by the committed snapshot established below. It must not
        // survive as an unbounded parallel log.
        self.standalone_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        self.linear_record.invalidate();
        let live_snapshot =
            (!self.presentation.is_frozen()).then(|| self.live_snapshot_with_history());
        self.presentation.enable(
            live_snapshot,
            self.program_status.location_program(),
            &mut self.application_accessibility,
        );
    }

    pub(crate) fn view_id(&self) -> ViewId {
        self.view_id
    }

    /// Generation of the live terminal application context. Primary/alternate
    /// screen handoffs and terminal resets advance this even when the view and
    /// input route stay the same.
    pub(crate) fn application_context_epoch(&self) -> u64 {
        self.application_context_epoch
    }

    /// Revision which already existed when a screen-relative input intent was
    /// dispatched. A later physical receipt must advance past this boundary
    /// before it can confirm that intent; otherwise an older queued frame
    /// could be mistaken for the application's response.
    pub(crate) fn input_intent_revision_boundary(&self) -> Option<ViewRevision> {
        self.presentation
            .tracking
            .then_some(self.presentation.live_revision)
    }

    /// Revision currently visible on the physical terminal. Standalone Views
    /// do not use presentation receipts and deliberately have no revision
    /// gate.
    pub(crate) fn accessibility_revision(&self) -> Option<ViewRevision> {
        self.presentation
            .tracking
            .then_some(self.presentation.presented_revision)
    }

    /// Captures the exact authoritative model associated with the render
    /// currently being enqueued. The scheduler carries this frame alongside
    /// the render bytes, so replacement and backpressure cannot accidentally
    /// publish a newer model when an older transaction completes.
    pub(crate) fn capture_live_presentation_frame(
        &mut self,
        surface_id: SurfaceId,
    ) -> PresentedViewFrame {
        debug_assert!(self.presentation.tracking);
        let snapshot = self.with_live_screen(|view| view.live_screen().clone());
        let history_basis = PresentedHistoryBasis::from_snapshot(&snapshot);
        let history = build_presented_history_delta(
            &self.engine,
            &self.presentation.committed_snapshot.scrollback,
            self.presentation.live_history_revision,
            self.presentation.presented_history_revision,
            self.presentation.presented_history_basis,
            &mut self.presentation.shared_live_history,
        );
        let live_policy = self.application_accessibility.live_policy();
        PresentedViewFrame {
            view_id: self.view_id,
            revision: self.presentation.live_revision,
            surface_id,
            snapshot,
            location_program: self.program_status.location_program(),
            history_revision: self.presentation.live_history_revision,
            history_basis,
            history,
            accessibility_epoch: self.presentation.live_accessibility_epoch,
            application_auto_read_suppressed: live_policy.suppress_auto_read,
            application_cursor_tracking_suppressed: live_policy.suppress_cursor_tracking,
            synchronized_output_closed: self.presentation.live_revision_synchronized_output_closed,
            cursor_visibility_restored: self.presentation.live_revision_cursor_restored,
        }
    }

    /// Captures the committed viewport used by a compositor transition while
    /// the mutable application model is held. This keeps accessibility
    /// geometry and cropping aligned with the pixels in that transition
    /// without publishing the application's newer working revision.
    pub(crate) fn capture_committed_presentation_frame(
        &mut self,
        surface_id: SurfaceId,
    ) -> PresentedViewFrame {
        debug_assert!(self.presentation.tracking);
        let snapshot = self.committed_presentation_snapshot();
        let presented_policy = self.application_accessibility.presented_policy();
        PresentedViewFrame {
            view_id: self.view_id,
            revision: self.presentation.presented_revision,
            surface_id,
            snapshot,
            location_program: self.presentation.presented_location_program.clone(),
            history_revision: self.presentation.presented_history_revision,
            history_basis: self.presentation.presented_history_basis,
            history: None,
            accessibility_epoch: self.presentation.presented_accessibility_epoch,
            application_auto_read_suppressed: presented_policy.suppress_auto_read,
            application_cursor_tracking_suppressed: presented_policy.suppress_cursor_tracking,
            synchronized_output_closed: false,
            cursor_visibility_restored: false,
        }
    }

    /// Publishes a model only after the render carrying it has completely
    /// flushed. Returns `false` for a frame routed to the wrong view, a frame
    /// from the future, or an obsolete duplicate.
    #[cfg(test)]
    pub(crate) fn apply_presented_frame(&mut self, frame: PresentedViewFrame) -> bool {
        if !self.presentation.can_apply_frame(self.view_id, &frame) {
            return false;
        }
        self.install_presented_frame(frame)
    }

    /// Applies a borrowed receipt only when it belongs to this view and can
    /// advance its presented state. Routing code uses this boundary so rejected
    /// candidates never clone a full terminal snapshot.
    pub(crate) fn apply_presented_frame_ref(&mut self, frame: &PresentedViewFrame) -> bool {
        if !self.presentation.can_apply_frame(self.view_id, frame) {
            return false;
        }
        self.install_presented_frame(frame.clone())
    }

    pub(super) fn install_presented_frame(&mut self, frame: PresentedViewFrame) -> bool {
        let Some(reset_generation) = self.presentation.install_presented_frame(
            frame,
            &mut self.engine,
            &mut self.review_cursor,
            &mut self.application_accessibility,
        ) else {
            return false;
        };
        self.linear_record.invalidate();
        if reset_generation {
            self.advance_accessibility_update_generation();
        }
        self.invalidate_visible_cache();
        self.refresh_fallback_semantic_input();
        true
    }

    /// Whether the application currently has DEC private mode 2026 open.
    /// This is parser state, deliberately independent from accessibility's
    /// wait for a render receipt.
    pub(crate) fn application_transaction_open(&self) -> bool {
        self.application_transaction_open
    }

    /// Whether parsed state exists which has not yet been physically flushed
    /// and therefore must not be exposed through accessibility.
    pub(crate) fn accessibility_awaiting_presentation(&self) -> bool {
        self.presentation.tracking
            && self.presentation.presented_revision != self.presentation.live_revision
    }

    /// Whether the physical terminal has completed a newer frame which has
    /// not yet crossed the speech-diff finalization boundary.
    pub(crate) fn accessibility_has_unfinalized_presentation(&self) -> bool {
        self.presentation.has_unfinalized_presentation()
    }

    /// Whether the exact unfinalized frame which reached the physical terminal
    /// ended at an application-declared atomic commit boundary.
    pub(crate) fn accessibility_presentation_synchronized_output_closed(&self) -> bool {
        self.accessibility_has_unfinalized_presentation()
            && self
                .presentation
                .presented_revision_synchronized_output_closed
    }

    /// Returns the live viewport from the last committed application frame.
    ///
    /// This is distinct from [`Self::screen`]: a user may navigate the frozen
    /// accessibility snapshot into scrollback while a compositor transition
    /// still needs the committed live viewport which was visible before the
    /// application opened its synchronized-output transaction.
    pub(crate) fn committed_presentation_snapshot(&mut self) -> TerminalSnapshot {
        if self.presentation.is_frozen() {
            let mut snapshot = snapshot_at_scrollback(&self.presentation.committed_snapshot, 0);
            fit_snapshot_to_geometry(&mut snapshot, self.live_screen().geometry);
            snapshot
        } else {
            self.with_live_screen(|view| view.live_screen().clone())
        }
    }

    pub(crate) fn holds_synchronized_output(&self) -> bool {
        self.application_transaction_open()
    }

    pub(crate) fn location_program(&self, live: bool) -> LocationProgram {
        if live || !self.presentation.tracking {
            self.program_status.location_program()
        } else {
            self.presentation.presented_location_program.clone()
        }
    }
}
