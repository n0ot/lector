use super::{Result, ScreenReader};
use crate::{
    terminal::trim_linked_text,
    view::{AccessibleDocumentComparison, View},
};
use similar::{Algorithm, ChangeTag, TextDiff};
use std::{ops::Range, sync::Arc};

#[derive(Default)]
pub(super) struct AutoReadBuffers {
    diff_text: String,
    graphemes: String,
    live_text: String,
    printed_text: String,
    cursor_line: String,
    interface_state: String,
    interface_state_candidate: String,
    interface_region: String,
    interface_region_links: Vec<Range<usize>>,
    lcs: Vec<usize>,
}

impl AutoReadBuffers {
    pub(super) fn rows_untrimmed_text_equal(
        &mut self,
        current: &crate::terminal::Row,
        previous: &crate::terminal::Row,
    ) -> bool {
        self.live_text.clear();
        self.printed_text.clear();
        current.append_contents_to(&mut self.live_text);
        previous.append_contents_to(&mut self.printed_text);
        self.live_text == self.printed_text
    }

    pub(super) fn take_screen_scratch(&mut self) -> (String, String) {
        (
            std::mem::take(&mut self.interface_state),
            std::mem::take(&mut self.interface_state_candidate),
        )
    }

    pub(super) fn restore_screen_scratch(&mut self, prev: String, curr: String) {
        self.interface_state = prev;
        self.interface_state_candidate = curr;
    }

    pub(super) fn snapshot_contents_differ(
        &mut self,
        current: &crate::terminal::TerminalSnapshot,
        previous: &crate::terminal::TerminalSnapshot,
    ) -> bool {
        current.contents_into(&mut self.live_text);
        previous.contents_into(&mut self.printed_text);
        self.live_text != self.printed_text
    }

    #[cfg(test)]
    pub(super) fn lcs_capacity(&self) -> usize {
        self.lcs.capacity()
    }
}

struct AutoReadBuffersGuard<'a> {
    reader: &'a mut ScreenReader,
    buffers: AutoReadBuffers,
}

impl<'a> AutoReadBuffersGuard<'a> {
    fn new(reader: &'a mut ScreenReader) -> Self {
        let buffers = std::mem::take(&mut reader.auto_read_buffers);
        Self { reader, buffers }
    }

    fn parts(&mut self) -> (&mut ScreenReader, &mut AutoReadBuffers) {
        (self.reader, &mut self.buffers)
    }
}

impl Drop for AutoReadBuffersGuard<'_> {
    fn drop(&mut self) {
        self.reader.auto_read_buffers = std::mem::take(&mut self.buffers);
    }
}

struct AutoReadContext {
    prefer_cursor: bool,
    cursor_moves: usize,
    line_feed_boundaries: usize,
    cursor_operations_after_last_line_feed: usize,
    scrolled: bool,
    structural_repaint: bool,
    compare_document: bool,
    prev_cursor: (u16, u16),
    cursor: (u16, u16),
    cursor_changed: bool,
    cursor_shape_changed: bool,
    columns: usize,
}

impl AutoReadContext {
    fn new(
        view: &View,
        document_comparison: AccessibleDocumentComparison,
        prefer_cursor: bool,
    ) -> Self {
        let update = view.accessibility_update_summary();
        let scrolled = update.scroll_operations > 0;
        // A history-only lineage gap does not invalidate fixed visible-grid
        // coordinates. It merely makes the retained-document comparison
        // unavailable, so fall back to an explicit visible-grid diff.
        let compare_document = document_comparison
            == AccessibleDocumentComparison::CompleteDocument
            && view.accessibility_document_changed();
        let prev_cursor = view.prev_screen().cursor_position();
        let cursor = view.screen().cursor_position();
        Self {
            prefer_cursor,
            cursor_moves: update.cursor_operations,
            line_feed_boundaries: update.line_feed_boundaries,
            cursor_operations_after_last_line_feed: update.cursor_operations_after_last_line_feed,
            scrolled,
            structural_repaint: update.output_report_structural && !scrolled,
            compare_document,
            prev_cursor,
            cursor,
            cursor_changed: cursor != prev_cursor,
            cursor_shape_changed: view.prev_screen().cursor.shape != view.screen().cursor.shape,
            columns: usize::from(view.screen().size().1.max(1)),
        }
    }

    fn cursor_row(&self) -> usize {
        usize::from(self.cursor.0)
    }

    fn prev_cursor_row(&self) -> usize {
        usize::from(self.prev_cursor.0)
    }
}

struct SnapshotDiffContext<'a> {
    old_text: &'a str,
    new_text: &'a str,
    cursor_row_changed: bool,
    prev_cursor_row_changed: bool,
    single_changed_row: Option<u16>,
    changed_row_count: usize,
    interface_repaint: bool,
    transcript_growth_repaint: bool,
    pending_key_echo: bool,
    input_echo_row: Option<u16>,
    unpainted_echo_candidate: bool,
    cursor_row_inline_edit: bool,
}

impl<'a> SnapshotDiffContext<'a> {
    fn new(
        reader: &ScreenReader,
        ctx: &AutoReadContext,
        old_text: &'a str,
        new_text: &'a str,
        prev_hashes: &[u64],
        curr_hashes: &[u64],
    ) -> Self {
        let cursor_row = ctx.cursor_row();
        let cursor_row_changed = prev_hashes
            .get(cursor_row)
            .zip(curr_hashes.get(cursor_row))
            .is_some_and(|(prev, curr)| prev != curr);
        let prev_cursor_row = ctx.prev_cursor_row();
        let prev_cursor_row_changed = prev_hashes
            .get(prev_cursor_row)
            .zip(curr_hashes.get(prev_cursor_row))
            .is_some_and(|(prev, curr)| prev != curr);
        let (single_changed_row, changed_row_count) = if prev_hashes.len() == curr_hashes.len() {
            // Presentation backpressure can deliberately discard renderer
            // damage hints while retaining exact before/after snapshots. The
            // snapshots are authoritative for accessibility: restricting this
            // count to `changed_rows` made a full-screen redraw look like zero
            // changed rows whenever those optional hints were unavailable.
            let mut changed_rows = prev_hashes
                .iter()
                .zip(curr_hashes)
                .enumerate()
                .filter_map(|(row, (prev, curr))| (prev != curr).then_some(row as u16));
            let first = changed_rows.next();
            let count = first.is_some() as usize + changed_rows.count();
            match (first, count) {
                (Some(row), 1) => (Some(row), 1),
                _ => (None, count),
            }
        } else {
            (None, usize::MAX)
        };
        let multiple_changed_rows = changed_row_count > 1;
        let interface_repaint = ctx.structural_repaint
            && ((ctx.line_feed_boundaries == 0
                && (ctx.prefer_cursor || multiple_changed_rows || ctx.cursor_shape_changed))
                || (ctx.line_feed_boundaries > 0
                    && ctx.cursor_operations_after_last_line_feed > 0));
        let transcript_growth_repaint = interface_repaint
            && has_inserted_transcript_lines(old_text, new_text, prev_cursor_row.min(cursor_row));
        let pending_key_echo = reader.has_pending_key_echo();
        let pending_key_echo_count = reader.pending_key_echo.len();
        let cursor_advanced = ctx.cursor.0 > ctx.prev_cursor.0
            || (ctx.cursor.0 == ctx.prev_cursor.0 && ctx.cursor.1 > ctx.prev_cursor.1);
        let previous_cursor_offset = usize::from(ctx.prev_cursor.0)
            .saturating_mul(ctx.columns)
            .saturating_add(usize::from(ctx.prev_cursor.1));
        let cursor_offset = usize::from(ctx.cursor.0)
            .saturating_mul(ctx.columns)
            .saturating_add(usize::from(ctx.cursor.1));
        let cursor_matches_initial_echo = cursor_offset >= previous_cursor_offset
            && cursor_offset - previous_cursor_offset <= pending_key_echo_count;
        let input_echo_row = if ctx.prefer_cursor
            && pending_key_echo
            && !ctx.scrolled
            && multiple_changed_rows
            && (reader.key_echo_stream_active || cursor_matches_initial_echo)
        {
            if cursor_row_changed {
                Some(ctx.cursor.0)
            } else if ctx.cursor.0 > ctx.prev_cursor.0 && prev_cursor_row_changed {
                // Autowrap leaves the application cursor on the following
                // blank row. The printable cell was committed on the row the
                // cursor just left, so compare that row for exact echo.
                Some(ctx.prev_cursor.0)
            } else {
                None
            }
        } else {
            None
        };
        let unpainted_echo_candidate = ctx.prefer_cursor
            && pending_key_echo
            && reader.key_echo_stream_active
            && !ctx.scrolled
            && cursor_advanced
            && !cursor_row_changed
            && !prev_cursor_row_changed;
        let cursor_row_inline_edit = ctx.prefer_cursor
            && ctx.cursor_changed
            && !ctx.scrolled
            && ctx.cursor.0 == ctx.prev_cursor.0
            && ctx.cursor.1 > ctx.prev_cursor.1
            && cursor_row_changed
            && multiple_changed_rows;

        Self {
            old_text,
            new_text,
            cursor_row_changed,
            prev_cursor_row_changed,
            single_changed_row,
            changed_row_count,
            interface_repaint,
            transcript_growth_repaint,
            pending_key_echo,
            input_echo_row,
            unpainted_echo_candidate,
            cursor_row_inline_edit,
        }
    }

    fn input_echo_cursor_row(&self) -> bool {
        self.input_echo_row.is_some()
    }

    fn prefer_inline_cursor_row(&self) -> bool {
        self.input_echo_cursor_row() || self.cursor_row_inline_edit
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DiffState {
    NoChanges,
    OneDeletion,
    Single,
    Multi,
}

impl ScreenReader {
    pub fn auto_read(&mut self, view: &mut View) -> Result<bool> {
        self.auto_read_impl(view, false)
    }

    pub(crate) fn auto_read_after_input(&mut self, view: &mut View) -> Result<bool> {
        self.auto_read_impl(view, true)
    }

    fn auto_read_impl(&mut self, view: &mut View, prefer_cursor: bool) -> Result<bool> {
        let document_comparison = view.prepare_accessible_document_comparison();
        // Context activation can request automatic reading independently of
        // ordinary output handling. Consume its comparison boundary even when
        // speech is disabled, but never let that path bypass the user's setting
        // or an active reader's suppression of automatic speech.
        if !self.auto_read_enabled() {
            return Ok(false);
        }
        if document_comparison == AccessibleDocumentComparison::Reintroduce {
            return self.speak_application_screen(view);
        }

        // Text entry can move an editor's application cursor between wrapped
        // rows or onto a command line. Classify the pending echo before
        // reporting that physical layout change as indentation. The queued
        // text can still be awaiting its receipt when Enter is the newest key.
        if !(prefer_cursor && (self.has_pending_key_echo() || self.key_echo_stream_active)) {
            self.report_application_cursor_indentation_changes(view)?;
        }
        let ctx = AutoReadContext::new(view, document_comparison, prefer_cursor);
        if prefer_cursor && self.read_visual_focus_transfer(view)? {
            return Ok(true);
        }

        let mut guard = AutoReadBuffersGuard::new(self);
        let (reader, buffers) = guard.parts();
        if let Some(handled) = reader.try_read_live_linear_output(view, &ctx, buffers)? {
            return Ok(handled);
        }

        // Everything above this boundary is independently validated live
        // output. Only ambiguous updates which fall through to the snapshot
        // diff may need retained history.
        if ctx.compare_document {
            view.prepare_document_contents_cache();
        }
        view.prepare_full_contents_cache();
        let (old_text, new_text, prev_hashes, curr_hashes) = view.full_contents_from_cache();
        if !ctx.compare_document
            && prev_hashes.len() == curr_hashes.len()
            && prev_hashes == curr_hashes
            && old_text == new_text
        {
            // Full-screen applications often close an acknowledged echo with
            // a second synchronized transaction which only restores modes or
            // cursor shape. Treat that receipt as handled while the validated
            // echo stream is active; falling through to cursor tracking would
            // announce a spurious indentation/layout change.
            return Ok(ctx.prefer_cursor && reader.key_echo_stream_active && !ctx.cursor_changed);
        }

        let snapshot =
            SnapshotDiffContext::new(reader, &ctx, old_text, new_text, prev_hashes, curr_hashes);
        if snapshot.unpainted_echo_candidate {
            // A trailing whitespace cell is visually indistinguishable from
            // the blank cell it replaced, although a full-screen editor may
            // repaint its ruler. Consume an echo only when the actual print
            // report acknowledges it, then retain the other changed text.
            reader.should_suppress_key_echo(&buffers.live_text);
        }
        if let Some(handled) =
            reader.try_read_interface_state_or_region(view, &ctx, &snapshot, buffers)?
        {
            return Ok(handled);
        }
        if let Some(handled) =
            reader.try_read_cursor_row_or_inline_edit(view, &ctx, &snapshot, buffers)?
        {
            return Ok(handled);
        }
        reader.read_document_or_screen_diff(view, &ctx, &snapshot, buffers)
    }

    fn try_read_live_linear_output(
        &mut self,
        view: &mut View,
        ctx: &AutoReadContext,
        buffers: &mut AutoReadBuffers,
    ) -> Result<Option<bool>> {
        let mut printed_links = Vec::new();
        let linear_output_metrics = view
            .accessibility_update_summary()
            .readable_linear_output_text_with_links_into(&mut buffers.live_text, &mut printed_links)
            .map(|report| (report.cursor_operations, report.scroll_operations > 0));
        let linear_output_report = linear_output_metrics.is_some();
        if !linear_output_report {
            view.accessibility_update_summary()
                .printed_text_with_links_into(&mut buffers.live_text, &mut printed_links);
        }
        let linear_output_covers_printed_output = linear_output_report
            && view
                .accessibility_update_summary()
                .readable_linear_output_covers_printed_output();
        // A semantic command-start marker proves that the exact submitted
        // input immediately before it is an echo, not application output. A
        // safe suffix may consume that prefix. No other omitted print text is
        // discardable: it may be ordinary output hidden by a later ambiguity
        // barrier such as a tab.
        let linear_output_omits_only_submitted_input =
            if linear_output_report && !linear_output_covers_printed_output {
                view.accessibility_update_summary()
                    .printed_text_into(&mut buffers.printed_text);
                buffers
                    .printed_text
                    .strip_suffix(&buffers.live_text)
                    .and_then(|prefix| prefix.strip_suffix('\n'))
                    .and_then(|prefix| view.last_submitted_input().filter(|input| input == prefix))
                    .is_some()
            } else {
                false
            };
        let validated_structural_line_report = {
            let update = view.accessibility_update_summary();
            let report = buffers.live_text.trim();
            update.output_report_structural
                && !update.parser_continuation
                && update.screen_before == crate::terminal::ScreenIdentity::Primary
                && update.screen_after == crate::terminal::ScreenIdentity::Primary
                && ctx.cursor_moves == 0
                && !buffers.live_text.contains('\n')
                && !report.is_empty()
                && cursor_logical_line_matches(view, report, &mut buffers.cursor_line)
        };
        let readable_print_report = linear_output_covers_printed_output
            || linear_output_omits_only_submitted_input
            || validated_structural_line_report;
        let (print_cursor_moves, print_scrolled) =
            linear_output_metrics.unwrap_or((ctx.cursor_moves, ctx.scrolled));
        let completed_linear_record = view.accessibility_completes_linear_output_record();
        // A completed blank record is still an authoritative presentation
        // boundary. Consume any matching echo and report it as handled so a
        // recent Enter does not fall through to cursor tracking or a
        // whitespace-only screen diff.
        if completed_linear_record
            && printed_links.is_empty()
            && (linear_output_covers_printed_output || linear_output_omits_only_submitted_input)
            && buffers.live_text.trim().is_empty()
        {
            self.should_suppress_key_echo(&buffers.live_text);
            return Ok(Some(true));
        }

        // Printing a separator into an already-blank cell can advance the
        // application cursor without changing normalized screen contents. It
        // is still an echo acknowledgement and must consume the corresponding
        // queued input character before a later word arrives.
        if !completed_linear_record {
            let presented_contents_unchanged = if ctx.compare_document {
                view.prepare_document_contents_cache();
                let (previous, current, previous_hashes, current_hashes) =
                    view.document_contents_cached();
                previous_hashes == current_hashes && previous == current
            } else {
                // Populate View's reusable full-screen buffers here instead
                // of allocating throwaway normalized strings. A validated LF
                // record does not need a screen diff at all, so it bypasses
                // this whole-screen scan.
                let (previous, current, previous_hashes, current_hashes) =
                    view.full_contents_cached();
                previous_hashes == current_hashes && previous == current
            };
            if presented_contents_unchanged && !(readable_print_report && !printed_links.is_empty())
            {
                let suppressed_echo = self.should_suppress_key_echo(&buffers.live_text);
                return Ok(Some(
                    suppressed_echo
                        || (ctx.prefer_cursor
                            && self.key_echo_stream_active
                            && !ctx.cursor_changed),
                ));
            }
        }

        let mut links: Vec<_> = printed_links
            .into_iter()
            .map(|link| link.start..link.end)
            .collect();
        let text = trim_linked_text(&buffers.live_text, &mut links);
        let has_linked_text = !text.is_empty() || !links.is_empty();
        if readable_print_report
            && (completed_linear_record || print_cursor_moves == 0 || print_scrolled)
        {
            let mut spoken = false;
            // Match against the verbatim print stream. Trimming is a
            // speech concern; dropping spaces here desynchronizes the
            // input acknowledgement queue at every word boundary.
            let suppress_echo = self.should_suppress_key_echo(&buffers.live_text);
            if !suppress_echo
                && has_linked_text
                && let Some(filtered) =
                    self.hook_on_live_read_cow(text, print_cursor_moves, print_scrolled)?
                && (!filtered.is_empty() || (filtered.as_ref() == text && !links.is_empty()))
            {
                if crate::diagnostics::enabled() {
                    crate::diagnostics::event(
                        "screen-reader",
                        "auto-read-progress",
                        &format!("speaking live text bytes={}", filtered.len()),
                    );
                }
                let links = if filtered.as_ref() == text {
                    links.as_slice()
                } else {
                    &[]
                };
                self.speak_with_links(&filtered, links, false)?;
                crate::diagnostics::event(
                    "screen-reader",
                    "auto-read-progress",
                    "finished speaking live text",
                );
                spoken = true;
            }
            if suppress_echo || has_linked_text {
                return Ok(Some(suppress_echo || spoken || has_linked_text));
            }
        }

        Ok(None)
    }

    fn try_read_interface_state_or_region(
        &mut self,
        view: &View,
        ctx: &AutoReadContext,
        snapshot: &SnapshotDiffContext<'_>,
        buffers: &mut AutoReadBuffers,
    ) -> Result<Option<bool>> {
        if snapshot.interface_repaint
            && ctx.cursor_shape_changed
            && !snapshot.cursor_row_changed
            && !snapshot.prev_cursor_row_changed
        {
            // Cursor shape is application-controlled terminal state. When it
            // changes alongside status-only painting, the changed
            // labels describe a real interface-mode transition rather than a
            // typed character at the application cursor. Keep any pending
            // echo intact for a later cursor-row receipt.
            let mut sources = TextSources::new();
            let has_state = collect_interface_state_changes(
                snapshot.old_text,
                snapshot.new_text,
                (ctx.prev_cursor_row(), ctx.cursor_row()),
                &mut buffers.interface_state,
                &mut buffers.interface_state_candidate,
                &mut buffers.lcs,
                &mut sources,
            );
            if has_state {
                let state_links = project_screen_links(view, snapshot.new_text, false, &sources);
                let state_to_speak = self.hook_on_live_read_cow(
                    &buffers.interface_state,
                    ctx.cursor_moves,
                    ctx.scrolled,
                )?;
                if snapshot.pending_key_echo {
                    // The application has visibly acknowledged a mode change
                    // without painting at its cursor. Treat that receipt as
                    // the start of a text-entry echo stream, but retain every
                    // queued character until exact cursor-row evidence
                    // acknowledges it.
                    self.key_echo_stream_active = true;
                }
                if let Some(text) = state_to_speak
                    && !text.is_empty()
                {
                    let links = if text.as_ref() == buffers.interface_state {
                        state_links.as_slice()
                    } else {
                        &[]
                    };
                    self.speak_with_links(&text, links, false)?;
                }
                return Ok(Some(true));
            }
        }
        if snapshot.interface_repaint
            && !snapshot.transcript_growth_repaint
            && !snapshot.input_echo_cursor_row()
            && !snapshot.cursor_row_inline_edit
            && !(snapshot.changed_row_count == 1
                && (snapshot.cursor_row_changed || snapshot.prev_cursor_row_changed))
            && collect_new_interface_region(
                view,
                &mut buffers.interface_region,
                &mut buffers.interface_region_links,
            )
        {
            // Cursor-addressed painting without line boundaries describes an
            // interface frame, not line-oriented command output. A bounded
            // group of rows newly populated from blank space is evidence that
            // a new interface or modal opened, so introduce that region in
            // full. Stable replacement-style redraws are otherwise ordinary
            // diffs; recent input and a stationary cursor cannot prove that
            // their changed text is incidental.
            self.read_new_interface_region_repaint(buffers)?;
            return Ok(Some(true));
        }
        Ok(None)
    }

    fn try_read_cursor_row_or_inline_edit(
        &mut self,
        view: &View,
        ctx: &AutoReadContext,
        snapshot: &SnapshotDiffContext<'_>,
        buffers: &mut AutoReadBuffers,
    ) -> Result<Option<bool>> {
        if !snapshot.prefer_inline_cursor_row() {
            return Ok(None);
        }
        // Keep fine-grained feedback for an inline edit, then append changes
        // from other rows. Their timing alone cannot establish irrelevance.
        let inline_row = usize::from(snapshot.input_echo_row.unwrap_or(ctx.cursor.0));
        let diff_old_text = snapshot
            .old_text
            .split_terminator('\n')
            .nth(inline_row)
            .unwrap_or("");
        let diff_new_text = snapshot
            .new_text
            .split_terminator('\n')
            .nth(inline_row)
            .unwrap_or("");

        let mut sources = TextSources::new();
        collect_auto_read_diff(
            diff_old_text,
            diff_new_text,
            &mut buffers.diff_text,
            &mut buffers.graphemes,
            &mut buffers.lcs,
            &mut sources,
        );

        let input_echo_cursor_row = snapshot.input_echo_cursor_row();
        let suppress_echo = if input_echo_cursor_row {
            self.should_suppress_cursor_row_key_echo(&buffers.diff_text)
        } else {
            self.should_suppress_key_echo(&buffers.diff_text)
        };
        if suppress_echo {
            buffers.diff_text.clear();
            sources.clear();
        }
        if input_echo_cursor_row && !suppress_echo {
            // A failed match provides no evidence of an inline edit. Restore
            // the complete diff, including context for replacement words.
            collect_auto_read_diff(
                snapshot.old_text,
                snapshot.new_text,
                &mut buffers.diff_text,
                &mut buffers.graphemes,
                &mut buffers.lcs,
                &mut sources,
            );
        } else {
            // Exact echo evidence applies only to the edited row. Changes
            // elsewhere may be important even when painted in the same frame.
            for (row, (old, new)) in snapshot
                .old_text
                .split_terminator('\n')
                .zip(snapshot.new_text.split_terminator('\n'))
                .enumerate()
            {
                if row == inline_row || old == new {
                    continue;
                }
                buffers.interface_state_candidate.clear();
                let mut other_sources = TextSources::new();
                collect_inserted_fields(
                    old,
                    new,
                    &mut buffers.interface_state_candidate,
                    &mut buffers.lcs,
                    &mut other_sources,
                );
                if !buffers.interface_state_candidate.is_empty() {
                    if !buffers.diff_text.is_empty() {
                        buffers.diff_text.push('\n');
                    }
                    extend_sources(&mut sources, other_sources, buffers.diff_text.len());
                    buffers
                        .diff_text
                        .push_str(&buffers.interface_state_candidate);
                }
            }
        }

        let original_nonempty = !buffers.diff_text.is_empty();
        self.speak_auto_read_diff(
            view,
            ctx,
            snapshot.new_text,
            false,
            &buffers.diff_text,
            &sources,
        )?;
        Ok(Some(original_nonempty || suppress_echo))
    }

    fn read_document_or_screen_diff(
        &mut self,
        view: &View,
        ctx: &AutoReadContext,
        snapshot: &SnapshotDiffContext<'_>,
        buffers: &mut AutoReadBuffers,
    ) -> Result<bool> {
        let (diff_old_text, diff_new_text) = if ctx.compare_document {
            let (previous, current, _, _) = view.document_contents_cached();
            (previous, current)
        } else {
            (snapshot.old_text, snapshot.new_text)
        };

        let mut sources = TextSources::new();
        let diff_state = collect_auto_read_diff(
            diff_old_text,
            diff_new_text,
            &mut buffers.diff_text,
            &mut buffers.graphemes,
            &mut buffers.lcs,
            &mut sources,
        );

        let cursor_crossed_changed_row = snapshot.single_changed_row.is_some_and(|row| {
            if ctx.cursor.0 > ctx.prev_cursor.0 {
                row >= ctx.prev_cursor.0 && row < ctx.cursor.0
            } else if ctx.cursor.0 < ctx.prev_cursor.0 {
                row <= ctx.prev_cursor.0 && row > ctx.cursor.0
            } else {
                false
            }
        });
        let cursor_on_changed_row = snapshot
            .single_changed_row
            .is_some_and(|row| row == ctx.prev_cursor.0 || row == ctx.cursor.0);
        // Cursor movement does not prove a parallel status update is
        // incidental. Speak that update, then allow destination tracking too.
        let track_destination = ctx.prefer_cursor
            && diff_state == DiffState::Single
            && ctx.cursor_moves > 0
            && !ctx.scrolled
            && ctx.cursor_changed
            && !cursor_on_changed_row
            && !cursor_crossed_changed_row;

        let suppress_echo = self.should_suppress_key_echo(&buffers.diff_text);
        if suppress_echo {
            buffers.diff_text.clear();
            sources.clear();
        }

        let original_nonempty = !buffers.diff_text.is_empty();
        self.speak_auto_read_diff(
            view,
            ctx,
            if ctx.compare_document {
                diff_new_text
            } else {
                snapshot.new_text
            },
            ctx.compare_document,
            &buffers.diff_text,
            &sources,
        )?;
        Ok((original_nonempty || suppress_echo) && !track_destination)
    }

    fn speak_auto_read_diff(
        &mut self,
        view: &View,
        ctx: &AutoReadContext,
        source: &str,
        document: bool,
        diff_text: &str,
        sources: &TextSources<'_>,
    ) -> Result<()> {
        if let Some(text) = self.hook_on_live_read_cow(diff_text, ctx.cursor_moves, ctx.scrolled)?
            && !text.is_empty()
        {
            let links = if text.as_ref() == diff_text {
                project_screen_links(view, source, document, sources)
            } else {
                Vec::new()
            };
            self.speak_with_links(&text, &links, false)?;
        }
        Ok(())
    }

    /// Speak the application cursor's complete soft-wrapped logical line.
    ///
    /// Cursor-addressed interfaces repaint physical rows, but a terminal
    /// autowrap still represents one logical line. Keep this separate from the
    /// ordinary cursor tracker: only a causally matched history response should
    /// widen a physical cursor row into its wrap-connected run.
    pub(crate) fn read_history_navigation_logical_line_repaint(
        &mut self,
        view: &View,
    ) -> Result<bool> {
        // Unlike generic auto-read, an explicit history selection is not a
        // printable key echo. A still-pending typed suffix must not suppress
        // the recalled command which replaced it.
        self.read_application_cursor_logical_line_repaint(view)
    }

    fn read_new_interface_region_repaint(&mut self, buffers: &AutoReadBuffers) -> Result<()> {
        if !self.should_suppress_key_echo(&buffers.interface_region) {
            self.speak_with_links(
                &buffers.interface_region,
                &buffers.interface_region_links,
                false,
            )?;
        }
        Ok(())
    }

    fn read_application_cursor_logical_line_repaint(&mut self, view: &View) -> Result<bool> {
        let update = view.accessibility_update_summary();
        if !update.output_report_structural
            || update.parser_continuation
            || update.scroll_operations > 0
            || update.screen_before != crate::terminal::ScreenIdentity::Primary
            || update.screen_after != crate::terminal::ScreenIdentity::Primary
        {
            return Ok(false);
        }
        let mut guard = AutoReadBuffersGuard::new(self);
        let (reader, buffers) = guard.parts();
        let mut links = crate::terminal::LinkSpans::default();
        if collect_application_cursor_logical_line(view, &mut buffers.cursor_line, &mut links) {
            reader.speak_with_links(&buffers.cursor_line, &links.spans, false)?;
            return Ok(true);
        }
        Ok(false)
    }
}

const MIN_NEW_INTERFACE_POPULATED_ROWS: usize = 2;
const MAX_NEW_INTERFACE_REGION_ROWS: usize = 64;
const MAX_NEW_INTERFACE_REGION_CELLS: usize = 8_192;
const MAX_APPLICATION_CURSOR_LOGICAL_LINE_ROWS: usize = 64;
const MAX_APPLICATION_CURSOR_LOGICAL_LINE_CELLS: usize = 8_192;

fn transcript_lines_before_cursor(text: &str, cursor_row: usize) -> impl Iterator<Item = &str> {
    text.split_terminator('\n')
        .take(cursor_row)
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

/// Full-screen chat clients commonly redraw the whole transcript with the
/// hardware cursor left at a prompt below it. Preserved lines followed by new
/// lines above that cursor distinguish transcript growth from a menu whose
/// labels were replaced in place.
fn has_inserted_transcript_lines(old_text: &str, new_text: &str, cursor_row: usize) -> bool {
    let old_count = transcript_lines_before_cursor(old_text, cursor_row).count();
    let new_count = transcript_lines_before_cursor(new_text, cursor_row).count();
    if old_count == 0 || new_count <= old_count {
        return false;
    }

    let mut old_lines = transcript_lines_before_cursor(old_text, cursor_row).peekable();
    let mut target = old_lines.next();
    let mut matched = 0usize;
    let mut skipped_old_line = false;
    for new_line in transcript_lines_before_cursor(new_text, cursor_row) {
        if target.is_some_and(|old_line| old_line == new_line) {
            matched = matched.saturating_add(1);
            target = old_lines.next();
        } else if !skipped_old_line
            && old_lines
                .peek()
                .is_some_and(|old_line| *old_line == new_line)
        {
            // Permit one transient spinner/status line to disappear while
            // stable earlier context remains in order.
            skipped_old_line = true;
            matched = matched.saturating_add(1);
            old_lines.next();
            target = old_lines.next();
        }
    }
    matched > 0 && old_count.saturating_sub(matched) <= 1
}

fn collect_new_interface_region(
    view: &View,
    out: &mut String,
    links: &mut Vec<Range<usize>>,
) -> bool {
    out.clear();
    links.clear();
    let previous = view.prev_screen();
    let current = view.screen();
    if previous.screen != crate::terminal::ScreenIdentity::Primary
        || current.screen != crate::terminal::ScreenIdentity::Primary
        // A visible application cursor remains the strongest generic anchor
        // for editable/search interfaces. Hidden-cursor frames instead need
        // their newly opened region introduced explicitly.
        || current.cursor.visible
        || previous.geometry != current.geometry
        || previous.scrollback.len() != current.scrollback.len()
        || previous.rows.len() != current.rows.len()
        || Arc::ptr_eq(&previous.rows, &current.rows)
    {
        return false;
    }

    let mut first_changed = None;
    let mut last_changed = 0usize;
    let mut changed_text_rows = 0usize;
    let mut newly_populated_rows = 0usize;
    for (row, (old_row, new_row)) in previous.rows.iter().zip(current.rows.iter()).enumerate() {
        if rows_have_same_text(old_row, new_row) {
            continue;
        }
        first_changed.get_or_insert(row);
        last_changed = row;
        changed_text_rows = changed_text_rows.saturating_add(1);
        if !row_has_visible_non_whitespace(old_row) && row_has_visible_non_whitespace(new_row) {
            newly_populated_rows = newly_populated_rows.saturating_add(1);
        }
    }

    let Some(first_changed) = first_changed else {
        return false;
    };
    let row_count = last_changed.saturating_sub(first_changed).saturating_add(1);
    let cells = row_count.saturating_mul(usize::from(current.size().1));
    if changed_text_rows < 2
        || newly_populated_rows < MIN_NEW_INTERFACE_POPULATED_ROWS
        || row_count > MAX_NEW_INTERFACE_REGION_ROWS
        || cells > MAX_NEW_INTERFACE_REGION_CELLS
    {
        return false;
    }

    let (text, mut spans) = current.contents_with_links(
        first_changed as u16,
        0,
        last_changed as u16,
        current.size().1,
    );
    out.push_str(trim_linked_text(&text, &mut spans));
    *links = spans;
    !out.is_empty()
}

fn row_has_visible_non_whitespace(row: &crate::terminal::Row) -> bool {
    row.cells.iter().any(|cell| {
        !cell.is_wide_continuation()
            && cell
                .contents()
                .chars()
                .any(|character| !character.is_whitespace())
    })
}

fn collect_application_cursor_logical_line<'a>(
    view: &'a View,
    out: &mut String,
    links: &mut crate::terminal::LinkSpans<'a>,
) -> bool {
    out.clear();
    let previous = view.prev_screen();
    let current = view.screen();
    if !current.cursor.visible
        || previous.screen != current.screen
        || previous.geometry != current.geometry
        || previous.scrollback.len() != current.scrollback.len()
        || previous.rows.len() != current.rows.len()
        || Arc::ptr_eq(&previous.rows, &current.rows)
    {
        return false;
    }

    let Some((previous_start, previous_end)) = cursor_soft_wrapped_span(previous) else {
        return false;
    };
    let Some((current_start, current_end)) = cursor_soft_wrapped_span(current) else {
        return false;
    };
    let history_len = current.scrollback.len();
    if current_start < history_len
        || previous_start < history_len
        || current_start != previous_start
        || current_end == current_start
    {
        return false;
    }

    let span_end = previous_end.max(current_end);
    let span_start_row = current_start - history_len;
    let span_end_row = span_end - history_len;
    let mut changed_text_rows = 0usize;
    for (row, (old_row, new_row)) in previous.rows.iter().zip(current.rows.iter()).enumerate() {
        if rows_have_same_text(old_row, new_row) {
            continue;
        }
        if row < span_start_row || row > span_end_row {
            return false;
        }
        changed_text_rows = changed_text_rows.saturating_add(1);
    }

    let row_count = current_end.saturating_sub(current_start).saturating_add(1);
    let cells = row_count.saturating_mul(usize::from(current.size().1));
    if row_count < 2
        || changed_text_rows < 2
        || row_count > MAX_APPLICATION_CURSOR_LOGICAL_LINE_ROWS
        || cells > MAX_APPLICATION_CURSOR_LOGICAL_LINE_CELLS
    {
        return false;
    }

    for row in span_start_row..=current_end - history_len {
        let row = &current.rows[row];
        row.append_contents_range_with_cells(out, 0, row.cells.len(), |offset, _, cell| {
            links.visit(offset, cell.contents(), cell.hyperlink.as_deref());
        });
    }
    let text_end = out.trim_end().len();
    out.truncate(text_end);
    for link in &mut links.spans {
        *link = link.start.min(text_end)..link.end.min(text_end);
    }
    !out.is_empty()
}

fn cursor_soft_wrapped_span(
    snapshot: &crate::terminal::TerminalSnapshot,
) -> Option<(usize, usize)> {
    let history_len = snapshot.scrollback.len();
    let cursor_index = history_len.saturating_add(usize::from(snapshot.cursor.row));
    let total_rows = history_len.saturating_add(snapshot.rows.len());
    if cursor_index >= total_rows {
        return None;
    }
    let row_at = |index: usize| {
        if index < history_len {
            &snapshot.scrollback[index]
        } else {
            &snapshot.rows[index - history_len]
        }
    };

    let mut start = cursor_index;
    while start > 0 && row_at(start - 1).wrapped {
        start -= 1;
    }
    let mut end = cursor_index;
    while end.saturating_add(1) < total_rows && row_at(end).wrapped {
        end += 1;
    }
    (cursor_index == end).then_some((start, end))
}

fn rows_have_same_text(previous: &crate::terminal::Row, current: &crate::terminal::Row) -> bool {
    Arc::ptr_eq(&previous.cells, &current.cells)
        || (previous.cells.len() == current.cells.len()
            && previous
                .cells
                .iter()
                .zip(current.cells.iter())
                .all(|(old, new)| old.contents() == new.contents()))
}

fn collect_interface_state_changes<'a>(
    old_text: &str,
    new_text: &'a str,
    cursor_rows: (usize, usize),
    out: &mut String,
    candidate: &mut String,
    lcs: &mut Vec<usize>,
    sources: &mut TextSources<'a>,
) -> bool {
    out.clear();
    sources.clear();
    candidate.clear();

    let old_rows = old_text.split_terminator('\n');
    let new_rows = new_text.split_terminator('\n');
    for (row, (old_row, new_row)) in old_rows.zip(new_rows).enumerate() {
        if old_row == new_row || row == cursor_rows.0 || row == cursor_rows.1 {
            continue;
        }

        candidate.clear();
        let mut candidate_sources = TextSources::new();
        if !collect_inserted_fields(old_row, new_row, candidate, lcs, &mut candidate_sources) {
            continue;
        }
        let compact = candidate.trim();
        if compact.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        // Field synthesis emits no leading or trailing whitespace.
        debug_assert_eq!(compact.len(), candidate.len());
        extend_sources(sources, candidate_sources, out.len());
        out.push_str(compact);
    }
    !out.is_empty()
}

fn cursor_logical_line_matches(view: &View, report: &str, line: &mut String) -> bool {
    let snapshot = view.screen();
    let cursor_row = usize::from(snapshot.cursor.row);
    if cursor_row >= snapshot.rows.len() {
        return false;
    }

    let history_len = snapshot.scrollback.len();
    let cursor_index = history_len.saturating_add(cursor_row);
    let row_at = |index: usize| {
        if index < history_len {
            &snapshot.scrollback[index]
        } else {
            &snapshot.rows[index - history_len]
        }
    };
    let mut start = cursor_index;
    let columns = usize::from(snapshot.size().1.max(1));
    // Unicode byte length overestimates occupied cells, and the margin covers
    // a nonzero starting column plus the cursor row. If the logical line is
    // older than this, it cannot equal the report and there is no reason to
    // scan or retain an arbitrarily long soft-wrapped history line.
    let maximum_rows = report.len().div_ceil(columns).saturating_add(2);
    let mut rows = 1usize;
    while start > 0 && row_at(start - 1).wrapped {
        if rows >= maximum_rows {
            return false;
        }
        start -= 1;
        rows = rows.saturating_add(1);
    }

    line.clear();
    for index in start..=cursor_index {
        row_at(index).append_contents_to(line);
    }
    line.trim() == report
}

fn next_line_diff_state(
    state: DiffState,
    previous: Option<ChangeTag>,
    tag: ChangeTag,
) -> DiffState {
    match state {
        DiffState::NoChanges => match tag {
            ChangeTag::Delete => DiffState::OneDeletion,
            ChangeTag::Equal => DiffState::NoChanges,
            ChangeTag::Insert => DiffState::Multi,
        },
        DiffState::OneDeletion => match tag {
            ChangeTag::Delete => DiffState::Multi,
            ChangeTag::Equal => DiffState::OneDeletion,
            ChangeTag::Insert if previous == Some(ChangeTag::Delete) => DiffState::Single,
            _ => DiffState::Multi,
        },
        DiffState::Single => match tag {
            ChangeTag::Equal => DiffState::Single,
            _ => DiffState::Multi,
        },
        DiffState::Multi => DiffState::Multi,
    }
}

/// Byte-exact slices from the current snapshot and their offsets in the
/// synthesized announcement. Separators inserted by the diff have no source.
type TextSources<'a> = Vec<(usize, &'a str)>;

fn append_source<'a>(out: &mut String, sources: &mut TextSources<'a>, text: &'a str) {
    sources.push((out.len(), text));
    out.push_str(text);
}

fn extend_sources<'a>(sources: &mut TextSources<'a>, part: TextSources<'a>, offset: usize) {
    sources.extend(part.into_iter().map(|(start, text)| (start + offset, text)));
}

fn project_screen_links(
    view: &View,
    source: &str,
    document: bool,
    sources: &TextSources<'_>,
) -> Vec<Range<usize>> {
    let source_links = view.current_contents_link_spans(document);
    if source_links.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::<Range<usize>>::new();
    let mut last_source_link = None;
    for (output, text) in sources {
        let Some(selected) = source_range(source, text) else {
            continue;
        };
        let first = source_links.partition_point(|link| link.end < selected.start);
        for (link_index, link) in source_links.iter().enumerate().skip(first) {
            if link.start >= selected.end {
                break;
            }
            let start = link.start.max(selected.start);
            let end = link.end.min(selected.end);
            if start < end || (link.is_empty() && selected.contains(&start)) {
                let mapped = output + start - selected.start..output + end - selected.start;
                if let Some(last) = result.last_mut()
                    && last_source_link == Some(link_index)
                {
                    last.end = mapped.end;
                } else {
                    result.push(mapped);
                    last_source_link = Some(link_index);
                }
            }
        }
    }
    result
}

fn source_range(source: &str, slice: &str) -> Option<Range<usize>> {
    let start = (slice.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
    let end = start.checked_add(slice.len())?;
    (end <= source.len()).then_some(start..end)
}

fn append_diff_source<'a>(
    out: &mut String,
    sources: &mut TextSources<'a>,
    source: &'a str,
    text: &str,
) {
    if let Some(range) = source_range(source, text) {
        append_source(out, sources, &source[range]);
    } else {
        out.push_str(text);
    }
}

fn collect_auto_read_diff<'a>(
    old_text: &str,
    new_text: &'a str,
    diff_text: &mut String,
    graphemes: &mut String,
    lcs: &mut Vec<usize>,
    sources: &mut TextSources<'a>,
) -> DiffState {
    diff_text.clear();
    sources.clear();
    let line_changes = TextDiff::configure()
        .algorithm(Algorithm::Patience)
        .diff_lines(old_text, new_text);

    let mut diff_state = DiffState::NoChanges;
    let mut previous_tag = None;
    let mut deleted_line = None;
    let mut inserted_line = None;
    for change in line_changes.iter_all_changes() {
        diff_state = next_line_diff_state(diff_state, previous_tag, change.tag());
        previous_tag = Some(change.tag());
        match change.tag() {
            ChangeTag::Delete => {
                if deleted_line.is_none() {
                    deleted_line = change.as_str();
                }
            }
            ChangeTag::Insert => {
                if let Some(change_str) = change.as_str() {
                    if inserted_line.is_none() {
                        inserted_line =
                            source_range(new_text, change_str).map(|range| &new_text[range]);
                    }
                    append_diff_source(diff_text, sources, new_text, change_str);
                }
            }
            ChangeTag::Equal => {}
        }
    }

    if diff_state != DiffState::Single {
        return diff_state;
    }
    let (Some(deleted_line), Some(inserted_line)) = (deleted_line, inserted_line) else {
        return diff_state;
    };

    graphemes.clear();
    diff_state = DiffState::NoChanges;
    let mut previous_tag = None;
    let mut grapheme_sources = TextSources::new();
    for change in TextDiff::configure()
        .algorithm(Algorithm::Patience)
        .diff_graphemes(deleted_line, inserted_line)
        .iter_all_changes()
    {
        diff_state = next_grapheme_diff_state(diff_state, previous_tag, change.tag());
        previous_tag = Some(change.tag());
        if diff_state != DiffState::Multi
            && change.tag() == ChangeTag::Insert
            && let Some(change_str) = change.as_str()
        {
            append_diff_source(graphemes, &mut grapheme_sources, new_text, change_str);
        }
    }

    if diff_state == DiffState::Multi {
        graphemes.clear();
        grapheme_sources.clear();
        if collect_inserted_fields(
            deleted_line,
            inserted_line,
            graphemes,
            lcs,
            &mut grapheme_sources,
        ) {
            std::mem::swap(diff_text, graphemes);
            *sources = grapheme_sources;
        }
    } else {
        std::mem::swap(diff_text, graphemes);
        *sources = grapheme_sources;
    }
    diff_state
}

fn next_grapheme_diff_state(
    state: DiffState,
    previous: Option<ChangeTag>,
    tag: ChangeTag,
) -> DiffState {
    match state {
        DiffState::NoChanges => match tag {
            ChangeTag::Delete => DiffState::OneDeletion,
            ChangeTag::Equal => DiffState::NoChanges,
            ChangeTag::Insert => DiffState::Single,
        },
        DiffState::OneDeletion => match tag {
            ChangeTag::Delete if previous == Some(ChangeTag::Delete) => DiffState::OneDeletion,
            ChangeTag::Equal => DiffState::OneDeletion,
            ChangeTag::Insert if previous == Some(ChangeTag::Delete) => DiffState::Single,
            _ => DiffState::Multi,
        },
        DiffState::Single => match tag {
            ChangeTag::Equal => DiffState::Single,
            ChangeTag::Insert
                if previous == Some(ChangeTag::Insert) || previous == Some(ChangeTag::Delete) =>
            {
                DiffState::Single
            }
            _ => DiffState::Multi,
        },
        DiffState::Multi => DiffState::Multi,
    }
}

const MAX_RETAINED_LCS_CAPACITY: usize = 65_536;
const MAX_LCS_CELLS: usize = 4_000_000;

fn lcs_table_len(old_len: usize, new_len: usize) -> Option<usize> {
    old_len
        .checked_add(1)
        .and_then(|rows| {
            new_len
                .checked_add(1)
                .and_then(|cols| rows.checked_mul(cols))
        })
        .filter(|&len| len <= MAX_LCS_CELLS)
}

fn collect_inserted_fields<'a>(
    old_text: &str,
    new_text: &'a str,
    out: &mut String,
    lcs: &mut Vec<usize>,
    sources: &mut TextSources<'a>,
) -> bool {
    let old_all: Vec<_> = old_text.split_whitespace().collect();
    let new_all: Vec<_> = new_text.split_whitespace().collect();
    let prefix = old_all
        .iter()
        .zip(new_all.iter())
        .take_while(|(old, new)| old == new)
        .count();
    let old_rest = &old_all[prefix..];
    let new_rest = &new_all[prefix..];
    if new_rest.is_empty() {
        return false;
    }

    let (old_fields, new_fields, table_len) =
        if let Some(table_len) = lcs_table_len(old_rest.len(), new_rest.len()) {
            (old_rest, new_rest, Some(table_len))
        } else {
            // Preserve left-to-right duplicate token alignment on normal lines;
            // trim common suffix only when the prefix-trimmed span exceeds MAX_LCS_CELLS.
            let suffix = old_rest
                .iter()
                .rev()
                .zip(new_rest.iter().rev())
                .take_while(|(old, new)| old == new)
                .count();
            let old_fields = &old_rest[..old_rest.len() - suffix];
            let new_fields = &new_rest[..new_rest.len() - suffix];
            if new_fields.is_empty() {
                return false;
            }
            (
                old_fields,
                new_fields,
                lcs_table_len(old_fields.len(), new_fields.len()),
            )
        };
    let old_len = old_fields.len();
    let new_len = new_fields.len();
    let Some(table_len) = table_len else {
        let mut last_spoken_hunk = String::new();
        let mut spoke = false;
        flush_inserted_field_hunk(
            &[],
            new_fields,
            out,
            &mut last_spoken_hunk,
            &mut spoke,
            sources,
        );
        return spoke;
    };

    lcs.clear();
    lcs.resize(table_len, 0);
    for old_idx in (0..old_len).rev() {
        for new_idx in (0..new_len).rev() {
            let idx = old_idx * (new_len + 1) + new_idx;
            lcs[idx] = if old_fields[old_idx] == new_fields[new_idx] {
                lcs[(old_idx + 1) * (new_len + 1) + new_idx + 1] + 1
            } else {
                lcs[(old_idx + 1) * (new_len + 1) + new_idx]
                    .max(lcs[old_idx * (new_len + 1) + new_idx + 1])
            };
        }
    }

    let mut old_idx = 0;
    let mut new_idx = 0;
    let mut deleted_hunk = Vec::new();
    let mut inserted_hunk = Vec::new();
    let mut last_spoken_hunk = String::new();
    let mut spoke = false;
    while old_idx < old_len || new_idx < new_len {
        if old_idx < old_len && new_idx < new_len && old_fields[old_idx] == new_fields[new_idx] {
            flush_inserted_field_hunk(
                &deleted_hunk,
                &inserted_hunk,
                out,
                &mut last_spoken_hunk,
                &mut spoke,
                sources,
            );
            deleted_hunk.clear();
            inserted_hunk.clear();
            old_idx += 1;
            new_idx += 1;
        } else if new_idx < new_len
            && (old_idx == old_len
                || lcs[old_idx * (new_len + 1) + new_idx + 1]
                    >= lcs[(old_idx + 1) * (new_len + 1) + new_idx])
        {
            inserted_hunk.push(new_fields[new_idx]);
            new_idx += 1;
        } else {
            deleted_hunk.push(old_fields[old_idx]);
            old_idx += 1;
        }
    }
    flush_inserted_field_hunk(
        &deleted_hunk,
        &inserted_hunk,
        out,
        &mut last_spoken_hunk,
        &mut spoke,
        sources,
    );
    if lcs.capacity() > MAX_RETAINED_LCS_CAPACITY {
        lcs.clear();
        lcs.shrink_to(MAX_RETAINED_LCS_CAPACITY);
    }

    spoke
}

fn flush_inserted_field_hunk<'a>(
    deleted: &[&str],
    inserted: &[&'a str],
    out: &mut String,
    last_spoken_hunk: &mut String,
    spoke: &mut bool,
    sources: &mut TextSources<'a>,
) {
    if inserted.is_empty() {
        return;
    }

    let mut hunk = String::new();
    let mut hunk_sources = TextSources::new();
    if deleted.len() == inserted.len() {
        for (old_field, new_field) in deleted.iter().zip(inserted) {
            append_inserted_field(
                field_replacement(old_field, new_field),
                &mut hunk,
                &mut hunk_sources,
            );
        }
    } else {
        for field in inserted {
            append_inserted_field(field, &mut hunk, &mut hunk_sources);
        }
    }

    if hunk.is_empty() || hunk == *last_spoken_hunk {
        return;
    }

    if *spoke {
        out.push(' ');
    }
    extend_sources(sources, hunk_sources, out.len());
    out.push_str(&hunk);
    last_spoken_hunk.clone_from(&hunk);
    *spoke = true;
}

fn append_inserted_field<'a>(field: &'a str, out: &mut String, sources: &mut TextSources<'a>) {
    if field.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    append_source(out, sources, field);
}

fn field_replacement<'a>(old_field: &str, new_field: &'a str) -> &'a str {
    let mut prefix_len = 0;
    for ((old_idx, old_ch), (new_idx, new_ch)) in
        old_field.char_indices().zip(new_field.char_indices())
    {
        if old_ch != new_ch {
            break;
        }
        prefix_len = new_idx + new_ch.len_utf8();
        debug_assert_eq!(prefix_len, old_idx + old_ch.len_utf8());
    }

    let old_suffix_source = &old_field[prefix_len..];
    let new_suffix_source = &new_field[prefix_len..];
    let mut suffix_len = 0;
    for (old_ch, new_ch) in old_suffix_source
        .chars()
        .rev()
        .zip(new_suffix_source.chars().rev())
    {
        if old_ch != new_ch {
            break;
        }
        suffix_len += new_ch.len_utf8();
    }

    let mut start = prefix_len;
    let mut end = new_field.len() - suffix_len;
    while start > 0 {
        let Some((previous_index, previous_character)) =
            new_field[..start].char_indices().next_back()
        else {
            break;
        };
        if !is_word_char(previous_character) {
            break;
        }
        start = previous_index;
    }
    while end < new_field.len() {
        let Some(next_character) = new_field[end..].chars().next() else {
            break;
        };
        if !is_word_char(next_character) {
            break;
        }
        end += next_character.len_utf8();
    }
    &new_field[start..end]
}

fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

#[cfg(test)]
mod tests {
    use super::{
        DiffState, MAX_LCS_CELLS, MAX_RETAINED_LCS_CAPACITY, collect_auto_read_diff,
        collect_inserted_fields, field_replacement, source_range,
    };

    #[test]
    fn multiline_diff_preserves_each_source_line_boundary_once() {
        let mut output = String::new();
        let mut graphemes = String::new();
        let mut lcs = Vec::new();

        let state = collect_auto_read_diff(
            "prompt\n",
            "prompt\nfirst\nsecond\n",
            &mut output,
            &mut graphemes,
            &mut lcs,
            &mut Vec::new(),
        );

        assert_eq!(state, DiffState::Multi);
        assert_eq!(output, "first\nsecond\n");
    }

    #[test]
    fn multiline_diff_retains_real_blank_lines() {
        let mut output = String::new();
        let mut graphemes = String::new();
        let mut lcs = Vec::new();

        collect_auto_read_diff(
            "prompt\n",
            "prompt\nfirst\n\nsecond\n",
            &mut output,
            &mut graphemes,
            &mut lcs,
            &mut Vec::new(),
        );

        assert_eq!(output, "first\n\nsecond\n");
    }

    #[test]
    fn replacement_expands_to_word_boundaries() {
        assert_eq!(
            field_replacement("status=ready", "status=running"),
            "running"
        );
        assert_eq!(field_replacement("x42", "x900"), "x900");
    }

    #[test]
    fn inserted_fields_preserve_separate_non_duplicate_hunks() {
        let mut output = String::new();
        let mut lcs = Vec::new();
        assert!(collect_inserted_fields(
            "a old b old c",
            "a first b second c",
            &mut output,
            &mut lcs,
            &mut Vec::new(),
        ));
        assert_eq!(output, "first second");
    }

    #[test]
    fn inserted_fields_collapse_adjacent_duplicate_hunks() {
        let mut output = String::new();
        let mut lcs = Vec::new();
        assert!(collect_inserted_fields(
            "a old b old c",
            "a new b new c",
            &mut output,
            &mut lcs,
            &mut Vec::new(),
        ));
        assert_eq!(output, "new");
    }

    #[test]
    fn single_line_multi_word_edit_in_large_document_scopes_lcs_and_preserves_sources() {
        use std::fmt::Write;

        let mut old_text = String::new();
        let mut new_text = String::new();
        for line in 0..3_000usize {
            if line == 1_500 {
                old_text.push_str("line 1500 left old_one middle old_two right\n");
                new_text.push_str("line 1500 left new_alpha middle new_beta right\n");
            } else {
                writeln!(&mut old_text, "line {line:04} col_a col_b col_c col_d").unwrap();
                writeln!(&mut new_text, "line {line:04} col_a col_b col_c col_d").unwrap();
            }
        }

        let mut output = String::new();
        let mut graphemes = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();

        let state = collect_auto_read_diff(
            &old_text,
            &new_text,
            &mut output,
            &mut graphemes,
            &mut lcs,
            &mut sources,
        );

        assert_eq!(state, DiffState::Multi);
        assert_eq!(output, "new_alpha new_beta");
        assert!(
            lcs.capacity() <= 128,
            "LCS buffer should stay scoped to the single changed line, got capacity {}",
            lcs.capacity()
        );
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].0, 0);
        assert_eq!(sources[0].1, "new_alpha");
        assert_eq!(sources[1].0, 10);
        assert_eq!(sources[1].1, "new_beta");
        for &(_, slice) in &sources {
            let range = source_range(&new_text, slice).expect("source slice within new_text");
            assert_eq!(&new_text[range], slice);
        }
    }

    #[test]
    fn nonadjacent_single_deletion_and_insertion_stays_multi_without_line_cross_diff() {
        let mut output = String::new();
        let mut graphemes = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();

        let state = collect_auto_read_diff(
            "row-a\nrow-b\nrow-c\n",
            "row-b\nrow-c\nrow-d\n",
            &mut output,
            &mut graphemes,
            &mut lcs,
            &mut sources,
        );
        assert_eq!(state, DiffState::Multi);
        assert_eq!(output, "row-d\n");
        assert_eq!(sources, vec![(0, "row-d\n")]);

        let state = collect_auto_read_diff(
            "entry\na\nb\n",
            "a\nb\nentry\n",
            &mut output,
            &mut graphemes,
            &mut lcs,
            &mut sources,
        );
        assert_eq!(state, DiffState::Multi);
        assert_eq!(output, "entry\n");
    }

    #[test]
    fn extreme_single_line_shrinks_retained_lcs_buffer() {
        use std::fmt::Write;

        let mut old_line = String::new();
        let mut new_line = String::new();
        for idx in 0..350usize {
            write!(&mut old_line, "w{idx:03} ").unwrap();
            if idx == 10 {
                new_line.push_str("z010 ");
            } else if idx == 300 {
                new_line.push_str("z300 ");
            } else {
                write!(&mut new_line, "w{idx:03} ").unwrap();
            }
        }
        old_line.push('\n');
        new_line.push('\n');

        let mut output = String::new();
        let mut graphemes = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();

        let state = collect_auto_read_diff(
            &old_line,
            &new_line,
            &mut output,
            &mut graphemes,
            &mut lcs,
            &mut sources,
        );

        assert_eq!(state, DiffState::Multi);
        assert_eq!(output, "z010 z300");
        assert!(
            lcs.capacity() <= MAX_RETAINED_LCS_CAPACITY && lcs.capacity() > 0,
            "retained LCS capacity {} outside expected shrunk bounds (0..={MAX_RETAINED_LCS_CAPACITY})",
            lcs.capacity()
        );
    }

    #[test]
    fn inserted_fields_preserve_left_to_right_duplicate_token_alignment_and_final_source() {
        let new_text = "lead alpha beta tail beta";
        let mut output = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();
        assert!(collect_inserted_fields(
            "alpha beta",
            new_text,
            &mut output,
            &mut lcs,
            &mut sources,
        ));
        assert_eq!(output, "lead tail beta");
        assert_eq!(sources, vec![(0, "lead"), (5, "tail"), (10, "beta")]);
        assert_eq!(
            source_range(new_text, sources[2].1),
            Some(new_text.len() - 4..new_text.len())
        );
    }

    #[test]
    fn oversized_identical_fields_with_whitespace_only_change_returns_false() {
        use std::fmt::Write;

        let word_count = 2_100usize;
        assert!((word_count + 1) * (word_count + 1) > MAX_LCS_CELLS);
        let mut old_line = String::new();
        let mut new_line = String::new();
        for idx in 0..word_count {
            write!(&mut old_line, "t{idx:04} ").unwrap();
            write!(&mut new_line, "t{idx:04}  ").unwrap();
        }

        let mut output = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();
        assert!(!collect_inserted_fields(
            &old_line,
            &new_line,
            &mut output,
            &mut lcs,
            &mut sources,
        ));
        assert!(output.is_empty());
        assert!(sources.is_empty());
        assert_eq!(lcs.capacity(), 0);
    }

    #[test]
    fn oversized_row_single_changed_field_speaks_only_changed_field_without_hitting_cap() {
        use std::fmt::Write;

        let word_count = 2_100usize;
        assert!((word_count + 1) * (word_count + 1) > MAX_LCS_CELLS);
        let mut old_line = String::new();
        let mut new_line = String::new();
        for idx in 0..word_count {
            write!(&mut old_line, "t{idx:04} ").unwrap();
            if idx == 100 {
                new_line.push_str("u0100 ");
            } else {
                write!(&mut new_line, "t{idx:04} ").unwrap();
            }
        }
        old_line.push('\n');
        new_line.push('\n');

        let mut output = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();
        assert!(collect_inserted_fields(
            &old_line,
            &new_line,
            &mut output,
            &mut lcs,
            &mut sources,
        ));
        assert_eq!(output, "u0100");
        assert!(lcs.capacity() <= 16);
        assert_eq!(sources, vec![(0, "u0100")]);
        let range = source_range(&new_line, sources[0].1).expect("source slice within new_line");
        assert_eq!(&new_line[range], "u0100");
    }

    #[test]
    fn oversized_distinct_single_line_avoids_quadratic_lcs_allocation_and_preserves_sources() {
        use std::fmt::Write;

        let word_count = 2_100usize;
        assert!((word_count + 1) * (word_count + 1) > MAX_LCS_CELLS);
        let mut old_line = String::new();
        let mut new_line = String::new();
        for idx in 0..word_count {
            write!(&mut old_line, "t{idx:04} ").unwrap();
            write!(&mut new_line, "u{idx:04} ").unwrap();
        }
        old_line.push('\n');
        new_line.push('\n');

        let mut output = String::new();
        let mut lcs = Vec::new();
        let mut sources = Vec::new();
        assert!(collect_inserted_fields(
            &old_line,
            &new_line,
            &mut output,
            &mut lcs,
            &mut sources,
        ));
        assert!(output.contains("u0100"));
        assert!(lcs.capacity() <= MAX_RETAINED_LCS_CAPACITY);
        for &(_, slice) in &sources {
            let range = source_range(&new_line, slice).expect("source slice within new_line");
            assert_eq!(&new_line[range], slice);
        }
    }

    #[test]
    fn auto_read_buffers_guard_restores_capacity_on_early_error() {
        struct NullDriver;
        impl crate::speech::Driver for NullDriver {
            fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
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

        let speech = crate::speech::Speech::new(Box::new(NullDriver));
        let mut sr = super::ScreenReader::new(speech);
        sr.auto_read_buffers.live_text.reserve(256);
        sr.auto_read_buffers.diff_text.reserve(256);
        sr.auto_read_buffers.lcs.reserve(64);
        let live_cap = sr.auto_read_buffers.live_text.capacity();
        let diff_cap = sr.auto_read_buffers.diff_text.capacity();
        let lcs_cap = sr.auto_read_buffers.lcs.capacity();

        let result: std::result::Result<(), &'static str> = (|| {
            let mut guard = super::AutoReadBuffersGuard::new(&mut sr);
            let (_reader, buffers) = guard.parts();
            buffers.live_text.push_str("alpha");
            buffers.diff_text.push_str("beta");
            buffers.lcs.push(1);
            Err("early")?;
            Ok(())
        })();

        assert_eq!(result, Err("early"));
        assert_eq!(sr.auto_read_buffers.live_text.capacity(), live_cap);
        assert_eq!(sr.auto_read_buffers.diff_text.capacity(), diff_cap);
        assert_eq!(sr.auto_read_buffers.lcs.capacity(), lcs_cap);
    }
}
