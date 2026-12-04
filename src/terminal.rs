//! Terminal state and Lector's Ghostty terminal adapter.

use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    ops::{Range, RangeInclusive},
    sync::Arc,
};

pub use lector_ghostty::{
    CellSnapshot as Cell, ClipboardContentSnapshot as ClipboardContent,
    ClipboardLocationSnapshot as ClipboardLocation, ColorSnapshot as Color,
    CursorShapeSnapshot as CursorShape, CursorSnapshot as Cursor, EffectSnapshot as TerminalEvent,
    ModesSnapshot as TerminalModes, MouseEncoding, MouseProtocol, ProgressSnapshot,
    ProgressStateSnapshot as ProgressState, QuerySnapshot as TerminalQuery, RowSnapshot as Row,
    SemanticKindSnapshot as SemanticKind, StyleSnapshot as Style,
    UnderlineSnapshot as UnderlineStyle,
};

/// A renderer optimization hint recorded alongside Ghostty mutation. Ghostty's
/// resulting snapshot remains authoritative; consumers must validate an
/// operation before translating it to physical-terminal bytes. Engine-produced
/// `WriteRun` text is always ASCII, so its byte length is also its
/// terminal-column count; the observer discards operation hints for non-ASCII
/// output.
pub use lector_ghostty::OperationSnapshot as TerminalOperation;

/// Cell and pixel geometry for one terminal grid.
///
/// Pixel dimensions are expressed per cell because that is the geometry
/// libghostty-vt consumes. The total grid dimensions are derived separately
/// for PTY `winsize` propagation and terminal size reports.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TerminalGeometry {
    pub rows: u16,
    pub cols: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

impl TerminalGeometry {
    pub const fn new(rows: u16, cols: u16, cell_width_px: u32, cell_height_px: u32) -> Self {
        Self {
            rows: if rows == 0 { 1 } else { rows },
            cols: if cols == 0 { 1 } else { cols },
            cell_width_px,
            cell_height_px,
        }
    }

    pub const fn from_cells(rows: u16, cols: u16) -> Self {
        Self::new(rows, cols, 0, 0)
    }

    pub fn from_grid_pixels(rows: u16, cols: u16, width_px: u32, height_px: u32) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        Self::new(
            rows,
            cols,
            width_px / u32::from(cols),
            height_px / u32::from(rows),
        )
    }

    pub const fn width_px(self) -> u32 {
        self.cell_width_px.saturating_mul(self.cols as u32)
    }

    pub const fn height_px(self) -> u32 {
        self.cell_height_px.saturating_mul(self.rows as u32)
    }
}

impl Default for TerminalGeometry {
    fn default() -> Self {
        Self::from_cells(1, 1)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenIdentity {
    #[default]
    Primary,
    Alternate,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct HistoryPosition {
    pub row: usize,
    pub col: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SemanticMark {
    pub kind: SemanticKind,
    pub position: HistoryPosition,
    pub alternate_screen: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalEffects {
    pub bells: usize,
    pub title_changed: bool,
    pub events: Vec<TerminalEvent>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum TerminalDamage {
    #[default]
    None,
    Rows(Vec<RangeInclusive<u16>>),
    Full,
}

impl TerminalDamage {
    pub fn is_dirty(&self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrintBoundary {
    #[default]
    Continue,
    LineFeed,
    CarriageReturn,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrintedRun {
    pub text: String,
    /// Applied before this run's text, even when the text is nonempty.
    pub boundary: PrintBoundary,
    /// Hyperlink spans in this run’s UTF-8 text.
    pub links: Vec<PrintedLink>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrintedLink {
    pub start: usize,
    pub end: usize,
    /// Identity of the OSC 8 opening in this terminal stream.
    pub id: u64,
}

impl PrintedRun {
    pub(crate) fn heap_bytes(&self) -> usize {
        self.text.len().saturating_add(
            self.links
                .capacity()
                .saturating_mul(std::mem::size_of::<PrintedLink>()),
        )
    }
}

/// A print-observer suffix which began after the newest structural or
/// otherwise ambiguous terminal update. The cumulative [`UpdateSummary`]
/// retains whole-frame provenance for screen diffing, while this report keeps
/// later ordinary output independently eligible for progressive reading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinearOutputReport {
    pub printed_runs: Vec<PrintedRun>,
    pub starts_at_record_boundary: bool,
    pub cursor_operations: usize,
    pub scroll_operations: usize,
}

/// How an update transforms a linear-output candidate retained by an older
/// update. This composes associatively, so fragmented parser updates and
/// presentation-journal entries produce the same suffix as one combined
/// update.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum LinearOutputEffect {
    /// No printable or invalidating evidence; preserve an older candidate.
    #[default]
    Preserve,
    /// Safe output which directly extends an older candidate.
    Append(LinearOutputReport),
    /// An ambiguity barrier followed by a new independently safe suffix.
    Replace(LinearOutputReport),
    /// An ambiguity barrier with no later safe output.
    Clear,
}

/// Coordinate-bearing printable writes retained for accessibility evidence.
///
/// Renderer operations are disposable optimization hints, but a write which
/// reached a particular cell can distinguish a completed visually-invisible
/// edit from a cursor-only prefix. Ghostty supplies these runs only while its
/// operation observer is reliable, so absence remains deliberately
/// inconclusive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalCellWrite {
    pub row: u16,
    pub col: u16,
    pub columns: u16,
    pub(crate) revision: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CellWriteBoundary {
    run_count: usize,
    last_run_columns: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateSummary {
    pub effects: TerminalEffects,
    pub damage: TerminalDamage,
    pub pty_replies: Vec<u8>,
    /// Immediate program-status observations. Cumulative summaries omit them.
    #[doc(hidden)]
    pub program_status_updates: Vec<lector_ghostty::ProgramStatusUpdate>,
    pub printed_runs: Vec<PrintedRun>,
    /// Independently composable safe suffix of `printed_runs`. Unlike
    /// `output_report_structural`, this is deliberately not sticky: ordinary
    /// output after an earlier structural batch can start a new candidate.
    pub linear_output_effect: LinearOutputEffect,
    /// At least one update since the last accessibility commit used
    /// structural terminal output, so `printed_runs` must not be treated as a
    /// completed linear record.
    pub output_report_structural: bool,
    /// Whether the newest engine update retained an incomplete authoritative
    /// parser continuation.
    pub parser_continuation: bool,
    pub operations: Vec<TerminalOperation>,
    /// Coordinate spans derived from reliable ASCII write operations and
    /// retained independently of disposable renderer hints.
    #[doc(hidden)]
    // A single contiguous write is the common case. Multiple disjoint spans
    // spill normally; no provenance is truncated to fit the inline storage.
    pub cell_writes: smallvec::SmallVec<[TerminalCellWrite; 1]>,
    pub cursor_operations: usize,
    pub cursor_operations_after_last_line_feed: usize,
    /// Number of observed LF record boundaries. Unlike retained print text,
    /// this fixed-size provenance can survive a snapshot-diff fallback and
    /// distinguish line-oriented output from cursor-addressed interface paint.
    pub line_feed_boundaries: usize,
    pub scroll_operations: usize,
    pub history_changed: bool,
    pub changed_rows: Vec<RangeInclusive<u16>>,
    pub cursor_before: Cursor,
    pub cursor_after: Cursor,
    pub screen_before: ScreenIdentity,
    pub screen_after: ScreenIdentity,
    pub synchronized_output: bool,
    /// This batch crossed an actual false-to-true synchronized-output
    /// boundary, including a close/reopen sequence whose final mode is still
    /// enabled.
    pub synchronized_output_opened: bool,
    /// This batch ended exactly at a real synchronized-output close. It is a
    /// stabilization boundary only after its exact render has flushed.
    pub synchronized_output_closed: bool,
    /// This batch ended at an OSC 133 input-start boundary with no subsequent
    /// visible, structural, semantic, or incomplete parser output.
    pub semantic_input_boundary: bool,
    /// The batch contained RIS or DECSTR. View-owned application policy must
    /// return to its safe default at this boundary.
    pub terminal_reset: bool,
    pub cursor_visibility_restored: bool,
    pub batch_count: usize,
}

impl Default for UpdateSummary {
    fn default() -> Self {
        Self {
            effects: TerminalEffects::default(),
            damage: TerminalDamage::None,
            pty_replies: Vec::new(),
            program_status_updates: Vec::new(),
            printed_runs: Vec::new(),
            linear_output_effect: LinearOutputEffect::Preserve,
            output_report_structural: false,
            parser_continuation: false,
            operations: Vec::new(),
            cell_writes: smallvec::SmallVec::new(),
            cursor_operations: 0,
            cursor_operations_after_last_line_feed: 0,
            line_feed_boundaries: 0,
            scroll_operations: 0,
            history_changed: false,
            changed_rows: Vec::new(),
            cursor_before: Cursor::default(),
            cursor_after: Cursor::default(),
            screen_before: ScreenIdentity::Primary,
            screen_after: ScreenIdentity::Primary,
            synchronized_output: false,
            synchronized_output_opened: false,
            synchronized_output_closed: false,
            semantic_input_boundary: false,
            terminal_reset: false,
            cursor_visibility_restored: false,
            batch_count: 0,
        }
    }
}

impl UpdateSummary {
    pub fn merge(&mut self, mut next: Self) {
        if next.batch_count == 0 {
            return;
        }
        self.linear_output_effect
            .merge(std::mem::take(&mut next.linear_output_effect));
        if self.batch_count == 0 {
            self.cursor_before = next.cursor_before;
            self.screen_before = next.screen_before;
        }
        self.cursor_after = next.cursor_after;
        self.screen_after = next.screen_after;
        self.synchronized_output = next.synchronized_output;
        self.synchronized_output_opened |= next.synchronized_output_opened;
        self.synchronized_output_closed = next.synchronized_output_closed;
        self.semantic_input_boundary = next.semantic_input_boundary;
        self.terminal_reset |= next.terminal_reset;
        self.cursor_visibility_restored = next.cursor_visibility_restored;
        self.batch_count = self.batch_count.saturating_add(next.batch_count);
        self.effects.bells = self.effects.bells.saturating_add(next.effects.bells);
        self.effects.title_changed |= next.effects.title_changed;
        self.effects.events.append(&mut next.effects.events);
        self.pty_replies.append(&mut next.pty_replies);
        self.output_report_structural |= next.output_report_structural;
        self.parser_continuation = next.parser_continuation;
        append_printed_runs(&mut self.printed_runs, next.printed_runs);
        append_terminal_operations(&mut self.operations, next.operations);
        append_terminal_cell_writes(&mut self.cell_writes, next.cell_writes);
        self.cursor_operations = self
            .cursor_operations
            .saturating_add(next.cursor_operations);
        if next.line_feed_boundaries > 0 {
            self.cursor_operations_after_last_line_feed =
                next.cursor_operations_after_last_line_feed;
        } else {
            self.cursor_operations_after_last_line_feed = self
                .cursor_operations_after_last_line_feed
                .saturating_add(next.cursor_operations_after_last_line_feed);
        }
        self.line_feed_boundaries = self
            .line_feed_boundaries
            .saturating_add(next.line_feed_boundaries);
        self.scroll_operations = self
            .scroll_operations
            .saturating_add(next.scroll_operations);
        self.history_changed |= next.history_changed;
        merge_row_ranges(&mut self.changed_rows, next.changed_rows);
        self.damage = merge_damage(
            std::mem::take(&mut self.damage),
            std::mem::take(&mut next.damage),
        );
    }

    pub fn printed_text(&self) -> String {
        let mut text = String::new();
        self.printed_text_into(&mut text);
        text
    }

    pub fn printed_text_into(&self, text: &mut String) {
        printed_runs_text_into(&self.printed_runs, text);
    }

    pub(crate) fn printed_text_with_links_into(
        &self,
        text: &mut String,
        links: &mut Vec<PrintedLink>,
    ) {
        printed_runs_with_links_into(&self.printed_runs, text, Some(links));
    }

    pub(crate) fn cell_write_boundary(&self) -> CellWriteBoundary {
        CellWriteBoundary {
            run_count: self.cell_writes.len(),
            last_run_columns: self.cell_writes.last().map_or(0, |write| write.columns),
        }
    }

    pub(crate) fn wrote_cell_at_since(
        &self,
        boundary: CellWriteBoundary,
        after_revision: Option<u64>,
        row: u16,
        col: u16,
    ) -> bool {
        if let Some(revision) = after_revision {
            return self.cell_writes.iter().any(|write| {
                write.revision > revision && write_run_covers_cell(write, 0, row, col)
            });
        }
        if boundary.run_count > self.cell_writes.len() {
            return false;
        }

        let mut start = boundary.run_count;
        if boundary.run_count > 0 {
            let previous_index = boundary.run_count - 1;
            let Some(previous) = self.cell_writes.get(previous_index) else {
                return false;
            };
            if boundary.last_run_columns > previous.columns {
                return false;
            }
            if boundary.last_run_columns < previous.columns
                && write_run_covers_cell(previous, boundary.last_run_columns, row, col)
            {
                return true;
            }
            start = boundary.run_count;
        }

        self.cell_writes[start..]
            .iter()
            .any(|write| write_run_covers_cell(write, 0, row, col))
    }

    /// Writes the independently safe linear-output suffix into `text` and
    /// returns its presentation metadata, if one exists.
    pub fn linear_output_text_into(&self, text: &mut String) -> Option<&LinearOutputReport> {
        let report = self.linear_output_effect.report()?;
        printed_runs_text_into(&report.printed_runs, text);
        Some(report)
    }

    /// Writes a suffix which is safe to announce independently of the whole
    /// frame. A fragment that follows an ambiguity barrier still needs the
    /// authoritative screen diff; a completed record provides its own
    /// validation boundary and may be reported immediately.
    pub fn readable_linear_output_text_into(
        &self,
        text: &mut String,
    ) -> Option<&LinearOutputReport> {
        let report = self.readable_linear_output_report()?;
        printed_runs_text_into(&report.printed_runs, text);
        Some(report)
    }

    pub(crate) fn readable_linear_output_text_with_links_into(
        &self,
        text: &mut String,
        links: &mut Vec<PrintedLink>,
    ) -> Option<&LinearOutputReport> {
        let report = self.readable_linear_output_report()?;
        printed_runs_with_links_into(&report.printed_runs, text, Some(links));
        Some(report)
    }

    /// Whether the independently readable report accounts for every printable
    /// run in this update. A suffix after an ambiguity barrier is safe to
    /// announce, but it cannot by itself consume earlier printable output.
    pub fn readable_linear_output_covers_printed_output(&self) -> bool {
        self.readable_linear_output_report()
            .is_some_and(|report| report.printed_runs == self.printed_runs)
    }

    /// Whether the parallel print observer retains ordinary primary-screen
    /// output after the newest ambiguity barrier.
    pub fn has_linear_output_report(&self) -> bool {
        self.linear_output_effect.report().is_some()
    }

    /// Whether the safe linear-output suffix ends at a completed record.
    pub fn completes_linear_output_record(&self) -> bool {
        if self.parser_continuation {
            return false;
        }
        match &self.linear_output_effect {
            LinearOutputEffect::Append(report) => report.completes_record(),
            LinearOutputEffect::Replace(report) => report.independently_completes_record(),
            LinearOutputEffect::Preserve | LinearOutputEffect::Clear => false,
        }
    }

    fn readable_linear_output_report(&self) -> Option<&LinearOutputReport> {
        if self.parser_continuation {
            return None;
        }
        match &self.linear_output_effect {
            LinearOutputEffect::Append(report) => Some(report),
            LinearOutputEffect::Replace(report) if report.independently_completes_record() => {
                Some(report)
            }
            LinearOutputEffect::Preserve
            | LinearOutputEffect::Replace(_)
            | LinearOutputEffect::Clear => None,
        }
    }
}

impl LinearOutputEffect {
    fn report(&self) -> Option<&LinearOutputReport> {
        match self {
            Self::Append(report) | Self::Replace(report) => Some(report),
            Self::Preserve | Self::Clear => None,
        }
    }

    fn merge(&mut self, next: Self) {
        match next {
            Self::Preserve => {}
            Self::Clear => *self = Self::Clear,
            Self::Replace(report) => *self = Self::Replace(report),
            Self::Append(next_report) => match self {
                Self::Preserve => *self = Self::Append(next_report),
                Self::Append(report) | Self::Replace(report) => report.append(next_report),
                Self::Clear => *self = Self::Replace(next_report),
            },
        }
    }
}

impl LinearOutputReport {
    fn append(&mut self, next: Self) {
        append_printed_runs(&mut self.printed_runs, next.printed_runs);
        self.cursor_operations = self
            .cursor_operations
            .saturating_add(next.cursor_operations);
        self.scroll_operations = self
            .scroll_operations
            .saturating_add(next.scroll_operations);
    }

    fn completes_record(&self) -> bool {
        self.residual_carriage_returns_are_record_prefixes()
            && self
                .printed_runs
                .last()
                .is_some_and(|run| run.boundary == PrintBoundary::LineFeed && run.text.is_empty())
    }

    /// A suffix which follows ambiguous cursor state can only stand on its
    /// own when it starts at a physical record boundary. Starting in a later
    /// column (for example, after an unmodeled tab) requires the authoritative
    /// document diff so earlier text in the same record cannot disappear.
    fn independently_completes_record(&self) -> bool {
        self.starts_at_record_boundary && self.completes_record()
    }

    fn residual_carriage_returns_are_record_prefixes(&self) -> bool {
        let mut content_since_line_feed = !self.starts_at_record_boundary;
        for run in &self.printed_runs {
            match run.boundary {
                PrintBoundary::Continue => {}
                PrintBoundary::LineFeed => {
                    content_since_line_feed = false;
                }
                PrintBoundary::CarriageReturn if content_since_line_feed => return false,
                PrintBoundary::CarriageReturn => {}
            }
            if !run.text.is_empty() {
                content_since_line_feed = true;
            }
        }
        true
    }
}

fn printed_runs_text_into(runs: &[PrintedRun], text: &mut String) {
    printed_runs_with_links_into(runs, text, None);
}

fn printed_runs_with_links_into(
    runs: &[PrintedRun],
    text: &mut String,
    mut links: Option<&mut Vec<PrintedLink>>,
) {
    text.clear();
    if let Some(links) = links.as_deref_mut() {
        links.clear();
    }
    for run in runs {
        match run.boundary {
            PrintBoundary::Continue => {}
            PrintBoundary::LineFeed => {
                if !text.is_empty() {
                    text.push('\n');
                }
            }
            PrintBoundary::CarriageReturn => {
                let line_start = text.rfind('\n').map_or(0, |index| index + 1);
                text.truncate(line_start);
                if let Some(links) = links.as_deref_mut() {
                    links.truncate(links.partition_point(|link| link.start < line_start));
                }
            }
        }
        if let Some(links) = links.as_deref_mut() {
            extend_printed_links(links, run.links.iter().copied(), text.len());
        }
        text.push_str(&run.text);
    }
}

fn extend_printed_links(
    links: &mut Vec<PrintedLink>,
    source: impl IntoIterator<Item = PrintedLink>,
    offset: usize,
) {
    for mut link in source {
        link.start += offset;
        link.end += offset;
        if let Some(last) = links.last_mut()
            && last.id == link.id
            && last.end == link.start
        {
            last.end = link.end;
        } else {
            links.push(link);
        }
    }
}

fn coalesce_printed_run(previous: &mut PrintedRun, run: &mut PrintedRun) -> bool {
    if run.boundary == PrintBoundary::LineFeed
        && previous.boundary == PrintBoundary::CarriageReturn
        && previous.text.is_empty()
    {
        previous.boundary = PrintBoundary::LineFeed;
        previous.text = std::mem::take(&mut run.text);
        previous.links = std::mem::take(&mut run.links);
        return true;
    }
    if run.boundary == PrintBoundary::Continue {
        if previous.text.is_empty() {
            previous.links = std::mem::take(&mut run.links);
            previous.text = std::mem::take(&mut run.text);
        } else {
            extend_printed_links(
                &mut previous.links,
                run.links.iter().copied(),
                previous.text.len(),
            );
            previous.text.push_str(&run.text);
        }
        return true;
    }
    false
}

fn append_printed_runs(target: &mut Vec<PrintedRun>, source: Vec<PrintedRun>) {
    for mut run in source {
        if target
            .last_mut()
            .is_some_and(|previous| coalesce_printed_run(previous, &mut run))
        {
            continue;
        }
        target.push(run);
    }
}

// A public `UpdateSummary` may contain manually constructed Unicode WriteRuns,
// so their byte length cannot be cached or treated as a column count. Split
// coalesced runs on fixed absolute-column boundaries instead: every adjacency
// rescan is then bounded while merge grouping and Unicode column semantics stay
// deterministic. UTF-8 uses at most four bytes per scalar value.
const MAX_COALESCED_WRITE_RUN_COLUMNS: usize = 256;
const MAX_COALESCED_WRITE_RUN_BYTES: usize = MAX_COALESCED_WRITE_RUN_COLUMNS * 4;

fn append_terminal_operations(target: &mut Vec<TerminalOperation>, source: Vec<TerminalOperation>) {
    for operation in source {
        match operation {
            TerminalOperation::WriteRun { row, col, text } => {
                append_terminal_write_run(target, row, col, text);
            }
            operation => target.push(operation),
        }
    }
}

fn append_terminal_cell_writes(
    target: &mut smallvec::SmallVec<[TerminalCellWrite; 1]>,
    source: smallvec::SmallVec<[TerminalCellWrite; 1]>,
) {
    for write in source {
        if write.columns == 0 {
            continue;
        }
        if let Some(previous) = target.last_mut()
            && previous.row == write.row
            && previous.revision == write.revision
            && usize::from(previous.col) / MAX_COALESCED_WRITE_RUN_COLUMNS
                == usize::from(write.col) / MAX_COALESCED_WRITE_RUN_COLUMNS
            && previous
                .columns
                .checked_add(write.columns)
                .is_some_and(|columns| usize::from(columns) <= MAX_COALESCED_WRITE_RUN_COLUMNS)
            && previous.col.checked_add(previous.columns) == Some(write.col)
        {
            previous.columns += write.columns;
        } else {
            target.push(write);
        }
    }
}

fn write_run_covers_cell(write: &TerminalCellWrite, start_column: u16, row: u16, col: u16) -> bool {
    if write.row != row {
        return false;
    }
    let Some(start_col) = write.col.checked_add(start_column) else {
        return false;
    };
    col.checked_sub(start_col)
        .is_some_and(|offset| offset < write.columns.saturating_sub(start_column))
}

fn append_terminal_write_run(
    target: &mut Vec<TerminalOperation>,
    row: u16,
    col: u16,
    text: String,
) {
    if text.is_empty() || col == u16::MAX {
        append_terminal_write_run_chunk(target, row, col, text);
        return;
    }

    let mut chunk_start = 0usize;
    let mut chunk_col = col;
    let mut chunk_columns = 0usize;
    let mut chunk_limit =
        MAX_COALESCED_WRITE_RUN_COLUMNS - usize::from(chunk_col) % MAX_COALESCED_WRITE_RUN_COLUMNS;
    let mut split = false;
    for (byte_index, _) in text.char_indices() {
        if chunk_columns == chunk_limit {
            append_terminal_write_run_chunk(
                target,
                row,
                chunk_col,
                text[chunk_start..byte_index].to_owned(),
            );
            split = true;
            chunk_col = chunk_col.saturating_add(chunk_columns.try_into().unwrap_or(u16::MAX));
            chunk_start = byte_index;
            chunk_columns = 0;
            if chunk_col == u16::MAX {
                append_terminal_write_run_chunk(
                    target,
                    row,
                    chunk_col,
                    text[chunk_start..].to_owned(),
                );
                return;
            }
            chunk_limit = MAX_COALESCED_WRITE_RUN_COLUMNS
                - usize::from(chunk_col) % MAX_COALESCED_WRITE_RUN_COLUMNS;
        }
        chunk_columns = chunk_columns.saturating_add(1);
    }

    if split {
        append_terminal_write_run_chunk(target, row, chunk_col, text[chunk_start..].to_owned());
    } else {
        append_terminal_write_run_chunk(target, row, chunk_col, text);
    }
}

fn append_terminal_write_run_chunk(
    target: &mut Vec<TerminalOperation>,
    row: u16,
    col: u16,
    text: String,
) {
    if let Some(TerminalOperation::WriteRun {
        row: previous_row,
        col: previous_col,
        text: previous_text,
    }) = target.last_mut()
        && *previous_row == row
        && usize::from(*previous_col) / MAX_COALESCED_WRITE_RUN_COLUMNS
            == usize::from(col) / MAX_COALESCED_WRITE_RUN_COLUMNS
        && previous_text
            .len()
            .checked_add(text.len())
            .is_some_and(|len| len <= MAX_COALESCED_WRITE_RUN_BYTES)
        && write_run_end_col(*previous_col, previous_text) == col
    {
        previous_text.push_str(&text);
    } else {
        target.push(TerminalOperation::WriteRun { row, col, text });
    }
}

fn write_run_end_col(col: u16, text: &str) -> u16 {
    // The caller bounds this scan to one fixed-column chunk. Engine-produced
    // write hints are ASCII, while manually constructed Unicode hints retain
    // their public character-column semantics.
    let columns = if text.is_ascii() {
        text.len()
    } else {
        text.chars().count()
    };
    col.saturating_add(columns.try_into().unwrap_or(u16::MAX))
}

fn merge_damage(left: TerminalDamage, right: TerminalDamage) -> TerminalDamage {
    match (left, right) {
        (TerminalDamage::Full, _) | (_, TerminalDamage::Full) => TerminalDamage::Full,
        (TerminalDamage::None, damage) | (damage, TerminalDamage::None) => damage,
        (TerminalDamage::Rows(mut left), TerminalDamage::Rows(right)) => {
            merge_row_ranges(&mut left, right);
            TerminalDamage::Rows(left)
        }
    }
}

fn normalize_row_ranges(ranges: &mut Vec<RangeInclusive<u16>>) {
    ranges.sort_unstable_by_key(|range| *range.start());
    coalesce_sorted_row_ranges(ranges);
}

fn merge_row_ranges(target: &mut Vec<RangeInclusive<u16>>, mut source: Vec<RangeInclusive<u16>>) {
    if !row_ranges_are_normalized(target) {
        normalize_row_ranges(target);
    }
    if !row_ranges_are_normalized(&source) {
        normalize_row_ranges(&mut source);
    }
    if source.is_empty() {
        return;
    }
    if target.is_empty() {
        *target = source;
        return;
    }

    if source
        .first()
        .is_some_and(|first| first.start() >= target.last().expect("target is nonempty").start())
    {
        for range in source {
            append_sorted_row_range(target, range);
        }
        return;
    }

    // Both inputs are sorted and disjoint internally. Grow the target once,
    // then perform the ordinary backwards merge with `source` as the separate
    // right-hand storage. This reuses the target allocation and avoids sorting
    // or rebuilding all previously accumulated ranges.
    let left_len = target.len();
    let right_len = source.len();
    target.resize(left_len.saturating_add(right_len), 0..=0);
    let mut left = left_len;
    let mut right = right_len;
    let mut write = left_len.saturating_add(right_len);
    while left > 0 || right > 0 {
        write -= 1;
        let take_left =
            right == 0 || (left > 0 && target[left - 1].start() > source[right - 1].start());
        if take_left {
            left -= 1;
            if write != left {
                target[write] = target[left].clone();
            }
        } else {
            right -= 1;
            target[write] = source[right].clone();
        }
    }
    coalesce_sorted_row_ranges(target);
}

fn row_ranges_are_normalized(ranges: &[RangeInclusive<u16>]) -> bool {
    ranges
        .windows(2)
        .all(|pair| pair[1].start() > &pair[0].end().saturating_add(1))
}

fn append_sorted_row_range(target: &mut Vec<RangeInclusive<u16>>, range: RangeInclusive<u16>) {
    if let Some(previous) = target.last_mut()
        && range.start() <= &previous.end().saturating_add(1)
    {
        let start = *previous.start();
        let end = (*previous.end()).max(*range.end());
        *previous = start..=end;
    } else {
        target.push(range);
    }
}

fn coalesce_sorted_row_ranges(ranges: &mut Vec<RangeInclusive<u16>>) {
    let mut write = 0usize;
    for read in 0..ranges.len() {
        if write > 0 && ranges[read].start() <= &ranges[write - 1].end().saturating_add(1) {
            let start = *ranges[write - 1].start();
            let end = (*ranges[write - 1].end()).max(*ranges[read].end());
            ranges[write - 1] = start..=end;
        } else {
            if write != read {
                ranges[write] = ranges[read].clone();
            }
            write += 1;
        }
    }
    ranges.truncate(write);
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Viewport {
    #[default]
    Live,
    Scrollback(usize),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalSnapshot {
    pub rows: Arc<Vec<Row>>,
    pub scrollback: VecDeque<Row>,
    pub cursor: Cursor,
    pub geometry: TerminalGeometry,
    pub screen: ScreenIdentity,
    pub modes: TerminalModes,
    pub title: Option<String>,
    pub working_directory: Option<String>,
    pub progress: ProgressSnapshot,
    pub semantic_marks: Vec<SemanticMark>,
    /// Monotonic lineage coordinate of the bounded primary-history window.
    /// This is stable across Ghostty's internal whole-page coordinate rebases.
    pub history_origin: usize,
    pub scrollback_extent: usize,
    pub viewport: Viewport,
}

impl TerminalSnapshot {
    pub fn size(&self) -> (u16, u16) {
        (
            self.rows.len().try_into().unwrap_or(u16::MAX),
            self.rows
                .first()
                .map_or(0, |row| row.cells.len().try_into().unwrap_or(u16::MAX)),
        )
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&Cell> {
        self.rows.get(usize::from(row))?.cells.get(usize::from(col))
    }

    pub fn row_wrapped(&self, row: u16) -> bool {
        self.rows
            .get(usize::from(row))
            .is_some_and(|row| row.wrapped)
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        (self.cursor.row, self.cursor.col)
    }

    pub fn alternate_screen(&self) -> bool {
        self.screen == ScreenIdentity::Alternate
    }

    pub fn application_keypad(&self) -> bool {
        self.modes.application_keypad
    }

    pub fn application_cursor(&self) -> bool {
        self.modes.application_cursor
    }

    pub fn hide_cursor(&self) -> bool {
        !self.cursor.visible
    }

    pub fn bracketed_paste(&self) -> bool {
        self.modes.bracketed_paste
    }

    pub fn focus_reporting(&self) -> bool {
        self.modes.focus_reporting
    }

    pub fn kitty_keyboard_flags(&self) -> u8 {
        self.modes.kitty_keyboard_flags
    }

    pub fn mouse_protocol_mode(&self) -> MouseProtocol {
        self.modes.mouse_protocol
    }

    pub fn mouse_protocol_encoding(&self) -> MouseEncoding {
        self.modes.mouse_encoding
    }

    pub fn contents(&self) -> String {
        let mut out = String::new();
        self.contents_into(&mut out);
        out
    }

    pub fn contents_into(&self, out: &mut String) {
        out.clear();
        self.contents_with_cell_visitor(out, |_, _| {});
    }

    pub(crate) fn linked_contents(&self) -> (String, Vec<Range<usize>>) {
        let mut links = LinkSpans::default();
        let mut text = String::new();
        self.contents_with_cell_visitor(&mut text, |offset, cell| {
            links.visit(offset, cell.contents(), cell.hyperlink.as_deref());
        });
        (text, links.spans)
    }

    fn contents_with_cell_visitor<'a>(
        &'a self,
        contents: &mut String,
        mut visit: impl FnMut(usize, &'a Cell),
    ) {
        let mut wrapping = false;
        for row in self.rows.iter() {
            let row_start = contents.len();
            row.append_contents_range_with_cells(
                contents,
                0,
                row.cells.len(),
                |offset, _, cell| {
                    visit(offset, cell);
                },
            );
            if contents.len() == row_start && wrapping {
                contents.push('\n');
            }
            if !row.wrapped {
                contents.push('\n');
            }
            wrapping = row.wrapped;
        }
        while contents.ends_with('\n') {
            contents.pop();
        }
    }

    pub fn rows(&self, start: u16, width: u16) -> impl Iterator<Item = String> + '_ {
        self.rows
            .iter()
            .map(move |row| row_contents(row, start, width))
    }

    pub fn contents_between(
        &self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
    ) -> String {
        self.contents_between_with_cells(start_row, start_col, end_row, end_col, |_, _, _, _| {})
    }

    /// Visits each emitted grapheme, plus the position after a hard newline.
    pub(crate) fn contents_between_with_cells<'a>(
        &'a self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
        mut visit: impl FnMut(usize, u16, u16, Option<&'a Cell>),
    ) -> String {
        let (_, cols) = self.size();
        let mut contents = String::new();
        for row_index in start_row..=end_row {
            let Some(row) = self.rows.get(usize::from(row_index)) else {
                break;
            };
            let start = if row_index == start_row { start_col } else { 0 };
            let end = if row_index == end_row { end_col } else { cols };
            row.append_contents_range_with_cells(
                &mut contents,
                usize::from(start),
                usize::from(end.saturating_sub(start)),
                |offset, col, cell| visit(offset, row_index, col as u16, Some(cell)),
            );
            if row_index != end_row && !row.wrapped {
                contents.push('\n');
                visit(contents.len(), row_index + 1, 0, None);
            }
        }
        contents
    }

    pub(crate) fn contents_with_links(
        &self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
    ) -> (String, Vec<Range<usize>>) {
        self.contents_excluding_link(start_row, start_col, end_row, end_col, 0..0)
    }

    fn review_link(&self, (row, col): (u16, u16)) -> Option<&str> {
        let cell = self.cell(row, col)?;
        let lead = if cell.is_wide_continuation() {
            self.cell(row, col.checked_sub(1)?)?
        } else {
            cell
        };
        lead.hyperlink.as_deref()
    }

    pub(crate) fn left_review_link(
        &self,
        previous: Option<(u16, u16)>,
        current: (u16, u16),
    ) -> bool {
        previous.and_then(|p| self.review_link(p)).is_some() && self.review_link(current).is_none()
    }

    pub(crate) fn review_contents_with_links(
        &self,
        previous: Option<(u16, u16)>,
        current: (u16, u16),
        read: Range<u16>,
    ) -> (String, Vec<Range<usize>>) {
        let position = |(row, col)| HistoryPosition {
            row: usize::from(row),
            col,
        };
        let continued = continued_link(
            previous.map(position),
            position(current),
            read.clone(),
            self.size().1,
            |row, col| self.review_link((row as u16, col)),
            |row| self.row_wrapped(row as u16),
        );
        self.contents_excluding_link(current.0, read.start, current.0, read.end, continued)
    }

    fn contents_excluding_link(
        &self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
        continued: Range<u16>,
    ) -> (String, Vec<Range<usize>>) {
        let mut links = LinkSpans::default();
        let text = self.contents_between_with_cells(
            start_row,
            start_col,
            end_row,
            end_col,
            |offset, _, col, cell| {
                if let Some(cell) = cell {
                    let uri = cell
                        .hyperlink
                        .as_deref()
                        .filter(|_| !continued.contains(&col));
                    links.visit(offset, cell.contents(), uri);
                }
            },
        );
        (text, links.spans)
    }

    pub fn contents_full(&self) -> String {
        let mut out = String::new();
        self.contents_full_into(&mut out);
        out
    }

    pub fn contents_full_into(&self, out: &mut String) {
        out.clear();
        let (_, cols) = self.size();
        for row in self.rows.iter() {
            append_full_row(row, cols, out);
        }
    }

    /// Writes the complete reviewable terminal document into `out`.
    ///
    /// Retained primary-screen history precedes the visible grid. Keeping the
    /// two regions in one sequence makes an ordinary bottom-margin scroll an
    /// append: a row which moves from the grid into history retains the same
    /// position in this document and must not be reported as new output.
    pub fn document_contents_into(&self, out: &mut String) {
        out.clear();
        let (_, cols) = self.size();
        for row in self.scrollback.iter().chain(self.rows.iter()) {
            append_full_row(row, cols, out);
        }
    }

    /// Normalized physical rows with link ranges in the same byte coordinates
    /// as the visible or history-inclusive accessibility text cache.
    pub(crate) fn physical_contents_with_links_into(
        &self,
        history: bool,
        out: &mut String,
        spans: &mut Vec<Range<usize>>,
    ) {
        out.clear();
        spans.clear();
        let mut links = LinkSpans {
            previous: None,
            spans: std::mem::take(spans),
        };
        let (_, cols) = self.size();
        let history = self.scrollback.iter().filter(|_| history);
        for row in history.chain(self.rows.iter()) {
            let row_start = out.len();
            let first_link = links.spans.len();
            row.append_contents_range_with_cells(out, 0, usize::from(cols), |offset, _, cell| {
                let hyperlink = cell.hyperlink.as_deref();
                if offset == row_start
                    && hyperlink.is_some()
                    && links.previous == hyperlink
                    && let Some(last) = links.spans.last_mut()
                    && last.end + 1 == row_start
                {
                    // Preserve the link across the inserted separator on a
                    // soft wrap, without treating unrelated rows as one.
                    last.end = row_start;
                }
                links.visit(offset, cell.contents(), hyperlink);
            });
            let row_end = row_start + out[row_start..].trim_end().len();
            out.truncate(row_end);
            for span in &mut links.spans[first_link.saturating_sub(1)..] {
                span.start = span.start.min(row_end);
                span.end = span.end.min(row_end);
            }
            if !row.wrapped || row_start == row_end {
                links.previous = None;
            }
            out.push('\n');
        }
        *spans = links.spans;
    }

    /// Returns whether any visible cell contains a non-whitespace character.
    ///
    /// This is equivalent to `!self.contents().trim().is_empty()` without
    /// constructing the whole-screen string.
    pub fn has_visible_non_whitespace_content(&self) -> bool {
        self.rows.iter().any(|row| {
            row.cells.iter().any(|cell| {
                !cell.continuation
                    && cell
                        .grapheme
                        .chars()
                        .any(|character| !character.is_whitespace())
            })
        })
    }
}

fn append_full_row(row: &Row, cols: u16, out: &mut String) {
    let row_start = out.len();
    append_row_contents(row, 0, cols, out);
    let trimmed_row_len = out[row_start..].trim_end().len();
    out.truncate(row_start + trimmed_row_len);
    out.push('\n');
}

/// Columns in this readback that belong to the OSC 8 run the cursor stayed in.
/// A hard row break or an intervening unlinked cell separates equal URLs.
pub(crate) fn continued_link<'a>(
    previous: Option<HistoryPosition>,
    current: HistoryPosition,
    read: Range<u16>,
    width: u16,
    link_at: impl Fn(usize, u16) -> Option<&'a str>,
    wrapped: impl Fn(usize) -> bool,
) -> Range<u16> {
    let Some(previous) = previous else {
        return 0..0;
    };
    let Some(uri) = link_at(current.row, current.col) else {
        return 0..0;
    };
    let (first, last) = (previous.min(current), previous.max(current));
    for row in first.row..=last.row {
        if row < last.row && !wrapped(row) {
            return 0..0;
        }
        let start = if row == first.row { first.col } else { 0 };
        let end = if row == last.row { last.col + 1 } else { width };
        if (start..end).any(|col| link_at(row, col) != Some(uri)) {
            return 0..0;
        }
    }
    let mut start = current.col;
    let mut end = current.col + 1;
    while start > read.start && link_at(current.row, start - 1) == Some(uri) {
        start -= 1;
    }
    while end < read.end && link_at(current.row, end) == Some(uri) {
        end += 1;
    }
    start..end
}

/// Collects half-open UTF-8 byte ranges of contiguous OSC 8 cells.
#[derive(Default)]
pub(crate) struct LinkSpans<'a> {
    previous: Option<&'a str>,
    pub(crate) spans: Vec<Range<usize>>,
}

impl<'a> LinkSpans<'a> {
    pub(crate) fn visit(&mut self, start: usize, text: &str, hyperlink: Option<&'a str>) {
        let end = start + text.len();
        if hyperlink.is_some() && end > start {
            if self.previous == hyperlink
                && let Some(last) = self.spans.last_mut()
                && last.end == start
            {
                last.end = end;
            } else {
                self.spans.push(start..end);
            }
        }
        self.previous = hyperlink;
    }
}

pub(crate) fn trim_linked_text<'a>(text: &'a str, links: &mut [Range<usize>]) -> &'a str {
    let start = text.len() - text.trim_start().len();
    let trimmed = text.trim();
    let end = start + trimmed.len();
    for link in links {
        *link = link.start.clamp(start, end) - start..link.end.clamp(start, end) - start;
    }
    trimmed
}

fn row_contents(row: &Row, start: u16, width: u16) -> String {
    let mut output = String::new();
    append_row_contents(row, start, width, &mut output);
    output
}

fn append_row_contents(row: &Row, start: u16, width: u16, output: &mut String) {
    row.append_contents_range_to(output, usize::from(start), usize::from(width));
}

fn full_row_range(rows: u16) -> Vec<RangeInclusive<u16>> {
    (rows > 0).then(|| 0..=rows - 1).into_iter().collect()
}

pub use lector_ghostty::{
    ClipboardContentSnapshot as GhosttyClipboardContent,
    ClipboardLocationSnapshot as GhosttyClipboardLocation, CursorSnapshot as GhosttyCursor,
    EffectSnapshot as GhosttyEffect, ModesSnapshot as GhosttyModes,
    OperationSnapshot as GhosttyOperation, PrintBoundarySnapshot as GhosttyPrintBoundary,
    ProgressStateSnapshot as GhosttyProgressState, QuerySnapshot as GhosttyQuery,
    RenderDamageSnapshot as GhosttyDamage, SemanticKindSnapshot as GhosttySemanticKind,
    TerminalSnapshot as GhosttySnapshot, UpdateSnapshot as GhosttyUpdate,
};

/// Lector's sole authoritative terminal engine.
///
/// This adapter is intentionally not `Send` or `Sync`: the owned Ghostty
/// handles stay on the thread where the engine was constructed.
pub struct GhosttyEngine {
    terminal: lector_ghostty::Terminal,
    snapshot: TerminalSnapshot,
    viewport: Viewport,
    synchronized_output_open_snapshot: Option<TerminalSnapshot>,
    #[cfg(test)]
    snapshot_refresh_count: usize,
    #[cfg(test)]
    history_snapshot_refresh_count: usize,
    #[cfg(test)]
    history_snapshot_extract_count: std::cell::Cell<usize>,
    #[cfg(test)]
    history_range_row_reads: usize,
}

/// A Ghostty-owned review anchor. The reference follows its cell through
/// scrolling and reflow and resolves to `None` once that cell leaves Lector's
/// logically retained history window.
pub struct GhosttyReviewMark {
    reference: lector_ghostty::TrackedGridRef,
    alternate_screen: bool,
}

const _: () = {
    struct Check<T: ?Sized>(std::marker::PhantomData<T>);
    trait AmbiguousIfSend<A> {
        fn marker() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for Check<T> {}
    impl<T: ?Sized + Send> AmbiguousIfSend<u8> for Check<T> {}

    trait AmbiguousIfSync<A> {
        fn marker() {}
    }
    impl<T: ?Sized> AmbiguousIfSync<()> for Check<T> {}
    impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for Check<T> {}

    let _ = <Check<GhosttyEngine> as AmbiguousIfSend<_>>::marker;
    let _ = <Check<GhosttyEngine> as AmbiguousIfSync<_>>::marker;
};

impl GhosttyEngine {
    pub fn new(rows: u16, cols: u16) -> Result<Self, lector_ghostty::Error> {
        Self::new_with_scrollback(rows, cols, 10_000)
    }

    pub fn new_with_scrollback(
        rows: u16,
        cols: u16,
        scrollback_capacity: usize,
    ) -> Result<Self, lector_ghostty::Error> {
        let profile = crate::terminal_protocol::VirtualTerminalProfile::lector(
            TerminalGeometry::from_cells(rows, cols),
            crate::terminal_protocol::ColorScheme::Dark,
        );
        Self::new_with_scrollback_and_profile(rows, cols, scrollback_capacity, profile)
    }

    pub fn new_with_profile(
        rows: u16,
        cols: u16,
        profile: crate::terminal_protocol::VirtualTerminalProfile,
    ) -> Result<Self, lector_ghostty::Error> {
        Self::new_with_scrollback_and_profile(rows, cols, 10_000, profile)
    }

    fn new_with_scrollback_and_profile(
        rows: u16,
        cols: u16,
        scrollback_capacity: usize,
        profile: crate::terminal_protocol::VirtualTerminalProfile,
    ) -> Result<Self, lector_ghostty::Error> {
        let terminal = lector_ghostty::Terminal::new_with_profile(
            rows,
            cols,
            scrollback_capacity,
            lector_ghostty::TerminalProfile {
                rows: profile.geometry.rows,
                columns: profile.geometry.cols,
                cell_width: profile.geometry.cell_width_px,
                cell_height: profile.geometry.cell_height_px,
                color_scheme: match profile.colors.color_scheme {
                    crate::terminal_protocol::ColorScheme::Light => {
                        lector_ghostty::TerminalColorScheme::Light
                    }
                    crate::terminal_protocol::ColorScheme::Dark => {
                        lector_ghostty::TerminalColorScheme::Dark
                    }
                },
                default_foreground: Some(lector_ghostty::TerminalDefaultColor::new(
                    profile.colors.default_foreground.red,
                    profile.colors.default_foreground.green,
                    profile.colors.default_foreground.blue,
                )),
                default_background: Some(lector_ghostty::TerminalDefaultColor::new(
                    profile.colors.default_background.red,
                    profile.colors.default_background.green,
                    profile.colors.default_background.blue,
                )),
                enquiry: profile.enquiry,
                version: profile.version,
                da_conformance: profile.da_conformance,
                da_features: profile.da_features,
                da_device_type: profile.da_device_type,
                da_firmware_version: profile.da_firmware_version,
                da_unit_id: profile.da_unit_id,
                clipboard_read: profile.clipboard_read,
            },
        )?;
        let snapshot = normalize_ghostty_snapshot(terminal.snapshot());
        Ok(Self {
            terminal,
            snapshot,
            viewport: Viewport::Live,
            synchronized_output_open_snapshot: None,
            #[cfg(test)]
            snapshot_refresh_count: 0,
            #[cfg(test)]
            history_snapshot_refresh_count: 0,
            #[cfg(test)]
            history_snapshot_extract_count: std::cell::Cell::new(0),
            #[cfg(test)]
            history_range_row_reads: 0,
        })
    }

    pub fn try_advance(&mut self, bytes: &[u8]) -> Result<UpdateSummary, lector_ghostty::Error> {
        let mut update = self.terminal.advance(bytes)?;
        let synchronized_output_opened = update.synchronized_output_open_snapshot.is_some();
        self.synchronized_output_open_snapshot = update
            .synchronized_output_open_snapshot
            .take()
            .map(|snapshot| normalize_ghostty_snapshot(&snapshot));
        self.refresh_snapshot_after_update(&update.damage)?;
        let mut update = normalize_ghostty_update(update);
        update.synchronized_output_opened = synchronized_output_opened;
        Ok(update)
    }

    pub fn take_synchronized_output_open_snapshot(&mut self) -> Option<TerminalSnapshot> {
        self.synchronized_output_open_snapshot.take()
    }

    /// Fallible direct adapter API. Production callers use [`Self::advance_update`];
    /// diagnostics and adapter tests can retain the underlying error.
    pub fn advance(&mut self, bytes: &[u8]) -> Result<UpdateSummary, lector_ghostty::Error> {
        self.try_advance(bytes)
    }

    /// Changes only the application-facing colour query contract. The live
    /// grid and every parser, history, and presentation state remain intact.
    pub fn set_virtual_terminal_colors(
        &mut self,
        colors: crate::terminal_protocol::VirtualTerminalColors,
    ) {
        let color_scheme = match colors.color_scheme {
            crate::terminal_protocol::ColorScheme::Light => {
                lector_ghostty::TerminalColorScheme::Light
            }
            crate::terminal_protocol::ColorScheme::Dark => {
                lector_ghostty::TerminalColorScheme::Dark
            }
        };
        self.terminal.set_color_profile(
            color_scheme,
            lector_ghostty::TerminalDefaultColor::new(
                colors.default_foreground.red,
                colors.default_foreground.green,
                colors.default_foreground.blue,
            ),
            lector_ghostty::TerminalDefaultColor::new(
                colors.default_background.red,
                colors.default_background.green,
                colors.default_background.blue,
            ),
        );
    }

    pub fn try_resize(&mut self, rows: u16, cols: u16) -> Result<(), lector_ghostty::Error> {
        self.terminal.resize(rows, cols)?;
        self.refresh_snapshot()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), lector_ghostty::Error> {
        self.try_resize(rows, cols)
    }

    pub fn try_resize_with_geometry(
        &mut self,
        geometry: TerminalGeometry,
    ) -> Result<(), lector_ghostty::Error> {
        self.terminal.resize_with_geometry(
            geometry.rows,
            geometry.cols,
            geometry.cell_width_px,
            geometry.cell_height_px,
        )?;
        self.refresh_snapshot()
    }

    pub fn resize_with_geometry(
        &mut self,
        geometry: TerminalGeometry,
    ) -> Result<(), lector_ghostty::Error> {
        self.try_resize_with_geometry(geometry)
    }

    pub fn diagnostic_snapshot(
        &self,
    ) -> Result<lector_ghostty::DiagnosticSnapshot, lector_ghostty::Error> {
        self.terminal.diagnostic_snapshot()
    }

    pub fn restore_diagnostic_snapshot(
        snapshot: lector_ghostty::DiagnosticSnapshot,
    ) -> Result<Self, lector_ghostty::Error> {
        let terminal = lector_ghostty::Terminal::restore_diagnostic_snapshot(snapshot)?;
        let snapshot = normalize_ghostty_snapshot(terminal.snapshot());
        Ok(Self {
            terminal,
            snapshot,
            viewport: Viewport::Live,
            synchronized_output_open_snapshot: None,
            #[cfg(test)]
            snapshot_refresh_count: 0,
            #[cfg(test)]
            history_snapshot_refresh_count: 0,
            #[cfg(test)]
            history_snapshot_extract_count: std::cell::Cell::new(0),
            #[cfg(test)]
            history_range_row_reads: 0,
        })
    }

    pub fn try_reset(&mut self) -> Result<(), lector_ghostty::Error> {
        self.terminal.reset()?;
        self.viewport = Viewport::Live;
        self.refresh_snapshot()
    }

    pub fn reset(&mut self) -> Result<(), lector_ghostty::Error> {
        self.try_reset()
    }

    pub fn ghostty_snapshot(&self) -> &GhosttySnapshot {
        self.terminal.snapshot()
    }

    pub fn normalized_snapshot(&self) -> TerminalSnapshot {
        normalize_ghostty_snapshot(self.terminal.snapshot())
    }

    pub fn normalized_snapshot_with_history(
        &self,
    ) -> Result<TerminalSnapshot, lector_ghostty::Error> {
        #[cfg(test)]
        self.history_snapshot_extract_count
            .set(self.history_snapshot_extract_count.get().saturating_add(1));
        self.terminal
            .snapshot_with_history()
            .map(|snapshot| normalize_ghostty_snapshot(&snapshot))
    }

    pub fn normalized_history_rows_from(
        &self,
        logical_start: usize,
    ) -> Result<Vec<Row>, lector_ghostty::Error> {
        self.terminal.history_rows_from(logical_start)
    }

    pub fn ghostty_snapshot_with_history(&self) -> Result<GhosttySnapshot, lector_ghostty::Error> {
        #[cfg(test)]
        self.history_snapshot_extract_count
            .set(self.history_snapshot_extract_count.get().saturating_add(1));
        self.terminal.snapshot_with_history()
    }

    pub fn kitty_image_placements(
        &self,
    ) -> Result<Vec<lector_ghostty::KittyImagePlacementSnapshot>, lector_ghostty::Error> {
        self.terminal.kitty_image_placements()
    }

    pub fn scrollback_extent(&self) -> usize {
        self.terminal.scrollback_extent()
    }

    pub fn track_review_mark(
        &self,
        position: HistoryPosition,
    ) -> Result<GhosttyReviewMark, lector_ghostty::Error> {
        let snapshot = self.terminal.snapshot();
        let logical_rows = snapshot
            .scrollback_extent
            .saturating_add(snapshot.rows.len());
        if position.row >= logical_rows {
            return Err(lector_ghostty::Error::InvalidValue);
        }
        let physical_row = self
            .terminal
            .physical_history_origin()?
            .saturating_add(position.row);
        Ok(GhosttyReviewMark {
            reference: self
                .terminal
                .track_screen_position(physical_row, position.col)?,
            alternate_screen: snapshot.alternate_screen,
        })
    }

    pub fn review_mark_position(
        &self,
        mark: &GhosttyReviewMark,
    ) -> Result<Option<HistoryPosition>, lector_ghostty::Error> {
        if mark.alternate_screen != self.terminal.snapshot().alternate_screen {
            return Ok(None);
        }
        let Some((physical_row, col)) = mark.reference.screen_position()? else {
            return Ok(None);
        };
        let origin = self.terminal.physical_history_origin()?;
        if physical_row < origin {
            return Ok(None);
        }
        let row = physical_row - origin;
        let logical_rows = self
            .terminal
            .scrollback_extent()
            .saturating_add(self.terminal.snapshot().rows.len());
        Ok((row < logical_rows).then_some(HistoryPosition { row, col }))
    }

    /// Replies are drained into `UpdateSummary` and routed by the owning
    /// application's capability broker. This accessor is always empty.
    pub fn pty_replies(&self) -> &[u8] {
        &[]
    }

    fn refresh_snapshot(&mut self) -> Result<(), lector_ghostty::Error> {
        #[cfg(test)]
        {
            self.snapshot_refresh_count = self.snapshot_refresh_count.saturating_add(1);
        }
        let live = normalize_ghostty_snapshot(self.terminal.snapshot());
        let Viewport::Scrollback(requested_offset) = self.viewport else {
            self.snapshot = live;
            return Ok(());
        };
        debug_assert_ne!(requested_offset, 0, "zero scrollback is the live viewport");
        let history_rows = live.scrollback_extent;
        let offset = requested_offset.min(history_rows);
        if offset == 0 {
            self.viewport = Viewport::Live;
            self.snapshot = live;
            return Ok(());
        }
        #[cfg(test)]
        {
            self.history_snapshot_refresh_count =
                self.history_snapshot_refresh_count.saturating_add(1);
        }
        let visible_rows = live.rows.len();
        let start = history_rows - offset;
        let history_count = visible_rows.min(offset);
        #[cfg(test)]
        {
            self.history_range_row_reads =
                self.history_range_row_reads.saturating_add(history_count);
        }
        let mut rows = self.terminal.history_rows_range(start, history_count)?;
        if rows.len() < visible_rows {
            let live_take = visible_rows - rows.len();
            rows.extend(live.rows.iter().take(live_take).cloned());
        }
        while rows.len() < visible_rows {
            rows.push(Row {
                cells: Arc::new(vec![Cell::default(); usize::from(live.geometry.cols)]),
                wrapped: false,
            });
        }
        self.snapshot = live;
        self.snapshot.rows = Arc::new(rows);
        self.snapshot.viewport = Viewport::Scrollback(offset);
        self.viewport = self.snapshot.viewport;
        Ok(())
    }

    fn refresh_snapshot_after_update(
        &mut self,
        _damage: &GhosttyDamage,
    ) -> Result<(), lector_ghostty::Error> {
        if self.viewport != Viewport::Live {
            return self.refresh_snapshot();
        }
        #[cfg(test)]
        {
            self.snapshot_refresh_count = self.snapshot_refresh_count.saturating_add(1);
        }

        let source = self.terminal.snapshot();
        self.snapshot.rows = Arc::clone(&source.rows);
        self.snapshot.scrollback.clear();
        refresh_normalized_ghostty_metadata(&mut self.snapshot, source);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn reset_snapshot_refresh_counts(&mut self) {
        self.snapshot_refresh_count = 0;
        self.history_snapshot_refresh_count = 0;
        self.history_snapshot_extract_count.set(0);
        self.history_range_row_reads = 0;
    }

    #[cfg(test)]
    pub(crate) const fn snapshot_refresh_counts(&self) -> (usize, usize) {
        (
            self.snapshot_refresh_count,
            self.history_snapshot_refresh_count,
        )
    }

    #[cfg(test)]
    pub(crate) fn history_snapshot_extract_count(&self) -> usize {
        self.history_snapshot_extract_count.get()
    }

    #[cfg(test)]
    pub(crate) const fn history_range_row_reads(&self) -> usize {
        self.history_range_row_reads
    }
}

impl GhosttyEngine {
    /// Applies output and returns Lector's update summary, failing immediately
    /// if the authoritative terminal cannot advance. Use [`Self::try_advance`]
    /// when the caller can recover from the underlying adapter error.
    pub fn advance_update(&mut self, bytes: &[u8]) -> UpdateSummary {
        self.try_advance(bytes)
            .unwrap_or_else(|error| panic!("Ghostty terminal advance failed: {error}"))
    }

    pub fn resize_update(&mut self, rows: u16, cols: u16) -> UpdateSummary {
        self.resize_with_geometry_update(TerminalGeometry::from_cells(rows, cols))
    }

    pub fn resize_with_geometry_update(&mut self, geometry: TerminalGeometry) -> UpdateSummary {
        let before = self.snapshot.clone();
        self.try_resize_with_geometry(geometry)
            .unwrap_or_else(|error| panic!("Ghostty terminal resize failed: {error}"));
        UpdateSummary {
            damage: TerminalDamage::Full,
            linear_output_effect: LinearOutputEffect::Clear,
            changed_rows: full_row_range(self.snapshot.geometry.rows),
            cursor_before: before.cursor,
            cursor_after: self.snapshot.cursor,
            screen_before: before.screen,
            screen_after: self.snapshot.screen,
            synchronized_output: self.snapshot.modes.synchronized_output,
            synchronized_output_opened: false,
            synchronized_output_closed: false,
            batch_count: 1,
            ..UpdateSummary::default()
        }
    }

    pub fn reset_update(&mut self) -> UpdateSummary {
        let before = self.snapshot.clone();
        self.try_reset()
            .unwrap_or_else(|error| panic!("Ghostty terminal reset failed: {error}"));
        UpdateSummary {
            damage: TerminalDamage::Full,
            linear_output_effect: LinearOutputEffect::Clear,
            changed_rows: full_row_range(self.snapshot.geometry.rows),
            cursor_before: before.cursor,
            cursor_after: self.snapshot.cursor,
            screen_before: before.screen,
            screen_after: self.snapshot.screen,
            synchronized_output: self.snapshot.modes.synchronized_output,
            synchronized_output_opened: false,
            synchronized_output_closed: false,
            batch_count: 1,
            ..UpdateSummary::default()
        }
    }

    pub fn select_viewport(&mut self, viewport: Viewport) {
        let viewport = match viewport {
            Viewport::Scrollback(0) => Viewport::Live,
            viewport => viewport,
        };
        if self.viewport == viewport {
            return;
        }
        self.viewport = viewport;
        self.refresh_snapshot()
            .unwrap_or_else(|error| panic!("Ghostty viewport selection failed: {error}"));
    }

    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    pub fn snapshot(&self) -> &TerminalSnapshot {
        &self.snapshot
    }

    pub fn snapshot_with_history(&mut self) -> TerminalSnapshot {
        self.normalized_snapshot_with_history()
            .unwrap_or_else(|error| panic!("Ghostty history snapshot failed: {error}"))
    }
}

fn normalize_ghostty_snapshot(snapshot: &GhosttySnapshot) -> TerminalSnapshot {
    let mut normalized = TerminalSnapshot {
        rows: Arc::clone(&snapshot.rows),
        scrollback: snapshot.scrollback.iter().cloned().collect(),
        ..TerminalSnapshot::default()
    };
    refresh_normalized_ghostty_metadata(&mut normalized, snapshot);
    normalized
}

fn refresh_normalized_ghostty_metadata(
    normalized: &mut TerminalSnapshot,
    snapshot: &GhosttySnapshot,
) {
    let (rows, cols) = snapshot.size();
    normalized.cursor = snapshot.cursor;
    normalized.geometry =
        TerminalGeometry::from_grid_pixels(rows, cols, snapshot.width_px, snapshot.height_px);
    normalized.screen = ghostty_screen_identity(snapshot.alternate_screen);
    normalized.modes = snapshot.modes;
    normalized.progress = snapshot.progress;
    normalized.title.clone_from(&snapshot.title);
    normalized
        .working_directory
        .clone_from(&snapshot.working_directory);
    normalized.semantic_marks.clear();
    normalized
        .semantic_marks
        .extend(snapshot.semantic_marks.iter().map(|mark| SemanticMark {
            kind: mark.kind,
            position: HistoryPosition {
                row: mark.row,
                col: mark.col,
            },
            alternate_screen: mark.alternate_screen,
        }));
    normalized.history_origin = snapshot.history_origin;
    normalized.scrollback_extent = snapshot.scrollback_extent;
    normalized.viewport = Viewport::Live;
}

fn normalize_ghostty_printed_runs(
    runs: Vec<lector_ghostty::PrintedRunSnapshot>,
) -> Vec<PrintedRun> {
    let mut normalized: Vec<_> = runs
        .into_iter()
        .map(|run| PrintedRun {
            links: run.hyperlink.map_or_else(Vec::new, |id| {
                vec![PrintedLink {
                    start: 0,
                    end: run.text.len(),
                    id,
                }]
            }),
            text: run.text,
            boundary: match run.boundary {
                GhosttyPrintBoundary::Continue => PrintBoundary::Continue,
                GhosttyPrintBoundary::LineFeed => PrintBoundary::LineFeed,
                GhosttyPrintBoundary::CarriageReturn => PrintBoundary::CarriageReturn,
            },
        })
        .collect();
    normalized.dedup_by(|run, previous| coalesce_printed_run(previous, run));
    normalized
}

fn normalize_ghostty_linear_output_effect(
    effect: lector_ghostty::LinearOutputEffectSnapshot,
) -> LinearOutputEffect {
    let normalize_report =
        |report: lector_ghostty::LinearOutputReportSnapshot| LinearOutputReport {
            printed_runs: normalize_ghostty_printed_runs(report.printed_runs),
            starts_at_record_boundary: report.starts_at_record_boundary,
            cursor_operations: report.cursor_operations,
            scroll_operations: report.scroll_operations,
        };
    match effect {
        lector_ghostty::LinearOutputEffectSnapshot::Preserve => LinearOutputEffect::Preserve,
        lector_ghostty::LinearOutputEffectSnapshot::Append(report) => {
            LinearOutputEffect::Append(normalize_report(report))
        }
        lector_ghostty::LinearOutputEffectSnapshot::Replace(report) => {
            LinearOutputEffect::Replace(normalize_report(report))
        }
        lector_ghostty::LinearOutputEffectSnapshot::Clear => LinearOutputEffect::Clear,
    }
}

fn normalize_ghostty_update(update: GhosttyUpdate) -> UpdateSummary {
    let damage = match update.damage {
        GhosttyDamage::None => TerminalDamage::None,
        GhosttyDamage::Rows(rows) => TerminalDamage::Rows(rows),
        GhosttyDamage::Full => TerminalDamage::Full,
    };
    let changed_rows = update.changed_rows;
    let effects = update
        .effects
        .into_iter()
        .filter(|event| !matches!(event, TerminalEvent::PtyReply(_)))
        .collect::<Vec<_>>();
    let line_feed_boundaries = update
        .printed_runs
        .iter()
        .filter(|run| run.boundary == GhosttyPrintBoundary::LineFeed)
        .count();
    let linear_output_effect = normalize_ghostty_linear_output_effect(update.linear_output_effect);
    let operations = update.operations;
    let cell_writes = operations
        .iter()
        .filter_map(|operation| match operation {
            TerminalOperation::WriteRun { row, col, text } => {
                let columns = u16::try_from(text.len()).ok()?;
                (columns > 0).then_some(TerminalCellWrite {
                    row: *row,
                    col: *col,
                    columns,
                    revision: 0,
                })
            }
            _ => None,
        })
        .collect();
    UpdateSummary {
        effects: TerminalEffects {
            bells: effects
                .iter()
                .filter(|event| matches!(event, TerminalEvent::Bell))
                .count(),
            title_changed: effects
                .iter()
                .any(|event| matches!(event, TerminalEvent::TitleChanged(_))),
            events: effects,
        },
        pty_replies: update.pty_replies,
        program_status_updates: update.program_status_updates,
        damage,
        printed_runs: normalize_ghostty_printed_runs(update.printed_runs),
        output_report_structural: update.output_report_structural,
        parser_continuation: update.parser_continuation,
        operations,
        cell_writes,
        cursor_operations: update.cursor_operations,
        cursor_operations_after_last_line_feed: update.cursor_operations_after_last_line_feed,
        line_feed_boundaries,
        scroll_operations: update.scroll_operations,
        history_changed: update.history_changed,
        changed_rows,
        cursor_before: update.cursor_before,
        cursor_after: update.cursor_after,
        screen_before: ghostty_screen_identity(update.alternate_screen_before),
        screen_after: ghostty_screen_identity(update.alternate_screen_after),
        synchronized_output: update.synchronized_output,
        synchronized_output_opened: false,
        synchronized_output_closed: update.synchronized_output_closed,
        semantic_input_boundary: update.semantic_input_boundary,
        terminal_reset: update.terminal_reset,
        cursor_visibility_restored: update.cursor_visibility_restored,
        batch_count: 1,
        linear_output_effect,
    }
}

fn ghostty_screen_identity(alternate: bool) -> ScreenIdentity {
    if alternate {
        ScreenIdentity::Alternate
    } else {
        ScreenIdentity::Primary
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn link_spans_follow_visible_bytes_across_wide_cells_and_soft_wraps() {
        let mut engine = GhosttyEngine::new(3, 6).unwrap();
        engine
            .advance(b"a\x1b]8;;https://example.invalid\x1b\\  ")
            .unwrap();
        engine.advance("界e\u{301}f".as_bytes()).unwrap();
        engine.advance(b"\x1b]8;;\x1b\\ !").unwrap();
        let snapshot = engine.snapshot();
        let (text, spans) = snapshot.contents_with_links(0, 0, 1, 6);
        assert_eq!(text, "a  界e\u{301}f !");
        assert_eq!(spans, std::slice::from_ref(&(1..10)));
        let (text, spans) = snapshot.contents_with_links(0, 3, 1, 1);
        assert_eq!(text, "界e\u{301}f");
        assert_eq!(spans, std::slice::from_ref(&(0..7)));
    }

    #[test]
    fn printed_link_spans_survive_chunks_and_discard_overwritten_text() {
        let mut engine = GhosttyEngine::new(3, 20).unwrap();
        let mut report = engine
            .advance(b"\x1b]8;;https://example.invalid\x1b\\old")
            .unwrap();
        report.merge(engine.advance(b" text\rnew").unwrap());
        report.merge(engine.advance("界".as_bytes()).unwrap());
        report.merge(engine.advance(b"\x1b]8;;\x1b\\!").unwrap());
        let mut text = String::new();
        let mut links = Vec::new();
        report.printed_text_with_links_into(&mut text, &mut links);
        assert_eq!(text, "new界!");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].start..links[0].end, 0..6);
    }

    #[test]
    fn cell_write_spill_preserves_revision_and_deletion_boundaries() {
        let mut engine = GhosttyEngine::new(2, 12).expect("create engine");
        let mut update = engine.advance(b"a").expect("first write");
        update.cell_writes[0].revision = 7;
        let boundary = update.cell_write_boundary();
        let mut next = engine
            .advance(b"\x1b[1;3Hb\x1b[1;5Hc")
            .expect("separate writes");
        for write in &mut next.cell_writes {
            write.revision = 8;
        }
        update.merge(next);
        assert_eq!(update.cell_writes.len(), 3);
        for after_revision in [None, Some(7)] {
            assert!(!update.wrote_cell_at_since(boundary, after_revision, 0, 0));
            assert!(update.wrote_cell_at_since(boundary, after_revision, 0, 2));
            assert!(update.wrote_cell_at_since(boundary, after_revision, 0, 4));
            assert!(!update.wrote_cell_at_since(boundary, after_revision, 0, 3));
        }
    }

    use super::{GhosttyEngine, Viewport};

    #[test]
    fn structural_prefix_does_not_taint_a_later_complete_linear_suffix() {
        let mut engine = GhosttyEngine::new(4, 40).expect("create Ghostty engine");
        let mut combined = engine
            .advance(b"\x1b[2J\x1b[H")
            .expect("apply structural prefix");
        combined.merge(
            engine
                .advance(b"\x1b]133;C\x07")
                .expect("apply semantic metadata"),
        );
        combined.merge(
            engine
                .advance(b"first\r\nsecond\r\n")
                .expect("apply completed output suffix"),
        );

        assert!(combined.output_report_structural);
        assert!(combined.has_linear_output_report());
        assert!(combined.completes_linear_output_record());
        let mut text = String::new();
        combined
            .linear_output_text_into(&mut text)
            .expect("retain safe suffix");
        assert_eq!(text, "first\nsecond\n");
    }

    #[test]
    fn viewport_selection_canonicalizes_zero_and_skips_unchanged_snapshots() {
        let mut engine =
            GhosttyEngine::new_with_scrollback(2, 8, 32).expect("create Ghostty engine");
        engine
            .advance(b"one\r\ntwo\r\nthree")
            .expect("seed retained history");
        assert_eq!(engine.scrollback_extent(), 1);

        let live = engine.snapshot().clone();
        engine.reset_snapshot_refresh_counts();
        engine.select_viewport(Viewport::Scrollback(0));

        assert_eq!(engine.viewport(), Viewport::Live);
        assert_eq!(engine.snapshot(), &live);
        assert_eq!(
            engine.snapshot_refresh_counts(),
            (0, 0),
            "zero scrollback must not refresh the live grid or copy history"
        );

        engine.select_viewport(Viewport::Scrollback(1));
        assert_eq!(engine.viewport(), Viewport::Scrollback(1));
        assert_eq!(engine.snapshot_refresh_counts(), (1, 1));

        engine.select_viewport(Viewport::Scrollback(1));
        assert_eq!(
            engine.snapshot_refresh_counts(),
            (1, 1),
            "reselecting the current historical viewport must be a no-op"
        );

        engine.select_viewport(Viewport::Live);
        assert_eq!(engine.snapshot_refresh_counts(), (2, 1));
        engine.select_viewport(Viewport::Live);
        assert_eq!(
            engine.snapshot_refresh_counts(),
            (2, 1),
            "reselecting the live viewport must be a no-op"
        );
    }

    #[test]
    fn terminal_document_keeps_scrolled_rows_in_place_and_appends_the_new_tail() {
        let mut engine =
            GhosttyEngine::new_with_scrollback(2, 8, 32).expect("create Ghostty engine");
        engine.advance(b"one\r\ntwo").expect("seed visible rows");
        let before = engine.snapshot_with_history();
        let mut before_document = String::new();
        before.document_contents_into(&mut before_document);

        engine.advance(b"\r\nthree").expect("scroll one row");
        let after = engine.snapshot_with_history();
        let mut after_document = String::new();
        after.document_contents_into(&mut after_document);

        assert_eq!(before_document, "one\ntwo\n");
        assert_eq!(after_document, "one\ntwo\nthree\n");
        assert!(after_document.starts_with(&before_document));
    }

    #[test]
    fn scrolled_back_pty_updates_read_only_visible_history_and_preserve_viewport_state() {
        const CAPACITY: usize = 64;
        let mut engine =
            GhosttyEngine::new_with_scrollback(4, 12, CAPACITY).expect("create Ghostty engine");
        let mut seed = Vec::new();
        for index in 0..80 {
            seed.extend_from_slice(format!("r{index:03}\r\n").as_bytes());
        }
        engine.advance(&seed).expect("seed capped scrollback");
        assert_eq!(engine.scrollback_extent(), CAPACITY);

        for (requested_offset, chunk) in [
            (2usize, b"live-only".as_slice()),
            (10usize, b"\r\nscroll-1\r\nscroll-2".as_slice()),
            (CAPACITY + 5, b"\r\nscroll-3".as_slice()),
        ] {
            engine.select_viewport(Viewport::Scrollback(requested_offset));
            engine.reset_snapshot_refresh_counts();
            engine.advance(chunk).expect("advance while scrolled back");
            assert_eq!(
                engine.history_snapshot_extract_count(),
                0,
                "scrolled-back PTY update must not extract full history"
            );
            assert!(
                engine.history_range_row_reads() <= 4,
                "scrolled-back PTY update read {} history rows for a 4-row viewport",
                engine.history_range_row_reads()
            );

            let actual = engine.snapshot().clone();
            let full = engine
                .normalized_snapshot_with_history()
                .expect("reference full snapshot");
            let expected_offset = requested_offset.min(full.scrollback.len());
            let start = full.scrollback.len() - expected_offset;
            let expected_rows: Vec<_> = full
                .scrollback
                .iter()
                .chain(full.rows.iter())
                .skip(start)
                .take(4)
                .cloned()
                .collect();
            assert_eq!(actual.rows.as_slice(), expected_rows.as_slice());
            assert_eq!(actual.viewport, Viewport::Scrollback(expected_offset));
            assert_eq!(actual.history_origin, full.history_origin);
            assert_eq!(actual.scrollback_extent, full.scrollback_extent);
            assert_eq!(actual.cursor, full.cursor);
            assert_eq!(actual.geometry, full.geometry);
        }
    }
}
