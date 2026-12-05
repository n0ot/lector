use std::{borrow::Cow, sync::Arc};

use crate::{
    CellSnapshot, LinearOutputEffectSnapshot, OperationSnapshot, RenderDamageSnapshot, RowSnapshot,
    Terminal, observer::StreamObserver,
};

#[test]
fn program_status_observes_complete_osc_sequences_across_fragment_boundaries() {
    use crate::ProgramStatusUpdate;

    let wire = b"\x1b]7501;?\x1b\\\x1b]7501;state=blocked\x07\x1b]7501;state=working\x18\x1b]7501;state=clear\x1b[0m";
    for split in 0..=wire.len() {
        let mut terminal = Terminal::new(4, 40).expect("create terminal");
        let a = terminal.advance(&wire[..split]).expect("first fragment");
        let b = terminal.advance(&wire[split..]).expect("second fragment");
        assert_eq!(
            [a.pty_replies, b.pty_replies].concat(),
            b"\x1b]7501;?\x1b\\"
        );
        assert_eq!(
            [a.program_status_updates, b.program_status_updates].concat(),
            [ProgramStatusUpdate::Report(b"state=blocked".to_vec())],
        );
    }
}

#[test]
fn shell_ready_requires_a_nonblank_completed_submission_and_fresh_input() {
    let a = "\x1b]133;A\x07";
    let b = "\x1b]133;B\x07";
    let c = "\x1b]133;C\x07";
    let d = "\x1b]133;D;17\x07";
    let prompt = format!("{a}> {b}");
    let running = format!("{prompt}task\r\n{c}");
    let finished = format!("{running}output\r\n{d}");
    for (wire, expected) in [
        (format!("{finished}{prompt}already typed"), 1),
        (format!("{finished}{prompt}{prompt}"), 1),
        (format!("{finished}{prompt}next\r\n{c}{d}{prompt}"), 2),
        (
            format!("{running}\x1b[?1049h{prompt}inner\r\n{c}{d}{prompt}\x1b[?1049l{d}{prompt}"),
            1,
        ),
        (
            format!("{prompt}wide 界 and wrapped input\r\n{c}{d}{prompt}"),
            1,
        ),
        (format!("{prompt}\r\n{prompt}"), 0),
        (format!("{prompt}\r\n{c}{d}{prompt}"), 0),
        (format!("{prompt}   \r\n{c}{d}{prompt}"), 0),
        (format!("{prompt}x\x08\x1b[K\r\n{c}{d}{prompt}"), 0),
        (format!("unmarked command\r\n{c}{d}{prompt}"), 0),
        (format!("{prompt}aborted{d}{prompt}"), 0),
        (format!("{running}{prompt}"), 0),
        (format!("{finished}{a}> "), 0),
        (format!("{finished}{a}> \x1b]133;B\x1b[0m"), 0),
        (format!("{finished}{a}> \x1b]133;B\x18"), 0),
        (format!("{finished}\x1bc{prompt}"), 0),
        (format!("{finished}\x1b[!p{prompt}"), 0),
        (format!("{finished}{a}{a}> {b}"), 0),
    ] {
        for wire in [wire.clone(), wire.replace('\x07', "\x1b\\")] {
            for chunk in [1, wire.len()] {
                let mut terminal = Terminal::new(3, 10).unwrap();
                let count = wire
                    .as_bytes()
                    .chunks(chunk)
                    .flat_map(|part| terminal.advance(part).unwrap().program_status_updates)
                    .filter(|event| *event == crate::ProgramStatusUpdate::ShellReady)
                    .count();
                assert_eq!(count, expected, "{wire:?}, chunk={chunk}");
            }
        }
    }
}

#[test]
fn observer_retains_safe_output_after_the_latest_structural_boundary() {
    let mut terminal = Terminal::new(4, 40).expect("create terminal");
    let update = terminal
        .advance(b"\x1b[Hfirst\r\nsecond\r\n")
        .expect("apply structural prefix and output");

    let LinearOutputEffectSnapshot::Replace(report) = update.linear_output_effect else {
        panic!("structural prefix must be followed by a replacement suffix");
    };
    assert!(report.starts_at_record_boundary);
    assert_eq!(
        report
            .printed_runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>(),
        "firstsecond"
    );
}

#[test]
fn row_content_appenders_share_range_and_trailing_blank_semantics() {
    let cell = |grapheme| CellSnapshot {
        grapheme: Cow::Borrowed(grapheme),
        ..CellSnapshot::default()
    };
    let row = RowSnapshot {
        cells: Arc::new(vec![
            cell("a"),
            CellSnapshot::default(),
            cell("界"),
            CellSnapshot {
                continuation: true,
                ..CellSnapshot::default()
            },
            CellSnapshot::default(),
            cell(" "),
        ]),
        wrapped: false,
    };

    let mut full = String::from("prefix:");
    row.append_contents_to(&mut full);
    assert_eq!(full, "prefix:a 界  ");

    let mut middle = String::new();
    row.append_contents_range_to(&mut middle, 1, 3);
    assert_eq!(middle, " 界");

    let mut trailing_blank = String::new();
    row.append_contents_range_to(&mut trailing_blank, 0, 2);
    assert_eq!(trailing_blank, "a");
}

#[test]
fn erased_cell_backgrounds_survive_viewport_and_history_snapshots() {
    for (sgr, expected) in [
        ("48;2;12;34;56", crate::ColorSnapshot::Rgb(12, 34, 56)),
        ("48;5;42", crate::ColorSnapshot::Indexed(42)),
    ] {
        let mut terminal = Terminal::new(3, 8).expect("terminal");
        terminal
            .advance(format!("\x1b[{sgr}m\x1b[2J\x1b[HA\x1b[K").as_bytes())
            .expect("paint and erase");
        for row in terminal.snapshot().rows.iter() {
            for cell in row.cells.iter() {
                assert_eq!(cell.style.background, expected, "viewport background");
            }
        }
        terminal
            .advance(b"\x1b[3;1H\r\n")
            .expect("scroll into history");
        let snapshot = terminal.snapshot_with_history().expect("history snapshot");
        assert_eq!(snapshot.scrollback.len(), 1);
        for cell in snapshot.scrollback[0].cells.iter() {
            assert_eq!(cell.style.background, expected, "history background");
        }
    }
}

#[test]
fn partial_snapshot_refresh_reads_only_ghostty_dirty_rows() {
    let mut terminal = Terminal::new(24, 80).expect("create terminal");
    terminal.snapshot_row_reads = 0;

    let update = terminal
        .advance(b"one line")
        .expect("advance one dirty row");

    assert_eq!(
        update.damage,
        RenderDamageSnapshot::Rows(std::iter::once(0..=0).collect())
    );
    assert_eq!(
        terminal.snapshot_row_reads, 1,
        "an ordinary one-line update must not re-read the other 23 rows"
    );
    assert_eq!(terminal.snapshot().rows[0].text(), "one line");
}

/// The plain-row paths must be exact substitutes for the general reader:
/// after every chunk, both produce identical viewport and history rows.
#[test]
fn plain_row_reader_matches_general_reader() {
    let wide_wrap = "\u{4e2d}".repeat(41);
    let chunks: &[&[u8]] = &[
        b"plain ascii\r\n",
        "wide \u{4e2d}\u{6587} text\r\n".as_bytes(),
        b"\x1b[41m\x1b[2Kpalette erase\x1b[0m\r\n",
        b"\x1b[48;2;1;2;3m\x1b[Krgb erase\x1b[0m\r\n",
        b"\x1b[1;31mstyled\x1b[0m plain tail\r\n",
        "e\u{301} combining\r\n".as_bytes(),
        b"\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07 after\r\n",
        b"\x7f del and tab\there\r\n",
        &[b'w'; 100],
        b"\r\n",
        wide_wrap.as_bytes(),
        b"\r\n\x1b[3;1Hover\x1b[Kwritten\x1b[24;1H",
        b"\x1b[?1049halternate\r\nscreen\x1b[?1049l",
        b"\x1b[5;10r\x1b[10;1Hregion\r\nscroll\r\n\x1b[r",
        b"\x1b[1;3HX",
        "\x1b[1;5H\u{4e2d}".as_bytes(),
        b"\x1b[1;5Hab",
        b"\x1b[41m\x1b[1;8H\x1b[2X\x1b[0m",
        b"\x1b[1;80HZ",
        b"\x1b[1;1H\x1b[31mabc\x1b[0m",
        b"\x1b[1;1H\x1b[34mabc\x1b[0m",
        b"\x1b[1;1H\x1b[1;4:3;58;2;1;2;3mfancy\x1b[0m\x1b[44m\x1b[K\x1b[0m",
        b"\x1b[1;1Habc\x1b[2m\x1b[1;2Hb\x1b[0m",
        // Freeing a style and then printing the same text in a new style
        // can reuse the style id, leaving the raw cells unchanged.
        b"\x1b[2J\x1b[1;1H\x1b[31mabc\x1b[0m",
        b"\x1b[1;1H\x1b[2K\x1b[34mabc\x1b[0m",
        b"\x1b[1;1H\x1b[2K\x1b[1;7mabc\x1b[0m",
    ];
    let mut scrolling = Vec::new();
    for line in 0..40 {
        scrolling.extend_from_slice(format!("line {line}\r\n").as_bytes());
        scrolling.extend_from_slice(
            format!(
                "\x1b[3{}mcolored\x1b[0m line {line} \x1b[1mbold\x1b[0m\r\n",
                line % 8
            )
            .as_bytes(),
        );
    }
    let mut style_churn = Vec::new();
    for index in 0..300_usize {
        style_churn.extend_from_slice(
            format!(
                "\x1b[2;1H\x1b[38;5;{};48;5;{}mchurn\x1b[0m\x1b[3;1H\x1b[38;2;{};1;2mchurn\x1b[0m",
                index % 256,
                (index * 7) % 256,
                index % 256
            )
            .as_bytes(),
        );
    }

    let mut fast = Terminal::new(24, 80).expect("create fast terminal");
    let mut general = Terminal::new(24, 80).expect("create general terminal");
    general.force_general_row_reads = true;
    for chunk in chunks
        .iter()
        .copied()
        .chain([style_churn.as_slice(), scrolling.as_slice()])
    {
        fast.advance(chunk).expect("advance fast terminal");
        general.advance(chunk).expect("advance general terminal");
        assert_eq!(
            fast.snapshot().rows,
            general.snapshot().rows,
            "rows diverged after {:?}",
            String::from_utf8_lossy(chunk)
        );
        assert_eq!(
            fast.snapshot_with_history()
                .expect("fast history")
                .scrollback,
            general
                .snapshot_with_history()
                .expect("general history")
                .scrollback,
            "history diverged after {:?}",
            String::from_utf8_lossy(chunk)
        );
    }
    assert!(
        !fast
            .snapshot_with_history()
            .expect("fast history")
            .scrollback
            .is_empty(),
        "the fixture must exercise history rows"
    );
}

/// Parsing ASCII runs in bulk must report exactly what parsing one byte
/// at a time reported, however the stream is split into writes.
#[test]
fn bulk_parsing_reports_match_bytewise_parsing() {
    let streams: &[&[u8]] = &[
        b"plain text\r\nmore text\r\n",
        b"\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07\r\nout\r\n\x1b]133;D;0\x07",
        b"\x1b[?2026hframe one\x1b[?2026l\x1b[?2026h\x1b[2Jtwo\x1b[?2026l",
        b"\x1b[?25lhidden\x1b[?25h shown\x1b[?1016h\x1b[?2031h",
        b"before\x1b_Gq=1\x1b\\after\x9fraw apc\x9cend",
        b"\x1b]52;c;?\x07\x1b]10;?\x07\x1b]11;?\x1b\\tail",
        &[
            0xc2, 0x9b, b'3', b'1', b'm', b'a', 0xff, 0xe2, 0x82, b'x', 0xed, 0xa0, b'y',
        ],
        "wide \u{4e2d}\u{6587} e\u{301} done\r\n".as_bytes(),
        b"\x1b[31mred\x1b[0m\ttab\x08back\x7fdel\x1b(0qq\x1b(B\r\n",
        b"\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07\x1b]2;title\x07",
    ];
    for split in [1, 2, 5, 13, usize::MAX] {
        let mut bulk = Terminal::new(6, 20).expect("create bulk terminal");
        let mut bytewise = Terminal::new(6, 20).expect("create bytewise terminal");
        bytewise.force_bytewise_parsing = true;
        for stream in streams {
            for chunk in stream.chunks(split.min(stream.len())) {
                let bulk_update = bulk.advance(chunk).expect("bulk advance");
                let bytewise_update = bytewise.advance(chunk).expect("bytewise advance");
                assert_eq!(
                    bulk_update,
                    bytewise_update,
                    "split {split}, chunk {:?}",
                    String::from_utf8_lossy(chunk)
                );
                assert_eq!(bulk.snapshot(), bytewise.snapshot(), "split {split}");
            }
        }
    }
}

#[test]
fn scrolling_styled_output_reuses_rows_that_only_moved() {
    let mut terminal = Terminal::new(24, 80).expect("create terminal");
    let line =
        |index: usize| format!("\x1b[32m   status\x1b[0m item-{index:02} (\x1b[1mbold\x1b[0m)\r\n");
    for index in 0..30 {
        terminal
            .advance(line(index).as_bytes())
            .expect("fill screen");
    }
    terminal.snapshot_row_decodes = 0;

    terminal
        .advance(line(30).as_bytes())
        .expect("scroll one line");

    assert!(
        terminal.snapshot_row_decodes <= 2,
        "a one-line scroll decoded {} rows",
        terminal.snapshot_row_decodes
    );
    assert_eq!(
        terminal.snapshot().rows[22].text(),
        "   status item-30 (bold)"
    );
    assert_eq!(
        terminal.snapshot().rows[22].cells[3].style.foreground,
        crate::ColorSnapshot::Indexed(2)
    );
    assert!(terminal.snapshot().rows[22].cells[19].style.bold);
}

#[test]
fn scrolling_plain_output_reuses_rows_that_only_moved() {
    let mut terminal = Terminal::new(24, 80).expect("create terminal");
    for line in 0..30 {
        terminal
            .advance(format!("line {line}\r\n").as_bytes())
            .expect("fill screen");
    }
    terminal.snapshot_row_decodes = 0;

    terminal.advance(b"line 30\r\n").expect("scroll one line");

    assert!(
        terminal.snapshot_row_decodes <= 2,
        "a one-line scroll decoded {} rows",
        terminal.snapshot_row_decodes
    );
    assert_eq!(terminal.snapshot().rows[0].text(), "line 8");
    assert_eq!(terminal.snapshot().rows[22].text(), "line 30");
    assert_eq!(terminal.snapshot().rows[23].text(), "");
}

#[test]
fn history_suffix_capture_reads_only_new_rows_at_the_logical_cap() {
    const CAPACITY: usize = 10_000;
    let mut terminal =
        Terminal::new_with_scrollback(2, 8, CAPACITY).expect("create capped history terminal");
    let mut output = Vec::with_capacity((CAPACITY + 2) * 9);
    for row in 0..(CAPACITY + 2) {
        output.extend_from_slice(format!("r{row:06}\r\n").as_bytes());
    }
    terminal.advance(&output).expect("fill logical history cap");
    assert_eq!(terminal.snapshot().scrollback_extent, CAPACITY);

    terminal.history_row_reads.set(0);
    let suffix = terminal
        .history_rows_from(CAPACITY - 1)
        .expect("read newest logical history row");
    assert_eq!(suffix.len(), 1);
    assert_eq!(suffix[0].contents(), "r010000");
    assert_eq!(
        terminal.history_row_reads.get(),
        1,
        "suffix capture must not revisit the other 9,999 retained rows"
    );
}

#[test]
fn history_rows_range_matches_snapshot_slices_and_bounds_across_histories() {
    let assert_range_matches = |terminal: &Terminal, ranges: &[(usize, usize)]| {
        let full = terminal.snapshot_with_history().expect("full snapshot");
        let extent = full.scrollback.len();
        assert_eq!(
            terminal
                .history_rows_range(extent, 0)
                .expect("empty tail range"),
            Vec::<RowSnapshot>::new()
        );
        assert_eq!(
            terminal.history_rows_range(extent + 1, 0),
            Err(crate::Error::InvalidValue)
        );
        assert_eq!(
            terminal.history_rows_range(extent, 1),
            Err(crate::Error::InvalidValue)
        );
        assert_eq!(
            terminal.history_rows_range(usize::MAX, 1),
            Err(crate::Error::InvalidValue)
        );
        for &(start, count) in ranges {
            terminal.history_row_reads.set(0);
            let slice = terminal
                .history_rows_range(start, count)
                .expect("valid history slice");
            assert_eq!(
                terminal.history_row_reads.get(),
                count,
                "ranged history read must only touch requested rows"
            );
            assert_eq!(slice.as_slice(), &full.scrollback[start..start + count]);
        }
        if extent > 0 {
            let tail_start = extent / 2;
            assert_eq!(
                terminal
                    .history_rows_range(tail_start, extent - tail_start)
                    .expect("range to end"),
                terminal
                    .history_rows_from(tail_start)
                    .expect("suffix from start")
            );
        }
    };

    // Empty history.
    let empty = Terminal::new_with_scrollback(3, 8, 16).expect("empty terminal");
    assert_range_matches(&empty, &[(0, 0)]);

    // Partial and soft-wrapped history with styled/wide/combining cells.
    let mut partial = Terminal::new_with_scrollback(3, 6, 32).expect("partial terminal");
    partial
        .advance(
            b"123456wrap\r\n\x1b[32mstyle\x1b[0m\r\n\xe7\x95\x8ce\xcc\x81\r\nalpha\r\nbeta\r\ngamma",
        )
        .expect("seed partial wrapped history");
    let partial_len = partial.snapshot().scrollback_extent;
    assert!(partial_len >= 4);
    assert_range_matches(
        &partial,
        &[(0, 0), (0, 2), (1, partial_len - 1), (0, partial_len)],
    );

    // Full history evicted beyond capacity (wrapping Ghostty pages).
    const CAPACITY: usize = 128;
    let mut full = Terminal::new_with_scrollback(2, 8, CAPACITY).expect("capped terminal");
    let mut output = Vec::with_capacity((CAPACITY * 3) * 8);
    for row in 0..(CAPACITY * 3) {
        output.extend_from_slice(format!("h{row:05}\r\n").as_bytes());
    }
    full.advance(&output).expect("overflow capacity");
    assert_eq!(full.snapshot().scrollback_extent, CAPACITY);
    assert_range_matches(&full, &[(0, 1), (0, 24), (50, 24), (CAPACITY - 10, 10)]);
}

#[test]
fn ascii_observer_coalesces_a_large_fragmented_run_without_rescanning_text() {
    const CHARACTERS: usize = 16_384;
    let mut observer = StreamObserver::default();
    observer.operation_rows = 1;
    observer.operation_cols = u16::MAX;
    observer.operation_reliable = true;

    for _ in 0..CHARACTERS {
        observer.record_write('x');
    }

    assert_eq!(observer.operations.len(), 1);
    let OperationSnapshot::WriteRun { row, col, text } = &observer.operations[0] else {
        panic!("fragmented ASCII writes must remain one observer run");
    };
    assert_eq!((*row, *col), (0, 0));
    assert_eq!(text.len(), CHARACTERS);
    assert!(text.is_ascii());
}

#[test]
fn snapshot_decoder_decodes_borrowed_bytes_and_rejects_empty_input() {
    let mut source = Terminal::new(2, 12).expect("create terminal");
    source.advance(b"hello world").expect("write text");
    let diagnostic = source.diagnostic_snapshot().expect("encode snapshot");

    let mut decoder =
        crate::handles::SnapshotDecoderHandle::new(&diagnostic.bytes).expect("create decoder");
    let decoded = decoder.decode().expect("decode snapshot");
    drop(decoder);
    assert_eq!(decoded.total_rows().expect("total rows"), 2);

    let mut empty_decoder =
        crate::handles::SnapshotDecoderHandle::new(&[]).expect("create empty decoder");
    assert!(empty_decoder.decode().is_err());
}

#[test]
fn effect_terminal_preserves_sink_address_across_moves_and_delivers_callbacks() {
    let mut profile = crate::TerminalProfile {
        rows: 4,
        columns: 20,
        version: "test-vt 1.0".to_owned(),
        ..crate::TerminalProfile::default()
    };
    profile.enquiry = b"ENQ-OK".to_vec();

    let handle = crate::handles::TerminalHandle::new(4, 20).expect("create handle");
    let attached = crate::effects::register_effects(
        handle,
        crate::effects::EffectSink::new(profile, crate::ProgressSnapshot::default()),
    )
    .expect("register effects");

    // Move `EffectTerminal` across bindings to verify `EffectSink` stays at a
    // stable heap address for Ghostty's registered userdata pointer.
    let mut moved = std::hint::black_box(attached);
    moved.vt_write(b"\x07\x1b]2;moved-title\x07\x05\x1b[>q");
    let (events, pty_replies) = moved.sink_mut().take().expect("take effects");

    assert!(events.contains(&crate::EffectSnapshot::Bell));
    assert!(events.contains(&crate::EffectSnapshot::TitleChanged(
        "moved-title".to_owned()
    )));
    assert!(events.contains(&crate::EffectSnapshot::Query(crate::QuerySnapshot::Enquiry)));
    assert!(events.contains(&crate::EffectSnapshot::Query(
        crate::QuerySnapshot::XtVersion
    )));
    assert!(
        pty_replies.windows(6).any(|window| window == b"ENQ-OK"),
        "expected enquiry reply in {pty_replies:?}"
    );
    assert!(
        pty_replies
            .windows("test-vt 1.0".len())
            .any(|window| window == b"test-vt 1.0"),
        "expected xtversion reply in {pty_replies:?}"
    );
    assert_eq!(
        moved.title().expect("query title").as_deref(),
        Some("moved-title")
    );
}

#[test]
fn render_state_row_cursor_allows_sequential_exclusive_iteration() {
    let mut terminal = crate::handles::TerminalHandle::new(3, 10).expect("create handle");
    terminal.vt_write(b"alpha\r\nbeta");

    let mut render_state = crate::handles::RenderStateHandle::new().expect("create render state");
    let mut row_iterator = crate::handles::RowIteratorHandle::new().expect("create row iterator");
    render_state.update(&terminal).expect("update render state");

    {
        let mut cursor = render_state
            .row_cursor(&mut row_iterator)
            .expect("first cursor");
        assert!(cursor.next());
        assert!(cursor.dirty().expect("first row dirty"));
        cursor.set_dirty(false).expect("clear dirty flag");
        assert!(!cursor.dirty().expect("first row clean"));
    }

    let mut second = render_state
        .row_cursor(&mut row_iterator)
        .expect("second cursor");
    assert!(second.next());
    assert!(!second.dirty().expect("clean flag persisted"));
}

#[test]
fn allocation_failure_probe_succeeds() {
    crate::allocation_failure_probe().expect("allocation failure probe");
}

#[test]
fn default_terminal_cursor_style_matches_style_snapshot_default() {
    let terminal = crate::handles::TerminalHandle::new(1, 1).expect("create handle");
    assert_eq!(
        terminal.cursor_style().expect("cursor style"),
        crate::StyleSnapshot::default()
    );
}
