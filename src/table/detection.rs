use super::{Column, TableModel, TerminalSurface};
use crate::review::document::ReviewDocument;
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
};
use unicode_segmentation::UnicodeSegmentation;

type View = dyn TerminalSurface;

const ANCHOR_RADIUS: usize = 2;
const PIPE_DELIMITERS: [char; 2] = ['|', '│'];

#[derive(Clone, Debug)]
pub(crate) struct DetectedPipeRow {
    pub(crate) row: usize,
    pub(crate) left: u16,
    pub(crate) right: u16,
    pub(crate) cell_spans: Vec<Range<u16>>,
}

#[derive(Clone, Debug)]
pub(crate) enum DetectedTableKind {
    Pipe {
        delimiter: char,
        columns: Vec<Column>,
        rows: Vec<DetectedPipeRow>,
    },
    FixedWidth {
        left: u16,
        columns: Vec<Column>,
        rows: Vec<usize>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct DetectedTable {
    pub(crate) top: usize,
    pub(crate) bottom: usize,
    pub(crate) header_row: Option<usize>,
    pub(crate) kind: DetectedTableKind,
}

#[derive(Clone, Copy, Debug)]
struct DelimiterPos {
    col: u16,
    byte: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CachedRow {
    text: String,
    occupied: Vec<bool>,
    line_end: u16,
    pipe_delims: Vec<DelimiterPos>,
    bar_delims: Vec<DelimiterPos>,
    is_blank: bool,
    is_separator: bool,
    has_letters: bool,
    has_fixed_width_columns: bool,
}

impl CachedRow {
    fn cell_has_text(&self, col: u16) -> bool {
        self.occupied
            .get(usize::from(col))
            .copied()
            .unwrap_or(false)
    }

    fn range_is_blank(&self, start: u16, end: u16) -> bool {
        if start > end || self.occupied.is_empty() {
            return true;
        }
        let start = usize::from(start);
        if start >= self.occupied.len() {
            return true;
        }
        let end = usize::from(end).min(self.occupied.len() - 1);
        !self.occupied[start..=end].iter().any(|&occupied| occupied)
    }

    fn has_internal_blank_in(&self, start: u16, end: u16) -> bool {
        if start > end || self.occupied.is_empty() {
            return false;
        }
        let start = usize::from(start);
        if start >= self.occupied.len() {
            return false;
        }
        let end = usize::from(end).min(self.occupied.len() - 1);
        let slice = &self.occupied[start..=end];
        let Some(first) = slice.iter().position(|&occupied| occupied) else {
            return false;
        };
        let last = slice
            .iter()
            .rposition(|&occupied| occupied)
            .unwrap_or(first);
        slice[first..=last].iter().any(|&occupied| !occupied)
    }

    fn has_internal_blank(&self) -> bool {
        self.has_internal_blank_in(0, u16::MAX)
    }

    fn first_occupied_col(&self) -> Option<u16> {
        self.occupied
            .iter()
            .position(|&occupied| occupied)
            .and_then(|idx| u16::try_from(idx).ok())
    }

    fn delims(&self, delim: char) -> &[DelimiterPos] {
        match delim {
            '|' => &self.pipe_delims,
            '│' => &self.bar_delims,
            _ => &[],
        }
    }

    fn has_leading_border(&self, delim: char) -> bool {
        self.delims(delim)
            .first()
            .is_some_and(|first| self.text[..first.byte].trim().is_empty())
    }

    fn is_pipe_banner_row(&self, delim: char) -> bool {
        let [first, last] = self.delims(delim) else {
            return false;
        };
        let delim_len = delim.len_utf8();
        self.text[..first.byte].trim().is_empty()
            && self.text[last.byte + delim_len..].trim().is_empty()
    }

    fn respects_fixed_width_cuts(&self, columns: &[Column]) -> bool {
        fixed_width_cuts_match(columns, true, |col| !self.cell_has_text(col))
    }

    fn respects_strict_fixed_width_cuts(&self, columns: &[Column]) -> bool {
        fixed_width_cuts_match(columns, false, |col| !self.cell_has_text(col))
    }

    fn pipe_cell_spans(&self, delim: char) -> Option<Vec<Range<u16>>> {
        let delims = self.delims(delim);
        let first = delims.first()?;
        let last = delims.last()?;
        let delim_len = delim.len_utf8();
        let has_leading = self.text[..first.byte].trim().is_empty();
        let has_trailing = self.text[last.byte + delim_len..].trim().is_empty();
        if delims.len() == 1 && has_leading && has_trailing {
            return None;
        }

        let mut spans = Vec::with_capacity(delims.len() + 1);
        if !has_leading {
            let start = self.first_occupied_col().unwrap_or(0).min(first.col);
            spans.push(start..first.col);
        }
        for pair in delims.windows(2) {
            spans.push(pair[0].col.saturating_add(1)..pair[1].col);
        }
        if !has_trailing {
            let start = last.col.saturating_add(1);
            let end = self.line_end.max(start);
            spans.push(start..end);
        }
        (!spans.is_empty()).then_some(spans)
    }
}

#[derive(Default)]
struct RowBuilder {
    text: String,
    occupied: Vec<bool>,
    pending_spaces: usize,
    last_occupied_end: u16,
    pipe_delims: Vec<DelimiterPos>,
    bar_delims: Vec<DelimiterPos>,
    consecutive_backslashes: usize,
}

impl RowBuilder {
    fn push(&mut self, col: u16, grapheme: &str, wide_continuation: bool) {
        if wide_continuation || !grapheme.trim().is_empty() {
            let idx = usize::from(col);
            if self.occupied.len() < idx {
                self.occupied.resize(idx, false);
            }
            if self.occupied.len() == idx {
                self.occupied.push(true);
            } else {
                self.occupied[idx] = true;
            }
            self.last_occupied_end = self.last_occupied_end.max(col.saturating_add(1));
        }

        if wide_continuation {
            return;
        }

        if grapheme.is_empty() {
            self.pending_spaces += 1;
            self.consecutive_backslashes = 0;
            return;
        }

        if self.pending_spaces > 0 {
            self.text
                .extend(std::iter::repeat_n(' ', self.pending_spaces));
            self.pending_spaces = 0;
        }

        if grapheme == "\\" {
            self.consecutive_backslashes += 1;
        } else {
            if self.consecutive_backslashes.is_multiple_of(2) {
                if grapheme == "|" {
                    self.pipe_delims.push(DelimiterPos {
                        col,
                        byte: self.text.len(),
                    });
                } else if grapheme == "│" {
                    self.bar_delims.push(DelimiterPos {
                        col,
                        byte: self.text.len(),
                    });
                }
            }
            self.consecutive_backslashes = 0;
        }

        self.text.push_str(grapheme);
    }

    fn finish(self, raw_line_end: u16) -> CachedRow {
        let is_blank = self.occupied.is_empty();
        let is_separator = !is_blank && is_separator_text(&self.text);
        let has_letters = !is_blank && self.text.chars().any(char::is_alphabetic);
        let has_fixed_width_columns = !is_blank && fixed_width_column_count(&self.text) >= 2;
        CachedRow {
            text: self.text,
            occupied: self.occupied,
            line_end: raw_line_end.max(self.last_occupied_end),
            pipe_delims: self.pipe_delims,
            bar_delims: self.bar_delims,
            is_blank,
            is_separator,
            has_letters,
            has_fixed_width_columns,
        }
    }
}

pub(crate) trait TableSource {
    fn row_count(&self) -> usize;
    fn col_count(&self) -> u16;
    fn is_soft_wrapped_part(&self, _row: usize) -> bool {
        false
    }
    fn load_row(&self, row: usize) -> CachedRow;
}

impl<T: TerminalSurface + ?Sized> TableSource for T {
    fn row_count(&self) -> usize {
        usize::from(self.size().0)
    }

    fn col_count(&self) -> u16 {
        self.size().1
    }

    fn is_soft_wrapped_part(&self, row: usize) -> bool {
        let Ok(row_u16) = u16::try_from(row) else {
            return false;
        };
        let screen = self.screen();
        screen.row_wrapped(row_u16)
            || row_u16
                .checked_sub(1)
                .is_some_and(|previous| screen.row_wrapped(previous))
    }

    fn load_row(&self, row: usize) -> CachedRow {
        let Ok(row_u16) = u16::try_from(row) else {
            return CachedRow::default();
        };
        let screen = self.screen();
        let cols = self.size().1;
        let mut builder = RowBuilder::default();
        for col in 0..cols {
            if let Some(cell) = screen.cell(row_u16, col) {
                builder.push(col, cell.contents(), cell.is_wide_continuation());
            }
        }
        builder.finish(0)
    }
}

impl TableSource for ReviewDocument {
    fn row_count(&self) -> usize {
        self.row_count()
    }

    fn col_count(&self) -> u16 {
        self.capture_cols()
    }

    fn is_soft_wrapped_part(&self, row: usize) -> bool {
        self.is_wrapped_row(row)
            || row
                .checked_sub(1)
                .is_some_and(|previous| self.is_wrapped_row(previous))
    }

    fn load_row(&self, row: usize) -> CachedRow {
        let mut builder = RowBuilder::default();
        let raw_line_end = self.visit_row_cells(row, |col, text, wide_continuation| {
            builder.push(col, text, wide_continuation);
        });
        builder.finish(raw_line_end)
    }
}

struct RowCache<'a, S: TableSource + ?Sized> {
    source: &'a S,
    row_count: usize,
    col_count: u16,
    rows: HashMap<usize, CachedRow>,
}

impl<'a, S: TableSource + ?Sized> RowCache<'a, S> {
    fn new(source: &'a S) -> Self {
        Self {
            source,
            row_count: source.row_count(),
            col_count: source.col_count(),
            rows: HashMap::new(),
        }
    }

    fn row_count(&self) -> usize {
        self.row_count
    }

    fn col_count(&self) -> u16 {
        self.col_count
    }

    fn is_soft_wrapped_part(&self, row: usize) -> bool {
        self.source.is_soft_wrapped_part(row)
    }

    fn get(&mut self, row: usize) -> &CachedRow {
        self.rows
            .entry(row)
            .or_insert_with(|| self.source.load_row(row))
    }
}

fn visit_unescaped_delimiters(
    line: &str,
    delim: char,
    mut visit: impl FnMut(usize) -> std::ops::ControlFlow<()>,
) {
    let mut encoded = [0u8; 4];
    let delim_str = delim.encode_utf8(&mut encoded);
    let mut backslashes = 0usize;
    for (byte, grapheme) in line.grapheme_indices(true) {
        if grapheme == "\\" {
            backslashes += 1;
        } else {
            if grapheme == delim_str && backslashes.is_multiple_of(2) && visit(byte).is_break() {
                return;
            }
            backslashes = 0;
        }
    }
}

fn unescaped_delimiter_bytes(line: &str, delim: char) -> Vec<usize> {
    let mut positions = Vec::new();
    visit_unescaped_delimiters(line, delim, |byte| {
        positions.push(byte);
        std::ops::ControlFlow::Continue(())
    });
    positions
}

fn pipe_cell_byte_ranges(line: &str, delim: char) -> Option<(bool, bool, Vec<Range<usize>>)> {
    let delims = unescaped_delimiter_bytes(line, delim);
    let &first = delims.first()?;
    let &last = delims.last()?;
    let delim_len = delim.len_utf8();
    let has_leading = line[..first].trim().is_empty();
    let has_trailing = line[last + delim_len..].trim().is_empty();
    if delims.len() == 1 && has_leading && has_trailing {
        return None;
    }

    let mut ranges = Vec::with_capacity(delims.len() + 1);
    if !has_leading {
        ranges.push(0..first);
    }
    for pair in delims.windows(2) {
        ranges.push(pair[0] + delim_len..pair[1]);
    }
    if !has_trailing {
        ranges.push(last + delim_len..line.len());
    }
    (!ranges.is_empty()).then_some((has_leading, has_trailing, ranges))
}

pub(super) fn pipe_delimited_cell_text(line: &str, col_idx: usize, delim: char) -> Option<&str> {
    pipe_delimited_cell_slice(line, col_idx, delim).map(str::trim)
}

pub(super) fn pipe_delimited_cell_slice(line: &str, col_idx: usize, delim: char) -> Option<&str> {
    let (_, _, ranges) = pipe_cell_byte_ranges(line, delim)?;
    Some(ranges.get(col_idx).map_or("", |range| &line[range.clone()]))
}

pub(super) fn is_pipe_banner_line(line: &str, delim: char) -> bool {
    let mut first = None;
    let mut second = None;
    let mut too_many = false;
    visit_unescaped_delimiters(line, delim, |byte| {
        if first.is_none() {
            first = Some(byte);
            std::ops::ControlFlow::Continue(())
        } else if second.is_none() {
            second = Some(byte);
            std::ops::ControlFlow::Continue(())
        } else {
            too_many = true;
            std::ops::ControlFlow::Break(())
        }
    });
    if too_many {
        return false;
    }
    let (Some(first), Some(second)) = (first, second) else {
        return false;
    };
    line[..first].trim().is_empty() && line[second + delim.len_utf8()..].trim().is_empty()
}

pub(super) fn fixed_width_cuts_respected(
    columns: &[Column],
    is_blank: impl FnMut(u16) -> bool,
) -> bool {
    fixed_width_cuts_match(columns, true, is_blank)
}

fn fixed_width_cuts_match(
    columns: &[Column],
    allow_prev_end: bool,
    mut is_blank: impl FnMut(u16) -> bool,
) -> bool {
    columns.windows(2).all(|pair| {
        let [prev, col] = pair else {
            return true;
        };
        let gutter_start = prev.end.saturating_add(1);
        if gutter_start < col.start {
            (gutter_start..col.start).any(&mut is_blank)
        } else {
            is_blank(col.start) || (allow_prev_end && is_blank(col.start.saturating_sub(1)))
        }
    })
}

pub(super) fn has_at_least_two_non_blank_columns(
    columns: &[Column],
    mut range_is_blank: impl FnMut(u16, u16) -> bool,
) -> bool {
    columns
        .iter()
        .filter(|col| !range_is_blank(col.start, col.end))
        .take(2)
        .count()
        >= 2
}

pub(super) fn pipe_row_cell_spans(view: &View, row: u16, delim: char) -> Option<Vec<Range<u16>>> {
    view.load_row(usize::from(row)).pipe_cell_spans(delim)
}

pub(crate) fn detect(view: &View, row: u16) -> Option<TableModel> {
    let detected = detect_for_source(view, usize::from(row))?;
    let top = u16::try_from(detected.top).ok()?;
    let bottom = u16::try_from(detected.bottom).ok()?;
    let header_row = detected.header_row.map(u16::try_from).transpose().ok()?;
    let (columns, row_spans, delimiter) = match detected.kind {
        DetectedTableKind::Pipe {
            delimiter,
            columns,
            rows,
        } => {
            let mut row_spans = BTreeMap::new();
            for pipe_row in rows {
                if let Ok(row_u16) = u16::try_from(pipe_row.row) {
                    row_spans.insert(row_u16, pipe_row.cell_spans);
                }
            }
            (columns, row_spans, Some(delimiter))
        }
        DetectedTableKind::FixedWidth { columns, .. } => (columns, BTreeMap::new(), None),
    };
    Some(TableModel {
        top,
        bottom,
        columns,
        row_spans,
        header_row,
        delimiter,
        manual: false,
    })
}

/// Runs the canonical pipe and fixed-width table detector against any `TableSource`.
pub(crate) fn detect_for_source<S: TableSource + ?Sized>(
    source: &S,
    row: usize,
) -> Option<DetectedTable> {
    let mut cache = RowCache::new(source);
    detect_pipe(&mut cache, row).or_else(|| detect_fixed_width(&mut cache, row))
}

pub(crate) fn detect_manual_from_header(
    view: &View,
    header_row: u16,
    tabstops: &[u16],
) -> Option<TableModel> {
    let (rows, cols) = view.size();
    if rows == 0 || cols == 0 || header_row >= rows {
        return None;
    }

    let mut starts = vec![0u16];
    for stop in tabstops.iter().copied() {
        if stop > 0 && stop < cols {
            starts.push(stop);
        }
    }
    starts.sort_unstable();
    starts.dedup();

    let mut columns = columns_from_starts(cols, &starts);
    if columns.len() < 2 {
        return None;
    }

    let mut cache = RowCache::new(view);
    let header_idx = usize::from(header_row);
    if cache.is_soft_wrapped_part(header_idx) {
        return None;
    }
    let header_breaks = cache.get(header_idx).respects_fixed_width_cuts(&columns);
    let mut top = header_idx;
    let mut seen_clean_top = false;
    while top > 0
        && manual_row_extends(
            &mut cache,
            top - 1,
            &columns,
            header_breaks,
            &mut seen_clean_top,
            false,
        )
    {
        top -= 1;
    }

    let mut bottom = header_idx;
    let mut seen_clean_bottom = false;
    while bottom + 1 < cache.row_count()
        && manual_row_extends(
            &mut cache,
            bottom + 1,
            &columns,
            header_breaks,
            &mut seen_clean_bottom,
            true,
        )
    {
        bottom += 1;
    }

    while top < header_idx && !row_is_manual_structural(&mut cache, top, &columns) {
        top += 1;
    }
    while bottom > header_idx && !row_is_manual_structural(&mut cache, bottom, &columns) {
        bottom -= 1;
    }

    columns.retain(|col| column_has_content(&mut cache, top, bottom, col.start, col.end));
    if columns.len() < 2 {
        return None;
    }

    Some(TableModel {
        top: u16::try_from(top).ok()?,
        bottom: u16::try_from(bottom).ok()?,
        columns,
        row_spans: BTreeMap::new(),
        header_row: Some(header_row),
        delimiter: None,
        manual: true,
    })
}

fn detect_pipe<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    anchor_row: usize,
) -> Option<DetectedTable> {
    let row_count = cache.row_count();
    if row_count == 0 {
        return None;
    }

    for delimiter in PIPE_DELIMITERS {
        let Some(anchor) = nearest_row(cache, anchor_row, ANCHOR_RADIUS, |cache, row| {
            !cache.is_soft_wrapped_part(row) && {
                let cached = cache.get(row);
                !cached.is_separator
                    && cached
                        .pipe_cell_spans(delimiter)
                        .is_some_and(|spans| spans.len() >= 2)
            }
        }) else {
            continue;
        };

        let expected_cols = cache.get(anchor).pipe_cell_spans(delimiter)?.len();
        let mut top = anchor;
        while top > 0 && row_is_pipe_compatible(cache, top - 1, delimiter, expected_cols) {
            if cache.get(top - 1).is_pipe_banner_row(delimiter)
                && pipe_banner_splits_tables(cache, top - 1, row_count, delimiter, expected_cols)
            {
                break;
            }
            top -= 1;
        }

        let mut bottom = anchor;
        while bottom + 1 < row_count
            && row_is_pipe_compatible(cache, bottom + 1, delimiter, expected_cols)
        {
            if cache.get(bottom + 1).is_pipe_banner_row(delimiter)
                && pipe_banner_splits_tables(cache, bottom + 1, row_count, delimiter, expected_cols)
            {
                break;
            }
            bottom += 1;
        }

        let header_row = find_pipe_header_row(cache, top, bottom, delimiter);

        let mut rows = Vec::new();
        let mut representative_spans = None;
        for row in top..=bottom {
            let cached = cache.get(row);
            if cached.is_separator || cached.is_pipe_banner_row(delimiter) {
                continue;
            }
            let Some(cell_spans) = cached.pipe_cell_spans(delimiter) else {
                continue;
            };
            if Some(row) == header_row || representative_spans.is_none() {
                representative_spans = Some(cell_spans.clone());
            }
            let left = if cached.has_leading_border(delimiter) {
                cell_spans
                    .first()
                    .map_or(0, |span| span.start.saturating_sub(1))
            } else {
                cell_spans.first().map_or(0, |span| span.start)
            };
            let right = cached
                .line_end
                .max(cell_spans.last().map_or(0, |span| span.end));
            rows.push(DetectedPipeRow {
                row,
                left,
                right,
                cell_spans,
            });
        }

        let data_rows = rows
            .iter()
            .filter(|row| Some(row.row) != header_row)
            .count();
        if data_rows == 0 || (header_row.is_none() && data_rows < 2) {
            continue;
        }

        let columns = representative_spans?
            .into_iter()
            .map(|span| Column {
                start: span.start,
                end: span.end.saturating_sub(1).max(span.start),
            })
            .collect::<Vec<_>>();
        if columns.len() < 2 {
            continue;
        }

        return Some(DetectedTable {
            top,
            bottom,
            header_row,
            kind: DetectedTableKind::Pipe {
                delimiter,
                columns,
                rows,
            },
        });
    }

    None
}

fn find_pipe_header_row<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    top: usize,
    bottom: usize,
    delimiter: char,
) -> Option<usize> {
    for row in top..bottom {
        if row > top
            && cache.get(row).is_separator
            && has_content_row_below(cache, row, bottom, Some(delimiter))
        {
            let mut candidate = row - 1;
            loop {
                let cached = cache.get(candidate);
                if !cached.is_separator && !cached.is_blank && !cached.is_pipe_banner_row(delimiter)
                {
                    return Some(candidate);
                }
                if candidate == top {
                    break;
                }
                candidate -= 1;
            }
        }
    }
    None
}

fn has_content_row_below<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    after_row: usize,
    bottom: usize,
    pipe_delimiter: Option<char>,
) -> bool {
    (after_row.saturating_add(1)..=bottom).any(|row| {
        let cached = cache.get(row);
        if cached.is_blank || cached.is_separator {
            return false;
        }
        pipe_delimiter.is_none_or(|delim| !cached.is_pipe_banner_row(delim))
    })
}

fn pipe_banner_splits_tables<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    banner_row: usize,
    row_count: usize,
    delimiter: char,
    expected_cols: usize,
) -> bool {
    pipe_side_starts_headed_table(cache, banner_row, row_count, delimiter, expected_cols)
        && pipe_side_has_content_above(cache, banner_row, delimiter, expected_cols)
}

fn pipe_side_starts_headed_table<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    after_row: usize,
    row_count: usize,
    delimiter: char,
    expected_cols: usize,
) -> bool {
    let mut row = after_row.saturating_add(1);
    while row < row_count {
        if !row_is_pipe_compatible(cache, row, delimiter, expected_cols) {
            return false;
        }
        let cached = cache.get(row);
        if !cached.is_separator && !cached.is_pipe_banner_row(delimiter) {
            break;
        }
        row += 1;
    }
    if row >= row_count {
        return false;
    }

    // `row` is the first multi-column content row below the banner; a headed
    // table immediately follows it with a separator and at least one content row.
    row += 1;
    while row < row_count {
        if !row_is_pipe_compatible(cache, row, delimiter, expected_cols) {
            return false;
        }
        let cached = cache.get(row);
        if cached.is_separator {
            break;
        }
        if !cached.is_pipe_banner_row(delimiter) {
            return false;
        }
        row += 1;
    }
    if row >= row_count {
        return false;
    }

    row += 1;
    while row < row_count && row_is_pipe_compatible(cache, row, delimiter, expected_cols) {
        let cached = cache.get(row);
        if !cached.is_separator && !cached.is_pipe_banner_row(delimiter) {
            return true;
        }
        row += 1;
    }
    false
}

fn pipe_side_has_content_above<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    before_row: usize,
    delimiter: char,
    expected_cols: usize,
) -> bool {
    let mut row = before_row;
    while row > 0 {
        row -= 1;
        if !row_is_pipe_compatible(cache, row, delimiter, expected_cols) {
            return false;
        }
        let cached = cache.get(row);
        if !cached.is_separator && !cached.is_pipe_banner_row(delimiter) {
            return true;
        }
    }
    false
}

fn row_is_pipe_compatible<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
    delimiter: char,
    expected_cols: usize,
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    let cached = cache.get(row);
    if cached.is_blank {
        return false;
    }
    if cached.is_separator || cached.is_pipe_banner_row(delimiter) {
        return true;
    }
    cached
        .pipe_cell_spans(delimiter)
        .is_some_and(|spans| spans.len() == expected_cols)
}

fn columns_from_starts(cols: u16, starts: &[u16]) -> Vec<Column> {
    let mut columns = Vec::new();
    if cols == 0 || starts.is_empty() {
        return columns;
    }

    for (idx, start) in starts.iter().copied().enumerate() {
        if start >= cols {
            continue;
        }
        let end = if let Some(next_start) = starts.get(idx + 1).copied() {
            next_start.saturating_sub(1)
        } else {
            cols.saturating_sub(1)
        };
        if start <= end {
            columns.push(Column { start, end });
        }
    }

    columns
}

fn detect_fixed_width<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    anchor_row: usize,
) -> Option<DetectedTable> {
    let row_count = cache.row_count();
    let cols = cache.col_count();
    if row_count == 0 || cols == 0 {
        return None;
    }

    let nearby = nearest_row(cache, anchor_row, ANCHOR_RADIUS, |cache, row| {
        row_is_fixed_width_candidate(cache, row)
    })
    .and_then(|anchor| detect_fixed_width_from_anchor(cache, anchor_row, anchor, false));

    if let Some(ref table) = nearby
        && (table.top..=table.bottom).contains(&anchor_row)
    {
        return nearby;
    }

    if let Some(containing) = find_block_fixed_width_table(cache, anchor_row) {
        return Some(containing);
    }

    nearby
}

fn find_block_fixed_width_table<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    anchor_row: usize,
) -> Option<DetectedTable> {
    let row_count = cache.row_count();
    if anchor_row >= row_count || cache.is_soft_wrapped_part(anchor_row) {
        return None;
    }
    {
        let cached = cache.get(anchor_row);
        if cached.is_blank || cached.is_separator {
            return None;
        }
    }

    let mut stop_up = false;
    let mut stop_down = false;
    for offset in 1..row_count {
        if !stop_up {
            if let Some(up) = anchor_row.checked_sub(offset) {
                if cache.is_soft_wrapped_part(up) || cache.get(up).is_blank {
                    stop_up = true;
                } else if row_is_fixed_width_structural(cache, up) {
                    if let Some(table) = detect_fixed_width_from_anchor(cache, anchor_row, up, true)
                    {
                        return Some(table);
                    }
                    stop_up = true;
                }
            } else {
                stop_up = true;
            }
        }
        if !stop_down {
            let down = anchor_row.saturating_add(offset);
            if down < row_count {
                if cache.is_soft_wrapped_part(down) || cache.get(down).is_blank {
                    stop_down = true;
                } else if row_is_fixed_width_structural(cache, down) {
                    if let Some(table) =
                        detect_fixed_width_from_anchor(cache, anchor_row, down, true)
                    {
                        return Some(table);
                    }
                    stop_down = true;
                }
            } else {
                stop_down = true;
            }
        }
        if stop_up && stop_down {
            break;
        }
    }
    None
}

fn detect_fixed_width_from_anchor<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    anchor_row: usize,
    anchor: usize,
    require_contains_anchor: bool,
) -> Option<DetectedTable> {
    let row_count = cache.row_count();
    let cols = cache.col_count();

    let mut top = anchor;
    while top > 0 && row_is_fixed_width_candidate(cache, top - 1) {
        top -= 1;
    }

    let mut bottom = anchor;
    while bottom + 1 < row_count && row_is_fixed_width_candidate(cache, bottom + 1) {
        bottom += 1;
    }

    let mut structural_rows: Vec<usize> = (top..=bottom)
        .filter(|&row| row_is_fixed_width_structural(cache, row))
        .collect();
    if structural_rows.is_empty() {
        return None;
    }

    let (mut columns, header_row) = if structural_rows.len() >= 2 {
        // Exclude adjacent non-table lines (such as a single-space command line before
        // CLI table output) from becoming the outer table boundary while inferring columns.
        while top < bottom && !row_is_fixed_width_boundary(cache, top) {
            top += 1;
        }
        while bottom > top && !row_is_fixed_width_boundary(cache, bottom) {
            bottom -= 1;
        }
        let inner_top = top;
        let inner_bottom = bottom;
        structural_rows.retain(|&row| row >= inner_top && row <= inner_bottom);
        if structural_rows.len() < 2 {
            return None;
        }

        let header_hint =
            choose_fixed_width_header_row(cache, &structural_rows, cols).or_else(|| {
                structural_rows
                    .iter()
                    .copied()
                    .find(|&row| cache.get(row).has_letters)
            });

        let (mut columns, expand_top) = if let Some(hint) = header_hint
            && let Some(columns) = detect_fixed_width_columns_from_header(
                cache,
                inner_top,
                inner_bottom,
                cols,
                &structural_rows,
                hint,
            ) {
            (columns, false)
        } else {
            let columns = detect_fixed_width_columns_from_blanks(
                cache,
                inner_top..=inner_bottom,
                cols,
                &structural_rows,
                header_hint,
            )?;
            (columns, header_hint.is_none())
        };

        let structural_has_letters = structural_rows
            .iter()
            .any(|&row| cache.get(row).has_letters);
        expand_fixed_width_edges(
            cache,
            &mut top,
            &mut bottom,
            &columns,
            structural_has_letters,
            expand_top,
        );

        columns.retain(|col| column_has_content(cache, top, bottom, col.start, col.end));
        if columns.len() < 2 {
            return None;
        }
        let header_row = detect_fixed_width_header_row(cache, top, bottom);
        (columns, header_row)
    } else {
        // When only one row has >=2-space gaps (for instance a 2-column table where
        // one cell leaves a single-space gutter), accept adjacent rows whose text
        // aligns cleanly on both sides of the header cuts.
        let header_hint = structural_rows[0];
        let candidate_rows: Vec<usize> = (top..=bottom)
            .filter(|&row| {
                !cache.is_soft_wrapped_part(row) && {
                    let cached = cache.get(row);
                    !cached.is_blank && !cached.is_separator
                }
            })
            .collect();
        if candidate_rows.len() < 2 {
            return None;
        }
        let mut columns = detect_fixed_width_columns_from_header(
            cache,
            top,
            bottom,
            cols,
            &candidate_rows,
            header_hint,
        )?;
        let structural_has_letters = cache.get(header_hint).has_letters;
        let strict_starts = cache
            .get(header_hint)
            .respects_strict_fixed_width_cuts(&columns);
        while top < bottom
            && !single_structural_row_aligned(
                cache,
                top,
                &columns,
                structural_has_letters,
                strict_starts,
            )
        {
            top += 1;
        }
        while bottom > top
            && !single_structural_row_aligned(
                cache,
                bottom,
                &columns,
                structural_has_letters,
                strict_starts,
            )
        {
            bottom -= 1;
        }
        expand_fixed_width_edges(
            cache,
            &mut top,
            &mut bottom,
            &columns,
            structural_has_letters,
            false,
        );
        columns.retain(|col| column_has_content(cache, top, bottom, col.start, col.end));
        if columns.len() < 2 {
            return None;
        }
        let header_row = detect_fixed_width_header_row(cache, top, bottom);
        (columns, header_row)
    };

    if require_contains_anchor && (anchor_row < top || anchor_row > bottom) {
        return None;
    }

    let rows: Vec<usize> = (top..=bottom)
        .filter(|&row| {
            !cache.get(row).is_separator && row_is_aligned_fixed_width_row(cache, row, &columns)
        })
        .collect();
    let data_count = rows.iter().filter(|&&row| Some(row) != header_row).count();
    if data_count == 0 || (header_row.is_none() && data_count < 2) {
        return None;
    }

    if let Some(first_col) = columns.first_mut()
        && let Some(min_start) = rows
            .iter()
            .filter_map(|&row| cache.get(row).first_occupied_col())
            .min()
    {
        first_col.start = first_col.start.min(min_start);
    }
    let left = columns.first().map_or(0, |col| col.start);

    Some(DetectedTable {
        top,
        bottom,
        header_row,
        kind: DetectedTableKind::FixedWidth {
            left,
            columns,
            rows,
        },
    })
}

fn row_is_aligned_fixed_width_row<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
    columns: &[Column],
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    let cached = cache.get(row);
    if cached.is_blank {
        return false;
    }
    if cached.is_separator || cached.has_fixed_width_columns {
        return true;
    }
    if !cached.respects_fixed_width_cuts(columns) {
        return false;
    }
    has_at_least_two_non_blank_columns(columns, |start, end| cached.range_is_blank(start, end))
}

fn nearest_row<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    anchor: usize,
    radius: usize,
    mut predicate: impl FnMut(&mut RowCache<'_, S>, usize) -> bool,
) -> Option<usize> {
    let row_count = cache.row_count();
    if row_count == 0 {
        return None;
    }
    if anchor < row_count && predicate(cache, anchor) {
        return Some(anchor);
    }
    for offset in 1..=radius {
        if let Some(up) = anchor.checked_sub(offset)
            && up < row_count
            && predicate(cache, up)
        {
            return Some(up);
        }
        let down = anchor.saturating_add(offset);
        if down < row_count && predicate(cache, down) {
            return Some(down);
        }
    }
    None
}

fn row_is_fixed_width_structural<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    let cached = cache.get(row);
    !cached.is_separator && cached.has_fixed_width_columns
}

fn row_is_fixed_width_boundary<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    let cached = cache.get(row);
    cached.is_separator || cached.has_fixed_width_columns
}

fn row_is_fixed_width_candidate<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    {
        let cached = cache.get(row);
        if cached.is_blank {
            return false;
        }
        if cached.is_separator || cached.has_fixed_width_columns {
            return true;
        }
    }
    row_is_fixed_width_continuation(cache, row)
}

fn single_structural_row_aligned<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
    columns: &[Column],
    structural_has_letters: bool,
    strict_starts: bool,
) -> bool {
    if !row_is_aligned_fixed_width_row(cache, row, columns) {
        return false;
    }
    if row_is_fixed_width_structural(cache, row) {
        return true;
    }
    let cached = cache.get(row);
    !cached.has_letters
        || edge_letter_row_aligns(cached, columns, structural_has_letters, strict_starts)
}

fn edge_letter_row_aligns(
    cached: &CachedRow,
    columns: &[Column],
    structural_has_letters: bool,
    strict_starts: bool,
) -> bool {
    if !structural_has_letters {
        return cached.respects_strict_fixed_width_cuts(columns)
            && !columns
                .iter()
                .any(|col| cached.has_internal_blank_in(col.start, col.end));
    }
    if cached.respects_strict_fixed_width_cuts(columns) {
        return true;
    }
    !strict_starts
        && !columns
            .iter()
            .any(|col| cached.has_internal_blank_in(col.start, col.end))
}

fn expand_fixed_width_edges<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    top: &mut usize,
    bottom: &mut usize,
    columns: &[Column],
    structural_has_letters: bool,
    allow_expand_top: bool,
) {
    let strict_starts = (*top..=*bottom).all(|row| {
        if !row_is_aligned_fixed_width_row(cache, row, columns) {
            return true;
        }
        let cached = cache.get(row);
        cached.is_separator || cached.respects_strict_fixed_width_cuts(columns)
    });
    let row_count = cache.row_count();
    let can_expand = |cache: &mut RowCache<'_, S>, row: usize| -> bool {
        if cache.is_soft_wrapped_part(row) {
            return false;
        }
        let eligible = {
            let cached = cache.get(row);
            !cached.is_blank
                && !cached.is_separator
                && !cached.has_fixed_width_columns
                && (!cached.has_letters
                    || edge_letter_row_aligns(
                        cached,
                        columns,
                        structural_has_letters,
                        strict_starts,
                    ))
        };
        eligible && row_is_aligned_fixed_width_row(cache, row, columns)
    };
    if allow_expand_top {
        while *top > 0 && can_expand(cache, *top - 1) {
            *top -= 1;
        }
    }
    while *bottom + 1 < row_count && can_expand(cache, *bottom + 1) {
        *bottom += 1;
    }
}

fn manual_row_extends<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
    columns: &[Column],
    header_breaks: bool,
    seen_clean_data: &mut bool,
    allow_packed_continuation: bool,
) -> bool {
    if !row_is_manual_table_row(cache, row, columns) {
        return false;
    }
    if !row_is_manual_structural(cache, row, columns) {
        return true;
    }

    let (
        is_separator,
        is_explicit_or_spaced,
        breaks_at_cuts,
        fills_all_columns,
        no_internal_blanks,
    ) = {
        let cached = cache.get(row);
        let explicit = cached.has_fixed_width_columns
            || !cached.pipe_delims.is_empty()
            || !cached.bar_delims.is_empty();
        let breaks = cached.respects_fixed_width_cuts(columns);
        let all_cols = columns
            .iter()
            .all(|col| !cached.range_is_blank(col.start, col.end));
        let no_blanks = !cached.has_internal_blank();
        (cached.is_separator, explicit, breaks, all_cols, no_blanks)
    };
    if is_separator {
        return true;
    }
    if is_explicit_or_spaced {
        if breaks_at_cuts {
            *seen_clean_data = true;
        }
        return true;
    }
    if breaks_at_cuts {
        *seen_clean_data = true;
        return true;
    }
    allow_packed_continuation
        && no_internal_blanks
        && ((!*seen_clean_data && !header_breaks) || fills_all_columns)
}

fn row_is_manual_structural<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
    columns: &[Column],
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    let cached = cache.get(row);
    if cached.is_blank {
        return false;
    }
    cached.is_separator
        || cached.has_fixed_width_columns
        || !cached.pipe_delims.is_empty()
        || !cached.bar_delims.is_empty()
        || has_at_least_two_non_blank_columns(columns, |start, end| {
            cached.range_is_blank(start, end)
        })
}

fn row_is_manual_table_row<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
    columns: &[Column],
) -> bool {
    if row_is_manual_structural(cache, row, columns) {
        return true;
    }
    if cache.is_soft_wrapped_part(row) || cache.get(row).is_blank {
        return false;
    }
    let row_count = cache.row_count();
    (row > 0 && row_is_manual_structural(cache, row - 1, columns))
        || (row + 1 < row_count && row_is_manual_structural(cache, row + 1, columns))
}

fn row_is_fixed_width_continuation<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    row: usize,
) -> bool {
    if cache.is_soft_wrapped_part(row) {
        return false;
    }
    {
        let cached = cache.get(row);
        if cached.is_blank || cached.has_fixed_width_columns {
            return false;
        }
    }
    let row_count = cache.row_count();
    (row > 0 && row_is_fixed_width_structural(cache, row - 1))
        || (row + 1 < row_count && row_is_fixed_width_structural(cache, row + 1))
}

fn detect_fixed_width_columns_from_header<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    top: usize,
    bottom: usize,
    cols: u16,
    structural_rows: &[usize],
    header_row: usize,
) -> Option<Vec<Column>> {
    if cols == 0 {
        return None;
    }

    let cuts = supported_header_cuts(cache, structural_rows, header_row, cols);
    if cuts.is_empty() {
        return None;
    }

    let min_start = (top..=bottom)
        .filter_map(|row| {
            let cached = cache.get(row);
            (!cached.is_separator)
                .then(|| cached.first_occupied_col())
                .flatten()
        })
        .min()
        .unwrap_or(0);

    let mut starts = Vec::with_capacity(cuts.len() + 1);
    starts.push(min_start);
    starts.extend(cuts.into_iter().filter(|&cut| cut > min_start));
    starts.sort_unstable();
    starts.dedup();

    let mut columns = columns_from_starts(cols, &starts);
    columns.retain(|col| column_has_content(cache, top, bottom, col.start, col.end));
    (columns.len() >= 2).then_some(columns)
}

fn choose_fixed_width_header_row<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    structural_rows: &[usize],
    cols: u16,
) -> Option<usize> {
    for &row in structural_rows {
        let eligible = {
            let cached = cache.get(row);
            !cached.is_separator && cached.has_letters
        };
        if !eligible {
            continue;
        }
        let cuts = supported_header_cuts(cache, structural_rows, row, cols);
        if cuts.len() >= 2 {
            return Some(row);
        }
    }
    None
}

fn supported_header_cuts<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    structural_rows: &[usize],
    header_row: usize,
    cols: u16,
) -> Vec<u16> {
    let mut cuts = Vec::new();
    let mut seen_text = false;
    let mut gap_start: Option<u16> = None;
    for col in 0..cols {
        let has_text = cache.get(header_row).cell_has_text(col);
        match (gap_start, has_text) {
            (Some(start), true) => {
                let end = col.saturating_sub(1);
                if let Some(cut) = supported_cut_in_gap(cache, structural_rows, start, end) {
                    cuts.push(cut);
                }
                gap_start = None;
                seen_text = true;
            }
            (None, false) if seen_text => {
                gap_start = Some(col);
            }
            (_, true) => {
                seen_text = true;
            }
            _ => {}
        }
    }
    cuts
}

fn detect_fixed_width_columns_from_blanks<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    inner_bounds: std::ops::RangeInclusive<usize>,
    cols: u16,
    structural_rows: &[usize],
    header_row: Option<usize>,
) -> Option<Vec<Column>> {
    if cols == 0 || structural_rows.is_empty() {
        return None;
    }

    let inner_top = *inner_bounds.start();
    let inner_bottom = *inner_bounds.end();

    let mut blank_counts = vec![0usize; usize::from(cols)];
    let row_count = structural_rows.len();
    let blank_threshold = if row_count <= 2 {
        row_count
    } else {
        // Allow occasional spill/wrap into a gutter column, especially on short tables.
        (row_count * 2).div_ceil(3)
    };
    let min_gap_run = if row_count <= 4 { 1 } else { 2 };

    for &row in structural_rows {
        let cached = cache.get(row);
        for (col, count) in blank_counts.iter_mut().enumerate() {
            if !cached.cell_has_text(col as u16) {
                *count += 1;
            }
        }
    }

    let mostly_blank: Vec<bool> = blank_counts
        .iter()
        .map(|&count| count >= blank_threshold)
        .collect();

    let mut gaps = Vec::new();
    let mut in_col = false;
    let mut pending_gap: Option<(u16, u16)> = None;
    let mut col = 0u16;

    while col < cols {
        if mostly_blank[usize::from(col)] {
            let run_start = col;
            while col + 1 < cols && mostly_blank[usize::from(col + 1)] {
                col += 1;
            }
            let run_end = col;
            let run_len = run_end.saturating_sub(run_start) + 1;

            let header_blank = header_row
                .map(|row| cache.get(row).range_is_blank(run_start, run_end))
                .unwrap_or(true);
            if run_len >= min_gap_run && header_blank {
                if in_col {
                    pending_gap = Some((run_start, run_end));
                    in_col = false;
                }
            } else {
                if let Some(gap) = pending_gap.take() {
                    gaps.push(gap);
                }
                in_col = true;
            }
        } else {
            if let Some(gap) = pending_gap.take() {
                gaps.push(gap);
            }
            in_col = true;
        }
        col += 1;
    }

    if gaps.is_empty() {
        return None;
    }

    let structural_has_letters = structural_rows
        .iter()
        .any(|&row| cache.get(row).has_letters);
    let matches_gaps = |cache: &mut RowCache<'_, S>, row: usize, is_edge: bool| -> bool {
        if cache.is_soft_wrapped_part(row) {
            return false;
        }
        let cached = cache.get(row);
        !cached.is_blank
            && !cached.is_separator
            && (!is_edge || !cached.has_fixed_width_columns)
            && (!is_edge || structural_has_letters || !cached.has_letters)
            && gaps
                .iter()
                .all(|&(start, end)| (start..=end).any(|cut| row_has_cut_boundary(cached, cut)))
    };

    let mut cand_top = inner_top;
    if header_row.is_none() {
        while cand_top > 0 && matches_gaps(cache, cand_top - 1, true) {
            cand_top -= 1;
        }
    }
    let mut cand_bottom = inner_bottom;
    let total_rows = cache.row_count();
    while cand_bottom + 1 < total_rows && matches_gaps(cache, cand_bottom + 1, true) {
        cand_bottom += 1;
    }

    let cut_rows: Vec<usize> = (cand_top..=cand_bottom)
        .filter(|&row| matches_gaps(cache, row, row < inner_top || row > inner_bottom))
        .collect();
    let cut_source: &[usize] = if cut_rows.len() >= structural_rows.len() {
        &cut_rows
    } else {
        structural_rows
    };

    let mut cuts = Vec::with_capacity(gaps.len());
    for &(g_start, g_end) in &gaps {
        let cut = supported_cut_in_gap(cache, cut_source, g_start, g_end)
            .or_else(|| supported_cut_in_gap(cache, structural_rows, g_start, g_end));
        if let Some(cut) = cut {
            cuts.push(cut);
        }
    }
    if cuts.is_empty() {
        return None;
    }

    let min_start = cut_source
        .iter()
        .filter_map(|&row| {
            let cached = cache.get(row);
            cuts.iter()
                .all(|&cut| row_has_cut_boundary(cached, cut))
                .then(|| cached.first_occupied_col())
                .flatten()
        })
        .min()
        .unwrap_or(0);

    let mut starts = Vec::with_capacity(cuts.len() + 1);
    starts.push(min_start);
    starts.extend(cuts.into_iter().filter(|&cut| cut > min_start));
    starts.sort_unstable();
    starts.dedup();

    let mut columns = columns_from_starts(cols, &starts);
    columns.retain(|col| column_has_content(cache, inner_top, inner_bottom, col.start, col.end));
    (columns.len() >= 2).then_some(columns)
}

fn row_has_cut_boundary(cached: &CachedRow, cut: u16) -> bool {
    cut == 0 || !cached.cell_has_text(cut - 1) || !cached.cell_has_text(cut)
}

fn supported_cut_in_gap<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    rows: &[usize],
    start: u16,
    end: u16,
) -> Option<u16> {
    let mut best: Option<((usize, usize, u16), u16)> = None;
    for cut in start..=end {
        let mut boundary_rows = 0usize;
        let mut blank_rows = 0usize;
        for &row in rows {
            let cached = cache.get(row);
            if row_has_cut_boundary(cached, cut) {
                boundary_rows += 1;
            }
            if !cached.cell_has_text(cut) {
                blank_rows += 1;
            }
        }
        if boundary_rows * 3 < rows.len() * 2 {
            continue;
        }
        let score = (boundary_rows, blank_rows, cut);
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, cut));
        }
    }
    best.map(|(_, cut)| cut)
}

pub(super) fn row_has_fixed_width_columns(view: &View, row: u16) -> bool {
    let line = view.line(row);
    fixed_width_column_count(&line) >= 2
}

fn fixed_width_column_count(line: &str) -> usize {
    let mut columns = 0;
    let mut in_word = false;
    let mut space_run = 0;

    for ch in line.chars() {
        if ch.is_whitespace() {
            if in_word {
                space_run += 1;
                if space_run >= 2 {
                    columns += 1;
                    in_word = false;
                }
            }
        } else {
            if !in_word {
                in_word = true;
            }
            space_run = 0;
        }
    }

    if in_word {
        columns += 1;
    }

    columns
}

fn detect_fixed_width_header_row<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    top: usize,
    bottom: usize,
) -> Option<usize> {
    if top >= bottom {
        return None;
    }

    for row in top..bottom {
        if row > top
            && cache.get(row).is_separator
            && has_content_row_below(cache, row, bottom, None)
        {
            let mut candidate = row - 1;
            loop {
                if row_is_fixed_width_structural(cache, candidate) {
                    return Some(candidate);
                }
                if candidate == top {
                    break;
                }
                candidate -= 1;
            }
        }
    }

    (top..=bottom)
        .find(|&row| row_is_fixed_width_structural(cache, row))
        .filter(|&row| cache.get(row).has_letters)
}

fn column_has_content<S: TableSource + ?Sized>(
    cache: &mut RowCache<'_, S>,
    top: usize,
    bottom: usize,
    start: u16,
    end: u16,
) -> bool {
    for row in top..=bottom {
        let cached = cache.get(row);
        if cached.is_separator {
            continue;
        }
        if !cached.range_is_blank(start, end) {
            return true;
        }
    }
    false
}

pub(super) fn is_separator_row(view: &View, row: u16) -> bool {
    let line = view.line(row);
    is_separator_text(&line)
}

/// Returns whether a row consists solely of table border/separator punctuation
/// (ASCII or Unicode box-drawing) with at least three structural characters.
pub(crate) fn is_separator_text(text: &str) -> bool {
    let mut structural = 0usize;
    let mut has_rule = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            continue;
        }
        if matches!(
            ch,
            '-' | '='
                | '_'
                | '+'
                | '─'
                | '━'
                | '┼'
                | '╋'
                | '┬'
                | '┴'
                | '├'
                | '┤'
                | '┌'
                | '┐'
                | '└'
                | '┘'
        ) {
            has_rule = true;
            structural += 1;
        } else if matches!(ch, ':' | '|' | '│') {
            structural += 1;
        } else {
            return false;
        }
    }
    has_rule && structural >= 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::View;
    use std::cell::RefCell;

    struct CountingSource {
        view: View,
        loads: RefCell<HashMap<usize, usize>>,
    }

    impl TableSource for CountingSource {
        fn row_count(&self) -> usize {
            usize::from(self.view.size().0)
        }

        fn col_count(&self) -> u16 {
            self.view.size().1
        }

        fn load_row(&self, row: usize) -> CachedRow {
            *self.loads.borrow_mut().entry(row).or_insert(0) += 1;
            TableSource::load_row(&self.view, row)
        }
    }

    #[test]
    fn detection_loads_each_candidate_row_at_most_once() {
        let mut view = View::new(8, 80);
        view.process_changes(
            b"ID   NAME     AGE  CITY\r\n1    Alpha    31   North\r\n2    Beta     28   South\r\n3    Gamma    45   East\r\n4    Delta    19   West",
        );
        let source = CountingSource {
            view,
            loads: RefCell::new(HashMap::new()),
        };

        let detected = detect_for_source(&source, 2).expect("detect fixed-width table");
        assert_eq!(detected.top, 0);
        assert_eq!(detected.bottom, 4);
        assert!(
            source.loads.borrow().values().all(|&count| count == 1),
            "expected at most 1 load per row, got {:?}",
            source.loads.borrow()
        );
    }

    #[test]
    fn adjacent_three_col_and_sparse_two_col_pipe_tables_stay_separate() {
        let mut view = View::new(6, 24);
        view.process_changes(b"| A | B | C |\r\n| 1 | 2 | 3 |\r\n| X |   |\r\n| Y | 4 |");

        let top_table = detect_for_source(&view, 0).expect("detect 3-col table");
        assert_eq!(top_table.top, 0);
        assert_eq!(top_table.bottom, 1);

        let bottom_table = detect_for_source(&view, 2).expect("detect sparse 2-col table");
        assert_eq!(bottom_table.top, 2);
        assert_eq!(bottom_table.bottom, 3);
        let DetectedTableKind::Pipe { rows, .. } = bottom_table.kind else {
            panic!("expected pipe table");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].row, 2);
        assert_eq!(rows[1].row, 3);
    }

    #[test]
    fn pipe_banner_line_matches_only_single_cell_outer_bordered_rows() {
        assert!(is_pipe_banner_line("| Section |", '|'));
        assert!(is_pipe_banner_line("│ Summary │", '│'));
        assert!(is_pipe_banner_line(r"| A \| B  |", '|'));
        assert!(!is_pipe_banner_line("| Alice |     |", '|'));
        assert!(!is_pipe_banner_line("|       | 42  |", '|'));
        assert!(!is_pipe_banner_line("| A | B |", '|'));
        assert!(!is_pipe_banner_line("prefix | Section |", '|'));
        assert!(!is_pipe_banner_line("| Section | suffix", '|'));
        assert!(is_pipe_banner_line("| a |\u{0301} b |", '|'));
        assert!(!is_pipe_banner_line("| a |\u{0301} b | c |", '|'));
    }

    #[test]
    fn fixed_width_cuts_check_matches_single_column_and_gutter_range_conventions() {
        // Contiguous boundary: `prev.end + 1 == col.start` accepts a blank at either `prev.end` or `col.start`.
        let header_cols = [Column { start: 0, end: 2 }, Column { start: 3, end: 7 }];
        assert!(fixed_width_cuts_respected(&header_cols, |col| col == 3));
        assert!(fixed_width_cuts_respected(&header_cols, |col| col == 2));
        assert!(!fixed_width_cuts_respected(&header_cols, |col| col != 2 && col != 3));

        // Wide blank-detected convention: `prev.end + 1 < col.start` (gutter spans 2..4).
        let blank_cols = [Column { start: 0, end: 1 }, Column { start: 4, end: 6 }];
        // Non-blank text at col.start (4) and spilled text at col 2 with blank at col 3.
        assert!(fixed_width_cuts_respected(&blank_cols, |col| col == 3));
        // Banner spanning across cols 2 and 3 (neither gutter cell blank).
        assert!(!fixed_width_cuts_respected(&blank_cols, |col| col >= 4));
    }

    #[test]
    fn single_cell_banner_does_not_merge_two_headed_pipe_tables() {
        let view = super::super::tests::view_with_lines(
            9,
            24,
            &[
                "| H1 | V1 |",
                "| -- | -- |",
                "| a  | 1  |",
                "| Summary |",
                "| H2 | V2 |",
                "| -- | -- |",
                "| b  | 2  |",
            ],
        );

        let first = detect_for_source(&view, 2).expect("detect first headed table");
        assert_eq!(first.top, 0);
        assert_eq!(first.bottom, 2);
        assert_eq!(first.header_row, Some(0));

        let second = detect_for_source(&view, 6).expect("detect second headed table");
        assert_eq!(second.top, 4);
        assert_eq!(second.bottom, 6);
        assert_eq!(second.header_row, Some(4));
    }

    #[test]
    fn blank_detected_table_preserves_single_space_rows_at_edges_and_rejects_prose() {
        let leading = super::super::tests::view_with_lines(
            4,
            24,
            &["400 50 600", "10  20  30", "70  80  90", ""],
        );
        let lead_table = detect_for_source(&leading, 0).expect("detect leading edge table");
        assert_eq!(lead_table.top, 0);
        assert_eq!(lead_table.bottom, 2);
        let DetectedTableKind::FixedWidth { rows, .. } = lead_table.kind else {
            panic!("expected fixed-width table");
        };
        assert_eq!(rows, [0, 1, 2]);

        let trailing = super::super::tests::view_with_lines(
            4,
            24,
            &["10  20  30", "70  80  90", "400 50 600", ""],
        );
        let trail_table = detect_for_source(&trailing, 2).expect("detect trailing edge table");
        assert_eq!(trail_table.top, 0);
        assert_eq!(trail_table.bottom, 2);
        let DetectedTableKind::FixedWidth { rows, .. } = trail_table.kind else {
            panic!("expected fixed-width table");
        };
        assert_eq!(rows, [0, 1, 2]);

        let consecutive = super::super::tests::view_with_lines(
            8,
            16,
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
        let consec_table = detect_for_source(&consecutive, 3).expect("consecutive edge rows");
        assert_eq!(consec_table.top, 1);
        assert_eq!(consec_table.bottom, 6);
        let DetectedTableKind::FixedWidth { rows, .. } = consec_table.kind else {
            panic!("expected fixed-width table");
        };
        assert_eq!(rows, [1, 2, 3, 4, 5, 6]);

        let opposite_offsets = super::super::tests::view_with_lines(
            6,
            16,
            &["100 20", "10  20", "30  40", "30 400", "50 600", ""],
        );
        let offset_table = detect_for_source(&opposite_offsets, 1).expect("opposite edge offsets");
        assert_eq!(offset_table.top, 0);
        assert_eq!(offset_table.bottom, 4);
        let DetectedTableKind::FixedWidth { rows, .. } = offset_table.kind else {
            panic!("expected fixed-width table");
        };
        assert_eq!(rows, [0, 1, 2, 3, 4]);

        let prose_edge =
            super::super::tests::view_with_lines(4, 24, &["$ ps aux", "100  200", "300  400", ""]);
        let clean = detect_for_source(&prose_edge, 1).expect("detect numeric table");
        assert_eq!(clean.top, 1);
        assert_eq!(clean.bottom, 2);

        let single_struct_prose = super::super::tests::view_with_lines(
            4,
            24,
            &["Name  Val", "alpha 100", "bravo 200", "Done running job"],
        );
        let single_clean = detect_for_source(&single_struct_prose, 0).expect("single structural");
        assert_eq!(single_clean.top, 0);
        assert_eq!(single_clean.bottom, 2);

        let single_multiword = super::super::tests::view_with_lines(
            4,
            24,
            &["Name  Val", "alpha 100", "bravo two words", "gamma 300"],
        );
        let multiword_table =
            detect_for_source(&single_multiword, 0).expect("single structural multiword cell");
        assert_eq!(multiword_table.top, 0);
        assert_eq!(multiword_table.bottom, 3);

        for lead in ["$ ps aux", "Done running job"] {
            let leading_prose = super::super::tests::view_with_lines(
                4,
                24,
                &[lead, "Name  Val", "alpha 100", "bravo 200"],
            );
            let trimmed = detect_for_source(&leading_prose, 1).expect("trim leading prose");
            assert_eq!(trimmed.top, 1, "leading prose `{lead}` leaked");
            assert_eq!(trimmed.bottom, 3);
        }

        let leading_cmd_arg = super::super::tests::view_with_lines(
            4,
            24,
            &["$ cmd arg", "Name   Val", "alpha1 100", "alpha2 200"],
        );
        let trimmed_arg = detect_for_source(&leading_cmd_arg, 1).expect("trim leading cmd arg");
        assert_eq!(trimmed_arg.top, 1);
        assert_eq!(trimmed_arg.bottom, 3);

        let footer_single_struct = super::super::tests::view_with_lines(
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
        for row in [0, 7, 8, 9] {
            let detected = detect_for_source(&footer_single_struct, row)
                .expect("enter deep table with footer");
            assert_eq!(detected.top, 0);
            assert_eq!(detected.bottom, 9);
        }
        assert!(detect_for_source(&footer_single_struct, 10).is_none());
        assert!(detect_for_source(&footer_single_struct, 11).is_none());

        let numeric_to_alpha = super::super::tests::view_with_lines(
            4,
            24,
            &["12  34", "123 ab", "456 cd", "Done running job"],
        );
        let two_row_alpha = super::super::tests::view_with_lines(3, 24, &["12  34", "123 ab", ""]);
        let num_two = detect_for_source(&two_row_alpha, 0).expect("numeric plus aligned text");
        assert_eq!(num_two.top, 0);
        assert_eq!(num_two.bottom, 1);
        assert_eq!(num_two.header_row, None);
        let num_three =
            detect_for_source(&numeric_to_alpha, 0).expect("numeric plus multiple text");
        assert_eq!(num_three.top, 0);
        assert_eq!(num_three.bottom, 2);
        assert_eq!(num_three.header_row, None);

        let footer_adjacent = super::super::tests::view_with_lines(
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
        for row in [0, 7, 8, 9] {
            let first = detect_for_source(&footer_adjacent, row).expect("enter first table");
            assert_eq!(first.top, 0, "wrong top from row {row}");
            assert_eq!(first.bottom, 9, "wrong bottom from row {row}");
        }
        for row in [11, 12] {
            let second = detect_for_source(&footer_adjacent, row).expect("enter second table");
            assert_eq!(second.header_row, Some(11));
            assert_eq!(second.bottom, 12);
        }

        let long_single_struct = super::super::tests::view_with_lines(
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
        let from_top = detect_for_source(&long_single_struct, 0).expect("enter at row 0");
        let from_bottom = detect_for_source(&long_single_struct, 4).expect("enter at row 4");
        assert_eq!(from_top.top, 0);
        assert_eq!(from_top.bottom, 4);
        assert_eq!(from_bottom.top, 0);
        assert_eq!(from_bottom.bottom, 4);
        assert!(detect_for_source(&long_single_struct, 5).is_none());

        for lines in [
            vec!["  12  34", "  56  78", "12345 ab", ""],
            vec!["  12  34", "  560 ab", "12345 cd", ""],
        ] {
            let indented = super::super::tests::view_with_lines(4, 24, &lines);
            let detected = detect_for_source(&indented, 0).expect("detect indented core");
            assert_eq!(detected.top, 0);
            assert_eq!(detected.bottom, 2);
            let DetectedTableKind::FixedWidth {
                left,
                columns,
                rows,
            } = detected.kind
            else {
                panic!("expected fixed-width table");
            };
            assert_eq!(left, 0);
            assert_eq!(columns[0].start, 0);
            assert_eq!(rows, [0, 1, 2]);
        }
    }

    #[test]
    fn manual_tabstop_accepts_full_width_packed_rows_after_spaced_data() {
        for trailing in ["$ done", "Done running job", "job stopped"] {
            let view = super::super::tests::view_with_lines(
                4,
                24,
                &["ID VAL TAG", "a1 100 ok", "abc1234xyz", trailing],
            );
            let model = detect_manual_from_header(&view, 0, &[3, 7]).expect("manual table");
            assert_eq!(model.top(), 0);
            assert_eq!(model.bottom(), 2, "trailing prose `{trailing}` leaked");
        }
    }
}
