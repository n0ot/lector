use super::SCROLLBACK_LINES;
use crate::{
    presentation::{PresentedHistoryBasis, PresentedHistoryDelta},
    terminal::{
        Cell, GhosttyEngine, HistoryPosition, Row, TerminalGeometry, TerminalSnapshot, Viewport,
    },
};
use std::{collections::VecDeque, sync::Arc};

pub(super) const PRESENTED_HISTORY_MAX_DELTA_DEPTH: usize = 256;
pub(super) const PRESENTED_HISTORY_MAX_RETAINED_ROWS: usize = SCROLLBACK_LINES * 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HistoryState {
    pub(super) revision: u64,
    pub(super) basis: PresentedHistoryBasis,
}

impl HistoryState {
    pub(super) fn from_snapshot_with_revision(snapshot: &TerminalSnapshot, revision: u64) -> Self {
        Self {
            revision,
            basis: PresentedHistoryBasis::from_snapshot(snapshot),
        }
    }

    pub(super) fn from_delta(delta: &PresentedHistoryDelta) -> Self {
        Self {
            revision: delta.revision,
            basis: delta.basis,
        }
    }
}

/// Validates a receipt chain using only compact interval metadata. Doing this
/// before taking the committed deque makes malformed or obsolete receipts a
/// cheap, transactional rejection instead of requiring an O(history) backup.
pub(super) fn validate_history_delta_chain(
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
pub(super) fn apply_history_delta_chain(
    scrollback: &mut VecDeque<Row>,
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
    scrollback: &mut VecDeque<Row>,
    base: HistoryState,
    target: HistoryState,
    replace_from: usize,
    full_replacement: bool,
    rows: impl IntoIterator<Item = Row>,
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
    committed: &VecDeque<Row>,
    presented: HistoryState,
    previous: &PresentedHistoryDelta,
    base: HistoryState,
    target: HistoryState,
    replace_from: usize,
    rows: Vec<Row>,
) -> Option<Arc<[Row]>> {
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

pub(super) fn build_presented_history_delta(
    engine: &GhosttyEngine,
    committed_scrollback: &VecDeque<Row>,
    live_history_revision: u64,
    presented_history_revision: u64,
    presented_history_basis: PresentedHistoryBasis,
    shared_live_history: &mut Option<Arc<PresentedHistoryDelta>>,
) -> Option<Arc<PresentedHistoryDelta>> {
    if live_history_revision == presented_history_revision {
        return None;
    }
    if let Some(history) = shared_live_history.as_ref()
        && history.revision == live_history_revision
    {
        return Some(Arc::clone(history));
    }

    let live = engine.snapshot();
    let target = HistoryState {
        revision: live_history_revision,
        basis: PresentedHistoryBasis::from_snapshot(live),
    };
    let base = shared_live_history
        .as_deref()
        .map(HistoryState::from_delta)
        .unwrap_or(HistoryState {
            revision: presented_history_revision,
            basis: presented_history_basis,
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
        && shared_live_history.as_ref().is_some_and(|history| {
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
    let row_suffix = engine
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
    let (full_replacement, replace_from, rows) = if compact {
        let presented = HistoryState {
            revision: presented_history_revision,
            basis: presented_history_basis,
        };
        let compacted = compact_history_delta_root(
            committed_scrollback,
            presented,
            shared_live_history
                .as_deref()
                .expect("compaction requires an existing history chain"),
            base,
            target,
            incremental_replace_from,
            row_suffix,
        )
        .unwrap_or_else(|| {
            Arc::from(
                engine
                    .normalized_history_rows_from(0)
                    .unwrap_or_else(|error| {
                        panic!("Ghostty history compaction fallback failed: {error}")
                    }),
            )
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
        .then(|| shared_live_history.as_ref().map(Arc::clone))
        .flatten();
    let depth = previous.as_ref().map_or(1, |history| history.depth + 1);
    let retained_rows = previous
        .as_ref()
        .map_or(rows.len(), |history| history.retained_rows + rows.len());
    let history = Arc::new(PresentedHistoryDelta {
        revision: target.revision,
        base_revision: if full_replacement {
            presented_history_revision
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
    *shared_live_history = Some(Arc::clone(&history));
    Some(history)
}

pub(super) fn snapshot_at_scrollback(
    snapshot: &TerminalSnapshot,
    scrollback: usize,
) -> TerminalSnapshot {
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
pub(super) fn fit_snapshot_to_geometry(
    snapshot: &mut TerminalSnapshot,
    geometry: TerminalGeometry,
) {
    let cols = usize::from(geometry.cols);
    if snapshot.geometry == geometry
        && snapshot.rows.len() == usize::from(geometry.rows)
        && snapshot
            .rows
            .iter()
            .all(|row| row.cells.len() == cols && !row.cells.last().is_some_and(Cell::is_wide))
    {
        snapshot.cursor.row = snapshot.cursor.row.min(geometry.rows.saturating_sub(1));
        snapshot.cursor.col = snapshot.cursor.col.min(geometry.cols.saturating_sub(1));
        return;
    }
    let rows = Arc::make_mut(&mut snapshot.rows);
    for row in rows.iter_mut() {
        let cells = Arc::make_mut(&mut row.cells);
        cells.resize(cols, Cell::default());
        if cells.last().is_some_and(Cell::is_wide) {
            *cells.last_mut().expect("row has a final cell") = Cell::default();
        }
    }
    rows.resize_with(usize::from(geometry.rows), || Row {
        cells: Arc::new(vec![Cell::default(); cols]),
        wrapped: false,
    });
    snapshot.geometry = geometry;
    snapshot.cursor.row = snapshot.cursor.row.min(geometry.rows.saturating_sub(1));
    snapshot.cursor.col = snapshot.cursor.col.min(geometry.cols.saturating_sub(1));
}

pub(super) fn contents_between_snapshot_history(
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
            contents.push_str(row.cells.get(usize::from(col)).map_or("", Cell::contents));
        }
        if absolute_row != end.row && !row.wrapped {
            contents.push('\n');
        }
    }
    Some(contents)
}
