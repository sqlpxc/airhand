//! Keep anchors in the terminal grid so they move with the selected output,
//! not with the viewport. Alacritty handles word boundaries and soft wraps.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Point};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::term::{cell::Flags, viewport_to_point};

use super::{Screen, Side};

impl Screen {
    fn grid_point(&self, x: usize, y: usize) -> Point {
        let point = Point::new(
            y.min(self.term.screen_lines() - 1),
            Column(x.min(self.term.columns() - 1)),
        );
        viewport_to_point(self.term.grid().display_offset(), point)
    }

    pub fn start_selection(&mut self, x: usize, y: usize, side: Side, clicks: usize) {
        let kind = match clicks {
            0 | 1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            _ => SelectionType::Lines,
        };
        self.term.selection = Some(Selection::new(kind, self.grid_point(x, y), side));
    }

    pub fn update_selection(&mut self, x: usize, y: usize, side: Side) {
        let point = self.grid_point(x, y);
        if let Some(selection) = &mut self.term.selection {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// Let the UI enable Copy without materializing the selected text every frame.
    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    pub fn history_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Normalize once for both highlighting and copying. Either half of a
    /// wide glyph selects it; padding before a wrapped glyph is not a glyph.
    pub(super) fn selection_range(&self) -> Option<SelectionRange> {
        let mut range = self.term.selection.as_ref()?.to_range(&self.term)?;
        let grid = self.term.grid();
        if grid[range.start].flags.contains(Flags::WIDE_CHAR_SPACER) {
            range.start.column.0 = range.start.column.0.checked_sub(1)?;
        }
        let end = grid[range.end].flags;
        if end.contains(Flags::WIDE_CHAR) && range.end.column < self.term.last_column() {
            range.end.column += 1;
        } else if end.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            range.end.column.0 = range.end.column.0.checked_sub(1)?;
        }
        (range.start <= range.end).then_some(range)
    }

    pub fn selection_text(&self) -> Option<String> {
        let range = self.selection_range()?;
        let mut text = self.term.bounds_to_string(range.start, range.end);
        if self.term.selection.as_ref()?.ty == SelectionType::Lines {
            text.push('\n');
        }
        (!text.is_empty()).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Scroll};

    #[test]
    fn either_half_of_a_wide_character_selects_both_cells_in_both_directions() {
        let mut screen = Screen::new(16, 2);
        screen.update("a中e\u{301}🙂b");
        for (x, glyph, first) in [(1, "中", 1), (2, "中", 1), (4, "🙂", 4), (5, "🙂", 4)] {
            screen.start_selection(x, 0, Side::Left, 1);
            assert_eq!(screen.selection_text(), None);
            screen.update_selection(x, 0, Side::Right);
            assert_eq!(screen.selection_text().as_deref(), Some(glyph));
            assert_eq!(screen.display(true).selection(0), Some(first..first + 2));
        }
        screen.start_selection(4, 0, Side::Right, 1);
        screen.update_selection(2, 0, Side::Left);
        assert_eq!(screen.selection_text().as_deref(), Some("中e\u{301}🙂"));
        assert_eq!(screen.display(true).selection(0), Some(1..6));
        screen.clear_selection();
        assert_eq!(screen.selection_text(), None);
        assert_eq!(screen.action(Action::Copy), "a中e\u{301}🙂b");
    }

    #[test]
    fn selection_tracks_history_and_distinguishes_soft_wrap_from_newline() {
        let mut screen = Screen::new(5, 3);
        screen.update("abcd中文\r\n123\r\nlast");
        screen.scroll_history(Scroll::Top);
        screen.start_selection(1, 0, Side::Left, 1);
        screen.update_selection(4, 0, Side::Right);
        assert_eq!(screen.selection_text().as_deref(), Some("bcd"));
        screen.update_selection(1, 2, Side::Right);
        assert_eq!(screen.selection_text().as_deref(), Some("bcd中文\n12"));
        let frame = screen.display(true);
        assert_eq!(frame.selection(0), Some(1..5));
        assert_eq!(frame.selection(1), Some(0..5));
        assert_eq!(frame.selection(2), Some(0..2));
        screen.scroll_history(Scroll::Bottom);
        screen.update("\r\nmore");
        assert_eq!(screen.selection_text().as_deref(), Some("bcd中文\n12"));
        assert_eq!(screen.display(true).selection(0), Some(0..2));
        screen.action(Action::Resize { cols: 10, rows: 2 });
        assert_eq!(screen.selection_text(), None);
    }

    #[test]
    fn word_and_line_selection_and_replacing_the_screen() {
        let mut screen = Screen::new(12, 2);
        screen.update("one two");
        screen.start_selection(5, 0, Side::Right, 2);
        assert_eq!(screen.selection_text().as_deref(), Some("two"));
        screen.start_selection(0, 0, Side::Left, 3);
        assert_eq!(screen.selection_text().as_deref(), Some("one two\n"));
        screen.update("\x1b[?1049h");
        assert_eq!(screen.selection_text(), None);
    }
}
