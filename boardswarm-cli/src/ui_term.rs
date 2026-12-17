use ratatui::{
    Terminal,
    backend::{Backend, ClearType},
    buffer::CellDiffOption,
    layout::{Position, Rect, Size},
    style::{Color, Modifier, Style},
    text::Span,
    widgets::Widget,
};

/// What the console widget painted in the previous frame, which decides what
/// has to be erased from the host terminal for the next one.
#[derive(Debug, Default)]
pub struct UiTermState {
    // Per row, the column past the last cell painted in the previous frame.
    painted_cols: Vec<u16>,
    // Where rows that hold less than in the previous frame start, so the rest
    // of the line can be erased on the host terminal.
    erase_from: Vec<Position>,
}

pub struct UiTerm<'a> {
    screen: &'a vt100::Screen,
    state: &'a mut UiTermState,
}

impl<'a> UiTerm<'a> {
    pub fn new(screen: &'a vt100::Screen, state: &'a mut UiTermState) -> Self {
        UiTerm { screen, state }
    }
}

impl Widget for UiTerm<'_> {
    fn render(self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let screen = self.screen;
        let state = self.state;
        // New rows start with no painted columns. The screen is cleared before
        // the first frame, so there is no pre-existing content to erase.
        state.painted_cols.resize(area.height as usize, 0);
        state.erase_from.clear();

        for row in 0..area.height {
            // Column past the last cell that has content on this row; a wide
            // character also covers the column after it.
            let mut content_end = 0;
            for col in 0..area.width {
                if let Some(cell) = screen.cell(row, col).filter(|c| c.has_contents()) {
                    let width = if cell.is_wide() { 2 } else { 1 };
                    content_end = (col + width).min(area.width);
                }
            }

            for col in 0..area.width {
                let to_cell = &mut buf[(area.x + col, area.y + row)];
                if col < content_end {
                    if let Some(cell) = screen.cell(row, col).filter(|c| c.has_contents()) {
                        let mut mods = Modifier::empty();
                        mods.set(Modifier::BOLD, cell.bold());
                        mods.set(Modifier::ITALIC, cell.italic());
                        mods.set(Modifier::REVERSED, cell.inverse());
                        mods.set(Modifier::UNDERLINED, cell.underline());

                        let style = Style {
                            fg: conv_color(cell.fgcolor()),
                            bg: conv_color(cell.bgcolor()),
                            underline_color: None,
                            add_modifier: mods,
                            sub_modifier: Modifier::empty(),
                        };
                        to_cell.set_style(style);
                        to_cell.set_symbol(cell.contents());
                    } else {
                        // Blank cell in the middle of a line.
                        to_cell.set_char(' ');
                    }
                } else {
                    // Trailing cell: never paint it, so copied lines carry no
                    // trailing spaces. Anything left there from a longer line
                    // is erased on the host terminal instead, see draw().
                    to_cell.set_diff_option(CellDiffOption::Skip);
                }
            }

            // The width painted last frame can exceed the area after a resize,
            // in which case a full row has nothing left to erase.
            if content_end < state.painted_cols[row as usize] && content_end < area.width {
                state
                    .erase_from
                    .push(Position::new(area.x + content_end, area.y + row));
            }
            state.painted_cols[row as usize] = content_end;
        }

        let scrollback = screen.scrollback();
        if scrollback > 0 {
            let str = format!(" -{} ", scrollback);
            let width = str.len() as u16;
            let span = Span::styled(str, Style::reset().bg(Color::LightYellow).fg(Color::Black));
            let x = area.x + area.width - width;
            let y = area.y;
            // The overlay lands on trailing cells that were just marked as
            // skipped, and the top row may be erased up to the end of the line
            // before this frame is drawn, so always paint it rather than only
            // when it differs from the previous frame.
            for col in x..x + width {
                buf[(col, y)].set_diff_option(CellDiffOption::AlwaysUpdate);
            }
            buf.set_span(x, y, &span, width);
            // The overlay paints up to the end of the top row; erase it once
            // scrollback returns to zero.
            state.painted_cols[0] = area.width;
        }
    }
}

/// Draw the console screen onto the terminal, in an area of at most `size`
/// in the top left corner.
///
/// The widget never paints cells past the end of a row's content, so when a
/// row holds less than in the previous frame the rest of it is erased to the
/// end of the line instead of being overwritten with spaces. That happens
/// before the frame is flushed, so the cells drawn by it aren't affected.
/// Nothing else is drawn to the right of the console, so erasing to the end
/// of the line only ever touches cells that are meant to be blank.
pub fn draw<B: Backend>(
    tui: &mut Terminal<B>,
    screen: &vt100::Screen,
    size: Size,
    state: &mut UiTermState,
) -> Result<(), B::Error> {
    // Same as Terminal::draw(), which can't erase anything between rendering
    // and flushing a frame.
    tui.autoresize()?;

    let mut frame = tui.get_frame();
    let area = frame.area();
    let term_area = Rect::new(
        0,
        0,
        size.width.min(area.width),
        size.height.min(area.height),
    );
    frame.render_widget(UiTerm::new(screen, state), term_area);

    let cursor = (!screen.hide_cursor() && screen.scrollback() == 0).then(|| {
        let (row, col) = screen.cursor_position();
        Position::new(col + term_area.x, row + term_area.y)
    });

    let backend = tui.backend_mut();
    for &position in &state.erase_from {
        backend.set_cursor_position(position)?;
        backend.clear_region(ClearType::UntilNewLine)?;
    }

    tui.apply_buffer_with_cursor(cursor)?;
    Ok(())
}

fn conv_color(color: vt100::Color) -> Option<ratatui::style::Color> {
    match color {
        vt100::Color::Default => None,
        vt100::Color::Idx(index) => Some(ratatui::style::Color::Indexed(index)),
        vt100::Color::Rgb(r, g, b) => Some(ratatui::style::Color::Rgb(r, g, b)),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use ratatui::{backend::TestBackend, buffer::Buffer};

    fn render(parser: &vt100::Parser, state: &mut UiTermState) -> Buffer {
        let area = Rect::new(0, 0, parser.screen().size().1, parser.screen().size().0);
        let mut buf = Buffer::empty(area);
        UiTerm::new(parser.screen(), state).render(area, &mut buf);
        buf
    }

    fn is_skipped(cell: &ratatui::buffer::Cell) -> bool {
        cell.diff_option == CellDiffOption::Skip
    }

    // Draw the parser's screen onto a test terminal of the same size and
    // return what the terminal shows afterwards.
    fn draw_lines(
        tui: &mut Terminal<TestBackend>,
        parser: &vt100::Parser,
        state: &mut UiTermState,
    ) -> Vec<String> {
        let (rows, cols) = parser.screen().size();
        draw(tui, parser.screen(), Size::new(cols, rows), state).unwrap();
        let buf = tui.backend().buffer();
        (0..rows)
            .map(|y| (0..cols).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn trailing_cells_are_skipped() {
        let mut parser = vt100::Parser::new(2, 20, 0);
        parser.process(b"hello");

        let mut state = UiTermState::default();
        let buf = render(&parser, &mut state);

        // The cells holding "hello" are painted.
        for col in 0..5 {
            assert!(!is_skipped(&buf[(col, 0)]), "col {col} should be painted");
        }
        // Everything past the content on both rows is left untouched so copied
        // lines carry no trailing whitespace.
        for col in 5..20 {
            assert!(is_skipped(&buf[(col, 0)]), "col {col} should be skipped");
        }
        for col in 0..20 {
            assert!(
                is_skipped(&buf[(col, 1)]),
                "empty row col {col} should be skipped"
            );
        }
        assert!(state.erase_from.is_empty());
    }

    #[test]
    fn trailing_wide_character_is_painted() {
        let mut parser = vt100::Parser::new(1, 20, 0);
        parser.process("a\u{754c}".as_bytes());

        let mut state = UiTermState::default();
        let buf = render(&parser, &mut state);

        // The wide character covers columns 1 and 2, so erasing a shorter line
        // later must start after both of them.
        assert_eq!(buf[(1, 0)].symbol(), "\u{754c}");
        assert!(!is_skipped(&buf[(2, 0)]));
        assert!(is_skipped(&buf[(3, 0)]));
        assert_eq!(state.painted_cols, [3]);
    }

    #[test]
    fn shrinking_line_is_erased_rather_than_overwritten() {
        let mut parser = vt100::Parser::new(1, 20, 0);
        parser.process(b"hello world");

        let mut state = UiTermState::default();
        render(&parser, &mut state);

        // Redraw the line as something shorter.
        parser.process(b"\r\x1b[Khi");
        let buf = render(&parser, &mut state);

        assert_eq!(buf[(0, 0)].symbol(), "h");
        assert_eq!(buf[(1, 0)].symbol(), "i");
        // Cells that previously held "llo world" aren't overwritten with
        // spaces; the rest of the line is erased instead.
        for col in 2..20 {
            assert!(is_skipped(&buf[(col, 0)]), "col {col} should be skipped");
        }
        assert_eq!(state.erase_from, [Position::new(2, 0)]);

        // Nothing is erased again once the line stays the same.
        render(&parser, &mut state);
        assert!(state.erase_from.is_empty());
    }

    #[test]
    fn shrinking_line_leaves_no_stale_cells() {
        let mut parser = vt100::Parser::new(2, 20, 0);
        parser.process(b"hello world\r\nsecond line");

        let mut tui = Terminal::new(TestBackend::new(20, 2)).unwrap();
        let mut state = UiTermState::default();
        draw_lines(&mut tui, &parser, &mut state);

        parser.process(b"\x1b[1;1H\x1b[Khi");
        assert_eq!(
            draw_lines(&mut tui, &parser, &mut state),
            ["hi                  ", "second line         "]
        );

        // Growing the line again redraws the cells that were erased.
        parser.process(b"\x1b[1;1H\x1b[Khello world");
        assert_eq!(
            draw_lines(&mut tui, &parser, &mut state),
            ["hello world         ", "second line         "]
        );
    }

    #[test]
    fn scrollback_indicator_is_drawn_over_skipped_cells() {
        let mut parser = vt100::Parser::new(2, 20, 10);
        parser.process(b"hi\r\nthere\r\nmore");

        let mut state = UiTermState::default();
        let previous = render(&parser, &mut state);

        // Scroll back so the indicator is drawn at the end of a short top row,
        // over cells that would otherwise be left untouched.
        parser.screen_mut().set_scrollback(1);
        let buf = render(&parser, &mut state);

        let indicator = " -1 ";
        let x = 20 - indicator.len() as u16;
        for (i, c) in indicator.chars().enumerate() {
            let cell = &buf[(x + i as u16, 0)];
            assert!(!is_skipped(cell), "indicator col {i} should be painted");
            assert_eq!(cell.symbol(), c.to_string());
        }
        // The indicator actually reaches the terminal on this frame.
        let updated: String = previous
            .diff(&buf)
            .into_iter()
            .filter(|(_, y, _)| *y == 0)
            .map(|(_, _, cell)| cell.symbol().to_string())
            .collect();
        assert!(
            updated.ends_with(indicator),
            "updates on row 0: {updated:?}"
        );
    }

    #[test]
    fn leaving_scrollback_does_not_pad_the_top_row() {
        let mut parser = vt100::Parser::new(2, 20, 10);
        parser.process(b"hi\r\nthere\r\nmore");

        let mut state = UiTermState::default();
        parser.screen_mut().set_scrollback(1);
        render(&parser, &mut state);

        parser.screen_mut().set_scrollback(0);
        let buf = render(&parser, &mut state);
        // The top row isn't padded with spaces up to where the indicator was;
        // the rest of the line is erased instead.
        for col in 5..20 {
            assert!(is_skipped(&buf[(col, 0)]), "col {col} should be skipped");
        }
        // The bottom row also went from "there" to "more".
        assert_eq!(state.erase_from, [Position::new(5, 0), Position::new(4, 1)]);
    }

    #[test]
    fn leaving_scrollback_erases_the_indicator() {
        let mut parser = vt100::Parser::new(2, 20, 10);
        parser.process(b"hi\r\nthere\r\nmore");

        let mut tui = Terminal::new(TestBackend::new(20, 2)).unwrap();
        let mut state = UiTermState::default();
        draw_lines(&mut tui, &parser, &mut state);

        parser.screen_mut().set_scrollback(1);
        let scrolled = ["hi               -1 ", "there               "];
        assert_eq!(draw_lines(&mut tui, &parser, &mut state), scrolled);
        // Staying in scrollback erases the top row up to the end of the line
        // again, which must not take the indicator with it.
        assert_eq!(draw_lines(&mut tui, &parser, &mut state), scrolled);

        parser.screen_mut().set_scrollback(0);
        assert_eq!(
            draw_lines(&mut tui, &parser, &mut state),
            ["there               ", "more                "]
        );
    }
}
