use super::View;
use crate::{
    ext::ScreenExt,
    presentation::{AccessibilityEpoch, ViewRevision},
    terminal::{
        HistoryPosition, ScreenIdentity, SemanticKind as Osc133Kind, SemanticMark as Osc133Mark,
        TerminalSnapshot, UpdateSummary,
    },
};

#[derive(Clone, Copy)]
struct FallbackSemanticInput {
    prompt_count: usize,
    prompt_mark: Osc133Mark,
    position: HistoryPosition,
    frozen: bool,
}

#[derive(Default)]
pub(super) struct FallbackSemanticInputState(Option<FallbackSemanticInput>);

impl FallbackSemanticInputState {
    pub(super) fn refresh(&mut self, screen: &TerminalSnapshot, scrollback_len: usize) {
        let alternate_screen = screen.alternate_screen();
        let (prompt_count, latest_mark) =
            semantic_mark_summary(&screen.semantic_marks, alternate_screen);
        let Some(prompt_mark) = latest_mark.copied() else {
            self.0 = None;
            return;
        };
        if !matches!(prompt_mark.kind, Osc133Kind::PromptStart) {
            self.0 = None;
            return;
        }

        let (row, col) = screen.cursor_position();
        let position = HistoryPosition {
            row: scrollback_len + usize::from(row),
            col,
        };
        match &mut self.0 {
            Some(fallback)
                if fallback.prompt_count == prompt_count && fallback.prompt_mark == prompt_mark =>
            {
                if !fallback.frozen {
                    fallback.position = position;
                }
            }
            fallback => {
                *fallback = Some(FallbackSemanticInput {
                    prompt_count,
                    prompt_mark,
                    position,
                    frozen: false,
                });
            }
        }
    }

    pub(super) fn freeze(&mut self) {
        if let Some(fallback) = &mut self.0 {
            fallback.frozen = true;
        }
    }

    pub(super) fn position(&self) -> Option<HistoryPosition> {
        self.0.map(|fallback| fallback.position)
    }
}

fn semantic_mark_summary(
    marks: &[Osc133Mark],
    alternate_screen: bool,
) -> (usize, Option<&Osc133Mark>) {
    marks
        .iter()
        .filter(|mark| mark.alternate_screen == alternate_screen)
        .fold((0, None), |(count, _), mark| {
            (count.saturating_add(1), Some(mark))
        })
}

#[derive(Clone, Copy)]
struct CompletedLinearRecordCache {
    epoch: AccessibilityEpoch,
    revision: ViewRevision,
    finalized_revision: ViewRevision,
    result: bool,
}

/// Validates and caches whether the currently accessible, physically presented
/// update is a complete append-only output record.
#[derive(Default)]
pub(super) struct LinearRecordValidator {
    cache: Option<CompletedLinearRecordCache>,
    pub(super) report_scratch: String,
    presented_scratch: String,
}

impl LinearRecordValidator {
    pub(super) fn invalidate(&mut self) {
        self.cache = None;
    }

    pub(super) fn completes_linear_output_record(
        &mut self,
        cache_key: Option<(AccessibilityEpoch, ViewRevision, ViewRevision)>,
        has_unfinalized_presentation: bool,
        prev_screen: &TerminalSnapshot,
        screen: &TerminalSnapshot,
        update: &UpdateSummary,
    ) -> bool {
        if let (Some((epoch, revision, finalized_revision)), Some(cached)) = (cache_key, self.cache)
            && cached.epoch == epoch
            && cached.revision == revision
            && cached.finalized_revision == finalized_revision
        {
            return cached.result;
        }

        let result = self.validate(
            cache_key.is_some(),
            has_unfinalized_presentation,
            prev_screen,
            screen,
            update,
        );
        if let Some((epoch, revision, finalized_revision)) = cache_key {
            self.cache = Some(CompletedLinearRecordCache {
                epoch,
                revision,
                finalized_revision,
                result,
            });
        }
        result
    }

    fn validate(
        &mut self,
        presentation_tracking: bool,
        has_unfinalized_presentation: bool,
        prev_screen: &TerminalSnapshot,
        screen: &TerminalSnapshot,
        update: &UpdateSummary,
    ) -> bool {
        if presentation_tracking && !has_unfinalized_presentation {
            return false;
        }
        if screen.screen != ScreenIdentity::Primary || prev_screen.screen != ScreenIdentity::Primary
        {
            return false;
        }

        let mut reported = std::mem::take(&mut self.report_scratch);
        if !update.completes_linear_output_record()
            || update.linear_output_text_into(&mut reported).is_none()
        {
            self.report_scratch = reported;
            return false;
        }
        if reported.trim_end_matches('\n').is_empty() {
            self.report_scratch = reported;
            return true;
        }

        let mut presented = std::mem::take(&mut self.presented_scratch);
        presented.clear();
        let result = {
            let reported = reported.trim_end_matches('\n');
            let columns = usize::from(screen.size().1.max(1));
            // A completed record is necessarily at the live tail. Include the
            // whole visible grid plus only enough recent history to cover the
            // reported bytes, explicit line boundaries, and a small cursor/wrap
            // margin. Scanning all retained history for every streamed line would
            // turn long-running output into quadratic work.
            let history_rows = reported
                .len()
                .div_ceil(columns)
                .saturating_add(reported.matches('\n').count())
                .saturating_add(4);
            let history_start = screen.scrollback.len().saturating_sub(history_rows);
            // The qualifying stream ends in a real LF, so its completed record
            // is strictly before the post-update cursor. At the bottom margin
            // that row either moved upward or entered scrollback. Including the
            // cursor row could let unrelated stale text there validate a bad
            // repaint.
            let visible_rows_before_cursor = usize::from(screen.cursor.row).min(screen.rows.len());
            for row in screen
                .scrollback
                .iter()
                .skip(history_start)
                .chain(screen.rows.iter().take(visible_rows_before_cursor))
            {
                row.append_contents_to(&mut presented);
                if !row.wrapped {
                    presented.push('\n');
                }
            }
            let presented = presented.trim_end_matches('\n');
            // A completed record must be the exact live tail, not merely text
            // found somewhere nearby. Tail anchoring rejects stale suffixes and
            // later stale matches such as writing `ab` over `abab`.
            if !presented.ends_with(reported) {
                false
            } else {
                let start = presented.len().saturating_sub(reported.len());
                let line_start = presented[..start].rfind('\n').map_or(0, |index| index + 1);
                presented[line_start..].find(reported) == Some(start.saturating_sub(line_start))
            }
        };
        self.report_scratch = reported;
        self.presented_scratch = presented;
        result
    }
}

impl View {
    /// Whether the currently accessible, physically presented update is a
    /// complete append-only output record. The parallel print observer only
    /// supplies provenance; Ghostty's resulting snapshot validates that the
    /// reported text actually exists in the presented terminal history/grid.
    pub(crate) fn accessibility_completes_linear_output_record(&mut self) -> bool {
        let cache_key = self.presentation.linear_record_cache_key();
        let has_unfinalized = self.presentation.has_unfinalized_presentation();
        let update = if self.presentation.tracking {
            &self.presentation.presented_update
        } else {
            &self.standalone_update
        };
        self.linear_record.completes_linear_output_record(
            cache_key,
            has_unfinalized,
            &self.prev_screen,
            self.presentation.screen(&self.engine),
            update,
        )
    }

    pub fn osc133_marks(&self) -> &[Osc133Mark] {
        &self.screen().semantic_marks
    }

    fn active_semantic_input_start(&self) -> Option<HistoryPosition> {
        let alternate_screen = self.screen().alternate_screen();
        let latest_mark = self
            .osc133_marks()
            .iter()
            .rev()
            .find(|mark| mark.alternate_screen == alternate_screen)?;
        let input_start =
            matches!(latest_mark.kind, Osc133Kind::InputStart).then_some(latest_mark.position)?;
        (input_start <= self.application_cursor_history_position()).then_some(input_start)
    }

    fn application_cursor_history_position(&self) -> HistoryPosition {
        let (row, col) = self.screen().cursor_position();
        HistoryPosition {
            row: self.scrollback_len() + usize::from(row),
            col,
        }
    }

    pub(super) fn refresh_fallback_semantic_input(&mut self) {
        let scrollback_len = self.scrollback_len();
        let screen = self.presentation.screen(&self.engine);
        self.fallback_semantic_input.refresh(screen, scrollback_len);
    }

    /// Freezes an inferred input boundary before application-caused output can
    /// move the cursor. Some shell integrations emit OSC 133 A but omit B on
    /// later prompts; until the first forwarded input, each presented prompt
    /// fragment can safely advance the inferred end of that prompt.
    pub(crate) fn note_forwarded_application_input(&mut self) {
        self.fallback_semantic_input.freeze();
    }

    /// Whether a screen-relative cursor position is at or before the active
    /// OSC 133 input boundary. Readline leaves the prompt immediately before
    /// this boundary, so Backspace must not treat a prompt cell as editable
    /// input when the command line is empty (including queued Backspaces
    /// whose earlier echoes have not reached presentation yet).
    pub(crate) fn position_at_or_before_active_semantic_input(
        &self,
        (row, col): (u16, u16),
    ) -> bool {
        let input_start = self.active_semantic_input_start().or_else(|| {
            self.fallback_semantic_input
                .position()
                .filter(|position| *position <= self.application_cursor_history_position())
        });
        let Some(input_start) = input_start else {
            return false;
        };
        HistoryPosition {
            row: self.scrollback_len() + usize::from(row),
            col,
        } <= input_start
    }

    /// Returns the most recently submitted command line delimited by OSC 133
    /// B/C, excluding the prompt. This describes submitted input, not a
    /// transient Readline history selection that has not been executed.
    pub fn last_submitted_input(&mut self) -> Option<String> {
        let marks = self.osc133_marks();
        let alternate_screen = self.screen().alternate_screen();
        let command_index = marks.iter().rposition(|mark| {
            mark.alternate_screen == alternate_screen
                && matches!(mark.kind, Osc133Kind::CommandStart)
        })?;
        let command_start = marks[command_index].position;
        let prompt_index = marks[..command_index].iter().rposition(|mark| {
            mark.alternate_screen == alternate_screen
                && matches!(mark.kind, Osc133Kind::PromptStart)
        });
        let input_start = marks[prompt_index.map_or(0, |index| index + 1)..command_index]
            .iter()
            .rfind(|mark| {
                mark.alternate_screen == alternate_screen
                    && matches!(mark.kind, Osc133Kind::InputStart)
            })?
            .position;
        let mut input = self.contents_between_history(input_start, command_start)?;
        while input.ends_with(['\r', '\n']) {
            input.pop();
        }
        Some(input)
    }

    /// Returns the currently displayed editable input when the latest OSC 133
    /// phase is B (input). Bash does not emit another B for each Readline
    /// history selection, but the original marker remains a reliable prompt
    /// boundary while Up/Down redraw the text after it.
    pub fn active_semantic_input(&mut self) -> Option<String> {
        let input_start = self.active_semantic_input_start()?;
        let (cursor_row, cursor_col) = self.screen().cursor_position();
        let last_col = self.size().1.saturating_sub(1);
        let input_end_col = self
            .screen()
            .rfind_cell(
                |cell| !cell.contents().is_empty(),
                cursor_row,
                cursor_col,
                cursor_row,
                last_col,
            )
            .map_or(cursor_col, |(_, col)| col.saturating_add(1));
        let cursor = HistoryPosition {
            row: self.scrollback_len() + usize::from(cursor_row),
            col: input_end_col,
        };
        let mut input = self.contents_between_history(input_start, cursor)?;
        while matches!(input.chars().last(), Some('\r' | '\n')) {
            input.pop();
        }
        Some(input)
    }
}
