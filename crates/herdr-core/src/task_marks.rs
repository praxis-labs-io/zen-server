//! Where each terminal's last task or message went in, for `terminal.read` with `since: task`.

use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use ghostty_vt::{Mark, MarkAt};

pub enum TaskMark {
    Live(Mark),
    /// Where the mark was when the program ended, on the screen saved then.
    Ended(MarkAt),
}

/// Marks the cursor's row as where `id`'s latest task or message starts.
pub fn mark(st: &mut State, id: u32) {
    if let Some(mark) = st.screens.get(&id).and_then(|s| s.mark_cursor_row()) {
        st.task_marks.insert(id, TaskMark::Live(mark));
    }
}

/// Fixes a live mark's place before its terminal's screen is saved and dropped.
pub fn settle(st: &mut State, id: u32) {
    if let (Some(TaskMark::Live(mark)), Some(screen)) = (st.task_marks.get(&id), st.screens.get(&id)) {
        let at = screen.mark_at(mark);
        st.task_marks.insert(id, TaskMark::Ended(at));
    }
}

impl Core {
    /// The text from `id`'s last task or message to the end, and whether its start is missing.
    pub fn read_since_task(&self, st: &State, id: u32) -> Result<(String, bool), RpcError> {
        let address = crate::terminals::address(id);
        let mark = st.task_marks.get(&id).ok_or_else(|| {
            RpcError::new(
                "no_task",
                format!("{address} has had no task or message sent since this core started"),
                crate::hints::Hint::ReadWithoutSince(&address).say(),
            )
        })?;
        let unreadable = || RpcError::new("unavailable", format!("{address} has no screen to read"), "try again");
        self.with_screen(st, id, |screen| {
            let at = match mark {
                TaskMark::Live(mark) => screen.mark_at(mark),
                TaskMark::Ended(at) => *at,
            };
            screen.text_from(at)
        })
        .ok_or_else(unreadable)
    }
}
