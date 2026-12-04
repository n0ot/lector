#[test]
fn cell_write_retained_bytes_count_inline_storage_once_and_spilled_capacity() {
    use super::journal::AccessibilityJournalEntry;
    use crate::terminal::{TerminalCellWrite, UpdateSummary};
    let mut update = UpdateSummary::default();
    let fixed = AccessibilityJournalEntry::retained_bytes(&update);
    let write = |col| TerminalCellWrite {
        row: 0,
        col,
        columns: 1,
        revision: 1,
    };
    update.cell_writes.push(write(0));
    assert_eq!(AccessibilityJournalEntry::retained_bytes(&update), fixed);
    update.cell_writes.push(write(2));
    update.cell_writes.reserve(8);
    assert_eq!(
        AccessibilityJournalEntry::retained_bytes(&update),
        fixed + update.cell_writes.capacity() * std::mem::size_of::<TerminalCellWrite>(),
    );
    // Clearing logical evidence must not hide a retained heap allocation.
    update.cell_writes.clear();
    assert!(AccessibilityJournalEntry::retained_bytes(&update) > fixed);
}

use super::{
    View,
    history::{
        PRESENTED_HISTORY_MAX_DELTA_DEPTH, PRESENTED_HISTORY_MAX_RETAINED_ROWS,
        fit_snapshot_to_geometry,
    },
    journal::{ACCESSIBILITY_JOURNAL_MAX_BYTES, ACCESSIBILITY_JOURNAL_MAX_ENTRIES},
    text_cache::{compute_row_hashes, fnv1a_64},
};
use crate::{
    application_accessibility::{ApplicationAccessibilityPolicy, SessionStatus},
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
    use super::accessibility::{
        APPLICATION_SPEECH_MAX_BYTES, APPLICATION_SPEECH_MAX_ENTRIES, ApplicationAccessibilityState,
    };
    use crate::{
        application_accessibility::ApplicationAccessibilitySpeech, presentation::ViewRevision,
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
    use super::accessibility::ApplicationAccessibilityState;
    use crate::{
        application_accessibility::ApplicationAccessibilityPolicy, presentation::ViewRevision,
    };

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
    use super::{presentation::AccessibilityReadState, review_cursor::ReviewCursorState};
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
    use super::review_cursor::ReviewCursorState;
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
    use super::review_cursor::{ReviewActivationTransition, ReviewCursorState};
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
            let document_hash_capacity = view.text_caches.document.current.row_hashes.capacity();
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
    assert!(view.presentation.presented_revision_cursor_restored);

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
    let handoff_epoch = view.presentation.live_accessibility_epoch;
    view.process_changes(b"fresh record\r\n");
    let fresh = view.capture_live_presentation_frame(SurfaceId(1));

    assert!(view.apply_presented_frame(stale));
    assert_eq!(
        view.presentation.presented_accessibility_epoch,
        handoff_epoch
    );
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
    use super::journal::AccessibilityJournal;
    use crate::{
        presentation::{AccessibilityEpoch, ViewRevision},
        terminal::UpdateSummary,
    };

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
    use super::journal::AccessibilityJournal;
    use crate::{
        presentation::{AccessibilityEpoch, ViewRevision},
        terminal::{PrintedRun, UpdateSummary},
    };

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
    use super::journal::AccessibilityJournal;
    use crate::{
        presentation::{AccessibilityEpoch, ViewRevision},
        terminal::UpdateSummary,
    };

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

    for _ in 0..=ACCESSIBILITY_JOURNAL_MAX_ENTRIES {
        view.process_changes(b"x");
    }
    let newest = view.capture_live_presentation_frame(SurfaceId(1));

    assert!(view.presentation.journal.entries.len() <= ACCESSIBILITY_JOURNAL_MAX_ENTRIES);
    assert!(view.presentation.journal.retained_bytes <= ACCESSIBILITY_JOURNAL_MAX_BYTES);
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
    for index in 0..ACCESSIBILITY_JOURNAL_MAX_ENTRIES.saturating_mul(2) {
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
    assert!(view.presentation.journal.entries.len() <= ACCESSIBILITY_JOURNAL_MAX_ENTRIES);
    assert!(view.presentation.journal.retained_bytes <= ACCESSIBILITY_JOURNAL_MAX_BYTES);
    assert!(view.presentation.journal.gap_start.is_some());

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

    let oversized = vec![b'x'; ACCESSIBILITY_JOURNAL_MAX_BYTES + 1];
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
    view.linear_record.report_scratch.clear();
    view.linear_record.report_scratch.push_str("cache sentinel");
    assert!(view.accessibility_completes_linear_output_record());
    assert_eq!(view.linear_record.report_scratch, "cache sentinel");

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
    assert_eq!(view.presentation.committed_snapshot.history_origin, 0);
    assert_eq!(
        view.presentation
            .committed_snapshot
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
    assert_eq!(view.presentation.presented_history_revision, 0);
    assert!(view.presentation.committed_snapshot.scrollback.is_empty());
    assert!(view.apply_presented_frame(valid));
    assert_eq!(
        view.presentation.committed_snapshot.scrollback[0].contents(),
        "one"
    );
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
        view.presentation
            .committed_snapshot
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
    assert_eq!(view.presentation.presented_history_revision, 2);
    assert!(view.apply_presented_frame(newest));
    assert_eq!(view.presentation.presented_history_revision, 3);
    assert_eq!(
        view.presentation
            .committed_snapshot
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
    assert_eq!(view.presentation.committed_snapshot.history_origin, 2);
    assert_eq!(view.presentation.committed_snapshot.scrollback_extent, 2);
    assert_eq!(
        view.presentation
            .committed_snapshot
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
        view.presentation
            .committed_snapshot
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
    assert_eq!(view.presentation.committed_snapshot.scrollback.len(), 2);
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
fn presentation_tracked_finalize_and_document_cache_avoid_full_history_ffi_and_preserve_diffs() {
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

#[test]
fn presentation_receipt_tracker_enforces_revision_and_epoch_floor_gates() {
    use super::{
        accessibility::ApplicationAccessibilityState, presentation::PresentationReceiptTracker,
        review_cursor::ReviewCursorState,
    };
    use crate::{
        presentation::{
            LocationProgram, PresentedHistoryBasis, PresentedViewFrame, ViewId, ViewRevision,
        },
        terminal::{GhosttyEngine, UpdateSummary},
    };

    let mut engine = GhosttyEngine::new_with_scrollback(2, 8, 8).unwrap();
    let initial = engine.snapshot_with_history();
    let mut tracker = PresentationReceiptTracker::new(initial.clone());
    let mut review_cursor = ReviewCursorState::new(initial.cursor_position(), initial.screen);
    let mut app_a11y = ApplicationAccessibilityState::default();

    tracker.enable(
        Some(initial.clone()),
        LocationProgram::default(),
        &mut app_a11y,
    );
    let handoff_epoch = tracker.live_accessibility_epoch;

    let batch_update = UpdateSummary {
        batch_count: 1,
        ..UpdateSummary::default()
    };
    tracker.record_live_batch(true, true, false, Some(batch_update));
    assert_eq!(tracker.live_revision, ViewRevision(1));

    let make_frame = |view_id: ViewId, revision: ViewRevision, epoch| PresentedViewFrame {
        view_id,
        revision,
        surface_id: SurfaceId(1),
        snapshot: initial.clone(),
        location_program: LocationProgram::default(),
        history_revision: 0,
        history_basis: PresentedHistoryBasis::from_snapshot(&initial),
        history: None,
        accessibility_epoch: epoch,
        application_auto_read_suppressed: false,
        application_cursor_tracking_suppressed: false,
        synchronized_output_closed: true,
        cursor_visibility_restored: true,
    };

    let owner = ViewId(10);
    assert!(!tracker.can_apply_frame(
        owner,
        &make_frame(ViewId(99), ViewRevision(1), handoff_epoch)
    ));
    assert!(!tracker.can_apply_frame(owner, &make_frame(owner, ViewRevision(2), handoff_epoch)));

    let valid = make_frame(owner, ViewRevision(1), handoff_epoch);
    assert!(tracker.can_apply_frame(owner, &valid));

    // Advance the handoff floor past `handoff_epoch`; the snapshot still applies,
    // but stale epoch evidence and cursor-restored flags are rejected.
    tracker.reset_journal_for_handoff();
    assert!(
        tracker
            .install_presented_frame(valid, &mut engine, &mut review_cursor, &mut app_a11y)
            .is_some()
    );
    assert_eq!(tracker.presented_revision, ViewRevision(1));
    assert_eq!(tracker.presented_update.batch_count, 0);
    assert!(!tracker.presented_revision_cursor_restored);
    assert!(!tracker.can_apply_frame(owner, &make_frame(owner, ViewRevision(0), handoff_epoch)));
}

#[test]
fn presentation_receipt_tracker_finalization_retires_journal_gaps_and_presented_state() {
    use super::{
        accessibility::ApplicationAccessibilityState, presentation::PresentationReceiptTracker,
        review_cursor::ReviewCursorState,
    };
    use crate::{
        presentation::{
            LocationProgram, PresentedHistoryBasis, PresentedViewFrame, ViewId, ViewRevision,
        },
        terminal::GhosttyEngine,
    };

    let mut engine = GhosttyEngine::new_with_scrollback(2, 8, 8).unwrap();
    let initial = engine.snapshot_with_history();
    let mut tracker = PresentationReceiptTracker::new(initial.clone());
    let mut review_cursor = ReviewCursorState::new(initial.cursor_position(), initial.screen);
    let mut app_a11y = ApplicationAccessibilityState::default();

    tracker.enable(
        Some(initial.clone()),
        LocationProgram::default(),
        &mut app_a11y,
    );
    let epoch = tracker.live_accessibility_epoch;
    tracker.record_live_batch(true, true, false, None);
    assert!(tracker.journal.has_gap(ViewRevision(0), ViewRevision(1)));

    let frame = PresentedViewFrame {
        view_id: ViewId(1),
        revision: ViewRevision(1),
        surface_id: SurfaceId(1),
        snapshot: initial.clone(),
        location_program: LocationProgram::default(),
        history_revision: 0,
        history_basis: PresentedHistoryBasis::from_snapshot(&initial),
        history: None,
        accessibility_epoch: epoch,
        application_auto_read_suppressed: false,
        application_cursor_tracking_suppressed: false,
        synchronized_output_closed: true,
        cursor_visibility_restored: true,
    };
    assert!(
        tracker
            .install_presented_frame(frame, &mut engine, &mut review_cursor, &mut app_a11y)
            .is_some()
    );
    assert!(tracker.has_unfinalized_presentation());
    assert!(tracker.journal.has_gap(ViewRevision(0), ViewRevision(1)));

    tracker.finalize();
    assert!(!tracker.has_unfinalized_presentation());
    assert!(!tracker.journal.has_gap(ViewRevision(0), ViewRevision(1)));
    assert!(!tracker.presented_revision_cursor_restored);
    assert_eq!(tracker.presented_update.batch_count, 0);
}
