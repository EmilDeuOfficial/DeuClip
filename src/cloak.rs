//! Keeps the main window off the screen during a hidden start.
//!
//! eframe always shows its window after the first frame, even if it was created
//! hidden. It is hidden again right away, but while Windows is still logging in
//! that can take long: the user sees a white window that cannot be closed.
//! A cloaked window is never drawn on screen and has no taskbar button.

use eframe::CreationContext;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::BOOL;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};

/// Handle of the main window while it is cloaked.
#[derive(Clone, Copy)]
pub struct Cloak(isize);

impl Cloak {
    /// Cloaks the main window. `None` if that is not possible.
    pub fn new(cc: &CreationContext<'_>) -> Option<Self> {
        let RawWindowHandle::Win32(handle) = cc.window_handle().ok()?.as_raw() else {
            return None;
        };
        let cloak = Cloak(handle.hwnd.get());
        cloak.set(true).then_some(cloak)
    }

    /// Makes the window drawable again. Call before showing it to the user.
    pub fn lift(self) {
        self.set(false);
    }

    fn set(self, cloaked: bool) -> bool {
        let value = BOOL::from(cloaked);
        let result = unsafe {
            DwmSetWindowAttribute(
                HWND(self.0 as *mut _),
                DWMWA_CLOAK,
                &value as *const BOOL as *const _,
                std::mem::size_of::<BOOL>() as u32,
            )
        };
        if let Err(e) = &result {
            log::warn!("Could not change the window cloak: {e}");
        }
        result.is_ok()
    }
}
