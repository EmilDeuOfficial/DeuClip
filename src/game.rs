//! Game mode: while a fullscreen app runs on the captured monitor, the engine records
//! with Windows Graphics Capture, which disturbs games less than Desktop Duplication.
//! Outside of that Desktop Duplication stays: it keeps delivering frames on a still
//! screen, Windows Graphics Capture does not.

use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    IsWindowVisible, GWL_STYLE, WS_CAPTION,
};

/// A fullscreen app has to stay this long before the capture is switched over.
const ENTER_AFTER: Duration = Duration::from_secs(5);
/// Kept this long after it is gone, so a short Alt+Tab does not restart the capture.
const LEAVE_AFTER: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct GameMode {
    active: bool,
    /// Set after the game capture failed: stay off until the fullscreen app is gone.
    blocked: bool,
    /// Since when the screen shows the opposite of `active`.
    since: Option<Instant>,
}

impl GameMode {
    pub fn active(&self) -> bool {
        self.active
    }

    /// Feeds the current state of the screen. Returns true when the mode changed.
    pub fn update(&mut self, fullscreen: bool, now: Instant) -> bool {
        if self.blocked {
            self.blocked = fullscreen;
            return false;
        }
        if fullscreen == self.active {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        let wait = if fullscreen { ENTER_AFTER } else { LEAVE_AFTER };
        if now.duration_since(since) < wait {
            return false;
        }
        self.active = fullscreen;
        self.since = None;
        true
    }

    pub fn block(&mut self) {
        self.active = false;
        self.blocked = true;
        self.since = None;
    }
}

/// True if the window reaches over the whole monitor.
fn covers(window: (i32, i32, i32, i32), monitor: (i32, i32, i32, i32)) -> bool {
    window.0 <= monitor.0 && window.1 <= monitor.1 && window.2 >= monitor.2 && window.3 >= monitor.3
}

/// Whether the window in front is a fullscreen app on the monitor (left, top, right, bottom).
/// The desktop, the taskbar, DeuClip itself and maximized windows with a title bar do not count.
pub fn fullscreen_app_on(monitor: (i32, i32, i32, i32)) -> bool {
    unsafe {
        let window: HWND = GetForegroundWindow();
        if window.is_invalid() || !IsWindowVisible(window).as_bool() {
            return false;
        }
        let mut process = 0u32;
        GetWindowThreadProcessId(window, Some(&mut process));
        if process == std::process::id() {
            return false;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(window, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "XamlExplorerHostIslandWindow"
        ) {
            return false;
        }
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let mut r = RECT::default();
        GetWindowRect(window, &mut r).is_ok() && covers((r.left, r.top, r.right, r.bottom), monitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_only_after_the_waiting_time() {
        let mut mode = GameMode::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        assert!(!mode.update(true, at(0)));
        assert!(!mode.update(true, at(4)));
        assert!(mode.update(true, at(5)));
        assert!(mode.active());
        // A short Alt+Tab does not leave the game mode.
        assert!(!mode.update(false, at(10)));
        assert!(!mode.update(true, at(20)));
        assert!(!mode.update(false, at(30)));
        assert!(!mode.update(false, at(59)));
        assert!(mode.update(false, at(60)));
        assert!(!mode.active());
    }

    #[test]
    fn stays_off_after_a_failure_until_the_app_is_gone() {
        let mut mode = GameMode::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        mode.update(true, at(0));
        mode.update(true, at(5));
        mode.block();
        assert!(!mode.active());
        assert!(!mode.update(true, at(60)));
        assert!(!mode.update(true, at(120)));
        assert!(!mode.active());
        mode.update(false, at(121));
        mode.update(true, at(122));
        assert!(mode.update(true, at(127)));
    }

    #[test]
    fn a_window_has_to_cover_the_whole_monitor() {
        let monitor = (0, 0, 1920, 1080);
        assert!(covers((0, 0, 1920, 1080), monitor));
        assert!(covers((-8, -8, 1928, 1088), monitor));
        assert!(!covers((-8, -8, 1928, 1038), monitor));
        assert!(!covers((1920, 0, 3840, 1080), monitor));
    }
}
