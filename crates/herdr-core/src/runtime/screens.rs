//! Where a terminal's screen is saved when it ends, and reading it back.

use super::{Core, Screen, State};
use std::path::PathBuf;

impl Core {
    pub(crate) fn snapshot_path(&self, id: u32) -> PathBuf {
        self.paths.state.join("screens").join(format!("{}.snap", crate::terminals::address(id)))
    }

    /// A live terminal's saved screen, read once: a later loss must not bring back an older one.
    pub(crate) fn take_saved_screen(&self, id: u32) -> Option<Screen> {
        let path = self.snapshot_path(id);
        let bytes = std::fs::read(&path).ok();
        let _ = std::fs::remove_file(&path);
        Screen::restore(&bytes?, self.history_bytes())
    }

    /// The screen text of a live or finished terminal.
    pub fn screen_text(&self, st: &State, id: u32) -> Option<String> {
        self.with_screen(st, id, Screen::plain_text)
    }

    /// `read` on the screen of a live or finished terminal.
    pub fn with_screen<T>(&self, st: &State, id: u32, read: impl FnOnce(&Screen) -> T) -> Option<T> {
        match st.screens.get(&id) {
            Some(screen) => Some(read(screen)),
            None => std::fs::read(self.snapshot_path(id))
                .ok()
                .and_then(|bytes| Screen::restore(&bytes, self.history_bytes()))
                .map(|s| read(&s)),
        }
    }
}
