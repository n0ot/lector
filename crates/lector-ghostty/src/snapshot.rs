#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::{borrow::Cow, ops::RangeInclusive, sync::Arc};

/// A color from Ghostty normalized without resolving palette entries.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorSnapshot {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnderlineSnapshot {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// The complete presentation-relevant style attributes of a Ghostty cell.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct StyleSnapshot {
    pub foreground: ColorSnapshot,
    pub background: ColorSnapshot,
    pub underline_color: ColorSnapshot,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub underline: UnderlineSnapshot,
}

/// An exact OSC 133 boundary observed in the same stream Ghostty consumes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SemanticKindSnapshot {
    PromptStart,
    InputStart,
    CommandStart,
    CommandFinished { exit_code: Option<i32> },
}

/// A retained OSC 133 boundary anchored to Ghostty's grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SemanticMarkSnapshot {
    pub kind: SemanticKindSnapshot,
    pub row: usize,
    pub col: u16,
    pub alternate_screen: bool,
}

/// A normalized cell from Ghostty's current visible viewport.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct CellSnapshot {
    pub grapheme: Cow<'static, str>,
    pub width: u8,
    pub continuation: bool,
    pub style: StyleSnapshot,
    pub hyperlink: Option<String>,
}

impl Default for CellSnapshot {
    fn default() -> Self {
        Self {
            grapheme: Cow::Borrowed(""),
            width: 1,
            continuation: false,
            style: StyleSnapshot::default(),
            hyperlink: None,
        }
    }
}

impl CellSnapshot {
    pub fn contents(&self) -> &str {
        &self.grapheme
    }

    pub fn has_contents(&self) -> bool {
        !self.grapheme.is_empty()
    }

    pub fn is_wide(&self) -> bool {
        self.width == 2 && !self.continuation
    }

    pub fn is_wide_continuation(&self) -> bool {
        self.continuation
    }

    pub fn fgcolor(&self) -> ColorSnapshot {
        self.style.foreground
    }

    pub fn bgcolor(&self) -> ColorSnapshot {
        self.style.background
    }

    pub fn bold(&self) -> bool {
        self.style.bold
    }

    pub fn dim(&self) -> bool {
        self.style.dim
    }

    pub fn italic(&self) -> bool {
        self.style.italic
    }

    pub fn underline(&self) -> bool {
        self.style.underline != UnderlineSnapshot::None
    }

    pub fn inverse(&self) -> bool {
        self.style.inverse
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KittyImageFormatSnapshot {
    Rgb,
    Rgba,
    GrayAlpha,
    Gray,
}

/// A copied, mutation-safe view of one Kitty image placement on the active
/// Ghostty screen. Pixel bytes are decoded and uncompressed by Ghostty before
/// they cross this safe boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KittyImagePlacementSnapshot {
    pub image_id: u32,
    pub placement_id: u32,
    pub image_number: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub rendered_pixel_width: u32,
    pub rendered_pixel_height: u32,
    pub format: KittyImageFormatSnapshot,
    pub data: Arc<[u8]>,
    pub data_digest: u64,
    pub x_offset: u32,
    pub y_offset: u32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub z_index: i32,
    pub virtual_placement: bool,
    pub visible: bool,
}

/// A normalized visible row from Ghostty.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RowSnapshot {
    pub cells: Arc<Vec<CellSnapshot>>,
    pub wrapped: bool,
}

impl RowSnapshot {
    pub fn contents(&self) -> String {
        self.text()
    }

    pub fn text(&self) -> String {
        let mut output = String::new();
        self.append_contents_to(&mut output);
        output
    }

    /// Appends this row's visible text without allocating an intermediate
    /// string. Trailing blank cells remain omitted, matching [`Self::text`].
    pub fn append_contents_to(&self, output: &mut String) {
        self.append_contents_range_to(output, 0, self.cells.len());
    }

    /// Appends the visible text in a range of physical cells without
    /// allocating an intermediate string. Trailing blank cells remain omitted.
    pub fn append_contents_range_to(&self, output: &mut String, start: usize, width: usize) {
        self.append_contents_range_with_cells(output, start, width, |_, _, _| {});
    }

    /// Reports each emitted grapheme's byte offset and physical cell.
    pub fn append_contents_range_with_cells<'a>(
        &'a self,
        output: &mut String,
        start: usize,
        width: usize,
        mut visit: impl FnMut(usize, usize, &'a CellSnapshot),
    ) {
        let end = start.saturating_add(width).min(self.cells.len());
        let start = start.min(end);
        let mut pending_spaces = 0;
        for (offset, cell) in self.cells[start..end].iter().enumerate() {
            if cell.continuation {
                continue;
            }
            if cell.grapheme.is_empty() {
                pending_spaces += 1;
            } else {
                output.extend(std::iter::repeat_n(' ', pending_spaces));
                pending_spaces = 0;
                visit(output.len(), start + offset, cell);
                output.push_str(&cell.grapheme);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShapeSnapshot {
    Bar,
    #[default]
    Block,
    Underline,
    BlockHollow,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct CursorSnapshot {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
    pub shape: CursorShapeSnapshot,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseProtocol {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseEncoding {
    #[default]
    Default,
    Utf8,
    Sgr,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ModesSnapshot {
    pub application_keypad: bool,
    pub application_cursor: bool,
    pub bracketed_paste: bool,
    pub synchronized_output: bool,
    pub focus_reporting: bool,
    pub kitty_keyboard_flags: u8,
    pub mouse_protocol: MouseProtocol,
    pub mouse_encoding: MouseEncoding,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardLocationSnapshot {
    Standard,
    Selection,
    Primary,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardContentSnapshot {
    pub mime: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgressStateSnapshot {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ProgressSnapshot {
    #[default]
    None,
    Working(Option<u8>),
    Error(Option<u8>),
    Paused(Option<u8>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuerySnapshot {
    Enquiry,
    XtVersion,
    Size,
    ColorScheme,
    DeviceAttributes,
    Clipboard,
    ProgramStatus,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TerminalColorScheme {
    Light,
    #[default]
    Dark,
}

/// One exact default colour exposed through an OSC 10 or OSC 11 query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalDefaultColor {
    pub red: u16,
    pub green: u16,
    pub blue: u16,
}

impl TerminalDefaultColor {
    pub const fn new(red: u16, green: u16, blue: u16) -> Self {
        Self { red, green, blue }
    }
}

/// Virtual terminal values supplied to Ghostty's query callbacks.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalProfile {
    pub rows: u16,
    pub columns: u16,
    pub cell_width: u32,
    pub cell_height: u32,
    pub color_scheme: TerminalColorScheme,
    pub default_foreground: Option<TerminalDefaultColor>,
    pub default_background: Option<TerminalDefaultColor>,
    pub enquiry: Vec<u8>,
    pub version: String,
    pub da_conformance: u16,
    pub da_features: Vec<u16>,
    pub da_device_type: u16,
    pub da_firmware_version: u16,
    pub da_unit_id: u32,
    pub clipboard_read: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EffectSnapshot {
    Bell,
    TitleChanged(String),
    WorkingDirectoryChanged(String),
    ClipboardWrite {
        location: ClipboardLocationSnapshot,
        contents: Vec<ClipboardContentSnapshot>,
    },
    DesktopNotification {
        title: String,
        body: String,
    },
    ProgressReport {
        state: ProgressStateSnapshot,
        progress: Option<u8>,
    },
    Query(QuerySnapshot),
    PtyReply(Vec<u8>),
    /// A reset or actual primary/alternate screen transition, ordered with
    /// the terminal effects on either side of the context change.
    TerminalContextChanged,
    UnknownSequence {
        content: Vec<u8>,
        truncated: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrintBoundarySnapshot {
    #[default]
    Continue,
    LineFeed,
    CarriageReturn,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrintedRunSnapshot {
    pub text: String,
    pub boundary: PrintBoundarySnapshot,
    pub hyperlink: Option<u64>,
}

/// A non-authoritative operation hint observed in the same VT stream Ghostty
/// consumed. Renderers must validate these hints against Ghostty's resulting
/// cells before using them as an optimization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OperationSnapshot {
    ScrollUp { top: u16, bottom: u16, count: u16 },
    ScrollDown { top: u16, bottom: u16, count: u16 },
    InsertLines { row: u16, bottom: u16, count: u16 },
    DeleteLines { row: u16, bottom: u16, count: u16 },
    InsertChars { row: u16, col: u16, count: u16 },
    DeleteChars { row: u16, col: u16, count: u16 },
    EraseChars { row: u16, col: u16, count: u16 },
    WriteRun { row: u16, col: u16, text: String },
}

/// Dirty state consumed from Ghostty's stateful render API for one write.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum RenderDamageSnapshot {
    #[default]
    None,
    Rows(Vec<RangeInclusive<u16>>),
    Full,
}

impl RenderDamageSnapshot {
    pub(crate) fn merge(&mut self, next: Self) {
        *self = match (std::mem::take(self), next) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::None, damage) | (damage, Self::None) => damage,
            (Self::Rows(mut left), Self::Rows(mut right)) => {
                left.append(&mut right);
                normalize_row_ranges(&mut left);
                Self::Rows(left)
            }
        };
    }

    pub(crate) fn changed_rows(&self, row_count: usize) -> Vec<RangeInclusive<u16>> {
        match self {
            Self::None => Vec::new(),
            Self::Rows(rows) => rows.clone(),
            Self::Full => (row_count > 0)
                .then(|| 0..=row_index(row_count - 1))
                .into_iter()
                .collect(),
        }
    }
}

/// Program status controls observed in terminal-stream order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProgramStatusUpdate {
    Report(Vec<u8>),
    PromptStart,
    ShellReady,
    Reset,
}

/// Operation and damage facts produced by the same write that mutated Ghostty.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdateSnapshot {
    pub effects: Vec<EffectSnapshot>,
    pub pty_replies: Vec<u8>,
    pub program_status_updates: Vec<ProgramStatusUpdate>,
    pub printed_runs: Vec<PrintedRunSnapshot>,
    /// Ordered effect of this update on an older safe linear-output suffix.
    /// Unlike `output_report_structural`, a structural operation can be
    /// followed by a new independently safe suffix in the same update.
    pub linear_output_effect: LinearOutputEffectSnapshot,
    /// The observed stream used cursor-addressed or otherwise structural
    /// terminal operations, so its printed runs are not a linear output
    /// record. This is accessibility provenance only; Ghostty's snapshot
    /// remains authoritative.
    pub output_report_structural: bool,
    /// Ghostty retained an incomplete parser continuation after this update.
    /// Even an observed LF is not an accessibility boundary until the
    /// authoritative terminal parser has returned to ground state.
    pub parser_continuation: bool,
    pub operations: Vec<OperationSnapshot>,
    pub cursor_operations: usize,
    /// Cursor operations observed after the most recent LF in this update.
    /// A TUI commonly prints rows linearly and then addresses its application
    /// cursor, whereas ordinary line output leaves the cursor after the LF.
    pub cursor_operations_after_last_line_feed: usize,
    pub scroll_operations: usize,
    /// Primary-screen retained history may have changed during this update.
    pub history_changed: bool,
    pub damage: RenderDamageSnapshot,
    pub changed_rows: Vec<RangeInclusive<u16>>,
    pub cursor_before: CursorSnapshot,
    pub cursor_after: CursorSnapshot,
    pub alternate_screen_before: bool,
    pub alternate_screen_after: bool,
    pub synchronized_output: bool,
    /// This update ended exactly at a real true-to-false synchronized-output
    /// boundary. Ordinary bytes after the close make this false.
    pub synchronized_output_closed: bool,
    /// This update ended at an OSC 133 `B` input-start boundary, followed only
    /// by controls proven not to alter the displayed output. Visible text,
    /// structural output, another semantic phase, or an incomplete parser
    /// continuation clears the boundary.
    pub semantic_input_boundary: bool,
    /// This update contained a full (RIS) or soft (DECSTR) terminal reset.
    pub terminal_reset: bool,
    /// This update ended exactly at a real hidden-to-visible cursor
    /// transition. This records application painting behavior; it is not a
    /// transaction or accessibility commit boundary.
    pub cursor_visibility_restored: bool,
    /// The visible terminal model immediately after an actual false-to-true
    /// synchronized-output transition. The marker itself only changes mode,
    /// so after clearing that mode bit this is the exact committed model from
    /// immediately before the transaction opened. Retained history is
    /// included only when the prefix before this opener changed it; callers
    /// can otherwise reuse their previous committed history allocation.
    pub synchronized_output_open_snapshot: Option<TerminalSnapshot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinearOutputReportSnapshot {
    pub printed_runs: Vec<PrintedRunSnapshot>,
    pub starts_at_record_boundary: bool,
    pub cursor_operations: usize,
    pub scroll_operations: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum LinearOutputEffectSnapshot {
    #[default]
    Preserve,
    Append(LinearOutputReportSnapshot),
    Replace(LinearOutputReportSnapshot),
    Clear,
}

/// Ghostty state normalized for Lector's engine-neutral consumers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalSnapshot {
    pub rows: Arc<Vec<RowSnapshot>>,
    pub scrollback: Vec<RowSnapshot>,
    pub cursor: CursorSnapshot,
    pub width_px: u32,
    pub height_px: u32,
    pub alternate_screen: bool,
    pub modes: ModesSnapshot,
    pub title: Option<String>,
    pub working_directory: Option<String>,
    pub progress: ProgressSnapshot,
    /// Monotonic lineage coordinate of the first row in Lector's bounded
    /// primary-screen history window. This advances when the oldest logical
    /// row is evicted even though `scrollback_extent` remains at its cap.
    /// It is deliberately distinct from Ghostty's page-relative grid offset,
    /// which can move backwards when Ghostty prunes a whole allocation page.
    pub history_origin: usize,
    pub scrollback_extent: usize,
    pub semantic_marks: Vec<SemanticMarkSnapshot>,
}

/// An unstable Ghostty snapshot plus the Lector observer continuation needed
/// for a diagnostic round-trip.
///
/// This is intentionally opaque and is not a persistence or compatibility
/// promise. Ghostty snapshot format version 1 is unstable, and Lector does not
/// use this path for live runtime correctness.
pub struct DiagnosticSnapshot {
    pub(crate) progress: ProgressSnapshot,
    pub(crate) bytes: Vec<u8>,
    pub(crate) observer_continuation: Vec<u8>,
    pub(crate) active_hyperlink: Option<String>,
    pub(crate) hyperlink_generation: u64,
    pub(crate) scrollback_capacity: usize,
    pub(crate) terminal_profile: TerminalProfile,
    pub(crate) primary_history_origin: usize,
    pub(crate) primary_history_high_water: usize,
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
}

pub(crate) fn append_dirty_row(ranges: &mut Vec<RangeInclusive<u16>>, row: u16) {
    if let Some(previous) = ranges.last_mut()
        && row <= previous.end().saturating_add(1)
    {
        let start = *previous.start();
        *previous = start..=row.max(*previous.end());
    } else {
        ranges.push(row..=row);
    }
}

fn normalize_row_ranges(ranges: &mut Vec<RangeInclusive<u16>>) {
    ranges.sort_unstable_by_key(|range| *range.start());
    let mut merged: Vec<RangeInclusive<u16>> = Vec::with_capacity(ranges.len());
    for range in ranges.drain(..) {
        if let Some(previous) = merged.last_mut()
            && range.start() <= &previous.end().saturating_add(1)
        {
            let start = *previous.start();
            let end = (*previous.end()).max(*range.end());
            *previous = start..=end;
        } else {
            merged.push(range);
        }
    }
    *ranges = merged;
}

fn row_index(row: usize) -> u16 {
    row.try_into().unwrap_or(u16::MAX)
}
