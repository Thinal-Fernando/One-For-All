//! Brings the application hosting a Claude Code session to the front on macOS.
use std::process::Command;

pub fn bring_to_front(pid: u32) -> bool {
    let script = format!(
        r#"tell application "System Events" to set frontmost of (first process whose unix id is {pid}) to true"#
    );
    Command::new("osascript")
        .args(["-e", &script])
        .status()
        .is_ok_and(|status| status.success())
}

/// Brings the window showing a session's console to the front. There is
/// no console window on macOS, so this never finds one and the caller
/// falls back to `bring_to_front`, which the pid alone can do.
pub fn bring_console_to_front(_console: u64) -> bool {
    false
}
