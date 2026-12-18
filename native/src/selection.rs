//! Screen-buffer mouse selection, multi-click expansion, text extraction, and toast overlay.
//!
//! Because `TerminalGuard` enables mouse capture for wheel scrolling, the
//! terminal emulator does not perform native drag-selection. This module lets
//! users drag-select directly inside the TUI, double-click a token/path/id,
//! triple-click a line, and copy automatically without trailing padding spaces.

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::render::theme;
use crate::text;

/// Maximum interval between clicks to count as a double- or triple-click.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// One terminal cell coordinate `(col, row)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pos {
    pub col: u16,
    pub row: u16,
}

impl Ord for Pos {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.row, self.col).cmp(&(other.row, other.col))
    }
}

impl PartialOrd for Pos {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Interactive selection + transient bottom-right toast state owned by `app`.
#[derive(Debug, Default)]
pub struct SelectionState {
    anchor: Option<Pos>,
    head: Option<Pos>,
    dragging: bool,
    active: bool,
    last_click: Option<(Instant, Pos, u8)>,
    toast: Option<(String, Instant)>,
}

impl SelectionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a visual selection highlight is currently active.
    pub fn is_active(&self) -> bool {
        self.active && self.anchor.is_some() && self.head.is_some()
    }

    /// Normalized `(start, end)` selection range in reading order.
    pub fn range(&self) -> Option<(Pos, Pos)> {
        if !self.is_active() {
            return None;
        }
        let a = self.anchor?;
        let b = self.head?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    /// Clear any active or in-progress selection. Returns `true` if something visible cleared.
    pub fn clear(&mut self) -> bool {
        let was_visible = self.is_active();
        self.anchor = None;
        self.head = None;
        self.dragging = false;
        self.active = false;
        was_visible
    }

    /// Set a transient toast message shown right-aligned on the bottom row.
    pub fn set_toast(&mut self, text: String, now: Instant, ttl: Duration) {
        self.toast = Some((text, now + ttl));
    }

    /// Expire the toast when its deadline passes. Returns `true` if cleared.
    pub fn tick_toast(&mut self, now: Instant) -> bool {
        match &self.toast {
            Some((_, expires_at)) if now >= *expires_at => {
                self.toast = None;
                true
            }
            _ => false,
        }
    }

    /// Handle left mouse button press.
    ///
    /// Double-clicks select the enclosing word/path/id and triple-clicks select
    /// the trimmed line, returning the extracted text immediately so the caller
    /// can copy it to the clipboard.
    pub fn on_mouse_down(
        &mut self,
        col: u16,
        row: u16,
        now: Instant,
        buffer: Option<&Buffer>,
    ) -> Option<String> {
        let pos = Pos { col, row };
        let clicks = match self.last_click {
            Some((prev_at, prev_pos, prev_count))
                if now.saturating_duration_since(prev_at) <= MULTI_CLICK_WINDOW
                    && prev_pos.row == row
                    && prev_pos.col.abs_diff(col) <= 1 =>
            {
                if prev_count >= 3 {
                    1
                } else {
                    prev_count + 1
                }
            }
            _ => 1,
        };
        self.last_click = Some((now, pos, clicks));

        if clicks == 2 {
            self.dragging = false;
            if let Some(buf) = buffer {
                if let Some((start, end)) = word_bounds(buf, col, row) {
                    self.anchor = Some(start);
                    self.head = Some(end);
                    self.active = true;
                    let text = extract_text(buf, start, end);
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
            self.clear();
            return None;
        }

        if clicks == 3 {
            self.dragging = false;
            if let Some(buf) = buffer {
                if let Some((start, end)) = line_bounds(buf, row) {
                    self.anchor = Some(start);
                    self.head = Some(end);
                    self.active = true;
                    let text = extract_text(buf, start, end);
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
            self.clear();
            return None;
        }

        self.anchor = Some(pos);
        self.head = Some(pos);
        self.dragging = true;
        self.active = false;
        None
    }

    /// Handle left mouse drag. Returns `true` if the visual selection changed.
    pub fn on_mouse_drag(&mut self, col: u16, row: u16) -> bool {
        if !self.dragging {
            return false;
        }
        let next = Pos { col, row };
        if self.head == Some(next) {
            return false;
        }
        self.head = Some(next);
        self.active = self.anchor != self.head;
        true
    }

    /// Handle left mouse release. Returns extracted text if a non-empty drag settled.
    pub fn on_mouse_up(
        &mut self,
        col: u16,
        row: u16,
        buffer: Option<&Buffer>,
    ) -> Option<String> {
        if !self.dragging {
            return None;
        }
        self.dragging = false;
        let next = Pos { col, row };
        self.head = Some(next);
        if self.anchor == self.head {
            self.clear();
            return None;
        }
        self.active = true;
        let (start, end) = self.range()?;
        let extracted = buffer.map(|buf| extract_text(buf, start, end))?;
        if extracted.is_empty() {
            self.clear();
            return None;
        }
        Some(extracted)
    }

    /// Paint the active selection highlight onto `buffer`.
    pub fn apply_highlight(&self, buffer: &mut Buffer) {
        let Some((start, end)) = self.range() else {
            return;
        };
        let area = buffer.area;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let max_x = area.right().saturating_sub(1);
        let max_y = area.bottom().saturating_sub(1);
        let y0 = start.row.clamp(area.top(), max_y);
        let y1 = end.row.clamp(area.top(), max_y);
        if y0 > y1 {
            return;
        }
        for y in y0..=y1 {
            let raw_start = if y == start.row {
                start.col.max(area.left())
            } else {
                area.left()
            };
            let raw_end = if y == end.row {
                end.col.min(max_x)
            } else {
                max_x
            };
            if raw_start > raw_end {
                continue;
            }
            let x0 = snap_wide_start(buffer, raw_start, y);
            let mut x1 = raw_end;
            let lead_x = snap_wide_start(buffer, raw_end, y);
            let w = cell_width(buffer, lead_x, y);
            if w > 1 {
                x1 = lead_x.saturating_add(w - 1).min(max_x);
            }
            for x in x0..=x1 {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    cell.set_style(theme::selection());
                }
            }
        }
    }

    /// Paint the transient toast (if active) right-aligned on the bottom row.
    pub fn apply_toast(&self, buffer: &mut Buffer) {
        let Some((msg, _)) = &self.toast else {
            return;
        };
        let area = buffer.area;
        if area.height == 0 || area.width < 4 {
            return;
        }
        let label = format!(" {msg} ");
        let shown = text::truncate_to_width(&label, usize::from(area.width));
        let width = u16::try_from(text::display_width(&shown)).unwrap_or(area.width);
        if width == 0 {
            return;
        }
        let y = area.bottom().saturating_sub(1);
        let start_x = area.right().saturating_sub(width);

        // If `start_x` cuts through the right half of a wide glyph, blank its
        // left half so no broken character glyph remains on the screen.
        if start_x > area.left() && cell_width(buffer, start_x - 1, y) > 1 {
            if let Some(cell) = buffer.cell_mut((start_x - 1, y)) {
                cell.set_symbol(" ");
            }
        }

        let mut x = start_x;
        for grapheme in shown.graphemes(true) {
            if x >= area.right() {
                break;
            }
            let w = u16::try_from(UnicodeWidthStr::width(grapheme))
                .unwrap_or(1)
                .max(1);
            if x + w > area.right() {
                break;
            }
            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_symbol(grapheme);
                cell.set_style(theme::toast());
            }
            for extra in 1..w {
                if let Some(cell) = buffer.cell_mut((x + extra, y)) {
                    cell.set_symbol("");
                    cell.set_style(theme::toast());
                }
            }
            x = x.saturating_add(w);
        }
    }
}

fn cell_width(buffer: &Buffer, x: u16, y: u16) -> u16 {
    buffer
        .cell((x, y))
        .map(|cell| u16::try_from(UnicodeWidthStr::width(cell.symbol())).unwrap_or(1))
        .unwrap_or(1)
        .max(1)
}

fn snap_wide_start(buffer: &Buffer, col: u16, row: u16) -> u16 {
    if col > buffer.area.left() && cell_width(buffer, col - 1, row) > 1 {
        col - 1
    } else {
        col
    }
}

/// Extract text from `buffer` across `(start..=end)`, snapping wide glyphs and
/// trimming trailing spaces per line so background-padded blocks stay clean.
pub fn extract_text(buffer: &Buffer, start: Pos, end: Pos) -> String {
    let area = buffer.area;
    if area.width == 0 || area.height == 0 {
        return String::new();
    }
    let (start, end) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    let max_x = area.right().saturating_sub(1);
    let max_y = area.bottom().saturating_sub(1);
    let y0 = start.row.clamp(area.top(), max_y);
    let y1 = end.row.clamp(area.top(), max_y);
    if y0 > y1 {
        return String::new();
    }

    let mut rows = Vec::with_capacity(usize::from(y1 - y0 + 1));
    for y in y0..=y1 {
        let raw_start = if y == start.row {
            start.col.clamp(area.left(), max_x)
        } else {
            area.left()
        };
        let raw_end = if y == end.row {
            end.col.clamp(area.left(), max_x)
        } else {
            max_x
        };
        if raw_start > raw_end {
            rows.push(String::new());
            continue;
        }
        let mut x = snap_wide_start(buffer, raw_start, y);
        let mut line = String::new();
        while x <= raw_end {
            let symbol = buffer
                .cell((x, y))
                .map(|cell| cell.symbol())
                .unwrap_or(" ");
            let w = u16::try_from(UnicodeWidthStr::width(symbol))
                .unwrap_or(1)
                .max(1);
            line.push_str(symbol);
            x = x.saturating_add(w);
        }
        rows.push(line.trim_end_matches(' ').to_string());
    }
    rows.join("\n")
}

fn row_cells(buffer: &Buffer, row: u16) -> Vec<(u16, u16, &str)> {
    let area = buffer.area;
    let mut out = Vec::new();
    if row < area.top() || row >= area.bottom() {
        return out;
    }
    let mut x = area.left();
    while x < area.right() {
        let symbol = buffer
            .cell((x, row))
            .map(|cell| cell.symbol())
            .unwrap_or(" ");
        let w = u16::try_from(UnicodeWidthStr::width(symbol))
            .unwrap_or(1)
            .max(1);
        let end = x.saturating_add(w - 1).min(area.right() - 1);
        out.push((x, end, symbol));
        x = x.saturating_add(w);
    }
    out
}

fn is_token_symbol(symbol: &str) -> bool {
    let Some(ch) = symbol.chars().next() else {
        return false;
    };
    ch.is_alphanumeric()
        || matches!(
            ch,
            '_' | '-' | '.' | '/' | ':' | '~' | '@' | '+' | '?' | '=' | '&' | '%' | '#'
        )
}

fn word_bounds(buffer: &Buffer, col: u16, row: u16) -> Option<(Pos, Pos)> {
    let cells = row_cells(buffer, row);
    let idx = cells.iter().position(|(s, e, _)| col >= *s && col <= *e)?;
    let (_, _, clicked) = cells[idx];
    if clicked.trim().is_empty() {
        return None;
    }
    if !is_token_symbol(clicked) {
        let (s, e, _) = cells[idx];
        return Some((Pos { col: s, row }, Pos { col: e, row }));
    }
    let mut left = idx;
    while left > 0 && is_token_symbol(cells[left - 1].2) {
        left -= 1;
    }
    let mut right = idx;
    while right + 1 < cells.len() && is_token_symbol(cells[right + 1].2) {
        right += 1;
    }
    Some((
        Pos {
            col: cells[left].0,
            row,
        },
        Pos {
            col: cells[right].1,
            row,
        },
    ))
}

fn line_bounds(buffer: &Buffer, row: u16) -> Option<(Pos, Pos)> {
    let cells = row_cells(buffer, row);
    let first = cells.iter().position(|(_, _, sym)| !sym.trim().is_empty())?;
    let last = cells.iter().rposition(|(_, _, sym)| !sym.trim().is_empty())?;
    Some((
        Pos {
            col: cells[first].0,
            row,
        },
        Pos {
            col: cells[last].1,
            row,
        },
    ))
}

#[allow(dead_code)]
fn _area_contains(area: Rect, col: u16, row: u16) -> bool {
    col >= area.left() && col < area.right() && row >= area.top() && row < area.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn buffer_from_lines(lines: &[&str], width: u16) -> Buffer {
        let height = u16::try_from(lines.len()).unwrap();
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        for (row, line) in lines.iter().enumerate() {
            buf.set_string(0, row as u16, line, Style::default());
        }
        buf
    }

    #[test]
    fn drag_selects_and_trims_trailing_padding_spaces() {
        // Simulates a user block padded with trailing spaces across 20 columns.
        let buf = buffer_from_lines(&["› hello world       ", "  second line       "], 20);
        let mut sel = SelectionState::new();
        let t0 = Instant::now();
        assert_eq!(sel.on_mouse_down(2, 0, t0, Some(&buf)), None);
        assert!(sel.on_mouse_drag(19, 1));
        let copied = sel.on_mouse_up(19, 1, Some(&buf));
        assert_eq!(copied.as_deref(), Some("hello world\n  second line"));
        assert!(sel.is_active());
    }

    #[test]
    fn reverse_drag_extracts_same_reading_order_text() {
        let buf = buffer_from_lines(&["alpha beta", "gamma delta"], 16);
        let mut sel = SelectionState::new();
        let t0 = Instant::now();
        sel.on_mouse_down(4, 1, t0, Some(&buf));
        sel.on_mouse_drag(6, 0);
        let copied = sel.on_mouse_up(6, 0, Some(&buf));
        assert_eq!(copied.as_deref(), Some("beta\ngamma"));
    }

    #[test]
    fn wide_cjk_and_emoji_are_extracted_and_highlighted_whole() {
        let buf = buffer_from_lines(&["A中文😀B"], 12);
        // Columns: A(0), 中(1,2), 文(3,4), 😀(5,6), B(7)
        let mut buf_copy = buf.clone();
        let mut sel = SelectionState::new();
        let t0 = Instant::now();
        // Start on the trailing cell (col 2) of '中', end on leading cell (col 5) of '😀'.
        sel.on_mouse_down(2, 0, t0, Some(&buf_copy));
        sel.on_mouse_drag(5, 0);
        let copied = sel.on_mouse_up(5, 0, Some(&buf_copy));
        assert_eq!(copied.as_deref(), Some("中文😀"));

        sel.apply_highlight(&mut buf_copy);
        for col in 1..=6 {
            assert_eq!(
                buf_copy[(col, 0)].style().bg,
                Some(theme::SELECTION_BG),
                "col {col} must be highlighted"
            );
        }
        assert_ne!(buf_copy[(0, 0)].style().bg, Some(theme::SELECTION_BG));
        assert_ne!(buf_copy[(7, 0)].style().bg, Some(theme::SELECTION_BG));
    }

    #[test]
    fn double_click_selects_full_path_and_session_id() {
        let buf = buffer_from_lines(
            &["  open /Users/example/repo/app.rs (session-12345678)"],
            60,
        );
        let mut sel = SelectionState::new();
        let t0 = Instant::now();
        assert_eq!(sel.on_mouse_down(15, 0, t0, Some(&buf)), None);
        sel.on_mouse_up(15, 0, Some(&buf));
        let second = sel.on_mouse_down(15, 0, t0 + Duration::from_millis(120), Some(&buf));
        assert_eq!(second.as_deref(), Some("/Users/example/repo/app.rs"));

        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(sel.on_mouse_down(40, 0, t1, Some(&buf)), None);
        sel.on_mouse_up(40, 0, Some(&buf));
        let id = sel.on_mouse_down(40, 0, t1 + Duration::from_millis(100), Some(&buf));
        assert_eq!(id.as_deref(), Some("session-12345678"));
    }

    #[test]
    fn triple_click_selects_trimmed_line() {
        let buf = buffer_from_lines(&["  • hello world     "], 20);
        let mut sel = SelectionState::new();
        let t0 = Instant::now();
        assert_eq!(sel.on_mouse_down(5, 0, t0, Some(&buf)), None);
        sel.on_mouse_up(5, 0, Some(&buf));
        assert!(sel
            .on_mouse_down(5, 0, t0 + Duration::from_millis(100), Some(&buf))
            .is_some());
        let triple = sel.on_mouse_down(5, 0, t0 + Duration::from_millis(200), Some(&buf));
        assert_eq!(triple.as_deref(), Some("• hello world"));
    }

    #[test]
    fn toast_paints_right_aligned_and_clears_on_expiry() {
        let mut buf = buffer_from_lines(&["first row", "Enter to send"], 30);
        let mut sel = SelectionState::new();
        let now = Instant::now();
        sel.set_toast("✓ 已复制 5 字".to_string(), now, Duration::from_secs(2));
        sel.apply_toast(&mut buf);

        let bottom = extract_text(&buf, Pos { col: 0, row: 1 }, Pos { col: 29, row: 1 });
        assert!(bottom.ends_with("✓ 已复制 5 字"), "got: {bottom:?}");
        assert!(!sel.tick_toast(now + Duration::from_secs(1)));
        assert!(sel.tick_toast(now + Duration::from_secs(3)));
    }
}
