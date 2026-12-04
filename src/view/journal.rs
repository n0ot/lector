use crate::{
    presentation::{AccessibilityEpoch, ViewRevision},
    terminal::{LinearOutputEffect, PrintedRun, TerminalCellWrite, UpdateSummary},
};
use std::{collections::VecDeque, ops::RangeInclusive};

// Exact parser evidence is retained only until its physical receipt is
// consumed. Backpressure must not turn that retention into an unbounded output
// log: beyond either limit accessibility safely falls back to snapshot diffing.
pub(super) const ACCESSIBILITY_JOURNAL_MAX_ENTRIES: usize = 1_024;
pub(super) const ACCESSIBILITY_JOURNAL_MAX_BYTES: usize = 1024 * 1024;

pub(super) struct AccessibilityJournalEntry {
    pub(super) epoch: AccessibilityEpoch,
    pub(super) revision: ViewRevision,
    pub(super) update: UpdateSummary,
    pub(super) requires_snapshot_diff: bool,
    pub(super) retained_bytes: usize,
}

impl AccessibilityJournalEntry {
    pub(super) fn retained_bytes(update: &UpdateSummary) -> usize {
        let linear_output_bytes = match &update.linear_output_effect {
            LinearOutputEffect::Append(report) | LinearOutputEffect::Replace(report) => report
                .printed_runs
                .len()
                .saturating_mul(std::mem::size_of::<PrintedRun>())
                .saturating_add(report.printed_runs.iter().map(PrintedRun::heap_bytes).sum()),
            LinearOutputEffect::Preserve | LinearOutputEffect::Clear => 0,
        };
        std::mem::size_of::<AccessibilityJournalEntry>()
            .saturating_add(
                update
                    .printed_runs
                    .len()
                    .saturating_mul(std::mem::size_of::<PrintedRun>()),
            )
            .saturating_add(
                update
                    .printed_runs
                    .iter()
                    .map(PrintedRun::heap_bytes)
                    .sum::<usize>(),
            )
            .saturating_add(linear_output_bytes)
            .saturating_add(if update.cell_writes.spilled() {
                update
                    .cell_writes
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TerminalCellWrite>())
            } else {
                // Inline spans are already included in the journal entry's
                // fixed size above; count only additional heap-owned spans.
                0
            })
            .saturating_add(
                update
                    .changed_rows
                    .len()
                    .saturating_mul(std::mem::size_of::<RangeInclusive<u16>>()),
            )
    }
}

/// Exact parser evidence retained until physical receipt publication. Storage
/// eviction and ownership handoff leave a gap until a finalized snapshot covers
/// the discarded revisions; clearing entries alone must not erase that history.
pub(super) struct AccessibilityJournal {
    pub(super) entries: VecDeque<AccessibilityJournalEntry>,
    pub(super) retained_bytes: usize,
    pub(super) gap_start: Option<ViewRevision>,
    pub(super) discarded_through: ViewRevision,
}

impl Default for AccessibilityJournal {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            retained_bytes: 0,
            gap_start: None,
            discarded_through: ViewRevision(0),
        }
    }
}

impl AccessibilityJournal {
    pub(super) fn insert(
        &mut self,
        epoch: AccessibilityEpoch,
        revision: ViewRevision,
        update: UpdateSummary,
        requires_snapshot_diff: bool,
    ) {
        let retained_bytes = AccessibilityJournalEntry::retained_bytes(&update);
        if retained_bytes > ACCESSIBILITY_JOURNAL_MAX_BYTES {
            // A later parser report is incomplete until a finalized snapshot
            // covers this missing record, even if older entries remain stored.
            self.note_gap(revision);
            return;
        }
        self.retained_bytes = self.retained_bytes.saturating_add(retained_bytes);
        self.entries.push_back(AccessibilityJournalEntry {
            epoch,
            revision,
            update,
            requires_snapshot_diff,
            retained_bytes,
        });
        while self.entries.len() > ACCESSIBILITY_JOURNAL_MAX_ENTRIES
            || self.retained_bytes > ACCESSIBILITY_JOURNAL_MAX_BYTES
        {
            let Some(discarded) = self.pop_front() else {
                break;
            };
            self.note_gap(discarded.revision);
        }
    }

    fn pop_front(&mut self) -> Option<AccessibilityJournalEntry> {
        let entry = self.entries.pop_front()?;
        self.retained_bytes = self.retained_bytes.saturating_sub(entry.retained_bytes);
        Some(entry)
    }

    fn pop_through(&mut self, revision: ViewRevision) -> Option<AccessibilityJournalEntry> {
        if self
            .entries
            .front()
            .is_some_and(|entry| entry.revision <= revision)
        {
            self.pop_front()
        } else {
            None
        }
    }

    /// Consume only entries covered by the receipt, returning facts from its
    /// exact epoch and exclusive lower revision bound. Future entries stay put.
    pub(super) fn pop_matching_through(
        &mut self,
        epoch: AccessibilityEpoch,
        after: ViewRevision,
        through: ViewRevision,
    ) -> Option<AccessibilityJournalEntry> {
        while let Some(entry) = self.pop_through(through) {
            if entry.epoch == epoch && entry.revision > after {
                return Some(entry);
            }
        }
        None
    }

    pub(super) fn note_gap(&mut self, revision: ViewRevision) {
        self.gap_start = Some(self.gap_start.map_or(revision, |start| start.min(revision)));
        // The high-water mark remains monotonic even after a baseline closes
        // the current gap. Later missing evidence opens a fresh gap_start.
        self.discarded_through = self.discarded_through.max(revision);
    }

    pub(super) fn has_gap(&self, after: ViewRevision, through: ViewRevision) -> bool {
        self.gap_start
            .is_some_and(|start| start <= through && self.discarded_through > after)
    }

    /// A finalized snapshot retires both entries and the covered portion of
    /// a missing-evidence gap; receipt publication alone does not close a gap.
    pub(super) fn discard_through(&mut self, revision: ViewRevision) {
        while self.pop_through(revision).is_some() {}
        if let Some(gap_start) = self.gap_start
            && revision >= gap_start
        {
            if revision >= self.discarded_through {
                self.gap_start = None;
            } else {
                self.gap_start = Some(ViewRevision(revision.0.saturating_add(1)));
            }
        }
    }

    /// Drop storage on ownership handoff, preserving missing-evidence
    /// provenance until a finalized snapshot covers the old live revisions.
    /// Epoch advancement and receipt publication remain the View's decisions.
    pub(super) fn reset_for_handoff(&mut self, live: ViewRevision, finalized: ViewRevision) {
        if live > finalized {
            self.note_gap(ViewRevision(finalized.0.saturating_add(1)));
            self.discarded_through = self.discarded_through.max(live);
        }
        self.entries.clear();
        self.retained_bytes = 0;
    }
}

/// Transfers print and cell-write provenance to accessibility and copies
/// changed-row ranges only when the immediate renderer still owns the batch.
/// Renderer operations, terminal replies, and side effects never enter the
/// presentation journal.
pub(super) fn take_normalized_accessibility_evidence(
    update: &mut UpdateSummary,
    preserve_renderer_damage: bool,
) -> UpdateSummary {
    let changed_rows = if preserve_renderer_damage {
        update.changed_rows.clone()
    } else {
        std::mem::take(&mut update.changed_rows)
    };
    // `completes_linear_output_record` uses the starting-boundary evidence to
    // reject a carriage-return overwrite of content predating this span.
    UpdateSummary {
        printed_runs: std::mem::take(&mut update.printed_runs),
        cell_writes: std::mem::take(&mut update.cell_writes),
        linear_output_effect: std::mem::take(&mut update.linear_output_effect),
        output_report_structural: update.output_report_structural,
        parser_continuation: update.parser_continuation,
        cursor_operations: update.cursor_operations,
        cursor_operations_after_last_line_feed: update.cursor_operations_after_last_line_feed,
        line_feed_boundaries: update.line_feed_boundaries,
        scroll_operations: update.scroll_operations,
        changed_rows,
        cursor_before: update.cursor_before,
        screen_before: update.screen_before,
        screen_after: update.screen_after,
        semantic_input_boundary: update.semantic_input_boundary,
        batch_count: update.batch_count,
        ..UpdateSummary::default()
    }
}

/// Keeps only fixed-size facts which remain true when accessibility must use
/// authoritative before/after snapshots instead of the transient print
/// stream. In particular, structural painting and LF boundaries describe how
/// the application produced the committed frame without retaining its text.
pub(super) fn snapshot_diff_provenance(update: &UpdateSummary) -> UpdateSummary {
    UpdateSummary {
        linear_output_effect: LinearOutputEffect::Clear,
        output_report_structural: update.output_report_structural,
        cursor_operations: update.cursor_operations,
        cursor_operations_after_last_line_feed: update.cursor_operations_after_last_line_feed,
        line_feed_boundaries: update.line_feed_boundaries,
        scroll_operations: update.scroll_operations,
        cursor_before: update.cursor_before,
        cursor_after: update.cursor_after,
        screen_before: update.screen_before,
        screen_after: update.screen_after,
        batch_count: update.batch_count,
        ..UpdateSummary::default()
    }
}
