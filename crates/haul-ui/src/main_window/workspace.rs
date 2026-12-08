//! Restore desktop geometry in monitor-relative points, independent of Haul's interface zoom.
use haul_types::TaskId;
use serde::{Deserialize, Serialize};
use slint::{
    ComponentHandle,
    winit_030::{
        WinitWindowAccessor,
        winit::{
            dpi::{LogicalPosition, LogicalSize, PhysicalPosition},
            window::Window,
        },
    },
};

use super::{Filter, MainWindow};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Placement {
    display: Option<String>,
    offset: (f64, f64),
    size: (f64, f64),
    maximized: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Workspace {
    view: String,
    primary: Option<TaskId>,
    selected: Vec<TaskId>,
    placement: Option<Placement>,
}

impl Placement {
    pub(super) fn capture(window: &Window, last: Option<&Self>) -> Option<Self> {
        let maximized = window.is_maximized() || window.fullscreen().is_some();
        if maximized && let Some(last) = last {
            return Some(Self { maximized, ..last.clone() });
        }
        let monitor = window.current_monitor()?;
        let position = window.outer_position().ok()?;
        let origin = monitor.position();
        let scale = monitor.scale_factor();
        let size = window.inner_size().to_logical::<f64>(scale);
        Some(Self {
            display: monitor.name(),
            offset: (f64::from(position.x - origin.x) / scale, f64::from(position.y - origin.y) / scale),
            size: (size.width, size.height),
            maximized,
        })
    }

    fn apply(&self, window: &Window) {
        let Some(monitor) = window
            .available_monitors()
            .find(|m| m.name() == self.display)
            .or_else(|| window.current_monitor())
            .or_else(|| window.primary_monitor())
        else {
            return;
        };
        let scale = monitor.scale_factor();
        let desktop = monitor.size().to_logical::<f64>(scale);
        let width = self.size.0.clamp(1.0, desktop.width.max(1.0));
        let height = self.size.1.clamp(1.0, desktop.height.max(1.0));
        let _ = window.request_inner_size(LogicalSize::new(width, height).to_physical::<u32>(scale));
        let origin = monitor.position();
        let local = LogicalPosition::new(
            self.offset.0.clamp(0.0, (desktop.width - width).max(0.0)),
            self.offset.1.clamp(0.0, (desktop.height - height).max(0.0)),
        )
        .to_physical::<i32>(scale);
        window.set_outer_position(PhysicalPosition::new(origin.x + local.x, origin.y + local.y));
        window.set_maximized(self.maximized);
    }
}

impl MainWindow {
    pub(crate) fn restore_workspace(&self, saved: Workspace) {
        let mut state = self.state.borrow_mut();
        state.show(Filter::from_key(&saved.view));
        state.pending_selection = Some((saved.primary, saved.selected));
        state.placement.clone_from(&saved.placement);
        state.initial_placement = saved.placement;
    }

    pub(super) fn place_on_first_show(&self) {
        let Some(place) = self.state.borrow_mut().initial_placement.take() else { return };
        if self.ui.window().with_winit_window(|w| place.apply(w)).is_none() {
            let weak = self.ui.as_weak();
            let _ = slint::spawn_local(async move {
                if let Some(ui) = weak.upgrade()
                    && let Ok(w) = ui.window().winit_window().await
                {
                    place.apply(&w);
                }
            });
        }
    }

    pub(crate) fn workspace(&self) -> Workspace {
        let state = self.state.borrow();
        let placement = self
            .ui
            .window()
            .with_winit_window(|w| Placement::capture(w, state.placement.as_ref()))
            .flatten()
            .or_else(|| state.placement.clone());
        Workspace {
            view: state.filter.key(),
            primary: state.selected,
            selected: state.selection.members.iter().copied().collect(),
            placement,
        }
    }
}
