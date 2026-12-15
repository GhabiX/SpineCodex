use super::*;
use crate::test_backend::VT100Backend;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Style;

fn draw_live_status(term: &mut crate::custom_terminal::Terminal<VT100Backend>, motion_word: &str) {
    term.draw(|frame| {
        let viewport_top = frame.area().top();
        let buffer = frame.buffer_mut();
        buffer.set_string(0, viewport_top, "live: Emerging task", Style::default());
        buffer.set_string(
            6,
            viewport_top,
            motion_word,
            Style::default().fg(Color::Green),
        );
        buffer.set_string(
            0,
            viewport_top + 2,
            "branch work remains active",
            Style::default(),
        );
    })
    .expect("draw live status");
}

fn all_terminal_rows(
    term: &mut crate::custom_terminal::Terminal<VT100Backend>,
    width: u16,
) -> Vec<String> {
    let max_scrollback = {
        let screen = term.backend_mut().vt100_mut().screen_mut();
        screen.set_scrollback(usize::MAX);
        screen.scrollback()
    };
    let mut rows = Vec::new();

    for offset in (1..=max_scrollback).rev() {
        let screen = term.backend_mut().vt100_mut().screen_mut();
        screen.set_scrollback(offset);
        rows.push(screen.rows(/*start*/ 0, width).next().unwrap_or_default());
    }

    term.backend_mut()
        .vt100_mut()
        .screen_mut()
        .set_scrollback(0);
    rows.extend(term.backend().vt100().screen().rows(0, width));
    rows
}

#[test]
fn mode_requires_a_valid_history_scroll_region() {
    use InsertHistoryMode::FullScreen as Append;
    use InsertHistoryMode::Standard;

    for (requested, effective_top, expected) in [
        (Standard, 0, Append),
        (Standard, 1, Append),
        (Standard, 2, Standard),
        (Append, 2, Append),
    ] {
        assert_eq!(resolve_mode(requested, effective_top), expected);
    }
}

#[test]
fn constrained_history_survives_incremental_live_redraw() {
    let width: u16 = 64;
    let height: u16 = 8;
    let error = "error: /fork is disabled while a task is in progress.";

    for viewport_top in [0, 1] {
        let backend = VT100Backend::with_scrollback(width, height, /*scrollback_len*/ 64);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        term.set_viewport_area(Rect::new(0, viewport_top, width, height - viewport_top));

        draw_live_status(&mut term, "Emerging");
        insert_history_lines(
            &mut term,
            vec![Line::styled(error, Style::default().fg(Color::Red))],
        )
        .expect("insert constrained history");
        draw_live_status(&mut term, "Kindling");

        let visible_rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        let viewport_rows = &visible_rows[usize::from(viewport_top)..];
        let mut expected_viewport = vec![""; usize::from(height - viewport_top)];
        expected_viewport[0] = "live: Kindling task";
        expected_viewport[2] = "branch work remains active";
        assert_eq!(
            viewport_rows
                .iter()
                .map(|row| row.trim_end())
                .collect::<Vec<_>>(),
            expected_viewport,
            "terminal and ratatui buffers diverged at top {viewport_top}",
        );

        let all_rows = all_terminal_rows(&mut term, width);
        assert_eq!(
            all_rows.iter().filter(|row| row.contains(error)).count(),
            1,
            "history must occur exactly once at top {viewport_top}: {all_rows:?}",
        );
    }
}

#[test]
fn partial_viewports_keep_standard_history_insertion() {
    let width: u16 = 32;
    let height: u16 = 8;

    for (initial_top, history_lines) in [
        (0, vec!["first history row", "second history row"]),
        (1, vec!["only history row"]),
    ] {
        let backend = VT100Backend::with_scrollback(width, height, /*scrollback_len*/ 16);
        let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        term.set_viewport_area(Rect::new(0, initial_top, width, 3));

        draw_live_status(&mut term, "Emerging");
        insert_history_lines(
            &mut term,
            history_lines.iter().map(|line| Line::from(*line)).collect(),
        )
        .expect("insert history above a shiftable viewport");
        assert_eq!(term.viewport_area.top(), 2);
        draw_live_status(&mut term, "Kindling");

        let visible_rows: Vec<String> = term.backend().vt100().screen().rows(0, width).collect();
        let mut expected_rows = vec![""; usize::from(height)];
        let history_start = 2 - history_lines.len();
        for (index, line) in history_lines.iter().enumerate() {
            expected_rows[history_start + index] = line;
        }
        expected_rows[2] = "live: Kindling task";
        expected_rows[4] = "branch work remains active";
        assert_eq!(
            visible_rows
                .iter()
                .map(|row| row.trim_end())
                .collect::<Vec<_>>(),
            expected_rows,
            "shiftable viewport diverged from initial top {initial_top}",
        );
    }
}

#[test]
fn terminal_wrapped_row_count_saturates_before_viewport_geometry() {
    let width: u16 = 1;
    let height: u16 = 8;
    let backend = VT100Backend::with_scrollback(width, height, /*scrollback_len*/ 16);
    let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
    term.set_viewport_area(Rect::new(0, 0, width, 3));

    insert_history_lines_with_mode_and_wrap_policy(
        &mut term,
        vec![Line::from("x".repeat(usize::from(u16::MAX) + 1))],
        InsertHistoryMode::Standard,
        HistoryLineWrapPolicy::Terminal,
    )
    .expect("insert oversized terminal-wrapped history");

    assert_eq!(term.viewport_area, Rect::new(0, height - 3, width, 3));
}

#[test]
fn empty_history_is_terminal_state_noop() {
    let width: u16 = 32;
    let height: u16 = 8;
    let backend = VT100Backend::with_scrollback(width, height, /*scrollback_len*/ 16);
    let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
    term.set_viewport_area(Rect::new(0, 0, width, height));
    draw_live_status(&mut term, "Emerging");
    term.set_cursor_position((7, 4))
        .expect("set non-default cursor");

    let rows_before = all_terminal_rows(&mut term, width);
    let viewport_before = term.viewport_area;
    let cursor_before = term.last_known_cursor_pos;
    let parser_cursor_before = term.backend().vt100().screen().cursor_position();
    let scrollback_before = term.backend().vt100().screen().scrollback();

    insert_history_lines(&mut term, Vec::new()).expect("insert empty history");

    assert_eq!(all_terminal_rows(&mut term, width), rows_before);
    assert_eq!(term.viewport_area, viewport_before);
    assert_eq!(term.last_known_cursor_pos, cursor_before);
    assert_eq!(
        term.backend().vt100().screen().cursor_position(),
        parser_cursor_before,
    );
    assert_eq!(
        term.backend().vt100().screen().scrollback(),
        scrollback_before,
    );
}
