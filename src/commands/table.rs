use super::{CommandResult, Result, review};
use crate::speech::protocol::SoundCue;
use crate::{
    keymap::InputMode,
    screen_reader::ScreenReader,
    table::{self, TableState, TabstopChange},
    view::View,
};

pub(super) fn toggle_mode(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if matches!(sr.input_mode(), InputMode::Table) {
        return exit_mode(sr);
    }

    let row = view.review_cursor_position().0;
    let Some(model) = table::detect(view, row) else {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    };
    enter_mode_with_model(sr, view, model)?;
    Ok(CommandResult::Handled)
}

pub(super) fn start_setup(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if matches!(sr.input_mode(), InputMode::TableSetup) {
        sr.speak("table setup already on", false)?;
        return Ok(CommandResult::Handled);
    }
    if matches!(sr.input_mode(), InputMode::Table) {
        sr.speak("exit table mode first", false)?;
        return Ok(CommandResult::Handled);
    }

    let row = view.review_cursor_position().0;
    if view.line(row).trim().is_empty() {
        sr.speak("header row is blank", false)?;
        return Ok(CommandResult::Handled);
    }

    let old_mode = sr.table_session_mut().enter_setup(row);
    sr.hook_on_mode_change(old_mode, sr.input_mode())?;
    sr.speak("table setup on", false)?;
    Ok(CommandResult::Handled)
}

pub(super) fn cancel_setup(sr: &mut ScreenReader) -> Result<CommandResult> {
    if !matches!(sr.input_mode(), InputMode::TableSetup) {
        return Ok(CommandResult::Handled);
    }

    let old_mode = sr.table_session_mut().exit();
    sr.hook_on_mode_change(old_mode, sr.input_mode())?;
    sr.speak("table setup off", false)?;
    Ok(CommandResult::Handled)
}

pub(super) fn toggle_setup_tabstop(sr: &mut ScreenReader, view: &View) -> Result<CommandResult> {
    if !matches!(sr.input_mode(), InputMode::TableSetup) {
        return Ok(CommandResult::Handled);
    }
    let Some(setup) = sr.table_session_mut().setup_mut() else {
        sr.speak("table setup not active", false)?;
        return Ok(CommandResult::Handled);
    };

    let col = view.review_cursor_position().1;
    if col == 0 {
        sr.speak("cannot set tabstop at first column", false)?;
        return Ok(CommandResult::Handled);
    }

    let message = match setup.toggle_tabstop(col) {
        TabstopChange::Added => "tabstop added",
        TabstopChange::Removed => "tabstop removed",
    };
    sr.speak(message, false)?;
    Ok(CommandResult::Handled)
}

pub(super) fn commit_setup(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !matches!(sr.input_mode(), InputMode::TableSetup) {
        return Ok(CommandResult::Handled);
    }

    let Some(setup) = sr.table_session().setup().cloned() else {
        sr.speak("table setup not active", false)?;
        return Ok(CommandResult::Handled);
    };
    let Some(model) = table::detect_manual_from_header(view, setup.header_row(), setup.tabstops())
    else {
        sr.speak("manual table setup invalid", false)?;
        return Ok(CommandResult::Handled);
    };

    enter_mode_with_model(sr, view, model)?;
    Ok(CommandResult::Handled)
}

fn enter_mode_with_model(
    sr: &mut ScreenReader,
    view: &mut View,
    model: table::TableModel,
) -> Result<()> {
    let old_position = view.review_cursor_position();
    let anchor_row = old_position.0;
    let entry_row = model
        .nearest_data_row(view, anchor_row)
        .unwrap_or(anchor_row);
    let preferred_column = model.column_for_row_col(anchor_row, old_position.1);
    let current_col = model.nearest_non_empty_col(view, entry_row, preferred_column);
    let state = TableState::new(model, current_col);
    let start_col = state
        .cell_bounds_for_row(entry_row)
        .map(|span| span.start)
        .or_else(|| state.current_column().map(|col| col.start()))
        .expect("detected tables always contain a current column");
    view.set_review_cursor_position((entry_row, start_col));

    let old_mode = sr.table_session_mut().enter_table(state.clone());
    sr.hook_on_mode_change(old_mode, sr.input_mode())?;
    sr.hook_on_table_mode_enter(&state)?;
    review::report_move(sr, view, old_position)?;
    sr.speak("table mode on", false)?;
    cell_read(sr, view)?;
    Ok(())
}

pub(super) fn exit_mode(sr: &mut ScreenReader) -> Result<CommandResult> {
    let old_mode = sr.table_session_mut().exit();
    sr.hook_on_mode_change(old_mode, sr.input_mode())?;
    sr.hook_on_table_mode_exit()?;
    sr.speak("table mode off", false)?;
    Ok(CommandResult::Handled)
}

#[derive(Copy, Clone)]
pub(super) enum RowMove {
    Previous,
    Next,
    First,
    Last,
}

pub(super) fn row_move(
    sr: &mut ScreenReader,
    view: &mut View,
    movement: RowMove,
) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }

    let state = sr.table_session().navigation().unwrap().clone();
    let current_row = view.review_cursor_position().0;
    let (new_row, boundary) = match movement {
        RowMove::Previous => (
            state.model().prev_data_row(view, current_row),
            SoundCue::Top,
        ),
        RowMove::Next => (
            state.model().next_data_row(view, current_row),
            SoundCue::Bottom,
        ),
        RowMove::First => (
            state.model().nearest_data_row(view, state.model().top()),
            SoundCue::Top,
        ),
        RowMove::Last => (
            state.model().nearest_data_row(view, state.model().bottom()),
            SoundCue::Bottom,
        ),
    };
    let Some(new_row) = new_row else {
        sr.speak_review_cue(boundary)?;
        return Ok(CommandResult::Handled);
    };

    let old_position = view.review_cursor_position();
    let state_snapshot = {
        let state = sr.table_session_mut().navigation_mut().unwrap();
        state.model_mut().refresh_pipe_row(view, new_row);
        move_to_cell(view, state, new_row);
        state.clone()
    };
    review::report_move(sr, view, old_position)?;
    speak_cell(sr, view, &state_snapshot, false)?;
    Ok(CommandResult::Handled)
}

#[derive(Copy, Clone)]
pub(super) enum ColumnMove {
    Previous,
    Next,
    First,
    Last,
}

pub(super) fn column_move(
    sr: &mut ScreenReader,
    view: &mut View,
    movement: ColumnMove,
) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }

    let state = sr.table_session().navigation().unwrap();
    let current_col = state.current_col();
    let last_column = state.model().column_count().saturating_sub(1);
    let (target, boundary) = match movement {
        ColumnMove::Previous => (current_col.checked_sub(1), SoundCue::Left),
        ColumnMove::Next => (
            (current_col < last_column).then_some(current_col + 1),
            SoundCue::Right,
        ),
        ColumnMove::First => ((current_col != 0).then_some(0), SoundCue::Left),
        ColumnMove::Last => (
            (current_col != last_column).then_some(last_column),
            SoundCue::Right,
        ),
    };
    let Some(target) = target else {
        sr.speak_review_cue(boundary)?;
        return Ok(CommandResult::Handled);
    };

    let old_position = view.review_cursor_position();
    let row = old_position.0;
    let state_snapshot = {
        let state = sr.table_session_mut().navigation_mut().unwrap();
        state.set_current_col(target);
        move_to_cell(view, state, row);
        state.clone()
    };
    review::report_move(sr, view, old_position)?;
    speak_cell(sr, view, &state_snapshot, sr.table_header_auto())?;
    Ok(CommandResult::Handled)
}

pub(super) fn cell_read(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let state = sr.table_session().navigation().unwrap().clone();
    speak_cell(sr, view, &state, false)?;
    Ok(CommandResult::Handled)
}

pub(super) fn header_read(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let state = sr.table_session().navigation().unwrap().clone();
    if let Some((text, links)) = state
        .model()
        .header_text_with_links(view, state.current_col())
    {
        sr.speak_with_links(&text, &links, false)?;
    } else {
        sr.speak("no header", false)?;
    }
    Ok(CommandResult::Handled)
}

pub(super) fn toggle_header_read(sr: &mut ScreenReader) -> Result<CommandResult> {
    let status = if sr.toggle_table_header_auto() {
        "on"
    } else {
        "off"
    };
    sr.speak(&format!("table headers {status}"), false)?;
    Ok(CommandResult::Handled)
}

pub(super) fn word_previous(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let Some((start, _)) = current_cell_text_bounds(sr, view) else {
        return Ok(CommandResult::Handled);
    };
    let old_position = view.review_cursor_position();
    let (row, col) = old_position;
    if col <= start {
        let cue = Some(SoundCue::Left);
        word_read_with_cue(sr, view, cue, Some(old_position))?;
        return Ok(CommandResult::Handled);
    }

    let mut index = col.saturating_sub(1);
    while index > start && is_cell_whitespace(view, row, index) {
        index = index.saturating_sub(1);
    }
    while index > start && !is_cell_whitespace(view, row, index.saturating_sub(1)) {
        index = index.saturating_sub(1);
    }
    view.set_review_cursor_col(index);
    review::report_move(sr, view, old_position)?;
    word_read_with_cue(sr, view, None, Some(old_position))?;
    Ok(CommandResult::Handled)
}

pub(super) fn word_next(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let Some((start, end)) = current_cell_text_bounds(sr, view) else {
        return Ok(CommandResult::Handled);
    };
    let old_position = view.review_cursor_position();
    let (row, mut index) = old_position;
    let old_word_end = word_end_from_or_left(view, row, old_position.1, start, end);
    if index < start {
        index = start;
    }
    while index < end && !is_cell_whitespace(view, row, index) {
        index += 1;
    }
    while index <= end && is_cell_whitespace(view, row, index) {
        index += 1;
    }
    if index > end || old_word_end.is_some_and(|word_end| index <= word_end) {
        let cue = Some(SoundCue::Right);
        word_read_with_cue(sr, view, cue, Some(old_position))?;
        return Ok(CommandResult::Handled);
    }
    view.set_review_cursor_col(index);
    review::report_move(sr, view, old_position)?;
    word_read_with_cue(sr, view, None, Some(old_position))?;
    Ok(CommandResult::Handled)
}

pub(super) fn word_read(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    word_read_with_cue(sr, view, None, None)
}

fn word_read_with_cue(
    sr: &mut ScreenReader,
    view: &mut View,
    cue: Option<SoundCue>,
    previous: Option<(u16, u16)>,
) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak_review_readback("", &[], cue)?;
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let Some((start, end)) = current_cell_text_bounds(sr, view) else {
        sr.speak_review_readback("", &[], cue)?;
        return Ok(CommandResult::Handled);
    };
    let (row, col) = view.review_cursor_position();
    let cue = cue.or_else(|| {
        view.screen()
            .left_review_link(previous, (row, col))
            .then_some(SoundCue::LinkExit)
    });
    let Some((word_start, word_end)) = word_bounds_at(view, row, col, start, end) else {
        if cue == Some(SoundCue::LinkExit) {
            sr.speak_review_blank(false, cue)?;
        } else {
            sr.speak_review_readback("", &[], cue)?;
        }
        return Ok(CommandResult::Handled);
    };
    let (text, mut links) =
        view.screen()
            .review_contents_with_links(previous, (row, col), word_start..word_end + 1);
    let spoken = crate::terminal::trim_linked_text(&text, &mut links);
    sr.speak_review_readback(spoken, &links, cue)?;
    Ok(CommandResult::Handled)
}

fn word_bounds_at(view: &View, row: u16, col: u16, start: u16, end: u16) -> Option<(u16, u16)> {
    let mut index = col.clamp(start, end);
    if is_cell_whitespace(view, row, index) {
        let mut right = index;
        while right <= end && is_cell_whitespace(view, row, right) {
            right += 1;
        }
        index = if right <= end {
            right
        } else {
            let mut left = index;
            while left > start && is_cell_whitespace(view, row, left) {
                left -= 1;
            }
            if is_cell_whitespace(view, row, left) {
                return None;
            }
            left
        };
    }

    let mut word_start = index;
    while word_start > start && !is_cell_whitespace(view, row, word_start - 1) {
        word_start -= 1;
    }
    let mut word_end = index;
    while word_end < end && !is_cell_whitespace(view, row, word_end + 1) {
        word_end += 1;
    }
    Some((word_start, word_end))
}

fn word_end_from_or_left(view: &View, row: u16, col: u16, start: u16, end: u16) -> Option<u16> {
    let mut index = col.clamp(start, end);
    while index > start && is_cell_whitespace(view, row, index) {
        index -= 1;
    }
    if is_cell_whitespace(view, row, index) {
        return None;
    }
    while index < end && !is_cell_whitespace(view, row, index + 1) {
        index += 1;
    }
    Some(index)
}

pub(super) fn character_previous(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let Some((start, _)) = current_cell_text_bounds(sr, view) else {
        return Ok(CommandResult::Handled);
    };
    let old_position = view.review_cursor_position();
    if old_position.1 <= start {
        let cue = Some(SoundCue::Left);
        character_read_with_cue(sr, view, cue, Some(old_position))?;
        return Ok(CommandResult::Handled);
    }
    view.set_review_cursor_col(old_position.1.saturating_sub(1));
    review::report_move(sr, view, old_position)?;
    character_read_with_cue(sr, view, None, Some(old_position))?;
    Ok(CommandResult::Handled)
}

pub(super) fn character_next(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let Some((_, end)) = current_cell_text_bounds(sr, view) else {
        return Ok(CommandResult::Handled);
    };
    let old_position = view.review_cursor_position();
    if old_position.1 >= end {
        let cue = Some(SoundCue::Right);
        character_read_with_cue(sr, view, cue, Some(old_position))?;
        return Ok(CommandResult::Handled);
    }
    view.set_review_cursor_col(old_position.1 + 1);
    review::report_move(sr, view, old_position)?;
    character_read_with_cue(sr, view, None, Some(old_position))?;
    Ok(CommandResult::Handled)
}

pub(super) fn character_read(sr: &mut ScreenReader, view: &mut View) -> Result<CommandResult> {
    character_read_with_cue(sr, view, None, None)
}

fn character_read_with_cue(
    sr: &mut ScreenReader,
    view: &mut View,
    cue: Option<SoundCue>,
    previous: Option<(u16, u16)>,
) -> Result<CommandResult> {
    if !ensure_state(sr, view) {
        sr.speak_review_readback("", &[], cue)?;
        sr.speak("no table found", false)?;
        return Ok(CommandResult::Handled);
    }
    let Some((start, end)) = current_cell_text_bounds(sr, view).or_else(|| {
        let row = view.review_cursor_position().0;
        let span = sr.table_session().navigation()?.cell_bounds_for_row(row)?;
        (!span.is_empty()).then(|| (span.start, span.end - 1))
    }) else {
        sr.speak_review_readback("", &[], cue)?;
        return Ok(CommandResult::Handled);
    };
    let (row, col) = view.review_cursor_position();
    let col = col.clamp(start, end);
    let (character, links) =
        view.screen()
            .review_contents_with_links(previous, (row, col), col..col + 1);
    let cue = cue.or_else(|| {
        view.screen()
            .left_review_link(previous, (row, col))
            .then_some(SoundCue::LinkExit)
    });
    sr.speak_review_character(&character, &links, cue)?;
    Ok(CommandResult::Handled)
}

fn ensure_state(sr: &mut ScreenReader, view: &mut View) -> bool {
    let row = view.review_cursor_position().0;
    let needs_refresh = match sr.table_session().navigation() {
        Some(state) => row < state.model().top() || row > state.model().bottom(),
        None => true,
    };
    if needs_refresh {
        let Some(model) = table::detect(view, row) else {
            sr.table_session_mut().set_navigation(None);
            return false;
        };
        let current_col = model.column_for_row_col(row, view.review_cursor_position().1);
        sr.table_session_mut()
            .set_navigation(Some(TableState::new(model, current_col)));
    }

    if let Some(state) = sr.table_session_mut().navigation_mut() {
        state.model_mut().refresh_pipe_row(view, row);
        if state.model().is_skippable_row(view, row)
            && let Some(target_row) = state.model().nearest_data_row(view, row)
        {
            state.model_mut().refresh_pipe_row(view, target_row);
            move_to_cell(view, state, target_row);
        }
        let (cursor_row, cursor_col) = view.review_cursor_position();
        if cursor_row != row {
            state.model_mut().refresh_pipe_row(view, cursor_row);
        }
        if state.unmatched_cursor() == Some((cursor_row, cursor_col))
            && state.cell_bounds_for_row(cursor_row).is_none()
        {
            // Keep `current_col` stable while the cursor stays on the missing-cell placeholder.
        } else {
            state.set_unmatched_cursor(None);
            if let Some(current_col) = state
                .model()
                .matched_column_for_row_col(cursor_row, cursor_col)
                && current_col < state.model().column_count()
            {
                state.set_current_col(current_col);
            } else if state.current_col() >= state.model().column_count() {
                state.set_current_col(0);
            }
        }
    }
    true
}

fn move_to_cell(view: &mut View, state: &mut TableState, row: u16) {
    let row = state.model().clamp_row(row);
    let target_col = match state.cell_bounds_for_row(row) {
        Some(span) if span.is_empty() => {
            state.set_unmatched_cursor(None);
            span.start
        }
        Some(span) => {
            state.set_unmatched_cursor(None);
            first_text_col(view, row, span.start, span.end - 1).unwrap_or(span.start)
        }
        None => {
            let col = state
                .model()
                .past_row_spans_col(row)
                .unwrap_or_else(|| view.review_cursor_position().1)
                .min(view.size().1.saturating_sub(1));
            state.set_unmatched_cursor(Some((row, col)));
            col
        }
    };
    view.set_review_cursor_position((row, target_col));
}

fn current_cell_text_bounds(sr: &ScreenReader, view: &View) -> Option<(u16, u16)> {
    let state = sr.table_session().navigation()?;
    let row = view.review_cursor_position().0;
    let span = state.cell_bounds_for_row(row)?;
    if span.is_empty() {
        return None;
    }
    let span_end = span.end - 1;
    let start = first_text_col(view, row, span.start, span_end)?;
    let end = last_text_col(view, row, span.start, span_end)?;
    Some((start, end))
}

fn first_text_col(view: &View, row: u16, start: u16, end: u16) -> Option<u16> {
    (start..=end).find(|&col| !is_cell_whitespace(view, row, col))
}

fn last_text_col(view: &View, row: u16, start: u16, end: u16) -> Option<u16> {
    (start..=end)
        .rev()
        .find(|&col| !is_cell_whitespace(view, row, col))
}

fn is_cell_whitespace(view: &View, row: u16, col: u16) -> bool {
    view.screen()
        .cell(row, col)
        .map(|cell| !cell.is_wide_continuation() && cell.contents().trim().is_empty())
        .unwrap_or(true)
}

fn speak_cell(
    sr: &mut ScreenReader,
    view: &View,
    state: &TableState,
    include_header: bool,
) -> Result<()> {
    let row = view.review_cursor_position().0;
    if include_header
        && let Some(header_row) = state.model().header_row()
        && header_row != row
        && let Some((text, links)) = state
            .model()
            .header_text_with_links(view, state.current_col())
    {
        sr.speak_with_links(&text, &links, false)?;
    }
    let (text, links) = state
        .model()
        .cell_text_with_links(view, row, state.current_col());
    if !text.trim().is_empty() || !links.is_empty() {
        sr.speak_with_links(&text, &links, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        RowMove, character_next, character_previous, character_read, first_text_col, last_text_col,
        row_move, toggle_mode, word_bounds_at, word_end_from_or_left, word_next, word_previous,
        word_read,
    };
    use crate::{screen_reader::ScreenReader, speech, view::View};
    use std::{cell::RefCell, rc::Rc};

    struct RecordingDriver(Rc<RefCell<Vec<String>>>);

    impl speech::Driver for RecordingDriver {
        fn speak(&mut self, text: &str, _interrupt: bool) -> anyhow::Result<()> {
            self.0.borrow_mut().push(text.to_owned());
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn get_rate(&self) -> f32 {
            1.0
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn screen_reader() -> (ScreenReader, Rc<RefCell<Vec<String>>>) {
        let output = Rc::new(RefCell::new(Vec::new()));
        let speech = speech::Speech::new(Box::new(RecordingDriver(Rc::clone(&output))));
        (ScreenReader::new(speech), output)
    }

    fn word_view() -> View {
        let mut view = View::new(1, 12);
        view.process_changes(b"foo  bar");
        view
    }

    #[test]
    fn word_bounds_choose_the_current_or_nearest_word() {
        let view = word_view();
        assert_eq!(word_bounds_at(&view, 0, 1, 0, 9), Some((0, 2)));
        assert_eq!(word_bounds_at(&view, 0, 3, 0, 9), Some((5, 7)));
        assert_eq!(word_bounds_at(&view, 0, 9, 0, 9), Some((5, 7)));
    }

    #[test]
    fn word_end_uses_the_word_at_or_left_of_whitespace() {
        let view = word_view();
        assert_eq!(word_end_from_or_left(&view, 0, 4, 0, 9), Some(2));
        assert_eq!(word_end_from_or_left(&view, 0, 6, 0, 9), Some(7));
    }

    #[test]
    fn text_bounds_ignore_padding() {
        let view = word_view();
        assert_eq!(first_text_col(&view, 0, 0, 11), Some(0));
        assert_eq!(last_text_col(&view, 0, 0, 11), Some(7));
    }

    #[test]
    fn table_word_and_character_navigation_cover_both_boundaries() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(3, 20);
        view.process_changes(b"A   VALUE\r\nx   data baz");
        view.set_review_cursor_position((1, 4));
        toggle_mode(&mut sr, &mut view).unwrap();

        word_previous(&mut sr, &mut view).unwrap();
        word_next(&mut sr, &mut view).unwrap();
        word_next(&mut sr, &mut view).unwrap();
        word_previous(&mut sr, &mut view).unwrap();
        word_read(&mut sr, &mut view).unwrap();
        character_previous(&mut sr, &mut view).unwrap();
        character_next(&mut sr, &mut view).unwrap();
        character_read(&mut sr, &mut view).unwrap();
        view.set_review_cursor_col(8);
        character_read(&mut sr, &mut view).unwrap();

        assert_eq!(view.review_cursor_position(), (1, 8));
        assert_eq!(
            output.borrow().as_slice(),
            [
                "table mode on",
                "data baz",
                "left data",
                "baz",
                "right baz",
                "data",
                "data",
                "left d",
                "a",
                "a",
                "blank",
            ]
        );
    }

    #[test]
    fn blank_table_cell_feedback_is_limited_to_character_inspection() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(3, 20);
        view.process_changes(b"A   VALUE   END\r\nx   data    yes\r\ny           no");
        view.set_review_cursor_position((1, 4));
        toggle_mode(&mut sr, &mut view).unwrap();
        output.borrow_mut().clear();

        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        word_read(&mut sr, &mut view).unwrap();
        assert!(output.borrow().is_empty());
        character_read(&mut sr, &mut view).unwrap();

        assert_eq!(view.review_cursor_position().0, 2);
        assert_eq!(output.borrow().as_slice(), ["blank"]);
    }

    #[test]
    fn live_navigation_enters_wide_misaligned_pipe_row_in_correct_column() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(4, 30);
        view.process_changes("| A | B |\r\n| - | - |\r\n| 東京 | z |".as_bytes());
        // Place cursor directly on `z` (display column 9) in row 2, which lies
        // past header column 1's end (`| A | B |` ends at column 8).
        view.set_review_cursor_position((2, 9));

        toggle_mode(&mut sr, &mut view).unwrap();

        let state = sr.table_session().navigation().expect("table mode active");
        assert_eq!(state.current_col(), 1);
        assert_eq!(output.borrow().as_slice(), ["table mode on", "z"]);

        output.borrow_mut().clear();
        super::header_read(&mut sr, &mut view).unwrap();
        assert_eq!(output.borrow().as_slice(), ["B"]);
    }

    #[test]
    fn zero_width_empty_pipe_cell_reads_empty_not_delimiter() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(4, 20);
        view.process_changes(b"|A|B|C|\r\n|-|-|-|\r\n|a||c|");
        view.set_review_cursor_position((2, 1));

        toggle_mode(&mut sr, &mut view).unwrap();
        output.borrow_mut().clear();

        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 1);
        // Header auto-read speaks "B", while the empty `||` cell speaks nothing.
        assert_eq!(output.borrow().as_slice(), ["B"]);

        output.borrow_mut().clear();
        super::cell_read(&mut sr, &mut view).unwrap();
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        character_read(&mut sr, &mut view).unwrap();
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        output.borrow_mut().clear();
        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(output.borrow().as_slice(), ["C", "c"]);
    }

    #[test]
    fn pipe_row_redraw_refreshes_cached_cell_spans_for_character_read() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(4, 20);
        view.process_changes(b"|A|B|C|\r\n|-|-|-|\r\n|a||c|");
        view.set_review_cursor_position((2, 1));

        toggle_mode(&mut sr, &mut view).unwrap();
        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 1);
        output.borrow_mut().clear();

        // Redraw row 2 in-place so column 1 now contains `b` at col 3.
        view.process_changes(b"\x1B[3;1H|a|b|c|");
        character_read(&mut sr, &mut view).unwrap();
        assert_eq!(output.borrow().as_slice(), ["b"]);
    }

    #[test]
    fn pipe_row_redraw_with_fewer_columns_still_moves_across_rows() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(5, 20);
        view.process_changes(b"|A|B|C|\r\n|-|-|-|\r\n|a|b|c|\r\n|d|e|f|");
        view.set_review_cursor_position((2, 5));

        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);

        // Redraw row 3 in-place with fewer columns (`|d|e|`).
        view.process_changes(b"\x1B[4;1H|d|e|\x1B[K");
        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 3);
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        character_read(&mut sr, &mut view).unwrap();
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        row_move(&mut sr, &mut view, RowMove::Previous).unwrap();
        assert_eq!(view.review_cursor_position(), (2, 5));
        assert_eq!(output.borrow().as_slice(), ["c"]);
    }

    #[test]
    fn pipe_row_redraw_with_fewer_columns_and_shifted_widths_reads_exact_cell() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(4, 20);
        view.process_changes(b"|A|B|C|\r\n|-|-|-|\r\n|a|b|c|");
        view.set_review_cursor_position((2, 1));

        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 0);

        // Redraw row 2 with fewer columns and wider col 0 (`|long|e|`).
        view.process_changes(b"\x1B[3;1H|long|e|\x1B[K");
        output.borrow_mut().clear();

        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 1);
        assert_eq!(view.review_cursor_position(), (2, 6));
        assert_eq!(output.borrow().as_slice(), ["B", "e"]);

        output.borrow_mut().clear();
        character_read(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 1);
        assert_eq!(output.borrow().as_slice(), ["e"]);
    }

    #[test]
    fn moving_to_narrowed_row_with_wider_first_column_preserves_column_index() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(5, 20);
        view.process_changes(b"|A|B|C|\r\n|-|-|-|\r\n|a|b|c|\r\n|d|e|f|");
        view.set_review_cursor_position((2, 5));

        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);

        // Redraw row 3 so col 0 (`longer`) spans across screen column 5 (`c`).
        view.process_changes(b"\x1B[4;1H|longer|e|\x1B[K");
        output.borrow_mut().clear();

        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 3);
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        character_read(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        // Moving left from missing col 2 lands cleanly in col 1 (`e`).
        super::column_move(&mut sr, &mut view, super::ColumnMove::Previous).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 1);
        assert_eq!(view.review_cursor_position(), (3, 8));
        assert_eq!(output.borrow().as_slice(), ["B", "e"]);

        // Return to row 3 col 2, then move back up to row 2 col 2 (`c`).
        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Previous).unwrap();
        assert_eq!(view.review_cursor_position(), (2, 5));
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        assert_eq!(output.borrow().as_slice(), ["c"]);
    }

    #[test]
    fn right_edge_narrowed_rows_preserve_column_index_and_clear_on_external_move() {
        // Case A: `|longer|ee` fills all 10 columns (no trailing pipe).
        let (mut sr, output) = screen_reader();
        let mut view = View::new(5, 10);
        view.process_changes(b"|A|B|C|\r\n|-|-|-|\r\n|a|b|c|\r\n|d|e|f|");
        view.set_review_cursor_position((2, 5));

        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        view.process_changes(b"\x1B[4;1H|longer|ee");
        output.borrow_mut().clear();

        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 3);
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        character_read(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        row_move(&mut sr, &mut view, RowMove::Previous).unwrap();
        assert_eq!(view.review_cursor_position(), (2, 5));
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 2);
        assert_eq!(output.borrow().as_slice(), ["c"]);

        // External cursor move off the placeholder clears unmatched_cursor and syncs column.
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert!(
            sr.table_session()
                .navigation()
                .unwrap()
                .unmatched_cursor()
                .is_some()
        );
        view.set_review_cursor_position((3, 1));
        output.borrow_mut().clear();
        character_read(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 0);
        assert!(
            sr.table_session()
                .navigation()
                .unwrap()
                .unmatched_cursor()
                .is_none()
        );
        assert_eq!(output.borrow().as_slice(), ["l"]);

        // Case B: `|long|e||` in a 9-column view (trailing empty cell ends at cols - 1).
        let (mut sr, output) = screen_reader();
        let mut view = View::new(5, 9);
        view.process_changes(b"|A|B|C|D|\r\n|-|-|-|-|\r\n|a|b|c|d|\r\n|e|f|g|h|");
        view.set_review_cursor_position((2, 7));

        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 3);
        view.process_changes(b"\x1B[4;1H|long|e||");
        output.borrow_mut().clear();

        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 3);
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 3);

        character_read(&mut sr, &mut view).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 3);
        assert!(output.borrow().is_empty(), "{:?}", output.borrow());

        row_move(&mut sr, &mut view, RowMove::Previous).unwrap();
        assert_eq!(view.review_cursor_position(), (2, 7));
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 3);
        assert_eq!(output.borrow().as_slice(), ["d"]);
    }

    #[test]
    fn live_navigation_traverses_sparse_bordered_pipe_and_manual_single_space_rows() {
        let (mut sr, output) = screen_reader();
        let mut view = View::new(5, 24);
        view.process_changes(
            b"| Name  | Qty |\r\n| ----- | --- |\r\n| Alice |     |\r\n|       | 42  |\r\n| Bob   | 2   |",
        );
        view.set_review_cursor_position((2, 2));

        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(output.borrow().as_slice(), ["table mode on", "Alice"]);

        output.borrow_mut().clear();
        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(sr.table_session().navigation().unwrap().current_col(), 1);
        assert_eq!(output.borrow().as_slice(), ["Qty"]);

        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 3);
        assert_eq!(output.borrow().as_slice(), ["42"]);

        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 4);
        assert_eq!(output.borrow().as_slice(), ["2"]);

        // Entering live table mode from row >=3 past a single-structural header succeeds,
        // while trailing prose outside the table still fails table entry.
        let (mut sr, output) = screen_reader();
        let mut view = View::new(6, 24);
        view.process_changes(
            b"Name   Val\r\nalpha1 100\r\nalpha2 200\r\nalpha3 300\r\nalpha4 400\r\nDone running job",
        );
        view.set_review_cursor_position((4, 0));
        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(output.borrow().as_slice(), ["table mode on", "alpha4"]);
        toggle_mode(&mut sr, &mut view).unwrap();
        view.set_review_cursor_position((5, 0));
        output.borrow_mut().clear();
        toggle_mode(&mut sr, &mut view).unwrap();
        assert_eq!(output.borrow().as_slice(), ["no table found"]);

        // Manual setup accepts full-width packed rows after spaced data while stopping before trailing prose.
        let (mut sr, output) = screen_reader();
        let mut view = View::new(5, 16);
        view.process_changes(b"ID VAL TAG\r\na1 100 ok\r\nabc1234xyz\r\njob stopped");
        view.set_review_cursor_position((0, 0));
        super::start_setup(&mut sr, &mut view).unwrap();
        view.set_review_cursor_position((0, 3));
        super::toggle_setup_tabstop(&mut sr, &view).unwrap();
        view.set_review_cursor_position((0, 7));
        super::toggle_setup_tabstop(&mut sr, &view).unwrap();
        view.set_review_cursor_position((0, 0));
        output.borrow_mut().clear();
        super::commit_setup(&mut sr, &mut view).unwrap();
        assert_eq!(output.borrow().as_slice(), ["table mode on", "ID"]);

        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 1);
        assert_eq!(output.borrow().as_slice(), ["a1"]);

        output.borrow_mut().clear();
        super::column_move(&mut sr, &mut view, super::ColumnMove::Next).unwrap();
        assert_eq!(output.borrow().as_slice(), ["VAL", "100"]);

        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 2);
        assert_eq!(output.borrow().as_slice(), ["1234"]);

        output.borrow_mut().clear();
        row_move(&mut sr, &mut view, RowMove::Next).unwrap();
        assert_eq!(view.review_cursor_position().0, 2);
        assert_eq!(output.borrow().as_slice(), ["bottom"]);
    }
}
