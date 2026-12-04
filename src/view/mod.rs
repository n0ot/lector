mod accessibility;
mod history;
mod journal;
mod presentation;
mod review_cursor;
mod semantic;
#[cfg(test)]
mod tests;
mod text_cache;

pub(crate) use accessibility::{AccessibilityCellWriteBoundary, AccessibleDocumentComparison};

use accessibility::{AccessibleDocumentState, ApplicationAccessibilityState};
use history::snapshot_at_scrollback;
use presentation::{AccessibilityReadState, PresentationReceiptTracker};
use review_cursor::ReviewCursorState;
use semantic::{FallbackSemanticInputState, LinearRecordValidator};
use std::sync::atomic::{AtomicU64, Ordering};
use text_cache::TextCaches;

use super::{
    ext::ScreenExt,
    presentation::{PaneMediaStore, PresentationError, ViewId},
    program_status::{ProgramStatus, ProgramStatusTracker},
    terminal::{
        GhosttyEngine, HistoryPosition, LinearOutputEffect, TerminalEvent, TerminalGeometry,
        TerminalSnapshot, UpdateSummary, Viewport,
    },
    terminal_protocol::VirtualTerminalColors,
};

/// A bounded history avoids unbounded memory growth while retaining enough
/// output for extended review and semantic-prompt navigation.
pub const SCROLLBACK_LINES: usize = 10_000;

static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(1);

struct ParserBatchPreState {
    old_review_scrollback: usize,
    needs_live_snapshot_copy: bool,
    old_history_origin: usize,
    old_live_start: usize,
    old_screen_index: usize,
    old_scrollback_extent: usize,
    old_live_snapshot: Option<TerminalSnapshot>,
    was_synchronized: bool,
    accessible_scrollback_before: usize,
    review_mark_before: Option<HistoryPosition>,
    old_cursor_row: usize,
}

struct PostParseBatchState {
    synchronized_output_open_snapshot: Option<TerminalSnapshot>,
    synchronized: bool,
    synchronized_output_closed: bool,
    cursor_visibility_restored: bool,
    synchronized_transaction_activity: bool,
    live_snapshot: Option<TerminalSnapshot>,
    batch_history_changed: bool,
}

pub struct View {
    view_id: ViewId,
    program_status: ProgramStatusTracker,
    presentation: PresentationReceiptTracker,
    application_accessibility: ApplicationAccessibilityState,
    accessible_document: AccessibleDocumentState,
    linear_record: LinearRecordValidator,
    application_context_epoch: u64,
    application_transaction_open: bool,
    engine: GhosttyEngine,
    media: PaneMediaStore,
    /// Cumulative parser metadata for standalone Views, where parsing is also
    /// the accessibility publication boundary. Presentation-tracked Views use
    /// the bounded revision journal and `presented_update` exclusively; keeping
    /// a second cumulative copy here would grow without bound under physical
    /// terminal backpressure.
    standalone_update: UpdateSummary,
    accessibility_update_generation: u64,
    prev_screen: TerminalSnapshot,
    prev_screen_time: u128,
    review_cursor: ReviewCursorState,
    retained_history_len: usize,
    application_cursor_indent_level: u16,
    fallback_semantic_input: FallbackSemanticInputState,
    text_caches: TextCaches,
}

impl View {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self::new_with_scrollback(rows, cols, SCROLLBACK_LINES)
    }

    fn new_with_scrollback(rows: u16, cols: u16, scrollback_lines: usize) -> Self {
        let mut engine =
            GhosttyEngine::new_with_scrollback(rows.max(1), cols.max(1), scrollback_lines)
                .unwrap_or_else(|error| {
                    panic!("could not create Ghostty terminal engine: {error}")
                });
        let committed_snapshot = engine.snapshot_with_history();
        let cursor_position = committed_snapshot.cursor_position();
        let committed_screen = committed_snapshot.screen;
        let prev_screen = committed_snapshot.clone();
        View {
            program_status: Default::default(),
            view_id: ViewId(NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed)),
            presentation: PresentationReceiptTracker::new(committed_snapshot),
            application_accessibility: ApplicationAccessibilityState::default(),
            accessible_document: AccessibleDocumentState::new(committed_screen),
            linear_record: LinearRecordValidator::default(),
            application_context_epoch: 1,
            application_transaction_open: false,
            engine,
            media: PaneMediaStore::new(Default::default()),
            standalone_update: UpdateSummary::default(),
            accessibility_update_generation: 1,
            prev_screen,
            prev_screen_time: 0,
            review_cursor: ReviewCursorState::new(cursor_position, committed_screen),
            retained_history_len: 0,
            application_cursor_indent_level: 0,
            fallback_semantic_input: FallbackSemanticInputState::default(),
            text_caches: TextCaches::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_scrollback_for_test(
        rows: u16,
        cols: u16,
        scrollback_lines: usize,
    ) -> Self {
        Self::new_with_scrollback(rows, cols, scrollback_lines)
    }

    /// Processes new changes, updating the internal screen representation
    pub fn process_changes(&mut self, buf: &[u8]) {
        let _ = self.process_changes_inner(buf, false, true);
    }

    /// Processes one parser batch and returns that batch's update summary.
    ///
    /// When `retain_for_accessibility` is true, print and cell-write provenance
    /// move into the accessibility owner instead of being cloned. Standalone
    /// views merge that subset into their pending summary; presentation-tracked
    /// views append it to the bounded receipt journal. The returned
    /// renderer/effect delta retains its damage rows but not that
    /// accessibility-only evidence.
    /// Callers which need only the immediate delta leave retention false, so
    /// shadow panes retain no cumulative vectors.
    pub(crate) fn process_changes_with_batch(
        &mut self,
        buf: &[u8],
        retain_for_accessibility: bool,
    ) -> UpdateSummary {
        self.process_changes_inner(buf, true, retain_for_accessibility)
            .expect("a requested terminal batch summary is always captured")
    }

    fn process_changes_inner(
        &mut self,
        buf: &[u8],
        capture_batch: bool,
        retain_for_accessibility: bool,
    ) -> Option<UpdateSummary> {
        let pre = self.begin_parser_batch();
        let mut update = GhosttyEngine::advance_update(&mut self.engine, buf);
        let live_end =
            self.engine.snapshot().history_origin + self.engine.snapshot().scrollback_extent;
        self.review_cursor.invalidate_navigation_for_update(
            pre.old_screen_index,
            pre.old_live_start,
            pre.old_cursor_row,
            live_end,
            &update,
        );
        let post = self.apply_post_parse_transitions(&mut update, &pre, retain_for_accessibility);
        let batch_update =
            self.partition_batch_update(update, capture_batch, retain_for_accessibility, &post);
        self.update_live_review_viewport(&pre, post.synchronized, post.live_snapshot.as_ref());
        self.reconcile_accessibility_after_batch(&pre, post);
        self.finish_parser_batch();
        batch_update
    }

    fn begin_parser_batch(&mut self) -> ParserBatchPreState {
        let tracking = self.presentation.tracking;
        if tracking {
            self.presentation
                .freeze_current_accessibility(&self.engine, &self.review_cursor);
        }
        let old_review_scrollback = self.review_cursor.scrollback();
        let needs_live_snapshot_copy = !tracking || old_review_scrollback != 0;
        let snapshot = self.engine.snapshot();
        let old_history_origin = snapshot.history_origin;
        let old_live_start = old_history_origin + snapshot.scrollback_extent;
        let old_screen_index = usize::from(snapshot.alternate_screen());
        let old_scrollback_extent = snapshot.scrollback_extent;
        let old_live_snapshot = needs_live_snapshot_copy.then(|| snapshot.clone());
        let was_synchronized = snapshot.modes.synchronized_output;
        let accessible_scrollback_before = if tracking { 0 } else { self.scrollback() };
        let review_mark_before = if tracking {
            None
        } else {
            self.review_mark_position()
        };

        // Output is always interpreted against the live drawing screen. The
        // selected review viewport is restored afterward.
        self.engine.select_viewport(Viewport::Live);
        let old_cursor_row = old_live_start + usize::from(self.engine.snapshot().cursor.row);
        ParserBatchPreState {
            old_review_scrollback,
            needs_live_snapshot_copy,
            old_history_origin,
            old_live_start,
            old_screen_index,
            old_scrollback_extent,
            old_live_snapshot,
            was_synchronized,
            accessible_scrollback_before,
            review_mark_before,
            old_cursor_row,
        }
    }

    fn apply_post_parse_transitions(
        &mut self,
        update: &mut UpdateSummary,
        pre: &ParserBatchPreState,
        retain_for_accessibility: bool,
    ) -> PostParseBatchState {
        let tracking = self.presentation.tracking;
        let synchronized_output_open_snapshot =
            self.engine.take_synchronized_output_open_snapshot();
        let synchronized = update.synchronized_output;
        let synchronized_output_closed = update.synchronized_output_closed;
        let cursor_visibility_restored = update.cursor_visibility_restored;
        self.application_transaction_open = synchronized;
        let synchronized_transaction_activity =
            pre.was_synchronized || synchronized || update.synchronized_output_opened;
        let live = self.engine.snapshot();
        let live_history_origin = live.history_origin;
        let live_scrollback_extent = live.scrollback_extent;
        let live_snapshot = pre.needs_live_snapshot_copy.then(|| live.clone());
        let screen_transition = update.screen_before != update.screen_after;
        let application_context_reset = update
            .effects
            .events
            .iter()
            .any(|event| matches!(event, TerminalEvent::TerminalContextChanged));
        if update.terminal_reset {
            // Reset destroys the backend's row identity even when the visible
            // geometry and screen selector happen to remain unchanged.
            self.invalidate_accessible_document_comparison();
        }
        let batch_history_changed = update.history_changed
            || live_scrollback_extent != pre.old_scrollback_extent
            || live_history_origin != pre.old_history_origin
            || screen_transition;
        if tracking && batch_history_changed {
            self.presentation.advance_live_history_revision();
        }
        if screen_transition {
            self.review_cursor.note_screen_transition();
        }
        if tracking && application_context_reset {
            // A primary/alternate handoff or terminal reset is a new
            // accessibility context. Keep older journal entries alive for
            // already-captured receipts, but tag this update and every later
            // one with a fresh epoch so evidence cannot cross the boundary.
            self.presentation.begin_accessibility_epoch();
        }
        if application_context_reset {
            self.application_context_epoch = self
                .application_context_epoch
                .checked_add(1)
                .expect("view application context epoch exhausted");
        }
        let application_revision = self.presentation.next_application_revision();
        self.application_accessibility.consume_update(
            update,
            retain_for_accessibility,
            self.presentation.live_accessibility_epoch.generation,
            application_revision,
        );
        if tracking {
            for write in &mut update.cell_writes {
                write.revision = application_revision.0;
            }
        }
        PostParseBatchState {
            synchronized_output_open_snapshot,
            synchronized,
            synchronized_output_closed,
            cursor_visibility_restored,
            synchronized_transaction_activity,
            live_snapshot,
            batch_history_changed,
        }
    }

    fn partition_batch_update(
        &mut self,
        mut update: UpdateSummary,
        capture_batch: bool,
        retain_for_accessibility: bool,
        post: &PostParseBatchState,
    ) -> Option<UpdateSummary> {
        // This boundary flag drives the scheduler for the just-observed PTY
        // batch; unlike damage and printed runs it must not stay sticky until
        // speech finalization.
        if self.presentation.tracking {
            let accessibility_evidence = PresentationReceiptTracker::partition_tracked_batch(
                &mut update,
                capture_batch,
                retain_for_accessibility,
            );
            if capture_batch && !retain_for_accessibility {
                self.standalone_update = UpdateSummary::default();
            }
            self.presentation.record_live_batch(
                post.synchronized_output_closed,
                post.cursor_visibility_restored,
                post.synchronized_transaction_activity,
                accessibility_evidence,
            );
            // The renderer owns this exact batch while the bounded journal owns
            // the accessibility subset. Do not also retain a cumulative legacy
            // summary while a receipt is pending.
            capture_batch.then_some(update)
        } else if capture_batch {
            if retain_for_accessibility {
                // Standalone callers have no later physical receipt. Keep
                // their established cumulative summary contract, while the
                // returned clone remains the exact renderer/effect batch.
                let mut batch_update = update.clone();
                batch_update.cell_writes.clear();
                update.operations.clear();
                self.standalone_update.synchronized_output_opened = false;
                self.standalone_update.merge(update);
                Some(batch_update)
            } else {
                // There is no accessibility consumer for this pane. Move the
                // renderer/effect facts to their immediate consumer, but drop
                // print provenance which neither consumer uses. Leave no
                // cumulative vectors behind.
                update.printed_runs.clear();
                update.cell_writes.clear();
                update.linear_output_effect = LinearOutputEffect::Preserve;
                self.standalone_update = UpdateSummary::default();
                self.advance_accessibility_update_generation();
                Some(update)
            }
        } else {
            self.standalone_update.synchronized_output_opened = false;
            self.standalone_update.merge(update);
            None
        }
    }

    fn update_live_review_viewport(
        &mut self,
        pre: &ParserBatchPreState,
        synchronized: bool,
        live_snapshot: Option<&TerminalSnapshot>,
    ) {
        // A repaint is not itself a cursor move. Full-screen applications
        // commonly redraw a spinner or prompt in place; treating every such
        // update as movement pulls a manually positioned review cursor back
        // to the application cursor. Compare the final live cursor with the
        // last finalized cursor so fragmented real moves still follow.
        if !synchronized {
            self.review_cursor.update_follow_pending_for_live_cursor(
                self.engine.snapshot().cursor_position(),
                self.prev_screen.cursor_position(),
            );
        }
        let history_len = self.engine.scrollback_extent();
        self.retained_history_len = history_len;
        self.review_cursor.translate_live_scrollback(
            pre.old_review_scrollback,
            pre.old_live_snapshot.as_ref(),
            live_snapshot,
        );
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
    }

    fn reconcile_accessibility_after_batch(
        &mut self,
        pre: &ParserBatchPreState,
        post: PostParseBatchState,
    ) {
        if self.presentation.tracking {
            // The scheduler owns the publication boundary. Parsing updates
            // only the live model; accessibility stays on the last frame
            // whose complete byte transaction reached the physical terminal.
            self.presentation
                .mark_frozen_history_changed(post.batch_history_changed);
            self.review_cursor.set_follow_pending(false);
        } else if post.synchronized {
            self.reconcile_standalone_synchronized_output(
                post.synchronized_output_open_snapshot,
                pre.was_synchronized,
                pre.old_review_scrollback,
                pre.accessible_scrollback_before,
                pre.review_mark_before,
                post.batch_history_changed,
            );
        } else if self.presentation.is_frozen() {
            self.publish_synchronized_output(
                post.live_snapshot
                    .expect("standalone view captured its live snapshot"),
                post.batch_history_changed,
            );
        } else {
            let live_snapshot = post
                .live_snapshot
                .expect("standalone view captured its live snapshot");
            self.review_cursor.translate_live_selection(
                pre.old_review_scrollback,
                &self.presentation.committed_snapshot,
                &live_snapshot,
            );
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
            self.presentation
                .update_committed_snapshot(live_snapshot, post.batch_history_changed);
        }
    }

    fn reconcile_standalone_synchronized_output(
        &mut self,
        synchronized_output_open_snapshot: Option<TerminalSnapshot>,
        was_synchronized: bool,
        old_review_scrollback: usize,
        accessible_scrollback_before: usize,
        review_mark_before: Option<HistoryPosition>,
        batch_history_changed: bool,
    ) {
        if let Some(snapshot) = synchronized_output_open_snapshot {
            let snapshot = self.presentation.hydrate_open_snapshot(snapshot);
            let checkpoint_follow_pending = snapshot.cursor_position()
                != self.prev_screen.cursor_position()
                || snapshot.screen != self.prev_screen.screen;
            let (review_scrollback, review_cursor_position) =
                ReviewCursorState::translate_review_selection(
                    accessible_scrollback_before,
                    self.review_cursor.position(),
                    &self.presentation.committed_snapshot,
                    &snapshot,
                );
            let review_mark = review_mark_before.and_then(|position| {
                ReviewCursorState::translate_history_position(
                    position,
                    &self.presentation.committed_snapshot,
                    &snapshot,
                )
            });
            let replaced_frozen_mark = matches!(
                self.presentation.read_state,
                AccessibilityReadState::Frozen {
                    review_mark_changed: true,
                    ..
                }
            );
            if replaced_frozen_mark {
                self.review_cursor.clear_live_mark();
            }
            self.presentation.committed_snapshot = snapshot;
            self.review_cursor.set_position(review_cursor_position);
            let screen =
                snapshot_at_scrollback(&self.presentation.committed_snapshot, review_scrollback);
            self.presentation.read_state = AccessibilityReadState::Frozen {
                screen: Box::new(screen),
                review_scrollback,
                review_mark: if replaced_frozen_mark {
                    None
                } else {
                    review_mark
                },
                review_mark_changed: false,
                history_changed: batch_history_changed,
            };
            // Only committed movement before the opening marker may pull
            // the review cursor. Movement after it belongs to the hidden
            // working frame and is ignored until the real close.
            self.review_cursor
                .set_follow_pending(checkpoint_follow_pending);
        } else if !was_synchronized
            && matches!(self.presentation.read_state, AccessibilityReadState::Live)
        {
            // Every accepted false-to-true transition should carry the
            // adapter checkpoint. Keeping the previous committed model is
            // the conservative fallback if a future backend violates that
            // contract.
            let review_scrollback =
                old_review_scrollback.min(self.presentation.committed_snapshot.scrollback_extent);
            let screen =
                snapshot_at_scrollback(&self.presentation.committed_snapshot, review_scrollback);
            let checkpoint_follow_pending = self.presentation.committed_snapshot.cursor_position()
                != self.prev_screen.cursor_position()
                || self.presentation.committed_snapshot.screen != self.prev_screen.screen;
            self.presentation.read_state = AccessibilityReadState::Frozen {
                screen: Box::new(screen),
                review_scrollback,
                review_mark: review_mark_before,
                review_mark_changed: false,
                history_changed: batch_history_changed,
            };
            self.review_cursor
                .set_follow_pending(checkpoint_follow_pending);
        } else {
            self.presentation
                .mark_frozen_history_changed(batch_history_changed);
        }
    }

    fn finish_parser_batch(&mut self) {
        self.invalidate_visible_cache();
        // If the screen's size changed, the cursor may now be out of bounds.
        // If the review cursor moved,
        // it's because the screen was resized.
        // Clear the mark, because it's probably not where you'd expect it.
        self.review_cursor
            .clamp_and_clear_displaced_mark(self.size(), &mut self.presentation.read_state);
        if !self.presentation.tracking {
            self.refresh_fallback_semantic_input();
        }
    }

    /// Advances the previous screen to match the current one,
    /// and sets its update time to now
    pub fn finalize_changes(&mut self, now_ms: u128) {
        let frozen = self.presentation.is_frozen();
        let tracking = self.presentation.tracking;
        if frozen && !tracking {
            return;
        }
        if tracking
            && !self.presentation.has_unfinalized_presentation()
            && !self.accessible_document.activation_unfinalized()
        {
            return;
        }
        if self.application_accessibility.is_internal()
            && self.application_accessibility_policy().suppress_auto_read
        {
            // The internal view has already described this presentation
            // semantically. Do not defer its document introduction until a
            // later prompt switches back to ordinary diff-based reading.
            self.prepare_accessible_document_comparison();
        }
        if tracking || frozen {
            // The parser may already be drawing a newer frame. Advance the
            // speech baseline only to the snapshot whose render receipt has
            // completed, never to that newer live engine state. Under
            // presentation tracking, `committed_snapshot` already maintains
            // the exact presented frame and history in both Frozen and
            // caught-up Live states.
            self.prev_screen = self.presentation.committed_snapshot.clone();
        } else {
            let visible_offset = self.review_cursor.scrollback();
            self.engine.select_viewport(Viewport::Live);
            self.prev_screen = self.engine.snapshot_with_history();
            self.engine
                .select_viewport(Viewport::Scrollback(visible_offset));
        }
        self.prev_screen_time = now_ms;
        self.accessible_document.clear_activation_unfinalized();
        self.linear_record.invalidate();
        self.standalone_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        self.presentation.finalize();
        self.review_cursor
            .update_follow_pending_after_finalize(frozen);
        self.text_caches.finalize();
    }

    /// Gets the current screen backing this view
    pub fn screen(&self) -> &TerminalSnapshot {
        self.presentation.screen(&self.engine)
    }

    /// Gets the mutable parser's current screen, bypassing the committed
    /// accessibility snapshot. Protocol handling and physical presentation
    /// use this; screen-reading commands intentionally use [`Self::screen`].
    pub(crate) fn live_screen(&self) -> &TerminalSnapshot {
        self.engine.snapshot()
    }

    /// Geometry belongs to the mutable terminal endpoint, even while
    /// accessibility intentionally retains an older committed frame.
    pub(crate) fn live_size(&self) -> (u16, u16) {
        self.live_screen().size()
    }

    pub fn snapshot_with_history(&mut self) -> TerminalSnapshot {
        if self.presentation.uses_committed_snapshot() {
            self.presentation.committed_snapshot.clone()
        } else {
            self.engine.snapshot_with_history()
        }
    }

    fn live_snapshot_with_history(&mut self) -> TerminalSnapshot {
        let visible_offset = self.review_cursor.scrollback();
        self.engine.select_viewport(Viewport::Live);
        let snapshot = self.engine.snapshot_with_history();
        self.engine
            .select_viewport(Viewport::Scrollback(visible_offset));
        snapshot
    }

    fn publish_synchronized_output(
        &mut self,
        live_snapshot: TerminalSnapshot,
        batch_history_changed: bool,
    ) {
        let history_changed = self.finish_frozen_accessibility_state();
        self.presentation.read_state = AccessibilityReadState::Live;
        self.presentation
            .update_committed_snapshot(live_snapshot, history_changed || batch_history_changed);
        // Printed runs describe every write the application made while its
        // transaction was open, including text overwritten before commit.
        // Auto-read must compare the two committed snapshots instead of
        // speaking that transient stream.
        self.standalone_update.printed_runs.clear();
        self.invalidate_visible_cache();
    }

    fn finish_frozen_accessibility_state(&mut self) -> bool {
        let state = std::mem::replace(
            &mut self.presentation.read_state,
            AccessibilityReadState::Live,
        );
        let AccessibilityReadState::Frozen {
            review_scrollback,
            review_mark,
            review_mark_changed,
            history_changed,
            ..
        } = state
        else {
            self.presentation.read_state = state;
            return false;
        };

        let live_snapshot = self.engine.snapshot().clone();
        self.review_cursor.translate_live_selection(
            review_scrollback,
            &self.presentation.committed_snapshot,
            &live_snapshot,
        );
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));

        if review_mark_changed {
            // A mark created against the frozen transaction snapshot cannot
            // be retroactively attached to that cell in the already-mutated
            // Ghostty grid. It remains usable throughout the transaction and
            // is deliberately cleared when the new frame commits.
            let _ = review_mark;
            self.review_cursor.clear_live_mark();
        }
        history_changed
    }

    pub(crate) fn program_status_announcements(
        &mut self,
        update: &mut UpdateSummary,
        seen_on_arrival: bool,
    ) -> Vec<String> {
        std::mem::take(&mut update.program_status_updates)
            .into_iter()
            .filter_map(|update| self.program_status.observe(update, seen_on_arrival))
            .collect()
    }

    pub(crate) fn program_status(&self) -> &ProgramStatusTracker {
        &self.program_status
    }

    pub(crate) fn program_status_mut(&mut self) -> &mut ProgramStatusTracker {
        &mut self.program_status
    }

    pub(crate) fn restore_program_status(&mut self, status: Option<ProgramStatus>) {
        self.program_status.restore(status);
    }

    pub(crate) fn presentation_media(&mut self) -> Result<&PaneMediaStore, PresentationError> {
        let placements = self.engine.kitty_image_placements()?;
        self.media.synchronize(&placements)?;
        Ok(&self.media)
    }

    /// Runs work against the live drawing screen, then returns to the review
    /// viewport. Screen diffing and application-cursor tracking must not read
    /// whichever historical page the review cursor happens to be on.
    pub(crate) fn with_live_screen<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let restore_frozen_review = self.presentation.prepare_live_screen_borrow();
        if restore_frozen_review {
            self.invalidate_visible_cache();
        }
        self.engine.select_viewport(Viewport::Live);
        let result = f(self);
        let history_len = self.engine.scrollback_extent();
        self.retained_history_len = history_len;
        self.review_cursor.clamp_live_scrollback(history_len);
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        if restore_frozen_review {
            self.presentation.refresh_frozen_screen();
            self.invalidate_visible_cache();
        }
        result
    }

    pub(crate) fn update_summary(&self) -> &UpdateSummary {
        &self.standalone_update
    }

    /// A view used as a shadow model may observe output without owning the
    /// application's PTY. Its terminal replies are useful to a real terminal
    /// owner but must not remain pending in an observational surface.
    pub(crate) fn discard_shadow_pty_replies(&mut self) {
        self.standalone_update.pty_replies.clear();
    }

    /// Pane-scoped terminal side effects observed since the last finalized
    /// screen update. Borrowed callback data has already been copied into
    /// owned, normalized values before reaching this model.
    pub fn terminal_events(&self) -> &[TerminalEvent] {
        &self.standalone_update.effects.events
    }

    pub(crate) fn clear_update_summary(&mut self) {
        self.standalone_update = UpdateSummary::default();
        self.presentation.presented_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        if self.presentation.tracking {
            self.linear_record.invalidate();
            self.presentation.reset_journal_for_handoff();
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_renderer_damage_hints(&mut self) {
        self.standalone_update.changed_rows.clear();
        self.standalone_update.damage = crate::terminal::TerminalDamage::None;
    }

    pub(crate) fn set_previous_screen_time(&mut self, time: u128) {
        self.prev_screen_time = time;
    }

    /// Gets the previous screen backing this view
    pub fn prev_screen(&self) -> &TerminalSnapshot {
        &self.prev_screen
    }

    /// Gets the size of this view
    pub fn size(&self) -> (u16, u16) {
        self.screen().size()
    }

    /// Update future application colour-query replies without changing any
    /// visible cells or accessibility/presentation revisions.
    pub(crate) fn set_virtual_terminal_colors(&mut self, colors: VirtualTerminalColors) {
        self.engine.set_virtual_terminal_colors(colors);
    }

    /// Resizes this view
    pub fn set_size(&mut self, rows: u16, cols: u16) {
        self.set_size_with_geometry(TerminalGeometry::from_cells(rows, cols));
    }

    /// Resizes this view while preserving per-cell pixel geometry for
    /// size-query and image consumers.
    pub fn set_size_with_geometry(&mut self, geometry: TerminalGeometry) {
        let geometry = TerminalGeometry::new(
            geometry.rows,
            geometry.cols,
            geometry.cell_width_px,
            geometry.cell_height_px,
        );
        if self.live_screen().geometry != geometry {
            // Reflow changes the mapping from document rows to the visible
            // grid. Invalidate at the model boundary so every consumer sees a
            // fresh document without needing a resize-specific speech rule.
            self.invalidate_accessible_document_comparison();
        }
        if self.presentation.tracking {
            self.presentation
                .freeze_current_accessibility(&self.engine, &self.review_cursor);
        }
        GhosttyEngine::resize_with_geometry_update(&mut self.engine, geometry);
        if self.presentation.tracking {
            self.presentation.invalidate_live_history_after_resize();
        }
        let history_len = self.engine.scrollback_extent();
        self.retained_history_len = history_len;
        self.review_cursor.clamp_live_scrollback(history_len);
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        if self.presentation.is_frozen() {
            // Resize/reflow mutates only the working model. The committed
            // transaction snapshot retains its original rows until close.
            self.presentation.mark_frozen_history_changed(true);
        } else {
            self.engine.select_viewport(Viewport::Live);
            let live_snapshot = self.engine.snapshot().clone();
            self.presentation
                .update_committed_snapshot(live_snapshot, true);
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        }
        self.invalidate_visible_cache();
        // When publication is deferred, the old physical geometry remains
        // navigable until the resize render flushes. The completed frame will
        // clamp the review cursor against its newly presented geometry.
        if self.presentation.tracking {
            return;
        }

        // If the screen's size changed, the cursor may now be out of bounds.
        self.review_cursor.clamp_and_clear_displaced_mark(
            (geometry.rows, geometry.cols),
            &mut self.presentation.read_state,
        );
    }

    /// Gets the indentation level of the line under the application cursor,
    /// and whether it's changed since the last time this method was called.
    pub fn application_cursor_indentation_level(&mut self) -> (u16, bool) {
        let indent_level = self
            .screen()
            .find_cell(
                |c| !c.contents().is_empty() && !c.contents().chars().all(char::is_whitespace),
                self.screen().cursor_position().0,
                0,
                self.screen().cursor_position().0,
                self.size().1 - 1,
            )
            .map_or(self.application_cursor_indent_level, |(_, col)| col);

        let changed = indent_level != self.application_cursor_indent_level;
        self.application_cursor_indent_level = indent_level;
        (indent_level, changed)
    }
}
