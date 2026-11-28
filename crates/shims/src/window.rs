//! The title's own window. `CreateWindowExA` makes a real window titled after the region ("Americas"), which nothing
//! draws into: the game's frames go to Leonida's window. Shown, it covered the desktop with a white rectangle, so
//! `ShowWindow` keeps it hidden. Its messages are still pumped by the title as before.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::Shim;
use crate::trace::note;

static NOTED: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
extern "win64" fn show_window(window: *mut c_void, command: i32) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    if !NOTED.swap(true, Ordering::Relaxed) {
        note(format!(
            "ShowWindow({window:p}, {command}) on the title's own window: kept hidden, Leonida's window shows the game"
        ));
    }
    // SAFETY: the title's window handle, hidden instead of shown.
    unsafe { ShowWindow(window, SW_HIDE) }
}

#[cfg(not(windows))]
extern "win64" fn show_window(_window: *mut c_void, _command: i32) -> i32 {
    NOTED.store(true, Ordering::Relaxed);
    note("ShowWindow on the title's own window: kept hidden".to_string());
    0
}

pub fn shims() -> Vec<Shim> {
    vec![Shim {
        dll: "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll",
        name: "ShowWindow",
        address: show_window as *const () as usize,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_window_is_served() {
        assert!(
            shims()
                .iter()
                .any(|s| s.name == "ShowWindow" && s.dll.contains("ntuser-window"))
        );
    }
}
