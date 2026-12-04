#![forbid(unsafe_code)]

use crate::handles::TrackedGridRef;
use crate::snapshot::{
    LinearOutputEffectSnapshot, LinearOutputReportSnapshot, MouseProtocol, OperationSnapshot,
    PrintBoundarySnapshot, PrintedRunSnapshot, ProgramStatusUpdate, SemanticKindSnapshot,
    TerminalSnapshot,
};

// VTE reports at most 16 parameters, including the OSC number. At the cap
// it can omit a tail, so use only strictly shorter parameter lists.
const MAX_COMPLETE_OSC_PARTS: usize = 15;
pub(crate) const UNBROKERED_MODE_URXVT_MOUSE: u8 = 1 << 0;
pub(crate) const UNBROKERED_MODE_SGR_PIXEL_MOUSE: u8 = 1 << 1;
pub(crate) const UNBROKERED_MODE_COLOR_SCHEME_UPDATES: u8 = 1 << 2;
pub(crate) const UNBROKERED_MODE_IN_BAND_RESIZE: u8 = 1 << 3;

pub(crate) enum PendingOsc {
    ProgramStatus(Vec<u8>),
    Semantic(SemanticKindSnapshot),
}

#[derive(Default)]
pub(crate) enum ShellPhase {
    #[default]
    Unknown,
    Editing(TrackedGridRef),
    Running,
    Finished,
    ReturningPrompt,
}

#[derive(Default)]
pub(crate) struct StreamObserver {
    events: Vec<SemanticKindSnapshot>,
    printed_runs: Vec<PrintedRunSnapshot>,
    current_print: String,
    output_report_structural: bool,
    linear_output_replaced: bool,
    linear_output_start: Option<LinearOutputStart>,
    raw_escape_pending: bool,
    raw_utf8_continuations: u8,
    raw_utf8_next_min: u8,
    raw_utf8_next_max: u8,
    pub(crate) operations: Vec<OperationSnapshot>,
    pub(crate) operation_rows: u16,
    pub(crate) operation_cols: u16,
    operation_row: u16,
    operation_col: u16,
    scroll_region: Option<(u16, u16)>,
    origin_mode: bool,
    left_right_margin_mode: bool,
    autowrap: bool,
    alternate_screen: bool,
    pub(crate) operation_reliable: bool,
    last_printed: Option<char>,
    cursor_operations: usize,
    cursor_operations_after_last_line_feed: usize,
    scroll_operations: usize,
    pub(crate) history_cleared: bool,
    history_changed: bool,
    pub(crate) active_hyperlink: Option<String>,
    pub(crate) hyperlink_generation: u64,
    clipboard_read_queries: Vec<Vec<u8>>,
    default_color_queries: Vec<u8>,
    pub(crate) program_status_query: bool,
    pub(crate) pending_osc_st: Option<PendingOsc>,
    pub(crate) shell_phase: ShellPhase,
    pub(crate) program_status_updates: Vec<ProgramStatusUpdate>,
    synchronized_output_boundary: Option<bool>,
    cursor_visibility_boundary: Option<bool>,
    semantic_input_boundary: bool,
    pub(crate) hard_reset_boundary: bool,
    pub(crate) soft_reset_boundary: bool,
    pub(crate) screen_mode_boundary: bool,
    terminal_reset: bool,
    unbrokered_private_mode_boundary: u8,
}

#[derive(Clone, Copy)]
struct LinearOutputStart {
    run_index: usize,
    starts_at_record_boundary: bool,
    cursor_operations: usize,
    scroll_operations: usize,
}

impl StreamObserver {
    pub(crate) fn begin_update(&mut self, snapshot: &TerminalSnapshot) {
        self.operations.clear();
        self.semantic_input_boundary = false;
        let structurally_unsafe = snapshot.alternate_screen
            || !snapshot.cursor.visible
            || snapshot.modes.synchronized_output
            || snapshot.modes.application_keypad
            || snapshot.modes.application_cursor
            || snapshot.modes.focus_reporting
            || snapshot.modes.mouse_protocol != MouseProtocol::None
            || self.scroll_region.is_some()
            || self.origin_mode
            || self.left_right_margin_mode;
        self.output_report_structural = structurally_unsafe;
        self.linear_output_replaced = structurally_unsafe;
        self.linear_output_start = (!structurally_unsafe).then_some(LinearOutputStart {
            run_index: 0,
            starts_at_record_boundary: snapshot.cursor.col == 0,
            cursor_operations: self.cursor_operations,
            scroll_operations: self.scroll_operations,
        });
        self.operation_rows = snapshot.rows.len().try_into().unwrap_or(u16::MAX);
        self.operation_cols = snapshot
            .rows
            .first()
            .map_or(0, |row| row.cells.len().try_into().unwrap_or(u16::MAX));
        self.operation_row = snapshot.cursor.row;
        self.operation_col = snapshot.cursor.col;
        self.alternate_screen = snapshot.alternate_screen;
        self.operation_reliable = self.operation_rows > 0 && self.operation_cols > 0;
        if self.scroll_region.is_some_and(|(top, bottom)| {
            top >= self.operation_rows || bottom >= self.operation_rows
        }) {
            self.scroll_region = None;
        }
    }

    fn scroll_bounds(&self) -> (u16, u16) {
        self.scroll_region
            .unwrap_or((0, self.operation_rows.saturating_sub(1)))
    }

    fn parameter(params: &vte::Params, index: usize, default: u16) -> u16 {
        params
            .iter()
            .nth(index)
            .and_then(|values| values.first())
            .copied()
            .filter(|value| *value != 0)
            .unwrap_or(default)
    }

    fn count(params: &vte::Params) -> u16 {
        Self::parameter(params, 0, 1)
    }

    fn record_cursor_operation(&mut self) {
        self.cursor_operations = self.cursor_operations.saturating_add(1);
        self.cursor_operations_after_last_line_feed = self
            .cursor_operations_after_last_line_feed
            .saturating_add(1);
    }

    fn private_modes_are_output_neutral(params: &vte::Params) -> bool {
        let mut count = 0usize;
        for values in params.iter() {
            for value in values {
                count = count.saturating_add(1);
                if *value != 2004 {
                    return false;
                }
            }
        }
        count == 1
    }

    /// Observe raw framing which `vte::Perform` does not report. In
    /// particular, vte 0.15 silently enters SOS/PM/APC string state, so the
    /// `ESC _` Kitty-graphics introducer has no callback which could taint the
    /// accessibility print report. Retain a single ESC across update
    /// boundaries so a fragmented introducer is classified identically. The
    /// 8-bit C1 APC byte is structural when it occurs at a UTF-8 code-point
    /// boundary. Track continuation bytes across updates so the same byte in a
    /// valid multibyte character does not unnecessarily disable linear output.
    /// Advances the raw-byte scanner, which runs ahead of the parser. Returns
    /// whether this byte starts an application program command; the caller
    /// must mark structural output before the parser receives the byte. This
    /// scanner state is read nowhere else, so it may run ahead of parsing.
    #[must_use]
    pub(crate) fn observe_raw_byte(&mut self, byte: u8) -> bool {
        if self.raw_utf8_continuations > 0 {
            if (self.raw_utf8_next_min..=self.raw_utf8_next_max).contains(&byte) {
                self.raw_utf8_continuations -= 1;
                self.raw_utf8_next_min = 0x80;
                self.raw_utf8_next_max = 0xbf;
                self.raw_escape_pending = false;
                return false;
            }
            self.raw_utf8_continuations = 0;
        }
        let starts_command = byte == 0x9f || (self.raw_escape_pending && byte == b'_');
        self.raw_escape_pending = byte == b'\x1b';
        (
            self.raw_utf8_continuations,
            self.raw_utf8_next_min,
            self.raw_utf8_next_max,
        ) = match byte {
            0xc2..=0xdf => (1, 0x80, 0xbf),
            0xe0 => (2, 0xa0, 0xbf),
            0xe1..=0xec | 0xee..=0xef => (2, 0x80, 0xbf),
            0xed => (2, 0x80, 0x9f),
            0xf0 => (3, 0x90, 0xbf),
            0xf1..=0xf3 => (3, 0x80, 0xbf),
            0xf4 => (3, 0x80, 0x8f),
            _ => (0, 0, 0),
        };
        starts_command
    }

    fn mark_visible_output(&mut self) {
        self.semantic_input_boundary = false;
        self.linear_output_start.get_or_insert(LinearOutputStart {
            run_index: self.printed_runs.len(),
            starts_at_record_boundary: self.operation_col == 0,
            cursor_operations: self.cursor_operations,
            scroll_operations: self.scroll_operations,
        });
    }

    pub(crate) fn mark_structural_output(&mut self) {
        self.flush_print();
        self.output_report_structural = true;
        self.linear_output_replaced = true;
        self.linear_output_start = None;
        self.semantic_input_boundary = false;
    }

    pub(crate) fn record_write(&mut self, character: char) {
        if self.operation_col >= self.operation_cols {
            self.operation_reliable = false;
            return;
        }
        if self.operation_col == self.operation_cols.saturating_sub(1) {
            if !self.alternate_screen && self.operation_row == self.operation_rows.saturating_sub(1)
            {
                // The C render API does not expose wrap-pending. Treat a
                // primary-screen right-margin write on the bottom row as a
                // possible history mutation; a false positive only refreshes
                // the bounded history cache once.
                self.history_changed = true;
            }
            // Ghostty owns wrap-pending truth. The C render API does not expose
            // that transient state, so right-margin writes remain a diff case.
            self.operation_reliable = false;
            return;
        }
        if !character.is_ascii() {
            self.operation_reliable = false;
            return;
        }
        match self.operations.last_mut() {
            Some(OperationSnapshot::WriteRun { row, col, text })
                if *row == self.operation_row
                    // `operations` is private observer state, and every
                    // character entering a WriteRun passed the ASCII guard
                    // above. Its byte length is therefore its exact column
                    // length; rescanning the growing String would make a
                    // fragmented line quadratic.
                    && col.saturating_add(text.len().try_into().unwrap_or(u16::MAX))
                        == self.operation_col =>
            {
                text.push(character);
            }
            _ => {
                // A run holds ASCII written left to right on one row and ends
                // before the right margin, so the columns remaining after
                // this one bound its length; it never reallocates.
                let mut text = String::with_capacity(usize::from(
                    self.operation_cols.saturating_sub(self.operation_col),
                ));
                text.push(character);
                self.operations.push(OperationSnapshot::WriteRun {
                    row: self.operation_row,
                    col: self.operation_col,
                    text,
                });
            }
        }
        self.operation_col = self.operation_col.saturating_add(1);
        self.last_printed = Some(character);
    }

    fn record_erase(&mut self, row: u16, col: u16, count: u16) {
        let count = count.min(self.operation_cols.saturating_sub(col));
        if count > 0 && row < self.operation_rows {
            self.operations
                .push(OperationSnapshot::EraseChars { row, col, count });
        }
    }

    fn line_feed(&mut self) {
        let (top, bottom) = self.scroll_bounds();
        if self.operation_row == bottom {
            if !self.alternate_screen && top == 0 && bottom == self.operation_rows.saturating_sub(1)
            {
                self.history_changed = true;
            }
            self.operations.push(OperationSnapshot::ScrollUp {
                top,
                bottom,
                count: 1,
            });
        } else {
            self.operation_row = self
                .operation_row
                .saturating_add(1)
                .min(self.operation_rows.saturating_sub(1));
        }
    }

    pub(crate) fn has_boundary_events(&self) -> bool {
        self.hard_reset_boundary
            || self.soft_reset_boundary
            || self.screen_mode_boundary
            || !self.events.is_empty()
            || !self.clipboard_read_queries.is_empty()
            || !self.default_color_queries.is_empty()
            || self.program_status_query
            || self.synchronized_output_boundary.is_some()
            || self.cursor_visibility_boundary.is_some()
            || self.unbrokered_private_mode_boundary != 0
    }

    fn complete_semantic_mark(&mut self, kind: SemanticKindSnapshot) {
        if kind == SemanticKindSnapshot::PromptStart {
            self.program_status_updates
                .push(ProgramStatusUpdate::PromptStart);
        }
        self.semantic_input_boundary = matches!(kind, SemanticKindSnapshot::InputStart);
        self.events.push(kind);
    }

    fn complete_program_status(&mut self, body: Vec<u8>) {
        if body == b"?" {
            self.program_status_query = true;
        } else {
            self.program_status_updates
                .push(ProgramStatusUpdate::Report(body));
        }
    }

    pub(crate) fn take_synchronized_output_boundary(&mut self) -> Option<bool> {
        self.synchronized_output_boundary.take()
    }

    pub(crate) fn take_cursor_visibility_boundary(&mut self) -> Option<bool> {
        self.cursor_visibility_boundary.take()
    }

    pub(crate) fn take_unbrokered_private_mode_boundary(&mut self) -> u8 {
        std::mem::take(&mut self.unbrokered_private_mode_boundary)
    }

    pub(crate) fn take_clipboard_read_queries(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.clipboard_read_queries)
    }

    pub(crate) fn take_default_color_queries(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.default_color_queries)
    }

    pub(crate) fn take_semantic_events(&mut self) -> Vec<SemanticKindSnapshot> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn take_history_checkpoint_change(&mut self) -> bool {
        let changed = std::mem::take(&mut self.history_changed) || self.history_cleared;
        self.history_cleared = false;
        changed
    }

    fn flush_print(&mut self) {
        if self.current_print.is_empty() {
            return;
        }
        self.printed_runs.push(PrintedRunSnapshot {
            text: std::mem::take(&mut self.current_print),
            boundary: PrintBoundarySnapshot::Continue,
            hyperlink: self
                .active_hyperlink
                .as_ref()
                .map(|_| self.hyperlink_generation),
        });
    }

    fn push_boundary(&mut self, boundary: PrintBoundarySnapshot) {
        self.flush_print();
        if boundary == PrintBoundarySnapshot::LineFeed {
            self.cursor_operations_after_last_line_feed = 0;
        }
        if boundary == PrintBoundarySnapshot::LineFeed
            && let Some(previous) = self.printed_runs.last_mut()
            && previous.text.is_empty()
            && previous.boundary == PrintBoundarySnapshot::CarriageReturn
        {
            previous.boundary = PrintBoundarySnapshot::LineFeed;
            return;
        }
        self.printed_runs.push(PrintedRunSnapshot {
            text: String::new(),
            boundary,
            hyperlink: None,
        });
    }

    fn linear_output_permitted(&self, snapshot: &TerminalSnapshot) -> bool {
        !snapshot.alternate_screen
            && snapshot.cursor.visible
            && !snapshot.modes.synchronized_output
            && !snapshot.modes.application_keypad
            && !snapshot.modes.application_cursor
            && !snapshot.modes.focus_reporting
            && snapshot.modes.mouse_protocol == MouseProtocol::None
            && self.scroll_region.is_none()
            && !self.origin_mode
            && !self.left_right_margin_mode
    }

    fn linear_output_effect(&self, snapshot: &TerminalSnapshot) -> LinearOutputEffectSnapshot {
        if !self.linear_output_permitted(snapshot) {
            return LinearOutputEffectSnapshot::Clear;
        }
        let Some(start) = self.linear_output_start else {
            return if self.linear_output_replaced {
                LinearOutputEffectSnapshot::Clear
            } else {
                LinearOutputEffectSnapshot::Preserve
            };
        };
        if start.run_index >= self.printed_runs.len() {
            return if self.linear_output_replaced {
                LinearOutputEffectSnapshot::Clear
            } else {
                LinearOutputEffectSnapshot::Preserve
            };
        }
        let report = LinearOutputReportSnapshot {
            printed_runs: self.printed_runs[start.run_index..].to_vec(),
            starts_at_record_boundary: start.starts_at_record_boundary,
            cursor_operations: self
                .cursor_operations
                .saturating_sub(start.cursor_operations),
            scroll_operations: self
                .scroll_operations
                .saturating_sub(start.scroll_operations),
        };
        if self.linear_output_replaced {
            LinearOutputEffectSnapshot::Replace(report)
        } else {
            LinearOutputEffectSnapshot::Append(report)
        }
    }

    pub(crate) fn take_update(&mut self, snapshot: &TerminalSnapshot) -> StreamUpdate {
        self.flush_print();
        let linear_output_effect = self.linear_output_effect(snapshot);
        let history_changed = self.take_history_checkpoint_change();
        let operations = if self.operation_reliable
            && self.operation_row == snapshot.cursor.row
            && self.operation_col == snapshot.cursor.col
        {
            std::mem::take(&mut self.operations)
        } else {
            self.operations.clear();
            Vec::new()
        };
        StreamUpdate {
            printed_runs: std::mem::take(&mut self.printed_runs),
            linear_output_effect,
            output_report_structural: std::mem::take(&mut self.output_report_structural),
            semantic_input_boundary: std::mem::take(&mut self.semantic_input_boundary),
            terminal_reset: std::mem::take(&mut self.terminal_reset),
            operations,
            cursor_operations: std::mem::take(&mut self.cursor_operations),
            cursor_operations_after_last_line_feed: std::mem::take(
                &mut self.cursor_operations_after_last_line_feed,
            ),
            scroll_operations: std::mem::take(&mut self.scroll_operations),
            history_changed,
        }
    }
}

#[derive(Default)]
pub(crate) struct StreamUpdate {
    pub(crate) printed_runs: Vec<PrintedRunSnapshot>,
    pub(crate) linear_output_effect: LinearOutputEffectSnapshot,
    pub(crate) output_report_structural: bool,
    pub(crate) semantic_input_boundary: bool,
    pub(crate) terminal_reset: bool,
    pub(crate) operations: Vec<OperationSnapshot>,
    pub(crate) cursor_operations: usize,
    pub(crate) cursor_operations_after_last_line_feed: usize,
    pub(crate) scroll_operations: usize,
    pub(crate) history_changed: bool,
}

impl vte::Perform for StreamObserver {
    fn terminated(&self) -> bool {
        self.has_boundary_events() || self.pending_osc_st.is_some()
    }

    fn print(&mut self, character: char) {
        self.mark_visible_output();
        if self.current_print.is_empty() {
            // Printed text usually runs to the end of the line; size for it
            // rather than doubling one character at a time.
            self.current_print.reserve(usize::from(
                self.operation_cols.saturating_sub(self.operation_col),
            ));
        }
        self.current_print.push(character);
        self.record_write(character);
    }
    fn execute(&mut self, byte: u8) {
        self.flush_print();
        match byte {
            b'\x08' => {
                self.mark_structural_output();
                self.record_cursor_operation();
                self.operation_col = self.operation_col.saturating_sub(1);
            }
            b'\r' => {
                self.mark_visible_output();
                self.push_boundary(PrintBoundarySnapshot::CarriageReturn);
                self.operation_col = 0;
            }
            b'\n' => {
                self.mark_visible_output();
                self.push_boundary(PrintBoundarySnapshot::LineFeed);
                self.line_feed();
            }
            b'\x0b' | b'\x0c' => {
                self.mark_structural_output();
                self.push_boundary(PrintBoundarySnapshot::LineFeed);
                self.line_feed();
            }
            b'\t' => {
                self.mark_structural_output();
                self.operation_reliable = false;
            }
            // NUL and BEL do not alter printed-text provenance. Other C0
            // controls may select character sets or mutate terminal state in
            // ways this observer does not model conservatively.
            b'\0' | b'\x07' => {}
            b'\x18' | b'\x1a' => {
                self.pending_osc_st = None;
                self.mark_structural_output();
            }
            _ => {
                self.mark_structural_output();
            }
        }
    }
    fn hook(&mut self, _params: &vte::Params, _intermediates: &[u8], _ignore: bool, _action: char) {
        self.flush_print();
        self.mark_structural_output();
    }
    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        self.flush_print();
        if params.first() == Some(&b"7501".as_slice()) {
            if let [_, parts @ ..] = params
                && !parts.is_empty()
                && parts.len() < MAX_COMPLETE_OSC_PARTS
                && parts.iter().map(|part| part.len() + 1).sum::<usize>()
                    <= 4096 - b"\x1b]7501;\x1b\\".len() + 1
            {
                let body = parts.join(b";".as_slice());
                if bell_terminated {
                    self.complete_program_status(body);
                } else {
                    // VTE dispatches on ESC. The next byte must complete ST.
                    self.pending_osc_st = Some(PendingOsc::ProgramStatus(body));
                }
            }
            return;
        }
        if let [b"52", location, b"?"] = params {
            self.clipboard_read_queries.push(location.to_vec());
            return;
        }
        if let [kind @ (b"10" | b"11"), b"?"] = params {
            self.default_color_queries
                .push(if *kind == b"10" { 10 } else { 11 });
            return;
        }
        if params.first() == Some(&b"8".as_slice()) {
            let uri = params.get(2..).unwrap_or_default().iter().enumerate().fold(
                Vec::new(),
                |mut uri, (index, part)| {
                    if index > 0 {
                        uri.push(b';');
                    }
                    uri.extend_from_slice(part);
                    uri
                },
            );
            self.hyperlink_generation = self.hyperlink_generation.wrapping_add(1);
            self.active_hyperlink = if uri.is_empty() {
                None
            } else {
                String::from_utf8(uri).ok()
            };
            return;
        }
        let [b"133", marker, rest @ ..] = params else {
            // Known title, working-directory, hyperlink, palette, clipboard,
            // and notification OSCs do not address text cells. Unknown OSCs
            // may carry inline media or proprietary screen mutations.
            if !matches!(
                params.first().copied(),
                Some(
                    b"0" | b"1" | b"2" | b"4" | b"7" | b"8" | b"9" | b"10" | b"11" | b"12" | b"52"
                )
            ) {
                self.mark_structural_output();
            }
            return;
        };
        let kind = match *marker {
            b"A" => SemanticKindSnapshot::PromptStart,
            b"B" => SemanticKindSnapshot::InputStart,
            b"C" => SemanticKindSnapshot::CommandStart,
            b"D" => SemanticKindSnapshot::CommandFinished {
                exit_code: rest
                    .first()
                    .and_then(|value| std::str::from_utf8(value).ok())
                    .and_then(|value| value.parse().ok()),
            },
            _ => {
                self.semantic_input_boundary = false;
                return;
            }
        };
        if bell_terminated {
            self.complete_semantic_mark(kind);
        } else {
            self.pending_osc_st = Some(PendingOsc::Semantic(kind));
        }
    }
    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        self.flush_print();
        if !ignore && intermediates == b"!" && action == 'p' {
            self.shell_phase = ShellPhase::Unknown;
            self.soft_reset_boundary = true;
            self.terminal_reset = true;
        }
        let output_neutral_private_mode = !ignore
            && intermediates == b"?"
            && matches!(action, 'h' | 'l')
            && Self::private_modes_are_output_neutral(params);
        // DECSCUSR changes only the cursor's appearance. It neither changes
        // text cells nor moves the cursor, so it cannot invalidate an exact
        // OSC 133 input-start boundary which immediately precedes it.
        let output_neutral_cursor_style = !ignore && intermediates == b" " && action == 'q';
        if !(!ignore && intermediates.is_empty() && matches!(action, 'm' | 'n' | 'c'))
            && !output_neutral_private_mode
            && !output_neutral_cursor_style
        {
            self.mark_structural_output();
        }
        if intermediates == b"?" && matches!(action, 'h' | 'l') {
            let enabled = action == 'h';
            for values in params.iter() {
                for value in values {
                    match *value {
                        6 => self.origin_mode = enabled,
                        7 => self.autowrap = enabled,
                        69 => self.left_right_margin_mode = enabled,
                        47 | 1047 | 1049 => {
                            self.alternate_screen = enabled;
                            self.screen_mode_boundary |= !ignore;
                            self.scroll_region = None;
                            self.operation_reliable = false;
                        }
                        25 => self.cursor_visibility_boundary = Some(enabled),
                        // Input and reporting modes do not alter the location
                        // or meaning of cell operations.
                        2026 => self.synchronized_output_boundary = Some(enabled),
                        1015 => {
                            self.unbrokered_private_mode_boundary |= UNBROKERED_MODE_URXVT_MOUSE;
                        }
                        1016 => {
                            self.unbrokered_private_mode_boundary |=
                                UNBROKERED_MODE_SGR_PIXEL_MOUSE;
                        }
                        2031 => {
                            self.unbrokered_private_mode_boundary |=
                                UNBROKERED_MODE_COLOR_SCHEME_UPDATES;
                        }
                        2048 => {
                            self.unbrokered_private_mode_boundary |= UNBROKERED_MODE_IN_BAND_RESIZE;
                        }
                        1 | 12 | 66 | 67 | 1000 | 1002 | 1003 | 1004 | 1005 | 1006 | 2004 => {}
                        // Unmodeled private modes can save/restore the cursor,
                        // resize/reset the grid, or change how later controls
                        // are interpreted. The dirty-state path remains safe.
                        _ => self.operation_reliable = false,
                    }
                }
            }
            return;
        }
        if intermediates.is_empty() {
            if action == 'J'
                && params
                    .iter()
                    .next()
                    .and_then(|values| values.first())
                    .copied()
                    == Some(3)
            {
                self.history_cleared = true;
                self.history_changed = true;
            }
            match action {
                'A' => {
                    self.record_cursor_operation();
                    self.operation_row = self.operation_row.saturating_sub(Self::count(params));
                }
                'B' => {
                    self.record_cursor_operation();
                    self.operation_row = self
                        .operation_row
                        .saturating_add(Self::count(params))
                        .min(self.operation_rows.saturating_sub(1));
                }
                'C' => {
                    self.record_cursor_operation();
                    self.operation_col = self
                        .operation_col
                        .saturating_add(Self::count(params))
                        .min(self.operation_cols.saturating_sub(1));
                }
                'D' => {
                    self.record_cursor_operation();
                    self.operation_col = self.operation_col.saturating_sub(Self::count(params));
                }
                'E' => {
                    self.record_cursor_operation();
                    self.operation_row = self
                        .operation_row
                        .saturating_add(Self::count(params))
                        .min(self.operation_rows.saturating_sub(1));
                    self.operation_col = 0;
                }
                'F' => {
                    self.record_cursor_operation();
                    self.operation_row = self.operation_row.saturating_sub(Self::count(params));
                    self.operation_col = 0;
                }
                'G' | '`' => {
                    self.record_cursor_operation();
                    self.operation_col = Self::parameter(params, 0, 1)
                        .saturating_sub(1)
                        .min(self.operation_cols.saturating_sub(1));
                }
                'H' | 'f' => {
                    self.record_cursor_operation();
                    let mut row = Self::parameter(params, 0, 1).saturating_sub(1);
                    if self.origin_mode {
                        row = row.saturating_add(self.scroll_bounds().0);
                    }
                    self.operation_row = row.min(self.operation_rows.saturating_sub(1));
                    self.operation_col = Self::parameter(params, 1, 1)
                        .saturating_sub(1)
                        .min(self.operation_cols.saturating_sub(1));
                }
                'd' => {
                    self.record_cursor_operation();
                    self.operation_row = Self::parameter(params, 0, 1)
                        .saturating_sub(1)
                        .min(self.operation_rows.saturating_sub(1));
                }
                'r' if !self.left_right_margin_mode => {
                    let top = Self::parameter(params, 0, 1).saturating_sub(1);
                    let bottom = Self::parameter(params, 1, self.operation_rows)
                        .saturating_sub(1)
                        .min(self.operation_rows.saturating_sub(1));
                    if top < bottom && bottom < self.operation_rows {
                        self.scroll_region = (top != 0
                            || bottom != self.operation_rows.saturating_sub(1))
                        .then_some((top, bottom));
                        self.operation_row = if self.origin_mode { top } else { 0 };
                        self.operation_col = 0;
                    } else {
                        self.operation_reliable = false;
                    }
                }
                'S' | 'T' => {
                    self.scroll_operations += 1;
                    let (top, bottom) = self.scroll_bounds();
                    if action == 'S'
                        && !self.alternate_screen
                        && top == 0
                        && bottom == self.operation_rows.saturating_sub(1)
                    {
                        self.history_changed = true;
                    }
                    let operation = if action == 'S' {
                        OperationSnapshot::ScrollUp {
                            top,
                            bottom,
                            count: Self::count(params),
                        }
                    } else {
                        OperationSnapshot::ScrollDown {
                            top,
                            bottom,
                            count: Self::count(params),
                        }
                    };
                    self.operations.push(operation);
                }
                'L' | 'M' => {
                    let (_, bottom) = self.scroll_bounds();
                    if self.operation_row <= bottom {
                        let operation = if action == 'L' {
                            OperationSnapshot::InsertLines {
                                row: self.operation_row,
                                bottom,
                                count: Self::count(params),
                            }
                        } else {
                            OperationSnapshot::DeleteLines {
                                row: self.operation_row,
                                bottom,
                                count: Self::count(params),
                            }
                        };
                        self.operations.push(operation);
                    }
                }
                '@' => self.operations.push(OperationSnapshot::InsertChars {
                    row: self.operation_row,
                    col: self.operation_col,
                    count: Self::count(params),
                }),
                'P' => self.operations.push(OperationSnapshot::DeleteChars {
                    row: self.operation_row,
                    col: self.operation_col,
                    count: Self::count(params),
                }),
                'X' => {
                    self.record_erase(self.operation_row, self.operation_col, Self::count(params))
                }
                'K' => match Self::parameter(params, 0, 0) {
                    0 => self.record_erase(
                        self.operation_row,
                        self.operation_col,
                        self.operation_cols.saturating_sub(self.operation_col),
                    ),
                    1 => self.record_erase(
                        self.operation_row,
                        0,
                        self.operation_col.saturating_add(1),
                    ),
                    2 => self.record_erase(self.operation_row, 0, self.operation_cols),
                    _ => self.operation_reliable = false,
                },
                'J' => match Self::parameter(params, 0, 0) {
                    0 => {
                        self.record_erase(
                            self.operation_row,
                            self.operation_col,
                            self.operation_cols.saturating_sub(self.operation_col),
                        );
                        for row in self.operation_row.saturating_add(1)..self.operation_rows {
                            self.record_erase(row, 0, self.operation_cols);
                        }
                    }
                    1 => {
                        for row in 0..self.operation_row {
                            self.record_erase(row, 0, self.operation_cols);
                        }
                        self.record_erase(
                            self.operation_row,
                            0,
                            self.operation_col.saturating_add(1),
                        );
                    }
                    2 => {
                        for row in 0..self.operation_rows {
                            self.record_erase(row, 0, self.operation_cols);
                        }
                    }
                    3 => {}
                    _ => self.operation_reliable = false,
                },
                'b' => {
                    if let Some(character) = self.last_printed {
                        for _ in 0..Self::count(params) {
                            self.record_write(character);
                        }
                    } else {
                        self.operation_reliable = false;
                    }
                }
                // SGR and device/query controls do not invalidate cell
                // operation hints; their modeled effects are reconciled later.
                'm' | 'n' | 'c' => {}
                // Save/restore, standard modes, window operations, and any
                // control not explicitly modeled above are ambiguous here.
                _ => self.operation_reliable = false,
            }
        } else {
            // Intermediate-bearing controls include resets and cursor/style
            // operations whose terminal-state effects are not modeled here.
            self.operation_reliable = false;
        }
    }
    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        if byte == b'\\'
            && let Some(pending) = self.pending_osc_st.take()
        {
            match pending {
                PendingOsc::ProgramStatus(body) => self.complete_program_status(body),
                PendingOsc::Semantic(kind) => self.complete_semantic_mark(kind),
            }
            return;
        }
        self.flush_print();
        self.mark_structural_output();
        if !intermediates.is_empty() {
            self.operation_reliable = false;
            return;
        }
        match byte {
            b'D' => self.line_feed(),
            b'E' => {
                self.operation_col = 0;
                self.line_feed();
            }
            b'M' => {
                let (top, bottom) = self.scroll_bounds();
                if self.operation_row == top {
                    self.operations.push(OperationSnapshot::ScrollDown {
                        top,
                        bottom,
                        count: 1,
                    });
                } else {
                    self.operation_row = self.operation_row.saturating_sub(1);
                }
            }
            b'c' => {
                self.hard_reset_boundary = true;
                self.program_status_updates.push(ProgramStatusUpdate::Reset);
                self.shell_phase = ShellPhase::Unknown;
                self.terminal_reset = true;
                self.active_hyperlink = None;
                self.scroll_region = None;
                self.origin_mode = false;
                self.left_right_margin_mode = false;
                self.autowrap = true;
                self.operation_reliable = false;
            }
            _ => {}
        }
    }
}
