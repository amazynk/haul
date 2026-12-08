//! Haul's Slint UI. It talks to the engine only through `haul-ipc`.

#![forbid(unsafe_code)]
#![recursion_limit = "256"]

mod app;
mod clipboard;
mod clock;
mod gpu;
mod i18n;
mod look;
mod main_window;
mod menu;
mod notify;
mod prefs;
mod settings_window;
mod speed;
mod system;
pub mod timing;
mod tray;
mod zynk;

pub use app::App;
#[cfg(feature = "testing")]
pub use gpu::testing;
pub use gpu::{Gpu, software_fallback_needed};
pub use look::ThemeChoice;
pub use main_window::MainWindow;
pub use system::{BrowserSetup, NoUpdates, System, UpdateStatus};
pub use tray::{
    ClickAction, Floating, IconStyle, LimitPreset, ListCount, MiniModeSettings, PauseUntil, Tray,
};

/// 0 normally; [`HIDDEN`] after [`open_in_background`], [`BEHIND`] after [`open_behind`].
static BACKGROUND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
const HIDDEN: u8 = 1;
const BEHIND: u8 = 2;

/// Nothing of this process reaches the desktop: windows are hidden and never take focus, no tray
/// icon appears and no desktop notification is sent; on macOS the process gets no Dock icon and
/// never becomes the active app. The windows still draw, so they can be captured and read through
/// accessibility. For automated screenshots; call before [`init`].
pub fn open_in_background() {
    BACKGROUND.store(HIDDEN, std::sync::atomic::Ordering::Relaxed);
}

/// As [`open_in_background`], but on macOS the process keeps its Dock icon, menu bar and tray icon
/// (it still never becomes the active app), so its menus can be read and used through
/// accessibility.
pub fn open_behind() {
    BACKGROUND.store(BEHIND, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn in_background() -> bool {
    BACKGROUND.load(std::sync::atomic::Ordering::Relaxed) != 0
}

/// After [`open_in_background`]: nothing of this process shows on the desktop, the tray icon
/// included.
pub(crate) fn out_of_sight() -> bool {
    BACKGROUND.load(std::sync::atomic::Ordering::Relaxed) == HIDDEN
}

/// Brings a shown window forward and gives it focus, unless windows stay in the background.
pub(crate) fn focus(window: &slint::Window) {
    if !in_background() {
        use slint::winit_030::WinitWindowAccessor as _;
        window.with_winit_window(slint::winit_030::winit::window::Window::focus_window);
    }
}

/// Makes Slint's winit backend with `renderer` the platform, as `slint::BackendSelector` would,
/// but without Slint's default macOS menu bar: Haul installs its own (`menu.rs`), and Slint's would
/// replace it whenever a window became active. In the background, windows open unfocused and
/// outside the desktop; [`show`] hides the ones macOS brings back.
fn select(
    renderer: &str,
    graphics: Option<i_slint_core::graphics::RequestedGraphicsAPI>,
) -> Result<(), slint::PlatformError> {
    use slint::winit_030::winit;

    let mut backend = i_slint_backend_winit::Backend::builder().with_renderer_name(renderer);
    #[cfg(target_os = "macos")]
    {
        backend = backend.with_default_menu_bar(false);
    }
    if let Some(graphics) = graphics {
        // As the selector does: no CPU-only adapters (llvmpipe, WARP).
        use i_slint_core::graphics::wgpu_30::{any_wgpu30_adapters_with_gpu, default_backends_to_avoid};
        if !any_wgpu30_adapters_with_gpu(Some(graphics.clone()), default_backends_to_avoid()) {
            return Err("no GPU-backed WGPU adapter".into());
        }
        backend = backend.request_graphics_api(graphics);
    }
    if in_background() {
        #[cfg_attr(not(target_os = "macos"), expect(unused_mut, reason = "only macOS sets anything"))]
        let mut events = winit::event_loop::EventLoop::with_user_event();
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            let policy = if BACKGROUND.load(std::sync::atomic::Ordering::Relaxed) == BEHIND {
                ActivationPolicy::Regular
            } else {
                ActivationPolicy::Prohibited
            };
            events.with_activation_policy(policy).with_activate_ignoring_other_apps(false);
        }
        backend = backend.with_event_loop_builder(events).with_window_attributes_hook(|attributes| {
            attributes
                .with_active(false)
                .with_position(winit::dpi::LogicalPosition::new(-30_000.0, -30_000.0))
        });
    }
    slint::platform::set_platform(Box::new(backend.build()?)).map_err(slint::PlatformError::SetPlatformError)
}

/// Uses the wgpu renderer with one GPU device for all windows, or the software renderer where
/// there is no Vulkan, Metal or DX12 (or only a CPU adapter, or the driver hangs); call once
/// before creating any window. `HAUL_RENDERER=software` forces the software renderer. A window
/// whose surface the GPU can't make ends the event loop instead: see
/// [`software_fallback_needed`].
pub fn init() -> Result<(), slint::PlatformError> {
    init_with(Gpu::prepare())
}

/// [`init`] with GPU setup started earlier, so it overlaps other startup work.
pub fn init_with(gpu: Gpu) -> Result<(), slint::PlatformError> {
    #[cfg(target_os = "macos")]
    haul_native::prepare_application();
    let gpu = gpu.wait();
    timing::step("gpu device");
    if let Some(config) = gpu {
        // Slint refuses CPU-only adapters (llvmpipe, WARP) here: its own software renderer
        // redraws only what changed, which is cheaper than full frames on an emulated GPU.
        let selected =
            select("femtovg-wgpu", Some(i_slint_core::graphics::RequestedGraphicsAPI::WGPU30(config)));
        match selected {
            Ok(()) => {
                gpu::selected_gpu();
                return Ok(());
            }
            Err(e) => tracing::warn!(error = %e, "GPU renderer unavailable; drawing in software"),
        }
    } else if gpu::forced_software() {
        tracing::info!("{}=software; drawing in software", gpu::RENDERER_ENV);
    } else {
        tracing::info!("no Vulkan, Metal or DX12 device; drawing in software");
    }
    select("software", None)
}

/// Shows a window and asks for its first frame: a window shown from a callback queued by another
/// thread (the socket's Show, the tray menu) otherwise isn't drawn, so Wayland never maps it.
/// One the GPU renderer can't make a surface for ends the event loop so Haul can start again in
/// software ([`software_fallback_needed`]).
pub(crate) fn show(window: &(impl slint::ComponentHandle + 'static)) -> Result<(), slint::PlatformError> {
    #[cfg(feature = "testing")]
    let shown = gpu::testing::injected().map_or_else(|| window.show(), Err);
    #[cfg(not(feature = "testing"))]
    let shown = window.show();
    if let Err(e) = shown {
        gpu::show_failed(&e);
        return Err(e);
    }
    window.window().request_redraw();
    if in_background() {
        conceal(window);
    }
    Ok(())
}

/// Hides a background run's window from the screen once its native window exists.
fn conceal(window: &(impl slint::ComponentHandle + 'static)) {
    use raw_window_handle::HasWindowHandle as _;
    use slint::winit_030::{WinitWindowAccessor as _, winit};

    fn hide(native: &winit::window::Window) {
        if let Ok(handle) = native.window_handle() {
            haul_native::conceal_window(handle.as_raw());
        }
    }
    if window.window().with_winit_window(hide).is_none() {
        // show() before the event loop starts only queues the native window's creation.
        let weak = window.as_weak();
        let _ = slint::spawn_local(async move {
            if let Some(window) = weak.upgrade()
                && let Ok(native) = window.window().winit_window().await
            {
                hide(&native);
            }
        });
    }
}
