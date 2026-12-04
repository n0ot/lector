use crate::{
    terminal::{
        Color, HistoryPosition, LinkSpans, SemanticKind as Osc133Kind, SemanticMark as Osc133Mark,
        Style, TerminalSnapshot,
    },
    view::View,
};
use regex::{Regex, RegexBuilder};
use std::{borrow::Cow, io::Write, ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SearchMatch {
    pub(crate) position: HistoryPosition,
    pub(crate) ordinal: usize,
    pub(crate) total: usize,
    pub(crate) wrapped: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SearchMode {
    Regex,
    Word { whole_keyword: bool },
}

pub(crate) struct WordSearch {
    pub query: String,
    pub origin: HistoryPosition,
    pub mode: SearchMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SearchFailure {
    InvalidPattern,
    NotFound,
}

#[derive(Clone, Debug)]
struct Cell {
    text: Cow<'static, str>,
    wide_continuation: bool,
    style: Style,
    hyperlink: Option<String>,
}

#[derive(Clone, Debug)]
struct Row {
    cells: Vec<Cell>,
    wrapped: bool,
    end: u16,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WordStyle {
    Word,
    BigWord,
}

fn is_keyword_character(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WordMove {
    ForwardStart,
    BackwardStart,
    ForwardEnd,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum SearchDirection {
    Forward,
    Backward,
}

impl SearchDirection {
    pub(crate) fn reverse(self) -> Self {
        match self {
            Self::Forward => Self::Backward,
            Self::Backward => Self::Forward,
        }
    }
}

/// A frozen, addressable copy of a terminal view and all of its retained
/// scrollback. The source `View` and its parser are never consulted again.
pub(crate) struct ReviewDocument {
    rows: Vec<Row>,
    marks: Vec<Osc133Mark>,
    capture_cols: u16,
    alternate_screen: bool,
    flat_text: String,
    flat_positions: Vec<HistoryPosition>,
    positions: Vec<HistoryPosition>,
}

impl ReviewDocument {
    #[cfg(test)]
    pub(crate) fn capture(view: &mut View) -> (Self, HistoryPosition, usize) {
        let snapshot = view.snapshot_with_history();
        Self::capture_with_snapshot(view, snapshot)
    }

    pub(crate) fn capture_with_snapshot(
        view: &View,
        snapshot: TerminalSnapshot,
    ) -> (Self, HistoryPosition, usize) {
        let history_len = view.scrollback_len();
        let (capture_rows, capture_cols) = view.size();
        let initial = view.review_history_position();
        let initial_top = history_len.saturating_sub(view.scrollback());
        let document = Self::from_snapshot(snapshot, capture_cols);
        let initial = document.clamp(initial);
        let max_top = document.max_viewport_top(usize::from(capture_rows));
        (document, initial, initial_top.min(max_top))
    }

    pub(crate) fn from_snapshot(mut snapshot: TerminalSnapshot, capture_cols: u16) -> Self {
        let alternate_screen = snapshot.alternate_screen();
        let marks = snapshot.semantic_marks.clone();
        let mut rows = Vec::with_capacity(snapshot.scrollback.len() + snapshot.rows.len());
        for source_row in &mut snapshot.scrollback {
            rows.push(row_from_snapshot_mut(source_row, capture_cols));
        }
        if let Some(live_rows) = Arc::get_mut(&mut snapshot.rows) {
            for source_row in live_rows {
                rows.push(row_from_snapshot_mut(source_row, capture_cols));
            }
        } else {
            for source_row in snapshot.rows.iter() {
                rows.push(row_from_shared_snapshot(source_row, capture_cols));
            }
        }
        let mut document = Self {
            rows,
            marks,
            capture_cols,
            alternate_screen,
            flat_text: String::new(),
            flat_positions: Vec::new(),
            positions: Vec::new(),
        };
        document.build_search_text();
        document
    }

    /// Build generated help as inert text rather than feeding user-supplied
    /// descriptions into a terminal parser. Return each entry's physical rows
    /// so refreshed documents can preserve a stable entry and offset.
    pub(crate) fn from_lines(lines: &[String], cols: u16) -> (Self, Vec<Range<usize>>) {
        let cols = cols.max(2);
        let mut rows = Vec::new();
        let mut spans = Vec::new();
        for line in lines {
            let start = rows.len();
            let mut row = Row {
                cells: Vec::new(),
                wrapped: false,
                end: 0,
            };
            let escaped;
            let text: &str = if line.chars().any(char::is_control) {
                let mut buffer = String::with_capacity(line.len());
                for ch in line.chars() {
                    if ch.is_control() {
                        buffer.extend(ch.escape_default());
                    } else {
                        buffer.push(ch);
                    }
                }
                escaped = buffer;
                &escaped
            } else {
                line.as_str()
            };
            for grapheme in text.graphemes(true) {
                let width = grapheme.width().clamp(1, 2) as u16;
                if u32::from(row.end) + u32::from(width) > u32::from(cols) {
                    // A wide grapheme can leave an unused tail cell. Padding
                    // is inert and keeps wrapped row coordinates rectangular.
                    while row.end < cols {
                        row.cells.push(Cell {
                            text: Cow::Borrowed(" "),
                            wide_continuation: false,
                            style: Style::default(),
                            hyperlink: None,
                        });
                        row.end += 1;
                    }
                    row.wrapped = true;
                    rows.push(row);
                    row = Row {
                        cells: Vec::new(),
                        wrapped: false,
                        end: 0,
                    };
                }
                row.cells.push(Cell {
                    text: Cow::Owned(grapheme.to_owned()),
                    wide_continuation: false,
                    style: Style::default(),
                    hyperlink: None,
                });
                if width == 2 {
                    row.cells.push(Cell {
                        text: Cow::Borrowed(""),
                        wide_continuation: true,
                        style: Style::default(),
                        hyperlink: None,
                    });
                }
                row.end += width;
            }
            rows.push(row);
            spans.push(start..rows.len());
        }
        if rows.is_empty() {
            rows.push(Row {
                cells: Vec::new(),
                wrapped: false,
                end: 0,
            });
        }
        for row in &mut rows {
            row.cells.resize_with(usize::from(cols), || Cell {
                text: Cow::Borrowed(" "),
                wide_continuation: false,
                style: Style::default(),
                hyperlink: None,
            });
        }
        let mut document = Self {
            rows,
            marks: Vec::new(),
            capture_cols: cols,
            alternate_screen: false,
            flat_text: String::new(),
            flat_positions: Vec::new(),
            positions: Vec::new(),
        };
        document.build_search_text();
        (document, spans)
    }

    #[cfg(test)]
    pub(crate) fn from_text(rows: u16, cols: u16, text: &[u8]) -> Self {
        let mut view = View::new(rows, cols);
        view.process_changes(text);
        Self::capture(&mut view).0
    }

    /// Resolve only the exact cursor cell, using frozen OSC 8 metadata before
    /// conservative plain-text detection. Search text already joins soft wraps
    /// and inserts a newline at every hard row boundary.
    pub(crate) fn link_at(&self, position: HistoryPosition) -> Option<String> {
        let cell = self.cell(position.row, position.col)?;
        if let Some(uri) = &cell.hyperlink {
            return Some(uri.clone());
        }
        let position = if cell.wide_continuation {
            HistoryPosition {
                row: position.row,
                col: self.clamp_col(position.row, position.col),
            }
        } else {
            position
        };
        if let Some(uri) = &self.cell(position.row, position.col)?.hyperlink {
            return Some(uri.clone());
        }
        let offset = self.offset_for_position(position)?;
        super::links::plain_url_at(&self.flat_text, offset).map(str::to_owned)
    }

    fn offset_for_position(&self, position: HistoryPosition) -> Option<usize> {
        let row = self.rows.get(position.row)?;
        let row_start = self
            .flat_positions
            .partition_point(|candidate| candidate.row < position.row);
        let row_len = self.flat_positions[row_start..]
            .partition_point(|candidate| candidate.row == position.row);
        // Hard line breaks push a trailing `(row, 0)` after the row's cells;
        // exclude it so the remaining per-row slice stays monotonic by `col`.
        let cell_len = if row.wrapped {
            row_len
        } else {
            row_len.saturating_sub(1)
        };
        let row_slice = &self.flat_positions[row_start..row_start + cell_len];
        let rel = row_slice.partition_point(|candidate| *candidate < position);
        (row_slice.get(rel) == Some(&position)).then_some(row_start + rel)
    }

    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn max_viewport_top(&self, height: usize) -> usize {
        self.row_count().saturating_sub(height.max(1))
    }

    pub(crate) fn max_viewport_left(&self, width: u16) -> u16 {
        self.rows
            .iter()
            .map(|row| row.end)
            .max()
            .unwrap_or(0)
            .max(1)
            .saturating_sub(width.max(1))
    }

    pub(crate) fn clamp(&self, mut position: HistoryPosition) -> HistoryPosition {
        position.row = position.row.min(self.row_count().saturating_sub(1));
        position.col = self.clamp_col(position.row, position.col);
        position
    }

    fn clamp_col(&self, row: usize, col: u16) -> u16 {
        let last = self.line_last_col(row);
        let mut col = col.min(last);
        while col > 0
            && self
                .cell(row, col)
                .is_some_and(|cell| cell.wide_continuation)
        {
            col -= 1;
        }
        col
    }

    pub(crate) fn line_last_col(&self, row: usize) -> u16 {
        self.rows
            .get(row)
            .map_or(0, |row| row.end.saturating_sub(1))
    }

    pub(crate) fn line_first_nonblank(&self, row: usize) -> u16 {
        let Some(row) = self.rows.get(row) else {
            return 0;
        };
        row.cells
            .iter()
            .take(usize::from(row.end))
            .position(|cell| !cell.text.chars().all(char::is_whitespace) && !cell.text.is_empty())
            .unwrap_or(0) as u16
    }

    pub(crate) fn line_text(&self, row: usize) -> String {
        self.read_range(row, 0..self.line_end(row), 0..0).0
    }

    pub(crate) fn capture_cols(&self) -> u16 {
        self.capture_cols
    }

    pub(crate) fn line_end(&self, row: usize) -> u16 {
        self.rows.get(row).map_or(0, |row| row.end)
    }

    pub(crate) fn is_wrapped_row(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|row| row.wrapped)
    }

    pub(crate) fn visit_row_cells(
        &self,
        row: usize,
        mut visit: impl FnMut(u16, &str, bool),
    ) -> u16 {
        let Some(source) = self.rows.get(row) else {
            return 0;
        };
        for (col, cell) in source
            .cells
            .iter()
            .take(usize::from(source.end))
            .enumerate()
        {
            visit(col as u16, cell.text.as_ref(), cell.wide_continuation);
        }
        source.end
    }

    pub(crate) fn read_trimmed_range(
        &self,
        row: usize,
        start: u16,
        end: u16,
    ) -> (String, Vec<Range<usize>>) {
        let (text, mut links) = self.read_range(row, start..end, 0..0);
        let trimmed = crate::terminal::trim_linked_text(&text, &mut links);
        (trimmed.to_owned(), links)
    }

    fn read_range(
        &self,
        row: usize,
        read: Range<u16>,
        continued: Range<u16>,
    ) -> (String, Vec<Range<usize>>) {
        let Some(source) = self.rows.get(row) else {
            return (String::new(), Vec::new());
        };
        let mut text = String::new();
        let mut links = LinkSpans::default();
        for (col, cell) in source
            .cells
            .iter()
            .enumerate()
            .take(usize::from(read.end))
            .skip(usize::from(read.start))
        {
            if cell.wide_continuation {
                continue;
            }
            let grapheme = if cell.text.is_empty() {
                " "
            } else {
                &cell.text
            };
            links.visit(
                text.len(),
                grapheme,
                cell.hyperlink
                    .as_deref()
                    .filter(|_| !continued.contains(&(col as u16))),
            );
            text.push_str(grapheme);
        }
        (text, links.spans)
    }

    pub(crate) fn first_text_col(&self, row: usize, start: u16, end: u16) -> Option<u16> {
        let source = self.rows.get(row)?;
        (start.min(self.capture_cols)..end.min(self.capture_cols)).find(|col| {
            source.cells.get(usize::from(*col)).is_some_and(|cell| {
                !cell.wide_continuation
                    && !cell.text.is_empty()
                    && !cell.text.chars().all(char::is_whitespace)
            })
        })
    }

    pub(crate) fn cell_text(&self, position: HistoryPosition) -> &str {
        self.cell(position.row, position.col)
            .map_or("", |cell| cell.text.as_ref())
    }

    fn review_link(&self, position: HistoryPosition) -> Option<&str> {
        let cell = self.cell(position.row, position.col)?;
        let lead = if cell.wide_continuation {
            self.cell(position.row, position.col.checked_sub(1)?)?
        } else {
            cell
        };
        lead.hyperlink.as_deref()
    }

    pub(crate) fn left_review_link(
        &self,
        previous: HistoryPosition,
        current: HistoryPosition,
    ) -> bool {
        self.review_link(previous).is_some() && self.review_link(current).is_none()
    }

    fn continued_link(
        &self,
        previous: Option<HistoryPosition>,
        current: HistoryPosition,
        read: Range<u16>,
    ) -> Range<u16> {
        crate::terminal::continued_link(
            previous,
            current,
            read,
            self.capture_cols,
            |row, col| self.review_link(HistoryPosition { row, col }),
            |row| self.is_wrapped_row(row),
        )
    }

    fn cursor_word_readback(
        &self,
        previous: HistoryPosition,
        current: HistoryPosition,
        range: Range<u16>,
    ) -> (String, Vec<Range<usize>>) {
        let continued = self.continued_link(Some(previous), current, range.clone());
        let (text, mut links) = self.read_range(current.row, range, continued);
        let trimmed = crate::terminal::trim_linked_text(&text, &mut links);
        (trimmed.to_owned(), links)
    }

    /// Describe the destination from document coordinates, independently of
    /// scrolling, clipping, or the physical width of a Unicode grapheme.
    pub(crate) fn cursor_feedback(
        &self,
        previous: Option<HistoryPosition>,
        current: HistoryPosition,
    ) -> crate::application_accessibility::ApplicationAccessibilitySpeech {
        use crate::application_accessibility::ApplicationAccessibilitySpeech;
        if previous.is_none_or(|previous| previous.row != current.row) {
            let range = 0..self.line_end(current.row);
            let continued = self.continued_link(previous, current, range.clone());
            let (line, mut links) = self.read_range(current.row, range, continued);
            let blank = line.trim().is_empty();
            return ApplicationAccessibilitySpeech {
                text: if blank {
                    crate::terminal::trim_linked_text(&line, &mut links);
                    "blank".into()
                } else {
                    line
                },
                indentation: Some(self.line_first_nonblank(current.row)),
                links,
                cue: blank.then_some(crate::speech::protocol::SoundCue::Blank),
            };
        }
        let previous = previous.unwrap();
        let distance = self.rows.get(current.row).map_or(0, |row| {
            row.cells
                .iter()
                .skip(usize::from(previous.col.min(current.col)))
                .take(usize::from(previous.col.abs_diff(current.col)))
                .filter(|cell| !cell.wide_continuation)
                .count()
        });
        let (text, links, cue) = if distance > 1
            && let Some((start, end)) = self.keyword_bounds(current)
            && Some(start) != self.keyword_bounds(previous).map(|bounds| bounds.0)
        {
            let (text, links) = self.cursor_word_readback(previous, current, start..end);
            (text, links, None)
        } else {
            use crate::speech::protocol::SoundCue;
            let text = self.cell_text(current);
            let (spoken, cue) = match text {
                " " => ("space", None),
                "\t" => ("tab", None),
                text if text.chars().all(char::is_whitespace) => {
                    (SoundCue::Blank.spoken_label(), Some(SoundCue::Blank))
                }
                text => (text, None),
            };
            let mut links = LinkSpans::default();
            links.visit(
                0,
                text,
                self.cell(current.row, current.col)
                    .and_then(|cell| cell.hyperlink.as_deref())
                    .filter(|_| {
                        self.continued_link(Some(previous), current, current.col..current.col + 1)
                            .is_empty()
                    }),
            );
            if spoken != text {
                crate::terminal::trim_linked_text(text, &mut links.spans);
            }
            (spoken.into(), links.spans, cue)
        };
        ApplicationAccessibilitySpeech {
            text,
            indentation: None,
            links,
            cue,
        }
    }

    pub(crate) fn search_feedback(
        &self,
        previous: HistoryPosition,
        current: HistoryPosition,
    ) -> crate::application_accessibility::ApplicationAccessibilitySpeech {
        if previous.row != current.row {
            return self.cursor_feedback(Some(previous), current);
        }
        let mut feedback = self.cursor_feedback(Some(previous), current);
        if let Some((start, end)) = self.keyword_bounds(current) {
            (feedback.text, feedback.links) =
                self.cursor_word_readback(previous, current, start..end);
            feedback.cue = None;
        }
        feedback
    }

    pub(crate) fn link_exit_word_readback(
        &self,
        current: HistoryPosition,
        style: WordStyle,
    ) -> (String, Vec<Range<usize>>) {
        let cells = &self.positions;
        let Ok(index) = cells.binary_search(&current) else {
            return (self.cell_text(current).into(), Vec::new());
        };
        if self.word_class(current, style) == 0 {
            return (self.cell_text(current).into(), Vec::new());
        }
        let mut first = index;
        let mut last = index;
        while first > 0 && self.same_word(cells[first - 1], cells[first], style) {
            first -= 1;
        }
        while last + 1 < cells.len() && self.same_word(cells[last], cells[last + 1], style) {
            last += 1;
        }
        let mut text = String::new();
        let mut links = LinkSpans::default();
        for &position in &cells[first..=last] {
            let grapheme = self.cell_text(position);
            links.visit(text.len(), grapheme, self.review_link(position));
            text.push_str(grapheme);
        }
        (text, links.spans)
    }

    fn keyword_bounds(&self, position: HistoryPosition) -> Option<(u16, u16)> {
        if self.word_class(position, WordStyle::Word) != 1 {
            return None;
        }
        let row = self.rows.get(position.row)?;
        let mut start = position.col;
        while start > 0 {
            let col = start - 1;
            if !row.cells[usize::from(col)].wide_continuation
                && self.word_class(
                    HistoryPosition {
                        row: position.row,
                        col,
                    },
                    WordStyle::Word,
                ) != 1
            {
                break;
            }
            start = col;
        }
        let mut end = position.col + 1;
        while end < row.end {
            if !row.cells[usize::from(end)].wide_continuation
                && self.word_class(
                    HistoryPosition {
                        row: position.row,
                        col: end,
                    },
                    WordStyle::Word,
                ) != 1
            {
                break;
            }
            end += 1;
        }
        Some((start, end))
    }

    fn cell(&self, row: usize, col: u16) -> Option<&Cell> {
        self.rows.get(row)?.cells.get(usize::from(col))
    }

    pub(crate) fn move_horizontal(
        &self,
        mut position: HistoryPosition,
        forward: bool,
        count: usize,
    ) -> Option<HistoryPosition> {
        let original = position;
        for _ in 0..count {
            if forward {
                let last = self.line_last_col(position.row);
                if position.col >= last {
                    break;
                }
                let mut next = position.col + 1;
                while next <= last
                    && self
                        .cell(position.row, next)
                        .is_some_and(|cell| cell.wide_continuation)
                {
                    next += 1;
                }
                if next > last {
                    break;
                }
                position.col = next;
            } else {
                if position.col == 0 {
                    break;
                }
                position.col -= 1;
                while position.col > 0
                    && self
                        .cell(position.row, position.col)
                        .is_some_and(|cell| cell.wide_continuation)
                {
                    position.col -= 1;
                }
            }
        }
        (position != original).then_some(position)
    }

    pub(crate) fn move_vertical(
        &self,
        position: HistoryPosition,
        down: bool,
        count: usize,
    ) -> Option<HistoryPosition> {
        let row = if down {
            position
                .row
                .saturating_add(count)
                .min(self.row_count().saturating_sub(1))
        } else {
            position.row.saturating_sub(count)
        };
        (row != position.row).then(|| HistoryPosition {
            row,
            col: self.clamp_col(row, position.col),
        })
    }

    pub(crate) fn move_word(
        &self,
        mut position: HistoryPosition,
        movement: WordMove,
        style: WordStyle,
        count: usize,
    ) -> Option<HistoryPosition> {
        let original = position;
        for _ in 0..count {
            position = match movement {
                WordMove::ForwardStart => self.next_word_start(position, style)?,
                WordMove::BackwardStart => self.previous_word_start(position, style)?,
                WordMove::ForwardEnd => self.next_word_end(position, style)?,
            };
        }
        (position != original).then_some(position)
    }

    fn next_word_start(
        &self,
        position: HistoryPosition,
        style: WordStyle,
    ) -> Option<HistoryPosition> {
        let cells = &self.positions;
        let index = cells.binary_search(&position).ok()?;
        let mut i = index + 1;
        while i < cells.len() && self.same_word(cells[i - 1], cells[i], style) {
            i += 1;
        }
        while i < cells.len() && self.word_class(cells[i], style) == 0 {
            i += 1;
        }
        cells.get(i).copied()
    }

    fn previous_word_start(
        &self,
        position: HistoryPosition,
        style: WordStyle,
    ) -> Option<HistoryPosition> {
        let cells = &self.positions;
        let index = cells.binary_search(&position).ok()?;
        let mut i = index.checked_sub(1)?;
        while i > 0 && self.word_class(cells[i], style) == 0 {
            i -= 1;
        }
        let class = self.word_class(cells[i], style);
        while i > 0
            && self.word_class(cells[i - 1], style) == class
            && self.same_logical_line(cells[i - 1], cells[i])
        {
            i -= 1;
        }
        Some(cells[i])
    }

    fn next_word_end(
        &self,
        position: HistoryPosition,
        style: WordStyle,
    ) -> Option<HistoryPosition> {
        let cells = &self.positions;
        let index = cells.binary_search(&position).ok()?;
        let mut i = index + 1;
        while i < cells.len() && self.word_class(cells[i], style) == 0 {
            i += 1;
        }
        let class = self.word_class(*cells.get(i)?, style);
        while i + 1 < cells.len()
            && self.word_class(cells[i + 1], style) == class
            && self.same_logical_line(cells[i], cells[i + 1])
        {
            i += 1;
        }
        cells.get(i).copied()
    }

    fn word_class(&self, position: HistoryPosition, style: WordStyle) -> u8 {
        let text = self.cell_text(position);
        let Some(ch) = text.chars().next() else {
            return 0;
        };
        if ch.is_whitespace() {
            0
        } else if style == WordStyle::BigWord || is_keyword_character(ch) {
            1
        } else {
            2
        }
    }

    fn same_word(&self, left: HistoryPosition, right: HistoryPosition, style: WordStyle) -> bool {
        self.same_logical_line(left, right)
            && self.word_class(left, style) == self.word_class(right, style)
    }

    fn same_logical_line(&self, left: HistoryPosition, right: HistoryPosition) -> bool {
        left.row == right.row
            || (left.row.saturating_add(1) == right.row
                && self.rows.get(left.row).is_some_and(|row| row.wrapped))
    }

    pub(crate) fn find_character(
        &self,
        position: HistoryPosition,
        target: char,
        forward: bool,
        till: bool,
        count: usize,
    ) -> Option<HistoryPosition> {
        let range = self.logical_line_range(position.row);
        let mut matches = Vec::new();
        for row in range {
            let end = self.rows[row].end;
            for col in 0..end {
                let candidate = HistoryPosition { row, col };
                if self.cell_text(candidate).starts_with(target)
                    && if forward {
                        candidate > position
                    } else {
                        candidate < position
                    }
                {
                    matches.push(candidate);
                }
            }
        }
        if !forward {
            matches.reverse();
        }
        let mut found = *matches.get(count.saturating_sub(1))?;
        if till {
            found = self.adjacent(found, !forward)?;
        }
        (found != position).then_some(found)
    }

    pub(crate) fn matching_brace(&self, position: HistoryPosition) -> Option<HistoryPosition> {
        let line = self.logical_line_range(position.row);
        let mut start = None;
        'outer: for row in line {
            let first_col = if row == position.row { position.col } else { 0 };
            for col in first_col..self.rows[row].end {
                let candidate = HistoryPosition { row, col };
                if matches!(
                    self.cell_char(candidate),
                    Some('(' | ')' | '[' | ']' | '{' | '}')
                ) {
                    start = Some(candidate);
                    break 'outer;
                }
            }
        }
        let start = start?;
        let ch = self.cell_char(start)?;
        let (mate, forward) = match ch {
            '(' => (')', true),
            '[' => (']', true),
            '{' => ('}', true),
            ')' => ('(', false),
            ']' => ('[', false),
            '}' => ('{', false),
            _ => return None,
        };
        let positions = &self.positions;
        let start_index = positions.binary_search(&start).ok()?;
        let mut depth = 0usize;
        if forward {
            for &candidate in &positions[start_index + 1..] {
                match self.cell_char(candidate) {
                    Some(value) if value == ch => depth += 1,
                    Some(value) if value == mate && depth == 0 => return Some(candidate),
                    Some(value) if value == mate => depth -= 1,
                    _ => {}
                }
            }
        } else {
            for &candidate in positions[..start_index].iter().rev() {
                match self.cell_char(candidate) {
                    Some(value) if value == ch => depth += 1,
                    Some(value) if value == mate && depth == 0 => return Some(candidate),
                    Some(value) if value == mate => depth -= 1,
                    _ => {}
                }
            }
        }
        None
    }

    fn cell_char(&self, position: HistoryPosition) -> Option<char> {
        self.cell_text(position).chars().next()
    }

    fn logical_line_range(&self, row: usize) -> Range<usize> {
        let mut start = row.min(self.row_count().saturating_sub(1));
        while start > 0 && self.rows[start - 1].wrapped {
            start -= 1;
        }
        let mut end = row.saturating_add(1).min(self.row_count());
        while end < self.row_count() && self.rows[end - 1].wrapped {
            end += 1;
        }
        start..end
    }

    pub(crate) fn adjacent(
        &self,
        position: HistoryPosition,
        forward: bool,
    ) -> Option<HistoryPosition> {
        let positions = &self.positions;
        let index = positions.binary_search(&position).ok()?;
        if forward {
            positions.get(index + 1).copied()
        } else {
            index.checked_sub(1).and_then(|i| positions.get(i).copied())
        }
    }

    pub(crate) fn prompt(
        &self,
        position: HistoryPosition,
        forward: bool,
        count: usize,
    ) -> Option<HistoryPosition> {
        let mut positions = self
            .marks
            .iter()
            .filter(|mark| {
                mark.alternate_screen == self.alternate_screen
                    && matches!(mark.kind, Osc133Kind::PromptStart)
            })
            .map(|mark| mark.position)
            .filter(|candidate| {
                if forward {
                    *candidate > position
                } else {
                    *candidate < position
                }
            })
            .collect::<Vec<_>>();
        if !forward {
            positions.reverse();
        }
        positions
            .get(count.saturating_sub(1))
            .copied()
            .map(|p| self.clamp(p))
    }

    /// Select a keyword under/after the cursor on this logical line, falling
    /// back to the nonblank word under/after it when no keyword remains.
    pub(crate) fn word_search(&self, position: HistoryPosition, whole: bool) -> Option<WordSearch> {
        let position = self.clamp(position);
        let line = self.logical_line_range(position.row);
        let start = self.positions.partition_point(|p| p.row < line.start);
        let end = start + self.positions[start..].partition_point(|p| p.row < line.end);
        let cells = &self.positions[start..end];
        let current = cells.partition_point(|p| *p < position);
        if current >= cells.len() {
            return None;
        }
        let keyword =
            (current..cells.len()).find(|&i| self.word_class(cells[i], WordStyle::Word) == 1);
        let (index, style) = if let Some(index) = keyword {
            (index, WordStyle::Word)
        } else {
            (
                (current..cells.len())
                    .find(|&i| self.word_class(cells[i], WordStyle::BigWord) != 0)?,
                WordStyle::BigWord,
            )
        };
        let mut first = index;
        let mut last = index;
        while first > 0 && self.word_class(cells[first - 1], style) == 1 {
            first -= 1;
        }
        while last + 1 < cells.len() && self.word_class(cells[last + 1], style) == 1 {
            last += 1;
        }
        let text: String = cells[first..=last]
            .iter()
            .map(|p| self.cell_text(*p))
            .collect();
        Some(WordSearch {
            query: regex::escape(&text),
            origin: cells[first],
            mode: SearchMode::Word {
                whole_keyword: whole && keyword.is_some(),
            },
        })
    }

    #[cfg(test)]
    pub(crate) fn search(
        &self,
        query: &str,
        position: HistoryPosition,
        direction: SearchDirection,
        count: usize,
    ) -> Result<SearchMatch, SearchFailure> {
        self.search_with_mode(query, position, direction, count, SearchMode::Regex)
    }

    pub(crate) fn search_with_mode(
        &self,
        query: &str,
        position: HistoryPosition,
        direction: SearchDirection,
        count: usize,
        mode: SearchMode,
    ) -> Result<SearchMatch, SearchFailure> {
        let regex = RegexBuilder::new(query)
            .multi_line(true)
            .build()
            .map_err(|_| SearchFailure::InvalidPattern)?;
        // Literal word matches cannot split a displayed grapheme. Whole-word
        // boundaries use the same alphanumeric/underscore classification as
        // Review movement, rather than the regex engine's broader Unicode \w.
        let matches: Vec<_> = match mode {
            SearchMode::Regex => regex
                .find_iter(&self.flat_text)
                .filter_map(|found| self.position_for_offset(found.start()))
                .collect(),
            SearchMode::Word { whole_keyword } => {
                WordMatchIter::new(&self.flat_text, &regex, whole_keyword)
                    .filter_map(|found| self.position_for_offset(found.start()))
                    .collect()
            }
        };
        if matches.is_empty() {
            return Err(SearchFailure::NotFound);
        }
        let steps = count.max(1) - 1;
        let total = matches.len();
        // Newlines map to the start of their row, so regex offset order is
        // not necessarily cursor-position order. Partition by direction
        // without binary-searching the mapped positions.
        let mut ahead = Vec::new();
        let mut behind = Vec::new();
        let indices: Box<dyn Iterator<Item = usize>> = match direction {
            SearchDirection::Forward => Box::new(0..total),
            SearchDirection::Backward => Box::new((0..total).rev()),
        };
        for index in indices {
            let is_ahead = match direction {
                SearchDirection::Forward => matches[index] > position,
                SearchDirection::Backward => matches[index] < position,
            };
            if is_ahead {
                ahead.push(index);
            } else {
                behind.push(index);
            }
        }
        let wrapped = steps >= ahead.len();
        let index = ahead
            .into_iter()
            .chain(behind)
            .nth(steps % total)
            .expect("nonempty search matches");
        Ok(SearchMatch {
            position: matches[index],
            ordinal: index + 1,
            total,
            wrapped,
        })
    }

    fn build_search_text(&mut self) {
        self.flat_text.clear();
        self.flat_positions.clear();
        self.positions.clear();
        for (row_index, row) in self.rows.iter_mut().enumerate() {
            let addressable_end = row.end.max(1);
            for col in 0..addressable_end {
                if !row.cells[usize::from(col)].wide_continuation {
                    self.positions.push(HistoryPosition {
                        row: row_index,
                        col,
                    });
                }
            }
            for col in 0..row.end {
                let cell = &row.cells[usize::from(col)];
                if cell.wide_continuation {
                    continue;
                }
                let text = if cell.text.is_empty() {
                    " "
                } else {
                    cell.text.as_ref()
                };
                self.flat_text.push_str(text);
                self.flat_positions.extend(std::iter::repeat_n(
                    HistoryPosition {
                        row: row_index,
                        col,
                    },
                    text.len(),
                ));
            }
            if !row.wrapped {
                self.flat_text.push('\n');
                self.flat_positions.push(HistoryPosition {
                    row: row_index,
                    col: 0,
                });
            }
        }
    }

    fn position_for_offset(&self, offset: usize) -> Option<HistoryPosition> {
        self.flat_positions.get(offset).copied().or_else(|| {
            self.rows.last().map(|_| {
                self.clamp(HistoryPosition {
                    row: self.row_count().saturating_sub(1),
                    col: 0,
                })
            })
        })
    }

    pub(crate) fn yank_range(
        &self,
        first: HistoryPosition,
        last: HistoryPosition,
        linewise: bool,
    ) -> Option<String> {
        let (mut first, mut last) = if first <= last {
            (first, last)
        } else {
            (last, first)
        };
        if linewise {
            first.col = 0;
            last.col = self.line_last_col(last.row);
        }
        let mut text = String::new();
        for (offset, row) in self.rows[first.row..=last.row].iter().enumerate() {
            let row_index = first.row + offset;
            let start = if row_index == first.row { first.col } else { 0 };
            let end = if row_index == last.row {
                last.col.saturating_add(1)
            } else {
                row.end
            };
            for col in start..end.min(row.end) {
                let cell = &row.cells[usize::from(col)];
                if cell.wide_continuation {
                    continue;
                }
                if cell.text.is_empty() {
                    text.push(' ');
                } else {
                    text.push_str(&cell.text);
                }
            }
            while text.ends_with(' ') && (linewise || row_index != last.row) {
                text.pop();
            }
            if row_index != last.row && !row.wrapped {
                text.push('\n');
            }
        }
        if linewise {
            text.push('\n');
        }
        (!text.is_empty()).then_some(text)
    }

    pub(crate) fn inner_word_range(
        &self,
        position: HistoryPosition,
        style: WordStyle,
        around: bool,
        count: usize,
    ) -> Option<(HistoryPosition, HistoryPosition)> {
        let positions = &self.positions;
        let mut index = positions.binary_search(&position).ok()?;
        if self.word_class(positions[index], style) == 0 {
            while index < positions.len() && self.word_class(positions[index], style) == 0 {
                index += 1;
            }
        }
        let class = self.word_class(*positions.get(index)?, style);
        if class == 0 {
            return None;
        }
        let mut start = index;
        while start > 0
            && self.word_class(positions[start - 1], style) == class
            && self.same_logical_line(positions[start - 1], positions[start])
        {
            start -= 1;
        }
        let mut end = index;
        for word_index in 0..count {
            while end + 1 < positions.len()
                && self.word_class(positions[end + 1], style) == class
                && self.same_logical_line(positions[end], positions[end + 1])
            {
                end += 1;
            }
            if word_index + 1 < count {
                let mut next = end + 1;
                while next < positions.len() && self.word_class(positions[next], style) == 0 {
                    next += 1;
                }
                if next >= positions.len() {
                    break;
                }
                end = next;
            }
        }
        if around {
            let mut trailing = end + 1;
            while trailing < positions.len() && self.word_class(positions[trailing], style) == 0 {
                end = trailing;
                trailing += 1;
            }
            if end == index {
                while start > 0 && self.word_class(positions[start - 1], style) == 0 {
                    start -= 1;
                }
            }
        }
        Some((positions[start], positions[end]))
    }

    pub(crate) fn previous_position(&self, position: HistoryPosition) -> Option<HistoryPosition> {
        let index = self.positions.binary_search(&position).ok()?;
        index
            .checked_sub(1)
            .and_then(|index| self.positions.get(index).copied())
    }

    pub(crate) fn formatted_row(&self, absolute_row: usize, first_col: u16, width: u16) -> Vec<u8> {
        let Some(row) = self.rows.get(absolute_row) else {
            return Vec::new();
        };
        let mut bytes = Vec::new();
        let mut style = Style::default();
        for (index, cell) in row
            .cells
            .iter()
            .enumerate()
            .skip(usize::from(first_col.min(self.capture_cols)))
            .take(usize::from(
                width.min(self.capture_cols.saturating_sub(first_col)),
            ))
        {
            if cell.wide_continuation {
                // If a horizontal viewport begins on the trailing half of a
                // wide cell, keep the remaining columns aligned.
                if index == usize::from(first_col) {
                    bytes.push(b' ');
                }
                continue;
            }
            if cell.style != style {
                write_style(&mut bytes, &cell.style);
                style = cell.style.clone();
            }
            if cell.text.is_empty() {
                bytes.push(b' ');
            } else {
                bytes.extend_from_slice(cell.text.as_bytes());
            }
        }
        bytes
    }
}

fn write_style(bytes: &mut Vec<u8>, style: &Style) {
    bytes.extend_from_slice(b"\x1B[0");
    if style.bold {
        bytes.extend_from_slice(b";1");
    }
    if style.dim {
        bytes.extend_from_slice(b";2");
    }
    if style.italic {
        bytes.extend_from_slice(b";3");
    }
    if style.underline != crate::terminal::UnderlineStyle::None {
        bytes.extend_from_slice(b";4");
    }
    if style.inverse {
        bytes.extend_from_slice(b";7");
    }
    write_color(bytes, style.foreground, true);
    write_color(bytes, style.background, false);
    bytes.push(b'm');
}

fn row_from_snapshot_mut(row: &mut crate::terminal::Row, capture_cols: u16) -> Row {
    let wrapped = row.wrapped;
    if let Some(cells) = Arc::get_mut(&mut row.cells) {
        build_snapshot_row(capture_cols, wrapped, |col| {
            cells.get_mut(col).map(|cell| {
                (
                    std::mem::take(&mut cell.grapheme),
                    cell.is_wide_continuation(),
                    cell.hyperlink.take(),
                    cell.style.clone(),
                )
            })
        })
    } else {
        row_from_shared_snapshot(row, capture_cols)
    }
}

fn row_from_shared_snapshot(row: &crate::terminal::Row, capture_cols: u16) -> Row {
    build_snapshot_row(capture_cols, row.wrapped, |col| {
        row.cells.get(col).map(|cell| {
            (
                cell.grapheme.clone(),
                cell.is_wide_continuation(),
                cell.hyperlink.clone(),
                cell.style.clone(),
            )
        })
    })
}

fn build_snapshot_row(
    capture_cols: u16,
    wrapped: bool,
    mut next_cell: impl FnMut(usize) -> Option<(Cow<'static, str>, bool, Option<String>, Style)>,
) -> Row {
    let mut cells = Vec::with_capacity(usize::from(capture_cols));
    let mut end = 0;
    for col in 0..capture_cols {
        let (text, wide_continuation, hyperlink, style) = next_cell(usize::from(col))
            .unwrap_or_else(|| (Cow::Borrowed(""), false, None, Style::default()));
        if !text.is_empty() || wide_continuation {
            end = col.saturating_add(1);
        }
        cells.push(Cell {
            text,
            wide_continuation,
            style,
            hyperlink,
        });
    }
    if wrapped {
        end = capture_cols;
    }
    Row {
        cells,
        wrapped,
        end,
    }
}

#[derive(Debug, Eq, PartialEq)]
struct GraphemeBoundary {
    at_boundary: bool,
    prev_is_keyword: bool,
    cur_is_keyword: bool,
    next_boundary: Option<usize>,
}

struct WordMatchIter<'a> {
    text: &'a str,
    regex: &'a Regex,
    whole_keyword: bool,
    offset: Option<usize>,
    boundaries: GraphemeBoundaryCursor<'a>,
}

impl<'a> WordMatchIter<'a> {
    fn new(text: &'a str, regex: &'a Regex, whole_keyword: bool) -> Self {
        Self {
            text,
            regex,
            whole_keyword,
            offset: Some(0),
            boundaries: GraphemeBoundaryCursor::new(text),
        }
    }
}

impl<'a> Iterator for WordMatchIter<'a> {
    type Item = regex::Match<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let found = self.regex.find_at(self.text, self.offset?)?;
            let start = self.boundaries.inspect(found.start());
            // A rejected partial-grapheme match must not hide a later
            // overlapping match that begins at a complete grapheme.
            self.offset = start.next_boundary;
            if !start.at_boundary || (self.whole_keyword && start.prev_is_keyword) {
                continue;
            }
            let end = self.boundaries.inspect(found.end());
            if !end.at_boundary || (self.whole_keyword && end.cur_is_keyword) {
                continue;
            }
            return Some(found);
        }
    }
}

struct GraphemeBoundaryCursor<'a> {
    text: &'a str,
    cached_line: Option<(usize, usize)>,
    graphemes: Vec<(usize, bool)>,
    #[cfg(test)]
    line_builds: usize,
}

impl<'a> GraphemeBoundaryCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            cached_line: None,
            graphemes: Vec::new(),
            #[cfg(test)]
            line_builds: 0,
        }
    }

    fn inspect(&mut self, pos: usize) -> GraphemeBoundary {
        if let Some(boundary) = self.inspect_ascii_fast(pos) {
            return boundary;
        }
        self.inspect_cached_line(pos)
    }

    fn inspect_ascii_fast(&self, pos: usize) -> Option<GraphemeBoundary> {
        let bytes = self.text.as_bytes();
        if pos == bytes.len() {
            return Some(GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: prev_ascii_is_keyword(bytes, pos)?,
                cur_is_keyword: false,
                next_boundary: None,
            });
        }
        let cur = bytes[pos];
        if cur == b'\n' {
            return Some(GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: prev_ascii_is_keyword(bytes, pos)?,
                cur_is_keyword: false,
                next_boundary: Some(pos + 1),
            });
        }
        if !cur.is_ascii() || cur == b'\r' {
            return None;
        }
        if pos + 1 < bytes.len() && !bytes[pos + 1].is_ascii() {
            return None;
        }
        let prev_is_keyword = prev_ascii_is_keyword(bytes, pos)?;
        Some(GraphemeBoundary {
            at_boundary: true,
            prev_is_keyword,
            cur_is_keyword: is_keyword_character(cur as char),
            next_boundary: Some(pos + 1),
        })
    }

    fn inspect_cached_line(&mut self, pos: usize) -> GraphemeBoundary {
        let (line_start, line_end) = self.ensure_line(pos);
        if pos == self.text.len() {
            return GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: self.prev_cached_line_is_keyword(pos),
                cur_is_keyword: false,
                next_boundary: None,
            };
        }
        if self.text.as_bytes()[pos] == b'\n' {
            return GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: self.prev_cached_line_is_keyword(pos),
                cur_is_keyword: false,
                next_boundary: Some(pos + 1),
            };
        }
        debug_assert!(line_start <= pos && pos < line_end);
        match self
            .graphemes
            .binary_search_by_key(&pos, |&(start, _)| start)
        {
            Ok(index) => GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: index > 0 && self.graphemes[index - 1].1,
                cur_is_keyword: self.graphemes[index].1,
                next_boundary: Some(
                    self.graphemes
                        .get(index + 1)
                        .map_or(line_end, |&(next_start, _)| next_start),
                ),
            },
            Err(next_index) => GraphemeBoundary {
                at_boundary: false,
                prev_is_keyword: false,
                cur_is_keyword: false,
                next_boundary: Some(
                    self.graphemes
                        .get(next_index)
                        .map_or(line_end, |&(next_start, _)| next_start),
                ),
            },
        }
    }

    fn prev_cached_line_is_keyword(&self, pos: usize) -> bool {
        if pos == 0 || self.text.as_bytes()[pos - 1] == b'\n' {
            return false;
        }
        self.graphemes.last().is_some_and(|&(_, is_kw)| is_kw)
    }

    fn ensure_line(&mut self, pos: usize) -> (usize, usize) {
        if let Some((line_start, line_end)) = self.cached_line
            && line_start <= pos
            && pos <= line_end
        {
            return (line_start, line_end);
        }
        let line_start = self.text[..pos].rfind('\n').map_or(0, |index| index + 1);
        let line_end = self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |index| pos + index);
        self.graphemes.clear();
        for (g_start, g_text) in self.text[line_start..line_end].grapheme_indices(true) {
            self.graphemes.push((
                line_start + g_start,
                g_text.chars().next().is_some_and(is_keyword_character),
            ));
        }
        self.cached_line = Some((line_start, line_end));
        #[cfg(test)]
        {
            self.line_builds += 1;
        }
        (line_start, line_end)
    }
}

fn prev_ascii_is_keyword(bytes: &[u8], pos: usize) -> Option<bool> {
    if pos == 0 || bytes[pos - 1] == b'\n' {
        return Some(false);
    }
    let prev = bytes[pos - 1];
    // Reject non-ASCII preceding neighbors (including `Prepend` + ASCII),
    // because the preceding grapheme's leading code point determines keyword class.
    if prev.is_ascii() && prev != b'\r' && (pos == 1 || bytes[pos - 2].is_ascii()) {
        return Some(is_keyword_character(prev as char));
    }
    None
}

fn write_color(bytes: &mut Vec<u8>, color: Color, foreground: bool) {
    let code = if foreground { 38 } else { 48 };
    match color {
        Color::Default => {}
        Color::Indexed(index) => {
            let _ = write!(bytes, ";{code};5;{index}");
        }
        Color::Rgb(red, green, blue) => {
            let _ = write!(bytes, ";{code};2;{red};{green};{blue}");
        }
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn frozen_osc8_links_override_label_text_and_remain_copyable() {
        let mut source = View::new(3, 40);
        source.process_changes(b"\x1b]8;;custom:destination\x07https://example.test\x1b]8;;\x07");
        let document = ReviewDocument::capture(&mut source).0;
        source.process_changes(b"\r\x1b[2Kreplacement");
        assert_eq!(
            document
                .link_at(HistoryPosition { row: 0, col: 4 })
                .as_deref(),
            Some("custom:destination")
        );
        assert_eq!(document.link_at(HistoryPosition { row: 0, col: 25 }), None);
    }

    #[test]
    fn plain_urls_join_soft_wraps_but_not_hard_newlines() {
        let document = ReviewDocument::from_text(4, 12, b"https://example.test/path");
        assert_eq!(
            document
                .link_at(HistoryPosition { row: 1, col: 3 })
                .as_deref(),
            Some("https://example.test/path")
        );
        let document = ReviewDocument::from_text(4, 40, b"https://example.test\r\n/path");
        assert_eq!(
            document
                .link_at(HistoryPosition { row: 0, col: 4 })
                .as_deref(),
            Some("https://example.test")
        );
        assert_eq!(document.link_at(HistoryPosition { row: 1, col: 2 }), None);
    }

    #[test]
    fn wide_link_labels_resolve_at_both_columns_and_in_history() {
        let document = ReviewDocument::from_text(
            2,
            20,
            "\x1b]8;;https://example.test\x07界\x1b]8;;\x07\r\nx\r\ny".as_bytes(),
        );
        for col in [0, 1] {
            assert_eq!(
                document.link_at(HistoryPosition { row: 0, col }).as_deref(),
                Some("https://example.test")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ReviewDocument, SearchDirection, WordMove, WordStyle};
    use crate::{terminal::HistoryPosition, view::View};

    fn pos(row: usize, col: u16) -> HistoryPosition {
        HistoryPosition { row, col }
    }

    #[test]
    fn word_exit_readback_includes_the_linked_suffix_across_a_soft_wrap() {
        let doc = ReviewDocument::from_text(3, 8, b"\x1b]8;;https://example.invalid\x1b\\link\x1b]8;;\x1b\\ abc\x1b]8;;https://example.invalid\x1b\\def\x1b]8;;\x1b\\ end");
        let destination = pos(0, 5);
        assert!(doc.left_review_link(pos(0, 0), destination));
        let (text, links) = doc.link_exit_word_readback(destination, super::WordStyle::Word);
        let suffix = 3..6;
        assert_eq!(text, "abcdef");
        assert_eq!(links, std::slice::from_ref(&suffix));
    }

    #[test]
    fn cursor_links_follow_contiguous_runs_across_words_and_soft_wraps() {
        let doc = ReviewDocument::from_text(4, 6, b".\x1b]8;;https://example.invalid\x1b\\ab cdef\x1b]8;;\x1b\\.\x1b]8;;https://example.invalid\x1b\\gh\x1b]8;;\x1b\\");
        let spans = |from, to| doc.cursor_feedback(Some(from), to).links;
        assert!(!spans(pos(0, 0), pos(0, 1)).is_empty());
        assert!(spans(pos(0, 1), pos(0, 2)).is_empty());
        assert!(spans(pos(0, 2), pos(0, 3)).is_empty());
        assert!(spans(pos(0, 1), pos(0, 4)).is_empty());
        // The wrapped readback still identifies the other link on this row.
        let other = 3..5;
        assert_eq!(spans(pos(0, 5), pos(1, 0)), std::slice::from_ref(&other));
        assert!(!spans(pos(1, 0), pos(1, 3)).is_empty());
        assert!(!spans(pos(1, 2), pos(1, 1)).is_empty());
    }

    #[test]
    fn word_search_selects_keyword_then_nonblank_fallback_on_logical_line() {
        let (document, _) =
            ReviewDocument::from_lines(&["  -- alpha.beta  [.*]".into(), "next".into()], 8);
        let selected = document.word_search(pos(0, 2), true).unwrap();
        assert_eq!(selected.query, "alpha");
        assert_eq!(selected.origin, pos(0, 5));
        assert_eq!(
            selected.mode,
            super::SearchMode::Word {
                whole_keyword: true
            }
        );
        let selected = document.word_search(pos(1, 2), true).unwrap();
        assert_eq!(selected.query, "beta");
        let selected = document.word_search(pos(2, 1), true).unwrap();
        assert_eq!(selected.query, regex::escape("[.*]"));
        assert_eq!(
            selected.mode,
            super::SearchMode::Word {
                whole_keyword: false
            }
        );
        let (blank, _) = ReviewDocument::from_lines(&["   ".into(), "later".into()], 10);
        assert!(blank.word_search(pos(0, 0), true).is_none());
    }

    #[test]
    fn word_search_boundaries_counts_and_literal_punctuation_are_preserved() {
        let (document, _) = ReviewDocument::from_lines(&["cat scatter cat cat".into()], 40);
        let word = document.word_search(pos(0, 1), true).unwrap();
        let find = |direction, count| {
            document
                .search_with_mode(&word.query, word.origin, direction, count, word.mode)
                .unwrap()
        };
        assert_eq!(find(SearchDirection::Forward, 1).position, pos(0, 12));
        assert_eq!(find(SearchDirection::Forward, 2).position, pos(0, 16));
        assert_eq!(find(SearchDirection::Backward, 1).position, pos(0, 16));
        let partial = document.word_search(pos(0, 0), false).unwrap();
        assert_eq!(
            document
                .search_with_mode(
                    &partial.query,
                    partial.origin,
                    SearchDirection::Forward,
                    1,
                    partial.mode
                )
                .unwrap()
                .position,
            pos(0, 5)
        );
        let (punctuation, _) = ReviewDocument::from_lines(&["[.*] [xx] [.*]".into()], 40);
        // At the final token no keyword remains to the right: fallback must
        // search punctuation literally, not interpret it as a regex.
        let word = punctuation.word_search(pos(0, 11), true).unwrap();
        assert_eq!(word.query, regex::escape("[.*]"));
        let found = punctuation
            .search_with_mode(
                &word.query,
                word.origin,
                SearchDirection::Forward,
                1,
                word.mode,
            )
            .unwrap();
        assert_eq!(found.position, pos(0, 0));
        assert_eq!(found.total, 2);
    }

    #[test]
    fn word_search_respects_unicode_graphemes_and_review_keyword_class() {
        let (document, _) = ReviewDocument::from_lines(&["界é 界éx 界é".into()], 5);
        let word = document.word_search(pos(0, 0), true).unwrap();
        let found = document
            .search_with_mode(
                &word.query,
                word.origin,
                SearchDirection::Forward,
                1,
                word.mode,
            )
            .unwrap();
        assert_eq!(found.total, 2);
        let (document, _) = ReviewDocument::from_lines(&["e e\u{301} e".into()], 40);
        let word = document.word_search(pos(0, 0), false).unwrap();
        let found = document
            .search_with_mode(
                &word.query,
                word.origin,
                SearchDirection::Forward,
                1,
                word.mode,
            )
            .unwrap();
        assert_eq!(found.position, pos(0, 4));
        assert_eq!(found.total, 2); // literal searches never split e + accent
        let (overlap, _) = ReviewDocument::from_lines(&["a\u{301}a a\u{301}a\u{301}a".into()], 40);
        let word = overlap.word_search(pos(0, 0), false).unwrap();
        let found = overlap
            .search_with_mode(
                &word.query,
                word.origin,
                SearchDirection::Forward,
                1,
                word.mode,
            )
            .unwrap();
        assert_eq!(found.position, pos(0, 4));
        assert_eq!(found.total, 2);
        let (document, _) = ReviewDocument::from_lines(&["foo e\u{301}foo foo".into()], 40);
        let word = document.word_search(pos(0, 0), true).unwrap();
        assert_eq!(
            document
                .search_with_mode(
                    &word.query,
                    word.origin,
                    SearchDirection::Forward,
                    1,
                    word.mode
                )
                .unwrap()
                .total,
            2
        );
    }

    fn reference_grapheme_boundary(text: &str, pos: usize) -> super::GraphemeBoundary {
        use unicode_segmentation::UnicodeSegmentation;

        let prev_line_is_keyword = |end: usize| -> bool {
            if end == 0 || text.as_bytes()[end - 1] == b'\n' {
                return false;
            }
            let line_start = text[..end].rfind('\n').map_or(0, |index| index + 1);
            text[line_start..end]
                .grapheme_indices(true)
                .next_back()
                .is_some_and(|(_, g)| g.chars().next().is_some_and(super::is_keyword_character))
        };

        if pos == text.len() {
            return super::GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: prev_line_is_keyword(pos),
                cur_is_keyword: false,
                next_boundary: None,
            };
        }
        if text.as_bytes()[pos] == b'\n' {
            return super::GraphemeBoundary {
                at_boundary: true,
                prev_is_keyword: prev_line_is_keyword(pos),
                cur_is_keyword: false,
                next_boundary: Some(pos + 1),
            };
        }
        let line_start = text[..pos].rfind('\n').map_or(0, |index| index + 1);
        let line_end = text[pos..]
            .find('\n')
            .map_or(text.len(), |index| pos + index);
        let rel = pos - line_start;
        let mut prev_kw = false;
        for (g_start, g_text) in text[line_start..line_end].grapheme_indices(true) {
            if g_start == rel {
                return super::GraphemeBoundary {
                    at_boundary: true,
                    prev_is_keyword: prev_kw,
                    cur_is_keyword: g_text
                        .chars()
                        .next()
                        .is_some_and(super::is_keyword_character),
                    next_boundary: Some(line_start + g_start + g_text.len()),
                };
            }
            if g_start > rel {
                return super::GraphemeBoundary {
                    at_boundary: false,
                    prev_is_keyword: false,
                    cur_is_keyword: false,
                    next_boundary: Some(line_start + g_start),
                };
            }
            prev_kw = g_text
                .chars()
                .next()
                .is_some_and(super::is_keyword_character);
        }
        super::GraphemeBoundary {
            at_boundary: false,
            prev_is_keyword: false,
            cur_is_keyword: false,
            next_boundary: Some(line_end),
        }
    }

    #[test]
    fn word_search_cursor_matches_reference_across_grapheme_boundaries() {
        let samples = [
            "",
            "\n\n",
            "alpha beta\ngamma",
            "a\r\nb\r\nc",
            "e\u{301} a\u{301}a\u{301}a\nfoo",
            "\u{0600}a \u{0600}ab tail",
            "👨\u{200D}👩\u{200D}👧 🇺🇸🇯🇵 #\u{FE0F}\u{20E3}",
            "界é 界éx 界é",
        ];
        for sample in samples {
            let mut cursor = super::GraphemeBoundaryCursor::new(sample);
            for pos in sample
                .char_indices()
                .map(|(index, _)| index)
                .chain(std::iter::once(sample.len()))
            {
                assert_eq!(
                    cursor.inspect(pos),
                    reference_grapheme_boundary(sample, pos),
                    "mismatch at byte {pos} in {sample:?}"
                );
            }
        }
    }

    #[test]
    fn word_search_dense_wrapped_ascii_line_avoids_grapheme_index_builds() {
        let unrelated = "界e\u{301} 👨\u{200D}👩\u{200D}👧 ".repeat(120);
        let dense_ascii = format!("{}tok", "tok subtok tok_x ".repeat(400));
        let (document, spans) =
            ReviewDocument::from_lines(&[unrelated.clone(), dense_ascii, unrelated], 20);
        assert!(spans[1].len() > 200);

        let whole = document
            .search_with_mode(
                "tok",
                pos(spans[1].start, 0),
                SearchDirection::Forward,
                1,
                super::SearchMode::Word {
                    whole_keyword: true,
                },
            )
            .unwrap();
        assert_eq!(whole.total, 401);

        let partial = document
            .search_with_mode(
                "tok",
                pos(spans[1].start, 0),
                SearchDirection::Forward,
                1,
                super::SearchMode::Word {
                    whole_keyword: false,
                },
            )
            .unwrap();
        assert_eq!(partial.total, 1201);

        let regex = regex::RegexBuilder::new("tok")
            .multi_line(true)
            .build()
            .unwrap();
        for whole_keyword in [true, false] {
            let mut iter = super::WordMatchIter::new(&document.flat_text, &regex, whole_keyword);
            let count = iter.by_ref().count();
            assert_eq!(count, if whole_keyword { 401 } else { 1201 });
            assert_eq!(iter.boundaries.line_builds, 0);
        }
    }

    #[test]
    fn word_search_dense_wrapped_non_ascii_line_builds_index_once() {
        let unrelated = "界ä 🇯🇵 ".repeat(150);
        let dense_unicode = format!(
            "{}e\u{301}",
            "e e\u{301} e\u{301}\u{301} a\u{301}a 👨\u{200D}👩\u{200D}👧 🇺🇸x ".repeat(250)
        );
        let (document, spans) =
            ReviewDocument::from_lines(&[unrelated.clone(), dense_unicode, unrelated], 16);
        assert!(spans[1].len() > 200);

        // Partial-grapheme rejections ("e" inside "e\u{301}"/"e\u{301}\u{301}") must
        // only match the standalone "e" in each repetition while building the
        // logical line's grapheme index at most once.
        let standalone_e = document
            .search_with_mode(
                "e",
                pos(spans[1].start, 0),
                SearchDirection::Forward,
                1,
                super::SearchMode::Word {
                    whole_keyword: false,
                },
            )
            .unwrap();
        assert_eq!(standalone_e.total, 250);

        let e_regex = regex::RegexBuilder::new("e")
            .multi_line(true)
            .build()
            .unwrap();
        let mut e_iter = super::WordMatchIter::new(&document.flat_text, &e_regex, false);
        assert_eq!(e_iter.by_ref().count(), 250);
        assert_eq!(e_iter.boundaries.line_builds, 1);

        // Whole-keyword search for "e\u{301}" rejects "e\u{301}\u{301}" (partial grapheme)
        // and matches the 250 in-line tokens plus the trailing token at newline.
        let accented = document
            .search_with_mode(
                "e\u{301}",
                pos(spans[1].start, 0),
                SearchDirection::Forward,
                1,
                super::SearchMode::Word {
                    whole_keyword: true,
                },
            )
            .unwrap();
        assert_eq!(accented.total, 251);

        let accented_regex = regex::RegexBuilder::new("e\u{301}")
            .multi_line(true)
            .build()
            .unwrap();
        let mut accented_iter =
            super::WordMatchIter::new(&document.flat_text, &accented_regex, true);
        assert_eq!(accented_iter.by_ref().count(), 251);
        assert_eq!(accented_iter.boundaries.line_builds, 1);

        // Partial ZWJ and regional-indicator candidates are rejected across the
        // entire wrapped line while scanning the line at most once.
        for pattern in ["👨\u{200D}👩", "🇸"] {
            assert_eq!(
                document.search_with_mode(
                    pattern,
                    pos(spans[1].start, 0),
                    SearchDirection::Forward,
                    1,
                    super::SearchMode::Word {
                        whole_keyword: false,
                    },
                ),
                Err(super::SearchFailure::NotFound)
            );
            let partial_regex = regex::RegexBuilder::new(&regex::escape(pattern))
                .multi_line(true)
                .build()
                .unwrap();
            let mut partial_iter =
                super::WordMatchIter::new(&document.flat_text, &partial_regex, false);
            assert_eq!(partial_iter.by_ref().count(), 0);
            assert_eq!(partial_iter.boundaries.line_builds, 1);
        }
    }

    #[test]
    fn generated_lines_are_inert_wrapped_and_allow_empty_rows() {
        let (document, spans) =
            ReviewDocument::from_lines(&["".into(), "ab界c".into(), "x\x1b[31my".into()], 4);
        assert_eq!(spans[0], 0..1);
        assert_eq!(spans[1], 1..3);
        assert_eq!(document.cell_text(HistoryPosition { row: 1, col: 2 }), "界");
        assert!(document.flat_text.contains("ab界c"));
        assert!(document.flat_text.contains(r"x\u{1b}[31my"));
        assert!(!document.flat_text.contains('\x1b'));
        let (empty, _) = ReviewDocument::from_lines(&[], 0);
        assert_eq!(empty.row_count(), 1);
    }

    #[test]
    fn cursor_feedback_uses_graphemes_words_and_explicit_whitespace() {
        let mut source = View::new(4, 40);
        source.process_changes("界a one two\r\n  indented\r\n\r\nlast".as_bytes());
        let (document, _, _) = ReviewDocument::capture(&mut source);
        // Crossing a double-width grapheme is a one-character move.
        assert_eq!(
            document.cursor_feedback(Some(pos(0, 0)), pos(0, 2)).text,
            "a"
        );
        assert_eq!(
            document.cursor_feedback(Some(pos(0, 2)), pos(0, 3)).text,
            "space"
        );
        assert_eq!(
            document.cursor_feedback(Some(pos(0, 2)), pos(0, 8)).text,
            "two"
        );
        let line = document.cursor_feedback(Some(pos(0, 8)), pos(1, 2));
        assert_eq!(line.text, "  indented");
        assert_eq!(line.indentation, Some(2));
        let blank_line = document.cursor_feedback(Some(pos(1, 2)), pos(2, 0));
        assert_eq!(blank_line.text, "blank");
        assert_eq!(
            blank_line.cue,
            Some(crate::speech::protocol::SoundCue::Blank)
        );
        let blank_character = document.cursor_feedback(Some(pos(2, 1)), pos(2, 0));
        assert_eq!(blank_character.text, "blank");
        assert_eq!(
            blank_character.cue,
            Some(crate::speech::protocol::SoundCue::Blank)
        );
    }

    #[test]
    fn snapshot_retains_scrollback_and_does_not_change_with_source() {
        let mut source = View::new(2, 20);
        source.process_changes(b"one\r\ntwo\r\nthree");
        let (document, _, _) = ReviewDocument::capture(&mut source);
        source.process_changes(b"\r\nfour");

        assert_eq!(document.row_count(), 3);
        assert_eq!(document.line_text(0), "one");
        assert_eq!(document.line_text(2), "three");
    }

    #[test]
    fn word_motions_distinguish_words_and_big_words() {
        let document = ReviewDocument::from_text(2, 30, b"one.two  three");
        assert_eq!(
            document.move_word(pos(0, 0), WordMove::ForwardStart, WordStyle::Word, 1),
            Some(pos(0, 3))
        );
        assert_eq!(
            document.move_word(pos(0, 0), WordMove::ForwardStart, WordStyle::BigWord, 1),
            Some(pos(0, 9))
        );
        assert_eq!(
            document.move_word(pos(0, 9), WordMove::BackwardStart, WordStyle::Word, 1),
            Some(pos(0, 4))
        );
        assert_eq!(
            document.move_word(pos(0, 0), WordMove::ForwardEnd, WordStyle::Word, 1),
            Some(pos(0, 2))
        );
    }

    #[test]
    fn matches_nested_braces_and_reports_missing_mates() {
        let document = ReviewDocument::from_text(2, 30, b"x {(a[b])} y {broken");
        assert_eq!(document.matching_brace(pos(0, 2)), Some(pos(0, 9)));
        assert_eq!(document.matching_brace(pos(0, 4)), Some(pos(0, 7)));
        assert_eq!(document.matching_brace(pos(0, 14)), None);
    }

    #[test]
    fn character_find_is_bounded_by_the_logical_line() {
        let document = ReviewDocument::from_text(3, 20, b"azbz\r\nz");
        assert_eq!(
            document.find_character(pos(0, 0), 'z', true, false, 2),
            Some(pos(0, 3))
        );
        assert_eq!(
            document.find_character(pos(0, 3), 'z', true, false, 1),
            None
        );
    }

    #[test]
    fn search_feedback_reads_a_word_on_the_same_row_and_a_line_on_another() {
        let document = ReviewDocument::from_text(3, 30, b"a to z\r\nnext destination");
        assert_eq!(document.search_feedback(pos(0, 1), pos(0, 2)).text, "to");
        assert_eq!(document.search_feedback(pos(0, 2), pos(0, 2)).text, "to");
        assert_eq!(
            document.search_feedback(pos(0, 2), pos(1, 5)).text,
            "next destination"
        );
    }

    #[test]
    fn search_reports_position_wrap_and_failure_without_requiring_movement() {
        use super::SearchFailure;
        let document = ReviewDocument::from_text(2, 30, b"one two one");
        let found = document
            .search("one", pos(0, 0), SearchDirection::Forward, 1)
            .unwrap();
        assert_eq!(
            (found.position, found.ordinal, found.total, found.wrapped),
            (pos(0, 8), 2, 2, false)
        );
        let wrapped = document
            .search("one", found.position, SearchDirection::Forward, 1)
            .unwrap();
        assert_eq!(
            (wrapped.position, wrapped.ordinal, wrapped.wrapped),
            (pos(0, 0), 1, true)
        );
        let same = document
            .search("two", pos(0, 4), SearchDirection::Backward, 1)
            .unwrap();
        assert_eq!(
            (same.position, same.total, same.wrapped),
            (pos(0, 4), 1, true)
        );
        assert!(
            document
                .search("one", pos(0, 0), SearchDirection::Forward, 3)
                .unwrap()
                .wrapped
        );
        assert_eq!(
            document.search("[", pos(0, 0), SearchDirection::Forward, 1),
            Err(SearchFailure::InvalidPattern)
        );
        assert_eq!(
            document.search("absent", pos(0, 0), SearchDirection::Forward, 1),
            Err(SearchFailure::NotFound)
        );
    }

    #[test]
    fn regex_search_preserves_direction_with_line_boundary_matches() {
        let document = ReviewDocument::from_text(2, 20, b"a ab\r\na");
        for pattern in ["a|$", "a|\\n"] {
            let forward = document
                .search(pattern, pos(0, 0), SearchDirection::Forward, 1)
                .unwrap();
            assert_eq!(forward.position, pos(0, 2));
            assert_eq!(forward.ordinal, 2);
            assert!(!forward.wrapped);
            let backward = document
                .search(pattern, pos(0, 2), SearchDirection::Backward, 1)
                .unwrap();
            assert_eq!(backward.position, pos(0, 0));
            assert_eq!(backward.ordinal, 3);
            assert!(!backward.wrapped);
            for direction in [SearchDirection::Forward, SearchDirection::Backward] {
                let first = document.search(pattern, pos(0, 0), direction, 1).unwrap();
                let repeated = document
                    .search(pattern, pos(0, 0), direction, first.total + 1)
                    .unwrap();
                assert_eq!(repeated.position, first.position);
                assert_eq!(repeated.ordinal, first.ordinal);
                assert!(repeated.wrapped);
            }
        }
    }

    #[test]
    fn regex_search_wraps_in_both_directions() {
        let document = ReviewDocument::from_text(3, 20, b"alpha\r\nbeta alpha\r\ngamma");
        assert_eq!(
            document
                .search("alpha", pos(0, 0), SearchDirection::Forward, 1)
                .ok()
                .map(|found| found.position),
            Some(pos(1, 5))
        );
        assert_eq!(
            document
                .search("alpha", pos(0, 0), SearchDirection::Backward, 1)
                .ok()
                .map(|found| found.position),
            Some(pos(1, 5))
        );
        assert_eq!(
            document
                .search("[", pos(0, 0), SearchDirection::Forward, 1)
                .ok(),
            None
        );
        assert_eq!(
            document
                .search("absent", pos(0, 0), SearchDirection::Forward, 1)
                .ok(),
            None
        );
    }

    #[test]
    fn yank_respects_hard_and_soft_line_boundaries() {
        let document = ReviewDocument::from_text(3, 5, b"abcdef\r\nxy");
        assert_eq!(
            document.yank_range(pos(0, 0), pos(1, 0), false),
            Some("abcdef".into())
        );
        assert_eq!(
            document.yank_range(pos(1, 0), pos(2, 1), false),
            Some("f\nxy".into())
        );
    }

    #[test]
    fn horizontal_motion_never_lands_on_a_double_width_tail() {
        let document = ReviewDocument::from_text(1, 8, "a界b".as_bytes());
        assert_eq!(
            document.move_horizontal(pos(0, 0), true, 1),
            Some(pos(0, 1))
        );
        assert_eq!(
            document.move_horizontal(pos(0, 1), true, 1),
            Some(pos(0, 3))
        );
        assert_eq!(
            document.move_horizontal(pos(0, 3), false, 1),
            Some(pos(0, 1))
        );

        let document = ReviewDocument::from_text(1, 3, "a界".as_bytes());
        assert_eq!(document.move_horizontal(pos(0, 1), true, 1), None);
    }

    #[test]
    fn ghostty_backed_document_preserves_history_unicode_styles_and_copying() {
        use crate::terminal::GhosttyEngine;

        let mut engine =
            GhosttyEngine::new_with_scrollback(3, 12, 20).expect("create Ghostty engine");
        engine
            .advance("old\r\n\x1b[31mwide 界\x1b[0m\r\nlive e\u{301}\r\nfinal".as_bytes())
            .expect("advance review fixture");
        let snapshot = engine
            .normalized_snapshot_with_history()
            .expect("capture Ghostty history");
        let document = ReviewDocument::from_snapshot(snapshot, 12);

        assert_eq!(document.line_text(0), "old");
        assert_eq!(document.line_text(1), "wide 界");
        assert_eq!(document.line_text(2), "live e\u{301}");
        assert_eq!(document.line_text(3), "final");
        assert_eq!(document.move_horizontal(pos(1, 5), true, 1), None);
        assert_eq!(
            document.move_word(pos(0, 0), WordMove::ForwardStart, WordStyle::Word, 1),
            Some(pos(1, 0))
        );
        assert_eq!(
            document
                .search("final", pos(0, 0), SearchDirection::Forward, 1)
                .ok()
                .map(|found| found.position),
            Some(pos(3, 0))
        );
        assert_eq!(
            document.yank_range(pos(0, 0), pos(3, 4), false),
            Some("old\nwide 界\nlive e\u{301}\nfinal".into())
        );
        assert!(
            document
                .formatted_row(1, 0, 12)
                .starts_with(b"\x1b[0;38;5;1mwide")
        );

        engine.advance(b"\r\nnew output").unwrap();
        assert_eq!(document.line_text(0), "old");
        assert_eq!(document.row_count(), 4);
    }

    #[test]
    fn ghostty_backed_document_navigates_exact_semantic_prompts() {
        use crate::terminal::GhosttyEngine;

        let mut engine = GhosttyEngine::new_with_scrollback(3, 16, 20).unwrap();
        engine
            .advance(
                b"\x1b]133;A\x07$ \x1b]133;B\x07one\x1b]133;C\x07\r\nout\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ ",
            )
            .unwrap();
        let document =
            ReviewDocument::from_snapshot(engine.normalized_snapshot_with_history().unwrap(), 16);

        assert_eq!(document.prompt(pos(0, 1), true, 1), Some(pos(2, 0)));
        assert_eq!(document.prompt(pos(2, 0), false, 1), Some(pos(0, 0)));
    }

    #[test]
    fn capture_with_snapshot_matches_capture_and_reuses_borrowed_ascii_cells() {
        let mut source = View::new(3, 16);
        source.process_changes(
            "row0 ascii\r\nwrap_exceeds_col_16_here\r\n界 e\u{301} \x1b[38;5;42;48;2;1;2;3mrgb\x1b[0m"
                .as_bytes(),
        );
        source.set_review_history_position(pos(1, 3));
        let snapshot = source.snapshot_with_history();
        let (via_snapshot, cursor_a, top_a) =
            ReviewDocument::capture_with_snapshot(&source, snapshot);
        let (via_capture, cursor_b, top_b) = ReviewDocument::capture(&mut source);

        assert_eq!(cursor_a, cursor_b);
        assert_eq!(top_a, top_b);
        assert_eq!(via_snapshot.row_count(), via_capture.row_count());
        for row in 0..via_snapshot.row_count() {
            assert_eq!(via_snapshot.line_text(row), via_capture.line_text(row));
            assert_eq!(
                via_snapshot.formatted_row(row, 0, 16),
                via_capture.formatted_row(row, 0, 16)
            );
        }
        assert!(matches!(
            via_snapshot.rows[0].cells[0].text,
            std::borrow::Cow::Borrowed("r")
        ));
        let rgb_row = via_snapshot.row_count() - 1;
        let formatted = via_snapshot.formatted_row(rgb_row, 0, 16);
        let formatted_str = std::str::from_utf8(&formatted).unwrap();
        assert!(formatted_str.contains(";38;5;42;48;2;1;2;3m"));
    }

    #[test]
    fn binary_search_navigation_handles_wrapped_wide_and_linked_multiline_documents() {
        let document = ReviewDocument::from_text(
            5,
            12,
            "alpha (界 beta)\r\n(\r\n  x)\r\nhttps://a.test/x\r\nmid https://b.test/y?q=1! tail"
                .as_bytes(),
        );
        // "alpha (界 beta)" wraps at col 12:
        // row 0 (wrapped): "alpha (界 be" (cols 0..12, '界' at 7 with continuation at 8, ' ' at 9)
        // row 1: "ta)"
        // row 2: "("
        // row 3: "  x)"
        // row 4 (wrapped): "https://a.te"
        // row 5: "st/x"
        // row 6 (wrapped): "mid https://"
        // row 7 (wrapped): "b.test/y?q=1"
        // row 8: "! tail"
        assert!(document.is_wrapped_row(0));
        assert_eq!(
            document.matching_brace(pos(0, 6)),
            Some(pos(1, 2)),
            "brace match must cross soft wrap"
        );
        assert_eq!(
            document.matching_brace(pos(3, 3)),
            Some(pos(2, 0)),
            "reverse brace match must cross hard line"
        );
        assert_eq!(
            document.move_word(pos(0, 0), WordMove::ForwardStart, WordStyle::Word, 3),
            Some(pos(0, 10)),
            "word forward crosses wide grapheme and punctuation"
        );
        assert_eq!(
            document.move_word(pos(1, 0), WordMove::BackwardStart, WordStyle::Word, 1),
            Some(pos(0, 10)),
            "word backward crosses soft wrap back to word start"
        );
        assert_eq!(
            document.move_word(pos(0, 10), WordMove::ForwardEnd, WordStyle::Word, 1),
            Some(pos(1, 1)),
            "word end crosses soft wrap"
        );
        assert_eq!(
            document.inner_word_range(pos(0, 10), WordStyle::Word, false, 1),
            Some((pos(0, 10), pos(1, 1)))
        );
        assert_eq!(
            document.inner_word_range(pos(0, 7), WordStyle::BigWord, true, 1),
            Some((pos(0, 6), pos(0, 9)))
        );
        assert_eq!(document.adjacent(pos(0, 7), true), Some(pos(0, 9)));
        assert_eq!(document.previous_position(pos(0, 9)), Some(pos(0, 7)));
        assert_eq!(document.previous_position(pos(1, 0)), Some(pos(0, 11)));
        assert_eq!(
            document.link_at(pos(4, 0)).as_deref(),
            Some("https://a.test/x")
        );
        assert_eq!(
            document.link_at(pos(6, 5)).as_deref(),
            Some("https://b.test/y?q=1")
        );
        assert_eq!(document.link_at(pos(8, 0)), None);
        let search = document.word_search(pos(0, 10), true).unwrap();
        assert_eq!(search.query, "beta");
        assert_eq!(search.origin, pos(0, 10));
        let found = document
            .search_with_mode(
                &search.query,
                search.origin,
                SearchDirection::Forward,
                1,
                search.mode,
            )
            .unwrap();
        assert_eq!(found.position, pos(0, 10));
        assert_eq!(found.total, 1);
    }
}
