use super::{
    application_accessibility::{
        ApplicationAccessibilityCommand, ApplicationAccessibilityPolicy,
        ApplicationAccessibilitySession, ApplicationAccessibilitySpeech, SessionEvent,
        SessionStatus, is_protocol_message,
    },
    ext::{CellExt, ScreenExt},
    presentation::{
        AccessibilityEpoch, PaneMediaStore, PresentationError, PresentedHistoryBasis,
        PresentedHistoryDelta, PresentedViewFrame, SurfaceId, ViewId, ViewRevision,
    },
    terminal::{
        GhosttyEngine, GhosttyReviewMark, HistoryPosition, SemanticKind as Osc133Kind,
        SemanticMark as Osc133Mark, TerminalEvent, TerminalGeometry, TerminalSnapshot,
        UpdateSummary, Viewport,
    },
};
use std::{
    cmp::min,
    collections::VecDeque,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// A bounded history avoids unbounded memory growth while retaining enough
/// output for extended review and semantic-prompt navigation.
pub const SCROLLBACK_LINES: usize = 10_000;

static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(1);

// Exact parser evidence is retained only until its physical receipt is
// consumed. Backpressure must not turn that retention into an unbounded output
// log: beyond either limit accessibility safely falls back to snapshot diffing.
const ACCESSIBILITY_JOURNAL_MAX_ENTRIES: usize = 1_024;
const ACCESSIBILITY_JOURNAL_MAX_BYTES: usize = 1024 * 1024;
const PRESENTED_HISTORY_MAX_DELTA_DEPTH: usize = 256;
const PRESENTED_HISTORY_MAX_RETAINED_ROWS: usize = SCROLLBACK_LINES * 2;
const APPLICATION_SPEECH_MAX_ENTRIES: usize = 32;
const APPLICATION_SPEECH_MAX_BYTES: usize = 32 * 1024;

struct PendingApplicationSpeech {
    epoch_generation: u64,
    revision: ViewRevision,
    speech: ApplicationAccessibilitySpeech,
}

struct AccessibilityJournalEntry {
    epoch: AccessibilityEpoch,
    revision: ViewRevision,
    update: UpdateSummary,
    requires_snapshot_diff: bool,
    retained_bytes: usize,
}

impl AccessibilityJournalEntry {
    fn retained_bytes(update: &UpdateSummary) -> usize {
        let linear_output_bytes = match &update.linear_output_effect {
            crate::terminal::LinearOutputEffect::Append(report)
            | crate::terminal::LinearOutputEffect::Replace(report) => report
                .printed_runs
                .len()
                .saturating_mul(std::mem::size_of::<crate::terminal::PrintedRun>())
                .saturating_add(
                    report
                        .printed_runs
                        .iter()
                        .map(crate::terminal::PrintedRun::heap_bytes)
                        .sum(),
                ),
            crate::terminal::LinearOutputEffect::Preserve
            | crate::terminal::LinearOutputEffect::Clear => 0,
        };
        std::mem::size_of::<AccessibilityJournalEntry>()
            .saturating_add(
                update
                    .printed_runs
                    .len()
                    .saturating_mul(std::mem::size_of::<crate::terminal::PrintedRun>()),
            )
            .saturating_add(
                update
                    .printed_runs
                    .iter()
                    .map(crate::terminal::PrintedRun::heap_bytes)
                    .sum::<usize>(),
            )
            .saturating_add(linear_output_bytes)
            .saturating_add(if update.cell_writes.spilled() {
                update
                    .cell_writes
                    .capacity()
                    .saturating_mul(std::mem::size_of::<crate::terminal::TerminalCellWrite>())
            } else {
                // Inline spans are already included in the journal entry's
                // fixed size above; count only additional heap-owned spans.
                0
            })
            .saturating_add(
                update
                    .changed_rows
                    .len()
                    .saturating_mul(std::mem::size_of::<std::ops::RangeInclusive<u16>>()),
            )
    }
}

/// Exact parser evidence retained until physical receipt publication. Storage
/// eviction and ownership handoff leave a gap until a finalized snapshot covers
/// the discarded revisions; clearing entries alone must not erase that history.
struct AccessibilityJournal {
    entries: VecDeque<AccessibilityJournalEntry>,
    retained_bytes: usize,
    gap_start: Option<ViewRevision>,
    discarded_through: ViewRevision,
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
    fn insert(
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
    fn pop_matching_through(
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

    fn note_gap(&mut self, revision: ViewRevision) {
        self.gap_start = Some(self.gap_start.map_or(revision, |start| start.min(revision)));
        // The high-water mark remains monotonic even after a baseline closes
        // the current gap. Later missing evidence opens a fresh gap_start.
        self.discarded_through = self.discarded_through.max(revision);
    }

    fn has_gap(&self, after: ViewRevision, through: ViewRevision) -> bool {
        self.gap_start
            .is_some_and(|start| start <= through && self.discarded_through > after)
    }

    /// A finalized snapshot retires both entries and the covered portion of
    /// a missing-evidence gap; receipt publication alone does not close a gap.
    fn discard_through(&mut self, revision: ViewRevision) {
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
    fn reset_for_handoff(&mut self, live: ViewRevision, finalized: ViewRevision) {
        if live > finalized {
            self.note_gap(ViewRevision(finalized.0.saturating_add(1)));
            self.discarded_through = self.discarded_through.max(live);
        }
        self.entries.clear();
        self.retained_bytes = 0;
    }
}

#[derive(Clone, Copy)]
struct CompletedLinearRecordCache {
    epoch: AccessibilityEpoch,
    revision: ViewRevision,
    finalized_revision: ViewRevision,
    result: bool,
}

#[derive(Clone, Copy)]
struct ReviewSelection {
    scrollback: usize,
    cursor: (u16, u16),
}

#[derive(Clone)]
struct AccessibleDocumentCheckpoint {
    comparison_epoch: u64,
    snapshot: TerminalSnapshot,
}

/// The strongest comparison which can be made between the last accessible
/// document checkpoint and the document currently being presented.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AccessibleDocumentComparison {
    /// Retained history has continuous row identity, so the complete review
    /// document may be compared.
    CompleteDocument,
    /// Only fixed visible-grid coordinates remain comparable.
    VisibleGrid,
    /// There is no trustworthy mapping. Introduce the current visible grid.
    Reintroduce,
}

#[derive(Clone, Copy)]
struct FallbackSemanticInput {
    prompt_count: usize,
    prompt_mark: Osc133Mark,
    position: HistoryPosition,
    frozen: bool,
}

enum AccessibilityReadState {
    Live,
    /// Accessibility keeps reading the last committed model while the parser
    /// and renderer continue to mutate the live Ghostty engine behind it.
    ///
    /// Without presentation tracking this is used only for an open
    /// synchronized-output transaction. With tracking enabled it also spans
    /// the interval between parsing any output and flushing its exact render.
    Frozen {
        screen: Box<TerminalSnapshot>,
        review_scrollback: usize,
        review_mark: Option<HistoryPosition>,
        review_mark_changed: bool,
        history_changed: bool,
    },
}

impl AccessibilityReadState {
    fn screen<'a>(&'a self, engine: &'a GhosttyEngine) -> &'a TerminalSnapshot {
        match self {
            AccessibilityReadState::Frozen { screen, .. } => screen,
            AccessibilityReadState::Live => engine.snapshot(),
        }
    }
}

fn semantic_mark_summary(
    marks: &[Osc133Mark],
    alternate_screen: bool,
) -> (usize, Option<&Osc133Mark>) {
    marks
        .iter()
        .filter(|mark| mark.alternate_screen == alternate_screen)
        .fold((0, None), |(count, _), mark| {
            (count.saturating_add(1), Some(mark))
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HistoryState {
    revision: u64,
    basis: PresentedHistoryBasis,
}

impl HistoryState {
    fn from_snapshot_with_revision(snapshot: &TerminalSnapshot, revision: u64) -> Self {
        Self {
            revision,
            basis: PresentedHistoryBasis::from_snapshot(snapshot),
        }
    }

    fn from_delta(delta: &PresentedHistoryDelta) -> Self {
        Self {
            revision: delta.revision,
            basis: delta.basis,
        }
    }
}

/// Validates a receipt chain using only compact interval metadata. Doing this
/// before taking the committed deque makes malformed or obsolete receipts a
/// cheap, transactional rejection instead of requiring an O(history) backup.
fn validate_history_delta_chain(
    delta: &PresentedHistoryDelta,
    presented: HistoryState,
) -> Option<HistoryState> {
    validate_history_delta_chain_from(delta, presented.revision, presented)
}

fn validate_history_delta_chain_from(
    delta: &PresentedHistoryDelta,
    current_revision: u64,
    current: HistoryState,
) -> Option<HistoryState> {
    if delta.revision <= current_revision {
        return Some(current);
    }
    if delta.revision <= delta.base_revision {
        return None;
    }

    let target = HistoryState::from_delta(delta);
    let target_end = target.basis.end()?;
    if delta.replace_from < target.basis.origin
        || delta.replace_from > target_end
        || delta.rows.len() != target_end - delta.replace_from
    {
        return None;
    }

    if delta.full_replacement {
        return (delta.replace_from == target.basis.origin && delta.previous.is_none())
            .then_some(target);
    }

    let base = if delta.base_revision == current_revision {
        current
    } else {
        let previous = delta.previous.as_deref()?;
        validate_history_delta_chain_from(previous, current_revision, current)?
    };
    let base_end = base.basis.end()?;
    (base.revision == delta.base_revision
        && base.basis.screen == target.basis.screen
        && base.basis.geometry == target.basis.geometry
        && base.basis.origin <= target.basis.origin
        && target.basis.origin <= base_end
        && delta.replace_from == base_end
        && target_end >= base_end)
        .then_some(target)
}

/// Applies a chain already accepted by [`validate_history_delta_chain`]. Rows
/// are Arc-backed, so the only work proportional to history change is dropping
/// evicted deque entries and cloning the newly retained row handles.
fn apply_history_delta_chain(
    scrollback: &mut VecDeque<crate::terminal::Row>,
    delta: &PresentedHistoryDelta,
    presented: HistoryState,
) -> HistoryState {
    if delta.revision <= presented.revision {
        return presented;
    }

    let mut base = presented;
    if !delta.full_replacement && delta.base_revision != base.revision {
        base = apply_history_delta_chain(
            scrollback,
            delta
                .previous
                .as_deref()
                .expect("validated incremental delta has its missing base"),
            base,
        );
    }

    let target = HistoryState::from_delta(delta);
    apply_history_transition(
        scrollback,
        base,
        target,
        delta.replace_from,
        delta.full_replacement,
        delta.rows.iter().cloned(),
    );
    target
}

fn apply_history_transition(
    scrollback: &mut VecDeque<crate::terminal::Row>,
    base: HistoryState,
    target: HistoryState,
    replace_from: usize,
    full_replacement: bool,
    rows: impl IntoIterator<Item = crate::terminal::Row>,
) {
    if full_replacement {
        scrollback.clear();
    } else {
        debug_assert_eq!(base.basis.screen, target.basis.screen);
        debug_assert_eq!(base.basis.geometry, target.basis.geometry);
        let evicted = target.basis.origin - base.basis.origin;
        for _ in 0..evicted {
            let removed = scrollback.pop_front();
            debug_assert!(removed.is_some());
        }
        scrollback.truncate(replace_from - target.basis.origin);
    }
    scrollback.extend(rows);
    debug_assert_eq!(scrollback.len(), target.basis.extent);
}

/// Cuts a bounded receipt chain without asking Ghostty to decode the complete
/// history again. The committed deque plus the existing exact chain already
/// owns every immutable overlap row; only the newest suffix came from the
/// adapter. Started receipts keep their old Arcs, while the new root becomes
/// independently applicable from any presented generation.
fn compact_history_delta_root(
    committed: &VecDeque<crate::terminal::Row>,
    presented: HistoryState,
    previous: &PresentedHistoryDelta,
    base: HistoryState,
    target: HistoryState,
    replace_from: usize,
    rows: Vec<crate::terminal::Row>,
) -> Option<Arc<[crate::terminal::Row]>> {
    if committed.len() != presented.basis.extent {
        return None;
    }
    let validated = validate_history_delta_chain(previous, presented)?;
    if validated != base {
        return None;
    }
    let mut materialized = committed.clone();
    let applied = apply_history_delta_chain(&mut materialized, previous, presented);
    if applied != base {
        return None;
    }
    apply_history_transition(&mut materialized, base, target, replace_from, false, rows);
    Some(Arc::from(Vec::from(materialized)))
}

#[derive(Clone, Copy)]
pub(crate) struct AccessibilityCellWriteBoundary {
    generation: u64,
    summary: crate::terminal::CellWriteBoundary,
    revision: Option<ViewRevision>,
}

/// Text and physical-row hashes share one validity bit and retain their buffers
/// across invalidation. Full-grid and history-inclusive documents remain lazy
/// and independent, as do the current and finalized snapshots.
#[derive(Default)]
struct TextCache {
    text: String,
    row_hashes: Vec<u64>,
    links: Vec<std::ops::Range<usize>>,
    valid: bool,
}

impl TextCache {
    fn invalidate(&mut self) {
        self.valid = false;
        self.row_hashes.clear();
        self.links.clear();
    }

    fn refresh(&mut self, write: impl FnOnce(&mut String, &mut Vec<std::ops::Range<usize>>)) {
        if self.valid {
            return;
        }
        write(&mut self.text, &mut self.links);
        compute_row_hashes(&self.text, &mut self.row_hashes);
        self.valid = true;
    }

    fn finalize_from(&mut self, current: &Self) {
        if current.valid {
            self.text.clone_from(&current.text);
            self.row_hashes.clone_from(&current.row_hashes);
            self.valid = true;
        } else {
            self.invalidate();
        }
    }
}

#[derive(Default)]
struct TextCachePair {
    current: TextCache,
    previous: TextCache,
}

impl TextCachePair {
    fn comparison(&self, evicted_rows: usize) -> (&str, &str, &[u64], &[u64]) {
        debug_assert!(self.current.valid);
        debug_assert!(self.previous.valid);
        let evicted_rows = evicted_rows.min(self.previous.row_hashes.len());
        let previous_byte_offset = row_byte_offset(&self.previous.text, evicted_rows);
        (
            &self.previous.text[previous_byte_offset..],
            &self.current.text,
            &self.previous.row_hashes[evicted_rows..],
            &self.current.row_hashes,
        )
    }
}

#[derive(Default)]
struct TextCaches {
    full: TextCachePair,
    document: TextCachePair,
}

impl TextCaches {
    fn invalidate_current(&mut self) {
        self.full.current.invalidate();
        self.document.current.invalidate();
    }

    fn invalidate_previous(&mut self) {
        self.full.previous.invalidate();
        self.document.previous.invalidate();
    }

    fn finalize(&mut self) {
        self.full.previous.finalize_from(&self.full.current);
        self.document.previous.finalize_from(&self.document.current);
    }
}

#[derive(Default)]
struct ApplicationAccessibilityState {
    session: ApplicationAccessibilitySession,
    pending_announcement: Option<ViewRevision>,
    policy_floor: ViewRevision,
    live_policy: ApplicationAccessibilityPolicy,
    presented_policy: ApplicationAccessibilityPolicy,
    pending_speech: VecDeque<PendingApplicationSpeech>,
    pending_speech_bytes: usize,
    internal: bool,
    semantic_indent_level: u16,
}

impl ApplicationAccessibilityState {
    fn active_policy(&self, presentation_tracking: bool) -> ApplicationAccessibilityPolicy {
        if !self.internal && self.session.status() != SessionStatus::Enabled {
            return ApplicationAccessibilityPolicy::default();
        }
        if presentation_tracking {
            self.presented_policy
        } else {
            self.live_policy
        }
    }

    fn live_policy(&self) -> ApplicationAccessibilityPolicy {
        self.live_policy
    }

    fn presented_policy(&self) -> ApplicationAccessibilityPolicy {
        self.presented_policy
    }

    fn apply_presented_policy(
        &mut self,
        accessibility_epoch_is_current: bool,
        frame_revision: ViewRevision,
        policy: ApplicationAccessibilityPolicy,
    ) {
        self.presented_policy =
            if accessibility_epoch_is_current && frame_revision >= self.policy_floor {
                policy
            } else {
                ApplicationAccessibilityPolicy::default()
            };
    }

    fn is_internal(&self) -> bool {
        self.internal
    }

    fn set_internal_policy(&mut self, semantic: bool) {
        self.internal = true;
        self.live_policy = ApplicationAccessibilityPolicy {
            suppress_auto_read: semantic,
            suppress_cursor_tracking: semantic,
        };
    }

    fn toggle(&mut self) -> SessionStatus {
        let status = self.session.toggle();
        if status == SessionStatus::Muted {
            self.pending_announcement = None;
            self.clear_speech();
        }
        status
    }

    fn move_session_from(&mut self, shadow: &mut Self, live_revision: ViewRevision) {
        self.live_policy = shadow.live_policy;
        self.session = std::mem::take(&mut shadow.session);
        self.pending_announcement = shadow.pending_announcement.take().map(|_| live_revision);
    }

    fn carry_pending_for_presentation_handoff(
        &mut self,
        epoch_generation: u64,
        presented_revision: ViewRevision,
    ) {
        if self.internal {
            // Internal views can describe their initial state before the
            // scheduler takes ownership. Carry those unpresented messages
            // into the new epoch; delivery still waits for a render receipt.
            for pending in &mut self.pending_speech {
                pending.epoch_generation = epoch_generation;
            }
        }
        if let Some(pending) = &mut self.pending_announcement {
            *pending = presented_revision;
        }
    }

    fn take_announcement(&mut self, through_revision: ViewRevision) -> bool {
        if self
            .pending_announcement
            .is_some_and(|pending| pending <= through_revision)
        {
            self.pending_announcement = None;
            true
        } else {
            false
        }
    }

    fn queue_internal_speech(
        &mut self,
        epoch_generation: u64,
        revision: ViewRevision,
        speech: ApplicationAccessibilitySpeech,
    ) {
        debug_assert!(self.internal);
        self.queue_application_speech(epoch_generation, revision, speech);
    }

    fn take_presented_speech(
        &mut self,
        epoch_generation: u64,
        through_revision: ViewRevision,
    ) -> Vec<ApplicationAccessibilitySpeech> {
        let mut speech = Vec::new();
        while self.pending_speech.front().is_some_and(|pending| {
            pending.epoch_generation < epoch_generation
                || pending.epoch_generation == epoch_generation
                    && pending.revision <= through_revision
        }) {
            let pending = self.pending_speech.pop_front().expect("front was present");
            self.pending_speech_bytes = self
                .pending_speech_bytes
                .saturating_sub(pending.speech.heap_bytes());
            if pending.epoch_generation == epoch_generation {
                speech.push(pending.speech);
            }
        }
        speech
    }

    fn consume_update(
        &mut self,
        update: &mut UpdateSummary,
        retain_speech: bool,
        epoch_generation: u64,
        revision: ViewRevision,
    ) {
        let mut replies = Vec::new();
        update.effects.events.retain(|event| {
            let (content, truncated) = match event {
                TerminalEvent::TerminalContextChanged => {
                    self.session.reset_context();
                    self.clear(revision);
                    // A token invalidated within this batch must never be
                    // sent as the response to an earlier query.
                    replies.clear();
                    return false;
                }
                TerminalEvent::UnknownSequence { content, truncated }
                    if is_protocol_message(content) =>
                {
                    (content, *truncated)
                }
                _ => return true,
            };
            if !self.internal {
                match self.session.receive(content, truncated, &mut replies) {
                    Some(SessionEvent::Activated) => {
                        self.pending_announcement = Some(revision);
                    }
                    Some(SessionEvent::Command(ApplicationAccessibilityCommand::Set(policy))) => {
                        self.live_policy = policy;
                    }
                    Some(SessionEvent::Command(ApplicationAccessibilityCommand::Speak(speech)))
                        if retain_speech && self.session.status() == SessionStatus::Enabled =>
                    {
                        self.queue_application_speech(epoch_generation, revision, speech);
                    }
                    Some(SessionEvent::Command(ApplicationAccessibilityCommand::End)) => {
                        self.clear(revision);
                        replies.clear();
                    }
                    _ => {}
                }
            }
            false
        });
        update.pty_replies.extend(replies);
    }

    fn queue_application_speech(
        &mut self,
        epoch_generation: u64,
        revision: ViewRevision,
        speech: ApplicationAccessibilitySpeech,
    ) {
        self.pending_speech_bytes = self
            .pending_speech_bytes
            .saturating_add(speech.heap_bytes());
        self.pending_speech.push_back(PendingApplicationSpeech {
            epoch_generation,
            revision,
            speech,
        });
        while self.pending_speech.len() > APPLICATION_SPEECH_MAX_ENTRIES
            || self.pending_speech_bytes > APPLICATION_SPEECH_MAX_BYTES
        {
            let Some(discarded) = self.pending_speech.pop_front() else {
                break;
            };
            self.pending_speech_bytes = self
                .pending_speech_bytes
                .saturating_sub(discarded.speech.heap_bytes());
        }
    }

    fn clear(&mut self, revision: ViewRevision) {
        self.pending_announcement = None;
        self.policy_floor = revision;
        self.presented_policy = ApplicationAccessibilityPolicy::default();
        self.live_policy = ApplicationAccessibilityPolicy::default();
        self.clear_speech();
    }

    fn clear_speech(&mut self) {
        self.pending_speech.clear();
        self.pending_speech_bytes = 0;
        self.semantic_indent_level = 0;
    }

    fn semantic_indentation_changed(&mut self, level: u16) -> bool {
        let changed = level != self.semantic_indent_level;
        self.semantic_indent_level = level;
        changed
    }
}

enum ReviewActivationTransition {
    FollowApplicationCursor {
        clear_mark: bool,
    },
    RestorePrimarySelection {
        scrollback: usize,
        cursor: (u16, u16),
    },
    PreserveCurrent,
}

struct ReviewCursorState {
    navigation: [crate::review::navigation::SharedNavigation; 2],
    position: (u16, u16),
    context_initialized: bool,
    context_screen: crate::terminal::ScreenIdentity,
    saved_primary_selection: Option<ReviewSelection>,
    follow_pending: bool,
    screen_transition_pending: bool,
    scrollback: usize,
    mark: Option<GhosttyReviewMark>,
    indent_level: u16,
}

impl ReviewCursorState {
    fn new(position: (u16, u16), context_screen: crate::terminal::ScreenIdentity) -> Self {
        Self {
            navigation: Default::default(),
            position,
            context_initialized: false,
            context_screen,
            saved_primary_selection: None,
            follow_pending: false,
            screen_transition_pending: false,
            scrollback: 0,
            mark: None,
            indent_level: 0,
        }
    }

    fn position(&self) -> (u16, u16) {
        self.position
    }

    fn set_position(&mut self, position: (u16, u16)) {
        self.position = position;
    }

    fn set_row(&mut self, row: u16) {
        self.position.0 = row;
    }

    fn set_col(&mut self, col: u16) {
        self.position.1 = col;
    }

    fn scrollback(&self) -> usize {
        self.scrollback
    }

    fn effective_scrollback(&self, read_state: &AccessibilityReadState) -> usize {
        match read_state {
            AccessibilityReadState::Frozen {
                review_scrollback, ..
            } => *review_scrollback,
            AccessibilityReadState::Live => self.scrollback,
        }
    }

    fn set_scrollback(&mut self, scrollback: usize) {
        self.scrollback = scrollback;
    }

    fn clamp_live_scrollback(&mut self, history_len: usize) {
        self.scrollback = self.scrollback.min(history_len);
    }

    fn follow_pending(&self) -> bool {
        self.follow_pending
    }

    fn set_follow_pending(&mut self, pending: bool) {
        self.follow_pending = pending;
    }

    fn screen_transition_pending(&self) -> bool {
        self.screen_transition_pending
    }

    fn note_screen_transition(&mut self) {
        self.screen_transition_pending = true;
    }

    fn cancel_pending_screen_transition_follow(&mut self) {
        self.screen_transition_pending = false;
        self.follow_pending = false;
    }

    fn update_follow_pending_for_live_cursor(
        &mut self,
        live_cursor: (u16, u16),
        prev_cursor: (u16, u16),
    ) {
        self.follow_pending = live_cursor != prev_cursor || self.screen_transition_pending;
    }

    fn update_follow_pending_after_finalize(&mut self, frozen: bool) {
        self.follow_pending = !frozen && self.screen_transition_pending;
    }

    fn update_follow_pending_after_follow(&mut self, frozen: bool, cursor_line_has_text: bool) {
        if !frozen && cursor_line_has_text {
            self.screen_transition_pending = false;
        }
        self.follow_pending = !frozen && self.screen_transition_pending;
    }

    fn clamp_position(position: (u16, u16), size: (u16, u16)) -> (u16, u16) {
        (
            min(position.0, size.0.saturating_sub(1)),
            min(position.1, size.1.saturating_sub(1)),
        )
    }

    fn clamp_and_clear_displaced_mark(
        &mut self,
        size: (u16, u16),
        read_state: &mut AccessibilityReadState,
    ) {
        let clamped = Self::clamp_position(self.position, size);
        if clamped != self.position {
            self.position = clamped;
            self.clear_mark(read_state);
        }
    }

    fn clear_mark(&mut self, read_state: &mut AccessibilityReadState) {
        self.mark = None;
        if let AccessibilityReadState::Frozen {
            review_mark,
            review_mark_changed,
            ..
        } = read_state
        {
            *review_mark = None;
            *review_mark_changed = true;
        }
    }

    fn clear_live_mark(&mut self) {
        self.mark = None;
    }

    fn set_mark(
        &mut self,
        position: HistoryPosition,
        read_state: &mut AccessibilityReadState,
        engine: &mut GhosttyEngine,
    ) {
        if let AccessibilityReadState::Frozen {
            review_mark,
            review_mark_changed,
            ..
        } = read_state
        {
            *review_mark = Some(position);
            *review_mark_changed = true;
            return;
        }
        self.mark = Some(
            engine
                .track_review_mark(position)
                .unwrap_or_else(|error| panic!("could not track Ghostty review mark: {error}")),
        );
    }

    fn mark_position(
        &self,
        read_state: &AccessibilityReadState,
        engine: &GhosttyEngine,
    ) -> Option<HistoryPosition> {
        if let AccessibilityReadState::Frozen { review_mark, .. } = read_state {
            return *review_mark;
        }
        self.mark.as_ref().and_then(|mark| {
            engine
                .review_mark_position(mark)
                .unwrap_or_else(|error| panic!("could not resolve Ghostty review mark: {error}"))
        })
    }

    fn history_position(&self, scrollback_len: usize, scrollback: usize) -> HistoryPosition {
        HistoryPosition {
            row: scrollback_len
                .saturating_sub(scrollback)
                .saturating_add(usize::from(self.position.0)),
            col: self.position.1,
        }
    }

    #[cfg(test)]
    fn resolve_history_position(
        position: HistoryPosition,
        history_len: usize,
        current_scrollback: usize,
        size: (u16, u16),
    ) -> (usize, (u16, u16)) {
        let last_row = usize::from(size.0.saturating_sub(1));
        let max_history_row = history_len.saturating_add(last_row);
        let target_row = position.row.min(max_history_row);
        let current_start = history_len.saturating_sub(current_scrollback);
        let current_end = current_start.saturating_add(last_row);

        let visible_start = if target_row < current_start {
            target_row
        } else if target_row > current_end {
            target_row.saturating_sub(last_row)
        } else {
            current_start
        };
        let scrollback = history_len.saturating_sub(visible_start);
        let cursor = (
            target_row.saturating_sub(visible_start) as u16,
            position.col.min(size.1.saturating_sub(1)),
        );
        (scrollback, cursor)
    }

    fn mark_context_active(&mut self, screen: crate::terminal::ScreenIdentity) {
        self.context_initialized = true;
        self.context_screen = screen;
    }

    fn plan_activation(
        &mut self,
        current_screen: crate::terminal::ScreenIdentity,
        current_scrollback: usize,
    ) -> ReviewActivationTransition {
        // Review context remembers the screen which was active when this view
        // was last visited even if hidden output has since advanced the speech
        // baseline independently.
        let previous_screen = self.context_screen;
        if previous_screen != current_screen {
            let transition = match (previous_screen, current_screen) {
                (
                    crate::terminal::ScreenIdentity::Primary,
                    crate::terminal::ScreenIdentity::Alternate,
                ) => {
                    self.saved_primary_selection = Some(ReviewSelection {
                        scrollback: current_scrollback,
                        cursor: self.position,
                    });
                    ReviewActivationTransition::FollowApplicationCursor { clear_mark: true }
                }
                (
                    crate::terminal::ScreenIdentity::Alternate,
                    crate::terminal::ScreenIdentity::Primary,
                ) => {
                    if let Some(selection) = self.saved_primary_selection.take() {
                        ReviewActivationTransition::RestorePrimarySelection {
                            scrollback: selection.scrollback,
                            cursor: selection.cursor,
                        }
                    } else {
                        ReviewActivationTransition::FollowApplicationCursor { clear_mark: true }
                    }
                }
                _ => ReviewActivationTransition::FollowApplicationCursor { clear_mark: true },
            };
            self.context_initialized = true;
            self.context_screen = current_screen;
            transition
        } else if !self.context_initialized {
            self.context_initialized = true;
            ReviewActivationTransition::FollowApplicationCursor { clear_mark: false }
        } else {
            // Output received while another view was active may have queued a
            // follow. Reactivating this already-initialized context restores
            // its saved review position; later visible output can queue a new
            // follow in the usual way.
            self.follow_pending = false;
            ReviewActivationTransition::PreserveCurrent
        }
    }

    fn capture_navigation(
        &self,
        snapshot: &TerminalSnapshot,
        current: bool,
    ) -> (
        crate::review::navigation::SharedNavigation,
        crate::review::navigation::NavigationCapture,
    ) {
        let navigation = self.navigation[usize::from(snapshot.alternate_screen())].clone();
        // The parser may be ahead of the physical receipt. New marks from that
        // old snapshot remain local to Review, but must not claim live identity.
        let capture = navigation.borrow_mut().capture(
            snapshot.history_origin,
            snapshot.scrollback.len() + snapshot.rows.len(),
            current,
        );
        (navigation, capture)
    }

    fn invalidate_navigation_for_update(
        &self,
        old_screen_index: usize,
        old_live_start: usize,
        old_cursor_row: usize,
        live_end: usize,
        update: &UpdateSummary,
    ) {
        if update.screen_before == update.screen_after && live_end < old_live_start {
            self.navigation[old_screen_index]
                .borrow_mut()
                .invalidate_from(0);
        } else if update.output_report_structural
            || update.screen_before != update.screen_after
            || (live_end == old_live_start
                && update.operations.iter().any(|operation| {
                    matches!(
                        operation,
                        crate::terminal::TerminalOperation::ScrollUp { .. }
                            | crate::terminal::TerminalOperation::ScrollDown { .. }
                    )
                }))
        {
            self.navigation[old_screen_index]
                .borrow_mut()
                .invalidate_from(old_live_start);
            if update.screen_before != update.screen_after {
                // Alternate screen entry can clear/recreate its grid. Never
                // infer identity merely because replacement text is equal.
                self.navigation[1].borrow_mut().invalidate_from(0);
            }
        } else {
            // A run's boundary precedes its text, including when the observer
            // coalesces a line feed with subsequent printing. Count that
            // boundary before locating the first row that can be changed.
            let mut leading_lines = 0;
            for run in &update.printed_runs {
                if run.boundary == crate::terminal::PrintBoundary::LineFeed {
                    leading_lines += 1;
                }
                if !run.text.is_empty() {
                    self.navigation[old_screen_index]
                        .borrow_mut()
                        .invalidate_from(old_cursor_row.saturating_add(leading_lines));
                    break;
                }
            }
        }
    }

    fn invalidate_all_navigation(&self) {
        for navigation in &self.navigation {
            navigation.borrow_mut().invalidate_from(0);
        }
    }

    fn translate_live_scrollback(
        &mut self,
        old_scrollback: usize,
        old: Option<&TerminalSnapshot>,
        new: Option<&TerminalSnapshot>,
    ) {
        self.scrollback = if old_scrollback == 0 {
            0
        } else {
            Self::translate_scrollback_offset(
                old_scrollback,
                old.expect("review translation captured the old viewport"),
                new.expect("review translation captured the live viewport"),
            )
        };
    }

    fn translate_live_selection(
        &mut self,
        old_scrollback: usize,
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) {
        let (scrollback, position) =
            Self::translate_review_selection(old_scrollback, self.position, old, new);
        self.scrollback = scrollback;
        self.position = position;
    }

    fn history_window_end(snapshot: &TerminalSnapshot) -> usize {
        snapshot
            .history_origin
            .saturating_add(snapshot.scrollback_extent)
    }

    fn translate_scrollback_offset(
        scrollback: usize,
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) -> usize {
        if scrollback == 0 {
            return 0;
        }
        let old_top =
            Self::history_window_end(old).saturating_sub(scrollback.min(old.scrollback_extent));
        let new_start = new.history_origin;
        let new_end = Self::history_window_end(new);
        let new_top = old_top.clamp(new_start, new_end);
        new_end.saturating_sub(new_top).min(new.scrollback_extent)
    }

    fn translate_review_selection(
        scrollback: usize,
        cursor: (u16, u16),
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) -> (usize, (u16, u16)) {
        let new_rows = new.size().0;
        let new_cols = new.size().1;
        let clamped_cursor = Self::clamp_position(cursor, (new_rows, new_cols));
        if scrollback == 0 {
            return (0, clamped_cursor);
        }
        if old.screen != new.screen || old.size() != new.size() {
            return (
                Self::translate_scrollback_offset(scrollback, old, new),
                clamped_cursor,
            );
        }

        let old_top =
            Self::history_window_end(old).saturating_sub(scrollback.min(old.scrollback_extent));
        let selected = old_top.saturating_add(usize::from(cursor.0)).clamp(
            new.history_origin,
            Self::history_window_end(new).saturating_add(usize::from(new_rows.saturating_sub(1))),
        );
        let new_top = selected
            .saturating_sub(usize::from(cursor.0))
            .clamp(new.history_origin, Self::history_window_end(new));
        let new_scrollback = Self::history_window_end(new)
            .saturating_sub(new_top)
            .min(new.scrollback_extent);
        let new_cursor_row = selected
            .saturating_sub(new_top)
            .min(usize::from(new_rows.saturating_sub(1))) as u16;
        (new_scrollback, (new_cursor_row, clamped_cursor.1))
    }

    fn translate_history_position(
        position: HistoryPosition,
        old: &TerminalSnapshot,
        new: &TerminalSnapshot,
    ) -> Option<HistoryPosition> {
        if old.screen != new.screen || old.size() != new.size() {
            return None;
        }
        let absolute_row = old.history_origin.checked_add(position.row)?;
        let row = absolute_row.checked_sub(new.history_origin)?;
        let logical_rows = new
            .scrollback_extent
            .checked_add(usize::from(new.size().0))?;
        (row < logical_rows).then(|| HistoryPosition {
            row,
            col: position.col.min(new.size().1.saturating_sub(1)),
        })
    }

    fn update_indentation_level(&mut self, found: Option<u16>) -> (u16, bool) {
        let indent_level = found.unwrap_or(self.indent_level);
        let changed = indent_level != self.indent_level;
        self.indent_level = indent_level;
        (indent_level, changed)
    }

    fn move_up(&mut self, screen: &TerminalSnapshot, skip_blank_lines: bool) -> bool {
        if self.position.0 == 0 {
            return false;
        }
        if !skip_blank_lines {
            self.position.0 -= 1;
            return true;
        }

        let row = self.position.0;
        let last_col = screen.size().1 - 1;
        self.position.0 = screen
            .rfind_cell(CellExt::is_in_word, 0, 0, row - 1, last_col)
            .map_or(row, |(row, _)| row);

        self.position.0 != row
    }

    fn move_down(&mut self, screen: &TerminalSnapshot, skip_blank_lines: bool) -> bool {
        let (rows, cols) = screen.size();
        let last_row = rows - 1;
        if self.position.0 == last_row {
            return false;
        }
        if !skip_blank_lines {
            self.position.0 += 1;
            return true;
        }

        let row = self.position.0;
        let last_col = cols - 1;
        self.position.0 = screen
            .find_cell(CellExt::is_in_word, row + 1, 0, last_row, last_col)
            .map_or(row, |(row, _)| row);

        self.position.0 != row
    }

    fn move_prev_word(&mut self, screen: &TerminalSnapshot) -> bool {
        let (row, col) = self.position;
        // First, find the beginning of this word.
        let col = screen.find_word_start(row, col);
        if col == 0 {
            // The current word was the first.
            // Just move to the beginning of the line.
            self.position.1 = 0;
            return false;
        }

        // Now, find the start of the previous word and move to it.
        let col = screen.find_word_start(row, col - 1);
        self.position.1 = col;
        true
    }

    fn move_next_word(&mut self, screen: &TerminalSnapshot) -> bool {
        let last = screen.size().1 - 1;
        let (row, col) = self.position;
        // First, find the end of this word.
        let col = screen.find_word_end(row, col);
        if col >= last {
            // The current word was the last.
            return false;
        }

        self.position.1 = col + 1;
        true
    }

    fn move_left(&mut self, screen: &TerminalSnapshot) -> bool {
        if self.position.1 == 0 {
            return false;
        }
        if let Some((row, col)) = screen.rfind_cell(
            |c| !c.is_wide_continuation(),
            self.position.0,
            0,
            self.position.0,
            self.position.1 - 1,
        ) {
            self.position = (row, col);
            true
        } else {
            false
        }
    }

    fn move_right(&mut self, screen: &TerminalSnapshot) -> bool {
        let last_col = screen.size().1 - 1;
        if self.position.1 >= last_col {
            return false;
        }

        if let Some((row, col)) = screen.find_cell(
            |c| !c.is_wide_continuation(),
            self.position.0,
            self.position.1 + 1,
            self.position.0,
            last_col,
        ) {
            self.position = (row, col);
            true
        } else {
            false
        }
    }
}

pub struct View {
    view_id: ViewId,
    program_status: crate::program_status::ProgramStatusTracker,
    presented_location_program: crate::presentation::LocationProgram,
    presentation_tracking: bool,
    live_revision: ViewRevision,
    presented_revision: ViewRevision,
    finalized_presented_revision: ViewRevision,
    live_accessibility_epoch: AccessibilityEpoch,
    accessibility_epoch_floor_generation: u64,
    presented_accessibility_epoch: AccessibilityEpoch,
    presented_accessibility_evidence_revision: ViewRevision,
    presented_accessibility_evidence_exact: bool,
    presented_accessibility_requires_snapshot_diff: bool,
    application_accessibility: ApplicationAccessibilityState,
    accessibility_journal: AccessibilityJournal,
    completed_linear_record_cache: Option<CompletedLinearRecordCache>,
    completed_linear_record_report: String,
    completed_linear_record_presented: String,
    live_revision_synchronized_output_closed: bool,
    presented_revision_synchronized_output_closed: bool,
    live_revision_cursor_restored: bool,
    presented_revision_cursor_restored: bool,
    live_history_revision: u64,
    presented_history_revision: u64,
    presented_history_basis: PresentedHistoryBasis,
    shared_live_history: Option<Arc<PresentedHistoryDelta>>,
    application_context_epoch: u64,
    application_transaction_open: bool,
    unpresented_synchronized_output: bool,
    engine: GhosttyEngine,
    committed_snapshot: TerminalSnapshot,
    accessibility_read_state: AccessibilityReadState,
    media: PaneMediaStore,
    /// Cumulative parser metadata for standalone Views, where parsing is also
    /// the accessibility publication boundary. Presentation-tracked Views use
    /// the bounded revision journal and `presented_update` exclusively; keeping
    /// a second cumulative copy here would grow without bound under physical
    /// terminal backpressure.
    standalone_update: UpdateSummary,
    /// Parser metadata which is safe to use with the currently presented
    /// accessibility snapshot. Snapshot-diff fallbacks retain only fixed-size
    /// structural provenance; transient printed text remains excluded.
    presented_update: UpdateSummary,
    accessibility_update_generation: u64,
    prev_screen: TerminalSnapshot,
    prev_screen_time: u128,
    review_cursor: ReviewCursorState,
    accessibility_screen_transition_pending: bool,
    accessible_document_comparison_epoch: u64,
    accessible_primary_checkpoint: Option<AccessibleDocumentCheckpoint>,
    accessible_alternate_checkpoint: Option<AccessibleDocumentCheckpoint>,
    accessible_document_screen: crate::terminal::ScreenIdentity,
    accessible_document_context_active: bool,
    accessible_document_activation_unfinalized: bool,
    accessible_document_reintroduction_pending: bool,
    retained_history_len: usize,
    application_cursor_indent_level: u16,
    fallback_semantic_input: Option<FallbackSemanticInput>,
    text_caches: TextCaches,
}

impl View {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self::new_with_scrollback(rows, cols, SCROLLBACK_LINES)
    }

    fn new_with_scrollback(rows: u16, cols: u16, scrollback_lines: usize) -> Self {
        let mut engine =
            GhosttyEngine::new_with_scrollback(rows.max(1), cols.max(1), scrollback_lines)
                .unwrap_or_else(|error| {
                    panic!("could not create Ghostty terminal engine: {error}")
                });
        let committed_snapshot = engine.snapshot_with_history();
        let cursor_position = committed_snapshot.cursor_position();
        let committed_screen = committed_snapshot.screen;
        let prev_screen = committed_snapshot.clone();
        let presented_history_basis = PresentedHistoryBasis::from_snapshot(&committed_snapshot);
        View {
            program_status: Default::default(),
            presented_location_program: Default::default(),
            view_id: ViewId(NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed)),
            presentation_tracking: false,
            live_revision: ViewRevision(0),
            presented_revision: ViewRevision(0),
            finalized_presented_revision: ViewRevision(0),
            live_accessibility_epoch: AccessibilityEpoch {
                generation: 1,
                start_revision: ViewRevision(0),
            },
            accessibility_epoch_floor_generation: 1,
            presented_accessibility_epoch: AccessibilityEpoch {
                generation: 1,
                start_revision: ViewRevision(0),
            },
            presented_accessibility_evidence_revision: ViewRevision(0),
            presented_accessibility_evidence_exact: true,
            presented_accessibility_requires_snapshot_diff: false,
            application_accessibility: ApplicationAccessibilityState::default(),
            accessibility_journal: AccessibilityJournal::default(),
            completed_linear_record_cache: None,
            completed_linear_record_report: String::new(),
            completed_linear_record_presented: String::new(),
            live_revision_synchronized_output_closed: false,
            presented_revision_synchronized_output_closed: false,
            live_revision_cursor_restored: false,
            presented_revision_cursor_restored: false,
            live_history_revision: 0,
            presented_history_revision: 0,
            presented_history_basis,
            shared_live_history: None,
            application_context_epoch: 1,
            application_transaction_open: false,
            unpresented_synchronized_output: false,
            engine,
            committed_snapshot,
            accessibility_read_state: AccessibilityReadState::Live,
            media: PaneMediaStore::new(Default::default()),
            standalone_update: UpdateSummary::default(),
            presented_update: UpdateSummary::default(),
            accessibility_update_generation: 1,
            prev_screen,
            prev_screen_time: 0,
            review_cursor: ReviewCursorState::new(cursor_position, committed_screen),
            accessibility_screen_transition_pending: false,
            accessible_document_comparison_epoch: 1,
            accessible_primary_checkpoint: None,
            accessible_alternate_checkpoint: None,
            accessible_document_screen: committed_screen,
            accessible_document_context_active: false,
            accessible_document_activation_unfinalized: false,
            accessible_document_reintroduction_pending: false,
            retained_history_len: 0,
            application_cursor_indent_level: 0,
            fallback_semantic_input: None,
            text_caches: TextCaches::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_scrollback_for_test(
        rows: u16,
        cols: u16,
        scrollback_lines: usize,
    ) -> Self {
        Self::new_with_scrollback(rows, cols, scrollback_lines)
    }

    /// Processes new changes, updating the internal screen representation
    pub fn process_changes(&mut self, buf: &[u8]) {
        let _ = self.process_changes_inner(buf, false, true);
    }

    /// Processes one parser batch and returns that batch's update summary.
    ///
    /// When `retain_for_accessibility` is true, print and cell-write provenance
    /// move into the accessibility owner instead of being cloned. Standalone
    /// views merge that subset into their pending summary; presentation-tracked
    /// views append it to the bounded receipt journal. The returned
    /// renderer/effect delta retains its damage rows but not that
    /// accessibility-only evidence.
    /// Callers which need only the immediate delta leave retention false, so
    /// shadow panes retain no cumulative vectors.
    pub(crate) fn process_changes_with_batch(
        &mut self,
        buf: &[u8],
        retain_for_accessibility: bool,
    ) -> UpdateSummary {
        self.process_changes_inner(buf, true, retain_for_accessibility)
            .expect("a requested terminal batch summary is always captured")
    }

    fn process_changes_inner(
        &mut self,
        buf: &[u8],
        capture_batch: bool,
        retain_for_accessibility: bool,
    ) -> Option<UpdateSummary> {
        if self.presentation_tracking {
            self.freeze_current_accessibility();
        }
        let old_review_scrollback = self.review_cursor.scrollback();
        let needs_live_snapshot_copy = !self.presentation_tracking || old_review_scrollback != 0;
        let old_history_origin = self.engine.snapshot().history_origin;
        let old_live_start = old_history_origin + self.engine.snapshot().scrollback_extent;
        let old_screen_index = usize::from(self.engine.snapshot().alternate_screen());
        let old_scrollback_extent = self.engine.snapshot().scrollback_extent;
        let old_live_snapshot = needs_live_snapshot_copy.then(|| self.engine.snapshot().clone());
        let was_synchronized = self.engine.snapshot().modes.synchronized_output;
        let accessible_scrollback_before = if self.presentation_tracking {
            0
        } else {
            self.scrollback()
        };
        let review_mark_before = if self.presentation_tracking {
            None
        } else {
            self.review_mark_position()
        };

        // Output is always interpreted against the live drawing screen. The
        // selected review viewport is restored afterward.
        self.engine.select_viewport(Viewport::Live);
        let old_cursor_row = old_live_start + usize::from(self.engine.snapshot().cursor.row);
        let mut update = GhosttyEngine::advance_update(&mut self.engine, buf);
        let live_end =
            self.engine.snapshot().history_origin + self.engine.snapshot().scrollback_extent;
        self.review_cursor.invalidate_navigation_for_update(
            old_screen_index,
            old_live_start,
            old_cursor_row,
            live_end,
            &update,
        );
        let synchronized_output_open_snapshot =
            self.engine.take_synchronized_output_open_snapshot();
        let synchronized = update.synchronized_output;
        let synchronized_output_closed = update.synchronized_output_closed;
        let cursor_visibility_restored = update.cursor_visibility_restored;
        self.application_transaction_open = synchronized;
        let synchronized_transaction_activity =
            was_synchronized || synchronized || update.synchronized_output_opened;
        let live_history_origin = self.engine.snapshot().history_origin;
        let live_scrollback_extent = self.engine.snapshot().scrollback_extent;
        let live_snapshot = needs_live_snapshot_copy.then(|| self.engine.snapshot().clone());
        let screen_transition = update.screen_before != update.screen_after;
        let application_context_reset = update
            .effects
            .events
            .iter()
            .any(|event| matches!(event, TerminalEvent::TerminalContextChanged));
        if update.terminal_reset {
            // Reset destroys the backend's row identity even when the visible
            // geometry and screen selector happen to remain unchanged.
            self.invalidate_accessible_document_comparison();
        }
        let batch_history_changed = update.history_changed
            || live_scrollback_extent != old_scrollback_extent
            || live_history_origin != old_history_origin
            || screen_transition;
        if self.presentation_tracking && batch_history_changed {
            self.live_history_revision = self
                .live_history_revision
                .checked_add(1)
                .expect("view history presentation revision exhausted");
        }
        if screen_transition {
            self.review_cursor.note_screen_transition();
        }
        if self.presentation_tracking && application_context_reset {
            // A primary/alternate handoff or terminal reset is a new
            // accessibility context. Keep older journal entries alive for
            // already-captured receipts, but tag this update and every later
            // one with a fresh epoch so evidence cannot cross the boundary.
            self.begin_accessibility_epoch();
        }
        if application_context_reset {
            self.application_context_epoch = self
                .application_context_epoch
                .checked_add(1)
                .expect("view application context epoch exhausted");
        }
        let application_revision = if self.presentation_tracking {
            ViewRevision(self.live_revision.0.saturating_add(1))
        } else {
            self.live_revision
        };
        self.application_accessibility.consume_update(
            &mut update,
            retain_for_accessibility,
            self.live_accessibility_epoch.generation,
            application_revision,
        );
        if self.presentation_tracking {
            for write in &mut update.cell_writes {
                write.revision = application_revision.0;
            }
        }
        // This boundary flag drives the scheduler for the just-observed PTY
        // batch; unlike damage and printed runs it must not stay sticky until
        // speech finalization.
        let mut accessibility_evidence = None;
        let batch_update = if capture_batch {
            if retain_for_accessibility {
                if self.presentation_tracking {
                    accessibility_evidence =
                        Some(take_normalized_accessibility_evidence(&mut update, true));
                    // The renderer owns this exact batch while the bounded
                    // journal owns the accessibility subset. Do not also retain
                    // a cumulative legacy summary while a receipt is pending.
                    Some(update)
                } else {
                    // Standalone callers have no later physical receipt. Keep
                    // their established cumulative summary contract, while the
                    // returned clone remains the exact renderer/effect batch.
                    let mut batch_update = update.clone();
                    batch_update.cell_writes.clear();
                    update.operations.clear();
                    self.standalone_update.synchronized_output_opened = false;
                    self.standalone_update.merge(update);
                    Some(batch_update)
                }
            } else {
                // There is no accessibility consumer for this pane. Move the
                // renderer/effect facts to their immediate consumer, but drop
                // print provenance which neither consumer uses. Leave no
                // cumulative vectors behind.
                update.printed_runs.clear();
                update.cell_writes.clear();
                update.linear_output_effect = crate::terminal::LinearOutputEffect::Preserve;
                self.standalone_update = UpdateSummary::default();
                if !self.presentation_tracking {
                    self.advance_accessibility_update_generation();
                }
                Some(update)
            }
        } else {
            if self.presentation_tracking {
                accessibility_evidence =
                    Some(take_normalized_accessibility_evidence(&mut update, false));
            } else {
                self.standalone_update.synchronized_output_opened = false;
                self.standalone_update.merge(update);
            }
            None
        };
        if self.presentation_tracking {
            self.live_revision_synchronized_output_closed = synchronized_output_closed;
            self.live_revision_cursor_restored = cursor_visibility_restored;
            self.advance_live_revision();
            self.unpresented_synchronized_output |= synchronized_transaction_activity;
            if let Some(evidence) = accessibility_evidence {
                self.append_accessibility_evidence(evidence, synchronized_transaction_activity);
            } else {
                // A non-accessible shadow update deliberately has no retained
                // parser facts. Mark the hole so a later receipt can use the
                // exact snapshot but cannot mistake surrounding facts for a
                // complete summary.
                self.accessibility_journal.note_gap(self.live_revision);
            }
        }
        // A repaint is not itself a cursor move. Full-screen applications
        // commonly redraw a spinner or prompt in place; treating every such
        // update as movement pulls a manually positioned review cursor back
        // to the application cursor. Compare the final live cursor with the
        // last finalized cursor so fragmented real moves still follow.
        if !synchronized {
            self.review_cursor.update_follow_pending_for_live_cursor(
                self.engine.snapshot().cursor_position(),
                self.prev_screen.cursor_position(),
            );
        }
        let history_len = self.engine.scrollback_extent();
        self.retained_history_len = history_len;
        self.review_cursor.translate_live_scrollback(
            old_review_scrollback,
            old_live_snapshot.as_ref(),
            live_snapshot.as_ref(),
        );
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));

        if self.presentation_tracking {
            // The scheduler owns the publication boundary. Parsing updates
            // only the live model; accessibility stays on the last frame
            // whose complete byte transaction reached the physical terminal.
            if let AccessibilityReadState::Frozen {
                history_changed, ..
            } = &mut self.accessibility_read_state
            {
                *history_changed |= batch_history_changed;
            }
            self.review_cursor.set_follow_pending(false);
        } else if synchronized {
            if let Some(snapshot) = synchronized_output_open_snapshot {
                let snapshot = self.hydrate_open_snapshot(snapshot);
                let checkpoint_follow_pending = snapshot.cursor_position()
                    != self.prev_screen.cursor_position()
                    || snapshot.screen != self.prev_screen.screen;
                let (review_scrollback, review_cursor_position) =
                    ReviewCursorState::translate_review_selection(
                        accessible_scrollback_before,
                        self.review_cursor.position(),
                        &self.committed_snapshot,
                        &snapshot,
                    );
                let review_mark = review_mark_before.and_then(|position| {
                    ReviewCursorState::translate_history_position(
                        position,
                        &self.committed_snapshot,
                        &snapshot,
                    )
                });
                let replaced_frozen_mark = matches!(
                    self.accessibility_read_state,
                    AccessibilityReadState::Frozen {
                        review_mark_changed: true,
                        ..
                    }
                );
                if replaced_frozen_mark {
                    self.review_cursor.clear_live_mark();
                }
                self.committed_snapshot = snapshot;
                self.review_cursor.set_position(review_cursor_position);
                let screen = snapshot_at_scrollback(&self.committed_snapshot, review_scrollback);
                self.accessibility_read_state = AccessibilityReadState::Frozen {
                    screen: Box::new(screen),
                    review_scrollback,
                    review_mark: if replaced_frozen_mark {
                        None
                    } else {
                        review_mark
                    },
                    review_mark_changed: false,
                    history_changed: batch_history_changed,
                };
                // Only committed movement before the opening marker may pull
                // the review cursor. Movement after it belongs to the hidden
                // working frame and is ignored until the real close.
                self.review_cursor
                    .set_follow_pending(checkpoint_follow_pending);
            } else if !was_synchronized
                && matches!(self.accessibility_read_state, AccessibilityReadState::Live)
            {
                // Every accepted false-to-true transition should carry the
                // adapter checkpoint. Keeping the previous committed model is
                // the conservative fallback if a future backend violates that
                // contract.
                let review_scrollback =
                    old_review_scrollback.min(self.committed_snapshot.scrollback_extent);
                let screen = snapshot_at_scrollback(&self.committed_snapshot, review_scrollback);
                let checkpoint_follow_pending = self.committed_snapshot.cursor_position()
                    != self.prev_screen.cursor_position()
                    || self.committed_snapshot.screen != self.prev_screen.screen;
                self.accessibility_read_state = AccessibilityReadState::Frozen {
                    screen: Box::new(screen),
                    review_scrollback,
                    review_mark: review_mark_before,
                    review_mark_changed: false,
                    history_changed: batch_history_changed,
                };
                self.review_cursor
                    .set_follow_pending(checkpoint_follow_pending);
            } else if let AccessibilityReadState::Frozen {
                history_changed, ..
            } = &mut self.accessibility_read_state
            {
                *history_changed |= batch_history_changed;
            }
        } else if !matches!(self.accessibility_read_state, AccessibilityReadState::Live) {
            self.publish_synchronized_output(
                live_snapshot.expect("standalone view captured its live snapshot"),
                batch_history_changed,
            );
        } else {
            let live_snapshot = live_snapshot.expect("standalone view captured its live snapshot");
            self.review_cursor.translate_live_selection(
                old_review_scrollback,
                &self.committed_snapshot,
                &live_snapshot,
            );
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
            self.update_committed_snapshot(live_snapshot, batch_history_changed);
        }
        self.invalidate_visible_cache();
        // If the screen's size changed, the cursor may now be out of bounds.
        // If the review cursor moved,
        // it's because the screen was resized.
        // Clear the mark, because it's probably not where you'd expect it.
        self.review_cursor
            .clamp_and_clear_displaced_mark(self.size(), &mut self.accessibility_read_state);
        if !self.presentation_tracking {
            self.refresh_fallback_semantic_input();
        }
        batch_update
    }

    /// Advances the previous screen to match the current one,
    /// and sets its update time to now
    pub fn finalize_changes(&mut self, now_ms: u128) {
        let frozen = matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        );
        if frozen && !self.presentation_tracking {
            return;
        }
        if self.presentation_tracking
            && !self.accessibility_has_unfinalized_presentation()
            && !self.accessible_document_activation_unfinalized
        {
            return;
        }
        if self.application_accessibility.is_internal()
            && self.application_accessibility_policy().suppress_auto_read
        {
            // The internal view has already described this presentation
            // semantically. Do not defer its document introduction until a
            // later prompt switches back to ordinary diff-based reading.
            self.prepare_accessible_document_comparison();
        }
        if self.presentation_tracking || frozen {
            // The parser may already be drawing a newer frame. Advance the
            // speech baseline only to the snapshot whose render receipt has
            // completed, never to that newer live engine state. Under
            // presentation tracking, `committed_snapshot` already maintains
            // the exact presented frame and history in both Frozen and
            // caught-up Live states.
            self.prev_screen = self.committed_snapshot.clone();
        } else {
            let visible_offset = self.review_cursor.scrollback();
            self.engine.select_viewport(Viewport::Live);
            self.prev_screen = self.engine.snapshot_with_history();
            self.engine
                .select_viewport(Viewport::Scrollback(visible_offset));
        }
        self.prev_screen_time = now_ms;
        self.accessible_document_activation_unfinalized = false;
        self.completed_linear_record_cache = None;
        self.standalone_update = UpdateSummary::default();
        self.presented_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        if self.presentation_tracking {
            self.finalized_presented_revision = self.presented_revision;
            self.presented_revision_synchronized_output_closed = false;
            self.presented_revision_cursor_restored = false;
            self.presented_accessibility_evidence_revision = self.presented_revision;
            self.presented_accessibility_evidence_exact = true;
            self.presented_accessibility_requires_snapshot_diff = false;
            self.accessibility_journal
                .discard_through(self.presented_revision);
        }
        self.review_cursor
            .update_follow_pending_after_finalize(frozen);
        self.text_caches.finalize();
    }

    /// Gets the current screen backing this view
    pub fn screen(&self) -> &TerminalSnapshot {
        self.accessibility_read_state.screen(&self.engine)
    }

    /// Gets the mutable parser's current screen, bypassing the committed
    /// accessibility snapshot. Protocol handling and physical presentation
    /// use this; screen-reading commands intentionally use [`Self::screen`].
    pub(crate) fn live_screen(&self) -> &TerminalSnapshot {
        self.engine.snapshot()
    }

    /// Geometry belongs to the mutable terminal endpoint, even while
    /// accessibility intentionally retains an older committed frame.
    pub(crate) fn live_size(&self) -> (u16, u16) {
        self.live_screen().size()
    }

    /// Makes accessibility publication follow successful physical-terminal
    /// flushes instead of parser progress.
    ///
    /// The application enables this once for views which participate in its
    /// render scheduler. Standalone views intentionally retain their immediate
    /// parser-to-accessibility behavior.
    pub(crate) fn enable_presentation_tracking(&mut self) {
        if self.presentation_tracking {
            return;
        }

        self.presentation_tracking = true;
        // Any metadata accumulated before the scheduler took ownership is
        // represented by the committed snapshot established below. It must not
        // survive as an unbounded parallel log.
        self.standalone_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        self.reset_accessibility_journal_for_handoff();
        self.application_accessibility
            .carry_pending_for_presentation_handoff(
                self.live_accessibility_epoch.generation,
                self.presented_revision,
            );
        if matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        ) {
            // A synchronized transaction was already open. Its working model
            // is one revision ahead of the accessibility snapshot which was
            // visible when tracking took ownership.
            self.advance_live_revision();
            self.live_history_revision = 1;
            self.shared_live_history = None;
            self.unpresented_synchronized_output = true;
            self.append_accessibility_evidence(UpdateSummary::default(), true);
        } else {
            self.committed_snapshot = self.live_snapshot_with_history();
        }
        self.presented_history_basis =
            PresentedHistoryBasis::from_snapshot(&self.committed_snapshot);
        self.presented_revision = ViewRevision(0);
        self.presented_location_program = self.program_status.location_program();
    }

    pub(crate) fn view_id(&self) -> ViewId {
        self.view_id
    }

    /// Generation of the live terminal application context. Primary/alternate
    /// screen handoffs and terminal resets advance this even when the view and
    /// input route stay the same.
    pub(crate) fn application_context_epoch(&self) -> u64 {
        self.application_context_epoch
    }

    /// Revision which already existed when a screen-relative input intent was
    /// dispatched. A later physical receipt must advance past this boundary
    /// before it can confirm that intent; otherwise an older queued frame
    /// could be mistaken for the application's response.
    pub(crate) fn input_intent_revision_boundary(&self) -> Option<ViewRevision> {
        self.presentation_tracking.then_some(self.live_revision)
    }

    /// Revision currently visible on the physical terminal. Standalone Views
    /// do not use presentation receipts and deliberately have no revision
    /// gate.
    pub(crate) fn accessibility_revision(&self) -> Option<ViewRevision> {
        self.presentation_tracking
            .then_some(self.presented_revision)
    }

    /// Captures the exact authoritative model associated with the render
    /// currently being enqueued. The scheduler carries this frame alongside
    /// the render bytes, so replacement and backpressure cannot accidentally
    /// publish a newer model when an older transaction completes.
    pub(crate) fn capture_live_presentation_frame(
        &mut self,
        surface_id: SurfaceId,
    ) -> PresentedViewFrame {
        debug_assert!(self.presentation_tracking);
        let snapshot = self.with_live_screen(|view| view.live_screen().clone());
        let history_basis = PresentedHistoryBasis::from_snapshot(&snapshot);
        let history = self.presentation_history_if_changed();
        let live_policy = self.application_accessibility.live_policy();
        PresentedViewFrame {
            view_id: self.view_id,
            revision: self.live_revision,
            surface_id,
            snapshot,
            location_program: self.program_status.location_program(),
            history_revision: self.live_history_revision,
            history_basis,
            history,
            accessibility_epoch: self.live_accessibility_epoch,
            application_auto_read_suppressed: live_policy.suppress_auto_read,
            application_cursor_tracking_suppressed: live_policy.suppress_cursor_tracking,
            synchronized_output_closed: self.live_revision_synchronized_output_closed,
            cursor_visibility_restored: self.live_revision_cursor_restored,
        }
    }

    /// Captures the committed viewport used by a compositor transition while
    /// the mutable application model is held. This keeps accessibility
    /// geometry and cropping aligned with the pixels in that transition
    /// without publishing the application's newer working revision.
    pub(crate) fn capture_committed_presentation_frame(
        &mut self,
        surface_id: SurfaceId,
    ) -> PresentedViewFrame {
        debug_assert!(self.presentation_tracking);
        let history_basis = self.presented_history_basis;
        let presented_policy = self.application_accessibility.presented_policy();
        PresentedViewFrame {
            view_id: self.view_id,
            revision: self.presented_revision,
            surface_id,
            snapshot: self.committed_presentation_snapshot(),
            location_program: self.presented_location_program.clone(),
            history_revision: self.presented_history_revision,
            history_basis,
            history: None,
            accessibility_epoch: self.presented_accessibility_epoch,
            application_auto_read_suppressed: presented_policy.suppress_auto_read,
            application_cursor_tracking_suppressed: presented_policy.suppress_cursor_tracking,
            synchronized_output_closed: false,
            cursor_visibility_restored: false,
        }
    }

    /// Publishes a model only after the render carrying it has completely
    /// flushed. Returns `false` for a frame routed to the wrong view, a frame
    /// from the future, or an obsolete duplicate.
    #[cfg(test)]
    pub(crate) fn apply_presented_frame(&mut self, frame: PresentedViewFrame) -> bool {
        if !self.can_apply_presented_frame(&frame) {
            return false;
        }
        self.install_presented_frame(frame)
    }

    /// Applies a borrowed receipt only when it belongs to this view and can
    /// advance its presented state. Routing code uses this boundary so rejected
    /// candidates never clone a full terminal snapshot.
    pub(crate) fn apply_presented_frame_ref(&mut self, frame: &PresentedViewFrame) -> bool {
        if !self.can_apply_presented_frame(frame) {
            return false;
        }
        self.install_presented_frame(frame.clone())
    }

    fn can_apply_presented_frame(&self, frame: &PresentedViewFrame) -> bool {
        if !self.presentation_tracking
            || frame.view_id != self.view_id
            || frame.revision > self.live_revision
            || frame.revision < self.presented_revision
        {
            return false;
        }
        frame.history_revision >= self.presented_history_revision
            && (frame.history_revision == self.presented_history_revision
                || frame
                    .history
                    .as_ref()
                    .is_some_and(|history| history.revision == frame.history_revision))
    }

    fn install_presented_frame(&mut self, frame: PresentedViewFrame) -> bool {
        let caught_up = frame.revision == self.live_revision;
        let accessibility_epoch = frame.accessibility_epoch;
        let frame_revision = frame.revision;
        let mut snapshot = frame.snapshot;
        if snapshot.screen != frame.history_basis.screen
            || snapshot.history_origin != frame.history_basis.origin
            || snapshot.scrollback_extent != frame.history_basis.extent
            // A committed compositor transition may fit the old viewport to
            // live geometry without reflowing its committed history. Every
            // advancing application frame must use one geometry for both.
            || (frame.revision != self.presented_revision
                && snapshot.geometry != frame.history_basis.geometry)
        {
            return false;
        }
        if frame.history_revision == self.presented_history_revision {
            if frame.history_basis != self.presented_history_basis {
                return false;
            }
            snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
        } else {
            let history = frame
                .history
                .expect("a validated newer history revision carries its rows");
            let presented = HistoryState::from_snapshot_with_revision(
                &self.committed_snapshot,
                self.presented_history_revision,
            );
            let Some(target) = validate_history_delta_chain(&history, presented) else {
                return false;
            };
            if target.revision != frame.history_revision || target.basis != frame.history_basis {
                return false;
            }
            snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
            let applied = apply_history_delta_chain(&mut snapshot.scrollback, &history, presented);
            debug_assert_eq!(applied, target);
            self.presented_history_revision = frame.history_revision;
            self.presented_history_basis = target.basis;
        }
        self.presented_revision = frame.revision;
        self.presented_location_program = frame.location_program.clone();
        self.completed_linear_record_cache = None;
        let accessibility_epoch_is_current =
            accessibility_epoch.generation >= self.accessibility_epoch_floor_generation;
        self.presented_revision_synchronized_output_closed =
            accessibility_epoch_is_current && frame.synchronized_output_closed;
        self.presented_revision_cursor_restored =
            accessibility_epoch_is_current && frame.cursor_visibility_restored;
        self.application_accessibility.apply_presented_policy(
            accessibility_epoch_is_current,
            frame_revision,
            ApplicationAccessibilityPolicy {
                suppress_auto_read: frame.application_auto_read_suppressed,
                suppress_cursor_tracking: frame.application_cursor_tracking_suppressed,
            },
        );
        self.install_presented_snapshot(snapshot, caught_up);
        self.refresh_fallback_semantic_input();
        self.publish_accessibility_evidence(accessibility_epoch, frame_revision);
        if self.unpresented_synchronized_output {
            // Exact journal entries from an atomic transaction already require
            // snapshot diffing. Keep the parser-ahead marker set until the
            // receipt catches up so no later partial generation is mistaken for
            // an ordinary print stream.
            if caught_up {
                self.unpresented_synchronized_output = false;
            }
        }
        if self
            .shared_live_history
            .as_ref()
            .is_some_and(|history| history.revision <= self.presented_history_revision)
        {
            self.shared_live_history = None;
        }
        true
    }

    /// Whether the application currently has DEC private mode 2026 open.
    /// This is parser state, deliberately independent from accessibility's
    /// wait for a render receipt.
    pub(crate) fn application_transaction_open(&self) -> bool {
        self.application_transaction_open
    }

    /// Whether parsed state exists which has not yet been physically flushed
    /// and therefore must not be exposed through accessibility.
    pub(crate) fn accessibility_awaiting_presentation(&self) -> bool {
        self.presentation_tracking && self.presented_revision != self.live_revision
    }

    /// Whether the physical terminal has completed a newer frame which has
    /// not yet crossed the speech-diff finalization boundary.
    pub(crate) fn accessibility_has_unfinalized_presentation(&self) -> bool {
        self.presentation_tracking && self.finalized_presented_revision != self.presented_revision
    }

    /// Whether the exact unfinalized frame which reached the physical terminal
    /// ended at an application-declared atomic commit boundary.
    pub(crate) fn accessibility_presentation_synchronized_output_closed(&self) -> bool {
        self.accessibility_has_unfinalized_presentation()
            && self.presented_revision_synchronized_output_closed
    }

    /// Returns the live viewport from the last committed application frame.
    ///
    /// This is distinct from [`Self::screen`]: a user may navigate the frozen
    /// accessibility snapshot into scrollback while a compositor transition
    /// still needs the committed live viewport which was visible before the
    /// application opened its synchronized-output transaction.
    pub(crate) fn committed_presentation_snapshot(&mut self) -> TerminalSnapshot {
        if matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        ) {
            let mut snapshot = snapshot_at_scrollback(&self.committed_snapshot, 0);
            fit_snapshot_to_geometry(&mut snapshot, self.live_screen().geometry);
            snapshot
        } else {
            self.with_live_screen(|view| view.live_screen().clone())
        }
    }

    pub(crate) fn holds_synchronized_output(&self) -> bool {
        self.application_transaction_open()
    }

    /// Borrow navigation memory for precisely the captured accessible document.
    /// A separate View (such as generated help) owns separate navigation memory.
    pub(crate) fn capture_review_navigation(
        &mut self,
        snapshot: &TerminalSnapshot,
    ) -> (
        crate::review::navigation::SharedNavigation,
        crate::review::navigation::NavigationCapture,
    ) {
        let current = if self.presentation_tracking {
            self.live_revision == self.presented_revision
        } else {
            !matches!(
                self.accessibility_read_state,
                AccessibilityReadState::Frozen { .. }
            )
        };
        self.review_cursor.capture_navigation(snapshot, current)
    }

    pub fn snapshot_with_history(&mut self) -> TerminalSnapshot {
        if self.accessibility_uses_committed_snapshot() {
            self.committed_snapshot.clone()
        } else {
            self.engine.snapshot_with_history()
        }
    }

    fn accessibility_uses_committed_snapshot(&self) -> bool {
        self.presentation_tracking
            || matches!(
                self.accessibility_read_state,
                AccessibilityReadState::Frozen { .. }
            )
    }

    fn publish_synchronized_output(
        &mut self,
        live_snapshot: TerminalSnapshot,
        batch_history_changed: bool,
    ) {
        let history_changed = self.finish_frozen_accessibility_state();
        self.accessibility_read_state = AccessibilityReadState::Live;
        self.update_committed_snapshot(live_snapshot, history_changed || batch_history_changed);
        // Printed runs describe every write the application made while its
        // transaction was open, including text overwritten before commit.
        // Auto-read must compare the two committed snapshots instead of
        // speaking that transient stream.
        self.standalone_update.printed_runs.clear();
        self.invalidate_visible_cache();
    }

    pub(crate) fn application_accessibility_policy(&self) -> ApplicationAccessibilityPolicy {
        self.application_accessibility
            .active_policy(self.presentation_tracking)
    }

    #[cfg(test)]
    pub(crate) fn query_application_accessibility_token(&mut self) -> String {
        let update = self.process_changes_with_batch(b"\x1b_Lector;A11y;1;query;1\x1b\\", true);
        std::str::from_utf8(&update.pty_replies)
            .unwrap()
            .split_once(";token=")
            .and_then(|(_, token)| token.strip_suffix("\x1b\\"))
            .expect("negotiation token")
            .to_owned()
    }

    pub(crate) fn toggle_application_accessibility(&mut self) -> SessionStatus {
        self.application_accessibility.toggle()
    }

    /// Buffered live output during tmux bootstrap is observed by a shadow
    /// parser. Keep the session that generated the replies the pane receives.
    pub(crate) fn move_application_accessibility_session_from(&mut self, shadow: &mut Self) {
        self.application_accessibility
            .move_session_from(&mut shadow.application_accessibility, self.live_revision);
    }

    pub(crate) fn take_application_accessibility_announcement(&mut self) -> bool {
        let through_revision = if self.presentation_tracking {
            self.presented_revision
        } else {
            self.live_revision
        };
        self.application_accessibility
            .take_announcement(through_revision)
    }

    /// Internal views use the same bounded, revision-gated speech delivery as
    /// applications, but their explicit navigation is independent of auto-read.
    pub(crate) fn set_internal_accessibility_policy(&mut self, semantic: bool) {
        self.application_accessibility.set_internal_policy(semantic);
    }

    pub(crate) fn has_internal_accessibility(&self) -> bool {
        self.application_accessibility.is_internal()
    }

    pub(crate) fn queue_internal_speech(&mut self, speech: ApplicationAccessibilitySpeech) {
        self.application_accessibility.queue_internal_speech(
            self.live_accessibility_epoch.generation,
            self.live_revision,
            speech,
        );
    }

    /// Takes semantic speech whose owning view and presentation revision are
    /// currently active. Application messages are discarded when automatic
    /// reading is disabled; internal navigation remains explicit feedback.
    /// Unfocused messages are never replayed after focus returns.
    pub(crate) fn take_presented_application_speech(
        &mut self,
    ) -> Vec<ApplicationAccessibilitySpeech> {
        let (epoch_generation, through_revision) = if self.presentation_tracking {
            (
                self.presented_accessibility_epoch.generation,
                self.presented_revision,
            )
        } else {
            (self.live_accessibility_epoch.generation, self.live_revision)
        };
        self.application_accessibility
            .take_presented_speech(epoch_generation, through_revision)
    }

    pub(crate) fn location_program(&self, live: bool) -> crate::presentation::LocationProgram {
        if live || !self.presentation_tracking {
            self.program_status.location_program()
        } else {
            self.presented_location_program.clone()
        }
    }

    pub(crate) fn program_status_announcements(
        &mut self,
        update: &mut UpdateSummary,
        seen_on_arrival: bool,
    ) -> Vec<String> {
        std::mem::take(&mut update.program_status_updates)
            .into_iter()
            .filter_map(|update| self.program_status.observe(update, seen_on_arrival))
            .collect()
    }

    pub(crate) fn program_status(&self) -> &crate::program_status::ProgramStatusTracker {
        &self.program_status
    }

    pub(crate) fn program_status_mut(
        &mut self,
    ) -> &mut crate::program_status::ProgramStatusTracker {
        &mut self.program_status
    }

    pub(crate) fn restore_program_status(
        &mut self,
        status: Option<crate::program_status::ProgramStatus>,
    ) {
        self.program_status.restore(status);
    }

    pub(crate) fn application_semantic_indentation_changed(&mut self, level: u16) -> bool {
        self.application_accessibility
            .semantic_indentation_changed(level)
    }

    fn advance_live_revision(&mut self) {
        self.live_revision = ViewRevision(
            self.live_revision
                .0
                .checked_add(1)
                .expect("view presentation revision exhausted"),
        );
    }

    fn begin_accessibility_epoch(&mut self) {
        self.live_accessibility_epoch = AccessibilityEpoch {
            generation: self
                .live_accessibility_epoch
                .generation
                .checked_add(1)
                .expect("view accessibility epoch exhausted"),
            start_revision: self.live_revision,
        };
    }

    fn reset_accessibility_journal_for_handoff(&mut self) {
        self.accessibility_journal
            .reset_for_handoff(self.live_revision, self.finalized_presented_revision);
        self.completed_linear_record_cache = None;
        self.begin_accessibility_epoch();
        self.accessibility_epoch_floor_generation = self.live_accessibility_epoch.generation;
        self.presented_accessibility_epoch = self.live_accessibility_epoch;
        self.presented_accessibility_evidence_revision = self.presented_revision;
        self.presented_accessibility_evidence_exact = true;
        self.presented_accessibility_requires_snapshot_diff = false;
    }

    fn append_accessibility_evidence(
        &mut self,
        update: UpdateSummary,
        requires_snapshot_diff: bool,
    ) {
        self.accessibility_journal.insert(
            self.live_accessibility_epoch,
            self.live_revision,
            update,
            requires_snapshot_diff,
        );
    }

    fn publish_accessibility_evidence(
        &mut self,
        epoch: AccessibilityEpoch,
        revision: ViewRevision,
    ) {
        if epoch.generation < self.accessibility_epoch_floor_generation {
            // An ownership handoff invalidated this parser context after its
            // frame was captured. The physical snapshot may still flush, but
            // its old facts must never move the accessibility epoch backwards.
            self.presented_update = UpdateSummary::default();
            self.advance_accessibility_update_generation();
            return;
        }
        if self.presented_accessibility_epoch != epoch {
            self.presented_accessibility_epoch = epoch;
            self.presented_accessibility_evidence_revision = epoch.start_revision;
            self.presented_accessibility_evidence_exact = true;
            self.presented_accessibility_requires_snapshot_diff = false;
            self.presented_update = UpdateSummary::default();
            self.advance_accessibility_update_generation();
        }

        let required_after = self
            .presented_accessibility_evidence_revision
            .max(epoch.start_revision);
        if revision < required_after {
            // A committed compositor transition may deliberately carry an
            // older snapshot after an ownership reset. It has no parser facts
            // in the new context and must not revive the previous summary.
            self.presented_update = UpdateSummary::default();
            self.advance_accessibility_update_generation();
            self.presented_accessibility_evidence_revision = revision;
            return;
        }
        self.presented_accessibility_evidence_exact &=
            !self.accessibility_journal.has_gap(required_after, revision);
        if !self.presented_accessibility_evidence_exact {
            self.presented_update = snapshot_diff_provenance(&self.presented_update);
            self.advance_accessibility_update_generation();
        }

        while let Some(entry) =
            self.accessibility_journal
                .pop_matching_through(epoch, required_after, revision)
        {
            self.presented_accessibility_requires_snapshot_diff |= entry.requires_snapshot_diff;
            if self.presented_accessibility_evidence_exact
                && !self.presented_accessibility_requires_snapshot_diff
            {
                self.presented_update.merge(entry.update);
            } else {
                if entry.requires_snapshot_diff {
                    self.presented_update = snapshot_diff_provenance(&self.presented_update);
                    self.advance_accessibility_update_generation();
                }
                self.presented_update
                    .merge(snapshot_diff_provenance(&entry.update));
            }
        }
        self.presented_accessibility_evidence_revision = revision;
    }

    fn live_snapshot_with_history(&mut self) -> TerminalSnapshot {
        let visible_offset = self.review_cursor.scrollback();
        self.engine.select_viewport(Viewport::Live);
        let snapshot = self.engine.snapshot_with_history();
        self.engine
            .select_viewport(Viewport::Scrollback(visible_offset));
        snapshot
    }

    fn presentation_history_if_changed(&mut self) -> Option<Arc<PresentedHistoryDelta>> {
        if self.live_history_revision == self.presented_history_revision {
            return None;
        }
        if let Some(history) = &self.shared_live_history
            && history.revision == self.live_history_revision
        {
            return Some(Arc::clone(history));
        }

        let live = self.engine.snapshot();
        let target = HistoryState {
            revision: self.live_history_revision,
            basis: PresentedHistoryBasis::from_snapshot(live),
        };
        let base = self
            .shared_live_history
            .as_deref()
            .map(HistoryState::from_delta)
            .unwrap_or(HistoryState {
                revision: self.presented_history_revision,
                basis: self.presented_history_basis,
            });
        let base_end = base.basis.end();
        let target_end = target.basis.end();
        let append_compatible = target.basis.extent != 0
            && base.basis.screen == target.basis.screen
            && base.basis.geometry == target.basis.geometry
            && base.basis.origin <= target.basis.origin
            && base_end.is_some_and(|end| target.basis.origin <= end)
            && base_end
                .zip(target_end)
                .is_some_and(|(base_end, target_end)| target_end >= base_end);
        let incremental_rows = base_end
            .zip(target_end)
            .filter(|_| append_compatible)
            .map_or(target.basis.extent, |(base_end, target_end)| {
                target_end - base_end
            });
        let compact = append_compatible
            && self.shared_live_history.as_ref().is_some_and(|history| {
                history.depth >= PRESENTED_HISTORY_MAX_DELTA_DEPTH
                    || history.retained_rows.saturating_add(incremental_rows)
                        > PRESENTED_HISTORY_MAX_RETAINED_ROWS
            });
        let incremental_replace_from = if append_compatible {
            base_end.expect("append-compatible history has a finite end")
        } else {
            target.basis.origin
        };
        let logical_start = incremental_replace_from
            .checked_sub(target.basis.origin)
            .expect("history replacement begins within the target window");
        let row_suffix = self
            .engine
            .normalized_history_rows_from(logical_start)
            .unwrap_or_else(|error| panic!("Ghostty history delta failed: {error}"));
        debug_assert_eq!(
            row_suffix.len(),
            target
                .basis
                .end()
                .and_then(|end| end.checked_sub(incremental_replace_from))
                .expect("history delta interval must be representable"),
            "Ghostty history suffix must match its advertised logical interval"
        );
        let (full_replacement, replace_from, rows) =
            if compact {
                let presented = HistoryState {
                    revision: self.presented_history_revision,
                    basis: self.presented_history_basis,
                };
                let compacted =
                    compact_history_delta_root(
                        &self.committed_snapshot.scrollback,
                        presented,
                        self.shared_live_history
                            .as_deref()
                            .expect("compaction requires an existing history chain"),
                        base,
                        target,
                        incremental_replace_from,
                        row_suffix,
                    )
                    .unwrap_or_else(|| {
                        Arc::from(self.engine.normalized_history_rows_from(0).unwrap_or_else(
                            |error| panic!("Ghostty history compaction fallback failed: {error}"),
                        ))
                    });
                (true, target.basis.origin, compacted)
            } else {
                (
                    !append_compatible,
                    incremental_replace_from,
                    Arc::from(row_suffix),
                )
            };
        let previous = (!full_replacement)
            .then(|| self.shared_live_history.as_ref().map(Arc::clone))
            .flatten();
        let depth = previous.as_ref().map_or(1, |history| history.depth + 1);
        let retained_rows = previous
            .as_ref()
            .map_or(rows.len(), |history| history.retained_rows + rows.len());
        let history = Arc::new(PresentedHistoryDelta {
            revision: target.revision,
            base_revision: if full_replacement {
                self.presented_history_revision
            } else {
                base.revision
            },
            basis: target.basis,
            replace_from,
            rows,
            full_replacement,
            previous,
            depth,
            retained_rows,
        });
        self.shared_live_history = Some(Arc::clone(&history));
        Some(history)
    }

    fn freeze_current_accessibility(&mut self) {
        if matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        ) {
            return;
        }

        let screen = self.engine.snapshot().clone();
        let review_scrollback = self.review_cursor.scrollback();
        let review_mark = self.review_mark_position();
        // `committed_snapshot` was installed by the last render receipt (or
        // when tracking was enabled) and already owns the same full history.
        // Re-cloning up to the scrollback limit on every PTY batch would make
        // presentation tracking needlessly proportional to history size.
        self.accessibility_read_state = AccessibilityReadState::Frozen {
            screen: Box::new(screen),
            review_scrollback,
            review_mark,
            review_mark_changed: false,
            history_changed: false,
        };
    }

    fn install_presented_snapshot(&mut self, snapshot: TerminalSnapshot, caught_up: bool) {
        let old_presented_cursor = self.committed_snapshot.cursor_position();
        let old_presented_screen = self.committed_snapshot.screen;
        let state = std::mem::replace(
            &mut self.accessibility_read_state,
            AccessibilityReadState::Live,
        );
        let (review_scrollback, review_mark, review_mark_changed, history_changed) = match state {
            AccessibilityReadState::Frozen {
                review_scrollback,
                review_mark,
                review_mark_changed,
                history_changed,
                ..
            } => (
                review_scrollback,
                review_mark,
                review_mark_changed,
                history_changed,
            ),
            AccessibilityReadState::Live => (
                self.review_cursor.scrollback(),
                self.review_cursor
                    .mark_position(&AccessibilityReadState::Live, &self.engine),
                false,
                false,
            ),
        };
        let (review_scrollback, review_cursor_position) =
            ReviewCursorState::translate_review_selection(
                review_scrollback,
                self.review_cursor.position(),
                &self.committed_snapshot,
                &snapshot,
            );
        let review_mark = review_mark.and_then(|position| {
            ReviewCursorState::translate_history_position(
                position,
                &self.committed_snapshot,
                &snapshot,
            )
        });
        let history_changed = history_changed
            || snapshot.scrollback_extent != self.committed_snapshot.scrollback_extent
            || snapshot.history_origin != self.committed_snapshot.history_origin;
        self.committed_snapshot = snapshot;
        self.review_cursor.set_position(review_cursor_position);

        if review_mark_changed {
            self.review_cursor.clear_live_mark();
        }
        let cursor_or_screen_changed = self.committed_snapshot.cursor_position()
            != old_presented_cursor
            || self.committed_snapshot.screen != old_presented_screen;
        if caught_up {
            self.review_cursor
                .set_scrollback(review_scrollback.min(self.engine.scrollback_extent()));
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
            self.accessibility_read_state = AccessibilityReadState::Live;
            self.review_cursor.set_follow_pending(
                cursor_or_screen_changed || self.review_cursor.screen_transition_pending(),
            );
        } else {
            let screen = snapshot_at_scrollback(&self.committed_snapshot, review_scrollback);
            self.accessibility_read_state = AccessibilityReadState::Frozen {
                screen: Box::new(screen),
                review_scrollback,
                review_mark: if review_mark_changed {
                    None
                } else {
                    review_mark
                },
                review_mark_changed,
                history_changed,
            };
            // This cursor belongs to the frame which is now physically
            // visible even though the parser has moved on. Follow consecutive
            // presented frames, never cursor hints from the newer live model.
            self.review_cursor
                .set_follow_pending(cursor_or_screen_changed);
        }

        self.review_cursor
            .clamp_and_clear_displaced_mark(self.size(), &mut self.accessibility_read_state);
        self.invalidate_visible_cache();
    }

    fn finish_frozen_accessibility_state(&mut self) -> bool {
        let state = std::mem::replace(
            &mut self.accessibility_read_state,
            AccessibilityReadState::Live,
        );
        let AccessibilityReadState::Frozen {
            review_scrollback,
            review_mark,
            review_mark_changed,
            history_changed,
            ..
        } = state
        else {
            self.accessibility_read_state = state;
            return false;
        };

        let live_snapshot = self.engine.snapshot().clone();
        self.review_cursor.translate_live_selection(
            review_scrollback,
            &self.committed_snapshot,
            &live_snapshot,
        );
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));

        if review_mark_changed {
            // A mark created against the frozen transaction snapshot cannot
            // be retroactively attached to that cell in the already-mutated
            // Ghostty grid. It remains usable throughout the transaction and
            // is deliberately cleared when the new frame commits.
            let _ = review_mark;
            self.review_cursor.clear_live_mark();
        }
        history_changed
    }

    fn hydrate_open_snapshot(&mut self, mut snapshot: TerminalSnapshot) -> TerminalSnapshot {
        if snapshot.scrollback.len() == snapshot.scrollback_extent {
            return snapshot;
        }

        debug_assert_eq!(
            self.committed_snapshot.scrollback.len(),
            snapshot.scrollback_extent,
            "the adapter must include history when it changes before a synchronized-output opener"
        );
        debug_assert_eq!(
            self.committed_snapshot.history_origin, snapshot.history_origin,
            "the adapter must include history when its lineage advances before a synchronized-output opener"
        );
        let expected_extent = snapshot.scrollback_extent;
        if self.committed_snapshot.scrollback.len() == snapshot.scrollback_extent
            && self.committed_snapshot.history_origin == snapshot.history_origin
            && self.committed_snapshot.screen == snapshot.screen
        {
            snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
        }
        // Preserve safe addressing if a future backend violates the
        // debug-checked boundary contract.
        snapshot.scrollback_extent = snapshot.scrollback.len();
        if snapshot.scrollback_extent != expected_extent {
            snapshot.history_origin = snapshot
                .history_origin
                .saturating_add(expected_extent.saturating_sub(snapshot.scrollback_extent));
        }
        snapshot
    }

    fn update_committed_snapshot(
        &mut self,
        mut live_snapshot: TerminalSnapshot,
        history_changed: bool,
    ) {
        if !history_changed
            && self.committed_snapshot.scrollback.len() == live_snapshot.scrollback_extent
            && self.committed_snapshot.history_origin == live_snapshot.history_origin
            && self.committed_snapshot.screen == live_snapshot.screen
        {
            live_snapshot.scrollback = std::mem::take(&mut self.committed_snapshot.scrollback);
        }
        // When history changed, retain only the cheap visible state here. The
        // adapter remembers that history is dirty across PTY batches and
        // supplies one coherent full-history copy at the next real opener.
        self.committed_snapshot = live_snapshot;
    }

    fn set_accessible_scrollback(&mut self, scrollback: usize) {
        if let AccessibilityReadState::Frozen {
            review_scrollback, ..
        } = &mut self.accessibility_read_state
        {
            *review_scrollback = scrollback.min(self.committed_snapshot.scrollback_extent);
            self.refresh_frozen_screen();
        } else {
            self.review_cursor
                .set_scrollback(scrollback.min(self.retained_history_len));
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        }
        self.invalidate_visible_cache();
    }

    fn refresh_frozen_screen(&mut self) {
        let scrollback = match self.accessibility_read_state {
            AccessibilityReadState::Frozen {
                review_scrollback, ..
            } => review_scrollback,
            AccessibilityReadState::Live => return,
        };
        let refreshed = snapshot_at_scrollback(&self.committed_snapshot, scrollback);
        if let AccessibilityReadState::Frozen { screen, .. } = &mut self.accessibility_read_state {
            **screen = refreshed;
        }
    }

    pub(crate) fn presentation_media(&mut self) -> Result<&PaneMediaStore, PresentationError> {
        let placements = self.engine.kitty_image_placements()?;
        self.media.synchronize(&placements)?;
        Ok(&self.media)
    }

    /// Runs work against the live drawing screen, then returns to the review
    /// viewport. Screen diffing and application-cursor tracking must not read
    /// whichever historical page the review cursor happens to be on.
    pub(crate) fn with_live_screen<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let restore_frozen_review = matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen {
                review_scrollback,
                ..
            } if review_scrollback != 0
        );
        if restore_frozen_review {
            let presented_live = snapshot_at_scrollback(&self.committed_snapshot, 0);
            if let AccessibilityReadState::Frozen { screen, .. } =
                &mut self.accessibility_read_state
            {
                **screen = presented_live;
            }
            self.invalidate_visible_cache();
        }
        self.engine.select_viewport(Viewport::Live);
        let result = f(self);
        let history_len = self.engine.scrollback_extent();
        self.retained_history_len = history_len;
        self.review_cursor.clamp_live_scrollback(history_len);
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        if restore_frozen_review {
            self.refresh_frozen_screen();
            self.invalidate_visible_cache();
        }
        result
    }

    pub fn scrollback(&self) -> usize {
        self.review_cursor
            .effective_scrollback(&self.accessibility_read_state)
    }

    pub fn scrollback_len(&self) -> usize {
        if matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        ) {
            self.committed_snapshot.scrollback_extent
        } else {
            self.retained_history_len
        }
    }

    pub fn review_cursor_position(&self) -> (u16, u16) {
        self.review_cursor.position()
    }

    pub(crate) fn review_cursor_follow_pending(&self) -> bool {
        self.review_cursor.follow_pending()
    }

    pub(crate) fn set_review_cursor_position(&mut self, position: (u16, u16)) {
        self.review_cursor.set_position(position);
    }

    pub(crate) fn follow_application_cursor(&mut self) {
        let frozen = matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        );
        if let AccessibilityReadState::Frozen {
            review_scrollback, ..
        } = &mut self.accessibility_read_state
        {
            *review_scrollback = 0;
            self.review_cursor
                .set_position(self.committed_snapshot.cursor_position());
            self.refresh_frozen_screen();
        } else {
            self.review_cursor.set_scrollback(0);
            self.engine.select_viewport(Viewport::Live);
            self.review_cursor
                .set_position(self.engine.snapshot().cursor_position());
        }
        self.invalidate_visible_cache();
        let cursor_line_has_text = self
            .screen()
            .rows
            .get(usize::from(self.review_cursor.position().0))
            .is_some_and(|row| {
                row.cells.iter().any(|cell| {
                    cell.contents()
                        .chars()
                        .any(|character| !character.is_whitespace())
                })
            });
        self.review_cursor
            .update_follow_pending_after_follow(frozen, cursor_line_has_text);
    }

    /// Selects the review position belonging to the context which is becoming
    /// active. A new context starts at its application cursor. Returning to an
    /// existing overlay, pane, or primary screen preserves that context's
    /// independent review position instead of overwriting it during the view
    /// announcement.
    pub(crate) fn prepare_review_cursor_for_activation(&mut self) -> ((u16, u16), (u16, u16)) {
        let old = self.review_cursor.position();
        let current_screen = self.screen().screen;
        let current_scrollback = self.scrollback();

        match self
            .review_cursor
            .plan_activation(current_screen, current_scrollback)
        {
            ReviewActivationTransition::FollowApplicationCursor { clear_mark } => {
                self.follow_application_cursor();
                if clear_mark {
                    self.clear_review_mark();
                }
                self.cancel_pending_screen_transition_follow();
            }
            ReviewActivationTransition::RestorePrimarySelection { scrollback, cursor } => {
                self.set_accessible_scrollback(scrollback);
                self.review_cursor
                    .set_position(ReviewCursorState::clamp_position(cursor, self.size()));
                self.clear_review_mark();
                self.cancel_pending_screen_transition_follow();
            }
            ReviewActivationTransition::PreserveCurrent => {}
        }

        (old, self.review_cursor.position())
    }

    pub(crate) fn mark_review_context_active(&mut self) {
        self.review_cursor.mark_context_active(self.screen().screen);
    }

    /// Marks the document which existed before the compositor was created as
    /// already active. It must retain the ordinary startup diff baseline, not
    /// be introduced as though it were a newly pushed overlay.
    pub(crate) fn mark_accessible_document_context_active(&mut self) {
        self.accessible_document_screen = self.screen().screen;
        self.accessible_document_context_active = true;
        self.accessible_document_activation_unfinalized = false;
        self.accessible_document_reintroduction_pending = false;
    }

    /// Saves the exact document which was accessible when this context lost
    /// ownership. Output may continue changing the terminal model while it is
    /// hidden; that output is compared with this checkpoint on reactivation.
    pub(crate) fn deactivate_accessible_document_context(&mut self) -> bool {
        if !self.accessible_document_context_active {
            return false;
        }

        let current_screen = self.screen().screen;
        if self.accessible_document_screen != current_screen {
            let departure = AccessibleDocumentCheckpoint {
                comparison_epoch: self.accessible_document_comparison_epoch,
                snapshot: self.prev_screen.clone(),
            };
            self.set_accessible_document_checkpoint(self.accessible_document_screen, departure);
            self.accessible_document_screen = current_screen;
        }
        // Capture document ownership independently from speech finalization.
        // A compositor transition must not consume an outstanding
        // stabilization deadline merely because another context covered it.
        let snapshot = self.snapshot_with_history();
        let checkpoint = AccessibleDocumentCheckpoint {
            comparison_epoch: self.accessible_document_comparison_epoch,
            snapshot,
        };
        self.set_accessible_document_checkpoint(self.accessible_document_screen, checkpoint);
        self.accessible_document_context_active = false;
        self.accessible_document_activation_unfinalized = false;
        self.accessible_document_reintroduction_pending = false;
        true
    }

    /// Restores a context's departure checkpoint. A missing or invalidated
    /// checkpoint deliberately establishes the current document as a baseline
    /// and requests a visible introduction instead of guessing row identity.
    pub(crate) fn activate_accessible_document_context(&mut self) -> bool {
        if self.accessible_document_context_active {
            return false;
        }

        let screen = self.screen().screen;
        self.accessible_document_screen = screen;
        let checkpoint = self.accessible_document_checkpoint(screen).cloned();
        let current_geometry = self.screen().geometry;
        let comparable = checkpoint.as_ref().is_some_and(|checkpoint| {
            checkpoint.comparison_epoch == self.accessible_document_comparison_epoch
                && checkpoint.snapshot.screen == screen
                && checkpoint.snapshot.geometry == current_geometry
        });
        if let Some(checkpoint) = checkpoint.filter(|_| comparable) {
            self.install_accessible_document_baseline(checkpoint.snapshot);
            self.accessible_document_reintroduction_pending = false;
        } else {
            let current = self.snapshot_with_history();
            self.install_accessible_document_baseline(current);
            self.accessible_document_reintroduction_pending = true;
        }
        self.discard_current_accessibility_evidence();
        self.accessible_document_context_active = true;
        // A presentation-tracked document may have been independently
        // finalized while it did not own accessibility. Its restored
        // departure baseline still needs one finalization after the catch-up
        // read even though no newer render receipt is outstanding.
        self.accessible_document_activation_unfinalized = true;
        true
    }

    fn accessible_document_checkpoint(
        &self,
        screen: crate::terminal::ScreenIdentity,
    ) -> Option<&AccessibleDocumentCheckpoint> {
        match screen {
            crate::terminal::ScreenIdentity::Primary => self.accessible_primary_checkpoint.as_ref(),
            crate::terminal::ScreenIdentity::Alternate => {
                self.accessible_alternate_checkpoint.as_ref()
            }
        }
    }

    fn set_accessible_document_checkpoint(
        &mut self,
        screen: crate::terminal::ScreenIdentity,
        checkpoint: AccessibleDocumentCheckpoint,
    ) {
        match screen {
            crate::terminal::ScreenIdentity::Primary => {
                self.accessible_primary_checkpoint = Some(checkpoint);
            }
            crate::terminal::ScreenIdentity::Alternate => {
                self.accessible_alternate_checkpoint = Some(checkpoint);
            }
        }
    }

    fn install_accessible_document_baseline(&mut self, snapshot: TerminalSnapshot) {
        self.prev_screen = snapshot;
        self.completed_linear_record_cache = None;
        self.text_caches.invalidate_previous();
    }

    /// Selects the checkpoint belonging to a primary/alternate-screen context
    /// at the common document layer. The screen reader therefore need not know
    /// which terminal sequence caused the handoff.
    fn synchronize_accessible_document_screen(&mut self) {
        let current_screen = self.screen().screen;
        if self.accessible_document_screen == current_screen {
            return;
        }

        let departure = AccessibleDocumentCheckpoint {
            comparison_epoch: self.accessible_document_comparison_epoch,
            snapshot: self.prev_screen.clone(),
        };
        self.set_accessible_document_checkpoint(self.accessible_document_screen, departure);
        self.accessible_document_screen = current_screen;

        let checkpoint = self.accessible_document_checkpoint(current_screen).cloned();
        let current_geometry = self.screen().geometry;
        if let Some(checkpoint) = checkpoint.filter(|checkpoint| {
            checkpoint.comparison_epoch == self.accessible_document_comparison_epoch
                && checkpoint.snapshot.screen == current_screen
                && checkpoint.snapshot.geometry == current_geometry
        }) {
            self.install_accessible_document_baseline(checkpoint.snapshot);
            self.accessible_document_reintroduction_pending = false;
        } else {
            let current = self.snapshot_with_history();
            self.install_accessible_document_baseline(current);
            self.accessible_document_reintroduction_pending = true;
        }
        // Output provenance cannot cross document ownership. Snapshot diffing
        // below remains exact even when the hidden document changed.
        self.discard_current_accessibility_evidence();
    }

    fn invalidate_accessible_document_comparison(&mut self) {
        self.review_cursor.invalidate_all_navigation();
        self.accessible_document_comparison_epoch = self
            .accessible_document_comparison_epoch
            .wrapping_add(1)
            .max(1);
        self.accessible_document_reintroduction_pending = true;
    }

    /// Discards only evidence paired with the currently accessible snapshot.
    /// Parser revisions which have not reached the physical terminal remain
    /// journaled, so a context handoff cannot erase their stabilization wake.
    fn discard_current_accessibility_evidence(&mut self) {
        self.standalone_update = UpdateSummary::default();
        self.presented_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        self.completed_linear_record_cache = None;
    }

    pub(crate) fn cancel_pending_screen_transition_follow(&mut self) {
        self.review_cursor.cancel_pending_screen_transition_follow();
    }

    pub(crate) fn accessibility_screen_transition_pending(&self) -> bool {
        self.accessibility_screen_transition_pending
    }

    pub(crate) fn defer_accessibility_screen_transition(&mut self) {
        self.accessibility_screen_transition_pending = true;
    }

    pub(crate) fn complete_accessibility_screen_transition(&mut self) {
        self.accessibility_screen_transition_pending = false;
    }

    pub(crate) fn set_review_cursor_row(&mut self, row: u16) {
        self.review_cursor.set_row(row);
    }

    pub(crate) fn set_review_cursor_col(&mut self, col: u16) {
        self.review_cursor.set_col(col);
    }

    pub fn review_history_position(&self) -> HistoryPosition {
        self.review_cursor
            .history_position(self.scrollback_len(), self.scrollback())
    }

    fn current_history_position(&self) -> HistoryPosition {
        self.review_history_position()
    }

    #[cfg(test)]
    pub(crate) fn set_review_history_position(&mut self, position: HistoryPosition) {
        let history_len = self.scrollback_len();
        let (scrollback, cursor_position) = ReviewCursorState::resolve_history_position(
            position,
            history_len,
            self.scrollback(),
            self.size(),
        );
        self.set_accessible_scrollback(scrollback);
        self.review_cursor.set_position(cursor_position);
    }

    pub(crate) fn set_review_mark(&mut self) {
        let position = self.review_history_position();
        self.review_cursor.set_mark(
            position,
            &mut self.accessibility_read_state,
            &mut self.engine,
        );
    }

    pub(crate) fn review_mark_position(&self) -> Option<HistoryPosition> {
        self.review_cursor
            .mark_position(&self.accessibility_read_state, &self.engine)
    }

    pub(crate) fn update_summary(&self) -> &UpdateSummary {
        &self.standalone_update
    }

    /// Update metadata paired with [`Self::screen`]. This differs from
    /// [`Self::update_summary`] while the parser is ahead of the physical
    /// terminal: renderer/protocol consumers need the live summary, while
    /// accessibility must never consume hints from an unpresented frame.
    pub(crate) fn accessibility_update_summary(&self) -> &UpdateSummary {
        if self.presentation_tracking {
            &self.presented_update
        } else {
            &self.standalone_update
        }
    }

    pub(crate) fn accessibility_cell_write_boundary(&self) -> AccessibilityCellWriteBoundary {
        AccessibilityCellWriteBoundary {
            generation: self.accessibility_update_generation,
            summary: self.accessibility_update_summary().cell_write_boundary(),
            revision: self.input_intent_revision_boundary(),
        }
    }

    pub(crate) fn accessibility_wrote_cell_since(
        &self,
        boundary: AccessibilityCellWriteBoundary,
        row: u16,
        col: u16,
    ) -> bool {
        let summary_boundary = if boundary.generation == self.accessibility_update_generation {
            boundary.summary
        } else {
            crate::terminal::CellWriteBoundary::default()
        };
        self.accessibility_update_summary().wrote_cell_at_since(
            summary_boundary,
            boundary.revision.map(|revision| revision.0),
            row,
            col,
        )
    }

    fn advance_accessibility_update_generation(&mut self) {
        self.accessibility_update_generation =
            self.accessibility_update_generation.wrapping_add(1).max(1);
    }

    /// Whether the currently accessible, physically presented update is a
    /// complete append-only output record. The parallel print observer only
    /// supplies provenance; Ghostty's resulting snapshot validates that the
    /// reported text actually exists in the presented terminal history/grid.
    pub(crate) fn accessibility_completes_linear_output_record(&mut self) -> bool {
        let cache_key = self.presentation_tracking.then_some((
            self.presented_accessibility_epoch,
            self.presented_revision,
            self.finalized_presented_revision,
        ));
        if let (Some((epoch, revision, finalized_revision)), Some(cached)) =
            (cache_key, self.completed_linear_record_cache)
            && cached.epoch == epoch
            && cached.revision == revision
            && cached.finalized_revision == finalized_revision
        {
            return cached.result;
        }

        let result = self.validate_completed_linear_output_record();
        if let Some((epoch, revision, finalized_revision)) = cache_key {
            self.completed_linear_record_cache = Some(CompletedLinearRecordCache {
                epoch,
                revision,
                finalized_revision,
                result,
            });
        }
        result
    }

    fn validate_completed_linear_output_record(&mut self) -> bool {
        if self.presentation_tracking && !self.accessibility_has_unfinalized_presentation() {
            return false;
        }
        if self.screen().screen != crate::terminal::ScreenIdentity::Primary
            || self.prev_screen.screen != crate::terminal::ScreenIdentity::Primary
        {
            return false;
        }

        let mut reported = std::mem::take(&mut self.completed_linear_record_report);
        let update = self.accessibility_update_summary();
        if !update.completes_linear_output_record()
            || update.linear_output_text_into(&mut reported).is_none()
        {
            self.completed_linear_record_report = reported;
            return false;
        }
        if reported.trim_end_matches('\n').is_empty() {
            self.completed_linear_record_report = reported;
            return true;
        }

        let mut presented = std::mem::take(&mut self.completed_linear_record_presented);
        presented.clear();
        let result = {
            let reported = reported.trim_end_matches('\n');
            let snapshot = self.screen();
            let columns = usize::from(snapshot.size().1.max(1));
            // A completed record is necessarily at the live tail. Include the
            // whole visible grid plus only enough recent history to cover the
            // reported bytes, explicit line boundaries, and a small cursor/wrap
            // margin. Scanning all retained history for every streamed line would
            // turn long-running output into quadratic work.
            let history_rows = reported
                .len()
                .div_ceil(columns)
                .saturating_add(reported.matches('\n').count())
                .saturating_add(4);
            let history_start = snapshot.scrollback.len().saturating_sub(history_rows);
            // The qualifying stream ends in a real LF, so its completed record
            // is strictly before the post-update cursor. At the bottom margin
            // that row either moved upward or entered scrollback. Including the
            // cursor row could let unrelated stale text there validate a bad
            // repaint.
            let visible_rows_before_cursor =
                usize::from(snapshot.cursor.row).min(snapshot.rows.len());
            for row in snapshot
                .scrollback
                .iter()
                .skip(history_start)
                .chain(snapshot.rows.iter().take(visible_rows_before_cursor))
            {
                row.append_contents_to(&mut presented);
                if !row.wrapped {
                    presented.push('\n');
                }
            }
            let presented = presented.trim_end_matches('\n');
            // A completed record must be the exact live tail, not merely text
            // found somewhere nearby. Tail anchoring rejects stale suffixes and
            // later stale matches such as writing `ab` over `abab`.
            if !presented.ends_with(reported) {
                false
            } else {
                let start = presented.len().saturating_sub(reported.len());
                let line_start = presented[..start].rfind('\n').map_or(0, |index| index + 1);
                presented[line_start..].find(reported) == Some(start.saturating_sub(line_start))
            }
        };
        self.completed_linear_record_report = reported;
        self.completed_linear_record_presented = presented;
        result
    }

    /// A view used as a shadow model may observe output without owning the
    /// application's PTY. Its terminal replies are useful to a real terminal
    /// owner but must not remain pending in an observational surface.
    pub(crate) fn discard_shadow_pty_replies(&mut self) {
        self.standalone_update.pty_replies.clear();
    }

    /// Pane-scoped terminal side effects observed since the last finalized
    /// screen update. Borrowed callback data has already been copied into
    /// owned, normalized values before reaching this model.
    pub fn terminal_events(&self) -> &[crate::terminal::TerminalEvent] {
        &self.standalone_update.effects.events
    }

    pub(crate) fn clear_update_summary(&mut self) {
        self.standalone_update = UpdateSummary::default();
        self.presented_update = UpdateSummary::default();
        self.advance_accessibility_update_generation();
        if self.presentation_tracking {
            self.reset_accessibility_journal_for_handoff();
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_renderer_damage_hints(&mut self) {
        self.standalone_update.changed_rows.clear();
        self.standalone_update.damage = crate::terminal::TerminalDamage::None;
    }

    pub(crate) fn set_previous_screen_time(&mut self, time: u128) {
        self.prev_screen_time = time;
    }

    /// Gets the previous screen backing this view
    pub fn prev_screen(&self) -> &TerminalSnapshot {
        &self.prev_screen
    }
    /// Gets the size of this view
    pub fn size(&self) -> (u16, u16) {
        self.screen().size()
    }

    /// Update future application colour-query replies without changing any
    /// visible cells or accessibility/presentation revisions.
    pub(crate) fn set_virtual_terminal_colors(
        &mut self,
        colors: crate::terminal_protocol::VirtualTerminalColors,
    ) {
        self.engine.set_virtual_terminal_colors(colors);
    }

    /// Resizes this view
    pub fn set_size(&mut self, rows: u16, cols: u16) {
        self.set_size_with_geometry(TerminalGeometry::from_cells(rows, cols));
    }

    /// Resizes this view while preserving per-cell pixel geometry for
    /// size-query and image consumers.
    pub fn set_size_with_geometry(&mut self, geometry: TerminalGeometry) {
        let geometry = TerminalGeometry::new(
            geometry.rows,
            geometry.cols,
            geometry.cell_width_px,
            geometry.cell_height_px,
        );
        if self.live_screen().geometry != geometry {
            // Reflow changes the mapping from document rows to the visible
            // grid. Invalidate at the model boundary so every consumer sees a
            // fresh document without needing a resize-specific speech rule.
            self.invalidate_accessible_document_comparison();
        }
        if self.presentation_tracking {
            self.freeze_current_accessibility();
        }
        GhosttyEngine::resize_with_geometry_update(&mut self.engine, geometry);
        if self.presentation_tracking {
            self.advance_live_revision();
            self.live_history_revision = self
                .live_history_revision
                .checked_add(1)
                .expect("view history presentation revision exhausted");
            self.shared_live_history = None;
        }
        let history_len = self.engine.scrollback_extent();
        self.retained_history_len = history_len;
        self.review_cursor.clamp_live_scrollback(history_len);
        self.engine
            .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        if let AccessibilityReadState::Frozen {
            history_changed, ..
        } = &mut self.accessibility_read_state
        {
            // Resize/reflow mutates only the working model. The committed
            // transaction snapshot retains its original rows until close.
            *history_changed = true;
        } else {
            self.engine.select_viewport(Viewport::Live);
            let live_snapshot = self.engine.snapshot().clone();
            self.update_committed_snapshot(live_snapshot, true);
            self.engine
                .select_viewport(Viewport::Scrollback(self.review_cursor.scrollback()));
        }
        self.invalidate_visible_cache();
        // When publication is deferred, the old physical geometry remains
        // navigable until the resize render flushes. The completed frame will
        // clamp the review cursor against its newly presented geometry.
        if self.presentation_tracking {
            return;
        }

        // If the screen's size changed, the cursor may now be out of bounds.
        self.review_cursor.clamp_and_clear_displaced_mark(
            (geometry.rows, geometry.cols),
            &mut self.accessibility_read_state,
        );
    }

    fn clear_review_mark(&mut self) {
        self.review_cursor
            .clear_mark(&mut self.accessibility_read_state);
    }

    fn invalidate_visible_cache(&mut self) {
        self.text_caches.invalidate_current();
    }

    /// Gets the indentation level of the line under the review cursor,
    /// and whether it's changed since the last time this method was called.
    pub fn review_cursor_indentation_level(&mut self) -> (u16, bool) {
        let row = self.review_cursor.position().0;
        let last_col = self.size().1 - 1;
        let found = self
            .screen()
            .find_cell(
                |c| !c.contents().is_empty() && !c.contents().chars().all(char::is_whitespace),
                row,
                0,
                row,
                last_col,
            )
            .map(|(_, col)| col);

        self.review_cursor.update_indentation_level(found)
    }

    /// Gets the indentation level of the line under the application cursor,
    /// and whether it's changed since the last time this method was called.
    pub fn application_cursor_indentation_level(&mut self) -> (u16, bool) {
        let indent_level = self
            .screen()
            .find_cell(
                |c| !c.contents().is_empty() && !c.contents().chars().all(char::is_whitespace),
                self.screen().cursor_position().0,
                0,
                self.screen().cursor_position().0,
                self.size().1 - 1,
            )
            .map_or(self.application_cursor_indent_level, |(_, col)| col);

        let changed = indent_level != self.application_cursor_indent_level;
        self.application_cursor_indent_level = indent_level;
        (indent_level, changed)
    }

    /// Moves the review cursor up a line within the currently visible viewport.
    /// Review commands never select a different scrollback viewport; the frozen
    /// Review overlay owns document-level history navigation.
    /// If skip_blank_lines is true,
    /// the review cursor will move up to the previous non blank line,
    /// or remain in place if this is the first non blank line.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_up(&mut self, skip_blank_lines: bool) -> bool {
        self.review_cursor.move_up(
            self.accessibility_read_state.screen(&self.engine),
            skip_blank_lines,
        )
    }

    /// Moves the review cursor down a line within the currently visible viewport.
    /// Review commands never select a different scrollback viewport; the frozen
    /// Review overlay owns document-level history navigation.
    /// If skip_blank_lines is true,
    /// the review cursor will move down to the next non blank line,
    /// or remain in place if this is the last non blank line.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_down(&mut self, skip_blank_lines: bool) -> bool {
        self.review_cursor.move_down(
            self.accessibility_read_state.screen(&self.engine),
            skip_blank_lines,
        )
    }

    pub fn osc133_marks(&self) -> &[Osc133Mark] {
        &self.screen().semantic_marks
    }

    fn active_semantic_input_start(&self) -> Option<HistoryPosition> {
        let alternate_screen = self.screen().alternate_screen();
        let latest_mark = self
            .osc133_marks()
            .iter()
            .rev()
            .find(|mark| mark.alternate_screen == alternate_screen)?;
        let input_start =
            matches!(latest_mark.kind, Osc133Kind::InputStart).then_some(latest_mark.position)?;
        (input_start <= self.application_cursor_history_position()).then_some(input_start)
    }

    fn application_cursor_history_position(&self) -> HistoryPosition {
        let (row, col) = self.screen().cursor_position();
        HistoryPosition {
            row: self.scrollback_len() + usize::from(row),
            col,
        }
    }

    fn refresh_fallback_semantic_input(&mut self) {
        let alternate_screen = self.screen().alternate_screen();
        let (prompt_count, latest_mark) =
            semantic_mark_summary(&self.screen().semantic_marks, alternate_screen);
        let Some(prompt_mark) = latest_mark.copied() else {
            self.fallback_semantic_input = None;
            return;
        };
        if !matches!(prompt_mark.kind, Osc133Kind::PromptStart) {
            self.fallback_semantic_input = None;
            return;
        }

        let (row, col) = self.screen().cursor_position();
        let position = HistoryPosition {
            row: self.scrollback_len() + usize::from(row),
            col,
        };
        match &mut self.fallback_semantic_input {
            Some(fallback)
                if fallback.prompt_count == prompt_count && fallback.prompt_mark == prompt_mark =>
            {
                if !fallback.frozen {
                    fallback.position = position;
                }
            }
            fallback => {
                *fallback = Some(FallbackSemanticInput {
                    prompt_count,
                    prompt_mark,
                    position,
                    frozen: false,
                });
            }
        }
    }

    /// Freezes an inferred input boundary before application-caused output can
    /// move the cursor. Some shell integrations emit OSC 133 A but omit B on
    /// later prompts; until the first forwarded input, each presented prompt
    /// fragment can safely advance the inferred end of that prompt.
    pub(crate) fn note_forwarded_application_input(&mut self) {
        if let Some(fallback) = &mut self.fallback_semantic_input {
            fallback.frozen = true;
        }
    }

    /// Whether a screen-relative cursor position is at or before the active
    /// OSC 133 input boundary. Readline leaves the prompt immediately before
    /// this boundary, so Backspace must not treat a prompt cell as editable
    /// input when the command line is empty (including queued Backspaces
    /// whose earlier echoes have not reached presentation yet).
    pub(crate) fn position_at_or_before_active_semantic_input(
        &self,
        (row, col): (u16, u16),
    ) -> bool {
        let input_start = self.active_semantic_input_start().or_else(|| {
            self.fallback_semantic_input
                .map(|fallback| fallback.position)
                .filter(|position| *position <= self.application_cursor_history_position())
        });
        let Some(input_start) = input_start else {
            return false;
        };
        HistoryPosition {
            row: self.scrollback_len() + usize::from(row),
            col,
        } <= input_start
    }

    /// Returns the most recently submitted command line delimited by OSC 133
    /// B/C, excluding the prompt. This describes submitted input, not a
    /// transient Readline history selection that has not been executed.
    pub fn last_submitted_input(&mut self) -> Option<String> {
        let marks = self.osc133_marks();
        let alternate_screen = self.screen().alternate_screen();
        let command_index = marks.iter().rposition(|mark| {
            mark.alternate_screen == alternate_screen
                && matches!(mark.kind, Osc133Kind::CommandStart)
        })?;
        let command_start = marks[command_index].position;
        let prompt_index = marks[..command_index].iter().rposition(|mark| {
            mark.alternate_screen == alternate_screen
                && matches!(mark.kind, Osc133Kind::PromptStart)
        });
        let input_start = marks[prompt_index.map_or(0, |index| index + 1)..command_index]
            .iter()
            .rfind(|mark| {
                mark.alternate_screen == alternate_screen
                    && matches!(mark.kind, Osc133Kind::InputStart)
            })?
            .position;
        let mut input = self.contents_between_history(input_start, command_start)?;
        while input.ends_with(['\r', '\n']) {
            input.pop();
        }
        Some(input)
    }

    /// Returns the currently displayed editable input when the latest OSC 133
    /// phase is B (input). Bash does not emit another B for each Readline
    /// history selection, but the original marker remains a reliable prompt
    /// boundary while Up/Down redraw the text after it.
    pub fn active_semantic_input(&mut self) -> Option<String> {
        let input_start = self.active_semantic_input_start()?;
        let (cursor_row, cursor_col) = self.screen().cursor_position();
        let last_col = self.size().1.saturating_sub(1);
        let input_end_col = self
            .screen()
            .rfind_cell(
                |cell| !cell.contents().is_empty(),
                cursor_row,
                cursor_col,
                cursor_row,
                last_col,
            )
            .map_or(cursor_col, |(_, col)| col.saturating_add(1));
        let cursor = HistoryPosition {
            row: self.scrollback_len() + usize::from(cursor_row),
            col: input_end_col,
        };
        let mut input = self.contents_between_history(input_start, cursor)?;
        while matches!(input.chars().last(), Some('\r' | '\n')) {
            input.pop();
        }
        Some(input)
    }

    fn contents_between_history(
        &mut self,
        start: HistoryPosition,
        end: HistoryPosition,
    ) -> Option<String> {
        if start > end {
            return None;
        }
        if matches!(
            self.accessibility_read_state,
            AccessibilityReadState::Frozen { .. }
        ) {
            return contents_between_snapshot_history(&self.committed_snapshot, start, end);
        }
        let saved_offset = self.review_cursor.scrollback();
        let cols = self.size().1;
        let mut contents = String::new();

        for absolute_row in start.row..=end.row {
            let (offset, visible_row) = if absolute_row < self.retained_history_len {
                (self.retained_history_len - absolute_row, 0)
            } else {
                let row = absolute_row - self.retained_history_len;
                if row >= usize::from(self.size().0) {
                    self.engine
                        .select_viewport(Viewport::Scrollback(saved_offset));
                    return None;
                }
                (0, row as u16)
            };
            self.engine.select_viewport(Viewport::Scrollback(offset));
            let start_col = if absolute_row == start.row {
                start.col
            } else {
                0
            };
            let end_col = if absolute_row == end.row {
                end.col
            } else {
                cols
            };
            for col in start_col..end_col.min(cols) {
                contents.push_str(
                    self.screen()
                        .cell(visible_row, col)
                        .map_or("", crate::terminal::Cell::contents),
                );
            }
            if absolute_row != end.row && !self.screen().row_wrapped(visible_row) {
                contents.push('\n');
            }
        }

        self.engine
            .select_viewport(Viewport::Scrollback(saved_offset));
        Some(contents)
    }

    pub(crate) fn copy_review_selection(&mut self, mark: HistoryPosition) -> Option<String> {
        let cursor = self.current_history_position();
        if mark > cursor {
            return None;
        }
        self.contents_between_history(
            mark,
            HistoryPosition {
                row: cursor.row,
                col: cursor.col.saturating_add(1).min(self.size().1),
            },
        )
    }

    /// Moves the cursor to the start of the previous word,
    /// or the beginning of the line if the cursor is in or before the first word.
    /// This method will return true only if the cursor moved to a different word.
    pub fn review_cursor_prev_word(&mut self) -> bool {
        self.review_cursor
            .move_prev_word(self.accessibility_read_state.screen(&self.engine))
    }

    /// Moves the cursor to the start of the next word,
    /// or the end of the line if the cursor is in or past the last word.
    /// This method will return true only if the cursor moved to a different word.
    pub fn review_cursor_next_word(&mut self) -> bool {
        self.review_cursor
            .move_next_word(self.accessibility_read_state.screen(&self.engine))
    }

    /// Moves the review cursor left a column.
    /// If the next cell continues a wide character, it will be skipped.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_left(&mut self) -> bool {
        self.review_cursor
            .move_left(self.accessibility_read_state.screen(&self.engine))
    }

    /// Moves the review cursor right a column.
    /// If the next cell continues a wide character, it will be skipped.
    /// This method will return true only if the cursor moved.
    pub fn review_cursor_right(&mut self) -> bool {
        self.review_cursor
            .move_right(self.accessibility_read_state.screen(&self.engine))
    }

    /// Returns the entire line at the specified row.
    pub fn line(&self, row: u16) -> String {
        self.screen().contents_between(row, 0, row, self.size().1)
    }

    /// Returns the word at the specified coordinates.
    pub fn word(&self, row: u16, col: u16) -> String {
        let start = self.screen().find_word_start(row, col);
        let end = self.screen().find_word_end(row, col);
        self.screen().contents_between(row, start, row, end + 1)
    }

    /// Returns the character at the specified coordinates.
    pub fn character(&self, row: u16, col: u16) -> String {
        self.screen().contents_between(row, col, row, col + 1)
    }

    pub(crate) fn line_with_links(&self, row: u16) -> (String, Vec<Range<usize>>) {
        self.screen()
            .contents_with_links(row, 0, row, self.size().1)
    }

    pub(crate) fn word_with_links(&self, row: u16, col: u16) -> (String, Vec<Range<usize>>) {
        let screen = self.screen();
        let start = screen.find_word_start(row, col);
        let end = screen.find_word_end(row, col);
        screen.contents_with_links(row, start, row, end + 1)
    }

    pub(crate) fn character_with_links(&self, row: u16, col: u16) -> (String, Vec<Range<usize>>) {
        self.screen().contents_with_links(row, col, row, col + 1)
    }

    /// Returns the contents of the full screen, including blank lines.
    pub fn contents_full(&self) -> String {
        self.screen().contents_full()
    }

    /// Writes the contents of the full screen, including blank lines, into `out`.
    pub fn contents_full_into(&self, out: &mut String) {
        self.screen().contents_full_into(out);
    }

    pub fn full_contents_cached(&mut self) -> (&str, &str, &[u64], &[u64]) {
        self.prepare_full_contents_cache();
        self.full_contents_from_cache()
    }

    pub(crate) fn prepare_full_contents_cache(&mut self) {
        self.ensure_cached_full();
        self.ensure_cached_prev_full();
    }

    pub(crate) fn full_contents_from_cache(&self) -> (&str, &str, &[u64], &[u64]) {
        self.text_caches.full.comparison(0)
    }

    pub(crate) fn full_contents_if_cached(&self) -> Option<(&str, &str, &[u64], &[u64])> {
        (self.text_caches.full.current.valid && self.text_caches.full.previous.valid)
            .then(|| self.full_contents_from_cache())
    }

    /// Returns the previous and current complete review documents: retained
    /// history followed by the visible grid. The accompanying hashes use the
    /// same physical-row coordinates as the strings.
    pub(crate) fn prepare_document_contents_cache(&mut self) {
        self.ensure_cached_document();
        self.ensure_cached_prev_document();
    }

    pub(crate) fn document_contents_cached(&self) -> (&str, &str, &[u64], &[u64]) {
        // Align the two retained documents by absolute history row. When the
        // history cap evicts a prefix, comparing the raw strings could mistake
        // a repeated new tail for unchanged text. Removing that known-deleted
        // prefix preserves row identity even when every row has equal text.
        let evicted_rows = self
            .screen()
            .history_origin
            .saturating_sub(self.prev_screen.history_origin);
        self.text_caches.document.comparison(evicted_rows)
    }

    #[cfg(test)]
    pub(crate) fn document_contents_cache_is_prepared_for_test(&self) -> bool {
        self.text_caches.document.current.valid || self.text_caches.document.previous.valid
    }

    pub(crate) fn current_contents_link_spans(&self, document: bool) -> &[std::ops::Range<usize>] {
        let cache = if document {
            &self.text_caches.document
        } else {
            &self.text_caches.full
        };
        debug_assert!(cache.current.valid);
        &cache.current.links
    }

    /// Resolves document identity before automatic reading. Context switches,
    /// resize, reset, and history continuity all reduce to one comparison
    /// contract; consumers only choose between complete-document comparison,
    /// visible-grid comparison, and visible introduction.
    pub(crate) fn prepare_accessible_document_comparison(
        &mut self,
    ) -> AccessibleDocumentComparison {
        self.synchronize_accessible_document_screen();
        let previous = &self.prev_screen;
        let current = self.screen();
        let reintroduce = self.accessible_document_reintroduction_pending
            || self.accessibility_screen_transition_pending
            || previous.screen != current.screen
            || previous.geometry != current.geometry;
        if reintroduce {
            // `prepare_accessible_document_comparison` is the consumption
            // boundary: a context can already be physically finalized before
            // its deferred announcement runs, so ordinary revision
            // finalization cannot own this transition.
            self.accessible_document_reintroduction_pending = false;
            return AccessibleDocumentComparison::Reintroduce;
        }

        if self.accessibility_document_is_continuous() {
            AccessibleDocumentComparison::CompleteDocument
        } else {
            AccessibleDocumentComparison::VisibleGrid
        }
    }

    /// Whether retained history has a continuous row identity across the
    /// current accessibility boundary. A history-only gap prevents a complete
    /// document diff, but does not invalidate fixed visible-grid coordinates.
    fn accessibility_document_is_continuous(&self) -> bool {
        let previous = &self.prev_screen;
        let current = self.screen();

        let Some(previous_end) = previous
            .history_origin
            .checked_add(previous.scrollback_extent)
        else {
            return false;
        };
        let Some(current_end) = current
            .history_origin
            .checked_add(current.scrollback_extent)
        else {
            return false;
        };
        previous.history_origin <= current.history_origin
            && current.history_origin <= previous_end
            && current_end >= previous_end
    }

    pub(crate) fn accessibility_document_changed(&self) -> bool {
        let previous = &self.prev_screen;
        let current = self.screen();
        previous.history_origin != current.history_origin
            || previous.scrollback_extent != current.scrollback_extent
            || self.accessibility_update_summary().history_changed
    }

    fn ensure_cached_full(&mut self) {
        if self.text_caches.full.current.valid {
            return;
        }
        // Move the retained buffers out while borrowing the accessible screen;
        // this does not clone the snapshot or allocate replacement buffers.
        let mut cache = std::mem::take(&mut self.text_caches.full.current);
        cache.refresh(|out, links| {
            self.screen()
                .physical_contents_with_links_into(false, out, links)
        });
        self.text_caches.full.current = cache;
    }

    fn ensure_cached_prev_full(&mut self) {
        self.text_caches
            .full
            .previous
            .refresh(|out, _| self.prev_screen.contents_full_into(out));
    }

    fn ensure_cached_document(&mut self) {
        if self.text_caches.document.current.valid {
            return;
        }
        let use_committed = self.accessibility_uses_committed_snapshot();
        let mut cache = std::mem::take(&mut self.text_caches.document.current);
        cache.refresh(|out, links| {
            if use_committed {
                self.committed_snapshot
                    .physical_contents_with_links_into(true, out, links);
            } else {
                self.engine
                    .snapshot_with_history()
                    .physical_contents_with_links_into(true, out, links);
            }
        });
        self.text_caches.document.current = cache;
    }

    fn ensure_cached_prev_document(&mut self) {
        self.text_caches
            .document
            .previous
            .refresh(|out, _| self.prev_screen.document_contents_into(out));
    }
}

fn row_byte_offset(contents: &str, row: usize) -> usize {
    if row == 0 {
        return 0;
    }
    contents
        .match_indices('\n')
        .nth(row - 1)
        .map_or(contents.len(), |(offset, _)| offset + 1)
}

/// Transfers print and cell-write provenance to accessibility and copies
/// changed-row ranges only when the immediate renderer still owns the batch.
/// Renderer operations, terminal replies, and side effects never enter the
/// presentation journal.
fn take_normalized_accessibility_evidence(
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
fn snapshot_diff_provenance(update: &UpdateSummary) -> UpdateSummary {
    UpdateSummary {
        linear_output_effect: crate::terminal::LinearOutputEffect::Clear,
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

fn snapshot_at_scrollback(snapshot: &TerminalSnapshot, scrollback: usize) -> TerminalSnapshot {
    let height = snapshot.rows.len();
    let history_len = snapshot.scrollback.len();
    let offset = scrollback.min(history_len);
    let end = history_len.saturating_add(height).saturating_sub(offset);
    let start = end.saturating_sub(height);
    let rows = if offset == 0 {
        Arc::clone(&snapshot.rows)
    } else {
        snapshot
            .scrollback
            .iter()
            .chain(snapshot.rows.iter())
            .skip(start)
            .take(height)
            .cloned()
            .collect::<Vec<_>>()
            .into()
    };
    let mut cursor = snapshot.cursor;
    if offset != 0 {
        cursor.visible = false;
    }
    TerminalSnapshot {
        rows,
        scrollback: VecDeque::new(),
        cursor,
        geometry: snapshot.geometry,
        screen: snapshot.screen,
        modes: snapshot.modes,
        title: snapshot.title.clone(),
        working_directory: snapshot.working_directory.clone(),
        progress: snapshot.progress,
        semantic_marks: snapshot.semantic_marks.clone(),
        history_origin: snapshot.history_origin,
        scrollback_extent: snapshot.scrollback_extent,
        viewport: if offset == 0 {
            Viewport::Live
        } else {
            Viewport::Scrollback(offset)
        },
    }
}

/// Fits an immutable frame to the current compositor grid without reflowing
/// its text. Accessibility retains the original snapshot and geometry; this
/// clone only prevents a resized overlay/underlay from leaving live cells
/// uncovered on the physical terminal.
fn fit_snapshot_to_geometry(snapshot: &mut TerminalSnapshot, geometry: TerminalGeometry) {
    let cols = usize::from(geometry.cols);
    if snapshot.geometry == geometry
        && snapshot.rows.len() == usize::from(geometry.rows)
        && snapshot.rows.iter().all(|row| {
            row.cells.len() == cols && !row.cells.last().is_some_and(crate::terminal::Cell::is_wide)
        })
    {
        snapshot.cursor.row = snapshot.cursor.row.min(geometry.rows.saturating_sub(1));
        snapshot.cursor.col = snapshot.cursor.col.min(geometry.cols.saturating_sub(1));
        return;
    }
    let rows = Arc::make_mut(&mut snapshot.rows);
    for row in rows.iter_mut() {
        let cells = Arc::make_mut(&mut row.cells);
        cells.resize(cols, crate::terminal::Cell::default());
        if cells.last().is_some_and(crate::terminal::Cell::is_wide) {
            *cells.last_mut().expect("row has a final cell") = crate::terminal::Cell::default();
        }
    }
    rows.resize_with(usize::from(geometry.rows), || crate::terminal::Row {
        cells: Arc::new(vec![crate::terminal::Cell::default(); cols]),
        wrapped: false,
    });
    snapshot.geometry = geometry;
    snapshot.cursor.row = snapshot.cursor.row.min(geometry.rows.saturating_sub(1));
    snapshot.cursor.col = snapshot.cursor.col.min(geometry.cols.saturating_sub(1));
}

fn contents_between_snapshot_history(
    snapshot: &TerminalSnapshot,
    start: HistoryPosition,
    end: HistoryPosition,
) -> Option<String> {
    let rows = snapshot.scrollback.iter().chain(snapshot.rows.iter());
    let logical_rows = snapshot
        .scrollback
        .len()
        .saturating_add(snapshot.rows.len());
    if start > end || end.row >= logical_rows {
        return None;
    }
    let cols = snapshot.size().1;
    let mut contents = String::new();
    for (absolute_row, row) in rows
        .enumerate()
        .skip(start.row)
        .take(end.row.saturating_sub(start.row).saturating_add(1))
    {
        let start_col = if absolute_row == start.row {
            start.col
        } else {
            0
        };
        let end_col = if absolute_row == end.row {
            end.col
        } else {
            cols
        };
        for col in start_col..end_col.min(cols) {
            contents.push_str(
                row.cells
                    .get(usize::from(col))
                    .map_or("", crate::terminal::Cell::contents),
            );
        }
        if absolute_row != end.row && !row.wrapped {
            contents.push('\n');
        }
    }
    Some(contents)
}

fn compute_row_hashes(source: &str, out: &mut Vec<u64>) {
    out.clear();
    for line in source.split_terminator('\n') {
        out.push(fnv1a_64(line.as_bytes()));
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    #[test]
    fn cell_write_retained_bytes_count_inline_storage_once_and_spilled_capacity() {
        use crate::terminal::{TerminalCellWrite, UpdateSummary};
        let mut update = UpdateSummary::default();
        let fixed = super::AccessibilityJournalEntry::retained_bytes(&update);
        let write = |col| TerminalCellWrite {
            row: 0,
            col,
            columns: 1,
            revision: 1,
        };
        update.cell_writes.push(write(0));
        assert_eq!(
            super::AccessibilityJournalEntry::retained_bytes(&update),
            fixed
        );
        update.cell_writes.push(write(2));
        update.cell_writes.reserve(8);
        assert_eq!(
            super::AccessibilityJournalEntry::retained_bytes(&update),
            fixed + update.cell_writes.capacity() * std::mem::size_of::<TerminalCellWrite>(),
        );
        // Clearing logical evidence must not hide a retained heap allocation.
        update.cell_writes.clear();
        assert!(super::AccessibilityJournalEntry::retained_bytes(&update) > fixed);
    }

    use super::{
        ApplicationAccessibilityPolicy, PRESENTED_HISTORY_MAX_DELTA_DEPTH,
        PRESENTED_HISTORY_MAX_RETAINED_ROWS, SessionStatus, View, compute_row_hashes,
        fit_snapshot_to_geometry, fnv1a_64,
    };
    use crate::{
        presentation::SurfaceId,
        terminal::{HistoryPosition, SemanticKind as Osc133Kind, TerminalGeometry, Viewport},
    };
    use std::sync::Arc;

    fn accessibility_apc(payload: &str) -> Vec<u8> {
        let mut sequence = b"\x1B_".to_vec();
        sequence.extend_from_slice(payload.as_bytes());
        sequence.extend_from_slice(b"\x1B\\");
        sequence
    }

    fn application_command(token: &str, command: &str) -> Vec<u8> {
        accessibility_apc(&format!("Lector;A11y;1;{token};{command}"))
    }

    #[test]
    fn application_accessibility_requires_the_current_negotiated_token() {
        let mut view = View::new(3, 20);
        let mut other_view = View::new(3, 20);
        let other_token = other_view.query_application_accessibility_token();
        let token = view.query_application_accessibility_token();
        assert_ne!(token, other_token);

        view.process_changes(&accessibility_apc("Lector;A11y;1;set;auto=0;cursor=0"));
        view.process_changes(&accessibility_apc("Lector;A11y;1;say;68656c6c6f"));
        view.process_changes(&application_command(&other_token, "enable"));
        view.process_changes(&application_command(&other_token, "set;auto=0;cursor=0"));
        view.process_changes(&application_command(&token, "set;auto=0;cursor=0"));
        assert_eq!(view.application_accessibility_policy(), Default::default());
        assert!(view.take_presented_application_speech().is_empty());
        assert!(!view.take_application_accessibility_announcement());

        view.process_changes(&application_command(&token, "enable"));
        view.process_changes(&application_command(&token, "set;auto=0;cursor=0"));
        assert!(view.application_accessibility_policy().suppress_auto_read);
        assert!(view.take_application_accessibility_announcement());
        assert_eq!(view.query_application_accessibility_token(), token);
        view.process_changes(&application_command(&token, "enable"));
        assert!(!view.take_application_accessibility_announcement());

        view.process_changes(&application_command(&token, "say;68656c6c6f"));
        let speech = view.take_presented_application_speech();
        assert_eq!(speech.len(), 1);
        assert_eq!(speech[0].text, "hello");
        assert!(view.take_presented_application_speech().is_empty());

        let mut output = application_command(&token, "end");
        output.extend_from_slice(b"\x1Bc");
        view.process_changes(&output);
        assert_eq!(view.application_accessibility_policy(), Default::default());
        view.process_changes(&application_command(&token, "enable"));
        assert!(!view.take_application_accessibility_announcement());
        let next_token = view.query_application_accessibility_token();
        assert_ne!(next_token, token);
        view.process_changes(&application_command(&next_token, "enable"));
        assert!(view.take_application_accessibility_announcement());
    }

    #[test]
    fn terminal_context_boundaries_require_a_new_activation() {
        let mut view = View::new(3, 20);
        let mut token = view.query_application_accessibility_token();
        view.process_changes(&application_command(&token, "enable"));
        assert!(view.take_application_accessibility_announcement());

        for reset in [b"\x1B[!p".as_slice(), b"\x1Bc", b"\x1B[?1049h\x1B[?1049l"] {
            view.process_changes(&application_command(&token, "set;auto=0;cursor=0"));
            assert!(
                view.application_accessibility_policy()
                    .suppress_cursor_tracking
            );

            let mut output = accessibility_apc("Lector;A11y;1;query;7");
            output.extend_from_slice(reset);
            output.extend(application_command(&token, "enable"));
            output.extend(application_command(&token, "set;auto=0;cursor=0"));
            output.extend(accessibility_apc("Lector;A11y;1;query;8"));
            let batch = view.process_changes_with_batch(&output, true);
            assert_eq!(view.application_accessibility_policy(), Default::default());
            let replies = std::str::from_utf8(&batch.pty_replies).unwrap();
            assert!(!replies.contains("capabilities;7;"));
            assert!(replies.contains("capabilities;8;"));
            assert_eq!(
                view.toggle_application_accessibility(),
                SessionStatus::Unavailable
            );
            let new_token = view.query_application_accessibility_token();
            assert_ne!(token, new_token);
            token = new_token;
            view.process_changes(&application_command(&token, "enable"));
            assert!(view.take_application_accessibility_announcement());
        }
    }

    #[test]
    fn application_accessibility_follows_presentation_and_drops_hidden_speech() {
        let mut view = View::new(3, 20);
        view.enable_presentation_tracking();
        let token = view.query_application_accessibility_token();
        view.process_changes(&application_command(&token, "enable"));
        view.process_changes(&application_command(&token, "set;auto=0;cursor=0"));
        view.process_changes(&application_command(&token, "say;7265616479"));

        assert_eq!(view.application_accessibility_policy(), Default::default());
        assert!(!view.take_application_accessibility_announcement());
        assert!(view.take_presented_application_speech().is_empty());
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        assert!(
            view.application_accessibility_policy()
                .suppress_cursor_tracking
        );
        assert!(view.take_application_accessibility_announcement());
        let speech = view.take_presented_application_speech();
        assert_eq!(speech.len(), 1);
        assert_eq!(speech[0].text, "ready");

        let hidden = application_command(&token, "say;68696464656e");
        view.process_changes_with_batch(&hidden, false);
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        assert!(view.take_presented_application_speech().is_empty());
    }

    #[test]
    fn local_mute_tracks_presented_policy_and_discards_speech() {
        let mut view = View::new(3, 20);
        view.enable_presentation_tracking();
        let token = view.query_application_accessibility_token();
        view.process_changes(&application_command(&token, "enable"));
        view.process_changes(&application_command(&token, "set;auto=0;cursor=0"));
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        assert!(
            view.application_accessibility_policy()
                .suppress_cursor_tracking
        );

        view.process_changes(&application_command(&token, "say;6f6c64"));
        let old_frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert_eq!(
            view.toggle_application_accessibility(),
            SessionStatus::Muted
        );
        assert_eq!(view.application_accessibility_policy(), Default::default());
        view.process_changes(&application_command(&token, "say;6d75746564"));
        view.process_changes(&application_command(&token, "set;auto=1;cursor=0"));
        assert!(view.apply_presented_frame(old_frame));
        assert_eq!(view.application_accessibility_policy(), Default::default());
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        assert_eq!(
            view.toggle_application_accessibility(),
            SessionStatus::Enabled
        );
        assert_eq!(
            view.application_accessibility_policy(),
            ApplicationAccessibilityPolicy {
                suppress_auto_read: false,
                suppress_cursor_tracking: true,
            }
        );
        assert!(view.take_presented_application_speech().is_empty());
        assert!(!view.take_application_accessibility_announcement());
    }

    #[test]
    fn application_accessibility_state_enforces_entry_and_byte_bounds() {
        use super::{
            APPLICATION_SPEECH_MAX_BYTES, APPLICATION_SPEECH_MAX_ENTRIES,
            ApplicationAccessibilitySpeech, ApplicationAccessibilityState, ViewRevision,
        };

        let mut state = ApplicationAccessibilityState::default();
        for idx in 0..=(APPLICATION_SPEECH_MAX_ENTRIES + 2) {
            state.queue_application_speech(
                1,
                ViewRevision(idx as u64 + 1),
                ApplicationAccessibilitySpeech {
                    text: format!("msg-{idx}"),
                    ..Default::default()
                },
            );
        }
        assert_eq!(state.pending_speech.len(), APPLICATION_SPEECH_MAX_ENTRIES);
        assert_eq!(
            state.pending_speech.front().unwrap().revision,
            ViewRevision(4)
        );

        let taken = state.take_presented_speech(1, ViewRevision(10));
        assert_eq!(taken.len(), 7);
        assert_eq!(taken[0].text, "msg-3");
        assert_eq!(taken[6].text, "msg-9");

        // Stale epoch entries before epoch 2 are dropped without delivery.
        let taken = state.take_presented_speech(2, ViewRevision(10));
        assert!(taken.is_empty());
        assert_eq!(state.pending_speech_bytes, 0);

        let chunk_bytes = APPLICATION_SPEECH_MAX_BYTES / 3;
        for idx in 1..=4 {
            state.queue_application_speech(
                2,
                ViewRevision(idx),
                ApplicationAccessibilitySpeech {
                    text: "a".repeat(chunk_bytes),
                    ..Default::default()
                },
            );
        }
        assert!(state.pending_speech_bytes <= APPLICATION_SPEECH_MAX_BYTES);
        assert_eq!(state.pending_speech.len(), 3);
        assert_eq!(
            state.pending_speech.front().unwrap().revision,
            ViewRevision(2)
        );
        let delivered = state.take_presented_speech(2, ViewRevision(4));
        assert_eq!(delivered.len(), 3);
        assert_eq!(state.pending_speech_bytes, 0);
    }

    #[test]
    fn application_accessibility_state_clamps_policy_floor_and_resets_indent() {
        use super::{ApplicationAccessibilityPolicy, ApplicationAccessibilityState, ViewRevision};

        let mut state = ApplicationAccessibilityState::default();
        state.set_internal_policy(true);
        assert!(state.semantic_indentation_changed(4));
        assert!(!state.semantic_indentation_changed(4));

        state.clear(ViewRevision(5));
        assert_eq!(state.live_policy(), Default::default());
        assert_eq!(state.presented_policy(), Default::default());
        assert!(state.semantic_indentation_changed(4));

        let suppressing = ApplicationAccessibilityPolicy {
            suppress_auto_read: true,
            suppress_cursor_tracking: true,
        };
        state.apply_presented_policy(false, ViewRevision(10), suppressing);
        assert_eq!(state.presented_policy(), Default::default());

        state.apply_presented_policy(true, ViewRevision(4), suppressing);
        assert_eq!(state.presented_policy(), Default::default());

        state.apply_presented_policy(true, ViewRevision(5), suppressing);
        assert_eq!(state.presented_policy(), suppressing);
    }

    #[test]
    fn review_cursor_state_clamps_displaced_cursor_and_clears_frozen_mark() {
        use super::{AccessibilityReadState, ReviewCursorState};
        use crate::terminal::{ScreenIdentity, TerminalSnapshot};

        let mut cursor = ReviewCursorState::new((3, 7), ScreenIdentity::Primary);
        let mut read_state = AccessibilityReadState::Frozen {
            screen: Box::new(TerminalSnapshot::default()),
            review_scrollback: 1,
            review_mark: Some(HistoryPosition { row: 2, col: 4 }),
            review_mark_changed: false,
            history_changed: false,
        };

        cursor.clamp_and_clear_displaced_mark((4, 8), &mut read_state);
        assert_eq!(cursor.position(), (3, 7));
        assert!(matches!(
            read_state,
            AccessibilityReadState::Frozen {
                review_mark: Some(HistoryPosition { row: 2, col: 4 }),
                review_mark_changed: false,
                ..
            }
        ));

        cursor.clamp_and_clear_displaced_mark((2, 5), &mut read_state);
        assert_eq!(cursor.position(), (1, 4));
        assert!(matches!(
            read_state,
            AccessibilityReadState::Frozen {
                review_mark: None,
                review_mark_changed: true,
                ..
            }
        ));
    }

    #[test]
    fn review_cursor_state_translates_selection_and_mark_across_history_transitions() {
        use super::ReviewCursorState;
        use crate::terminal::{Cell, Row, ScreenIdentity, TerminalGeometry, TerminalSnapshot};

        let snapshot = |rows: u16,
                        cols: u16,
                        screen: ScreenIdentity,
                        history_origin: usize,
                        scrollback_extent: usize| TerminalSnapshot {
            rows: Arc::new(vec![
                Row {
                    cells: Arc::new(vec![Cell::default(); usize::from(cols)]),
                    wrapped: false,
                };
                usize::from(rows)
            ]),
            geometry: TerminalGeometry::from_cells(rows, cols),
            screen,
            history_origin,
            scrollback_extent,
            ..TerminalSnapshot::default()
        };

        let old = snapshot(2, 10, ScreenIdentity::Primary, 0, 2);
        let advanced = snapshot(2, 10, ScreenIdentity::Primary, 1, 2);
        assert_eq!(
            ReviewCursorState::translate_review_selection(2, (1, 4), &old, &advanced),
            (2, (0, 4))
        );
        assert_eq!(
            ReviewCursorState::translate_history_position(
                HistoryPosition { row: 1, col: 3 },
                &old,
                &advanced,
            ),
            Some(HistoryPosition { row: 0, col: 3 })
        );

        let evicted = snapshot(2, 10, ScreenIdentity::Primary, 2, 2);
        assert_eq!(
            ReviewCursorState::translate_review_selection(2, (1, 4), &old, &evicted),
            (2, (0, 4))
        );
        assert_eq!(
            ReviewCursorState::translate_history_position(
                HistoryPosition { row: 1, col: 3 },
                &old,
                &evicted,
            ),
            None
        );

        let alternate = snapshot(2, 10, ScreenIdentity::Alternate, 0, 0);
        assert_eq!(
            ReviewCursorState::translate_history_position(
                HistoryPosition { row: 0, col: 0 },
                &old,
                &alternate,
            ),
            None
        );
    }

    #[test]
    fn review_cursor_state_plans_activation_transitions_across_contexts() {
        use super::{ReviewActivationTransition, ReviewCursorState};
        use crate::terminal::ScreenIdentity;

        let mut state = ReviewCursorState::new((0, 0), ScreenIdentity::Primary);

        assert!(matches!(
            state.plan_activation(ScreenIdentity::Primary, 0),
            ReviewActivationTransition::FollowApplicationCursor { clear_mark: false }
        ));

        state.set_position((1, 3));
        state.set_follow_pending(true);
        assert!(matches!(
            state.plan_activation(ScreenIdentity::Primary, 2),
            ReviewActivationTransition::PreserveCurrent
        ));
        assert!(!state.follow_pending());

        assert!(matches!(
            state.plan_activation(ScreenIdentity::Alternate, 2),
            ReviewActivationTransition::FollowApplicationCursor { clear_mark: true }
        ));

        state.set_position((0, 5));
        assert!(matches!(
            state.plan_activation(ScreenIdentity::Primary, 0),
            ReviewActivationTransition::RestorePrimarySelection {
                scrollback: 2,
                cursor: (1, 3),
            }
        ));

        assert!(matches!(
            state.plan_activation(ScreenIdentity::Primary, 2),
            ReviewActivationTransition::PreserveCurrent
        ));
    }

    #[test]
    fn resize_clamps_review_cursor_and_clears_displaced_mark() {
        let mut view = View::new(4, 8);
        view.set_review_cursor_position((3, 7));
        view.set_review_mark();

        view.set_size(2, 5);

        assert_eq!(view.review_cursor_position(), (1, 4));
        assert_eq!(view.review_mark_position(), None);
    }

    #[test]
    fn document_deactivation_does_not_finalize_a_presented_update() {
        let mut view = View::new(2, 20);
        view.enable_presentation_tracking();
        view.mark_accessible_document_context_active();
        view.process_changes(b"presented but pending speech");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        assert!(view.accessibility_has_unfinalized_presentation());

        assert!(view.deactivate_accessible_document_context());

        assert!(
            view.accessibility_has_unfinalized_presentation(),
            "covering a document must preserve its stabilization boundary"
        );
    }

    #[test]
    fn reactivated_document_finalizes_its_restored_baseline_without_a_new_receipt() {
        let mut view = View::new(2, 20);
        view.enable_presentation_tracking();
        view.mark_accessible_document_context_active();

        view.process_changes(b"before");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        view.finalize_changes(1);
        assert!(view.deactivate_accessible_document_context());

        view.process_changes(b"\r\nafter");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        view.finalize_changes(2);
        assert!(!view.accessibility_has_unfinalized_presentation());

        assert!(view.activate_accessible_document_context());
        let (previous, current, _, _) = view.full_contents_cached();
        assert_ne!(previous, current);
        view.finalize_changes(3);

        let (previous, current, previous_hashes, current_hashes) = view.full_contents_cached();
        assert!(
            previous == current && previous_hashes == current_hashes,
            "the catch-up boundary must be consumed even when the hidden frame was already finalized"
        );
    }

    #[test]
    fn resize_preserves_mark_when_review_cursor_remains_valid() {
        let mut view = View::new(4, 8);
        view.set_review_cursor_position((1, 2));
        view.set_review_mark();

        view.set_size(3, 6);

        assert_eq!(view.review_cursor_position(), (1, 2));
        assert_eq!(
            view.review_mark_position(),
            Some(HistoryPosition { row: 1, col: 2 })
        );
    }

    #[test]
    fn finalize_advances_screen_and_clears_pending_update() {
        let mut view = View::new(2, 8);
        view.process_changes(b"hello");
        assert_eq!(view.update_summary().printed_text(), "hello");
        assert_ne!(view.screen().contents(), view.prev_screen().contents());

        view.finalize_changes(42);

        assert_eq!(view.update_summary().batch_count, 0);
        assert_eq!(view.screen().contents(), view.prev_screen().contents());
        assert_eq!(view.prev_screen_time, 42);
    }

    #[test]
    fn standalone_batch_retains_its_full_nonrenderer_summary() {
        let mut view = View::new(2, 16);
        let batch = view.process_changes_with_batch(b"hello\x07\x1b]2;pane title\x07\x1b[6n", true);
        let retained = view.update_summary();

        assert_eq!(retained.batch_count, batch.batch_count);
        assert_eq!(retained.effects, batch.effects);
        assert_eq!(retained.pty_replies, batch.pty_replies);
        assert_eq!(retained.printed_text(), batch.printed_text());
        assert_eq!(retained.damage, batch.damage);
        assert_eq!(retained.changed_rows, batch.changed_rows);
        assert_eq!(retained.cursor_before, batch.cursor_before);
        assert_eq!(retained.cursor_after, batch.cursor_after);
        assert_eq!(retained.screen_before, batch.screen_before);
        assert_eq!(retained.screen_after, batch.screen_after);
        assert!(
            retained.operations.is_empty(),
            "renderer-only operations must not accumulate in the standalone summary"
        );
    }

    #[test]
    fn unscrolled_updates_do_not_materialize_retained_history() {
        let mut view = View::new_with_scrollback(2, 8, 32);
        let mut history = Vec::new();
        for _ in 0..40 {
            history.extend_from_slice(b"line\r\n");
        }
        view.process_changes(&history);
        view.finalize_changes(0);
        assert_eq!(view.scrollback_len(), 32);

        view.engine.reset_snapshot_refresh_counts();
        view.process_changes(b"current");
        assert_eq!(
            view.engine.snapshot_refresh_counts(),
            (1, 0),
            "an unscrolled update should refresh only the live Ghostty grid"
        );

        view.engine.reset_snapshot_refresh_counts();
        let snapshot = view.with_live_screen(|view| view.live_screen().clone());
        assert_eq!(snapshot.viewport, Viewport::Live);
        assert_eq!(
            view.engine.snapshot_refresh_counts(),
            (0, 0),
            "borrowing an already-live screen should not refresh or copy history"
        );
    }

    #[test]
    fn cached_contents_follow_process_and_finalize_lifecycle() {
        let mut view = View::new(2, 8);
        view.process_changes(b"old");
        view.finalize_changes(1);
        view.process_changes(b"\rnew");

        let (previous, current, previous_hashes, current_hashes) = view.full_contents_cached();
        assert!(previous.starts_with("old"));
        assert!(current.starts_with("new"));
        assert_ne!(previous_hashes, current_hashes);

        view.finalize_changes(2);
        let (previous, current, previous_hashes, current_hashes) = view.full_contents_cached();
        assert_eq!(previous, current);
        assert_eq!(previous_hashes, current_hashes);
    }

    #[test]
    fn text_caches_finalize_independently_and_reuse_invalidated_buffers() {
        for prepare_full in [false, true] {
            for prepare_document in [false, true] {
                let mut view = View::new(2, 8);
                // Warm both previous entries before invalidating the current
                // entries, so cold finalization must discard a valid baseline.
                view.prepare_full_contents_cache();
                view.prepare_document_contents_cache();
                view.process_changes(b"one\r\ntwo\r\nthree");
                if prepare_full {
                    view.prepare_full_contents_cache();
                }
                if prepare_document {
                    view.prepare_document_contents_cache();
                }
                view.finalize_changes(1);
                assert_eq!(view.text_caches.full.previous.valid, prepare_full);
                assert_eq!(view.text_caches.document.previous.valid, prepare_document);

                view.prepare_full_contents_cache();
                view.prepare_document_contents_cache();
                let full_capacity = view.text_caches.full.current.text.capacity();
                let document_capacity = view.text_caches.document.current.text.capacity();
                let full_hash_capacity = view.text_caches.full.current.row_hashes.capacity();
                let document_hash_capacity =
                    view.text_caches.document.current.row_hashes.capacity();
                view.process_changes(b"\rnew");
                assert!(!view.text_caches.full.current.valid);
                assert!(!view.text_caches.document.current.valid);
                assert!(view.text_caches.full.previous.valid);
                assert!(view.text_caches.document.previous.valid);
                assert_eq!(view.text_caches.full.current.text.capacity(), full_capacity);
                assert_eq!(
                    view.text_caches.document.current.text.capacity(),
                    document_capacity
                );
                assert_eq!(
                    view.text_caches.full.current.row_hashes.capacity(),
                    full_hash_capacity
                );
                assert_eq!(
                    view.text_caches.document.current.row_hashes.capacity(),
                    document_hash_capacity
                );

                view.prepare_full_contents_cache();
                view.prepare_document_contents_cache();
                assert_eq!(view.text_caches.full.current.text.capacity(), full_capacity);
                assert_eq!(
                    view.text_caches.document.current.text.capacity(),
                    document_capacity
                );
                assert_eq!(
                    view.text_caches.full.current.row_hashes.capacity(),
                    full_hash_capacity
                );
                assert_eq!(
                    view.text_caches.document.current.row_hashes.capacity(),
                    document_hash_capacity
                );
                let (previous, current, _, _) = view.full_contents_from_cache();
                assert_eq!(previous, "two\nthree\n");
                assert_eq!(current, "two\nnewee\n");
                let (previous, current, _, _) = view.document_contents_cached();
                assert_eq!(previous, "one\ntwo\nthree\n");
                assert_eq!(current, "one\ntwo\nnewee\n");

                // A baseline handoff invalidates only the previous snapshots.
                let baseline = view.snapshot_with_history();
                view.install_accessible_document_baseline(baseline);
                assert!(view.text_caches.full.current.valid);
                assert!(view.text_caches.document.current.valid);
                assert!(!view.text_caches.full.previous.valid);
                assert!(!view.text_caches.document.previous.valid);
                view.prepare_full_contents_cache();
                view.prepare_document_contents_cache();
                let (previous, current, _, _) = view.full_contents_from_cache();
                assert_eq!(previous, current);
                let (previous, current, _, _) = view.document_contents_cached();
                assert_eq!(previous, current);
            }
        }
    }

    #[test]
    fn presentation_tracking_defers_ordinary_output_until_its_frame_flushes() {
        let mut view = View::new(2, 16);
        view.process_changes(b"old");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\x1b[2Knew");
        let frame = view.capture_live_presentation_frame(SurfaceId(7));
        assert!(
            frame.history.is_none(),
            "ordinary visible updates must not copy unchanged scrollback"
        );

        assert_eq!(view.line(0), "old");
        assert!(!view.application_transaction_open());
        assert!(view.accessibility_awaiting_presentation());
        assert!(view.apply_presented_frame(frame));
        assert_eq!(view.line(0), "new");
        assert!(!view.accessibility_awaiting_presentation());
    }

    #[test]
    fn tracking_keeps_a_real_close_private_until_the_closed_frame_flushes() {
        let mut view = View::new(1, 20);
        view.process_changes(b"old");
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?2026h\r\x1b[2Kpartial");
        assert!(view.application_transaction_open());
        assert_eq!(view.line(0), "old");

        view.process_changes(b"\r\x1b[2Kcommitted\x1b[?2026l");
        let closed = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(closed.synchronized_output_closed);
        assert!(!view.application_transaction_open());
        assert!(view.accessibility_awaiting_presentation());
        assert_eq!(view.line(0), "old");

        assert!(view.apply_presented_frame(closed));
        assert_eq!(view.line(0), "committed");
        assert!(!view.accessibility_awaiting_presentation());
        assert!(view.accessibility_presentation_synchronized_output_closed());
    }

    #[test]
    fn osc133_prompt_boundaries_do_not_become_stabilization_boundaries() {
        let mut view = View::new(1, 24);
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b]133;A\x07$ ");
        let partial = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(!partial.synchronized_output_closed);
        assert!(view.apply_presented_frame(partial));

        view.process_changes(b"ready \x1b]133;B\x07");
        let complete = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(!complete.synchronized_output_closed);
        assert!(view.apply_presented_frame(complete));
        assert!(!view.accessibility_presentation_synchronized_output_closed());
    }

    #[test]
    fn a_new_prompt_marker_at_the_same_cell_remains_distinct_semantic_history() {
        let mut view = View::new(1, 24);
        view.process_changes(b"\x1b]133;A\x07$ ");
        let first_count = view.osc133_marks().len();
        view.finalize_changes(1);

        view.process_changes(b"\r\x1b]133;A\x07$ ");
        assert_eq!(view.osc133_marks().len(), first_count + 1);
    }

    #[test]
    fn cursor_restore_at_end_of_update_is_retained_as_painting_provenance() {
        let mut view = View::new(1, 24);
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?25llegacy redraw\x1b[?25h");
        let restored = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(restored.cursor_visibility_restored);
        assert!(view.apply_presented_frame(restored));
        assert!(view.presented_revision_cursor_restored);

        view.process_changes(b" trailing");
        let trailing = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(!trailing.cursor_visibility_restored);
    }

    #[test]
    fn alternate_screen_review_context_restores_the_primary_selection() {
        let mut view = View::new(4, 40);
        view.process_changes(b"saved review\r\nprimary cursor");
        view.finalize_changes(0);
        view.prepare_review_cursor_for_activation();
        view.set_review_cursor_position((0, 0));

        view.process_changes(b"\x1b[?1049h\x1b[2J\x1b[Halternate\x1b[3;5H");
        view.prepare_review_cursor_for_activation();
        assert_eq!(view.review_cursor_position(), (2, 4));
        view.finalize_changes(1);

        view.process_changes(b"\x1b[?1049l");
        view.prepare_review_cursor_for_activation();
        assert_eq!(view.review_cursor_position(), (0, 0));
        assert_eq!(view.line(0), "saved review");
    }

    #[test]
    fn output_after_a_synchronized_close_requires_ordinary_stabilization() {
        let mut view = View::new(1, 24);
        view.process_changes(b"old");
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?2026h\rfinal\x1b[?2026l trailing");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(!frame.synchronized_output_closed);
        assert!(view.apply_presented_frame(frame));
        assert!(!view.accessibility_presentation_synchronized_output_closed());
    }

    #[test]
    fn timed_out_frames_publish_the_exact_revision_that_reached_the_terminal() {
        let mut view = View::new(1, 20);
        view.process_changes(b"old");
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?2026h\r\x1b[2Kpartial");
        let timed_out = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\x1b[2Knewer");
        let newest = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(timed_out));
        assert_eq!(view.line(0), "partial");
        assert!(view.application_transaction_open());
        assert!(view.accessibility_awaiting_presentation());

        assert!(view.apply_presented_frame(newest));
        assert_eq!(view.line(0), "newer");
        assert!(!view.accessibility_awaiting_presentation());
    }

    #[test]
    fn parser_ahead_receipt_publishes_its_exact_lf_and_continuation_facts() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"receipt line\r\n");
        let completed = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"newer parser text\x1b[");
        let continuation = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(completed));
        assert!(view.accessibility_awaiting_presentation());
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "receipt line\n"
        );
        assert!(!view.accessibility_update_summary().parser_continuation);
        assert!(!view.accessibility_update_summary().output_report_structural);
        assert!(view.accessibility_completes_linear_output_record());

        view.finalize_changes(1);
        assert!(view.apply_presented_frame(continuation));
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "newer parser text"
        );
        assert!(view.accessibility_update_summary().parser_continuation);
        assert!(!view.accessibility_completes_linear_output_record());
    }

    #[test]
    fn parser_ahead_receipt_keeps_its_structural_classifier_fact() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[2J\x1b[Hstructural frame");
        let structural = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b" newer ordinary text");

        assert!(view.apply_presented_frame(structural));
        assert!(view.accessibility_update_summary().output_report_structural);
        assert!(!view.accessibility_update_summary().parser_continuation);
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "structural frame"
        );
    }

    #[test]
    fn receipt_evidence_preserves_the_starting_column_for_carriage_return_classification() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"prefix");
        let baseline = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(baseline));
        view.finalize_changes(1);

        view.process_changes(b"\rreplacement\n");
        let overwritten = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(overwritten));
        assert_eq!(view.accessibility_update_summary().cursor_before.col, 6);
        assert!(!view.accessibility_completes_linear_output_record());
    }

    #[test]
    fn screen_transition_epoch_preserves_an_older_receipt_without_crossing_contexts() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"primary record\r\n");
        let primary = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\x1b[?1049h\x1b[2J\x1b[Halternate line");
        let alternate = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(primary));
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "primary record\n"
        );
        view.finalize_changes(1);

        assert!(view.apply_presented_frame(alternate));
        assert_eq!(
            view.accessibility_update_summary().screen_before,
            crate::terminal::ScreenIdentity::Primary
        );
        assert_eq!(
            view.accessibility_update_summary().screen_after,
            crate::terminal::ScreenIdentity::Alternate
        );
        assert!(view.accessibility_update_summary().output_report_structural);
        assert!(
            !view
                .accessibility_update_summary()
                .printed_text()
                .contains("primary record")
        );
    }

    #[test]
    fn ordered_split_receipts_extend_only_the_presented_evidence_prefix() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"split");
        let partial = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b" record\r\n");
        let complete = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(partial));
        assert_eq!(view.accessibility_update_summary().printed_text(), "split");
        assert!(!view.accessibility_completes_linear_output_record());

        assert!(view.apply_presented_frame(complete));
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "split record\n"
        );
        assert!(view.accessibility_completes_linear_output_record());
    }

    #[test]
    fn replacement_receipt_collects_skipped_revision_evidence_once() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"replacement");
        let obsolete = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b" winner\r\n");
        let winner = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(winner));
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "replacement winner\n"
        );
        assert!(view.accessibility_completes_linear_output_record());
        assert!(!view.apply_presented_frame(obsolete));
    }

    #[test]
    fn accessibility_handoff_epoch_rejects_stale_receipt_evidence() {
        let mut view = View::new(4, 40);
        view.enable_presentation_tracking();

        view.process_changes(b"stale record\r\n\x1b]133;B\x07");
        let stale = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(!stale.synchronized_output_closed);
        view.clear_update_summary();
        let handoff_epoch = view.live_accessibility_epoch;
        view.process_changes(b"fresh record\r\n");
        let fresh = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(stale));
        assert_eq!(view.presented_accessibility_epoch, handoff_epoch);
        assert_eq!(view.accessibility_update_summary().batch_count, 0);
        assert!(!view.accessibility_presentation_synchronized_output_closed());
        assert!(!view.accessibility_completes_linear_output_record());

        assert!(view.apply_presented_frame(fresh));
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "fresh record\n"
        );
        assert!(view.accessibility_completes_linear_output_record());
    }

    #[test]
    fn journal_lookup_matches_exact_epoch_and_keeps_future_receipts() {
        use super::{AccessibilityEpoch, AccessibilityJournal, ViewRevision};
        use crate::terminal::UpdateSummary;

        let epoch = AccessibilityEpoch {
            generation: 1,
            start_revision: ViewRevision(0),
        };
        let different_start = AccessibilityEpoch {
            start_revision: ViewRevision(1),
            ..epoch
        };
        let different_generation = AccessibilityEpoch {
            generation: 2,
            ..epoch
        };
        let mut journal = AccessibilityJournal::default();
        for (revision, context) in [
            (1, epoch),
            (2, different_start),
            (3, epoch),
            (4, different_generation),
            (5, epoch),
        ] {
            journal.insert(
                context,
                ViewRevision(revision),
                UpdateSummary::default(),
                revision == 3,
            );
        }
        let one_entry = journal.entries.back().unwrap().retained_bytes;
        let found = journal
            .pop_matching_through(epoch, ViewRevision(1), ViewRevision(4))
            .unwrap();
        assert_eq!(found.revision, ViewRevision(3));
        assert!(found.requires_snapshot_diff);
        assert!(
            journal
                .pop_matching_through(epoch, ViewRevision(1), ViewRevision(4))
                .is_none()
        );
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries.front().unwrap().revision, ViewRevision(5));
        assert_eq!(journal.retained_bytes, one_entry);
        assert!(!journal.has_gap(ViewRevision(0), ViewRevision(5)));
    }

    #[test]
    fn journal_byte_overflow_and_partial_pruning_preserve_gap_accounting() {
        use super::{
            ACCESSIBILITY_JOURNAL_MAX_BYTES, AccessibilityEpoch, AccessibilityJournal, ViewRevision,
        };
        use crate::terminal::{PrintedRun, UpdateSummary};

        let epoch = AccessibilityEpoch {
            generation: 1,
            start_revision: ViewRevision(0),
        };
        let update = |bytes| UpdateSummary {
            printed_runs: vec![PrintedRun {
                text: "x".repeat(bytes),
                ..PrintedRun::default()
            }],
            ..UpdateSummary::default()
        };
        let mut journal = AccessibilityJournal::default();
        for revision in 1..=2 {
            journal.insert(
                epoch,
                ViewRevision(revision),
                update(ACCESSIBILITY_JOURNAL_MAX_BYTES * 3 / 4),
                false,
            );
        }
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries.front().unwrap().revision, ViewRevision(2));
        assert!(journal.retained_bytes <= ACCESSIBILITY_JOURNAL_MAX_BYTES);
        assert_eq!(journal.gap_start, Some(ViewRevision(1)));

        // An oversized missing revision must not discard the older stored row.
        journal.insert(
            epoch,
            ViewRevision(3),
            update(ACCESSIBILITY_JOURNAL_MAX_BYTES),
            false,
        );
        journal.insert(epoch, ViewRevision(4), UpdateSummary::default(), false);
        assert_eq!(journal.entries.len(), 2);
        let last_bytes = journal.entries.back().unwrap().retained_bytes;
        assert_eq!(
            journal.retained_bytes,
            journal
                .entries
                .iter()
                .map(|entry| entry.retained_bytes)
                .sum::<usize>()
        );
        assert_eq!(journal.discarded_through, ViewRevision(3));
        journal.discard_through(ViewRevision(1));
        assert_eq!(journal.gap_start, Some(ViewRevision(2)));
        assert_eq!(
            journal
                .pop_matching_through(epoch, ViewRevision(1), ViewRevision(2))
                .unwrap()
                .revision,
            ViewRevision(2)
        );
        assert_eq!(journal.retained_bytes, last_bytes);
        assert!(journal.has_gap(ViewRevision(1), ViewRevision(3)));
        journal.discard_through(ViewRevision(2));
        assert_eq!(journal.gap_start, Some(ViewRevision(3)));
        journal.discard_through(ViewRevision(3));
        assert_eq!(journal.gap_start, None);
        assert!(!journal.has_gap(ViewRevision(0), ViewRevision(4)));
        assert_eq!(journal.entries.len(), 1);
        journal.discard_through(ViewRevision(4));
        assert_eq!(journal.retained_bytes, 0);
        assert_eq!(journal.discarded_through, ViewRevision(3));
    }

    #[test]
    fn journal_handoff_clears_storage_without_finalizing_missing_evidence() {
        use super::{AccessibilityEpoch, AccessibilityJournal, ViewRevision};
        use crate::terminal::UpdateSummary;

        let epoch = AccessibilityEpoch {
            generation: 1,
            start_revision: ViewRevision(0),
        };
        let mut journal = AccessibilityJournal::default();
        for revision in 1..=3 {
            journal.insert(
                epoch,
                ViewRevision(revision),
                UpdateSummary::default(),
                false,
            );
        }
        journal.reset_for_handoff(ViewRevision(3), ViewRevision(1));
        assert!(journal.entries.is_empty());
        assert_eq!(journal.retained_bytes, 0);
        assert_eq!(journal.gap_start, Some(ViewRevision(2)));
        assert_eq!(journal.discarded_through, ViewRevision(3));
        assert!(journal.has_gap(ViewRevision(1), ViewRevision(3)));
        assert!(!journal.has_gap(ViewRevision(3), ViewRevision(3)));
        journal.reset_for_handoff(ViewRevision(3), ViewRevision(3));
        assert_eq!(journal.gap_start, Some(ViewRevision(2)));
        journal.discard_through(ViewRevision(3));
        assert_eq!(journal.gap_start, None);
        assert_eq!(journal.discarded_through, ViewRevision(3));

        let next_epoch = AccessibilityEpoch {
            generation: 2,
            start_revision: ViewRevision(3),
        };
        journal.insert(next_epoch, ViewRevision(4), UpdateSummary::default(), false);
        journal.reset_for_handoff(ViewRevision(4), ViewRevision(3));
        assert!(journal.entries.is_empty());
        assert_eq!(journal.retained_bytes, 0);
        assert_eq!(journal.gap_start, Some(ViewRevision(4)));
        assert_eq!(journal.discarded_through, ViewRevision(4));
    }

    #[test]
    fn accessibility_journal_is_bounded_and_falls_back_after_eviction() {
        let mut view = View::new(2, 40);
        view.enable_presentation_tracking();

        for _ in 0..=super::ACCESSIBILITY_JOURNAL_MAX_ENTRIES {
            view.process_changes(b"x");
        }
        let newest = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(
            view.accessibility_journal.entries.len() <= super::ACCESSIBILITY_JOURNAL_MAX_ENTRIES
        );
        assert!(
            view.accessibility_journal.retained_bytes <= super::ACCESSIBILITY_JOURNAL_MAX_BYTES
        );
        assert!(view.apply_presented_frame(newest));
        assert!(view.accessibility_update_summary().batch_count > 0);
        assert!(view.accessibility_update_summary().printed_runs.is_empty());
        assert!(
            !view.accessibility_completes_linear_output_record(),
            "an evicted prefix must use the authoritative snapshot diff"
        );
    }

    #[test]
    fn tracked_output_under_sustained_backpressure_has_no_unbounded_legacy_summary() {
        let mut view = View::new(2, 40);
        view.enable_presentation_tracking();

        // No presentation frame is applied: this models a physical writer
        // which remains backpressured while the parser and replaceable render
        // continue advancing. Exercise both batch-producing call sites and the
        // summary-free model-only path.
        for index in 0..super::ACCESSIBILITY_JOURNAL_MAX_ENTRIES.saturating_mul(2) {
            if index % 2 == 0 {
                let batch = view.process_changes_with_batch(b"streaming output ", true);
                assert_eq!(batch.batch_count, 1);
                assert!(
                    batch.printed_runs.is_empty(),
                    "print provenance should move to the bounded receipt journal"
                );
            } else {
                view.process_changes(b"more output ");
            }
        }

        assert!(view.accessibility_awaiting_presentation());
        assert!(
            view.accessibility_journal.entries.len() <= super::ACCESSIBILITY_JOURNAL_MAX_ENTRIES
        );
        assert!(
            view.accessibility_journal.retained_bytes <= super::ACCESSIBILITY_JOURNAL_MAX_BYTES
        );
        assert!(view.accessibility_journal.gap_start.is_some());

        let legacy = view.update_summary();
        assert_eq!(legacy.batch_count, 0);
        assert!(legacy.printed_runs.is_empty());
        assert!(legacy.changed_rows.is_empty());
        assert!(legacy.operations.is_empty());
        assert!(legacy.effects.events.is_empty());
        assert!(legacy.pty_replies.is_empty());
        assert_eq!(view.accessibility_update_summary().batch_count, 0);
    }

    #[test]
    fn oversized_evidence_keeps_later_lf_ambiguous_until_a_diff_baseline() {
        let mut view = View::new(2, 80);
        view.enable_presentation_tracking();

        let oversized = vec![b'x'; super::ACCESSIBILITY_JOURNAL_MAX_BYTES + 1];
        view.process_changes(&oversized);
        view.process_changes(b"\r\nlater line\r\n");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(frame));
        assert!(view.accessibility_update_summary().batch_count > 0);
        assert!(view.accessibility_update_summary().printed_runs.is_empty());
        assert!(!view.accessibility_completes_linear_output_record());

        view.finalize_changes(1);
        view.process_changes(b"after baseline\r\n");
        let after_baseline = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(after_baseline));
        assert_eq!(
            view.accessibility_update_summary().printed_text(),
            "after baseline\n"
        );
        assert!(view.accessibility_completes_linear_output_record());
    }

    #[test]
    fn snapshot_diff_fallback_retains_fixed_size_output_provenance() {
        let mut view = View::new(4, 40);
        view.enable_presentation_tracking();
        view.process_changes(b"\x1b[?2026h\x1b[2J\x1b[Hfirst\r\nsecond\x1b[4;1Hstatus\x1b[?2026l");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(frame));
        let update = view.accessibility_update_summary();
        assert!(update.printed_runs.is_empty());
        assert!(update.output_report_structural);
        assert_eq!(update.line_feed_boundaries, 1);
        assert!(update.cursor_operations >= 2);
    }

    #[test]
    fn completed_record_validation_is_cached_for_one_presented_revision() {
        let mut view = View::new(3, 40);
        view.enable_presentation_tracking();
        view.process_changes(b"cached line\r\n");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));

        assert!(view.accessibility_completes_linear_output_record());
        view.completed_linear_record_report.clear();
        view.completed_linear_record_report
            .push_str("cache sentinel");
        assert!(view.accessibility_completes_linear_output_record());
        assert_eq!(view.completed_linear_record_report, "cache sentinel");

        view.finalize_changes(1);
        assert!(!view.accessibility_completes_linear_output_record());
    }

    #[test]
    fn presented_cursor_follow_compares_consecutive_physical_frames() {
        let mut view = View::new(3, 20);
        view.process_changes(b"old");
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?2026h\x1b[3;1Hpartial");
        let timed_out = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(timed_out));
        assert!(view.review_cursor_follow_pending());
        view.follow_application_cursor();
        assert_eq!(view.review_cursor_position().0, 2);

        view.process_changes(b"\x1b[1;1Hcommitted\x1b[?2026l");
        let closed = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(closed));
        assert!(view.review_cursor_follow_pending());
        view.follow_application_cursor();
        assert_eq!(view.review_cursor_position().0, 0);
    }

    #[test]
    fn presented_history_growth_keeps_an_unscrolled_review_viewport_live() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nthree");
        let three = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\nfour");
        let four = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(three));
        assert_eq!(view.scrollback(), 0);
        assert_eq!(view.line(0), "two");
        assert_eq!(view.line(1), "three");

        assert!(view.apply_presented_frame(four));
        assert_eq!(view.scrollback(), 0);
        assert_eq!(view.line(0), "three");
        assert_eq!(view.line(1), "four");
    }

    #[test]
    fn dropped_history_receipts_replay_the_complete_delta_chain() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nthree");
        let _dropped_one = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\nfour");
        let _dropped_two = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\nfive");
        let newest = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(newest));
        assert_eq!(view.committed_snapshot.history_origin, 0);
        assert_eq!(
            view.committed_snapshot
                .scrollback
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
    }

    #[test]
    fn malformed_history_metadata_rejects_without_moving_committed_rows() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.enable_presentation_tracking();
        view.process_changes(b"\r\nthree");
        let valid = view.capture_live_presentation_frame(SurfaceId(1));
        let mut malformed = valid.clone();
        malformed.snapshot.history_origin = malformed.snapshot.history_origin.saturating_add(1);

        assert!(!view.apply_presented_frame(malformed));
        assert_eq!(view.presented_history_revision, 0);
        assert!(view.committed_snapshot.scrollback.is_empty());
        assert!(view.apply_presented_frame(valid));
        assert_eq!(view.committed_snapshot.scrollback[0].contents(), "one");
    }

    #[test]
    fn resurfacing_after_a_disjoint_hidden_history_gap_uses_a_full_root() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.enable_presentation_tracking();

        // Model a view which keeps parsing while no scene includes it. The
        // new logical window no longer overlaps the last presented interval.
        view.process_changes(b"\r\nfive\r\nsix\r\nseven\r\neight");
        let resurfaced = view.capture_live_presentation_frame(SurfaceId(1));
        let history = resurfaced.history.as_deref().expect("resurface root");
        assert!(history.full_replacement);
        assert!(history.previous.is_none());
        assert!(view.apply_presented_frame(resurfaced));
        assert_eq!(
            view.committed_snapshot
                .scrollback
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["five", "six"]
        );
    }

    #[test]
    fn a_flushed_intermediate_history_receipt_is_skipped_by_the_newer_chain() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nthree");
        let dropped = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\nfour");
        let intermediate = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\nfive");
        let newest = view.capture_live_presentation_frame(SurfaceId(1));

        drop(dropped);
        assert!(view.apply_presented_frame(intermediate));
        assert_eq!(view.presented_history_revision, 2);
        assert!(view.apply_presented_frame(newest));
        assert_eq!(view.presented_history_revision, 3);
        assert_eq!(
            view.committed_snapshot
                .scrollback
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
    }

    #[test]
    fn capped_history_chain_evicts_exact_prefix_when_intermediate_is_dropped() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nfive");
        let _dropped = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\r\nsix");
        let newest = view.capture_live_presentation_frame(SurfaceId(1));

        assert!(view.apply_presented_frame(newest));
        assert_eq!(view.committed_snapshot.history_origin, 2);
        assert_eq!(view.committed_snapshot.scrollback_extent, 2);
        assert_eq!(
            view.committed_snapshot
                .scrollback
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["three", "four"]
        );
    }

    #[test]
    fn parser_ahead_alternate_handoff_uses_independent_full_roots() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?1049h");
        let alternate = view.capture_live_presentation_frame(SurfaceId(1));
        let alternate_history = alternate.history.as_deref().expect("alternate root");
        assert!(alternate_history.full_replacement);
        assert!(alternate_history.rows.is_empty());

        view.process_changes(b"\x1b[?1049l");
        let primary = view.capture_live_presentation_frame(SurfaceId(1));
        let primary_history = primary.history.as_deref().expect("primary root");
        assert!(primary_history.full_replacement);
        assert!(primary_history.previous.is_none());
        assert_eq!(
            primary_history
                .rows
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );

        assert!(view.apply_presented_frame(alternate));
        assert!(view.screen().alternate_screen());
        assert!(view.apply_presented_frame(primary));
        assert!(!view.screen().alternate_screen());
        assert_eq!(
            view.committed_snapshot
                .scrollback
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
    }

    #[test]
    fn false_positive_history_change_still_carries_a_zero_row_generation() {
        let mut view = View::new(2, 4);
        view.enable_presentation_tracking();

        // The observer conservatively treats a right-margin write on the
        // bottom row as possible wrap/scroll. Ghostty remains wrap-pending, so
        // the absolute history interval itself is unchanged.
        view.process_changes(b"\x1b[2;4Hx");
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        let history = frame.history.as_deref().expect("history generation");
        assert!(history.rows.is_empty());
        assert_eq!(history.revision, frame.history_revision);
        assert!(view.apply_presented_frame(frame));
    }

    #[test]
    fn clear_reset_and_reflow_history_generations_start_full_roots() {
        for structural_update in [b"\x1b[3J".as_slice(), b"\x1bc".as_slice()] {
            let mut view = View::new_with_scrollback(2, 12, 2);
            view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
            view.enable_presentation_tracking();
            view.process_changes(structural_update);
            let frame = view.capture_live_presentation_frame(SurfaceId(1));
            let history = frame.history.as_deref().expect("structural root");
            assert!(history.full_replacement);
            assert!(history.previous.is_none());
            assert!(view.apply_presented_frame(frame));
        }

        let mut resized = View::new_with_scrollback(2, 12, 2);
        resized.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        resized.enable_presentation_tracking();
        resized.process_changes(b"\r\nfive");
        let _pending = resized.capture_live_presentation_frame(SurfaceId(1));
        resized.set_size(3, 12);
        let frame = resized.capture_live_presentation_frame(SurfaceId(1));
        let history = frame.history.as_deref().expect("reflow root");
        assert!(history.full_replacement);
        assert!(history.previous.is_none());
        assert!(resized.apply_presented_frame(frame));
    }

    #[test]
    fn history_delta_chain_compacts_without_invalidating_started_receipts() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.enable_presentation_tracking();
        let mut oldest = None;
        let mut newest = None;
        let mut saw_compacted_root = false;

        for index in 0..(PRESENTED_HISTORY_MAX_DELTA_DEPTH + 32) {
            view.process_changes(format!("\r\nline-{index}").as_bytes());
            let frame = view.capture_live_presentation_frame(SurfaceId(1));
            let history = frame.history.as_ref().expect("history delta");
            if oldest.is_none() {
                oldest = Some(Arc::clone(history));
            } else if history.full_replacement {
                saw_compacted_root = true;
            }
            assert!(history.depth <= PRESENTED_HISTORY_MAX_DELTA_DEPTH);
            assert!(history.retained_rows <= PRESENTED_HISTORY_MAX_RETAINED_ROWS);
            newest = Some(frame);
        }

        let oldest = oldest.expect("first started receipt");
        assert!(!oldest.rows.is_empty());
        assert!(saw_compacted_root);
        assert!(view.apply_presented_frame(newest.expect("newest receipt")));
        assert_eq!(view.committed_snapshot.scrollback.len(), 2);
        assert!(!oldest.rows[0].contents().is_empty());
    }

    #[test]
    fn capped_history_receipts_keep_the_selected_cell_and_mark_anchored() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.set_accessible_scrollback(2);
        view.set_review_cursor_position((1, 0));
        view.set_review_mark();
        assert_eq!(view.line(1), "two");
        assert_eq!(
            view.review_mark_position(),
            Some(HistoryPosition { row: 1, col: 0 })
        );
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nfive");
        let five = view.capture_live_presentation_frame(SurfaceId(1));
        assert_eq!(five.snapshot.history_origin, 1);
        view.process_changes(b"\r\nsix");
        let six = view.capture_live_presentation_frame(SurfaceId(1));
        assert_eq!(view.line(1), "two", "unflushed output stays private");
        assert!(view.apply_presented_frame(five));
        assert_eq!(view.scrollback(), 2);
        assert_eq!(view.review_cursor_position(), (0, 0));
        assert_eq!(view.line(0), "two");
        assert_eq!(
            view.review_mark_position(),
            Some(HistoryPosition { row: 0, col: 0 })
        );

        assert!(view.apply_presented_frame(six));
        assert_eq!(view.line(0), "three", "an evicted selection clamps oldest");
        assert_eq!(view.review_mark_position(), None);
    }

    #[test]
    fn capped_history_translates_review_state_across_close_and_reopen() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.set_accessible_scrollback(2);
        view.set_review_cursor_position((1, 0));
        view.set_review_mark();

        view.process_changes(b"\x1b[?2026h\r\nfive");
        assert_eq!(view.line(1), "two");
        view.process_changes(b"\x1b[?2026l\x1b[?2026hpartial");

        assert!(view.holds_synchronized_output());
        assert_eq!(view.scrollback(), 2);
        assert_eq!(view.review_cursor_position(), (0, 0));
        assert_eq!(view.line(0), "two");
        assert_eq!(
            view.review_mark_position(),
            Some(HistoryPosition { row: 0, col: 0 })
        );
        let snapshot = view.snapshot_with_history();
        assert_eq!(snapshot.history_origin, 1);
        assert_eq!(snapshot.scrollback[0].contents(), "two");
    }

    #[test]
    fn primary_history_dirty_before_alternate_screen_gets_its_own_receipt() {
        let mut view = View::new_with_scrollback(2, 12, 2);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nfive\x1b[?1049h");
        let alternate = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(alternate.snapshot.alternate_screen());
        assert_eq!(
            alternate
                .history
                .as_deref()
                .map(|history| history.rows.len()),
            Some(0),
            "the active history basis changed even though the final screen is alternate"
        );
        assert!(view.apply_presented_frame(alternate));

        view.process_changes(b"\x1b[?1049l");
        let primary = view.capture_live_presentation_frame(SurfaceId(1));
        assert_eq!(primary.snapshot.history_origin, 1);
        let history = primary
            .history
            .as_deref()
            .expect("refreshed primary history");
        assert_eq!(
            history
                .rows
                .iter()
                .map(|row| row.contents())
                .collect::<Vec<_>>(),
            ["two", "three"]
        );
        assert!(view.apply_presented_frame(primary));
    }

    #[test]
    fn pending_frames_share_the_same_changed_history_generation() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.enable_presentation_tracking();

        view.process_changes(b"\r\nthree");
        let first = view.capture_live_presentation_frame(SurfaceId(1));
        view.process_changes(b"\x1b[H");
        let second = view.capture_live_presentation_frame(SurfaceId(1));

        let first_history = first.history.as_ref().expect("changed history payload");
        let second_history = second.history.as_ref().expect("shared history payload");
        assert!(std::sync::Arc::ptr_eq(first_history, second_history));
    }

    #[test]
    fn tracking_keeps_old_geometry_until_the_resize_frame_flushes() {
        let mut view = View::new(2, 8);
        view.enable_presentation_tracking();

        view.set_size(3, 20);
        let resized = view.capture_live_presentation_frame(SurfaceId(1));

        assert_eq!(view.size(), (2, 8));
        assert_eq!(view.live_size(), (3, 20));
        assert!(view.apply_presented_frame(resized));
        assert_eq!(view.size(), (3, 20));
    }

    #[test]
    fn committed_transition_receipt_updates_geometry_without_exposing_working_text() {
        let mut view = View::new(2, 8);
        view.process_changes(b"old");
        view.enable_presentation_tracking();

        view.process_changes(b"\x1b[?2026h\r\x1b[2Kpartial");
        view.set_size(3, 20);
        let transition = view.capture_committed_presentation_frame(SurfaceId(1));

        assert_eq!(view.size(), (2, 8));
        assert!(view.apply_presented_frame(transition));
        assert_eq!(view.size(), (3, 20));
        assert_eq!(view.line(0), "old");
        assert!(view.accessibility_awaiting_presentation());
    }

    #[test]
    fn synchronized_output_reads_the_exact_pre_frame_snapshot_until_close() {
        let mut view = View::new(2, 20);
        view.process_changes(b"old");
        // This ordinary update deliberately has not crossed the speech-diff
        // finalization boundary. The transaction checkpoint must still see it.
        view.process_changes(b"\r\x1b[2Kpre-frame\x1b[?2026h\r\x1b[2Kpartial");

        assert!(view.holds_synchronized_output());
        assert_eq!(view.line(0), "pre-frame");
        assert_eq!(view.live_screen().contents_between(0, 0, 0, 20), "partial");

        view.process_changes(b"\r\x1b[2Kcommitted\x1b[?2026l");

        assert!(!view.holds_synchronized_output());
        assert_eq!(view.line(0), "committed");
    }

    #[test]
    fn fragmented_synchronization_marker_keeps_frozen_history_addressable() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo\r\nthree");
        assert_eq!(view.scrollback_len(), 1);

        view.process_changes(b"\x1b[?20");
        view.process_changes(b"26h\x1b[2J\x1b[Hnew");

        assert!(view.holds_synchronized_output());
        assert_eq!(view.line(0), "two");
        view.set_accessible_scrollback(1);
        assert_eq!(view.line(0), "one");
        let snapshot = view.snapshot_with_history();
        assert_eq!(snapshot.scrollback[0].contents(), "one");

        view.process_changes(b"\x1b[?2026l");
        assert!(!view.holds_synchronized_output());
        assert_eq!(view.line(0), "one");
        let live = view.with_live_screen(|view| view.live_screen().contents_between(0, 0, 0, 12));
        assert_eq!(live, "new");
    }

    #[test]
    fn selecting_frozen_scrollback_invalidates_the_visible_content_cache() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo\r\nthree");
        view.process_changes(b"\x1b[?2026h\x1b[2J\x1b[Hpartial");

        assert_eq!(view.contents_full(), "two\nthree\n");
        view.set_accessible_scrollback(1);
        assert_eq!(view.contents_full(), "one\ntwo\n");
    }

    #[test]
    fn committed_cursor_movement_before_a_fragmented_opener_still_follows() {
        let mut view = View::new(3, 16);
        view.process_changes(b"old");
        view.finalize_changes(0);

        view.process_changes(b"\x1b[2;1Hcommitted\x1b[?20");
        view.process_changes(b"26h\x1b[3;1Hpartial");

        assert!(view.holds_synchronized_output());
        assert!(view.review_cursor_follow_pending());
        view.follow_application_cursor();
        assert_eq!(view.review_cursor_position(), (1, 9));
        assert_eq!(view.line(1), "committed");
        assert_eq!(view.live_screen().cursor_position(), (2, 7));
        assert!(!view.review_cursor_follow_pending());
    }

    #[test]
    fn synchronized_output_stays_frozen_until_a_real_close() {
        let mut view = View::new(1, 16);
        view.process_changes(b"old");
        view.process_changes(b"\x1b[?2026h\r\x1b[2Kpartial");
        assert_eq!(view.line(0), "old");

        view.process_changes(b"\r\x1b[2Knewer");
        assert!(view.holds_synchronized_output());
        assert_eq!(view.line(0), "old");

        view.process_changes(b"\x1b[?2026l\x1b[?2026h\r\x1b[2Knext");
        assert!(view.holds_synchronized_output());
        assert_eq!(view.line(0), "newer");
        view.process_changes(b"\x1b[?2026l");
        assert_eq!(view.line(0), "next");
    }

    #[test]
    fn synchronized_reopen_commits_history_changed_in_an_earlier_chunk() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.process_changes(b"\x1b[?2026h\r\nthree");

        view.process_changes(b"\x1b[?2026l\x1b[?2026hpartial");

        assert!(view.holds_synchronized_output());
        // An unscrolled review viewport follows the newly committed live
        // frame; retained history remains available without replacing row 0.
        assert_eq!(view.line(0), "two");
        let snapshot = view.snapshot_with_history();
        assert_eq!(snapshot.scrollback[0].contents(), "one");
        view.follow_application_cursor();
        assert_eq!(view.line(0), "two");
    }

    #[test]
    fn synchronized_close_keeps_an_unscrolled_review_viewport_live() {
        let mut view = View::new(2, 12);
        view.process_changes(b"one\r\ntwo");
        view.process_changes(b"\x1b[?2026h\r\nthree");
        assert_eq!(view.line(0), "one");

        view.process_changes(b"\x1b[?2026l");

        assert_eq!(view.scrollback(), 0);
        assert_eq!(view.line(0), "two");
        assert_eq!(view.line(1), "three");
    }

    #[test]
    fn resize_does_not_commit_an_open_synchronized_frame() {
        let mut view = View::new(2, 16);
        view.process_changes(b"old");
        view.process_changes(b"\x1b[?2026h\r\x1b[2Kpartial");

        view.set_size(3, 20);
        assert!(view.holds_synchronized_output());
        assert_eq!(view.size(), (2, 16));
        assert_eq!(view.line(0), "old");
        assert_eq!(view.live_screen().size(), (3, 20));

        view.process_changes(b"\x1b[?2026l");
        assert!(!view.holds_synchronized_output());
        assert_eq!(view.size(), (3, 20));
        assert_eq!(view.line(0), "partial");
    }

    #[test]
    fn vertical_navigation_skips_blank_lines_and_stops_at_content_boundaries() {
        let mut view = View::new(5, 10);
        view.process_changes(b"top\r\n\r\nmiddle\r\n\r\nbottom");

        assert!(!view.review_cursor_up(true));
        assert!(view.review_cursor_down(true));
        assert_eq!(view.review_cursor_position(), (2, 0));
        assert!(view.review_cursor_down(true));
        assert_eq!(view.review_cursor_position(), (4, 0));
        assert!(!view.review_cursor_down(true));
        assert!(view.review_cursor_up(true));
        assert_eq!(view.review_cursor_position(), (2, 0));
        assert!(view.review_cursor_up(false));
        assert_eq!(view.review_cursor_position(), (1, 0));
        assert!(view.review_cursor_down(false));
        assert_eq!(view.review_cursor_position(), (2, 0));
    }

    #[test]
    fn word_navigation_handles_first_last_and_inter_word_whitespace() {
        let mut view = View::new(1, 10);
        view.process_changes(b"one  two");

        assert!(!view.review_cursor_prev_word());
        assert!(view.review_cursor_next_word());
        assert_eq!(view.review_cursor_position(), (0, 5));
        assert_eq!(view.word(0, 5), "two");
        assert!(!view.review_cursor_next_word());
        view.set_review_cursor_col(7);
        assert!(view.review_cursor_prev_word());
        assert_eq!(view.review_cursor_position(), (0, 0));
        assert_eq!(view.word(0, 4), "one  ");
    }

    #[test]
    fn horizontal_navigation_skips_wide_continuations_and_obeys_edges() {
        let mut view = View::new(1, 6);
        view.process_changes("a界b".as_bytes());

        assert!(!view.review_cursor_left());
        assert!(view.review_cursor_right());
        assert_eq!(view.review_cursor_position(), (0, 1));
        assert_eq!(view.character(0, 1), "界");
        assert!(view.review_cursor_right());
        assert_eq!(view.review_cursor_position(), (0, 3));
        assert!(view.review_cursor_left());
        assert_eq!(view.review_cursor_position(), (0, 1));
        assert!(view.review_cursor_left());
        assert_eq!(view.review_cursor_position(), (0, 0));

        view.set_review_cursor_col(5);
        assert!(!view.review_cursor_right());
    }

    #[test]
    fn indentation_and_full_content_accessors_report_changes_without_blank_resets() {
        let mut view = View::new(3, 12);
        view.process_changes(b"  alpha\r\n    beta\x1B[1;1H");

        assert_eq!(view.review_cursor_indentation_level(), (2, true));
        assert_eq!(view.review_cursor_indentation_level(), (2, false));
        assert_eq!(view.application_cursor_indentation_level(), (2, true));
        assert_eq!(view.application_cursor_indentation_level(), (2, false));

        view.set_review_cursor_row(1);
        assert_eq!(view.review_cursor_indentation_level(), (4, true));
        view.set_review_cursor_row(2);
        assert_eq!(view.review_cursor_indentation_level(), (4, false));

        let mut contents = String::from("stale");
        view.contents_full_into(&mut contents);
        assert_eq!(contents, "  alpha\n    beta\n\n");
        assert_eq!(view.line(1), "    beta");
    }

    #[test]
    fn row_hashes_are_stable_and_reuse_the_destination() {
        assert_eq!(fnv1a_64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63dc4c8601ec8c);

        let mut hashes = vec![0, 1, 2];
        compute_row_hashes("a\n\n", &mut hashes);
        assert_eq!(hashes, [fnv1a_64(b"a"), fnv1a_64(b"")]);
        compute_row_hashes("", &mut hashes);
        assert!(hashes.is_empty());
    }

    #[test]
    fn line_navigation_stops_at_visible_viewport_boundaries() {
        let mut view = View::new(3, 12);
        view.process_changes(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(view.scrollback_len(), 2);
        assert_eq!(view.line(0), "three");

        assert!(!view.review_cursor_up(false));
        assert_eq!(view.review_cursor_position(), (0, 0));
        assert_eq!(view.scrollback(), 0);
        assert_eq!(view.line(0), "three");

        assert!(!view.review_cursor_up(true));
        assert_eq!(view.review_cursor_position(), (0, 0));
        assert_eq!(view.scrollback(), 0);
        assert_eq!(view.line(0), "three");
    }

    #[test]
    fn osc133_marks_and_submitted_input_survive_scrolling() {
        let mut view = View::new(3, 20);
        view.process_changes(
            b"\x1B]133;A\x07$ \x1B]133;B\x07echo one\r\n\x1B]133;C\x07out\r\n\x1B]133;D;0\x07\r\n\x1B]133;A\x07$ \x1B]133;B\x07echo two\r\n\x1B]133;C\x07done\r\n\x1B]133;D;1\x07",
        );
        assert!(view.scrollback_len() >= 3);
        assert_eq!(
            view.osc133_marks()
                .iter()
                .filter(|mark| matches!(mark.kind, Osc133Kind::PromptStart))
                .count(),
            2
        );
        assert_eq!(view.last_submitted_input().as_deref(), Some("echo two"));
    }

    #[test]
    fn review_copy_can_span_retained_history_and_the_live_screen() {
        let mut view = View::new(2, 8);
        view.process_changes(b"one\r\ntwo\r\nthree");
        view.set_review_history_position(HistoryPosition { row: 0, col: 0 });
        view.set_review_mark();
        view.follow_application_cursor();
        view.set_review_cursor_col(4);

        assert_eq!(
            view.copy_review_selection(view.review_mark_position().unwrap()),
            Some("one\ntwo\nthree".into())
        );
    }

    #[test]
    fn active_semantic_input_uses_the_existing_b_marker_after_readline_redraws() {
        let mut view = View::new(3, 20);
        view.process_changes(b"\x1B]133;A\x07$ \x1B]133;B\x07old");
        assert_eq!(view.active_semantic_input().as_deref(), Some("old"));

        // Readline redraws prompt + recalled text, but emits no new OSC 133 B.
        view.process_changes(b"\r\x1B[K$ recalled");
        assert_eq!(view.active_semantic_input().as_deref(), Some("recalled"));
        view.process_changes(b"\x1B[4D");
        assert_eq!(view.active_semantic_input().as_deref(), Some("recalled"));

        view.process_changes(b"\r\n\x1B]133;C\x07");
        assert_eq!(view.active_semantic_input(), None);
    }

    #[test]
    fn active_semantic_input_rejects_a_boundary_after_the_application_cursor() {
        let mut view = View::new(3, 20);
        view.process_changes(b"\x1B]133;A\x07> \x1B]133;B\x07\r\n\x1B]133;A\x07> \x1B]133;B\x07");
        assert_eq!(view.screen().cursor_position(), (1, 2));

        // A cursor-addressed redraw can relocate an active input line without
        // publishing another semantic marker. The old boundary is historical,
        // not an active guard for positions on the newly drawn line.
        // Erase below the home position. ED2 now deliberately moves a
        // semantic prompt into scrollback in libghostty 1.x, which would
        // no longer put the old boundary after the application cursor.
        view.process_changes(b"\x1B[H\x1B[J> ");
        assert_eq!(view.screen().cursor_position(), (0, 2));
        assert_eq!(view.active_semantic_input(), None);
        assert!(!view.position_at_or_before_active_semantic_input((0, 3)));
    }

    #[test]
    fn inferred_semantic_input_rejects_a_boundary_after_the_application_cursor() {
        let mut view = View::new(3, 20);
        view.process_changes(b"\x1B]133;A\x07> \r\n\x1B]133;A\x07> ");
        assert_eq!(view.screen().cursor_position(), (1, 2));
        view.note_forwarded_application_input();

        view.process_changes(b"\x1B[H\x1B[2J> ");
        assert_eq!(view.screen().cursor_position(), (0, 2));
        assert!(!view.position_at_or_before_active_semantic_input((0, 3)));
    }

    #[test]
    fn presentation_tracked_finalize_and_document_cache_avoid_full_history_ffi_and_preserve_diffs()
    {
        let mut tracked = View::new_with_scrollback(2, 12, 4);
        let mut standalone = View::new_with_scrollback(2, 12, 4);
        let seed = b"r0\r\nr1\r\nr2\r\nr3\r\nr4";
        tracked.process_changes(seed);
        standalone.process_changes(seed);
        tracked.finalize_changes(1);
        tracked.enable_presentation_tracking();
        standalone.finalize_changes(1);

        // Steady-state caught-up Live path (with scrolled-back review viewport).
        tracked.set_accessible_scrollback(2);
        standalone.set_accessible_scrollback(2);
        let chunk_one = b"\r\nr5\r\nr6";
        tracked.process_changes(chunk_one);
        standalone.process_changes(chunk_one);
        let frame_one = tracked.capture_live_presentation_frame(SurfaceId(1));
        assert!(tracked.apply_presented_frame(frame_one));

        tracked.engine.reset_snapshot_refresh_counts();
        tracked.prepare_document_contents_cache();
        standalone.prepare_document_contents_cache();
        assert_eq!(
            tracked.document_contents_cached(),
            standalone.document_contents_cached()
        );
        tracked.finalize_changes(2);
        standalone.finalize_changes(2);
        assert_eq!(
            tracked.engine.history_snapshot_extract_count(),
            0,
            "caught-up presentation-tracked finalize/cache must not extract history via FFI"
        );
        assert_eq!(tracked.prev_screen(), standalone.prev_screen());
        assert_eq!(tracked.scrollback(), standalone.scrollback());
        assert_eq!(tracked.scrollback(), 4);
        assert_eq!(
            tracked.snapshot_with_history(),
            standalone.snapshot_with_history()
        );
        assert_eq!(tracked.engine.history_snapshot_extract_count(), 0);

        // Frozen parser-ahead path (partial receipt behind live revision).
        tracked.process_changes(b"\r\nr7");
        standalone.process_changes(b"\r\nr7");
        let frame_two = tracked.capture_live_presentation_frame(SurfaceId(1));
        tracked.process_changes(b"\r\nr8");
        assert!(tracked.apply_presented_frame(frame_two));

        tracked.engine.reset_snapshot_refresh_counts();
        tracked.prepare_document_contents_cache();
        standalone.prepare_document_contents_cache();
        assert_eq!(
            tracked.document_contents_cached(),
            standalone.document_contents_cached()
        );
        tracked.finalize_changes(3);
        standalone.finalize_changes(3);
        assert_eq!(
            tracked.engine.history_snapshot_extract_count(),
            0,
            "frozen presentation-tracked finalize/cache must not extract history via FFI"
        );
        assert_eq!(tracked.prev_screen(), standalone.prev_screen());
        assert_eq!(
            tracked.prev_screen().history_origin,
            standalone.prev_screen().history_origin
        );
        assert_eq!(
            tracked.prev_screen().scrollback_extent,
            standalone.prev_screen().scrollback_extent
        );
    }

    #[test]
    fn fit_snapshot_to_geometry_preserves_arc_identity_when_geometry_matches() {
        let mut view = View::new(3, 6);
        view.process_changes("a界b\r\nsecond".as_bytes());
        let mut snapshot = view.snapshot_with_history();
        let original_rows = Arc::clone(&snapshot.rows);
        let original_cells: Vec<_> = snapshot
            .rows
            .iter()
            .map(|row| Arc::clone(&row.cells))
            .collect();

        let geometry = snapshot.geometry;
        fit_snapshot_to_geometry(&mut snapshot, geometry);

        assert!(Arc::ptr_eq(&snapshot.rows, &original_rows));
        for (row, original) in snapshot.rows.iter().zip(&original_cells) {
            assert!(Arc::ptr_eq(&row.cells, original));
        }

        // Non-matching geometry still resizes and clears a split wide lead cell.
        let mut shrunk = snapshot.clone();
        shrunk.cursor.row = 2;
        shrunk.cursor.col = 5;
        fit_snapshot_to_geometry(&mut shrunk, TerminalGeometry::from_cells(2, 2));
        assert_eq!(shrunk.rows.len(), 2);
        assert_eq!(shrunk.rows[0].cells.len(), 2);
        assert!(!shrunk.rows[0].cells[1].is_wide());
        assert_eq!(shrunk.cursor_position(), (1, 1));
    }
}
