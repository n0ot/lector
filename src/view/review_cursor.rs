use super::{
    View, history::contents_between_snapshot_history, presentation::AccessibilityReadState,
};
use crate::{
    ext::{CellExt, ScreenExt},
    review::navigation::{NavigationCapture, SharedNavigation},
    terminal::{
        Cell, GhosttyEngine, GhosttyReviewMark, HistoryPosition, PrintBoundary, ScreenIdentity,
        TerminalOperation, TerminalSnapshot, UpdateSummary, Viewport,
    },
};
use std::cmp::min;

#[derive(Clone, Copy)]
struct ReviewSelection {
    scrollback: usize,
    cursor: (u16, u16),
}

pub(super) enum ReviewActivationTransition {
    FollowApplicationCursor {
        clear_mark: bool,
    },
    RestorePrimarySelection {
        scrollback: usize,
        cursor: (u16, u16),
    },
    PreserveCurrent,
}

pub(super) struct ReviewCursorState {
    navigation: [SharedNavigation; 2],
    position: (u16, u16),
    context_initialized: bool,
    context_screen: ScreenIdentity,
    saved_primary_selection: Option<ReviewSelection>,
    follow_pending: bool,
    screen_transition_pending: bool,
    scrollback: usize,
    mark: Option<GhosttyReviewMark>,
    indent_level: u16,
}

impl ReviewCursorState {
    pub(super) fn new(position: (u16, u16), context_screen: ScreenIdentity) -> Self {
        Self {
            navigation: Default::default(),
            position,
            context_initialized: false,
            context_screen,
            saved_primary_selection: None,
            follow_pending: false,
            screen_transition_pending: false,
            scrollback: 0,
            mark: None,
            indent_level: 0,
        }
    }

    pub(super) fn position(&self) -> (u16, u16) {
        self.position
    }

    pub(super) fn set_position(&mut self, position: (u16, u16)) {
        self.position = position;
    }

    pub(super) fn set_row(&mut self, row: u16) {
        self.position.0 = row;
    }

    pub(super) fn set_col(&mut self, col: u16) {
        self.position.1 = col;
    }

    pub(super) fn scrollback(&self) -> usize {
        self.scrollback
    }

    pub(super) fn effective_scrollback(&self, read_state: &AccessibilityReadState) -> usize {
        match read_state {
            AccessibilityReadState::Frozen {
                review_scrollback, ..
            } => *review_scrollback,
            AccessibilityReadState::Live => self.scrollback,
        }
    }

    pub(super) fn set_scrollback(&mut self, scrollback: usize) {
        self.scrollback = scrollback;
    }

    pub(super) fn clamp_live_scrollback(&mut self, history_len: usize) {
        self.scrollback = self.scrollback.min(history_len);
    }

    pub(super) fn follow_pending(&self) -> bool {
        self.follow_pending
    }

    pub(super) fn set_follow_pending(&mut self, pending: bool) {
        self.follow_pending = pending;
    }

    pub(super) fn screen_transition_pending(&self) -> bool {
        self.screen_transition_pending
    }

    pub(super) fn note_screen_transition(&mut self) {
        self.screen_transition_pending = true;
    }

    pub(super) fn cancel_pending_screen_transition_follow(&mut self) {
        self.screen_transition_pending = false;
        self.follow_pending = false;
    }

    pub(super) fn update_follow_pending_for_live_cursor(
        &mut self,
        live_cursor: (u16, u16),
        prev_cursor: (u16, u16),
    ) {
        self.follow_pending = live_cursor != prev_cursor || self.screen_transition_pending;
    }

    pub(super) fn update_follow_pending_after_finalize(&mut self, frozen: bool) {
        self.follow_pending = !frozen && self.screen_transition_pending;
    }

    pub(super) fn update_follow_pending_after_follow(
        &mut self,
        frozen: bool,
        cursor_line_has_text: bool,
    ) {
        if !frozen && cursor_line_has_text {
            self.screen_transition_pending = false;
        }
        self.follow_pending = !frozen && self.screen_transition_pending;
    }

    pub(super) fn clamp_position(position: (u16, u16), size: (u16, u16)) -> (u16, u16) {
        (
            min(position.0, size.0.saturating_sub(1)),
            min(position.1, size.1.saturating_sub(1)),
        )
    }

    pub(super) fn clamp_and_clear_displaced_mark(
        &mut self,
        size: (u16, u16),
        read_state: &mut AccessibilityReadState,
    ) {
        let clamped = Self::clamp_position(self.position, size);
        if clamped != self.position {
            self.position = clamped;
            self.clear_mark(read_state);
        }
    }

    pub(super) fn clear_mark(&mut self, read_state: &mut AccessibilityReadState) {
        self.mark = None;
        if let AccessibilityReadState::Frozen {
            review_mark,
            review_mark_changed,
            ..
        } = read_state
        {
            *review_mark = None;
            *review_mark_changed = true;
        }
    }

    pub(super) fn clear_live_mark(&mut self) {
        self.mark = None;
    }

    pub(super) fn set_mark(
        &mut self,
        position: HistoryPosition,
        read_state: &mut AccessibilityReadState,
        engine: &mut GhosttyEngine,
    ) {
        if let AccessibilityReadState::Frozen {
            review_mark,
            review_mark_changed,
            ..
        } = read_state
        {
            *review_mark = Some(position);
            *review_mark_changed = true;
            return;
        }
        self.mark = Some(
            engine
                .track_review_mark(position)
                .unwrap_or_else(|error| panic!("could not track Ghostty review mark: {error}")),
        );
    }

    pub(super) fn mark_position(
        &self,
        read_state: &AccessibilityReadState,
        engine: &GhosttyEngine,
    ) -> Option<HistoryPosition> {
        if let AccessibilityReadState::Frozen { review_mark, .. } = read_state {
            return *review_mark;
        }
        self.mark.as_ref().and_then(|mark| {
            engine
                .review_mark_position(mark)
                .unwrap_or_else(|error| panic!("could not resolve Ghostty review mark: {error}"))
        })
    }

    pub(super) fn history_position(
        &self,
        scrollback_len: usize,
        scrollback: usize,
    ) -> HistoryPosition {
        HistoryPosition {
            row: scrollback_len
                .saturating_sub(scrollback)
                .saturating_add(usize::from(self.position.0)),
            col: self.position.1,
        }
    }

    #[cfg(test)]
    pub(super) fn resolve_history_position(
        position: HistoryPosition,
        history_len: usize,
        current_scrollback: usize,
        size: (u16, u16),
    ) -> (usize, (u16, u16)) {
        let last_row = usize::from(size.0.saturating_sub(1));
        let max_history_row = history_len.saturating_add(last_row);
        let target_row = position.row.min(max_history_row);
        let current_start = history_len.saturating_sub(current_scrollback);
        let current_end = current_start.saturating_add(last_row);

        let visible_start = if target_row < current_start {
            target_row
        } else if target_row > current_end {
            target_row.saturating_sub(last_row)
        } else {
            current_start
        };
        let scrollback = history_len.saturating_sub(visible_start);
        let cursor = (
            target_row.saturating_sub(visible_start) as u16,
            position.col.min(size.1.saturating_sub(1)),
        );
        (scrollback, cursor)
    }

    pub(super) fn mark_context_active(&mut self, screen: ScreenIdentity) {
        self.context_initialized = true;
        self.context_screen = screen;
    }

    pub(super) fn plan_activation(
        &mut self,
        current_screen: ScreenIdentity,
        current_scrollback: usize,
    ) -> ReviewActivationTransition {
        // Review context remembers the screen which was active when this view
        // was last visited even if hidden output has since advanced the speech
        // baseline independently.
        let previous_screen = self.context_screen;
        if previous_screen != current_screen {
            let transition = match (previous_screen, current_screen) {
                (ScreenIdentity::Primary, ScreenIdentity::Alternate) => {
                    self.saved_primary_selection = Some(ReviewSelection {
                        scrollback: current_scrollback,
                        cursor: self.position,
                    });
                    ReviewActivationTransition::FollowApplicationCursor { clear_mark: true }
                }
                (ScreenIdentity::Alternate, ScreenIdentity::Primary) => {
                    if let Some(selection) = self.saved_primary_selection.take() {
                        ReviewActivationTransition::RestorePrimarySelection {
                            scrollback: selection.scrollback,
                            cursor: selection.cursor,
                        }
                    } else {
                        ReviewActivationTransition::FollowApplicationCursor { clear_mark: true }
                    }
                }
                _ => ReviewActivationTransition::FollowApplicationCursor { clear_mark: true },
            };
            self.context_initialized = true;
            self.context_screen = current_screen;
            transition
        } else if !self.context_initialized {
            self.context_initialized = true;
            ReviewActivationTransition::FollowApplicationCursor { clear_mark: false }
        } else {
            // Output received while another view was active may have queued a
            // follow. Reactivating this already-initialized context restores
            // its saved review position; later visible output can queue a new
            // follow in the usual way.
            self.follow_pending = false;
            ReviewActivationTransition::PreserveCurrent
        }
    }

    pub(super) fn capture_navigation(
        &self,
        snapshot: &TerminalSnapshot,
        current: bool,
    ) -> (SharedNavigation, NavigationCapture) {
        let navigation = self.navigation[usize::from(snapshot.alternate_screen())].clone();
        // The parser may be ahead of the physical receipt. New marks from that
        // old snapshot remain local to Review, but must not claim live identity.
        let capture = navigation.borrow_mut().capture(
            snapshot.history_origin,
            snapshot.scrollback.len() + snapshot.rows.len(),
            current,
        );
        (navigation, capture)
    }

    pub(super) fn invalidate_navigation_for_update(
        &self,
        old_screen_index: usize,
        old_live_start: usize,
        old_cursor_row: usize,
        live_end: usize,
        update: &UpdateSummary,
    ) {
        if update.screen_before == update.screen_after && live_end < old_live_start {
            self.navigation[old_screen_index]
                .borrow_mut()
                .invalidate_from(0);
        } else if update.output_report_structural
            || update.screen_before != update.screen_after
            || (live_end == old_live_start
                && update.operations.iter().any(|operation| {
                    matches!(
                        operation,
                        TerminalOperation::ScrollUp { .. } | TerminalOperation::ScrollDown { .. }
                    )
                }))
        {
            self.navigation[old_screen_index]
                .borrow_mut()
                .invalidate_from(old_live_start);
            if update.screen_before != update.screen_after {
                // Alternate screen entry can clear/recreate its grid. Never
                // infer identity merely because replacement text is equal.
                self.navigation[1].borrow_mut().invalidate_from(0);
            }
        } else {
            // A run's boundary precedes its text, including when the observer
            // coalesces a line feed with subsequent printing. Count that
            // boundary before locating the first row that can be changed.
            let mut leading_lines = 0;
            for run in &update.printed_runs {
                if run.boundary == PrintBoundary::LineFeed {
                    leading_lines += 1;
                }
                if !run.text.is_empty() {
                    self.navigation[old_screen_index]
                        .borrow_mut()
                        .invalidate_from(old_cursor_row.saturating_add(leading_lines));
                    break;
                }
            }
        }
    }

    pub(super) fn invalidate_all_navigation(&self) {
        for navigation in &self.navigation {
            navigation.borrow_mut().invalidate_from(0);
        }
    }

    pub(super) fn translate_live_scrollback(
        &mut self,
        old_scrollback: usize,
        old: Option<&TerminalSnapshot>,
        new: Option<&TerminalSnapshot>,
    ) {
        self.scrollback = if old_scrollback == 0 {
            0
        } else {
            Self::translate_scrollback_offset(
                old_scrollback,
                old.expect("review translation captured the old viewport"),
                new.expect("review translation captured the live viewport"),
            )
        };
    }

    pub(super) fn translate_live_selection(
        &mut self,
        old_scrollback: usize,
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) {
        let (scrollback, position) =
            Self::translate_review_selection(old_scrollback, self.position, old, new);
        self.scrollback = scrollback;
        self.position = position;
    }

    fn history_window_end(snapshot: &TerminalSnapshot) -> usize {
        snapshot
            .history_origin
            .saturating_add(snapshot.scrollback_extent)
    }

    fn translate_scrollback_offset(
        scrollback: usize,
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) -> usize {
        if scrollback == 0 {
            return 0;
        }
        let old_top =
            Self::history_window_end(old).saturating_sub(scrollback.min(old.scrollback_extent));
        let new_start = new.history_origin;
        let new_end = Self::history_window_end(new);
        let new_top = old_top.clamp(new_start, new_end);
        new_end.saturating_sub(new_top).min(new.scrollback_extent)
    }

    pub(super) fn translate_review_selection(
        scrollback: usize,
        cursor: (u16, u16),
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) -> (usize, (u16, u16)) {
        let new_rows = new.size().0;
        let new_cols = new.size().1;
        let clamped_cursor = Self::clamp_position(cursor, (new_rows, new_cols));
        if scrollback == 0 {
            return (0, clamped_cursor);
        }
        if old.screen != new.screen || old.size() != new.size() {
            return (
                Self::translate_scrollback_offset(scrollback, old, new),
                clamped_cursor,
            );
        }

        let old_top =
            Self::history_window_end(old).saturating_sub(scrollback.min(old.scrollback_extent));
        let selected = old_top.saturating_add(usize::from(cursor.0)).clamp(
            new.history_origin,
            Self::history_window_end(new).saturating_add(usize::from(new_rows.saturating_sub(1))),
        );
        let new_top = selected
            .saturating_sub(usize::from(cursor.0))
            .clamp(new.history_origin, Self::history_window_end(new));
        let new_scrollback = Self::history_window_end(new)
            .saturating_sub(new_top)
            .min(new.scrollback_extent);
        let new_cursor_row = selected
            .saturating_sub(new_top)
            .min(usize::from(new_rows.saturating_sub(1))) as u16;
        (new_scrollback, (new_cursor_row, clamped_cursor.1))
    }

    pub(super) fn translate_history_position(
        position: HistoryPosition,
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) -> Option<HistoryPosition> {
        if old.screen != new.screen || old.size() != new.size() {
            return None;
        }
        let absolute_row = old.history_origin.checked_add(position.row)?;
        let row = absolute_row.checked_sub(new.history_origin)?;
        let logical_rows = new
            .scrollback_extent
            .checked_add(usize::from(new.size().0))?;
        (row < logical_rows).then(|| HistoryPosition {
            row,
            col: position.col.min(new.size().1.saturating_sub(1)),
        })
    }

    pub(super) fn update_indentation_level(&mut self, found: Option<u16>) -> (u16, bool) {
        let indent_level = found.unwrap_or(self.indent_level);
        let changed = indent_level != self.indent_level;
        self.indent_level = indent_level;
        (indent_level, changed)
    }

    pub(super) fn move_up(&mut self, screen: &TerminalSnapshot, skip_blank_lines: bool) -> bool {
        if self.position.0 == 0 {
            return false;
        }
        if !skip_blank_lines {
            self.position.0 -= 1;
            return true;
        }

        let row = self.position.0;
        let last_col = screen.size().1 - 1;
        self.position.0 = screen
            .rfind_cell(CellExt::is_in_word, 0, 0, row - 1, last_col)
            .map_or(row, |(row, _)| row);

        self.position.0 != row
    }

    pub(super) fn move_down(&mut self, screen: &TerminalSnapshot, skip_blank_lines: bool) -> bool {
        let (rows, cols) = screen.size();
        let last_row = rows - 1;
        if self.position.0 == last_row {
            return false;
        }
        if !skip_blank_lines {
            self.position.0 += 1;
            return true;
        }

        let row = self.position.0;
        let last_col = cols - 1;
        self.position.0 = screen
            .find_cell(CellExt::is_in_word, row + 1, 0, last_row, last_col)
            .map_or(row, |(row, _)| row);

        self.position.0 != row
    }

    pub(super) fn move_prev_word(&mut self, screen: &TerminalSnapshot) -> bool {
        let (row, col) = self.position;
        // First, find the beginning of this word.
        let col = screen.find_word_start(row, col);
        if col == 0 {
            // The current word was the first.
            // Just move to the beginning of the line.
            self.position.1 = 0;
            return false;
        }

        // Now, find the start of the previous word and move to it.
        let col = screen.find_word_start(row, col - 1);
        self.position.1 = col;
        true
    }

    pub(super) fn move_next_word(&mut self, screen: &TerminalSnapshot) -> bool {
        let last = screen.size().1 - 1;
        let (row, col) = self.position;
        // First, find the end of this word.
        let col = screen.find_word_end(row, col);
        if col >= last {
            // The current word was the last.
            return false;
        }

        self.position.1 = col + 1;
        true
    }

    pub(super) fn move_left(&mut self, screen: &TerminalSnapshot) -> bool {
        if self.position.1 == 0 {
            return false;
        }
        if let Some((row, col)) = screen.rfind_cell(
            |c| !c.is_wide_continuation(),
            self.position.0,
            0,
            self.position.0,
            self.position.1 - 1,
        ) {
            self.position = (row, col);
            true
        } else {
            false
        }
    }

    pub(super) fn move_right(&mut self, screen: &TerminalSnapshot) -> bool {
        let last_col = screen.size().1 - 1;
        if self.position.1 >= last_col {
            return false;
        }

        if let Some((row, col)) = screen.find_cell(
            |c| !c.is_wide_continuation(),
            self.position.0,
            self.position.1 + 1,
            self.position.0,
            last_col,
        ) {
            self.position = (row, col);
            true
        } else {
            false
        }
    }
}

impl View {
    /// Borrow navigation memory for precisely the captured accessible document.
    /// A separate View (such as generated help) owns separate navigation memory.
    pub(crate) fn capture_review_navigation(
        &mut self,
        snapshot: &TerminalSnapshot,
    ) -> (SharedNavigation, NavigationCapture) {
        let current = self.presentation.capture_navigation_is_current();
        self.review_cursor.capture_navigation(snapshot, current)
    }

    pub(super) fn set_accessible_scrollback(&mut self, scrollback: usize) {
        if !self.presentation.set_frozen_scrollback(scrollback) {
            self.review_cursor
                .set_scrollback(scrollback.min(self.retained_history_len));
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        }
        self.invalidate_visible_cache();
    }

    pub fn scrollback(&self) -> usize {
        self.review_cursor
            .effective_scrollback(&self.presentation.read_state)
    }

    pub fn scrollback_len(&self) -> usize {
        self.presentation.scrollback_len(self.retained_history_len)
    }

    pub fn review_cursor_position(&self) -> (u16, u16) {
        self.review_cursor.position()
    }

    pub(crate) fn review_cursor_follow_pending(&self) -> bool {
        self.review_cursor.follow_pending()
    }

    pub(crate) fn set_review_cursor_position(&mut self, position: (u16, u16)) {
        self.review_cursor.set_position(position);
    }

    pub(crate) fn follow_application_cursor(&mut self) {
        let frozen = self.presentation.is_frozen();
        if !self
            .presentation
            .follow_frozen_cursor(&mut self.review_cursor)
        {
            self.review_cursor.set_scrollback(0);
            self.engine.select_viewport(Viewport::Live);
            self.review_cursor
                .set_position(self.engine.snapshot().cursor_position());
        }
        self.invalidate_visible_cache();
        let cursor_line_has_text = self
            .screen()
            .rows
            .get(usize::from(self.review_cursor.position().0))
            .is_some_and(|row| {
                row.cells.iter().any(|cell| {
                    cell.contents()
                        .chars()
                        .any(|character| !character.is_whitespace())
                })
            });
        self.review_cursor
            .update_follow_pending_after_follow(frozen, cursor_line_has_text);
    }

    /// Selects the review position belonging to the context which is becoming
    /// active. A new context starts at its application cursor. Returning to an
    /// existing overlay, pane, or primary screen preserves that context's
    /// independent review position instead of overwriting it during the view
    /// announcement.
    pub(crate) fn prepare_review_cursor_for_activation(&mut self) -> ((u16, u16), (u16, u16)) {
        let old = self.review_cursor.position();
        let current_screen = self.screen().screen;
        let current_scrollback = self.scrollback();

        match self
            .review_cursor
            .plan_activation(current_screen, current_scrollback)
        {
            ReviewActivationTransition::FollowApplicationCursor { clear_mark } => {
                self.follow_application_cursor();
                if clear_mark {
                    self.clear_review_mark();
                }
                self.cancel_pending_screen_transition_follow();
            }
            ReviewActivationTransition::RestorePrimarySelection { scrollback, cursor } => {
                self.set_accessible_scrollback(scrollback);
                self.review_cursor
                    .set_position(ReviewCursorState::clamp_position(cursor, self.size()));
                self.clear_review_mark();
                self.cancel_pending_screen_transition_follow();
            }
            ReviewActivationTransition::PreserveCurrent => {}
        }

        (old, self.review_cursor.position())
    }

    pub(crate) fn mark_review_context_active(&mut self) {
        self.review_cursor.mark_context_active(self.screen().screen);
    }

    pub(crate) fn cancel_pending_screen_transition_follow(&mut self) {
        self.review_cursor.cancel_pending_screen_transition_follow();
    }

    pub(crate) fn set_review_cursor_row(&mut self, row: u16) {
        self.review_cursor.set_row(row);
    }

    pub(crate) fn set_review_cursor_col(&mut self, col: u16) {
        self.review_cursor.set_col(col);
    }

    pub fn review_history_position(&self) -> HistoryPosition {
        self.review_cursor
            .history_position(self.scrollback_len(), self.scrollback())
    }

    fn current_history_position(&self) -> HistoryPosition {
        self.review_history_position()
    }

    #[cfg(test)]
    pub(crate) fn set_review_history_position(&mut self, position: HistoryPosition) {
        let history_len = self.scrollback_len();
        let (scrollback, cursor_position) = ReviewCursorState::resolve_history_position(
            position,
            history_len,
            self.scrollback(),
            self.size(),
        );
        self.set_accessible_scrollback(scrollback);
        self.review_cursor.set_position(cursor_position);
    }

    pub(crate) fn set_review_mark(&mut self) {
        let position = self.review_history_position();
        self.review_cursor.set_mark(
            position,
            &mut self.presentation.read_state,
            &mut self.engine,
        );
    }

    pub(crate) fn review_mark_position(&self) -> Option<HistoryPosition> {
        self.review_cursor
            .mark_position(&self.presentation.read_state, &self.engine)
    }

    fn clear_review_mark(&mut self) {
        self.review_cursor
            .clear_mark(&mut self.presentation.read_state);
    }

    /// Gets the indentation level of the line under the review cursor,
    /// and whether it's changed since the last time this method was called.
    pub fn review_cursor_indentation_level(&mut self) -> (u16, bool) {
        let row = self.review_cursor.position().0;
        let last_col = self.size().1 - 1;
        let found = self
            .screen()
            .find_cell(
                |c| !c.contents().is_empty() && !c.contents().chars().all(char::is_whitespace),
                row,
                0,
                row,
                last_col,
            )
            .map(|(_, col)| col);

        self.review_cursor.update_indentation_level(found)
    }

    /// Moves the review cursor up a line within the currently visible viewport.
    /// Review commands never select a different scrollback viewport; the frozen
    /// Review overlay owns document-level history navigation.
    /// If skip_blank_lines is true,
    /// the review cursor will move up to the previous non blank line,
    /// or remain in place if this is the first non blank line.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_up(&mut self, skip_blank_lines: bool) -> bool {
        self.review_cursor
            .move_up(self.presentation.screen(&self.engine), skip_blank_lines)
    }

    /// Moves the review cursor down a line within the currently visible viewport.
    /// Review commands never select a different scrollback viewport; the frozen
    /// Review overlay owns document-level history navigation.
    /// If skip_blank_lines is true,
    /// the review cursor will move down to the next non blank line,
    /// or remain in place if this is the last non blank line.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_down(&mut self, skip_blank_lines: bool) -> bool {
        self.review_cursor
            .move_down(self.presentation.screen(&self.engine), skip_blank_lines)
    }

    pub(super) fn contents_between_history(
        &mut self,
        start: HistoryPosition,
        end: HistoryPosition,
    ) -> Option<String> {
        if start > end {
            return None;
        }
        if self.presentation.is_frozen() {
            return contents_between_snapshot_history(
                &self.presentation.committed_snapshot,
                start,
                end,
            );
        }
        let saved_offset = self.review_cursor.scrollback();
        let cols = self.size().1;
        let mut contents = String::new();

        for absolute_row in start.row..=end.row {
            let (offset, visible_row) = if absolute_row < self.retained_history_len {
                (self.retained_history_len - absolute_row, 0)
            } else {
                let row = absolute_row - self.retained_history_len;
                if row >= usize::from(self.size().0) {
                    self.engine
                        .select_viewport(Viewport::Scrollback(saved_offset));
                    return None;
                }
                (0, row as u16)
            };
            self.engine.select_viewport(Viewport::Scrollback(offset));
            let start_col = if absolute_row == start.row {
                start.col
            } else {
                0
            };
            let end_col = if absolute_row == end.row {
                end.col
            } else {
                cols
            };
            for col in start_col..end_col.min(cols) {
                contents.push_str(
                    self.screen()
                        .cell(visible_row, col)
                        .map_or("", Cell::contents),
                );
            }
            if absolute_row != end.row && !self.screen().row_wrapped(visible_row) {
                contents.push('\n');
            }
        }

        self.engine
            .select_viewport(Viewport::Scrollback(saved_offset));
        Some(contents)
    }

    pub(crate) fn copy_review_selection(&mut self, mark: HistoryPosition) -> Option<String> {
        let cursor = self.current_history_position();
        if mark > cursor {
            return None;
        }
        self.contents_between_history(
            mark,
            HistoryPosition {
                row: cursor.row,
                col: cursor.col.saturating_add(1).min(self.size().1),
            },
        )
    }

    /// Moves the cursor to the start of the previous word,
    /// or the beginning of the line if the cursor is in or before the first word.
    /// This method will return true only if the cursor moved to a different word.
    pub fn review_cursor_prev_word(&mut self) -> bool {
        self.review_cursor
            .move_prev_word(self.presentation.screen(&self.engine))
    }

    /// Moves the cursor to the start of the next word,
    /// or the end of the line if the cursor is in or past the last word.
    /// This method will return true only if the cursor moved to a different word.
    pub fn review_cursor_next_word(&mut self) -> bool {
        self.review_cursor
            .move_next_word(self.presentation.screen(&self.engine))
    }

    /// Moves the review cursor left a column.
    /// If the next cell continues a wide character, it will be skipped.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_left(&mut self) -> bool {
        self.review_cursor
            .move_left(self.presentation.screen(&self.engine))
    }

    /// Moves the review cursor right a column.
    /// If the next cell continues a wide character, it will be skipped.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_right(&mut self) -> bool {
        self.review_cursor
            .move_right(self.presentation.screen(&self.engine))
    }
}
