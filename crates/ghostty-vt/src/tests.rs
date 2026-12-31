// Modified by Praxis Labs.
use super::*;

#[path = "../patch.rs"]
mod patch;

#[test]
fn a_paste_is_encoded_as_ghostty_pastes_it() {
    assert_eq!(paste("hi", true), b"\x1b[200~hi\x1b[201~");
    assert_eq!(paste("a\nb", false), b"a\rb", "unbracketed, a newline is Enter");
    assert_eq!(paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
    assert_eq!(paste("a\x1b[201~b\x03", true), b"\x1b[200~a [201~b \x1b[201~", "it cannot end early");
}

#[test]
fn continuation_restores_split_sequences_and_long_strings_resume_at_ground() {
    for prefix in [b"\x1b_Gm=1;AAAA".as_slice(), b"\x1b]2;title", b"\x1bP+q544", b"\x1b[31", b"\xf0\x9f"] {
        let mut screen = Terminal::new(80, 24, 1 << 20);
        screen.write(prefix);
        assert_eq!(screen.continuation().unwrap(), prefix);
    }
    let mut screen = Terminal::new(80, 24, 1 << 20);
    screen.write(b"\x1b_Gm=1;");
    screen.write(&vec![b'A'; CONTINUATION_MAX_BYTES]);
    assert!(screen.continuation().is_none());
    assert_eq!(screen.write_until_ground(b"AAAA"), None);
    assert_eq!(screen.write_until_ground(b"AA\x1b\\\x1b_Gm=1;BBBB"), Some(4));
    assert_eq!(screen.continuation(), Some(Vec::new()));
}

#[test]
fn display_changes_report_to_subscribers_and_queries_use_the_latest_facts() {
    let mut t = Terminal::new(80, 24, 0);
    t.write(b"\x1b[?2031h");
    t.take_responses(); // Enabling reporting may itself report the current scheme.
    t.set_display(Some([1, 2, 3]), Some([255; 3]), Some([4, 5, 6]), Some((9, 18)));
    assert_eq!(t.take_responses(), b"\x1b[?997;2n", "dark to light");
    t.set_display(None, Some([0; 3]), None, None);
    assert_eq!(t.take_responses(), b"\x1b[?997;1n", "light to dark");

    // Mode 2031 also tells subscribers to re-query colors within the same scheme.
    t.set_display(Some([7, 8, 9]), None, None, None);
    assert_eq!(t.take_responses(), b"\x1b[?997;1n", "foreground changed");
    t.set_display(None, None, Some([10, 11, 12]), None);
    assert_eq!(t.take_responses(), b"\x1b[?997;1n", "cursor changed");
    t.set_display(Some([7, 8, 9]), Some([0; 3]), Some([10, 11, 12]), Some((10, 20)));
    t.set_display(None, None, None, None);
    assert!(t.take_responses().is_empty(), "repeated colors and cell size are silent");

    t.write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07\x1b[?996n\x1b[16t");
    assert_eq!(
        t.take_responses(),
        b"\x1b]10;rgb:0707/0808/0909\x07\x1b]11;rgb:0000/0000/0000\x07\x1b]12;rgb:0a0a/0b0b/0c0c\x07\x1b[?997;1n\x1b[6;20;10t"
    );
}

#[test]
fn a_palette_answers_osc_4_and_leaves_later_indices_built_in() {
    let mut t = Terminal::new(80, 24, 0);
    t.write(b"\x1b]4;20;?\x07");
    let built_in = t.take_responses();
    t.set_palette(&[[1, 2, 3], [4, 5, 6]]);
    t.set_palette(&[[7, 8, 9]]);
    t.write(b"\x1b]4;0;?\x07\x1b]4;20;?\x07");
    let mut expected = b"\x1b]4;0;rgb:0707/0808/0909\x07".to_vec();
    expected.extend(built_in);
    assert_eq!(t.take_responses(), expected);
    t.write(b"\x1b]4;1;?\x07");
    assert_ne!(t.take_responses(), b"\x1b]4;1;rgb:0404/0505/0606\x07", "a shorter palette resets the rest");
}

#[test]
fn display_changes_do_not_report_without_a_subscription() {
    let mut t = Terminal::new(80, 24, 0);
    t.set_display(None, Some([255; 3]), None, None);
    assert!(t.take_responses().is_empty());
    t.write(b"\x1b[?2031h\x1b[?2031l");
    t.take_responses();
    t.set_display(None, Some([0; 3]), None, None);
    assert!(t.take_responses().is_empty(), "disabled subscription stays silent");
}

#[test]
fn a_repaint_into_a_dirty_viewer_turns_off_modes_the_screen_no_longer_has() {
    let mut viewer = Terminal::new(40, 10, 0);
    viewer.write(b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1004h");
    let screen = Terminal::new(40, 10, 0);
    viewer.write(&screen.paint(0));
    for mode in [1000, 1006, 2004, 1004] {
        assert!(!viewer.dec_mode(mode), "mode {mode} left on");
    }
    let mut mouse = Terminal::new(40, 10, 0);
    mouse.write(b"\x1b[?1000h");
    viewer.write(&mouse.paint(0));
    assert!(viewer.dec_mode(1000), "and the screen's own modes come back");
}

#[test]
fn parses_reads_and_round_trips_a_snapshot() {
    let mut t = Terminal::new(20, 3, 1 << 20);
    for i in 0..10 {
        t.write(format!("line {i}\r\n").as_bytes());
    }
    let text = t.plain_text();
    assert!(text.contains("line 0") && text.contains("line 9"), "{text:?}");

    // Snapshot taken in the middle of an escape sequence finishes it after restore.
    t.write(b"\x1b[3");
    let snap = t.snapshot().unwrap();
    let mut back = Terminal::restore(&snap, 1 << 20).unwrap();
    back.write(b"1mred\x1b[0m");
    assert_eq!(back.size(), (20, 3));
    let text = back.plain_text();
    assert!(text.contains("line 0") && text.contains("red"), "{text:?}");
    assert!(!text.contains("1mred"), "{text:?}");

    t.write(b"m\x1b[?1049h");
    assert!(t.alt_screen());
    assert!(Terminal::restore(b"garbage", 1 << 20).is_none());
}

#[test]
fn a_painted_terminal_looks_the_same_on_a_fresh_one() {
    let mut t = Terminal::new(30, 4, 1 << 20);
    for i in 0..8 {
        t.write(format!("\x1b[31mline {i}\x1b[0m\r\n").as_bytes());
    }
    t.write(b"\x1b]2;my title\x07\x1b[?2026h\x1b[?1004hprompt> ");
    let mut fresh = Terminal::new(30, 4, 1 << 20);
    fresh.write(&t.paint(3));
    let screen = |t: &Terminal| t.plain_text().lines().rev().take(4).map(String::from).collect::<Vec<_>>();
    assert_eq!(screen(&fresh), screen(&t));
    assert!(fresh.plain_text().contains("line 2"), "{:?}", fresh.plain_text());
    assert!(!fresh.plain_text().contains("line 1\n"), "history beyond 3 lines");
    assert_eq!(fresh.title(), "my title");
    assert!(fresh.dec_mode(1004));
    assert!(!fresh.dec_mode(2026), "synchronized output must not be replayed");

    let mut alt = Terminal::new(30, 4, 1 << 20);
    alt.write(b"main\r\n\x1b[?1049h\x1b[2;3Hfull screen");
    let mut fresh = Terminal::new(30, 4, 1 << 20);
    fresh.write(&alt.paint(10));
    assert!(fresh.alt_screen());
    assert!(fresh.plain_text().contains("full screen"));
}

#[test]
fn attaching_on_alternate_screen_preserves_primary_when_the_program_exits() {
    for mode in [47, 1047, 1049] {
        for history in [0, 3] {
            let mut source = Terminal::new(30, 4, 1 << 20);
            for i in 0..8 {
                source.write(format!("line {i}\r\n").as_bytes());
            }
            source.write(format!("\x1b[31mprompt> \x1b[?{mode}h\x1b[2;3HALT").as_bytes());
            source.write(b"\x1b[");
            let before = source.snapshot().unwrap();
            let mut viewer = Terminal::new(30, 4, 1 << 20);
            viewer.write(b"stale primary\x1b[?1049hSTALE ALT");
            viewer.write(&source.paint(history));
            assert_eq!(source.snapshot().unwrap(), before, "painting must not change the live terminal");
            assert_eq!(viewer.screen_rows(), source.screen_rows());
            viewer.write(&source.continuation().unwrap());
            source.write(b"0m");
            viewer.write(b"0m");
            let exit = format!("\x1b[?{mode}lafter\r\n");
            source.write(exit.as_bytes());
            viewer.write(exit.as_bytes());
            assert_eq!(viewer.screen_rows(), source.screen_rows(), "mode {mode}, history {history}");
            if history > 0 {
                assert!(viewer.plain_text().contains("line 3"), "primary history must also be replayed");
            } else {
                assert!(!viewer.plain_text().contains("line 3"), "history zero must not replay scrollback");
            }
        }
    }
}

#[test]
fn the_primary_screens_pen_margins_and_charset_stay_out_of_the_alternate_replay() {
    let mut source = Terminal::new(30, 6, 1 << 20);
    // Red pen, a 2-4 scroll region and DEC line drawing on the primary screen.
    source.write(b"one\r\ntwo\r\n\x1b[31m\x1b[2;4r\x1b(0\x1b[?1049h\x1b[0m\x1b(B\x1b[r\x1b[Hqwerty\r\na\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng");
    let mut viewer = Terminal::new(30, 6, 1 << 20);
    viewer.write(&source.paint(0));
    assert_eq!(viewer.screen_rows(), source.screen_rows());
    assert_eq!(viewer.format(ffi::FORMAT_VT, None, false), source.format(ffi::FORMAT_VT, None, false));
    for t in [&mut source, &mut viewer] {
        t.write(b"\x1b[?1049lx\r\ny\r\nz");
    }
    assert_eq!(viewer.screen_rows(), source.screen_rows());
    assert_eq!(viewer.format(ffi::FORMAT_VT, None, false), source.format(ffi::FORMAT_VT, None, false));
}

#[test]
fn repaint_uses_the_active_screen_not_stale_alternate_screen_modes() {
    let mut t = Terminal::new(30, 4, 1 << 20);
    t.write(b"main\r\n\x1b[?47h\x1b[?1049hALT\x1b[?1049lDONE");
    assert!(!t.alt_screen());
    let mut fresh = Terminal::new(30, 4, 1 << 20);
    fresh.write(&t.paint(10));
    assert!(!fresh.alt_screen());
    assert_eq!(fresh.screen_rows(), t.screen_rows());

    for enter in [47, 1047, 1049] {
        for exit in [None, Some(47), Some(1047), Some(1049)] {
            let mut t = Terminal::new(30, 4, 1 << 20);
            t.write(format!("main\r\n\x1b[?{enter}h\x1b[2;3HALT").as_bytes());
            if let Some(exit) = exit {
                t.write(format!("\x1b[?{exit}lDONE").as_bytes());
            }
            let paint = t.paint(10);
            for viewer_mode in [None, Some(47), Some(1047), Some(1049)] {
                let mut viewer = Terminal::new(30, 4, 1 << 20);
                if let Some(mode) = viewer_mode {
                    viewer.write(format!("old main\x1b[?{mode}hOLD ALT").as_bytes());
                }
                viewer.write(&paint);
                let case = (enter, exit, viewer_mode);
                assert_eq!(viewer.alt_screen(), t.alt_screen(), "{case:?}");
                assert_eq!(viewer.screen_rows(), t.screen_rows(), "{case:?}");
                assert!(!viewer.dec_mode(47), "{case:?}");
                assert!(!viewer.dec_mode(1047), "{case:?}");
                assert_eq!(viewer.dec_mode(1049), t.alt_screen(), "{case:?}");
            }
        }
    }
}

#[test]
fn program_status_reports_and_title_changes_reach_us() {
    let mut t = Terminal::new(80, 24, 1 << 20);
    t.write(b"\x1b]7501;state=working:app=claude-code:progress=40\x1b\\");
    t.write(b"\x1b]7501;state=blocked:kind=permission:id=a/b:msg=QXBwbHk/\x07");
    t.write(b"\x1b]7501;state=clear\x1b\\\x1b]7501;state=bogus\x1b\\");
    let reports = t.take_status_reports();
    assert_eq!(reports.len(), 3, "{reports:?}");
    assert_eq!((reports[0].state, reports[0].progress, reports[0].app.as_str()), ("working", Some(40), "claude-code"));
    assert_eq!(
        (reports[1].kind, reports[1].id.as_str(), reports[1].message.as_str()),
        (Some("permission"), "a/b", "Apply?")
    );
    assert_eq!(reports[2].state, "clear");
    // A program asking whether we support the protocol gets an answer.
    t.write(b"\x1b]7501;?\x1b\\");
    assert!(String::from_utf8_lossy(&t.take_responses()).starts_with("\x1b]7501;?"));

    assert!(!t.take_title_changed());
    t.write(b"\x1b]2;hi\x07");
    assert!(t.take_title_changed());
}

#[test]
fn wheel_notches_follow_the_programs_mouse_mode_and_rows_keep_their_width() {
    let mut t = Terminal::new(20, 4, 1 << 20);
    assert!(t.wheel(true).is_empty(), "no mouse reports asked for");
    t.write(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
    assert_eq!(String::from_utf8_lossy(&t.wheel(true)), "\x1b[<64;11;3M");
    assert_eq!(String::from_utf8_lossy(&t.wheel(false)), "\x1b[<65;11;3M");
    t.write(b"hello\r\nworld  \x1b[2;19H\xe2\x94\x82");
    let rows = t.screen_rows();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0], format!("{:<20}", "hello"));
    assert!(rows[1].starts_with("world") && rows[1].chars().nth(18) == Some('│'), "{:?}", rows[1]);
    assert!(rows.iter().all(|r| r.chars().count() == 20));
}

#[test]
fn answers_queries_like_ghostty_with_viewer_facts() {
    let mut t = Terminal::new(80, 24, 1 << 20);
    t.set_xtversion("WezTerm 20240203");
    t.set_display(Some([1, 2, 3]), Some([0xff, 0xff, 0xff]), None, Some((9, 18)));
    let ask = |t: &mut Terminal, q: &[u8]| {
        t.write(q);
        String::from_utf8_lossy(&t.take_responses()).into_owned()
    };
    assert_eq!(ask(&mut t, b"\x1b[c"), "\x1b[?62;22c");
    assert_eq!(ask(&mut t, b"\x1b[>c"), "\x1b[>1;10;0c");
    assert!(ask(&mut t, b"\x1b[>q").contains("WezTerm 20240203"));
    assert_eq!(ask(&mut t, b"\x1b[3;5H\x1b[6n"), "\x1b[3;5R");
    assert!(ask(&mut t, b"\x1b]11;?\x07").contains("rgb:ffff/ffff/ffff"));
    assert!(ask(&mut t, b"\x1b]10;?\x07").contains("rgb:0101/0202/0303"));
    assert_eq!(ask(&mut t, b"\x1b[?996n"), "\x1b[?997;2n", "light background");
    assert_eq!(ask(&mut t, b"\x1b[16t"), "\x1b[6;18;9t");
    assert_eq!(ask(&mut t, b"\x1b[18t"), "\x1b[8;24;80t");
    assert_eq!(ask(&mut t, b"\x1b[?2004$p"), "\x1b[?2004;2$y");
    assert_eq!(ask(&mut t, b"\x1b[?u"), "\x1b[?0u");
}

#[test]
fn grapheme_clustering_is_on_like_ghostty() {
    let mut t = Terminal::new(10, 2, 0);
    t.write(b"\x1b[?2027$p");
    assert_eq!(String::from_utf8_lossy(&t.take_responses()), "\x1b[?2027;1$y");
    t.write("\u{270d}\u{fe0f}!".as_bytes());
    assert_eq!(t.plain_text().trim_end(), "\u{270d}\u{fe0f}!");
    t.write(b"\x1bc");
    assert!(t.dec_mode(2027), "a reset keeps it on");
}

#[test]
fn a_replay_carries_the_text_and_colors_but_not_the_programs_modes_or_title() {
    let mut old = Terminal::new(80, 24, 1 << 20);
    old.write(b"\x1b[?1000h\x1b[?2004h\x1b]2;old title\x1b\\");
    for i in 0..30 {
        old.write(format!("line-{i}\r\n").as_bytes());
    }
    old.write(b"\x1b[38;2;255;0;0mred\x1b[0m\r\n\r\n");
    let replay = old.replay();
    assert!(String::from_utf8_lossy(&replay).contains("255;0;0"), "{:?}", String::from_utf8_lossy(&replay));
    let mut new = Terminal::new(80, 24, 1 << 20);
    new.write(&replay);
    let text = new.plain_text();
    assert!(text.contains("line-0") && text.contains("line-29") && text.trim_end().ends_with("red"), "{text:?}");
    assert!(!new.dec_mode(1000) && !new.dec_mode(2004) && new.title().is_empty());
}

#[test]
fn a_replay_of_a_full_screen_program_keeps_what_it_hid_then_its_last_frame() {
    let mut old = Terminal::new(80, 24, 1 << 20);
    old.write(b"$ agent\r\n\x1b[?1049h\x1b[Hlast-frame");
    let mut new = Terminal::new(80, 24, 1 << 20);
    new.write(&old.replay());
    let text = new.plain_text();
    assert!(
        !new.alt_screen() && text.find("$ agent") < text.find("last-frame") && text.contains("$ agent"),
        "{text:?}"
    );
}

#[test]
fn paint_keeps_prompt_rows_and_whether_the_cursor_is_at_a_prompt() {
    let mut live = Terminal::new(40, 6, 1 << 20);
    live.write(
        b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07",
    );
    let mut viewer = Terminal::new(40, 6, 1 << 20);
    viewer.write(&live.paint(0));
    assert_eq!((0..6).map(|y| viewer.row_prompt(y)).collect::<Vec<_>>(), [1, 0, 1, 0, 0, 0]);
    let mut at_prompt = false;
    unsafe { ffi::ghostty_terminal_get(viewer.raw, ffi::DATA_CURSOR_AT_PROMPT, (&raw mut at_prompt).cast()) };
    assert!(at_prompt, "the cursor is back at the prompt's input");
    live.write(b"\r\n");
    viewer.write(b"\r\n");
    assert_eq!(viewer.row_prompt(3), live.row_prompt(3), "a newline in input continues the prompt");

    live.write(b"\x1b]133;C\x07running\r\n");
    let mut busy = Terminal::new(40, 6, 1 << 20);
    busy.write(&live.paint(0));
    unsafe { ffi::ghostty_terminal_get(busy.raw, ffi::DATA_CURSOR_AT_PROMPT, (&raw mut at_prompt).cast()) };
    assert!(!at_prompt, "output after the prompt is not a prompt");
}

#[test]
fn paint_keeps_a_bar_or_underline_cursor_and_resets_a_block() {
    for (set, expect) in [(&b"\x1b[5 q"[..], &b"\x1b[5 q"[..]), (b"\x1b[4 q", b"\x1b[4 q"), (b"\x1b[2 q", b"\x1b[0 q")]
    {
        let mut live = Terminal::new(40, 6, 0);
        live.write(set);
        let paint = live.paint(0);
        let found = [b"\x1b[0 q", b"\x1b[5 q", b"\x1b[6 q", b"\x1b[3 q", b"\x1b[4 q"]
            .into_iter()
            .find(|q| paint.windows(5).any(|w| w == *q))
            .map_or(&b""[..], |q| &q[..]);
        assert_eq!(found, expect, "{:?}", String::from_utf8_lossy(set));
    }
}

#[test]
fn paint_with_prompt_marks_keeps_a_pending_wrap_and_origin_mode() {
    let mut live = Terminal::new(10, 4, 0);
    live.write(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefgh");
    let mut viewer = Terminal::new(10, 4, 0);
    viewer.write(&live.paint(0));
    live.write(b"Z");
    viewer.write(b"Z");
    assert_eq!(viewer.screen_rows(), live.screen_rows(), "the next key wraps to the next row");

    live.write(b"\x1b[2;4r\x1b[?6h\x1b[2;1H");
    let mut viewer = Terminal::new(10, 4, 0);
    viewer.write(&live.paint(0));
    let prompts = |t: &Terminal| (0..4).map(|y| t.row_prompt(y)).collect::<Vec<_>>();
    assert_eq!(prompts(&viewer), prompts(&live), "margins don't move the marks");
    live.write(b"Y");
    viewer.write(b"Y");
    assert_eq!(viewer.screen_rows(), live.screen_rows(), "the cursor stays inside the margins");
}

#[test]
fn paint_preserves_soft_wrap_for_the_next_resize() {
    for (rows, history, bytes) in [
        (5, 2000, "ABCDEFGH"),
        (5, 2000, "ABCDEFGH\x1b[?7l"),
        (3, 2000, "ABCDEFGHIJKLMNOPQ"),
        (3, 1, "ABCDEFGHIJKLMNOPQ"),
        (3, 1, "ABCD界EFGHIJKLMNO"),
        // At five columns this has nine history rows, exactly the history asked for.
        (3, 9, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456"),
    ] {
        let mut source = Terminal::new(5, rows, 1 << 20);
        source.write(bytes.as_bytes());
        let mut viewer = Terminal::new(5, rows, 1 << 20);
        viewer.write(&source.paint_with_reflow(history, true));
        source.resize(10, rows);
        viewer.resize(10, rows);
        for screen in [&mut source, &mut viewer] {
            screen.write(b"Z");
        }
        assert_eq!(viewer.plain_text(), source.plain_text(), "{bytes:?} with {history} history");
        assert_eq!(viewer.dec_mode(7), source.dec_mode(7));
    }
}

#[test]
fn the_reflow_paint_bounds_history_for_a_long_wrap() {
    let mut source = Terminal::new(5, 3, 1 << 20);
    source.write(&[b'x'; 200]);
    let mut viewer = Terminal::new(5, 3, 1 << 20);
    viewer.write(&source.paint_with_reflow(0, true));
    assert_eq!(viewer.plain_text(), "xxxxxxxxxxxxxxx");
}

#[test]
fn legacy_paint_keeps_wrapped_rows_on_a_wider_viewer() {
    let mut source = Terminal::new(5, 3, 1 << 20);
    source.write(b"ABCDEFGH");
    let mut viewer = Terminal::new(10, 3, 1 << 20);
    viewer.write(&source.paint(0));
    assert_eq!(viewer.plain_text(), "ABCDE\nFGH");
}

#[test]
fn a_wrapped_prompt_repaints_one_prompt_start_and_rejoins_when_widened() {
    let mut live = Terminal::new(10, 6, 1 << 20);
    live.write(b"\x1b]133;A\x07$ long-prompt-text \x1b]133;B\x07typed-input");
    let paint = live.paint_with_reflow(0, true);
    let start = b"\x1b]133;P;k=i";
    let starts = paint.windows(start.len()).filter(|w| w == start).count();
    assert_eq!(starts, 1, "{:?}", String::from_utf8_lossy(&paint));
    let mut viewer = Terminal::new(10, 6, 1 << 20);
    viewer.write(&paint);
    let prompts = |t: &Terminal| (0..6).map(|y| t.row_prompt(y)).collect::<Vec<_>>();
    assert_eq!(prompts(&viewer), prompts(&live));
    live.resize(40, 6);
    viewer.resize(40, 6);
    assert_eq!(viewer.plain_text(), "$ long-prompt-text typed-input");
    assert_eq!(prompts(&viewer), prompts(&live));
}

#[test]
fn a_repaint_without_history_adds_nothing_to_the_viewers_scrollback() {
    let mut source = Terminal::new(5, 3, 1 << 20);
    source.write(b"ABCDEFGHIJKLMNOPQ");
    let paint = source.paint_with_reflow(0, true);
    let mut viewer = Terminal::new(5, 3, 1 << 20);
    viewer.write(&paint);
    viewer.write(&paint);
    assert_eq!(viewer.plain_text(), "FGHIJKLMNOPQ");

    let mut live = Terminal::new(40, 6, 1 << 20);
    live.write(
        b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07",
    );
    let mut at_prompt = Terminal::new(40, 6, 1 << 20);
    for _ in 0..3 {
        at_prompt.write(&live.paint(0));
    }
    assert_eq!(at_prompt.history_rows(), 0, "{:?}", at_prompt.plain_text());
}

#[test]
fn a_prompt_row_cut_from_its_start_is_not_marked_a_soft_wrap_continuation() {
    let mut source = Terminal::new(5, 3, 1 << 20);
    source.write(b"\x1b]133;A\x07$ ABCDEFGHIJKLMNO");
    let paint = String::from_utf8_lossy(&source.paint_with_reflow(0, true)).into_owned();
    assert!(paint.contains("\x1b[1;1H\x1b]133;P;k=s"), "{paint:?}");
    assert!(paint.contains("\x1b[2;1H\x1b]133;P;k=c"), "{paint:?}");
}

#[test]
fn a_wrap_with_empty_cells_at_its_edge_repaints_with_hard_breaks_in_its_part_only() {
    let mut source = Terminal::new(6, 5, 1 << 20);
    source.write(b"xxxxxxxxxxxxxxxxxx\x1b[2;1H\x1b[K\x1b[4;1Habc");
    let mut viewer = Terminal::new(6, 5, 1 << 20);
    viewer.write(&source.paint_with_reflow(0, true));
    assert_eq!(viewer.screen_rows(), source.screen_rows(), "an empty row inside a wrap");

    let mut source = Terminal::new(6, 3, 1 << 20);
    source.write(b"\tabc\r\n\r\n\r\n$ 1234567");
    let mut viewer = Terminal::new(6, 3, 1 << 20);
    viewer.write(&source.paint_with_reflow(100, true));
    assert_eq!(viewer.screen_rows(), source.screen_rows());
    viewer.resize(20, 3);
    assert!(viewer.plain_text().ends_with("\n$ 1234567"), "the screen still rejoins: {:?}", viewer.plain_text());
}

#[test]
fn a_wrap_with_empty_edge_cells_leaves_the_other_wraps_soft() {
    for (rows, history) in [(8, 0), (3, 100)] {
        let mut source = Terminal::new(40, rows, 1 << 20);
        source.write(b"% \x1b[33Cright\r\n");
        source.write(&[b'x'; 70]);
        source.resize(20, rows);
        let mut viewer = Terminal::new(20, rows, 1 << 20);
        viewer.write(&source.paint_with_reflow(history, true));
        assert_eq!(viewer.screen_rows(), source.screen_rows(), "{rows} rows");
        viewer.resize(80, rows);
        let text = viewer.plain_text();
        assert!(text.ends_with(&format!("\n{}", "x".repeat(70))), "{rows} rows with {history} history: {text:?}");
    }
}

#[test]
fn a_wide_character_wrapped_past_an_empty_cell_keeps_its_row() {
    for (lead, joined) in [(&b"\x1b[39C"[..], false), (&[b'x'; 39][..], true)] {
        let mut source = Terminal::new(40, 3, 1 << 20);
        source.write(lead);
        source.write("界z".as_bytes());
        let mut viewer = Terminal::new(40, 3, 1 << 20);
        viewer.write(&source.paint_with_reflow(0, true));
        assert_eq!(viewer.screen_rows(), source.screen_rows(), "joined {joined}");
        viewer.resize(80, 3);
        assert_eq!(viewer.plain_text().lines().count() == 1, joined, "{:?}", viewer.plain_text());
    }
}

#[test]
fn a_wrapped_row_with_no_text_keeps_the_row_below_it_in_place() {
    let mut source = Terminal::new(4, 7, 1 << 20);
    source.write("\x1b[7mdhtvi\nlnhzvrst\x1b[4C界\x1b[5;1H\x1b[1K\nf".as_bytes());
    let mut viewer = Terminal::new(4, 7, 1 << 20);
    viewer.write(&source.paint_with_reflow(0, true));
    assert_eq!(viewer.screen_rows(), source.screen_rows());
}

#[test]
fn a_reflow_paint_keeps_every_row_and_rejoins_every_wrap_it_can() {
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..3000 {
        let cols = 4 + next(12) as u16;
        let rows = 2 + next(6) as u16;
        let mut source = Terminal::new(cols, rows, 1 << 20);
        let mut input = Vec::new();
        for _ in 0..(5 + next(40)) {
            let piece: Vec<u8> = match next(11) {
                0..=2 => (0..1 + next(30)).map(|i| b'a' + ((i + next(26)) % 26) as u8).collect(),
                3 => "界".as_bytes().to_vec(),
                4 => b"\r\n".to_vec(),
                5 => format!("\x1b[{}C", 1 + next(u64::from(cols) + 2)).into_bytes(),
                6 => format!("\x1b[{};{}H", 1 + next(u64::from(rows)), 1 + next(u64::from(cols))).into_bytes(),
                7 => format!("\x1b[{}K", next(3)).into_bytes(),
                8 => b"\t".to_vec(),
                9 => format!("\x1b[{}m", [0, 1, 31, 42, 7][next(5) as usize]).into_bytes(),
                _ => {
                    let size = (cols + 1 + next(30) as u16, rows + next(4) as u16);
                    source.resize(size.0, size.1);
                    source.resize(cols, rows);
                    format!("<resize {}x{}>", size.0, size.1).into_bytes()
                }
            };
            if !piece.starts_with(b"<") {
                source.write(&piece);
            }
            input.extend(piece);
        }
        let case = String::from_utf8_lossy(&input);
        for history in [0, 10_000] {
            let mut viewer = Terminal::new(cols, rows, 1 << 20);
            viewer.write(&source.paint_with_reflow(history, true));
            assert_eq!(viewer.screen_rows(), source.screen_rows(), "{cols}x{rows} {case:?}");
            if history == 0 || viewer.history_rows() != source.history_rows() {
                continue;
            }
            let at = |y: u32| match y.checked_sub(source.history_rows()) {
                Some(screen) => (ffi::POINT_ACTIVE, screen),
                None => (ffi::POINT_HISTORY, y),
            };
            for y in 1..source.history_rows() + u32::from(rows) {
                if source.joins(at(y - 1), at(y)) {
                    let (tag, row) = at(y - 1);
                    assert!(viewer.row_flag(tag, row, ffi::ROW_DATA_WRAP), "row {y} {cols}x{rows} {case:?}");
                }
            }
        }
    }
}

unsafe extern "C" {
    fn ghostty_kitty_graphics_get(graphics: *mut c_void, data: i32, out: *mut c_void) -> i32;
    fn ghostty_kitty_graphics_image(graphics: *mut c_void, id: u32) -> *const c_void;
    fn ghostty_kitty_graphics_image_get(image: *const c_void, data: i32, out: *mut c_void) -> i32;
    fn ghostty_kitty_graphics_placement_iterator_new(alloc: *const c_void, out: *mut *mut c_void) -> i32;
    fn ghostty_kitty_graphics_placement_iterator_free(iterator: *mut c_void);
    fn ghostty_kitty_graphics_placement_next(iterator: *mut c_void) -> bool;
}

fn graphics(t: &Terminal) -> *mut c_void {
    let mut graphics = ptr::null_mut::<c_void>();
    assert_eq!(unsafe { ffi::ghostty_terminal_get(t.raw, 30, (&raw mut graphics).cast()) }, ffi::SUCCESS);
    graphics
}

fn pixels(t: &Terminal, id: u32) -> Option<Vec<u8>> {
    let image = unsafe { ghostty_kitty_graphics_image(graphics(t), id) };
    if image.is_null() {
        return None;
    }
    let (mut data, mut len) = (ptr::null::<u8>(), 0usize);
    assert_eq!(unsafe { ghostty_kitty_graphics_image_get(image, 7, (&raw mut data).cast()) }, ffi::SUCCESS);
    assert_eq!(unsafe { ghostty_kitty_graphics_image_get(image, 8, (&raw mut len).cast()) }, ffi::SUCCESS);
    Some(unsafe { std::slice::from_raw_parts(data, len) }.to_vec())
}

fn placements(t: &Terminal) -> usize {
    let graphics = graphics(t);
    let mut iterator = ptr::null_mut::<c_void>();
    assert_eq!(unsafe { ghostty_kitty_graphics_placement_iterator_new(ptr::null(), &mut iterator) }, ffi::SUCCESS);
    assert_eq!(unsafe { ghostty_kitty_graphics_get(graphics, 1, (&raw mut iterator).cast()) }, ffi::SUCCESS);
    let mut count = 0;
    while unsafe { ghostty_kitty_graphics_placement_next(iterator) } {
        count += 1;
    }
    unsafe { ghostty_kitty_graphics_placement_iterator_free(iterator) };
    count
}

#[test]
fn a_repaint_leaves_no_image_the_viewer_placed_before_it() {
    let live = Terminal::new(40, 6, 1 << 20);
    let mut viewer = Terminal::new(40, 6, 1 << 20);
    viewer.write(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b_Ga=T,f=24,s=1,v=1,c=2,r=1,i=7;/wAA\x1b\\");
    assert_eq!(placements(&viewer), 1, "the image was not placed");
    viewer.write(&live.paint(0));
    assert_eq!(placements(&viewer), 0);
}

fn terminal_with_image_budget(bytes: u64) -> Terminal {
    let t = Terminal::new(40, 6, 0);
    assert_eq!(unsafe { ffi::ghostty_terminal_set(t.raw, 15, (&raw const bytes).cast()) }, ffi::SUCCESS);
    t
}

fn reply(t: &mut Terminal, input: &str) -> String {
    t.write(input.as_bytes());
    String::from_utf8(t.take_responses()).unwrap()
}

#[test]
fn our_ghostty_patch_applies_once_and_keeps_the_other_changes_of_the_tree() {
    let file = "src/terminal/kitty/graphics_exec.zig";
    let vendored = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/ghostty").join(file);
    let tree = std::path::Path::new(env!("OUT_DIR")).join("patch-test");
    let copied = tree.join(file);
    std::fs::create_dir_all(copied.parent().unwrap()).unwrap();
    let source = std::fs::read_to_string(vendored).unwrap() + "// another patch\n";
    std::fs::write(&copied, source).unwrap();

    let ours = include_str!("../kitty-upload.patch");
    patch::apply(&tree, ours);
    let once = std::fs::read_to_string(&copied).unwrap();
    assert_eq!(once.matches("fn checkLoadLimit(").count(), 1);
    assert!(once.ends_with("// another patch\n"));
    patch::apply(&tree, ours);
    assert_eq!(std::fs::read_to_string(&copied).unwrap(), once);
    std::fs::remove_dir_all(tree).unwrap();
}

#[test]
fn a_patch_applies_to_a_tree_whose_path_is_spelled_in_another_case() {
    let folder = std::path::Path::new(env!("OUT_DIR")).join("Patch-Case");
    let file = folder.join("tree/file");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "old\n").unwrap();
    let respelled = folder.with_file_name("patch-case").join("tree");
    if respelled.exists() {
        let patch = "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        patch::apply(&respelled, patch);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_unfinished_image_past_the_storage_budget_is_dropped_before_its_final_chunk() {
    for chunks in [&["AAAA", "AAAA", "AAAA"][..], &["AAAAAAAAAAAA"]] {
        let mut t = terminal_with_image_budget(8);
        let (last, within) = chunks.split_last().unwrap();
        let mut start = "a=T,i=7,f=24,s=1,v=3,";
        for chunk in within {
            assert_eq!(reply(&mut t, &format!("\x1b_G{start}m=1;{chunk}\x1b\\")), "");
            start = "";
        }
        assert_eq!(
            reply(&mut t, &format!("\x1b_G{start}m=1;{last}\x1b\\")),
            "\x1b_Gi=7;ENOMEM: out of memory\x1b\\",
            "{chunks:?}"
        );
        assert_eq!(reply(&mut t, "\x1b_Gm=1;AAAA\x1b\\\x1b_Gm=0;AAAA\x1b\\"), "", "the rest of the dropped upload");
        assert_eq!((pixels(&t, 7), placements(&t)), (None, 0));

        assert_eq!(reply(&mut t, "\x1b_Ga=T,i=8,f=24,s=1,v=2,m=1;/wAA\x1b\\"), "");
        assert_eq!(reply(&mut t, "\x1b_Gm=0;AAD/\x1b\\"), "\x1b_Gi=8;OK\x1b\\");
        assert_eq!((pixels(&t, 8), placements(&t)), (Some(vec![255, 0, 0, 0, 0, 255]), 1));
    }
}

#[test]
fn an_unfinished_frame_past_the_storage_budget_keeps_the_frames_before_it() {
    for chunks in [&["AAAA", "AAAA", "AAAA", "AAAA"][..], &["AAAAAAAAAAAAAAAA"]] {
        let mut t = terminal_with_image_budget(11);
        assert_eq!(reply(&mut t, "\x1b_Ga=T,i=7,f=24,s=1,v=1;/wAA\x1b\\"), "\x1b_Gi=7;OK\x1b\\");
        let (last, within) = chunks.split_last().unwrap();
        let mut start = "i=7,f=24,s=1,v=1,";
        for chunk in within {
            assert_eq!(reply(&mut t, &format!("\x1b_Ga=f,{start}m=1;{chunk}\x1b\\")), "");
            start = "";
        }
        assert_eq!(
            reply(&mut t, &format!("\x1b_Ga=f,{start}m=1;{last}\x1b\\")),
            "\x1b_Gi=7;ENOMEM: out of memory\x1b\\",
            "{chunks:?}"
        );
        t.write(b"\x1b_Ga=f,m=1;AAAA\x1b\\\x1b_Ga=f,m=0;AAAA\x1b\\");
        t.take_responses();
        assert_eq!((pixels(&t, 7), placements(&t)), (Some(vec![255, 0, 0]), 1));

        assert_eq!(reply(&mut t, "\x1b_Ga=f,i=7,f=24,s=1,v=1,m=1;AAD/\x1b\\"), "");
        assert_eq!(reply(&mut t, "\x1b_Ga=f,m=0;\x1b\\"), "\x1b_Gi=7,r=2;OK\x1b\\");
        reply(&mut t, "\x1b_Ga=a,i=7,c=2\x1b\\");
        assert_eq!((pixels(&t, 7), placements(&t)), (Some(vec![0, 0, 255, 255]), 1));
    }
}

#[test]
fn a_mark_reads_from_its_row_and_says_when_it_scrolled_out_or_sits_on_the_other_screen() {
    let mut t = Terminal::new(20, 4, 1 << 20);
    t.write(b"before\r\n> ");
    let mark = t.mark_cursor_row().unwrap();
    t.write(b"task\r\nworking on it, a line that wraps past twenty\r\ndone\r\n");
    assert_eq!(
        t.text_from(t.mark_at(&mark)),
        ("> task\nworking on it, a line that wraps past twenty\ndone".into(), false)
    );

    t.write(b"\x1b[?1049h");
    assert_eq!(t.mark_at(&mark), MarkAt::Aside);
    t.write(b"\x1b[Hfull screen");
    assert_eq!(t.text_from(MarkAt::Aside), ("full screen".into(), true), "the screen showing, some missing");
    t.write(b"\x1b[4;1H> ");
    let prompt = t.mark_cursor_row().unwrap();
    t.write(b"\x1b[2;1Hanswer");
    assert_eq!(t.text_from(t.mark_at(&prompt)), ("full screen\nanswer\n\n>".into(), true), "redrawn above its mark");
    t.write(b"\x1b[?1049l");
    assert_eq!(t.mark_at(&prompt), MarkAt::Aside);

    let mut small = Terminal::new(20, 2, 1 << 16);
    small.write(b"> ");
    let mark = small.mark_cursor_row().unwrap();
    small.write(&b"line\r\n".repeat(20000));
    assert_eq!(small.mark_at(&mark), MarkAt::Gone);
    let (text, truncated) = small.text_from(MarkAt::Gone);
    assert!(truncated && text.starts_with("line") && !text.contains('>'), "from the oldest row kept: {text}");
}

#[test]
fn the_latest_folder_report_is_kept_as_the_program_sent_it() {
    let mut t = Terminal::new(30, 4, 1 << 20);
    assert_eq!(t.reported_pwd(), None);
    assert!(!t.take_pwd_reported());
    for _ in 0..2 {
        t.write(b"\x1b]7;file://host/a%20b\x07");
        assert!(t.take_pwd_reported(), "the same folder again is a new report");
        assert!(!t.take_pwd_reported());
    }
    assert_eq!(t.reported_pwd().as_deref(), Some("file://host/a%20b"));
    t.write(b"\x1b]7;file://host/c\x1b\\");
    assert_eq!(t.reported_pwd().as_deref(), Some("file://host/c"));
    t.write(b"\x1b]7;\x07");
    assert_eq!(t.reported_pwd(), None, "an empty report clears it");
}
