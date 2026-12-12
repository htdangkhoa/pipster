//! OS file drops (Finder → window).
//!
//! Slint `DropArea` only receives in-app `DragArea` payloads on the winit
//! backend; winit's `DroppedFile` / `HoveredFile` are ignored unless we hook
//! them via `WinitWindowAccessor::on_winit_window_event`.

use crate::pending_open;
use crate::ui::MainWindow;
use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use slint::ComponentHandle;
use winit::event::{ElementState, WindowEvent};

/// Why the library window should restack against its PiPs.
pub enum HostStackEvent {
    /// Focused, or visible again after Mission Control.
    Show,
    /// A click landed on the library window, including when it was already key.
    Click,
    /// The library window gave up key focus.
    Blur,
}

pub fn install(main: &MainWindow, mut on_host: impl FnMut(HostStackEvent) + 'static) {
    let weak = main.as_weak();
    main.window().on_winit_window_event(move |_window, event| {
        match event {
            WindowEvent::HoveredFile(_) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_drop_hover(true);
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_drop_hover(false);
                }
            }
            WindowEvent::DroppedFile(path) => {
                pending_open::queue([path.clone()]);
                if let Some(ui) = weak.upgrade() {
                    ui.set_drop_hover(false);
                }
            }
            // Mission Control only raises the window you click. Show pulls PiPs
            // back above other apps, then places the library window in front of them.
            WindowEvent::Focused(true) | WindowEvent::Occluded(false) => {
                on_host(HostStackEvent::Show);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => on_host(HostStackEvent::Click),
            WindowEvent::Focused(false) => on_host(HostStackEvent::Blur),
            _ => {}
        }
        EventResult::Propagate
    });
}
