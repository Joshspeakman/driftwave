//! THROWAWAY TRIAL (never merged): `-videoSpike <file>` plays a video with libVLC in Classic's visualizer slot;
//! `-videoMode under` puts it under the UI (the slot drawn see-through), otherwise it sits over the UI.

use crate::MainWindow;
#[cfg(target_os = "macos")]
use slint::winit_030::{winit, WinitWindowAccessor};
#[cfg(target_os = "macos")]
use slint::ComponentHandle;
use std::cell::{Cell, RefCell};

#[cfg(target_os = "macos")]
use driftwave_platform::video_spike::VlcSpike;

thread_local! {
    #[cfg(target_os = "macos")]
    static SPIKE: RefCell<Option<VlcSpike>> = const { RefCell::new(None) };
    static TRIED: Cell<bool> = const { Cell::new(false) };
}

#[cfg(target_os = "macos")]
pub fn tick(ui: &MainWindow, file: Option<&str>, mode: Option<&str>) {
    let Some(file) = file else { return };
    let under = mode == Some("under");
    let r = (ui.get_slot_x() as f64, ui.get_slot_y() as f64, ui.get_slot_w() as f64, ui.get_slot_h() as f64);
    SPIKE.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(v) = s.as_mut() {
            v.set_rect(r);
            return;
        }
        if TRIED.get() {
            return;
        }
        let made = ui.window().with_winit_window(|w: &winit::window::Window| {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match w.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::AppKit(h)) => Some(VlcSpike::start(h.ns_view.as_ptr(), file, r, under)),
                _ => None,
            }
        });
        if let Some(Some(made)) = made {
            TRIED.set(true);
            if under {
                ui.set_video_hole(true);
                softbuffer::set_see_through(true);
            }
            *s = made;
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn tick(_ui: &MainWindow, _file: Option<&str>, _mode: Option<&str>) {
    let _ = &TRIED;
}
