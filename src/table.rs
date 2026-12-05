use crate::{keymap::InputMode, terminal::TerminalSnapshot, view::View};
use std::{collections::BTreeMap, ops::Range};

mod detection;

pub(crate) use detection::{
    DetectedTableKind, detect, detect_for_source, detect_manual_from_header, is_separator_text,
};
use detection::{
    fixed_width_cuts_respected, has_at_least_two_non_blank_columns, is_pipe_banner_line,
    is_separator_row, pipe_delimited_cell_slice, pipe_delimited_cell_text, pipe_row_cell_spans,
    row_has_fixed_width_columns,
};

pub(crate) trait TerminalSurface {
    fn screen(&self) -> &TerminalSnapshot;

    fn size(&self) -> (u16, u16) {
        self.screen().size()
    }

    fn line(&self, row: u16) -> String {
        let (_, cols) = self.size();
        self.screen().contents_between(row, 0, row, cols)
    }
}

impl TerminalSurface for View {
    fn screen(&self) -> &TerminalSnapshot {
        self.screen()
    }
}

impl TerminalSurface for TerminalSnapshot {
    fn screen(&self) -> &TerminalSnapshot {
        self
    }
}

/// Sorted, unique display-column tabstops shared between live and Review table setup.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Tabstops(Vec<u16>);

impl Tabstops {
    pub(crate) fn as_slice(&self) -> &[u16] {
        &self.0
    }

    pub(crate) fn toggle(&mut self, col: u16) -> TabstopChange {
        match self.0.binary_search(&col) {
            Ok(index) => {
                self.0.remove(index);
                TabstopChange::Removed
            }
            Err(index) => {
                self.0.insert(index, col);
                TabstopChange::Added
            }
        }
    }

    pub(crate) fn at_or_before(&self, col: u16) -> Option<(usize, u16)> {
        let index = self.0.partition_point(|candidate| *candidate <= col);
        index.checked_sub(1).map(|index| (index, self.0[index]))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SetupState {
    header_row: u16,
    tabstops: Tabstops,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TabstopChange {
    Added,
    Removed,
}

impl SetupState {
    pub(crate) fn header_row(&self) -> u16 {
        self.header_row
    }

    pub(crate) fn tabstops(&self) -> &[u16] {
        self.tabstops.as_slice()
    }

    pub(crate) fn toggle_tabstop(&mut self, col: u16) -> TabstopChange {
        self.tabstops.toggle(col)
    }
}

pub(crate) struct Session {
    mode: InputMode,
    // Navigation state is intentionally independent of the input mode. Lua can bind table
    // navigation commands in any mode, and failed detection can temporarily clear this state
    // while table mode remains active.
    navigation: Option<TableState>,
    setup: Option<SetupState>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            mode: InputMode::Normal,
            navigation: None,
            setup: None,
        }
    }
}

impl Session {
    pub(crate) fn mode(&self) -> InputMode {
        self.mode
    }

    pub(crate) fn navigation(&self) -> Option<&TableState> {
        self.navigation.as_ref()
    }

    pub(crate) fn navigation_mut(&mut self) -> Option<&mut TableState> {
        self.navigation.as_mut()
    }

    pub(crate) fn set_navigation(&mut self, state: Option<TableState>) {
        self.navigation = state;
    }

    pub(crate) fn setup(&self) -> Option<&SetupState> {
        self.setup.as_ref()
    }

    pub(crate) fn setup_mut(&mut self) -> Option<&mut SetupState> {
        self.setup.as_mut()
    }

    pub(crate) fn enter_setup(&mut self, header_row: u16) -> InputMode {
        let previous = self.mode;
        self.mode = InputMode::TableSetup;
        self.navigation = None;
        self.setup = Some(SetupState {
            header_row,
            tabstops: Tabstops::default(),
        });
        previous
    }

    pub(crate) fn enter_table(&mut self, state: TableState) -> InputMode {
        let previous = self.mode;
        self.mode = InputMode::Table;
        self.navigation = Some(state);
        self.setup = None;
        previous
    }

    pub(crate) fn exit(&mut self) -> InputMode {
        let previous = self.mode;
        self.mode = InputMode::Normal;
        self.navigation = None;
        self.setup = None;
        previous
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Column {
    start: u16,
    end: u16,
}

#[derive(Clone, Debug)]
pub(crate) struct TableModel {
    top: u16,
    bottom: u16,
    columns: Vec<Column>,
    row_spans: BTreeMap<u16, Vec<Range<u16>>>,
    header_row: Option<u16>,
    delimiter: Option<char>,
    manual: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct TableState {
    model: TableModel,
    current_col: usize,
    unmatched_cursor: Option<(u16, u16)>,
}

impl Column {
    #[cfg(test)]
    pub(crate) fn new(start: u16, end: u16) -> Self {
        Self { start, end }
    }

    pub(crate) fn start(&self) -> u16 {
        self.start
    }

    pub(crate) fn end(&self) -> u16 {
        self.end
    }
}

impl TableState {
    pub(crate) fn new(model: TableModel, current_col: usize) -> Self {
        Self {
            model,
            current_col,
            unmatched_cursor: None,
        }
    }

    pub(crate) fn model(&self) -> &TableModel {
        &self.model
    }

    pub(crate) fn model_mut(&mut self) -> &mut TableModel {
        &mut self.model
    }

    pub(crate) fn current_col(&self) -> usize {
        self.current_col
    }

    pub(crate) fn set_current_col(&mut self, current_col: usize) {
        self.current_col = current_col;
    }

    pub(crate) fn unmatched_cursor(&self) -> Option<(u16, u16)> {
        self.unmatched_cursor
    }

    pub(crate) fn set_unmatched_cursor(&mut self, cursor: Option<(u16, u16)>) {
        self.unmatched_cursor = cursor;
    }

    pub(crate) fn current_column(&self) -> Option<&Column> {
        self.model.columns.get(self.current_col)
    }

    pub(crate) fn cell_bounds_for_row(&self, row: u16) -> Option<Range<u16>> {
        self.model.cell_bounds_for_row(row, self.current_col)
    }
}

impl TableModel {
    #[cfg(test)]
    pub(crate) fn new(
        top: u16,
        bottom: u16,
        columns: Vec<Column>,
        header_row: Option<u16>,
        delimiter: Option<char>,
    ) -> Self {
        Self {
            top,
            bottom,
            columns,
            row_spans: BTreeMap::new(),
            header_row,
            delimiter,
            manual: false,
        }
    }

    pub(crate) fn top(&self) -> u16 {
        self.top
    }

    pub(crate) fn bottom(&self) -> u16 {
        self.bottom
    }

    pub(crate) fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub(crate) fn header_row(&self) -> Option<u16> {
        self.header_row
    }

    pub(crate) fn cell_bounds_for_row(&self, row: u16, col_idx: usize) -> Option<Range<u16>> {
        if let Some(spans) = self.row_spans.get(&row) {
            return spans.get(col_idx).cloned();
        }
        self.columns
            .get(col_idx)
            .map(|col| col.start..col.end.saturating_add(1))
    }

    pub(crate) fn refresh_pipe_row<V: TerminalSurface + ?Sized>(&mut self, view: &V, row: u16) {
        let Some(delim) = self.delimiter else {
            return;
        };
        if let Some(spans) = pipe_row_cell_spans(view.screen(), row, delim) {
            self.row_spans.insert(row, spans);
        } else {
            self.row_spans.remove(&row);
        }
    }

    pub(crate) fn matched_column_for_row_col(&self, row: u16, col: u16) -> Option<usize> {
        if let Some(spans) = self.row_spans.get(&row) {
            if let Some(idx) = spans
                .iter()
                .position(|span| !span.is_empty() && col >= span.start && col < span.end)
            {
                return Some(idx);
            }
            return spans
                .iter()
                .position(|span| span.is_empty() && col == span.start);
        }
        self.columns
            .iter()
            .position(|column| col >= column.start && col <= column.end)
    }

    pub(crate) fn column_for_row_col(&self, row: u16, col: u16) -> usize {
        self.matched_column_for_row_col(row, col).unwrap_or(0)
    }

    pub(crate) fn past_row_spans_col(&self, row: u16) -> Option<u16> {
        self.row_spans.get(&row).and_then(|spans| {
            spans.last().map(|span| {
                if span.is_empty() {
                    span.start.saturating_add(1)
                } else {
                    span.end
                }
            })
        })
    }

    pub fn clamp_row(&self, row: u16) -> u16 {
        if row < self.top {
            self.top
        } else if row > self.bottom {
            self.bottom
        } else {
            row
        }
    }

    pub fn cell_text<V: TerminalSurface + ?Sized>(
        &self,
        view: &V,
        row: u16,
        col_idx: usize,
    ) -> String {
        self.cell_text_with_links(view, row, col_idx).0
    }

    pub(crate) fn cell_text_with_links<V: TerminalSurface + ?Sized>(
        &self,
        view: &V,
        row: u16,
        col_idx: usize,
    ) -> (String, Vec<Range<usize>>) {
        let screen = view.screen();
        if let Some(delim) = self.delimiter {
            let (line, links) = screen.contents_with_links(row, 0, row, view.size().1);
            if let Some(text) = pipe_delimited_cell_slice(&line, col_idx, delim) {
                if text.is_empty() {
                    return (String::new(), Vec::new());
                }
                // The parser returns a slice of the original line.
                let start = text.as_ptr() as usize - line.as_ptr() as usize;
                let end = start + text.len();
                let mut links = links
                    .into_iter()
                    .filter(|link| link.start < end && start < link.end)
                    .map(|link| link.start.max(start) - start..link.end.min(end) - start)
                    .collect::<Vec<_>>();
                let text = crate::terminal::trim_linked_text(text, &mut links);
                return (text.to_owned(), links);
            }
        }

        let Some(column) = self.columns.get(col_idx) else {
            return (String::new(), Vec::new());
        };
        let end = column.end.min(view.size().1.saturating_sub(1));
        let (text, mut links) = screen.contents_with_links(row, column.start, row, end + 1);
        let trimmed = crate::terminal::trim_linked_text(&text, &mut links);
        (trimmed.to_owned(), links)
    }

    #[cfg(test)]
    pub fn header_text<V: TerminalSurface + ?Sized>(
        &self,
        view: &V,
        col_idx: usize,
    ) -> Option<String> {
        self.header_text_with_links(view, col_idx)
            .map(|(text, _)| text)
    }

    pub(crate) fn header_text_with_links<V: TerminalSurface + ?Sized>(
        &self,
        view: &V,
        col_idx: usize,
    ) -> Option<(String, Vec<Range<usize>>)> {
        let header_row = self.header_row?;
        let (text, links) = self.cell_text_with_links(view, header_row, col_idx);
        (!text.is_empty() || !links.is_empty()).then_some((text, links))
    }

    pub fn prev_data_row<V: TerminalSurface + ?Sized>(&self, view: &V, row: u16) -> Option<u16> {
        if row <= self.top {
            return None;
        }
        let mut candidate = row - 1;
        loop {
            if !self.is_skippable_row(view, candidate) {
                return Some(candidate);
            }
            if candidate == self.top {
                return None;
            }
            candidate -= 1;
        }
    }

    pub fn next_data_row<V: TerminalSurface + ?Sized>(&self, view: &V, row: u16) -> Option<u16> {
        if row >= self.bottom {
            return None;
        }
        let mut candidate = row + 1;
        loop {
            if !self.is_skippable_row(view, candidate) {
                return Some(candidate);
            }
            if candidate >= self.bottom {
                return None;
            }
            candidate += 1;
        }
    }

    pub fn nearest_data_row<V: TerminalSurface + ?Sized>(&self, view: &V, row: u16) -> Option<u16> {
        if row >= self.top && row <= self.bottom && !self.is_skippable_row(view, row) {
            return Some(row);
        }
        let mut offset = 1u16;
        loop {
            let mut progressed = false;
            if row >= self.top.saturating_add(offset) {
                progressed = true;
                let up = row - offset;
                if up >= self.top && !self.is_skippable_row(view, up) {
                    return Some(up);
                }
            }
            let down = row.saturating_add(offset);
            if down <= self.bottom {
                progressed = true;
                if !self.is_skippable_row(view, down) {
                    return Some(down);
                }
            }
            if !progressed {
                break;
            }
            offset = offset.saturating_add(1);
        }
        None
    }

    pub fn nearest_non_empty_col<V: TerminalSurface + ?Sized>(
        &self,
        view: &V,
        row: u16,
        preferred: usize,
    ) -> usize {
        if let Some(delim) = self.delimiter {
            let line = view.line(row);
            return nearest_matching_column(self.columns.len(), preferred, |col| {
                pipe_delimited_cell_text(&line, col, delim).is_some_and(|text| !text.is_empty())
            });
        }
        nearest_matching_column(self.columns.len(), preferred, |col| {
            !self.cell_text(view, row, col).is_empty()
        })
    }

    pub fn is_skippable_row<V: TerminalSurface + ?Sized>(&self, view: &V, row: u16) -> bool {
        is_separator_row(view.screen(), row) || self.is_banner_row(view, row)
    }

    pub fn is_banner_row<V: TerminalSurface + ?Sized>(&self, view: &V, row: u16) -> bool {
        if row < self.top || row > self.bottom || is_separator_row(view.screen(), row) {
            return false;
        }

        let Some(delim) = self.delimiter else {
            if self.manual || row_has_fixed_width_columns(view.screen(), row) {
                return false;
            }
            let screen = view.screen();
            if !fixed_width_cuts_respected(&self.columns, |col| {
                screen_cell_is_blank(screen, row, col)
            }) {
                return true;
            }
            return !has_at_least_two_non_blank_columns(&self.columns, |start, end| {
                screen_range_is_blank(screen, row, start, end)
            });
        };

        let line = view.line(row);
        is_pipe_banner_line(&line, delim)
    }
}

fn screen_cell_is_blank(screen: &TerminalSnapshot, row: u16, col: u16) -> bool {
    screen
        .cell(row, col)
        .is_none_or(|cell| !cell.is_wide_continuation() && cell.contents().trim().is_empty())
}

fn screen_range_is_blank(screen: &TerminalSnapshot, row: u16, start: u16, end: u16) -> bool {
    let cols = screen.size().1;
    if cols == 0 || start >= cols || start > end {
        return true;
    }
    let end = end.min(cols - 1);
    (start..=end).all(|col| screen_cell_is_blank(screen, row, col))
}

fn nearest_matching_column(
    column_count: usize,
    preferred: usize,
    mut matches: impl FnMut(usize) -> bool,
) -> usize {
    if column_count == 0 {
        return 0;
    }
    let preferred = preferred.min(column_count - 1);
    if matches(preferred) {
        return preferred;
    }
    for offset in 1..column_count {
        if preferred >= offset && matches(preferred - offset) {
            return preferred - offset;
        }
        let right = preferred + offset;
        if right < column_count && matches(right) {
            return right;
        }
    }
    preferred
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn view_with_lines(rows: u16, cols: u16, lines: &[&str]) -> View {
        let mut view = View::new(rows, cols);
        let mut data = String::new();
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                data.push_str("\r\n");
            }
            data.push_str(line);
        }
        view.process_changes(data.as_bytes());
        view
    }

    #[test]
    fn df_capacity_column_does_not_absorb_next_column_digits() {
        let view = view_with_lines(
            24,
            220,
            &[
                "Filesystem     1024-blocks      Used Available Capacity iused      ifree %iused  Mounted on",
                "/dev/disk3s1s1 1942700360   31903848 853122808     4%  453019 4265614040    0%   /",
                "devfs                 411        411         0   100%     712          0  100%   /dev",
            ],
        );

        let model = detect(&view, 1).expect("detect table");
        assert_eq!(model.header_row, Some(0));
        assert!(model.columns.len() >= 9);

        let capacity = model.cell_text(&view, 1, 4);
        let iused = model.cell_text(&view, 1, 5);
        assert_eq!(capacity, "4%");
        assert_eq!(iused, "453019");
    }

    #[test]
    fn docker_created_column_keeps_ago_out_of_status_column() {
        let view = view_with_lines(
            24,
            220,
            &[
                "CONTAINER ID   IMAGE                                COMMAND                  CREATED         STATUS                             PORTS                       NAMES",
                "111111111111   registry.example.test/acme/widget:1  \"/fixture/run\"            3 hours ago     Up 17 seconds (health: starting)   127.0.0.1:12345->8080/tcp   widget-one",
                "222222222222   registry.example.test/acme/worker:1  \"/fixture/work\"           3 hours ago     Up 17 seconds                                                  worker-two",
            ],
        );

        let model = detect(&view, 1).expect("detect table");
        let header_row = model.header_row.expect("header row");

        let mut created_col = None;
        let mut status_col = None;
        for idx in 0..model.columns.len() {
            let header = model.cell_text(&view, header_row, idx);
            if header == "CREATED" {
                created_col = Some(idx);
            } else if header == "STATUS" {
                status_col = Some(idx);
            }
        }

        let created_col = created_col.expect("CREATED column");
        let status_col = status_col.expect("STATUS column");

        let created = model.cell_text(&view, 1, created_col);
        let status = model.cell_text(&view, 1, status_col);
        assert_eq!(created, "3 hours ago");
        assert!(status.starts_with("Up 17 seconds"));
        assert!(!status.starts_with("ago"));
    }

    #[test]
    fn session_transitions_keep_mode_state_coherent() {
        let mut session = Session::default();
        assert_eq!(session.mode(), InputMode::Normal);
        assert!(session.navigation().is_none());
        assert!(session.setup().is_none());

        assert_eq!(session.enter_setup(4), InputMode::Normal);
        assert_eq!(session.mode(), InputMode::TableSetup);
        assert_eq!(session.setup().unwrap().header_row(), 4);
        assert_eq!(
            session.setup_mut().unwrap().toggle_tabstop(8),
            TabstopChange::Added
        );
        assert_eq!(
            session.setup_mut().unwrap().toggle_tabstop(3),
            TabstopChange::Added
        );
        assert_eq!(session.setup().unwrap().tabstops(), [3, 8]);

        let state = TableState::new(
            TableModel {
                top: 4,
                bottom: 8,
                columns: vec![Column { start: 0, end: 2 }, Column { start: 3, end: 7 }],
                row_spans: BTreeMap::new(),
                header_row: Some(4),
                delimiter: None,
                manual: false,
            },
            1,
        );
        assert_eq!(session.enter_table(state), InputMode::TableSetup);
        assert_eq!(session.mode(), InputMode::Table);
        assert_eq!(session.navigation().unwrap().current_col(), 1);
        assert!(session.setup().is_none());

        assert_eq!(session.exit(), InputMode::Table);
        assert_eq!(session.mode(), InputMode::Normal);
        assert!(session.navigation().is_none());
        assert!(session.setup().is_none());
    }

    #[test]
    fn navigation_state_is_independent_of_input_mode() {
        let mut session = Session::default();
        let state = TableState::new(
            TableModel {
                top: 0,
                bottom: 2,
                columns: vec![Column { start: 0, end: 2 }, Column { start: 3, end: 5 }],
                row_spans: BTreeMap::new(),
                header_row: Some(0),
                delimiter: None,
                manual: false,
            },
            0,
        );

        session.set_navigation(Some(state));
        assert_eq!(session.mode(), InputMode::Normal);
        assert!(session.navigation().is_some());

        session.set_navigation(None);
        assert_eq!(session.mode(), InputMode::Normal);
        assert!(session.navigation().is_none());
    }

    #[test]
    fn nearest_column_search_prefers_left_at_equal_distance() {
        assert_eq!(nearest_matching_column(5, 2, |col| col == 1 || col == 3), 1);
        assert_eq!(nearest_matching_column(5, 9, |col| col == 2), 2);
        assert_eq!(nearest_matching_column(0, 3, |_| true), 0);
    }

    #[test]
    fn toggling_tabstops_keeps_them_sorted_and_unique() {
        let mut setup = SetupState {
            header_row: 0,
            tabstops: Tabstops::default(),
        };
        assert_eq!(setup.toggle_tabstop(8), TabstopChange::Added);
        assert_eq!(setup.toggle_tabstop(3), TabstopChange::Added);
        assert_eq!(setup.toggle_tabstop(5), TabstopChange::Added);
        assert_eq!(setup.tabstops(), [3, 5, 8]);
        assert_eq!(setup.toggle_tabstop(5), TabstopChange::Removed);
        assert_eq!(setup.tabstops(), [3, 8]);
    }

    #[test]
    fn pipe_cell_text_handles_optional_outer_delimiters_and_missing_cells() {
        assert_eq!(pipe_delimited_cell_text("A | B | C", 0, '|'), Some("A"));
        assert_eq!(pipe_delimited_cell_text("A | B | C", 2, '|'), Some("C"));
        assert_eq!(pipe_delimited_cell_text("| A | B |", 0, '|'), Some("A"));
        assert_eq!(pipe_delimited_cell_text("| A | B |", 1, '|'), Some("B"));
        assert_eq!(pipe_delimited_cell_text("| A | B |", 9, '|'), Some(""));
        assert_eq!(pipe_delimited_cell_text("no delimiters", 0, '|'), None);
    }

    #[test]
    fn manual_detection_filters_tabstops_columns_and_row_bounds() {
        let view = view_with_lines(5, 12, &["", "ID Name Age", "1  Ada  37", "2  Bob  41", ""]);

        let model =
            detect_manual_from_header(&view, 1, &[8, 3, 3, 0, 12]).expect("detect manual table");
        assert_eq!(model.top, 1);
        assert_eq!(model.bottom, 3);
        assert_eq!(model.header_row, Some(1));
        assert_eq!(model.delimiter, None);
        assert_eq!(model.columns.len(), 3);
        assert_eq!(model.cell_text(&view, 2, 0), "1");
        assert_eq!(model.cell_text(&view, 2, 1), "Ada");
        assert_eq!(model.cell_text(&view, 2, 2), "37");

        assert!(detect_manual_from_header(&view, 5, &[3]).is_none());
        assert!(detect_manual_from_header(&view, 1, &[]).is_none());
    }

    #[test]
    fn numeric_fixed_width_tables_use_blank_gutters_without_a_header() {
        let view = view_with_lines(4, 12, &["1  2  3", "4  5  6", "", ""]);

        let model = detect(&view, 3).expect("find nearby numeric table");

        assert_eq!(model.top, 0);
        assert_eq!(model.bottom, 1);
        assert_eq!(model.header_row, None);
        assert_eq!(model.delimiter, None);
        assert_eq!(model.columns.len(), 3);
        assert_eq!(model.cell_text(&view, 0, 0), "1");
        assert_eq!(model.cell_text(&view, 1, 2), "6");
    }

    #[test]
    fn separator_rows_accept_table_punctuation_but_reject_content() {
        let view = view_with_lines(
            6,
            16,
            &[
                "---+===|___:::",
                " - = + | _ : ",
                "",
                "-- data --",
                "|   |   |",
                "│   │   │",
            ],
        );

        assert!(is_separator_row(&view, 0));
        assert!(is_separator_row(&view, 1));
        assert!(!is_separator_row(&view, 2));
        assert!(!is_separator_row(&view, 3));
        assert!(!is_separator_row(&view, 4));
        assert!(!is_separator_row(&view, 5));

        let empty_pipe = view_with_lines(3, 16, &["| a | 1 |", "|   |   |", "| b | 2 |"]);
        let model = detect(&empty_pipe, 0).expect("detect pipe table with empty bordered row");
        assert_eq!(model.header_row(), None);
        assert_eq!(model.top(), 0);
        assert_eq!(model.bottom(), 2);
        assert!(!model.is_skippable_row(&empty_pipe, 1));
        assert_eq!(model.next_data_row(&empty_pipe, 0), Some(1));
        assert_eq!(model.next_data_row(&empty_pipe, 1), Some(2));
    }

    #[test]
    fn ghostty_backed_snapshot_supports_table_detection_and_cell_analysis() {
        use crate::terminal::GhosttyEngine;

        let mut engine = GhosttyEngine::new(4, 24).expect("create Ghostty engine");
        engine
            .advance(b"| Name | Age |\r\n| --- | --- |\r\n| Ada  | 37  |")
            .expect("draw table");
        let snapshot = engine.normalized_snapshot();
        let model = detect(&snapshot, 2).expect("detect Ghostty-backed table");

        assert_eq!(model.header_row(), Some(0));
        assert_eq!(model.column_count(), 2);
        assert_eq!(model.header_text(&snapshot, 0).as_deref(), Some("Name"));
        assert_eq!(model.cell_text(&snapshot, 2, 0), "Ada");
        assert_eq!(model.cell_text(&snapshot, 2, 1), "37");
    }

    #[test]
    fn unicode_box_pipe_table_detects_headers_separators_and_cells() {
        let view = view_with_lines(
            6,
            24,
            &[
                "┌───────┬─────┐",
                "│ Label │ Qty │",
                "├───────┼─────┤",
                "│ alpha │ 10  │",
                "│ beta  │ 25  │",
                "└───────┴─────┘",
            ],
        );

        let model = detect(&view, 0).expect("detect unicode box table from top border");
        assert_eq!(model.top(), 0);
        assert_eq!(model.bottom(), 5);
        assert_eq!(model.header_row(), Some(1));
        assert_eq!(model.column_count(), 2);
        assert!(model.is_skippable_row(&view, 0));
        assert!(model.is_skippable_row(&view, 2));
        assert!(model.is_skippable_row(&view, 5));
        assert_eq!(model.header_text(&view, 0).as_deref(), Some("Label"));
        assert_eq!(model.header_text(&view, 1).as_deref(), Some("Qty"));
        assert_eq!(model.cell_text(&view, 3, 0), "alpha");
        assert_eq!(model.cell_text(&view, 3, 1), "10");
        assert_eq!(model.next_data_row(&view, 1), Some(3));
        assert_eq!(model.next_data_row(&view, 4), None);
    }

    #[test]
    fn escaped_pipe_delimiters_stay_inside_cells() {
        let view = view_with_lines(
            4,
            32,
            &[
                "| Key | Expr   |",
                "| --- | ------ |",
                r"| k1  | a \| b |",
                r"| k2  | c \\|  |",
            ],
        );

        let model = detect(&view, 2).expect("detect pipe table with escaped cell");
        assert_eq!(model.header_row(), Some(0));
        assert_eq!(model.column_count(), 2);
        assert_eq!(model.cell_text(&view, 2, 0), "k1");
        assert_eq!(model.cell_text(&view, 2, 1), r"a \| b");
        // Row 3 has an even number of backslashes (`\\|`), so the pipe splits into 3 cells
        // and ends the 2-column table at row 2.
        assert_eq!(model.bottom(), 2);
    }

    #[test]
    fn unicode_box_drawing_separators_require_three_structural_chars() {
        let view = view_with_lines(6, 24, &["┌──┬──┐", "├──┼──┤", "━━━╋━━━", "──", "--", "-"]);

        assert!(is_separator_row(&view, 0));
        assert!(is_separator_row(&view, 1));
        assert!(is_separator_row(&view, 2));
        assert!(!is_separator_row(&view, 3));
        assert!(!is_separator_row(&view, 4));
        assert!(!is_separator_row(&view, 5));
    }

    #[test]
    fn adjacent_single_space_command_line_is_excluded_from_fixed_width_table() {
        let view = view_with_lines(
            5,
            24,
            &["$ tool list", "ID   STATE", "a1   ready", "b2   idle", "$ "],
        );

        let model = detect(&view, 2).expect("detect fixed-width table");
        assert_eq!(model.top(), 1);
        assert_eq!(model.bottom(), 3);
        assert_eq!(model.header_row(), Some(1));
        assert_eq!(model.cell_text(&view, 2, 0), "a1");
        assert_eq!(model.cell_text(&view, 2, 1), "ready");
    }

    #[test]
    fn headerless_boxed_pipe_and_bottom_bordered_fixed_width_preserve_all_data_rows() {
        let pipe_view = view_with_lines(4, 16, &["┌──┬──┐", "│a │1 │", "│b │2 │", "└──┴──┘"]);
        let pipe_model = detect(&pipe_view, 1).expect("detect headerless boxed pipe table");
        assert_eq!(pipe_model.top(), 0);
        assert_eq!(pipe_model.bottom(), 3);
        assert_eq!(pipe_model.header_row(), None);
        assert_eq!(pipe_model.nearest_data_row(&pipe_view, 0), Some(1));
        assert_eq!(pipe_model.next_data_row(&pipe_view, 1), Some(2));
        assert_eq!(pipe_model.next_data_row(&pipe_view, 2), None);
        assert_eq!(pipe_model.cell_text(&pipe_view, 1, 0), "a");
        assert_eq!(pipe_model.cell_text(&pipe_view, 2, 1), "2");

        let fixed_view = view_with_lines(3, 16, &["1  2  3", "4  5  6", "-------"]);
        let fixed_model = detect(&fixed_view, 1).expect("detect bottom-bordered fixed-width table");
        assert_eq!(fixed_model.top(), 0);
        assert_eq!(fixed_model.bottom(), 2);
        assert_eq!(fixed_model.header_row(), None);
        assert_eq!(fixed_model.cell_text(&fixed_view, 0, 0), "1");
        assert_eq!(fixed_model.cell_text(&fixed_view, 1, 2), "6");
    }

    #[test]
    fn soft_wrapped_rows_do_not_form_live_table() {
        let view = view_with_lines(4, 14, &["alpha   beta   gamma", "delta   eps"]);
        assert!(view.screen().row_wrapped(0));
        assert!(detect(&view, 0).is_none());
        assert!(detect(&view, 1).is_none());
        assert!(detect(&view, 2).is_none());
    }

    #[test]
    fn combining_mark_on_pipe_keeps_cell_intact_in_live_mode() {
        let view = view_with_lines(
            3,
            32,
            &[
                "| A | B | C |",
                "|---|---|---|",
                "| a |\u{0301} b | c | d |",
            ],
        );
        let model = detect(&view, 2).expect("detect pipe table with combining mark");
        assert_eq!(model.column_count(), 3);
        assert_eq!(model.cell_text(&view, 2, 0), "a |\u{0301} b");
        assert_eq!(model.cell_text(&view, 2, 1), "c");
        assert_eq!(model.cell_text(&view, 2, 2), "d");
    }

    #[test]
    fn banner_rows_are_skippable_consistently_in_live_mode() {
        let pipe_view = view_with_lines(
            5,
            24,
            &[
                "| Name | Qty |",
                "| ---- | --- |",
                "| a    | 1   |",
                "| Section    |",
                "| b    | 2   |",
            ],
        );
        let pipe_model = detect(&pipe_view, 2).expect("detect pipe table with banner");
        assert!(pipe_model.is_skippable_row(&pipe_view, 3));
        assert_eq!(pipe_model.next_data_row(&pipe_view, 2), Some(4));

        let fixed_view = view_with_lines(4, 24, &["ID   VAL", "a    1", "Section", "b    2"]);
        let fixed_model = detect(&fixed_view, 1).expect("detect fixed table with banner");
        assert!(fixed_model.is_skippable_row(&fixed_view, 2));
        assert_eq!(fixed_model.next_data_row(&fixed_view, 1), Some(3));
    }

    #[test]
    fn sparse_bordered_pipe_rows_remain_navigable_in_live_mode() {
        let two_col = view_with_lines(
            5,
            24,
            &[
                "| Name  | Qty |",
                "| ----- | --- |",
                "| Alice |     |",
                "|       | 42  |",
                "| Bob   | 2   |",
            ],
        );
        let model = detect(&two_col, 2).expect("detect sparse 2-column pipe table");
        assert_eq!(model.header_row(), Some(0));
        assert_eq!(model.column_count(), 2);
        assert!(!model.is_skippable_row(&two_col, 2));
        assert!(!model.is_skippable_row(&two_col, 3));
        assert_eq!(model.next_data_row(&two_col, 0), Some(2));
        assert_eq!(model.nearest_data_row(&two_col, 2), Some(2));
        assert_eq!(model.next_data_row(&two_col, 2), Some(3));
        assert_eq!(model.next_data_row(&two_col, 3), Some(4));
        assert_eq!(model.prev_data_row(&two_col, 4), Some(3));
        assert_eq!(model.cell_text(&two_col, 2, 0), "Alice");
        assert_eq!(model.cell_text(&two_col, 2, 1), "");
        assert_eq!(model.cell_text(&two_col, 3, 0), "");
        assert_eq!(model.cell_text(&two_col, 3, 1), "42");
        assert_eq!(
            model.cell_bounds_for_row(3, 0).map(|span| span.start),
            Some(1)
        );
        assert_eq!(model.matched_column_for_row_col(3, 1), Some(0));
        assert_eq!(model.matched_column_for_row_col(3, 10), Some(1));

        let continuation = view_with_lines(
            4,
            24,
            &[
                "| Key | Note     |",
                "| --- | -------- |",
                "| k1  | line one |",
                "|     | line two |",
            ],
        );
        let cont_model = detect(&continuation, 3).expect("detect multi-line continuation");
        assert_eq!(cont_model.bottom(), 3);
        assert_eq!(
            cont_model.cell_bounds_for_row(3, 0).map(|span| span.start),
            Some(1)
        );
        assert_eq!(cont_model.matched_column_for_row_col(3, 1), Some(0));
        assert_eq!(cont_model.matched_column_for_row_col(3, 7), Some(1));
        assert_eq!(cont_model.cell_text(&continuation, 3, 0), "");
        assert_eq!(cont_model.cell_text(&continuation, 3, 1), "line two");

        let three_col = view_with_lines(
            5,
            24,
            &[
                "| A | B | C |",
                "| - | - | - |",
                "| x |   |   |",
                "| Section   |",
                "| y | z | 9 |",
            ],
        );
        let model3 = detect(&three_col, 2).expect("detect sparse 3-column pipe table");
        assert!(!model3.is_skippable_row(&three_col, 2));
        assert!(model3.is_skippable_row(&three_col, 3));
        assert_eq!(model3.next_data_row(&three_col, 2), Some(4));
        assert_eq!(model3.cell_text(&three_col, 2, 0), "x");
        assert_eq!(model3.cell_text(&three_col, 2, 1), "");
        assert_eq!(model3.cell_text(&three_col, 2, 2), "");
    }

    #[test]
    fn blank_detected_single_space_gutter_rows_are_not_skipped_in_live_mode() {
        let view = view_with_lines(
            5,
            24,
            &[
                "10  20  30",
                "400 50 600",
                "Section title",
                "70  80  90",
                "",
            ],
        );
        let model = detect(&view, 0).expect("detect blank-detected table");
        assert_eq!(model.header_row(), None);
        assert_eq!(model.column_count(), 3);
        assert!(!model.is_skippable_row(&view, 0));
        assert!(!model.is_skippable_row(&view, 1));
        assert!(model.is_skippable_row(&view, 2));
        assert!(!model.is_skippable_row(&view, 3));
        assert_eq!(model.cell_text(&view, 1, 0), "400");
        assert_eq!(model.cell_text(&view, 1, 1), "50");
        assert_eq!(model.cell_text(&view, 1, 2), "600");
        assert_eq!(model.next_data_row(&view, 0), Some(1));
        assert_eq!(model.next_data_row(&view, 1), Some(3));
        assert_eq!(model.prev_data_row(&view, 3), Some(1));

        let edge_rows = view_with_lines(
            6,
            24,
            &[
                "$ ps aux",
                "400 50 600",
                "10  20  30",
                "70  80  90",
                "400 50 600",
                "Done running job",
            ],
        );
        let edge_model = detect(&edge_rows, 2).expect("detect table with edge single-space rows");
        assert_eq!(edge_model.top(), 1);
        assert_eq!(edge_model.bottom(), 4);
        assert_eq!(edge_model.cell_text(&edge_rows, 1, 0), "400");
        assert_eq!(edge_model.cell_text(&edge_rows, 1, 1), "50");
        assert_eq!(edge_model.cell_text(&edge_rows, 1, 2), "600");
        assert_eq!(edge_model.cell_text(&edge_rows, 4, 0), "400");
        assert_eq!(edge_model.cell_text(&edge_rows, 4, 1), "50");
        assert_eq!(edge_model.cell_text(&edge_rows, 4, 2), "600");

        let unaligned_prose = view_with_lines(3, 16, &["10  20", "alpha beta", "30  40"]);
        let prose_model = detect(&unaligned_prose, 0).expect("detect table around prose");
        assert!(prose_model.is_skippable_row(&unaligned_prose, 1));

        let consecutive = view_with_lines(
            8,
            20,
            &[
                "$ ps aux",
                "700 80",
                "500 60",
                "10  20",
                "30  40",
                "500 60",
                "700 80",
                "Done running job",
            ],
        );
        let consec_model = detect(&consecutive, 3).expect("detect consecutive single-space edges");
        assert_eq!(consec_model.top(), 1);
        assert_eq!(consec_model.bottom(), 6);
        assert_eq!(consec_model.cell_text(&consecutive, 1, 0), "700");
        assert_eq!(consec_model.cell_text(&consecutive, 1, 1), "80");
        assert_eq!(consec_model.cell_text(&consecutive, 2, 0), "500");
        assert_eq!(consec_model.cell_text(&consecutive, 2, 1), "60");
        assert_eq!(consec_model.cell_text(&consecutive, 5, 0), "500");
        assert_eq!(consec_model.cell_text(&consecutive, 5, 1), "60");
        assert_eq!(consec_model.cell_text(&consecutive, 6, 0), "700");
        assert_eq!(consec_model.cell_text(&consecutive, 6, 1), "80");

        let opposite_offsets = view_with_lines(
            6,
            16,
            &["100 20", "10  20", "30  40", "30 400", "50 600", ""],
        );
        let offset_model = detect(&opposite_offsets, 1).expect("detect opposite gutter offsets");
        assert_eq!(offset_model.top(), 0);
        assert_eq!(offset_model.bottom(), 4);
        assert_eq!(offset_model.cell_text(&opposite_offsets, 0, 0), "100");
        assert_eq!(offset_model.cell_text(&opposite_offsets, 0, 1), "20");
        assert_eq!(offset_model.cell_text(&opposite_offsets, 3, 0), "30");
        assert_eq!(offset_model.cell_text(&opposite_offsets, 3, 1), "400");
        assert_eq!(offset_model.cell_text(&opposite_offsets, 4, 0), "50");
        assert_eq!(offset_model.cell_text(&opposite_offsets, 4, 1), "600");

        let single_header = view_with_lines(
            5,
            20,
            &[
                "Name   Val",
                "alpha1 100",
                "beta22 200",
                "gamma3 300",
                "Done running job",
            ],
        );
        let single_header_model =
            detect(&single_header, 0).expect("detect single-structural-row table");
        assert_eq!(single_header_model.top(), 0);
        assert_eq!(single_header_model.bottom(), 3);
        assert_eq!(
            single_header_model.cell_text(&single_header, 3, 0),
            "gamma3"
        );
        assert_eq!(single_header_model.cell_text(&single_header, 3, 1), "300");

        let single_struct_prose = view_with_lines(
            4,
            24,
            &["Name  Val", "alpha 100", "bravo 200", "Done running job"],
        );
        let strict_model =
            detect(&single_struct_prose, 0).expect("detect table without trailing prose");
        assert_eq!(strict_model.top(), 0);
        assert_eq!(strict_model.bottom(), 2);

        let multiword_single = view_with_lines(
            4,
            24,
            &["Name  Val", "alpha 100", "bravo two words", "gamma 300"],
        );
        let multiword_model = detect(&multiword_single, 0).expect("detect multiword aligned cell");
        assert_eq!(multiword_model.top(), 0);
        assert_eq!(multiword_model.bottom(), 3);
        assert_eq!(multiword_model.cell_text(&multiword_single, 2, 0), "bravo");
        assert_eq!(
            multiword_model.cell_text(&multiword_single, 2, 1),
            "two words"
        );
        assert_eq!(multiword_model.cell_text(&multiword_single, 3, 1), "300");

        let leading_prose =
            view_with_lines(4, 24, &["$ ps aux", "Name  Val", "alpha 100", "bravo 200"]);
        let lead_model = detect(&leading_prose, 1).expect("trim leading prose");
        assert_eq!(lead_model.top(), 1);
        assert_eq!(lead_model.bottom(), 3);
        assert_eq!(lead_model.header_row(), Some(1));

        let footer_deep = view_with_lines(
            12,
            24,
            &[
                "Name   Val",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "---",
                "Done running job",
            ],
        );
        let deep0 = detect(&footer_deep, 0).expect("enter deep footer table row 0");
        let deep7 = detect(&footer_deep, 7).expect("enter deep footer table row 7");
        assert_eq!(deep0.top(), 0);
        assert_eq!(deep0.bottom(), 9);
        assert_eq!(deep7.top(), 0);
        assert_eq!(deep7.bottom(), 9);
        assert!(detect(&footer_deep, 11).is_none());

        let numeric_plus_text =
            view_with_lines(4, 24, &["12  34", "123 ab", "456 cd", "Done running job"]);
        let num_text_model =
            detect(&numeric_plus_text, 0).expect("detect numeric table with aligned text");
        assert_eq!(num_text_model.top(), 0);
        assert_eq!(num_text_model.bottom(), 2);
        assert_eq!(num_text_model.header_row(), None);
        assert_eq!(num_text_model.cell_text(&numeric_plus_text, 1, 0), "123");
        assert_eq!(num_text_model.cell_text(&numeric_plus_text, 1, 1), "ab");
        assert_eq!(num_text_model.cell_text(&numeric_plus_text, 2, 0), "456");
        assert_eq!(num_text_model.cell_text(&numeric_plus_text, 2, 1), "cd");

        let footer_adjacent = view_with_lines(
            13,
            24,
            &[
                "Name   Val",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "alpha1 100",
                "---",
                "Code  Qty",
                "item  123",
            ],
        );
        let adj0 = detect(&footer_adjacent, 0).expect("enter first table at row 0");
        let adj9 = detect(&footer_adjacent, 9).expect("enter first table at row 9");
        assert_eq!(adj0.top(), 0);
        assert_eq!(adj0.bottom(), 9);
        assert_eq!(adj9.top(), 0);
        assert_eq!(adj9.bottom(), 9);
        assert_eq!(adj9.header_row(), Some(0));
        let adj11 = detect(&footer_adjacent, 11).expect("enter second table at row 11");
        let adj12 = detect(&footer_adjacent, 12).expect("enter second table at row 12");
        assert_eq!(adj11.header_row(), Some(11));
        assert_eq!(adj12.header_row(), Some(11));
        assert_eq!(adj12.bottom(), 12);

        let deep_single = view_with_lines(
            6,
            24,
            &[
                "Name   Val",
                "alpha1 100",
                "alpha2 200",
                "alpha3 300",
                "alpha4 400",
                "Done running job",
            ],
        );
        let at_top = detect(&deep_single, 0).expect("enter at row 0");
        let at_tail = detect(&deep_single, 4).expect("enter at row 4");
        assert_eq!(at_top.top(), 0);
        assert_eq!(at_top.bottom(), 4);
        assert_eq!(at_tail.top(), 0);
        assert_eq!(at_tail.bottom(), 4);
        assert_eq!(at_tail.cell_text(&deep_single, 4, 0), "alpha4");
        assert_eq!(at_tail.cell_text(&deep_single, 4, 1), "400");
        assert!(detect(&deep_single, 5).is_none());

        let indented = view_with_lines(4, 24, &["  12  34", "  56  78", "12345 ab", ""]);
        let indented_model = detect(&indented, 0).expect("detect indented table with wide edge");
        assert_eq!(indented_model.top(), 0);
        assert_eq!(indented_model.bottom(), 2);
        assert_eq!(indented_model.cell_text(&indented, 0, 0), "12");
        assert_eq!(indented_model.cell_text(&indented, 2, 0), "12345");
        assert_eq!(indented_model.cell_text(&indented, 2, 1), "ab");

        let indented_single = view_with_lines(4, 24, &["  12  34", "  560 ab", "12345 cd", ""]);
        let indented_single_model =
            detect(&indented_single, 0).expect("detect indented single-structural wide edge");
        assert_eq!(indented_single_model.top(), 0);
        assert_eq!(indented_single_model.bottom(), 2);
        assert_eq!(
            indented_single_model.cell_text(&indented_single, 0, 0),
            "12"
        );
        assert_eq!(
            indented_single_model.cell_text(&indented_single, 2, 0),
            "12345"
        );
        assert_eq!(
            indented_single_model.cell_text(&indented_single, 2, 1),
            "cd"
        );
    }

    #[test]
    fn single_cell_banner_keeps_two_headed_pipe_tables_separate_in_live_mode() {
        let view = view_with_lines(
            7,
            24,
            &[
                "| H1 | V1 |",
                "| -- | -- |",
                "| a1 | 10 |",
                "| Summary |",
                "| H2 | V2 |",
                "| -- | -- |",
                "| b1 | 20 |",
            ],
        );
        let first = detect(&view, 0).expect("first table");
        assert_eq!(first.top(), 0);
        assert_eq!(first.bottom(), 2);
        assert_eq!(first.header_row(), Some(0));

        let second = detect(&view, 6).expect("second table");
        assert_eq!(second.top(), 4);
        assert_eq!(second.bottom(), 6);
        assert_eq!(second.header_row(), Some(4));
    }

    #[test]
    fn manual_tabstop_tables_support_single_space_and_packed_rows_in_live_mode() {
        let single_space = view_with_lines(
            6,
            16,
            &[
                "$ cmd",
                "ID Val Tag",
                "a1 100 ok",
                "b2 200 go",
                "$ done",
                "$ ",
            ],
        );
        let model = detect_manual_from_header(&single_space, 1, &[3, 7])
            .expect("detect single-space manual table");
        assert_eq!(model.top(), 1);
        assert_eq!(model.bottom(), 3);
        assert_eq!(model.header_row(), Some(1));
        assert_eq!(model.column_count(), 3);
        assert!(!model.is_skippable_row(&single_space, 1));
        assert!(!model.is_skippable_row(&single_space, 2));
        assert!(!model.is_skippable_row(&single_space, 3));
        assert_eq!(model.next_data_row(&single_space, 1), Some(2));
        assert_eq!(model.next_data_row(&single_space, 2), Some(3));
        assert_eq!(model.next_data_row(&single_space, 3), None);
        assert_eq!(model.cell_text(&single_space, 2, 0), "a1");
        assert_eq!(model.cell_text(&single_space, 2, 1), "100");
        assert_eq!(model.cell_text(&single_space, 2, 2), "ok");
        assert_eq!(model.cell_text(&single_space, 3, 0), "b2");
        assert_eq!(model.cell_text(&single_space, 3, 1), "200");
        assert_eq!(model.cell_text(&single_space, 3, 2), "go");

        let packed = view_with_lines(
            4,
            16,
            &["DATE    LVMSG", "20261205INok", "--------", "20261206WRgo"],
        );
        let packed_model =
            detect_manual_from_header(&packed, 0, &[8, 10]).expect("detect packed manual table");
        assert_eq!(packed_model.top(), 0);
        assert_eq!(packed_model.bottom(), 3);
        assert!(!packed_model.is_skippable_row(&packed, 1));
        assert!(packed_model.is_skippable_row(&packed, 2));
        assert!(!packed_model.is_skippable_row(&packed, 3));
        assert_eq!(packed_model.next_data_row(&packed, 1), Some(3));
        assert_eq!(packed_model.cell_text(&packed, 1, 0), "20261205");
        assert_eq!(packed_model.cell_text(&packed, 1, 1), "IN");
        assert_eq!(packed_model.cell_text(&packed, 1, 2), "ok");

        let packed_three = view_with_lines(
            3,
            16,
            &["DATE    LVL MSG", "20261205INFok", "20261206WRNgo"],
        );
        let packed_three_model = detect_manual_from_header(&packed_three, 0, &[8, 11])
            .expect("detect mixed packed manual table");
        assert_eq!(packed_three_model.top(), 0);
        assert_eq!(packed_three_model.bottom(), 2);
        assert_eq!(
            packed_three_model.cell_text(&packed_three, 1, 0),
            "20261205"
        );
        assert_eq!(packed_three_model.cell_text(&packed_three, 1, 1), "INF");
        assert_eq!(packed_three_model.cell_text(&packed_three, 1, 2), "ok");

        for trailing in ["$ done", "Done running job", "job stopped"] {
            let mixed =
                view_with_lines(4, 24, &["ID VAL TAG", "a1 100 ok", "abc1234xyz", trailing]);
            let mixed_model =
                detect_manual_from_header(&mixed, 0, &[3, 7]).expect("detect packed after spaced");
            assert_eq!(mixed_model.top(), 0);
            assert_eq!(mixed_model.bottom(), 2);
            assert_eq!(mixed_model.cell_text(&mixed, 1, 0), "a1");
            assert_eq!(mixed_model.cell_text(&mixed, 1, 1), "100");
            assert_eq!(mixed_model.cell_text(&mixed, 1, 2), "ok");
            assert_eq!(mixed_model.cell_text(&mixed, 2, 0), "abc");
            assert_eq!(mixed_model.cell_text(&mixed, 2, 1), "1234");
            assert_eq!(mixed_model.cell_text(&mixed, 2, 2), "xyz");
        }
    }

    #[test]
    fn fixed_width_header_fallback_never_skips_numeric_first_row() {
        let view = view_with_lines(3, 16, &["1  2", "x  3", "----"]);
        let model = detect(&view, 0).expect("detect numeric-first fixed-width table");
        assert_eq!(model.header_row(), None);
        assert_eq!(model.nearest_data_row(&view, 0), Some(0));
        assert_eq!(model.next_data_row(&view, 0), Some(1));
        assert_eq!(model.cell_text(&view, 0, 0), "1");
        assert_eq!(model.cell_text(&view, 1, 0), "x");
    }

    #[test]
    fn manual_detection_rejects_soft_wrapped_header_row() {
        let wrapped = view_with_lines(4, 10, &["alpha   beta", "gamma   delta"]);
        assert!(wrapped.screen().row_wrapped(0));
        assert!(detect_manual_from_header(&wrapped, 0, &[8]).is_none());
        assert!(detect_manual_from_header(&wrapped, 1, &[8]).is_none());
    }
}
