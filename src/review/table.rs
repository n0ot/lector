// This is an original Lector implementation over ReviewDocument. Keep this
// module free of copied or translated GPL-licensed table-plugin code.
use super::document::ReviewDocument;
use crate::{
    speech::protocol::SoundCue,
    table::{DetectedTableKind, TabstopChange, Tabstops, detect_for_source, is_separator_text},
    terminal::HistoryPosition,
};
use std::{collections::BTreeMap, ops::Range};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum CellMove {
    Previous,
    Next,
    Up,
    Down,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum HeaderMode {
    FirstRow,
    NoHeader,
}

impl HeaderMode {
    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::FirstRow => Self::NoHeader,
            Self::NoHeader => Self::FirstRow,
        }
    }

    pub(crate) fn announcement(self) -> &'static str {
        match self {
            Self::FirstRow => "headers from first row",
            Self::NoHeader => "no header row; use custom names or column numbers",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TableSetup {
    top_row: usize,
    bottom_row: Option<usize>,
    right_edge: Option<u16>,
    header_mode: HeaderMode,
    tabstops: Tabstops,
    names: BTreeMap<u16, String>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum MarkerChange {
    Set,
    Cleared,
}

impl TableSetup {
    pub(crate) fn new(top_row: usize) -> Self {
        Self {
            top_row,
            bottom_row: None,
            right_edge: None,
            header_mode: HeaderMode::FirstRow,
            tabstops: Tabstops::default(),
            names: BTreeMap::new(),
        }
    }

    pub(crate) fn top_row(&self) -> usize {
        self.top_row
    }

    pub(crate) fn right_edge(&self) -> Option<u16> {
        self.right_edge
    }

    pub(crate) fn header_mode(&self) -> HeaderMode {
        self.header_mode
    }

    pub(crate) fn toggle_header_mode(&mut self) -> HeaderMode {
        self.header_mode = self.header_mode.toggle();
        self.header_mode
    }

    pub(crate) fn tabstops(&self) -> &[u16] {
        self.tabstops.as_slice()
    }

    pub(crate) fn toggle_tabstop(&mut self, col: u16) -> MarkerChange {
        match self.tabstops.toggle(col) {
            TabstopChange::Added => MarkerChange::Set,
            TabstopChange::Removed => MarkerChange::Cleared,
        }
    }

    pub(crate) fn tabstop_at_or_before(&self, col: u16) -> Option<(usize, u16)> {
        self.tabstops.at_or_before(col)
    }

    pub(crate) fn name(&self, tabstop: u16) -> Option<&str> {
        self.names.get(&tabstop).map(String::as_str)
    }

    pub(crate) fn set_name(&mut self, tabstop: u16, name: String) {
        let name = name.trim();
        if name.is_empty() {
            self.names.remove(&tabstop);
        } else {
            self.names.insert(tabstop, name.to_owned());
        }
    }

    pub(crate) fn toggle_bottom(&mut self, row: usize) -> MarkerChange {
        if self.bottom_row == Some(row) {
            self.bottom_row = None;
            MarkerChange::Cleared
        } else {
            self.bottom_row = Some(row);
            MarkerChange::Set
        }
    }

    pub(crate) fn toggle_right_edge(&mut self, col: u16) -> MarkerChange {
        if self.right_edge == Some(col) {
            self.right_edge = None;
            MarkerChange::Cleared
        } else {
            self.right_edge = Some(col);
            MarkerChange::Set
        }
    }
}

#[derive(Clone, Debug)]
struct CellSpan {
    start: u16,
    end: u16,
    text: String,
    links: Vec<Range<usize>>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RowKind {
    Header,
    Data(usize),
}

#[derive(Clone, Debug)]
struct TableRow {
    document_row: usize,
    left: u16,
    right: u16,
    kind: RowKind,
    cells: Vec<CellSpan>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct CellAddress {
    pub(crate) row: usize,
    pub(crate) column: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct ReviewTable {
    top: usize,
    bottom: usize,
    rows: Vec<TableRow>,
    row_lookup: Vec<Option<usize>>,
    labels: Vec<String>,
    row_header: Option<usize>,
}

impl ReviewTable {
    fn new(top: usize, bottom: usize, rows: Vec<TableRow>, labels: Vec<String>) -> Self {
        let mut row_lookup = vec![None; bottom.saturating_sub(top).saturating_add(1)];
        for (index, row) in rows.iter().enumerate() {
            if let Some(slot) = row_lookup.get_mut(row.document_row.saturating_sub(top)) {
                *slot = Some(index);
            }
        }
        Self {
            top,
            bottom,
            rows,
            row_lookup,
            labels,
            row_header: None,
        }
    }

    pub(crate) fn detect(document: &ReviewDocument, anchor: HistoryPosition) -> Option<Self> {
        let detected = detect_for_source(document, anchor.row)?;
        let mut data_number = 0usize;
        let mut rows = Vec::new();
        let mut header_cells = None;

        let mut push_row = |document_row: usize, left: u16, right: u16, cells: Vec<CellSpan>| {
            let kind = if Some(document_row) == detected.header_row {
                header_cells = Some(cells.clone());
                RowKind::Header
            } else {
                data_number += 1;
                RowKind::Data(data_number)
            };
            rows.push(TableRow {
                document_row,
                left,
                right,
                kind,
                cells,
            });
        };

        let column_count = match &detected.kind {
            DetectedTableKind::Pipe {
                rows: pipe_rows,
                columns,
                ..
            } => {
                for pipe_row in pipe_rows {
                    let cells = pipe_row
                        .cell_spans
                        .iter()
                        .map(|span| {
                            let (text, links) =
                                document.read_trimmed_range(pipe_row.row, span.start, span.end);
                            CellSpan {
                                start: span.start,
                                end: span.end,
                                text,
                                links,
                            }
                        })
                        .collect();
                    push_row(pipe_row.row, pipe_row.left, pipe_row.right, cells);
                }
                columns.len()
            }
            DetectedTableKind::FixedWidth {
                left,
                columns,
                rows: fixed_rows,
            } => {
                let right = document.capture_cols();
                for &row in fixed_rows {
                    let cells = columns
                        .iter()
                        .map(|col| {
                            let end = col.end().saturating_add(1).min(right);
                            let (text, links) = document.read_trimmed_range(row, col.start(), end);
                            CellSpan {
                                start: col.start(),
                                end,
                                text,
                                links,
                            }
                        })
                        .collect();
                    push_row(row, *left, right, cells);
                }
                columns.len()
            }
        };

        let labels = (0..column_count)
            .map(|column| {
                header_cells
                    .as_ref()
                    .and_then(|cells| cells.get(column))
                    .map(|cell| cell.text.trim())
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| fallback_label(column))
            })
            .collect();
        Some(ReviewTable::new(
            detected.top,
            detected.bottom,
            rows,
            labels,
        ))
    }

    pub(crate) fn from_setup(
        document: &ReviewDocument,
        setup: &TableSetup,
    ) -> Result<Self, &'static str> {
        let tabstops = setup.tabstops();
        if tabstops.len() < 2 {
            return Err("set at least two tabstops");
        }
        if setup
            .right_edge
            .is_some_and(|right| tabstops.last().is_some_and(|last| right < *last))
        {
            return Err("right edge cannot be before the last tabstop");
        }
        let bottom = match setup.bottom_row {
            Some(bottom) if bottom < setup.top_row => {
                return Err("bottom row cannot be above the first row");
            }
            Some(bottom) => bottom.min(document.row_count().saturating_sub(1)),
            None => infer_bottom(document, setup.top_row),
        };
        if (setup.top_row..=bottom).any(|row| row_is_soft_wrapped_part(document, row)) {
            return Err("wrapped table rows are not supported");
        }
        let right = setup
            .right_edge
            .map(|edge| edge.saturating_add(1).min(document.capture_cols()))
            .unwrap_or(document.capture_cols());
        let mut rows = Vec::new();
        let mut header_cells = None;
        let mut data_number = 0usize;
        for row in setup.top_row..=bottom {
            let cells = fixed_cells(document, row, tabstops, right);
            if row == setup.top_row && setup.header_mode == HeaderMode::FirstRow {
                header_cells = Some(cells.clone());
                rows.push(TableRow {
                    document_row: row,
                    left: tabstops[0],
                    right,
                    kind: RowKind::Header,
                    cells,
                });
            } else if is_separator_text(&document.line_text(row)) {
                continue;
            } else {
                data_number += 1;
                rows.push(TableRow {
                    document_row: row,
                    left: tabstops[0],
                    right,
                    kind: RowKind::Data(data_number),
                    cells,
                });
            }
        }
        if !rows.iter().any(|row| matches!(row.kind, RowKind::Data(_))) {
            return Err("table must contain at least one data row");
        }
        let labels = (0..tabstops.len())
            .map(|column| match setup.header_mode {
                HeaderMode::FirstRow => header_cells
                    .as_ref()
                    .and_then(|cells| cells.get(column))
                    .map(|cell| cell.text.trim())
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| fallback_label(column)),
                HeaderMode::NoHeader => setup
                    .name(tabstops[column])
                    .map(str::to_owned)
                    .unwrap_or_else(|| fallback_label(column)),
            })
            .collect();
        Ok(Self::new(setup.top_row, bottom, rows, labels))
    }

    pub(crate) fn dimensions(&self) -> (usize, usize) {
        (
            self.rows
                .iter()
                .filter(|row| matches!(row.kind, RowKind::Data(_)))
                .count(),
            self.labels.len(),
        )
    }

    pub(crate) fn cell_at(&self, position: HistoryPosition) -> Option<CellAddress> {
        let row = *self
            .row_lookup
            .get(position.row.checked_sub(self.top)?)?
            .as_ref()?;
        let source = &self.rows[row];
        if position.col < source.left || position.col >= source.right {
            return None;
        }
        let column = source.cells.iter().enumerate().find_map(|(index, cell)| {
            let next_start = source
                .cells
                .get(index + 1)
                .map_or(source.right, |next| next.start);
            (position.col >= cell.start && position.col < next_start).then_some(index)
        })?;
        Some(CellAddress { row, column })
    }

    pub(crate) fn nearest_cell(&self, position: HistoryPosition) -> Option<CellAddress> {
        if let Some(address) = self.cell_at(position) {
            return Some(address);
        }
        let next = self
            .rows
            .partition_point(|row| row.document_row < position.row);
        let row = match (next.checked_sub(1), self.rows.get(next)) {
            (Some(previous), Some(following))
                if self.rows[previous].document_row.abs_diff(position.row)
                    <= following.document_row.abs_diff(position.row) =>
            {
                previous
            }
            (_, Some(_)) => next,
            (Some(previous), None) => previous,
            (None, None) => return None,
        };
        let source = &self.rows[row];
        let column = source
            .cells
            .partition_point(|cell| cell.start <= position.col)
            .saturating_sub(1)
            .min(source.cells.len().saturating_sub(1));
        Some(CellAddress { row, column })
    }

    pub(crate) fn reentry_cell(
        &self,
        position: HistoryPosition,
        movement: CellMove,
    ) -> Option<CellAddress> {
        match movement {
            CellMove::Previous => self
                .rows
                .iter()
                .enumerate()
                .rev()
                .find_map(|(row, source)| {
                    if source.document_row < position.row {
                        return source
                            .cells
                            .len()
                            .checked_sub(1)
                            .map(|column| CellAddress { row, column });
                    }
                    if source.document_row != position.row {
                        return None;
                    }
                    source
                        .cells
                        .iter()
                        .rposition(|cell| cell.start < position.col)
                        .map(|column| CellAddress { row, column })
                }),
            CellMove::Next => self.rows.iter().enumerate().find_map(|(row, source)| {
                if source.document_row > position.row {
                    return (!source.cells.is_empty()).then_some(CellAddress { row, column: 0 });
                }
                if source.document_row != position.row {
                    return None;
                }
                source
                    .cells
                    .iter()
                    .position(|cell| cell.start > position.col)
                    .map(|column| CellAddress { row, column })
            }),
            CellMove::Up => {
                let row = self
                    .rows
                    .iter()
                    .rposition(|source| source.document_row < position.row)?;
                Some(CellAddress {
                    row,
                    column: self.column_at_or_before(row, position.col),
                })
            }
            CellMove::Down => {
                let row = self
                    .rows
                    .iter()
                    .position(|source| source.document_row > position.row)?;
                Some(CellAddress {
                    row,
                    column: self.column_at_or_before(row, position.col),
                })
            }
        }
    }

    fn column_at_or_before(&self, row: usize, col: u16) -> usize {
        self.rows[row]
            .cells
            .partition_point(|cell| cell.start <= col)
            .saturating_sub(1)
            .min(self.rows[row].cells.len().saturating_sub(1))
    }

    pub(crate) fn move_cell(
        &self,
        mut address: CellAddress,
        movement: CellMove,
        count: usize,
    ) -> Option<CellAddress> {
        let original = address;
        for _ in 0..count {
            address = match movement {
                CellMove::Previous if address.column > 0 => CellAddress {
                    row: address.row,
                    column: address.column - 1,
                },
                CellMove::Previous if address.row > 0 => CellAddress {
                    row: address.row - 1,
                    column: self.rows[address.row - 1].cells.len().saturating_sub(1),
                },
                CellMove::Next if address.column + 1 < self.rows[address.row].cells.len() => {
                    CellAddress {
                        row: address.row,
                        column: address.column + 1,
                    }
                }
                CellMove::Next if address.row + 1 < self.rows.len() => CellAddress {
                    row: address.row + 1,
                    column: 0,
                },
                CellMove::Up if address.row > 0 => CellAddress {
                    row: address.row - 1,
                    column: address
                        .column
                        .min(self.rows[address.row - 1].cells.len().saturating_sub(1)),
                },
                CellMove::Down if address.row + 1 < self.rows.len() => CellAddress {
                    row: address.row + 1,
                    column: address
                        .column
                        .min(self.rows[address.row + 1].cells.len().saturating_sub(1)),
                },
                _ => break,
            };
        }
        (address != original).then_some(address)
    }

    pub(crate) fn position_for_cell(
        &self,
        document: &ReviewDocument,
        address: CellAddress,
    ) -> HistoryPosition {
        let row = &self.rows[address.row];
        let cell = &row.cells[address.column];
        let col = document
            .first_text_col(row.document_row, cell.start, cell.end)
            .unwrap_or(cell.start);
        HistoryPosition {
            row: row.document_row,
            col,
        }
    }

    pub(crate) fn row_number(&self, address: CellAddress) -> Option<usize> {
        match self.rows[address.row].kind {
            RowKind::Header => None,
            RowKind::Data(number) => Some(number),
        }
    }

    pub(crate) fn is_header(&self, address: CellAddress) -> bool {
        self.rows[address.row].kind == RowKind::Header
    }

    pub(crate) fn label(&self, address: CellAddress) -> &str {
        self.labels
            .get(address.column)
            .map(String::as_str)
            .unwrap_or("column")
    }

    pub(crate) fn label_with_links(&self, address: CellAddress) -> (&str, &[Range<usize>]) {
        let label = self.label(address);
        let links = self
            .rows
            .first()
            .filter(|row| matches!(row.kind, RowKind::Header))
            .and_then(|row| row.cells.get(address.column))
            .map_or(&[][..], |cell| cell.links.as_slice());
        (label, links)
    }

    #[cfg(test)]
    pub(crate) fn text(&self, address: CellAddress) -> &str {
        self.text_with_links(address).0
    }

    pub(crate) fn text_with_links(&self, address: CellAddress) -> (&str, &[Range<usize>]) {
        self.rows[address.row]
            .cells
            .get(address.column)
            .map_or(("", &[]), |cell| {
                (cell.text.as_str(), cell.links.as_slice())
            })
    }

    pub(crate) fn toggle_row_header(&mut self, column: usize) -> bool {
        if self.row_header == Some(column) {
            self.row_header = None;
            false
        } else {
            self.row_header = Some(column);
            true
        }
    }

    pub(crate) fn row_header_column(&self) -> Option<usize> {
        self.row_header
    }

    #[cfg(test)]
    pub(crate) fn row_header_text(&self, address: CellAddress) -> Option<&str> {
        self.row_header_with_links(address).map(|(text, _)| text)
    }

    pub(crate) fn row_header_with_links(
        &self,
        address: CellAddress,
    ) -> Option<(&str, &[Range<usize>])> {
        let column = self.row_header?;
        self.rows[address.row]
            .cells
            .get(column)
            .map(|cell| (cell.text.as_str(), cell.links.as_slice()))
    }

    pub(crate) fn contains_row(&self, row: usize) -> bool {
        row >= self.top && row <= self.bottom
    }

    pub(crate) fn is_structural_row(&self, row: usize) -> bool {
        self.contains_row(row)
            && self
                .row_lookup
                .get(row.saturating_sub(self.top))
                .is_some_and(Option::is_none)
    }

    pub(crate) fn edge_announcement(&self, movement: CellMove) -> (SoundCue, &'static str) {
        match movement {
            CellMove::Previous | CellMove::Up => (SoundCue::Top, "top of table"),
            CellMove::Next | CellMove::Down => (SoundCue::Bottom, "bottom of table"),
        }
    }
}

fn fallback_label(column: usize) -> String {
    format!("column {}", column + 1)
}

fn infer_bottom(document: &ReviewDocument, top: usize) -> usize {
    let mut bottom = top.min(document.row_count().saturating_sub(1));
    while bottom + 1 < document.row_count() {
        if document.line_text(bottom + 1).trim().is_empty() {
            break;
        }
        bottom += 1;
    }
    bottom
}

fn fixed_cells(document: &ReviewDocument, row: usize, starts: &[u16], right: u16) -> Vec<CellSpan> {
    starts
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, start)| *start < right)
        .map(|(index, start)| {
            let end = starts.get(index + 1).copied().unwrap_or(right).min(right);
            let (text, links) = document.read_trimmed_range(row, start, end);
            CellSpan {
                start,
                end,
                text,
                links,
            }
        })
        .collect()
}

fn row_is_soft_wrapped_part(document: &ReviewDocument, row: usize) -> bool {
    document.is_wrapped_row(row)
        || row
            .checked_sub(1)
            .is_some_and(|previous| document.is_wrapped_row(previous))
}

#[cfg(test)]
mod tests {
    use super::{CellMove, HeaderMode, MarkerChange, ReviewTable, TableSetup};
    use crate::{review::document::ReviewDocument, terminal::HistoryPosition};

    fn document(text: &[u8]) -> ReviewDocument {
        ReviewDocument::from_text(12, 80, text)
    }

    #[test]
    fn manual_setup_uses_explicit_starts_names_and_bounds() {
        let document = document(
            b"junk NAME      AGE       note ignored\r\njunk Alice     37        ok   ignored",
        );
        let mut setup = TableSetup::new(0);
        setup.toggle_header_mode();
        assert_eq!(setup.header_mode(), HeaderMode::NoHeader);
        assert_eq!(setup.toggle_tabstop(5), MarkerChange::Set);
        setup.toggle_tabstop(15);
        setup.toggle_tabstop(25);
        setup.set_name(5, "name".to_owned());
        setup.set_name(15, "age".to_owned());
        setup.toggle_bottom(1);
        setup.toggle_right_edge(29);

        let table = ReviewTable::from_setup(&document, &setup).expect("manual table");
        assert_eq!(table.dimensions(), (2, 3));
        let first = table
            .nearest_cell(HistoryPosition { row: 0, col: 5 })
            .unwrap();
        assert_eq!(table.label(first), "name");
        let third = table
            .move_cell(first, CellMove::Next, 2)
            .expect("third cell");
        assert_eq!(table.label(third), "column 3");
        assert_eq!(table.text(third), "note");
    }

    #[test]
    fn pipe_detection_skips_separator_and_numbers_data_rows() {
        let document =
            document(b"| NAME | AGE |\r\n| ---- | --- |\r\n| Alice | 37 |\r\n| Bob | 42 |");
        let table =
            ReviewTable::detect(&document, HistoryPosition { row: 2, col: 3 }).expect("pipe table");
        assert_eq!(table.dimensions(), (2, 2));
        let alice = table
            .nearest_cell(HistoryPosition { row: 2, col: 3 })
            .unwrap();
        assert_eq!(table.row_number(alice), Some(1));
        assert_eq!(table.label(alice), "NAME");
        let age = table.move_cell(alice, CellMove::Next, 1).unwrap();
        assert_eq!(table.label(age), "AGE");
        assert_eq!(table.text(age), "37");
    }

    #[test]
    fn removing_and_readding_tabstop_preserves_draft_name() {
        let mut setup = TableSetup::new(0);
        setup.toggle_tabstop(4);
        setup.set_name(4, "name".to_owned());
        setup.toggle_tabstop(4);
        setup.toggle_tabstop(4);
        assert_eq!(setup.name(4), Some("name"));
    }

    #[test]
    fn manual_right_edge_is_inclusive_and_ignores_following_text() {
        let document = document(b"aa  bbTAIL\r\ncc  ddTAIL");
        let mut setup = TableSetup::new(0);
        setup.toggle_header_mode();
        setup.toggle_tabstop(0);
        setup.toggle_tabstop(4);
        setup.toggle_bottom(1);
        setup.toggle_right_edge(5);

        let table = ReviewTable::from_setup(&document, &setup).expect("manual table");
        let first = table
            .cell_at(HistoryPosition { row: 0, col: 0 })
            .expect("first cell");
        let second = table.move_cell(first, CellMove::Next, 1).unwrap();
        assert_eq!(table.text(second), "bb");
        assert!(table.cell_at(HistoryPosition { row: 0, col: 6 }).is_none());
    }

    #[test]
    fn row_header_toggles_between_one_column_and_off() {
        let document = document(b"NAME  AGE\r\nAlice 37");
        let table = ReviewTable::detect(&document, HistoryPosition { row: 1, col: 0 })
            .expect("fixed-width table");
        let mut table = table;
        let name = table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("name cell");
        let age = table.move_cell(name, CellMove::Next, 1).unwrap();

        assert!(table.toggle_row_header(name.column));
        assert_eq!(table.row_header_column(), Some(name.column));
        assert_eq!(table.row_header_text(age), Some("Alice"));
        assert!(table.toggle_row_header(age.column));
        assert_eq!(table.row_header_column(), Some(age.column));
        assert!(!table.toggle_row_header(age.column));
        assert_eq!(table.row_header_column(), None);
    }

    #[test]
    fn directional_reentry_skips_structural_rows_and_respects_edges() {
        let document = document(b"  A  1\r\n-------\r\n  B  2");
        let mut setup = TableSetup::new(0);
        setup.toggle_header_mode();
        setup.toggle_tabstop(2);
        setup.toggle_tabstop(5);
        setup.toggle_bottom(2);
        let table = ReviewTable::from_setup(&document, &setup).expect("manual table");

        let from_left = table
            .reentry_cell(HistoryPosition { row: 2, col: 0 }, CellMove::Next)
            .unwrap();
        assert_eq!(table.text(from_left), "B");
        let from_right = table
            .reentry_cell(HistoryPosition { row: 0, col: 79 }, CellMove::Previous)
            .unwrap();
        assert_eq!(table.text(from_right), "1");
        let up = table
            .reentry_cell(HistoryPosition { row: 1, col: 5 }, CellMove::Up)
            .unwrap();
        assert_eq!(table.text(up), "1");
        let down = table
            .reentry_cell(HistoryPosition { row: 1, col: 2 }, CellMove::Down)
            .unwrap();
        assert_eq!(table.text(down), "B");
    }

    #[test]
    fn unicode_pipe_table_with_box_drawing_borders_maps_headers_and_structural_rows() {
        let document = document(
            "┌───────┬─────┐\r\n│ Label │ Qty │\r\n├───────┼─────┤\r\n│ alpha │ 10  │\r\n│ beta  │ 25  │\r\n└───────┴─────┘"
                .as_bytes(),
        );
        let table = ReviewTable::detect(&document, HistoryPosition { row: 3, col: 3 })
            .expect("unicode box pipe table");
        assert_eq!(table.dimensions(), (2, 2));
        assert!(table.is_structural_row(0));
        assert!(table.is_structural_row(2));
        assert!(table.is_structural_row(5));

        let first = table
            .cell_at(HistoryPosition { row: 3, col: 3 })
            .expect("alpha cell");
        assert_eq!(table.row_number(first), Some(1));
        assert_eq!(table.label(first), "Label");
        assert_eq!(table.text(first), "alpha");

        let qty = table.move_cell(first, CellMove::Next, 1).expect("qty");
        assert_eq!(table.label(qty), "Qty");
        assert_eq!(table.text(qty), "10");

        let second_row = table.move_cell(qty, CellMove::Next, 1).expect("beta");
        assert_eq!(table.row_number(second_row), Some(2));
        assert_eq!(table.text(second_row), "beta");
    }

    #[test]
    fn escaped_pipes_stay_within_review_cells() {
        let document = document_crlf(&[
            r"| Key | Pattern |",
            r"| --- | ------- |",
            r"| k1  | x \| y  |",
            r"| k2  | z       |",
        ]);
        let table =
            ReviewTable::detect(&document, HistoryPosition { row: 2, col: 2 }).expect("pipe table");
        assert_eq!(table.dimensions(), (2, 2));
        let k1 = table
            .cell_at(HistoryPosition { row: 2, col: 2 })
            .expect("k1 cell");
        let pattern = table.move_cell(k1, CellMove::Next, 1).expect("pattern");
        assert_eq!(table.label(pattern), "Pattern");
        assert_eq!(table.text(pattern), r"x \| y");
    }

    #[test]
    fn real_world_fixed_width_cli_tables_detect_headers_and_multiword_cells_in_review() {
        let df_doc = document_crlf(&[
            "Mount      Blocks    Used  Avail  Use%  Target",
            "/dev/a     102400    4096  98304    4%  /",
            "/dev/b      51200    2048  49152    4%  /var",
        ]);
        let df_table = ReviewTable::detect(&df_doc, HistoryPosition { row: 1, col: 0 })
            .expect("df-style table");
        assert_eq!(df_table.dimensions(), (2, 6));
        let first = df_table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("first cell");
        assert_eq!(df_table.label(first), "Mount");
        assert_eq!(df_table.text(first), "/dev/a");
        let use_pct = df_table.move_cell(first, CellMove::Next, 4).expect("Use%");
        assert_eq!(df_table.label(use_pct), "Use%");
        assert_eq!(df_table.text(use_pct), "4%");

        let docker_doc = document_crlf(&[
            "ITEM ID   SOURCE              AGE           STATE",
            "111111    registry/app:1      3 hours ago   Up 10 seconds",
            "222222    registry/worker:2   2 days ago    Up 5 minutes",
        ]);
        let docker_table = ReviewTable::detect(&docker_doc, HistoryPosition { row: 1, col: 0 })
            .expect("docker-style table");
        assert_eq!(docker_table.dimensions(), (2, 4));
        let item = docker_table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("item cell");
        let age = docker_table
            .move_cell(item, CellMove::Next, 2)
            .expect("AGE");
        assert_eq!(docker_table.label(age), "AGE");
        assert_eq!(docker_table.text(age), "3 hours ago");
        let state = docker_table
            .move_cell(age, CellMove::Next, 1)
            .expect("STATE");
        assert_eq!(docker_table.label(state), "STATE");
        assert_eq!(docker_table.text(state), "Up 10 seconds");
    }

    #[test]
    fn wrapped_lines_stop_review_table_detection_and_preserve_history_positions() {
        let doc = ReviewDocument::from_text(
            4,
            24,
            b"scrollback intro\r\nID    STATE\r\na1    ready\r\nb2    idle\r\nthis-line-is-longer-than-twenty-four-columns",
        );
        let table = ReviewTable::detect(&doc, HistoryPosition { row: 2, col: 0 })
            .expect("scrollback fixed-width table");
        assert_eq!(table.dimensions(), (2, 2));
        let a1 = table
            .cell_at(HistoryPosition { row: 2, col: 0 })
            .expect("a1 cell");
        assert_eq!(table.label(a1), "ID");
        assert_eq!(table.text(a1), "a1");
        let state = table.move_cell(a1, CellMove::Next, 1).expect("state");
        assert_eq!(table.label(state), "STATE");
        assert_eq!(table.text(state), "ready");
        assert_eq!(
            table.position_for_cell(&doc, state),
            HistoryPosition { row: 2, col: 6 }
        );
        // Wrapped line at row 4..=5 is excluded.
        assert!(!table.contains_row(4));
    }

    #[test]
    fn headerless_boxed_pipe_and_bottom_bordered_fixed_width_preserve_data_rows() {
        let pipe_doc = document_crlf(&["┌──┬──┐", "│a │1 │", "│b │2 │", "└──┴──┘"]);
        let pipe_table = ReviewTable::detect(&pipe_doc, HistoryPosition { row: 1, col: 1 })
            .expect("headerless boxed pipe table");
        assert_eq!(pipe_table.dimensions(), (2, 2));
        assert!(pipe_table.is_structural_row(0));
        assert!(pipe_table.is_structural_row(3));
        let first = pipe_table
            .cell_at(HistoryPosition { row: 1, col: 1 })
            .expect("row 1 col 0");
        assert_eq!(pipe_table.row_number(first), Some(1));
        assert_eq!(pipe_table.label(first), "column 1");
        assert_eq!(pipe_table.text(first), "a");
        let second = pipe_table
            .cell_at(HistoryPosition { row: 2, col: 4 })
            .expect("row 2 col 1");
        assert_eq!(pipe_table.row_number(second), Some(2));
        assert_eq!(pipe_table.text(second), "2");

        let fixed_doc = document_crlf(&["1  2  3", "4  5  6", "-------"]);
        let fixed_table = ReviewTable::detect(&fixed_doc, HistoryPosition { row: 1, col: 0 })
            .expect("bottom-bordered fixed-width table");
        assert_eq!(fixed_table.dimensions(), (2, 3));
        assert!(fixed_table.is_structural_row(2));
        let f_first = fixed_table
            .cell_at(HistoryPosition { row: 0, col: 0 })
            .expect("first cell");
        assert_eq!(fixed_table.row_number(f_first), Some(1));
        assert_eq!(fixed_table.label(f_first), "column 1");
        assert_eq!(fixed_table.text(f_first), "1");
    }

    #[test]
    fn banner_rows_are_excluded_from_review_data_rows() {
        let fixed_doc = document_crlf(&["ID   VAL", "a    1", "Section", "b    2"]);
        let fixed_table = ReviewTable::detect(&fixed_doc, HistoryPosition { row: 1, col: 0 })
            .expect("fixed-width table with banner");
        assert_eq!(fixed_table.dimensions(), (2, 2));
        assert!(fixed_table.is_structural_row(2));
        let b = fixed_table
            .cell_at(HistoryPosition { row: 3, col: 0 })
            .expect("b cell");
        assert_eq!(fixed_table.row_number(b), Some(2));
        assert_eq!(fixed_table.text(b), "b");

        let pipe_doc = document_crlf(&[
            "| Name | Qty |",
            "| ---- | --- |",
            "| a    | 1   |",
            "| Section    |",
            "| b    | 2   |",
        ]);
        let pipe_table = ReviewTable::detect(&pipe_doc, HistoryPosition { row: 2, col: 2 })
            .expect("pipe table with banner");
        assert_eq!(pipe_table.dimensions(), (2, 2));
        assert!(pipe_table.is_structural_row(3));
        let p_b = pipe_table
            .cell_at(HistoryPosition { row: 4, col: 2 })
            .expect("b cell");
        assert_eq!(pipe_table.row_number(p_b), Some(2));
        assert_eq!(pipe_table.text(p_b), "b");

        let boxed_doc = document_crlf(&[
            "┌───────────────┐",
            "│ Summary       │",
            "├───────┬───────┤",
            "│ Label │ Qty   │",
            "├───────┼───────┤",
            "│ alpha │ 10    │",
            "└───────┴───────┘",
        ]);
        let boxed_table = ReviewTable::detect(&boxed_doc, HistoryPosition { row: 5, col: 2 })
            .expect("boxed pipe table with title banner");
        assert_eq!(boxed_table.dimensions(), (1, 2));
        assert!(boxed_table.is_structural_row(1));
        let alpha = boxed_table
            .cell_at(HistoryPosition { row: 5, col: 2 })
            .expect("alpha cell");
        assert_eq!(boxed_table.label(alpha), "Label");
        assert_eq!(boxed_table.row_number(alpha), Some(1));
        assert_eq!(boxed_table.text(alpha), "alpha");
    }

    #[test]
    fn sparse_bordered_pipe_rows_keep_row_numbers_and_cells_in_review() {
        let doc = document_crlf(&[
            "| Name  | Qty |",
            "| ----- | --- |",
            "| Alice |     |",
            "|       | 42  |",
            "| Bob   | 2   |",
        ]);
        let table = ReviewTable::detect(&doc, HistoryPosition { row: 2, col: 2 })
            .expect("sparse 2-column pipe table");
        assert_eq!(table.dimensions(), (3, 2));
        assert!(!table.is_structural_row(2));
        assert!(!table.is_structural_row(3));

        let alice = table
            .cell_at(HistoryPosition { row: 2, col: 2 })
            .expect("alice cell");
        assert_eq!(table.row_number(alice), Some(1));
        assert_eq!(table.text(alice), "Alice");

        let alice_qty = table
            .move_cell(alice, CellMove::Next, 1)
            .expect("empty qty");
        assert_eq!(table.row_number(alice_qty), Some(1));
        assert_eq!(table.text(alice_qty), "");

        let row2_name = table
            .move_cell(alice_qty, CellMove::Next, 1)
            .expect("row 2 name");
        assert_eq!(table.row_number(row2_name), Some(2));
        assert_eq!(table.text(row2_name), "");

        let row2_qty = table
            .move_cell(row2_name, CellMove::Next, 1)
            .expect("row 2 qty");
        assert_eq!(table.row_number(row2_qty), Some(2));
        assert_eq!(table.text(row2_qty), "42");

        let bob = table.move_cell(row2_qty, CellMove::Next, 1).expect("bob");
        assert_eq!(table.row_number(bob), Some(3));
        assert_eq!(table.text(bob), "Bob");

        let row2_col0_start = table
            .cell_at(HistoryPosition { row: 3, col: 1 })
            .expect("sparse continuation col 0 start");
        assert_eq!(table.row_number(row2_col0_start), Some(2));
        assert_eq!(row2_col0_start.column, 0);
        assert_eq!(table.text(row2_col0_start), "");

        let row2_col1_start = table
            .cell_at(HistoryPosition { row: 3, col: 10 })
            .expect("sparse continuation col 1 start");
        assert_eq!(table.row_number(row2_col1_start), Some(2));
        assert_eq!(row2_col1_start.column, 1);
        assert_eq!(table.text(row2_col1_start), "42");

        let multiline = document_crlf(&[
            "| Key | Note     |",
            "| --- | -------- |",
            "| k1  | line one |",
            "|     | line two |",
        ]);
        let multi_table = ReviewTable::detect(&multiline, HistoryPosition { row: 3, col: 1 })
            .expect("multi-line sparse pipe table");
        assert_eq!(multi_table.dimensions(), (2, 2));
        let cont_c0 = multi_table
            .cell_at(HistoryPosition { row: 3, col: 1 })
            .expect("continuation row col 0 start");
        assert_eq!(cont_c0.column, 0);
        assert_eq!(multi_table.row_number(cont_c0), Some(2));
        assert_eq!(multi_table.text(cont_c0), "");
        let cont_c1 = multi_table
            .cell_at(HistoryPosition { row: 3, col: 7 })
            .expect("continuation row col 1 start");
        assert_eq!(cont_c1.column, 1);
        assert_eq!(multi_table.text(cont_c1), "line two");
    }

    #[test]
    fn blank_detected_fixed_width_single_space_gutter_row_is_preserved_in_review() {
        let doc = document_crlf(&["10  20  30", "400 50 600", "Section title", "70  80  90"]);
        let table = ReviewTable::detect(&doc, HistoryPosition { row: 0, col: 0 })
            .expect("blank-detected fixed-width table");
        assert_eq!(table.dimensions(), (3, 3));
        assert!(!table.is_structural_row(1));
        assert!(table.is_structural_row(2));

        let mid_col0 = table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("row 1 col 0");
        let mid_col1 = table
            .cell_at(HistoryPosition { row: 1, col: 4 })
            .expect("row 1 col 1");
        let mid_col2 = table
            .cell_at(HistoryPosition { row: 1, col: 7 })
            .expect("row 1 col 2");
        assert_eq!(table.row_number(mid_col0), Some(2));
        assert_eq!(table.text(mid_col0), "400");
        assert_eq!(table.row_number(mid_col1), Some(2));
        assert_eq!(table.text(mid_col1), "50");
        assert_eq!(table.row_number(mid_col2), Some(2));
        assert_eq!(table.text(mid_col2), "600");

        let last_col0 = table
            .cell_at(HistoryPosition { row: 3, col: 0 })
            .expect("row 3 col 0");
        assert_eq!(table.row_number(last_col0), Some(3));
        assert_eq!(table.text(last_col0), "70");

        let edge_doc = document_crlf(&[
            "$ ps aux",
            "400 50 600",
            "10  20  30",
            "70  80  90",
            "400 50 600",
            "Done running job",
        ]);
        let edge_table = ReviewTable::detect(&edge_doc, HistoryPosition { row: 2, col: 0 })
            .expect("blank-detected table with leading/trailing single-space rows");
        assert_eq!(edge_table.dimensions(), (4, 3));
        assert!(!edge_table.contains_row(0));
        assert!(!edge_table.contains_row(5));
        let first_c0 = edge_table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("leading single-space col 0");
        let first_c2 = edge_table
            .cell_at(HistoryPosition { row: 1, col: 7 })
            .expect("leading single-space col 2");
        let last_c0 = edge_table
            .cell_at(HistoryPosition { row: 4, col: 0 })
            .expect("trailing single-space col 0");
        let last_c2 = edge_table
            .cell_at(HistoryPosition { row: 4, col: 7 })
            .expect("trailing single-space col 2");
        assert_eq!(edge_table.text(first_c0), "400");
        assert_eq!(edge_table.text(first_c2), "600");
        assert_eq!(edge_table.text(last_c0), "400");
        assert_eq!(edge_table.text(last_c2), "600");

        let consecutive_doc = document_crlf(&[
            "$ ps aux",
            "700 80",
            "500 60",
            "10  20",
            "30  40",
            "500 60",
            "700 80",
            "Done running job",
        ]);
        let consec_table =
            ReviewTable::detect(&consecutive_doc, HistoryPosition { row: 3, col: 0 })
                .expect("consecutive edge rows in review");
        assert_eq!(consec_table.dimensions(), (6, 2));
        assert!(!consec_table.contains_row(0));
        assert!(!consec_table.contains_row(7));
        assert_eq!(
            consec_table.text(
                consec_table
                    .cell_at(HistoryPosition { row: 1, col: 0 })
                    .expect("row 1 col 0")
            ),
            "700"
        );
        assert_eq!(
            consec_table.text(
                consec_table
                    .cell_at(HistoryPosition { row: 6, col: 4 })
                    .expect("row 6 col 1")
            ),
            "80"
        );

        let offset_doc = document_crlf(&["100 20", "10  20", "30  40", "30 400", "50 600"]);
        let offset_table = ReviewTable::detect(&offset_doc, HistoryPosition { row: 1, col: 0 })
            .expect("opposite gutter offsets in review");
        assert_eq!(offset_table.dimensions(), (5, 2));
        for (row, left, right) in [
            (0, "100", "20"),
            (1, "10", "20"),
            (2, "30", "40"),
            (3, "30", "400"),
            (4, "50", "600"),
        ] {
            let c0 = offset_table
                .cell_at(HistoryPosition { row, col: 0 })
                .expect("offset left cell");
            let c1 = offset_table
                .cell_at(HistoryPosition { row, col: 3 })
                .expect("offset right cell");
            assert_eq!(offset_table.text(c0), left);
            assert_eq!(offset_table.text(c1), right);
        }

        let single_struct_doc = document_crlf(&[
            "Name   Val",
            "alpha1 100",
            "alpha2 200",
            "alpha3 300",
            "alpha4 400",
            "Done running job",
        ]);
        let from_top = ReviewTable::detect(&single_struct_doc, HistoryPosition { row: 0, col: 0 })
            .expect("single-structural table from row 0");
        let from_tail = ReviewTable::detect(&single_struct_doc, HistoryPosition { row: 4, col: 0 })
            .expect("single-structural table from row 4");
        assert_eq!(from_top.dimensions(), (4, 2));
        assert_eq!(from_tail.dimensions(), (4, 2));
        assert!(!from_tail.contains_row(5));
        assert!(
            ReviewTable::detect(&single_struct_doc, HistoryPosition { row: 5, col: 0 }).is_none()
        );

        let multiword_doc =
            document_crlf(&["Name  Val", "alpha 100", "bravo two words", "gamma 300"]);
        let multiword_table =
            ReviewTable::detect(&multiword_doc, HistoryPosition { row: 0, col: 0 })
                .expect("single-structural multiword cell in review");
        assert_eq!(multiword_table.dimensions(), (3, 2));
        assert_eq!(
            multiword_table.text(
                multiword_table
                    .cell_at(HistoryPosition { row: 2, col: 6 })
                    .expect("multiword cell")
            ),
            "two words"
        );

        let leading_doc = document_crlf(&["$ ps aux", "Name  Val", "alpha 100", "bravo 200"]);
        let leading_table = ReviewTable::detect(&leading_doc, HistoryPosition { row: 1, col: 0 })
            .expect("trim leading prose in review");
        assert_eq!(leading_table.dimensions(), (2, 2));
        assert!(!leading_table.contains_row(0));

        let footer_doc = document_crlf(&[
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
        ]);
        let footer_top = ReviewTable::detect(&footer_doc, HistoryPosition { row: 0, col: 0 })
            .expect("footer table from row 0");
        let footer_mid = ReviewTable::detect(&footer_doc, HistoryPosition { row: 7, col: 0 })
            .expect("footer table from row 7");
        assert_eq!(footer_top.dimensions(), (9, 2));
        assert_eq!(footer_mid.dimensions(), (9, 2));
        assert!(footer_mid.contains_row(9));
        assert!(!footer_mid.contains_row(10));
        assert!(ReviewTable::detect(&footer_doc, HistoryPosition { row: 11, col: 0 }).is_none());

        let numeric_text_doc = document_crlf(&["12  34", "123 ab", "456 cd", "Done running job"]);
        let num_text_table =
            ReviewTable::detect(&numeric_text_doc, HistoryPosition { row: 0, col: 0 })
                .expect("numeric plus aligned text in review");
        assert_eq!(num_text_table.dimensions(), (3, 2));
        assert!(!num_text_table.contains_row(3));
        assert_eq!(
            num_text_table.text(
                num_text_table
                    .cell_at(HistoryPosition { row: 1, col: 4 })
                    .expect("row 1 col 1")
            ),
            "ab"
        );
        assert_eq!(
            num_text_table.text(
                num_text_table
                    .cell_at(HistoryPosition { row: 2, col: 4 })
                    .expect("row 2 col 1")
            ),
            "cd"
        );

        let footer_adjacent_doc = document_crlf(&[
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
        ]);
        let adj0 = ReviewTable::detect(&footer_adjacent_doc, HistoryPosition { row: 0, col: 0 })
            .expect("first table from row 0");
        let adj9 = ReviewTable::detect(&footer_adjacent_doc, HistoryPosition { row: 9, col: 0 })
            .expect("first table from row 9");
        assert_eq!(adj0.dimensions(), (9, 2));
        assert_eq!(adj9.dimensions(), (9, 2));
        assert!(adj9.contains_row(9));
        assert!(!adj9.contains_row(11));
        let adj12 = ReviewTable::detect(&footer_adjacent_doc, HistoryPosition { row: 12, col: 0 })
            .expect("second table from row 12");
        assert_eq!(adj12.dimensions(), (1, 2));
        assert_eq!(
            adj12.label(
                adj12
                    .cell_at(HistoryPosition { row: 12, col: 0 })
                    .expect("second table cell")
            ),
            "Code"
        );

        let indented_doc = document_crlf(&["  12  34", "  56  78", "12345 ab"]);
        let indented_table = ReviewTable::detect(&indented_doc, HistoryPosition { row: 0, col: 2 })
            .expect("indented table with wide left edge in review");
        assert_eq!(indented_table.dimensions(), (3, 2));
        assert_eq!(
            indented_table.text(
                indented_table
                    .cell_at(HistoryPosition { row: 2, col: 0 })
                    .expect("widened row 2 col 0")
            ),
            "12345"
        );
        assert_eq!(
            indented_table.text(
                indented_table
                    .cell_at(HistoryPosition { row: 2, col: 6 })
                    .expect("row 2 col 1")
            ),
            "ab"
        );

        let indented_single_doc = document_crlf(&["  12  34", "  560 ab", "12345 cd"]);
        let indented_single_table =
            ReviewTable::detect(&indented_single_doc, HistoryPosition { row: 0, col: 2 })
                .expect("indented single-structural wide edge in review");
        assert_eq!(indented_single_table.dimensions(), (3, 2));
        assert_eq!(
            indented_single_table.text(
                indented_single_table
                    .cell_at(HistoryPosition { row: 2, col: 0 })
                    .expect("widened single row 2 col 0")
            ),
            "12345"
        );
        assert_eq!(
            indented_single_table.text(
                indented_single_table
                    .cell_at(HistoryPosition { row: 2, col: 6 })
                    .expect("single row 2 col 1")
            ),
            "cd"
        );
    }

    #[test]
    fn empty_multi_column_pipe_rows_and_banners_preserve_table_boundaries_in_review() {
        for rows in [
            ["| a | 1 |", "|   |   |", "| b | 2 |"],
            ["│ a │ 1 │", "│   │   │", "│ b │ 2 │"],
        ] {
            let doc = document_crlf(&rows);
            let table = ReviewTable::detect(&doc, HistoryPosition { row: 0, col: 2 })
                .expect("detect pipe table with empty row");
            assert_eq!(table.dimensions(), (3, 2));
            assert!(!table.is_structural_row(1));
            let row1_c0 = table
                .cell_at(HistoryPosition { row: 1, col: 2 })
                .expect("row 1 col 0");
            assert_eq!(table.row_number(row1_c0), Some(2));
            assert_eq!(table.label(row1_c0), "column 1");
        }

        let separated = document_crlf(&[
            "| H1 | V1 |",
            "| -- | -- |",
            "| a1 | 10 |",
            "| Summary |",
            "| H2 | V2 |",
            "| -- | -- |",
            "| b1 | 20 |",
        ]);
        let first = ReviewTable::detect(&separated, HistoryPosition { row: 2, col: 2 })
            .expect("first pipe table");
        assert_eq!(first.dimensions(), (1, 2));
        assert!(!first.contains_row(4));
        assert_eq!(
            first.label(
                first
                    .cell_at(HistoryPosition { row: 2, col: 2 })
                    .expect("first data cell")
            ),
            "H1"
        );

        let second = ReviewTable::detect(&separated, HistoryPosition { row: 6, col: 2 })
            .expect("second pipe table");
        assert_eq!(second.dimensions(), (1, 2));
        assert!(!second.contains_row(2));
        assert_eq!(
            second.label(
                second
                    .cell_at(HistoryPosition { row: 6, col: 2 })
                    .expect("second data cell")
            ),
            "H2"
        );
    }

    #[test]
    fn manual_setup_handles_single_space_gutters_consistently() {
        let doc = document_crlf(&["ID Val Tag", "a1 100 ok", "b2 200 go"]);
        let mut setup = TableSetup::new(0);
        setup.toggle_tabstop(0);
        setup.toggle_tabstop(3);
        setup.toggle_tabstop(7);

        let table = ReviewTable::from_setup(&doc, &setup).expect("manual single-space table");
        assert_eq!(table.dimensions(), (2, 3));
        let a1 = table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("a1 cell");
        assert_eq!(table.label(a1), "ID");
        assert_eq!(table.row_number(a1), Some(1));
        assert_eq!(table.text(a1), "a1");
        let val = table.move_cell(a1, CellMove::Next, 1).expect("val");
        assert_eq!(table.label(val), "Val");
        assert_eq!(table.text(val), "100");
        let tag = table.move_cell(val, CellMove::Next, 1).expect("tag");
        assert_eq!(table.label(tag), "Tag");
        assert_eq!(table.text(tag), "ok");
    }

    #[test]
    fn combining_mark_on_pipe_keeps_cell_intact_in_review() {
        let doc = document_crlf(&[
            "| A | B | C |",
            "|---|---|---|",
            "| a |\u{0301} b | c | d |",
        ]);
        let table = ReviewTable::detect(&doc, HistoryPosition { row: 2, col: 2 })
            .expect("pipe table with combining mark");
        assert_eq!(table.dimensions(), (1, 3));
        let c0 = table
            .cell_at(HistoryPosition { row: 2, col: 2 })
            .expect("col 0");
        assert_eq!(table.text(c0), "a |\u{0301} b");
        let c1 = table.move_cell(c0, CellMove::Next, 1).expect("col 1");
        assert_eq!(table.text(c1), "c");
        let c2 = table.move_cell(c1, CellMove::Next, 1).expect("col 2");
        assert_eq!(table.text(c2), "d");
    }

    #[test]
    fn fixed_width_header_fallback_keeps_numeric_first_row_as_data() {
        let doc = document_crlf(&["1  2", "x  3", "----"]);
        let table = ReviewTable::detect(&doc, HistoryPosition { row: 0, col: 0 })
            .expect("detect numeric-first fixed-width table");
        assert_eq!(table.dimensions(), (2, 2));
        assert!(table.is_structural_row(2));
        let first = table
            .cell_at(HistoryPosition { row: 0, col: 0 })
            .expect("row 0 col 0");
        assert_eq!(table.row_number(first), Some(1));
        assert_eq!(table.label(first), "column 1");
        assert_eq!(table.text(first), "1");
        let second = table
            .cell_at(HistoryPosition { row: 1, col: 0 })
            .expect("row 1 col 0");
        assert_eq!(table.row_number(second), Some(2));
        assert_eq!(table.text(second), "x");
    }

    fn document_crlf(lines: &[&str]) -> ReviewDocument {
        let joined = lines.join("\r\n");
        ReviewDocument::from_text(12, 120, joined.as_bytes())
    }
}
