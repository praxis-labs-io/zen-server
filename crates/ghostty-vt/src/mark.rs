//! Rows marked to read from later, followed as the terminal changes.

use crate::{Terminal, ffi};
use std::ptr;

/// A row followed as its terminal scrolls, prunes and reflows.
pub struct Mark {
    raw: ffi::TrackedGridRef,
    alt: bool,
}

unsafe impl Send for Mark {}

impl Drop for Mark {
    fn drop(&mut self) {
        unsafe { ffi::ghostty_tracked_grid_ref_free(self.raw) }
    }
}

/// Where a mark is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkAt {
    /// A row of the screen with its history, counted from the oldest row kept.
    Row(u32),
    /// Its row left the history, or the screen was reset.
    Gone,
    /// No row to read from: it is on the screen that isn't showing, or on the
    /// alternate screen, whose program redraws any row in place.
    Aside,
}

impl Terminal {
    /// Marks the start of the cursor's row.
    pub fn mark_cursor_row(&self) -> Option<Mark> {
        let mut y = 0u16;
        unsafe { ffi::ghostty_terminal_get(self.raw, ffi::DATA_CURSOR_Y, (&raw mut y).cast()) };
        let point =
            ffi::Point { tag: ffi::POINT_ACTIVE, value: ffi::PointValue { coord: ffi::Coord { x: 0, y: y as u32 } } };
        let mut raw = ptr::null_mut();
        let rc = unsafe { ffi::ghostty_terminal_grid_ref_track(self.raw, point, &mut raw) };
        (rc == ffi::SUCCESS && !raw.is_null()).then(|| Mark { raw, alt: self.alt_screen() })
    }

    pub fn mark_at(&self, mark: &Mark) -> MarkAt {
        if mark.alt || self.alt_screen() {
            return MarkAt::Aside;
        }
        let mut at = ffi::Coord { x: 0, y: 0 };
        match unsafe { ffi::ghostty_tracked_grid_ref_point(mark.raw, ffi::POINT_SCREEN, &mut at) } {
            ffi::SUCCESS => MarkAt::Row(at.y),
            _ => MarkAt::Gone,
        }
    }

    /// The text from `at` to the end, soft wraps joined, and whether some is
    /// missing: `Gone`, or a row past the end, reads from the oldest row kept;
    /// `Aside` reads the screen showing.
    pub fn text_from(&self, at: MarkAt) -> (String, bool) {
        let (cols, rows) = self.size();
        let last = self.history_rows() + rows as u32 - 1;
        let (tag, from, truncated) = match at {
            MarkAt::Row(row) if row <= last => (ffi::POINT_SCREEN, row, false),
            MarkAt::Row(_) | MarkAt::Gone => (ffi::POINT_SCREEN, 0, true),
            MarkAt::Aside => (ffi::POINT_ACTIVE, 0, true),
        };
        let end = if tag == ffi::POINT_ACTIVE { rows as u32 - 1 } else { last };
        let text = match self.select(tag, (0, from), (cols.saturating_sub(1), end)) {
            Some(sel) => String::from_utf8_lossy(&self.format(ffi::FORMAT_PLAIN, Some(&sel), false)).into_owned(),
            None => String::new(),
        };
        (text.trim_end_matches(|c: char| c.is_whitespace()).to_string(), truncated)
    }
}
