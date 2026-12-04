#![forbid(unsafe_code)]

use crate::Error;
use crate::effects::{EffectSink, register_effects};
use crate::ffi;
use crate::handles::{
    KittyPlacementIteratorHandle, RenderStateHandle, RowCellsHandle, RowIteratorHandle,
    SnapshotDecoderHandle, TerminalHandle, TrackedGridRef, cell_query, continuation_bytes,
    grid_ref_grapheme, grid_ref_query_row, kitty_graphics_image, kitty_image_pixels,
    kitty_image_query, kitty_placement_query, normalize_cell_style, normalize_style,
    read_grid_cell, read_modes, render_query, render_query_into, row_cell_grapheme, row_cell_style,
    row_cells_query, row_iterator_query, row_iterator_query_into, row_query, snapshot_bytes,
    terminal_grid_ref, terminal_has_continuation, terminal_query, terminal_string,
};
use crate::observer::{
    ShellPhase, StreamObserver, UNBROKERED_MODE_COLOR_SCHEME_UPDATES,
    UNBROKERED_MODE_IN_BAND_RESIZE, UNBROKERED_MODE_SGR_PIXEL_MOUSE, UNBROKERED_MODE_URXVT_MOUSE,
};
use crate::row_pool::{PlainRowPool, decode_plain_cells, decode_styled_cells};
use crate::snapshot::{
    CellSnapshot, CursorShapeSnapshot, CursorSnapshot, DiagnosticSnapshot, EffectSnapshot,
    KittyImageFormatSnapshot, KittyImagePlacementSnapshot, ProgramStatusUpdate, ProgressSnapshot,
    QuerySnapshot, RenderDamageSnapshot, RowSnapshot, SemanticKindSnapshot, SemanticMarkSnapshot,
    StyleSnapshot, TerminalColorScheme, TerminalDefaultColor, TerminalProfile, TerminalSnapshot,
    UpdateSnapshot, append_dirty_row,
};
#[cfg(test)]
use std::cell::Cell;
use std::{
    borrow::Cow, cell::RefCell, collections::BTreeMap, marker::PhantomData, rc::Rc, sync::Arc,
};

const CONTINUATION_MAX_BYTES: usize = 64 * 1024;
const KITTY_IMAGE_STORAGE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

struct TrackedSemanticMark {
    kind: SemanticKindSnapshot,
    reference: TrackedGridRef,
    alternate_screen: bool,
    last_position: (usize, u16),
    row_offset: isize,
}

/// The stable primary active-top/history-boundary cell. Ghostty moves this
/// reference when it prunes physical history pages, which lets us distinguish
/// page-coordinate rebasing from eviction out of Lector's logical window.
struct HistoryLineageAnchor {
    reference: TrackedGridRef,
    absolute_row: usize,
}

#[derive(Clone)]
struct CachedKittyImage {
    data: Arc<[u8]>,
    data_digest: u64,
}

/// A safe, owning terminal boundary over the official libghostty-vt C API.
///
/// The `Rc` marker intentionally makes this type neither `Send` nor `Sync`.
/// Lector keeps each Ghostty terminal on the thread that created it.
pub struct Terminal {
    // Dependents precede their owners so Rust drops them in this order.
    row_cells: RowCellsHandle,
    row_iterator: RowIteratorHandle,
    render_state: RenderStateHandle,
    terminal: TerminalHandle,
    // The terminal is declared first so it is freed before the callback
    // userdata it references. The box keeps the userdata address stable even
    // when this Rust owner moves.
    effect_sink: Box<EffectSink>,
    snapshot: TerminalSnapshot,
    scrollback_capacity: usize,
    stream_parser: vte::Parser,
    /// The last byte given to `stream_parser` was not ASCII, so it may hold a
    /// partial UTF-8 sequence. The parser's callbacks for non-ASCII input
    /// depend on how bytes are split, so only ASCII that follows ASCII is
    /// parsed in bulk.
    stream_parser_after_non_ascii: bool,
    stream_observer: StreamObserver,
    /// Monotonic identity of the oldest row in Lector's bounded primary
    /// history window. Never derive this directly from Ghostty's current
    /// physical scrollback extent: whole-page pruning rebases that extent.
    primary_history_origin: usize,
    /// First unassigned row identity. Used only when Ghostty discards the
    /// lineage anchor and the new grid must be placed after the entire old
    /// interval rather than risk aliasing surviving cached coordinates.
    primary_history_high_water: usize,
    primary_history_anchor: Option<HistoryLineageAnchor>,
    /// Primary-screen history changed since the last synchronized-output
    /// opening checkpoint. This spans `advance` calls, allowing View to keep
    /// only cheap visible committed state during ordinary scrolling and to
    /// request the expensive bounded-history copy only at an actual opener.
    history_changed_since_open_checkpoint: bool,
    semantic_marks: Vec<TrackedSemanticMark>,
    /// Decoded image bytes copied out of Ghostty once and then shared through
    /// the presentation pipeline. Each inspection compares Ghostty's borrowed
    /// bytes before reusing an entry, so in-place image mutation remains exact.
    kitty_image_cache: RefCell<BTreeMap<u32, CachedKittyImage>>,
    /// Plain viewport rows from the latest refresh, keyed by their raw cell
    /// values. Lookups compare content, never position, so an entry stays a
    /// correct (raw, decoded) pair even when rows move.
    plain_row_pool: PlainRowPool,
    /// Reused raw-cell buffer for plain history rows.
    history_raw_scratch: RefCell<Vec<ffi::Cell>>,
    #[cfg(test)]
    pub(crate) snapshot_row_reads: usize,
    #[cfg(test)]
    pub(crate) snapshot_row_decodes: usize,
    #[cfg(test)]
    pub(crate) force_general_row_reads: bool,
    #[cfg(test)]
    pub(crate) force_bytewise_parsing: bool,
    #[cfg(test)]
    pub(crate) history_row_reads: Cell<usize>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl Terminal {
    pub fn new(rows: u16, cols: u16) -> Result<Self, Error> {
        Self::new_with_scrollback(rows, cols, 10_000)
    }

    pub fn new_with_scrollback(
        rows: u16,
        cols: u16,
        scrollback_capacity: usize,
    ) -> Result<Self, Error> {
        Self::new_with_profile(
            rows,
            cols,
            scrollback_capacity,
            TerminalProfile {
                rows,
                columns: cols,
                ..TerminalProfile::default()
            },
        )
    }

    pub fn new_with_profile(
        rows: u16,
        cols: u16,
        scrollback_capacity: usize,
        profile: TerminalProfile,
    ) -> Result<Self, Error> {
        // Keep callback userdata alive until after the terminal even if a
        // later constructor step fails and local variables unwind.
        let mut effect_sink = Box::new(EffectSink::new(profile, ProgressSnapshot::default()));
        let terminal = TerminalHandle::new(rows, cols)?;
        // Ghostty prunes complete pages when its physical line limit is
        // crossed. Keep one logical window of line headroom so a page prune
        // cannot undershoot Lector's requested window; the byte limit is
        // disabled above so it cannot preempt this policy. Lector exposes and
        // anchors only the newest requested rows.
        terminal.set_scrollback_capacity(scrollback_capacity.saturating_mul(2))?;
        terminal.set_option(
            ffi::TERMINAL_OPT_CONTINUATION_MAX_BYTES,
            (&CONTINUATION_MAX_BYTES as *const usize).cast(),
        )?;
        terminal.set_option(
            ffi::TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
            (&KITTY_IMAGE_STORAGE_LIMIT_BYTES as *const u64).cast(),
        )?;
        register_effects(&terminal, &mut effect_sink)?;
        let render_state = RenderStateHandle::new()?;
        let row_iterator = RowIteratorHandle::new()?;
        let row_cells = RowCellsHandle::new()?;
        let mut result = Self {
            row_cells,
            row_iterator,
            render_state,
            terminal,
            effect_sink,
            snapshot: TerminalSnapshot::default(),
            scrollback_capacity,
            stream_parser: vte::Parser::new(),
            stream_parser_after_non_ascii: false,
            stream_observer: StreamObserver::default(),
            primary_history_origin: 0,
            primary_history_high_water: 0,
            primary_history_anchor: None,
            history_changed_since_open_checkpoint: false,
            semantic_marks: Vec::new(),
            kitty_image_cache: RefCell::new(BTreeMap::new()),
            plain_row_pool: PlainRowPool::default(),
            history_raw_scratch: RefCell::new(Vec::new()),
            #[cfg(test)]
            snapshot_row_reads: 0,
            #[cfg(test)]
            snapshot_row_decodes: 0,
            #[cfg(test)]
            force_general_row_reads: false,
            #[cfg(test)]
            force_bytewise_parsing: false,
            #[cfg(test)]
            history_row_reads: Cell::new(0),
            _thread_bound: PhantomData,
        };
        result.refresh_snapshot()?;
        Ok(result)
    }

    pub fn advance(&mut self, bytes: &[u8]) -> Result<UpdateSnapshot, Error> {
        let cursor_before = self.snapshot.cursor;
        let alternate_screen_before = self.snapshot.alternate_screen;
        let scrollback_extent_before = self.snapshot.scrollback_extent;
        let history_origin_before = self.snapshot.history_origin;
        self.stream_observer.begin_update(&self.snapshot);
        let mut render_damage = RenderDamageSnapshot::None;
        let mut synchronized_output_open_snapshot = None;
        let mut synchronized_output_close_end = None;
        let mut cursor_visibility_restore_end = None;
        let mut history_extent_at_latest_checkpoint = scrollback_extent_before;
        let mut history_origin_at_latest_checkpoint = history_origin_before;
        let mut history_changed_before_latest_checkpoint = false;
        let new_semantic_start = self.semantic_marks.len();
        // Segments end immediately after any byte that produces a boundary
        // event. The parser reports termination while a boundary is pending,
        // so it stops on exactly that byte while runs of ASCII are parsed in
        // bulk; every other byte is parsed alone, as before. The raw scanner
        // runs ahead and stops parsing at each byte that needs a structural
        // mark before the parser sees it.
        #[cfg(test)]
        let bytewise = self.force_bytewise_parsing;
        #[cfg(not(test))]
        let bytewise = false;
        let mut segment_start = 0;
        let mut fed = 0;
        let mut observed = 0;
        let mut next_mark = None;
        while fed < bytes.len() {
            // Per-byte parsing (tests only) scans exactly the byte about to be
            // parsed, reproducing the original interleaving.
            let scan_end = if bytewise { fed + 1 } else { bytes.len() };
            if next_mark.is_none() {
                while observed < scan_end
                    && let Some(&byte) = bytes.get(observed)
                {
                    observed += 1;
                    if self.stream_observer.observe_raw_byte(byte) {
                        next_mark = Some(observed - 1);
                        break;
                    }
                }
            }
            let limit = next_mark.unwrap_or(bytes.len());
            if fed == limit {
                self.stream_observer.mark_structural_output();
                next_mark = None;
                continue;
            }
            let pending_osc_st = self.stream_observer.pending_osc_st.is_some();
            if pending_osc_st && bytes[fed] != b'\\' {
                self.stream_observer.pending_osc_st = None;
            }
            let consumed = if bytewise
                || pending_osc_st
                || self.stream_observer.has_boundary_events()
                || self.stream_parser_after_non_ascii
                || !bytes[fed].is_ascii()
            {
                // A boundary left pending by the previous segment ends the
                // next byte's segment too, exactly as per-byte parsing did.
                0
            } else {
                let run = bytes[fed..limit]
                    .iter()
                    .position(|byte| !byte.is_ascii())
                    .map_or(limit, |offset| fed + offset);
                self.stream_parser
                    .advance_until_terminated(&mut self.stream_observer, &bytes[fed..run])
            };
            fed += if consumed == 0 {
                self.stream_parser
                    .advance(&mut self.stream_observer, &bytes[fed..=fed]);
                1
            } else {
                consumed
            };
            self.stream_parser_after_non_ascii = !bytes[fed - 1].is_ascii();
            if !self.stream_observer.has_boundary_events() {
                continue;
            }
            let index = fed - 1;
            let synchronized_before = self.snapshot.modes.synchronized_output;
            let cursor_visible_before = self.snapshot.cursor.visible;
            let alternate_before = self.snapshot.alternate_screen;
            self.write_vt(&bytes[segment_start..=index]);
            let hard_reset = std::mem::take(&mut self.stream_observer.hard_reset_boundary);
            let soft_reset = std::mem::take(&mut self.stream_observer.soft_reset_boundary);
            self.stream_observer.screen_mode_boundary = false;
            if hard_reset {
                self.effect_sink.progress = ProgressSnapshot::None;
            }
            let enforce_unbrokered_modes =
                self.stream_observer.take_unbrokered_private_mode_boundary();
            if enforce_unbrokered_modes != 0 {
                self.enforce_unbrokered_private_modes(enforce_unbrokered_modes)?;
            }
            self.answer_clipboard_queries();
            self.answer_default_color_queries();
            self.answer_program_status_query();
            render_damage.merge(self.refresh_snapshot()?);
            if hard_reset || soft_reset || alternate_before != self.snapshot.alternate_screen {
                self.effect_sink
                    .events
                    .push(EffectSnapshot::TerminalContextChanged);
            }
            self.anchor_semantic_events(scrollback_extent_before)?;
            let synchronization_boundary = self.stream_observer.take_synchronized_output_boundary();
            let cursor_visibility_boundary = self.stream_observer.take_cursor_visibility_boundary();
            if synchronization_boundary == Some(false)
                && synchronized_before
                && !self.snapshot.modes.synchronized_output
            {
                synchronized_output_close_end = Some(index + 1);
            }
            if synchronization_boundary == Some(true)
                && !synchronized_before
                && self.snapshot.modes.synchronized_output
            {
                self.refresh_semantic_marks()?;
                let segment_history_changed = self.stream_observer.take_history_checkpoint_change()
                    || self.snapshot.scrollback_extent != history_extent_at_latest_checkpoint
                    || self.snapshot.history_origin != history_origin_at_latest_checkpoint;
                history_changed_before_latest_checkpoint |= segment_history_changed;
                // Visible state is captured for every frame. Full history is
                // materially more expensive, so include it only when bytes
                // before this opener actually changed primary-screen history;
                // View retains the previous committed history otherwise.
                let history_changed_before_open =
                    self.history_changed_since_open_checkpoint || segment_history_changed;
                let primary_checkpoint = !self.snapshot.alternate_screen;
                let mut snapshot = if history_changed_before_open && primary_checkpoint {
                    self.snapshot_with_history()?
                } else {
                    self.snapshot.clone()
                };
                snapshot.modes.synchronized_output = false;
                synchronized_output_open_snapshot = Some(snapshot);
                // An alternate-screen opener cannot checkpoint the primary
                // history which changed before the switch. Keep it dirty so
                // the next primary opener receives a coherent full copy.
                if primary_checkpoint {
                    self.history_changed_since_open_checkpoint = false;
                }
                history_extent_at_latest_checkpoint = self.snapshot.scrollback_extent;
                history_origin_at_latest_checkpoint = self.snapshot.history_origin;
            }
            if cursor_visibility_boundary == Some(true)
                && !cursor_visible_before
                && self.snapshot.cursor.visible
            {
                cursor_visibility_restore_end = Some(index + 1);
            }
            segment_start = index + 1;
        }
        if segment_start < bytes.len() {
            let alternate_before = self.snapshot.alternate_screen;
            self.write_vt(&bytes[segment_start..]);
            let enforce_unbrokered_modes =
                self.stream_observer.take_unbrokered_private_mode_boundary();
            if enforce_unbrokered_modes != 0 {
                self.enforce_unbrokered_private_modes(enforce_unbrokered_modes)?;
            }
            self.answer_clipboard_queries();
            self.answer_default_color_queries();
            self.answer_program_status_query();
            render_damage.merge(self.refresh_snapshot()?);
            if alternate_before != self.snapshot.alternate_screen {
                self.effect_sink
                    .events
                    .push(EffectSnapshot::TerminalContextChanged);
            }
        }
        self.recalibrate_new_semantic_marks(new_semantic_start)?;
        self.refresh_semantic_marks()?;
        let mut stream = self.stream_observer.take_update(&self.snapshot);
        let history_changed_after_latest_checkpoint = stream.history_changed
            || self.snapshot.scrollback_extent != history_extent_at_latest_checkpoint
            || self.snapshot.history_origin != history_origin_at_latest_checkpoint;
        self.history_changed_since_open_checkpoint |= history_changed_after_latest_checkpoint;
        stream.history_changed |= history_changed_before_latest_checkpoint;
        let (effects, pty_replies) = self.effect_sink.take()?;
        // Ghostty represents both an unset string and a reported empty string
        // as a zero-length terminal-data value. The callback itself is the
        // authoritative evidence that the application explicitly cleared the
        // value, so retain that distinction in the owned snapshot.
        if let Some(title) = effects.iter().rev().find_map(|effect| match effect {
            EffectSnapshot::TitleChanged(title) => Some(title),
            _ => None,
        }) {
            self.snapshot.title = Some(title.clone());
        }
        if let Some(path) = effects.iter().rev().find_map(|effect| match effect {
            EffectSnapshot::WorkingDirectoryChanged(path) => Some(path),
            _ => None,
        }) {
            self.snapshot.working_directory = Some(path.clone());
        }
        let changed_rows = render_damage.changed_rows(self.snapshot.rows.len());
        let parser_continuation = terminal_has_continuation(&self.terminal).unwrap_or(true);
        Ok(UpdateSnapshot {
            effects,
            pty_replies,
            program_status_updates: std::mem::take(
                &mut self.stream_observer.program_status_updates,
            ),
            printed_runs: stream.printed_runs,
            linear_output_effect: stream.linear_output_effect,
            output_report_structural: stream.output_report_structural,
            parser_continuation,
            operations: stream.operations,
            cursor_operations: stream.cursor_operations,
            cursor_operations_after_last_line_feed: stream.cursor_operations_after_last_line_feed,
            scroll_operations: stream.scroll_operations,
            history_changed: stream.history_changed,
            damage: render_damage,
            changed_rows,
            cursor_before,
            cursor_after: self.snapshot.cursor,
            alternate_screen_before,
            alternate_screen_after: self.snapshot.alternate_screen,
            synchronized_output: self.snapshot.modes.synchronized_output,
            synchronized_output_closed: !self.snapshot.modes.synchronized_output
                && synchronized_output_close_end == Some(bytes.len()),
            semantic_input_boundary: stream.semantic_input_boundary && !parser_continuation,
            terminal_reset: stream.terminal_reset,
            cursor_visibility_restored: self.snapshot.cursor.visible
                && cursor_visibility_restore_end == Some(bytes.len()),
            synchronized_output_open_snapshot,
        })
    }

    fn answer_program_status_query(&mut self) {
        if std::mem::take(&mut self.stream_observer.program_status_query) {
            self.effect_sink
                .events
                .push(EffectSnapshot::Query(QuerySnapshot::ProgramStatus));
            self.effect_sink
                .pty_replies
                .extend_from_slice(b"\x1b]7501;?\x1b\\");
        }
    }

    fn answer_clipboard_queries(&mut self) {
        for location in self.stream_observer.take_clipboard_read_queries() {
            self.effect_sink
                .events
                .push(EffectSnapshot::Query(QuerySnapshot::Clipboard));
            if location.len() > 16 || !location.iter().all(|byte| byte.is_ascii_alphanumeric()) {
                continue;
            }
            // Clipboard reads never escape to the outer terminal. The secure
            // virtual profile answers with empty content; a future local
            // clipboard provider can fill this without changing routing.
            let _advertised = self.effect_sink.terminal_profile.clipboard_read;
            self.effect_sink.pty_replies.extend_from_slice(b"\x1b]52;");
            self.effect_sink.pty_replies.extend_from_slice(&location);
            self.effect_sink.pty_replies.extend_from_slice(b";\x1b\\");
        }
    }

    fn answer_default_color_queries(&mut self) {
        for query in self.stream_observer.take_default_color_queries() {
            // libghostty-vt exposes the light/dark preference but no exact
            // default-color callback. Lector's profile retains the outer
            // terminal's OSC defaults so direct applications and tmux pane
            // shadows receive the same values. The deterministic black/white
            // pair remains the fallback when no exact outer value is known.
            let light =
                self.effect_sink.terminal_profile.color_scheme == TerminalColorScheme::Light;
            let black = TerminalDefaultColor::new(0, 0, 0);
            let white = TerminalDefaultColor::new(u16::MAX, u16::MAX, u16::MAX);
            let color = match (query, light) {
                (10, _) => self.effect_sink.terminal_profile.default_foreground,
                (11, _) => self.effect_sink.terminal_profile.default_background,
                _ => continue,
            }
            .unwrap_or(match (query, light) {
                (10, true) | (11, false) => black,
                _ => white,
            });
            self.effect_sink.pty_replies.extend_from_slice(b"\x1b]");
            self.effect_sink
                .pty_replies
                .extend_from_slice(query.to_string().as_bytes());
            self.effect_sink.pty_replies.push(b';');
            self.effect_sink.pty_replies.extend_from_slice(
                format!(
                    "rgb:{:04x}/{:04x}/{:04x}",
                    color.red, color.green, color.blue
                )
                .as_bytes(),
            );
            self.effect_sink.pty_replies.extend_from_slice(b"\x1b\\");
        }
    }

    /// Update values used by future child colour queries without resetting
    /// the terminal grid or any parser state.
    pub fn set_color_profile(
        &mut self,
        color_scheme: TerminalColorScheme,
        default_foreground: TerminalDefaultColor,
        default_background: TerminalDefaultColor,
    ) {
        self.effect_sink.terminal_profile.color_scheme = color_scheme;
        self.effect_sink.terminal_profile.default_foreground = Some(default_foreground);
        self.effect_sink.terminal_profile.default_background = Some(default_background);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), Error> {
        self.resize_with_geometry(rows, cols, 0, 0)
    }

    pub fn resize_with_geometry(
        &mut self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), Error> {
        if rows == 0 || cols == 0 {
            return Err(Error::InvalidValue);
        }
        // A child may blindly enable a private mode even after Lector reports
        // it unsupported. Clear Ghostty's in-band-resize ModeState before it
        // observes this resize. This direct option cannot disturb an
        // incomplete VT sequence or any supported mouse encoding.
        self.enforce_unbrokered_private_modes(UNBROKERED_MODE_IN_BAND_RESIZE)?;
        let cell_layout_changed = self.effect_sink.terminal_profile.rows != rows
            || self.effect_sink.terminal_profile.columns != cols;
        self.effect_sink.terminal_profile.rows = rows;
        self.effect_sink.terminal_profile.columns = cols;
        self.effect_sink.terminal_profile.cell_width = cell_width_px;
        self.effect_sink.terminal_profile.cell_height = cell_height_px;
        // Reflow changes row boundaries non-uniformly, so a single numeric
        // origin shift cannot preserve arbitrary old logical positions. Start
        // a disjoint lineage; Ghostty's separate tracked marks still follow
        // individual cells through reflow where possible.
        if cell_layout_changed {
            self.primary_history_origin = self.primary_history_high_water.max(
                self.primary_history_origin
                    .saturating_add(self.snapshot.scrollback_extent)
                    .saturating_add(self.snapshot.rows.len()),
            );
            self.primary_history_anchor = None;
        }
        // Reflow may alter retained history even when its logical extent stays
        // at the configured cap. The next opener must receive a full history
        // checkpoint rather than reuse View's pre-resize allocation.
        self.history_changed_since_open_checkpoint = true;
        self.terminal
            .resize(cols, rows, cell_width_px, cell_height_px)?;
        self.refresh_snapshot()?;
        self.refresh_semantic_marks()
    }

    /// Encode Ghostty's unstable snapshot format for diagnostics and future
    /// persistence experiments. Live Lector behavior never depends on this.
    pub fn diagnostic_snapshot(&self) -> Result<DiagnosticSnapshot, Error> {
        Ok(DiagnosticSnapshot {
            progress: self.effect_sink.progress,
            bytes: snapshot_bytes(&self.terminal)?,
            observer_continuation: continuation_bytes(&self.terminal)?,
            active_hyperlink: self.stream_observer.active_hyperlink.clone(),
            hyperlink_generation: self.stream_observer.hyperlink_generation,
            scrollback_capacity: self.scrollback_capacity,
            terminal_profile: self.effect_sink.terminal_profile.clone(),
            primary_history_origin: self.primary_history_origin,
            primary_history_high_water: self.primary_history_high_water,
        })
    }

    /// Restore an unstable diagnostic snapshot produced by this exact adapter
    /// and pinned Ghostty build.
    pub fn restore_diagnostic_snapshot(snapshot: DiagnosticSnapshot) -> Result<Self, Error> {
        let DiagnosticSnapshot {
            progress,
            bytes,
            observer_continuation,
            active_hyperlink,
            hyperlink_generation,
            scrollback_capacity,
            terminal_profile,
            primary_history_origin,
            primary_history_high_water,
        } = snapshot;
        // Declare callback storage before the decoded terminal so partial
        // constructor unwinding always frees the terminal first.
        let mut effect_sink = Box::new(EffectSink::new(terminal_profile, progress));
        let decoder = SnapshotDecoderHandle::new(&bytes)?;
        let terminal = decoder.decode()?;
        drop(decoder);

        terminal.set_option(
            ffi::TERMINAL_OPT_CONTINUATION_MAX_BYTES,
            (&CONTINUATION_MAX_BYTES as *const usize).cast(),
        )?;
        terminal.set_option(
            ffi::TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
            (&KITTY_IMAGE_STORAGE_LIMIT_BYTES as *const u64).cast(),
        )?;
        register_effects(&terminal, &mut effect_sink)?;
        let render_state = RenderStateHandle::new()?;
        let row_iterator = RowIteratorHandle::new()?;
        let row_cells = RowCellsHandle::new()?;
        let mut stream_parser = vte::Parser::new();
        let mut stream_observer = StreamObserver::default();
        stream_parser.advance(&mut stream_observer, &observer_continuation);
        stream_observer.begin_update(&TerminalSnapshot::default());
        let _ = stream_observer.take_update(&TerminalSnapshot::default());
        stream_observer.active_hyperlink = active_hyperlink;
        stream_observer.hyperlink_generation = hyperlink_generation;
        let mut result = Self {
            row_cells,
            row_iterator,
            render_state,
            terminal,
            effect_sink,
            snapshot: TerminalSnapshot::default(),
            scrollback_capacity,
            stream_parser,
            stream_parser_after_non_ascii: observer_continuation
                .last()
                .is_some_and(|byte| *byte >= 0x80),
            stream_observer,
            primary_history_origin,
            primary_history_high_water,
            primary_history_anchor: None,
            // The restored terminal can already contain retained history
            // which no external View cache has observed.
            history_changed_since_open_checkpoint: true,
            // OSC 133 grid references are deliberately not part of this
            // diagnostic path yet. Runtime correctness never restores here.
            semantic_marks: Vec::new(),
            kitty_image_cache: RefCell::new(BTreeMap::new()),
            plain_row_pool: PlainRowPool::default(),
            history_raw_scratch: RefCell::new(Vec::new()),
            #[cfg(test)]
            snapshot_row_reads: 0,
            #[cfg(test)]
            snapshot_row_decodes: 0,
            #[cfg(test)]
            force_general_row_reads: false,
            #[cfg(test)]
            force_bytewise_parsing: false,
            #[cfg(test)]
            history_row_reads: Cell::new(0),
            _thread_bound: PhantomData,
        };
        result.refresh_snapshot()?;
        Ok(result)
    }

    pub fn reset(&mut self) -> Result<(), Error> {
        // The reset grid must occupy a disjoint lineage interval so an old
        // cached position cannot alias a new cell with the same local row.
        self.primary_history_origin = self.primary_history_high_water.max(
            self.primary_history_origin
                .saturating_add(self.snapshot.scrollback_extent)
                .saturating_add(self.snapshot.rows.len()),
        );
        self.primary_history_anchor = None;
        self.terminal.reset();
        self.stream_parser = vte::Parser::new();
        self.stream_parser_after_non_ascii = false;
        self.stream_observer = StreamObserver::default();
        self.history_changed_since_open_checkpoint = true;
        let _ = self.effect_sink.take()?;
        self.semantic_marks.clear();
        self.effect_sink.progress = ProgressSnapshot::None;
        self.snapshot.title = None;
        self.refresh_snapshot().map(|_| ())
    }

    pub fn snapshot(&self) -> &TerminalSnapshot {
        &self.snapshot
    }

    /// The current SGR pen applied to the next printed grapheme.
    pub fn cursor_style(&self) -> Result<StyleSnapshot, Error> {
        normalize_style(self.terminal.cursor_style()?)
    }

    /// The currently active OSC 8 URI applied to subsequently printed cells.
    pub fn active_hyperlink(&self) -> Option<&str> {
        self.stream_observer.active_hyperlink.as_deref()
    }

    /// Copies all Kitty image placements and referenced decoded pixel data
    /// from the active screen. Every borrowed C handle is consumed before the
    /// method returns, so callers may retain the result across mutations.
    pub fn kitty_image_placements(&self) -> Result<Vec<KittyImagePlacementSnapshot>, Error> {
        let graphics = terminal_query::<ffi::KittyGraphics>(
            &self.terminal,
            ffi::TERMINAL_DATA_KITTY_GRAPHICS,
        )?;
        if graphics.is_null() {
            return Err(Error::NullHandle);
        }
        let mut iterator = KittyPlacementIteratorHandle::new()?;
        iterator.populate(graphics)?;
        let mut placements = Vec::new();
        let retained_images = self.kitty_image_cache.borrow();
        let mut current_images = BTreeMap::<u32, CachedKittyImage>::new();
        while iterator.next() {
            let image_id =
                kitty_placement_query::<u32>(&iterator, ffi::KITTY_PLACEMENT_DATA_IMAGE_ID)?;
            let image = kitty_graphics_image(graphics, image_id)?;
            let image_data = if let Some(current) = current_images.get(&image_id) {
                current.clone()
            } else {
                let Some(borrowed) = kitty_image_pixels(image, &self.terminal)? else {
                    // A placement may exist before all image pixels arrive.
                    continue;
                };
                let current = retained_images
                    .get(&image_id)
                    .filter(|cached| cached.data.as_ref() == borrowed)
                    .cloned()
                    .unwrap_or_else(|| CachedKittyImage {
                        data: Arc::from(borrowed),
                        data_digest: stable_digest(borrowed),
                    });
                current_images.insert(image_id, current.clone());
                current
            };
            let format = match kitty_image_query::<ffi::KittyImageFormat>(
                image,
                ffi::KITTY_IMAGE_DATA_FORMAT,
            )? {
                ffi::KITTY_IMAGE_FORMAT_RGB => KittyImageFormatSnapshot::Rgb,
                ffi::KITTY_IMAGE_FORMAT_RGBA => KittyImageFormatSnapshot::Rgba,
                ffi::KITTY_IMAGE_FORMAT_GRAY_ALPHA => KittyImageFormatSnapshot::GrayAlpha,
                ffi::KITTY_IMAGE_FORMAT_GRAY => KittyImageFormatSnapshot::Gray,
                _ => return Err(Error::InvalidValue),
            };
            let render = iterator.render_info(image, &self.terminal)?;
            placements.push(KittyImagePlacementSnapshot {
                image_id,
                placement_id: kitty_placement_query(
                    &iterator,
                    ffi::KITTY_PLACEMENT_DATA_PLACEMENT_ID,
                )?,
                image_number: kitty_image_query(image, ffi::KITTY_IMAGE_DATA_NUMBER)?,
                pixel_width: kitty_image_query(image, ffi::KITTY_IMAGE_DATA_WIDTH)?,
                pixel_height: kitty_image_query(image, ffi::KITTY_IMAGE_DATA_HEIGHT)?,
                rendered_pixel_width: render.pixel_width,
                rendered_pixel_height: render.pixel_height,
                format,
                data: Arc::clone(&image_data.data),
                data_digest: image_data.data_digest,
                x_offset: kitty_placement_query(&iterator, ffi::KITTY_PLACEMENT_DATA_X_OFFSET)?,
                y_offset: kitty_placement_query(&iterator, ffi::KITTY_PLACEMENT_DATA_Y_OFFSET)?,
                viewport_col: render.viewport_col,
                viewport_row: render.viewport_row,
                grid_cols: render.grid_cols,
                grid_rows: render.grid_rows,
                source_x: render.source_x,
                source_y: render.source_y,
                source_width: render.source_width,
                source_height: render.source_height,
                z_index: kitty_placement_query(&iterator, ffi::KITTY_PLACEMENT_DATA_Z)?,
                virtual_placement: kitty_placement_query(
                    &iterator,
                    ffi::KITTY_PLACEMENT_DATA_IS_VIRTUAL,
                )?,
                visible: render.viewport_visible,
            });
        }
        placements.sort_by_key(|placement| {
            (
                placement.z_index,
                placement.image_id,
                placement.placement_id,
            )
        });
        drop(retained_images);
        *self.kitty_image_cache.borrow_mut() = current_images;
        Ok(placements)
    }

    fn write_vt(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    fn enforce_unbrokered_private_modes(&self, modes: u8) -> Result<(), Error> {
        for (flag, mode) in [
            (UNBROKERED_MODE_URXVT_MOUSE, ffi::MODE_URXVT_MOUSE),
            (UNBROKERED_MODE_SGR_PIXEL_MOUSE, ffi::MODE_SGR_PIXEL_MOUSE),
            (
                UNBROKERED_MODE_COLOR_SCHEME_UPDATES,
                ffi::MODE_COLOR_SCHEME_UPDATES,
            ),
            (UNBROKERED_MODE_IN_BAND_RESIZE, ffi::MODE_IN_BAND_RESIZE),
        ] {
            if modes & flag != 0 {
                self.terminal.set_mode(mode, false)?;
            }
        }
        Ok(())
    }

    /// Captures the newest logically retained history rows. Ghostty allocates
    /// scrollback in pages and may physically retain more than its configured
    /// line limit; this boundary enforces Lector's exact logical cap.
    pub fn snapshot_with_history(&self) -> Result<TerminalSnapshot, Error> {
        let mut snapshot = self.snapshot.clone();
        let (actual_extent, logical_extent) = self.history_window_bounds()?;
        snapshot.scrollback =
            self.read_history_window(actual_extent, logical_extent, 0, logical_extent)?;
        snapshot.scrollback_extent = logical_extent;
        Ok(snapshot)
    }

    /// Reads the suffix of the current logical history window beginning at a
    /// window-relative row. Presentation receipts use this to carry only rows
    /// added since their previous history generation instead of materializing
    /// the complete bounded scrollback after every line feed.
    pub fn history_rows_from(&self, logical_start: usize) -> Result<Vec<RowSnapshot>, Error> {
        let (actual_extent, logical_extent) = self.history_window_bounds()?;
        if logical_start > logical_extent {
            return Err(Error::InvalidValue);
        }
        self.read_history_window(actual_extent, logical_extent, logical_start, logical_extent)
    }

    /// Reads a contiguous subrange of the current logical history window.
    /// Scrolled-back viewports use this to extract only the visible history
    /// slice instead of scanning the entire retained scrollback across FFI.
    pub fn history_rows_range(
        &self,
        logical_start: usize,
        count: usize,
    ) -> Result<Vec<RowSnapshot>, Error> {
        let (actual_extent, logical_extent) = self.history_window_bounds()?;
        let logical_end = logical_start
            .checked_add(count)
            .filter(|end| *end <= logical_extent)
            .ok_or(Error::InvalidValue)?;
        self.read_history_window(actual_extent, logical_extent, logical_start, logical_end)
    }

    fn history_window_bounds(&self) -> Result<(usize, usize), Error> {
        let actual_extent = self.actual_scrollback_extent()?;
        let logical_extent = actual_extent.min(self.scrollback_capacity);
        Ok((actual_extent, logical_extent))
    }

    fn read_history_window(
        &self,
        actual_extent: usize,
        logical_extent: usize,
        logical_start: usize,
        logical_end: usize,
    ) -> Result<Vec<RowSnapshot>, Error> {
        let window_origin = actual_extent.saturating_sub(logical_extent);
        let physical_start = window_origin.saturating_add(logical_start);
        let physical_end = window_origin.saturating_add(logical_end);
        let (_, cols) = self.snapshot.size();
        let mut history = Vec::with_capacity(logical_end.saturating_sub(logical_start));
        let mut raw = self.history_raw_scratch.borrow_mut();
        for row in physical_start..physical_end {
            history.push(self.read_grid_row(row, cols, &mut raw)?);
        }
        Ok(history)
    }

    pub fn scrollback_extent(&self) -> usize {
        self.snapshot.scrollback_extent
    }

    /// The current page-relative Ghostty rows older than Lector's logical
    /// window. This may move backwards after whole-page pruning and is used
    /// only to translate Ghostty tracked references, never as snapshot
    /// lineage identity.
    pub fn physical_history_origin(&self) -> Result<usize, Error> {
        Ok(self
            .actual_scrollback_extent()?
            .saturating_sub(self.scrollback_capacity))
    }

    /// Tracks a point in Ghostty's physical full-screen coordinate space.
    /// Callers should add `physical_history_origin()` to a Lector-local row
    /// first; the monotonic snapshot lineage is a different coordinate space.
    pub fn track_screen_position(&self, row: usize, col: u16) -> Result<TrackedGridRef, Error> {
        let total_rows = terminal_query::<usize>(&self.terminal, ffi::TERMINAL_DATA_TOTAL_ROWS)?;
        let (_, cols) = self.snapshot.size();
        if row >= total_rows || col >= cols {
            return Err(Error::InvalidValue);
        }
        self.track_position(ffi::POINT_TAG_SCREEN, row, col)
    }

    fn track_position(
        &self,
        tag: ffi::PointTag,
        row: usize,
        col: u16,
    ) -> Result<TrackedGridRef, Error> {
        let row = u32::try_from(row).map_err(|_| Error::LimitExceeded)?;
        let point = ffi::Point::coordinate(tag, col, row);
        self.terminal.track_grid_ref(point)
    }

    /// Inspect the submitted B..C range at C, before command output can
    /// overwrite it. The tracked start follows wraps, scrolling and reflow.
    fn nonblank_submission(
        &self,
        start: &TrackedGridRef,
        end: (usize, u16),
        history: usize,
    ) -> Result<bool, Error> {
        let Some(start) = start.screen_position()? else {
            return Ok(false);
        };
        if start >= end || start.0 < history.saturating_sub(self.scrollback_capacity) {
            return Ok(false);
        }
        let (_, cols) = self.snapshot.size();
        for row in start.0..=end.0 {
            let first = if row == start.0 { start.1 } else { 0 };
            let last = if row == end.0 { end.1 } else { cols };
            for col in first..last {
                let text = if row < history {
                    let reference = terminal_grid_ref(
                        &self.terminal,
                        ffi::POINT_TAG_HISTORY,
                        col,
                        u32::try_from(row).map_err(|_| Error::LimitExceeded)?,
                    )?;
                    grid_ref_grapheme(&reference)?
                } else {
                    Cow::Borrowed(
                        self.snapshot.rows[row - history].cells[usize::from(col)].contents(),
                    )
                };
                if !text.trim().is_empty() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn observe_shell_phase(
        &mut self,
        kind: SemanticKindSnapshot,
        position: (usize, u16),
        history: usize,
    ) -> Result<(), Error> {
        use SemanticKindSnapshot as Mark;
        use ShellPhase as Phase;
        if self.snapshot.alternate_screen {
            return Ok(());
        }
        let previous = std::mem::take(&mut self.stream_observer.shell_phase);
        self.stream_observer.shell_phase = match (previous, kind) {
            (Phase::Finished, Mark::PromptStart) => Phase::ReturningPrompt,
            (phase, Mark::InputStart) => {
                if matches!(phase, Phase::Finished | Phase::ReturningPrompt) {
                    self.stream_observer
                        .program_status_updates
                        .push(ProgramStatusUpdate::ShellReady);
                }
                Phase::Editing(self.track_screen_position(position.0, position.1)?)
            }
            (Phase::Editing(start), Mark::CommandStart)
                if self.nonblank_submission(&start, position, history)? =>
            {
                Phase::Running
            }
            (Phase::Running, Mark::CommandFinished { .. }) => Phase::Finished,
            _ => Phase::Unknown,
        };
        Ok(())
    }

    fn anchor_semantic_events(&mut self, previous_scrollback_extent: usize) -> Result<(), Error> {
        let events = self.stream_observer.take_semantic_events();
        if events.is_empty() {
            return Ok(());
        }
        let alternate_screen = self.snapshot.alternate_screen;
        let active_row = usize::from(self.snapshot.cursor.row);
        // Ghostty's screen coordinate space omits unwritten active rows. Just
        // after scrolling at the logical history cap, an OSC marker can
        // therefore observe a shorter extent until text materializes the
        // blank cursor row. Preserve the already-full logical window while
        // Ghostty still reports history; a real history clear reports zero.
        let logical_scrollback_extent = if previous_scrollback_extent == self.scrollback_capacity
            && !self.stream_observer.history_cleared
        {
            self.scrollback_capacity
        } else {
            self.snapshot.scrollback_extent
        };
        let logical_row = logical_scrollback_extent.saturating_add(active_row);
        let col = self.snapshot.cursor.col;
        for &kind in &events {
            let actual_history = self.actual_scrollback_extent()?;
            let physical_anchor_row = actual_history.saturating_add(active_row);
            self.observe_shell_phase(kind, (physical_anchor_row, col), actual_history)?;
            let reference = self.track_screen_position(physical_anchor_row, col)?;
            let (physical_row, _) = reference.screen_position()?.ok_or(Error::NoValue)?;
            let origin = actual_history.saturating_sub(self.scrollback_capacity);
            let observed_logical_row = physical_row.saturating_sub(origin);
            self.semantic_marks.push(TrackedSemanticMark {
                kind,
                reference,
                alternate_screen,
                last_position: (logical_row, col),
                row_offset: signed_offset(logical_row, observed_logical_row)?,
            });
        }
        Ok(())
    }

    fn refresh_semantic_marks(&mut self) -> Result<(), Error> {
        let current_alternate = self.snapshot.alternate_screen;
        let actual_history = self.actual_scrollback_extent()?;
        let origin = actual_history.saturating_sub(self.scrollback_capacity);
        let logical_rows = self
            .snapshot
            .scrollback_extent
            .saturating_add(self.snapshot.rows.len());
        let mut retained = Vec::with_capacity(self.semantic_marks.len());
        let mut normalized = Vec::with_capacity(self.semantic_marks.len());
        for mut mark in self.semantic_marks.drain(..) {
            let Some((physical_row, col)) = mark.reference.screen_position()? else {
                continue;
            };
            if mark.alternate_screen != current_alternate {
                normalized.push(SemanticMarkSnapshot {
                    kind: mark.kind,
                    row: mark.last_position.0,
                    col: mark.last_position.1,
                    alternate_screen: mark.alternate_screen,
                });
                retained.push(mark);
                continue;
            }
            if physical_row < origin {
                continue;
            }
            let Some(row) = apply_signed_offset(physical_row - origin, mark.row_offset) else {
                continue;
            };
            if row >= logical_rows {
                continue;
            }
            normalized.push(SemanticMarkSnapshot {
                kind: mark.kind,
                row,
                col,
                alternate_screen: mark.alternate_screen,
            });
            mark.last_position = (row, col);
            retained.push(mark);
        }
        self.semantic_marks = retained;
        self.snapshot.semantic_marks = normalized;
        Ok(())
    }

    fn recalibrate_new_semantic_marks(&mut self, start: usize) -> Result<(), Error> {
        if start >= self.semantic_marks.len() {
            return Ok(());
        }
        let actual_history = self.actual_scrollback_extent()?;
        let origin = actual_history.saturating_sub(self.scrollback_capacity);
        for mark in &mut self.semantic_marks[start..] {
            let Some((physical_row, _)) = mark.reference.screen_position()? else {
                continue;
            };
            if physical_row < origin {
                continue;
            }
            mark.row_offset = signed_offset(mark.last_position.0, physical_row - origin)?;
        }
        Ok(())
    }

    fn refresh_snapshot(&mut self) -> Result<RenderDamageSnapshot, Error> {
        self.render_state.update(&self.terminal)?;

        let global_dirty = render_query::<ffi::RenderStateDirty>(
            &self.render_state,
            ffi::RENDER_STATE_DATA_DIRTY,
        )?;
        let rows = render_query::<u16>(&self.render_state, ffi::RENDER_STATE_DATA_ROWS)?;
        let cols = render_query::<u16>(&self.render_state, ffi::RENDER_STATE_DATA_COLS)?;
        let mut iterator = self.row_iterator.as_ptr();
        render_query_into(
            &self.render_state,
            ffi::RENDER_STATE_DATA_ROW_ITERATOR,
            &mut iterator,
        )?;
        if iterator != self.row_iterator.as_ptr() {
            return Err(Error::InvalidValue);
        }

        let mut can_reuse_rows = global_dirty != ffi::RENDER_STATE_DIRTY_FULL
            && self.snapshot.rows.len() == usize::from(rows)
            && self
                .snapshot
                .rows
                .iter()
                .all(|row| row.cells.len() == usize::from(cols));
        let mut pool = std::mem::take(&mut self.plain_row_pool);
        pool.prepare(usize::from(rows), usize::from(cols));
        let mut normalized_rows = Vec::with_capacity(usize::from(rows));
        let mut replacement_rows = Vec::new();
        let mut dirty_ranges = Vec::new();
        for row in 0..rows {
            if !self.row_iterator.next() {
                return Err(Error::NoValue);
            }
            let dirty =
                row_iterator_query::<bool>(&self.row_iterator, ffi::RENDER_STATE_ROW_DATA_DIRTY)?;
            if dirty {
                append_dirty_row(&mut dirty_ranges, row);
            }
            let index = usize::from(row);
            if can_reuse_rows {
                if dirty {
                    let snapshot_row = self.read_viewport_row(row, cols, &mut pool)?;
                    replacement_rows.push((index, snapshot_row));
                }
            } else {
                let snapshot_row = self.read_viewport_row(row, cols, &mut pool)?;
                normalized_rows.push(snapshot_row);
            }
            self.row_iterator.set_dirty(false)?;
        }
        // Detect an ABI or iteration contract change rather than silently
        // truncating a viewport.
        if self.row_iterator.next() {
            return Err(Error::InvalidValue);
        }
        if global_dirty == ffi::RENDER_STATE_DIRTY_PARTIAL && dirty_ranges.is_empty() {
            // A partial frame without row flags violates Ghostty's two-layer
            // contract. Re-read the full viewport so the safe full-damage
            // interpretation below also has an authoritative snapshot.
            let mut iterator = self.row_iterator.as_ptr();
            render_query_into(
                &self.render_state,
                ffi::RENDER_STATE_DATA_ROW_ITERATOR,
                &mut iterator,
            )?;
            if iterator != self.row_iterator.as_ptr() {
                return Err(Error::InvalidValue);
            }
            can_reuse_rows = false;
            normalized_rows.clear();
            for row in 0..rows {
                if !self.row_iterator.next() {
                    return Err(Error::NoValue);
                }
                let snapshot_row = self.read_viewport_row(row, cols, &mut pool)?;
                normalized_rows.push(snapshot_row);
            }
            if self.row_iterator.next() {
                return Err(Error::InvalidValue);
            }
        }
        self.plain_row_pool = pool;
        if can_reuse_rows {
            normalized_rows = Arc::unwrap_or_clone(std::mem::take(&mut self.snapshot.rows));
            for (row, replacement) in replacement_rows {
                normalized_rows[row] = replacement;
            }
        }
        self.render_state.set_dirty(ffi::RENDER_STATE_DIRTY_FALSE)?;

        let screen = terminal_query::<ffi::TerminalScreen>(
            &self.terminal,
            ffi::TERMINAL_DATA_ACTIVE_SCREEN,
        )?;
        let alternate_screen = match screen {
            ffi::TERMINAL_SCREEN_PRIMARY => false,
            ffi::TERMINAL_SCREEN_ALTERNATE => true,
            _ => return Err(Error::InvalidValue),
        };
        let title = terminal_string(&self.terminal, ffi::TERMINAL_DATA_TITLE)?.or_else(|| {
            // Preserve an explicit OSC title clear, which the native query
            // represents the same way as a terminal that never had a title.
            self.snapshot
                .title
                .as_ref()
                .filter(|title| title.is_empty())
                .cloned()
        });
        let working_directory = terminal_string(&self.terminal, ffi::TERMINAL_DATA_PWD)?;
        let actual_scrollback_extent = self.actual_scrollback_extent()?;
        let scrollback_extent = actual_scrollback_extent.min(self.scrollback_capacity);
        if !alternate_screen {
            self.refresh_primary_history_lineage(
                actual_scrollback_extent,
                scrollback_extent,
                usize::from(rows),
            )?;
        }
        self.snapshot = TerminalSnapshot {
            rows: Arc::new(normalized_rows),
            scrollback: Vec::new(),
            cursor: CursorSnapshot {
                row: terminal_query(&self.terminal, ffi::TERMINAL_DATA_CURSOR_Y)?,
                col: terminal_query(&self.terminal, ffi::TERMINAL_DATA_CURSOR_X)?,
                visible: terminal_query(&self.terminal, ffi::TERMINAL_DATA_CURSOR_VISIBLE)?,
                shape: match render_query::<ffi::RenderCursorVisualStyle>(
                    &self.render_state,
                    ffi::RENDER_STATE_DATA_CURSOR_VISUAL_STYLE,
                )? {
                    ffi::RENDER_CURSOR_VISUAL_STYLE_BAR => CursorShapeSnapshot::Bar,
                    ffi::RENDER_CURSOR_VISUAL_STYLE_BLOCK => CursorShapeSnapshot::Block,
                    ffi::RENDER_CURSOR_VISUAL_STYLE_UNDERLINE => CursorShapeSnapshot::Underline,
                    ffi::RENDER_CURSOR_VISUAL_STYLE_BLOCK_HOLLOW => {
                        CursorShapeSnapshot::BlockHollow
                    }
                    _ => return Err(Error::InvalidValue),
                },
            },
            width_px: terminal_query(&self.terminal, ffi::TERMINAL_DATA_WIDTH_PX)?,
            height_px: terminal_query(&self.terminal, ffi::TERMINAL_DATA_HEIGHT_PX)?,
            alternate_screen,
            modes: read_modes(&self.terminal)?,
            title,
            working_directory,
            progress: self.effect_sink.progress,
            history_origin: self.primary_history_origin,
            scrollback_extent,
            semantic_marks: Vec::new(),
        };
        match global_dirty {
            ffi::RENDER_STATE_DIRTY_FULL => Ok(RenderDamageSnapshot::Full),
            ffi::RENDER_STATE_DIRTY_PARTIAL if dirty_ranges.is_empty() => {
                // A partial frame without row flags violates Ghostty's
                // two-layer contract. Full damage is the safe interpretation.
                Ok(RenderDamageSnapshot::Full)
            }
            ffi::RENDER_STATE_DIRTY_PARTIAL | ffi::RENDER_STATE_DIRTY_FALSE
                if !dirty_ranges.is_empty() =>
            {
                Ok(RenderDamageSnapshot::Rows(dirty_ranges))
            }
            ffi::RENDER_STATE_DIRTY_FALSE => Ok(RenderDamageSnapshot::None),
            _ => Err(Error::InvalidValue),
        }
    }

    /// Reads the viewport row under the row iterator.
    ///
    /// When Ghostty's row flags rule out styling, grapheme clusters, and
    /// hyperlinks, every cell is fully described by its raw value. Such a row
    /// reuses the decoded cells of an identical raw row from the previous
    /// refresh, or is decoded from the raw values alone. Every other row, and
    /// any raw value this path does not recognize, uses the general reader.
    fn read_viewport_row(
        &mut self,
        row: u16,
        cols: u16,
        pool: &mut PlainRowPool,
    ) -> Result<RowSnapshot, Error> {
        let raw_row =
            row_iterator_query::<ffi::Row>(&self.row_iterator, ffi::RENDER_STATE_ROW_DATA_RAW)?;
        #[cfg(test)]
        if self.force_general_row_reads {
            return self.read_row_from_raw(row, cols, raw_row);
        }
        // The hyperlink flag may report false positives, which only send a
        // row to the general reader.
        let index = usize::from(row);
        if row_query::<bool>(raw_row, ffi::ROW_DATA_GRAPHEME)?
            || row_query::<bool>(raw_row, ffi::ROW_DATA_HYPERLINK)?
        {
            pool.clear(index);
            return self.read_row_from_raw(row, cols, raw_row);
        }
        // A styled row's cells also depend on each cell's resolved style. The
        // flag may report false positives, which only cost the style reads.
        let styled = row_query::<bool>(raw_row, ffi::ROW_DATA_STYLED)?;
        let wrapped = row_query::<bool>(raw_row, ffi::ROW_DATA_WRAP)?;
        let Some(raw) = self.render_state.cells_raw(&self.row_iterator, cols)? else {
            pool.clear(index);
            return self.read_row_from_raw(row, cols, raw_row);
        };
        let cells = if styled {
            let Some(cells) = Self::read_styled_row_cells(
                &self.row_iterator,
                &mut self.row_cells,
                raw,
                index,
                pool,
                #[cfg(test)]
                &mut self.snapshot_row_decodes,
            )?
            else {
                pool.clear(index);
                return self.read_row_from_raw(row, cols, raw_row);
            };
            cells
        } else {
            let cells = if let Some(previous) = pool.find_plain(index, raw) {
                previous
            } else {
                // The row previously at this position usually differs in only
                // a few columns (an edited line), and an identical raw cell in
                // a plain row decodes identically.
                let Some(cells) = decode_plain_cells(raw, pool.plain_entry(index))? else {
                    pool.clear(index);
                    return self.read_row_from_raw(row, cols, raw_row);
                };
                #[cfg(test)]
                {
                    self.snapshot_row_decodes = self.snapshot_row_decodes.saturating_add(1);
                }
                Arc::new(cells)
            };
            pool.set(index, raw, None, Arc::clone(&cells));
            cells
        };
        #[cfg(test)]
        {
            self.snapshot_row_reads = self.snapshot_row_reads.saturating_add(1);
        }
        Ok(RowSnapshot { cells, wrapped })
    }

    /// Reads a styled row's cells, which also depend on each cell's resolved
    /// style. Returns `None` for any value the general reader must handle.
    fn read_styled_row_cells(
        row_iterator: &RowIteratorHandle,
        row_cells: &mut RowCellsHandle,
        raw: &[ffi::Cell],
        index: usize,
        pool: &mut PlainRowPool,
        #[cfg(test)] snapshot_row_decodes: &mut usize,
    ) -> Result<Option<Arc<Vec<CellSnapshot>>>, Error> {
        let mut cells = row_cells.as_ptr();
        row_iterator_query_into(row_iterator, ffi::RENDER_STATE_ROW_DATA_CELLS, &mut cells)?;
        if cells != row_cells.as_ptr() {
            return Err(Error::InvalidValue);
        }
        let mut styles = std::mem::take(&mut pool.scratch_styles);
        styles.clear();
        for _ in raw {
            if !row_cells.next() {
                return Err(Error::NoValue);
            }
            styles.push(normalize_style(row_cell_style(row_cells)?)?);
        }
        let cells = if let Some(previous) = pool.find_styled(index, raw, &styles) {
            Some(previous)
        } else {
            let decoded = decode_styled_cells(raw, &styles, pool.styled_entry(index))?;
            #[cfg(test)]
            if decoded.is_some() {
                *snapshot_row_decodes = snapshot_row_decodes.saturating_add(1);
            }
            decoded.map(Arc::new)
        };
        if let Some(cells) = &cells {
            pool.set(index, raw, Some(&styles), Arc::clone(cells));
        }
        pool.scratch_styles = styles;
        Ok(cells)
    }

    fn read_row_from_raw(
        &mut self,
        row: u16,
        cols: u16,
        raw_row: ffi::Row,
    ) -> Result<RowSnapshot, Error> {
        #[cfg(test)]
        {
            self.snapshot_row_reads = self.snapshot_row_reads.saturating_add(1);
            self.snapshot_row_decodes = self.snapshot_row_decodes.saturating_add(1);
        }
        let wrapped = row_query::<bool>(raw_row, ffi::ROW_DATA_WRAP)?;
        let mut cells = self.row_cells.as_ptr();
        row_iterator_query_into(
            &self.row_iterator,
            ffi::RENDER_STATE_ROW_DATA_CELLS,
            &mut cells,
        )?;
        if cells != self.row_cells.as_ptr() {
            return Err(Error::InvalidValue);
        }

        let mut normalized_cells = Vec::with_capacity(usize::from(cols));
        for col in 0..cols {
            if !self.row_cells.next() {
                return Err(Error::NoValue);
            }
            normalized_cells.push(self.read_cell(row, col)?);
        }
        if self.row_cells.next() {
            return Err(Error::InvalidValue);
        }
        Ok(RowSnapshot {
            cells: Arc::new(normalized_cells),
            wrapped,
        })
    }

    fn read_cell(&self, row: u16, col: u16) -> Result<CellSnapshot, Error> {
        let raw_cell =
            row_cells_query::<ffi::Cell>(&self.row_cells, ffi::RENDER_STATE_ROW_CELLS_DATA_RAW)?;
        let wide = cell_query::<ffi::CellWide>(raw_cell, ffi::CELL_DATA_WIDE)?;
        let (width, continuation) = match wide {
            ffi::CELL_WIDE_NARROW => (1, false),
            ffi::CELL_WIDE_WIDE => (2, false),
            ffi::CELL_WIDE_SPACER_TAIL => (0, true),
            ffi::CELL_WIDE_SPACER_HEAD => (0, true),
            _ => return Err(Error::InvalidValue),
        };
        Ok(CellSnapshot {
            grapheme: row_cell_grapheme(&self.row_cells)?,
            width,
            continuation,
            style: normalize_cell_style(raw_cell, row_cell_style(&self.row_cells)?)?,
            hyperlink: if cell_query(raw_cell, ffi::CELL_DATA_HAS_HYPERLINK)? {
                let reference = terminal_grid_ref(
                    &self.terminal,
                    ffi::POINT_TAG_VIEWPORT,
                    col,
                    u32::from(row),
                )?;
                crate::handles::grid_ref_hyperlink(&reference)?
            } else {
                None
            },
        })
    }

    fn actual_scrollback_extent(&self) -> Result<usize, Error> {
        terminal_query(&self.terminal, ffi::TERMINAL_DATA_SCROLLBACK_ROWS)
    }

    fn refresh_primary_history_lineage(
        &mut self,
        actual_history: usize,
        logical_history: usize,
        visible_rows: usize,
    ) -> Result<(), Error> {
        let physical_window_origin = actual_history.saturating_sub(logical_history);
        if let Some(anchor) = self.primary_history_anchor.take() {
            let candidate = anchor
                .reference
                .screen_position()?
                .and_then(|(physical_row, _)| {
                    if physical_row >= physical_window_origin {
                        anchor
                            .absolute_row
                            .checked_sub(physical_row - physical_window_origin)
                    } else {
                        anchor
                            .absolute_row
                            .checked_add(physical_window_origin - physical_row)
                    }
                });
            if let Some(candidate) =
                candidate.filter(|candidate| *candidate >= self.primary_history_origin)
            {
                self.primary_history_origin = candidate;
            } else {
                // A missing or non-monotonic boundary cannot map the old
                // model exactly (notably after reset/reflow). Start a disjoint
                // monotonic interval; consumers can safely clamp or discard
                // every position from the previous interval.
                self.primary_history_origin = self
                    .primary_history_origin
                    .max(self.primary_history_high_water);
            }
        }

        self.primary_history_high_water = self.primary_history_high_water.max(
            self.primary_history_origin
                .saturating_add(logical_history)
                .saturating_add(visible_rows),
        );
        let reference = self.track_position(ffi::POINT_TAG_VIEWPORT, 0, 0)?;
        self.primary_history_anchor = Some(HistoryLineageAnchor {
            reference,
            absolute_row: self.primary_history_origin.saturating_add(logical_history),
        });
        Ok(())
    }

    /// Reads one history row. Like the viewport reader, a row whose flags
    /// rule out styling, grapheme clusters, and hyperlinks is decoded from its
    /// raw cell values; any other row uses the general cell reader.
    fn read_grid_row(
        &self,
        row: usize,
        cols: u16,
        raw: &mut Vec<ffi::Cell>,
    ) -> Result<RowSnapshot, Error> {
        #[cfg(test)]
        self.history_row_reads
            .set(self.history_row_reads.get().saturating_add(1));
        let row = u32::try_from(row).map_err(|_| Error::LimitExceeded)?;
        let row_reference = terminal_grid_ref(&self.terminal, ffi::POINT_TAG_HISTORY, 0, row)?;
        let raw_row = grid_ref_query_row(&row_reference)?;
        let wrapped = row_query::<bool>(raw_row, ffi::ROW_DATA_WRAP)?;
        #[cfg(test)]
        let plain_path = !self.force_general_row_reads;
        #[cfg(not(test))]
        let plain_path = true;
        if plain_path
            && !row_query::<bool>(raw_row, ffi::ROW_DATA_STYLED)?
            && !row_query::<bool>(raw_row, ffi::ROW_DATA_GRAPHEME)?
            && !row_query::<bool>(raw_row, ffi::ROW_DATA_HYPERLINK)?
        {
            raw.clear();
            for col in 0..cols {
                let reference =
                    terminal_grid_ref(&self.terminal, ffi::POINT_TAG_HISTORY, col, row)?;
                raw.push(crate::handles::grid_ref_query_cell(&reference)?);
            }
            if let Some(cells) = decode_plain_cells(raw, None)? {
                return Ok(RowSnapshot {
                    cells: Arc::new(cells),
                    wrapped,
                });
            }
        }
        let mut cells = Vec::with_capacity(usize::from(cols));
        for col in 0..cols {
            let reference = terminal_grid_ref(&self.terminal, ffi::POINT_TAG_HISTORY, col, row)?;
            cells.push(read_grid_cell(&reference)?);
        }
        Ok(RowSnapshot {
            cells: Arc::new(cells),
            wrapped,
        })
    }
}

fn stable_digest(bytes: &[u8]) -> u64 {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    digest
}

fn signed_offset(expected: usize, observed: usize) -> Result<isize, Error> {
    if expected >= observed {
        isize::try_from(expected - observed).map_err(|_| Error::LimitExceeded)
    } else {
        isize::try_from(observed - expected)
            .map(|offset| -offset)
            .map_err(|_| Error::LimitExceeded)
    }
}

fn apply_signed_offset(value: usize, offset: isize) -> Option<usize> {
    if offset >= 0 {
        value.checked_add(offset as usize)
    } else {
        value.checked_sub(offset.unsigned_abs())
    }
}
