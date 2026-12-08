//! Export finished files in the system's native file format, by copy.
use std::{cell::RefCell, path::PathBuf, rc::Rc};

use haul_ui_markup::main::{AppWindow, DesktopUi};
use slint::ComponentHandle;
#[cfg(any(windows, target_os = "linux"))]
use slint::winit_030::WinitWindowAccessor;

use super::{Controller, view};

#[cfg(target_os = "linux")]
mod x11;

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let (state, weak) = (Rc::clone(state), ui.as_weak());
    ui.global::<DesktopUi>().on_drag_files(move |key| {
        let (Some(id), Ok(state), Some(ui)) = (view::parse_id(&key), state.try_borrow(), weak.upgrade())
        else {
            return false;
        };
        let files: Vec<_> = state.file_paths(id).into_iter().filter(|p| p.exists()).collect();
        if files.is_empty() {
            return false;
        }
        start(&ui, &state, &files)
    });
}

#[cfg(target_os = "macos")]
fn start(ui: &AppWindow, _state: &Controller, files: &[PathBuf]) -> bool {
    super::raw_window_handle(ui).is_some_and(|handle| haul_native::drag_files(handle, files))
}

#[cfg(windows)]
fn start(ui: &AppWindow, _state: &Controller, files: &[PathBuf]) -> bool {
    // An empty drag image leaves Explorer to supply the normal shell feedback.
    ui.window()
        .with_winit_window(|w| {
            drag::start_drag(
                w,
                drag::DragItem::Files(files.to_vec()),
                drag::Image::Raw(Vec::new()),
                |_, _| {},
                drag::Options { mode: drag::DragMode::Copy, ..Default::default() },
            )
            .is_ok()
        })
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn start(ui: &AppWindow, state: &Controller, files: &[PathBuf]) -> bool {
    use raw_window_handle::RawWindowHandle;
    if let Some(site) = &state.wayland_drop {
        site.bridge.set_outgoing_drag_action(Some(guth_wayland_dnd::DropAction::Copy));
        site.bridge.start_drag(files.to_vec());
        return true;
    }
    let own = match super::raw_window_handle(ui) {
        Some(RawWindowHandle::Xcb(handle)) => handle.window.get(),
        Some(RawWindowHandle::Xlib(handle)) => u32::try_from(handle.window).unwrap_or(0),
        _ => return false,
    };
    x11::start(own, files)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn start(_ui: &AppWindow, _state: &Controller, _files: &[PathBuf]) -> bool {
    false
}

/// Drop order matters. The protocol worker shuts down before its native window is released.
#[cfg(target_os = "linux")]
pub(super) struct WaylandDrop {
    bridge: guth_wayland_dnd::FileDnd,
    window: std::sync::Arc<slint::winit_030::winit::window::Window>,
}

#[cfg(target_os = "linux")]
pub(super) fn attach(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let (weak, controller) = (ui.as_weak(), Rc::downgrade(state));
    let _ = slint::spawn_local(async move {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(window) = ui.window().winit_window().await else { return };
        let Some(controller) = controller.upgrade() else { return };
        let mut state = controller.borrow_mut();
        if state.wayland_drop.as_ref().is_some_and(|site| site.window.id() == window.id()) {
            return;
        }
        state.wayland_drop = guth_wayland_dnd::FileDnd::attach(&*window, || {}).map(|bridge| {
            bridge.set_incoming_drop_policy(false, guth_wayland_dnd::DropAction::Copy);
            WaylandDrop { bridge, window }
        });
        if state.wayland_drop.is_some() {
            ui.set_drops(true);
        }
    });
}

#[cfg(target_os = "linux")]
pub(super) fn poll(state: &mut Controller, ui: &AppWindow) {
    use guth_wayland_dnd::{DndEvent, DropCompletion};
    let Some(site) = &state.wayland_drop else { return };
    let mut inputs = Vec::new();
    for event in site.bridge.poll() {
        if let DndEvent::Dropped { paths, completion_id, .. } = event {
            let accepted = paths.iter().all(|p| view::is_torrent(p));
            if accepted {
                inputs.extend(paths.into_iter().map(super::Input::Torrent));
            }
            if let Some(id) = completion_id {
                site.bridge.complete_drop_with_action(id, accepted.then_some(DropCompletion::Copy));
            }
        }
    }
    if !inputs.is_empty() {
        state.add_inputs(ui, inputs);
    }
}
