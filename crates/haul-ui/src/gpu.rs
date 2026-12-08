//! One wgpu device shared by every window, instead of Slint creating one per window.

use std::{
    pin::pin,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};

use slint::wgpu_30::{WGPUConfiguration, wgpu};

static KEEP: OnceLock<(wgpu::Device, wgpu::Queue)> = OnceLock::new();

/// `HAUL_RENDERER=software` draws every window in software, with no GPU setup at all.
pub(crate) const RENDERER_ENV: &str = "HAUL_RENDERER";

/// A driver that hasn't made a device by then is taken as broken: windows draw in software.
const SETUP_LIMIT: Duration = Duration::from_secs(5);

/// GPU setup running on its own thread; it takes a few hundred milliseconds, mostly in the driver.
#[derive(Debug)]
pub struct Gpu(Option<mpsc::Receiver<Option<Shared>>>);

/// The parts of a [`WGPUConfiguration`], which itself can't cross threads.
struct Shared {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl Gpu {
    /// Starts the setup; hand the result to [`crate::init`].
    pub fn prepare() -> Self {
        #[cfg(target_os = "macos")]
        i_slint_core::SlintContext::prepare_system_fonts();
        if forced_software() {
            return Self(None);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new().name("haul-gpu".into()).spawn(move || {
            // Unread if setup took too long; the device is then dropped here, off the UI thread.
            let _ = tx.send(shared());
        });
        Self(spawned.is_ok().then_some(rx))
    }

    /// The shared device, or `None` to draw in software: none was asked for, none was found,
    /// or the driver hung.
    pub(crate) fn wait(self) -> Option<WGPUConfiguration> {
        let ready = match self.0?.recv_timeout(SETUP_LIMIT) {
            Ok(ready) => ready,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::warn!(after = ?SETUP_LIMIT, "GPU setup hung");
                None
            }
            // The thread panicked in the driver.
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        };
        let Shared { instance, adapter, device, queue } = ready?;
        // Slint drops its handles from a thread-local destructor at exit, where wgpu's own
        // thread-locals are already gone and dropping the queue aborts the process. Statics are
        // never dropped, so these references keep that last drop from happening.
        let _ = KEEP.set((device.clone(), queue.clone()));
        Some(WGPUConfiguration::Manual { instance, adapter, device, queue })
    }
}

/// `None` when no adapter is available; Slint then picks one per window itself.
fn shared() -> Option<Shared> {
    // Only the platform's own API (asking for all also initialises OpenGL, ~100 ms). OpenGL needs
    // the window's display when the instance is made, so it's left to Slint, which has it.
    let backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY) & wgpu::Backends::PRIMARY;
    if backends.is_empty() {
        return None;
    }
    device(backends)
}

fn device(backends: wgpu::Backends) -> Option<Shared> {
    let started = Instant::now();
    // No debug messenger unless asked for (`WGPU_DEBUG=1`, `WGPU_VALIDATION=1`): in debug builds
    // it logs every missing Vulkan driver on the system as an error.
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        flags: wgpu::InstanceFlags::empty().with_env(),
        backend_options: wgpu::BackendOptions::from_env_or_default(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        display: None,
    });
    let made = started.elapsed();
    let adapter = ready(wgpu::util::initialize_adapter_from_env_or_default(&instance, None))?.ok()?;
    let found = started.elapsed();
    let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
    let descriptor = wgpu::DeviceDescriptor {
        label: Some("haul"),
        required_limits: limits,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..wgpu::DeviceDescriptor::default()
    };
    let (device, queue) = ready(adapter.request_device(&descriptor))?.ok()?;
    tracing::debug!(
        target: "haul_ui::timing",
        backend = ?adapter.get_info().backend,
        instance = ?made,
        adapter = ?found.saturating_sub(made),
        device = ?started.elapsed().saturating_sub(found),
        "gpu ready"
    );
    Some(Shared { instance, adapter, device, queue })
}

/// Windows draw with the GPU renderer (it was selected).
static GPU_RENDERER: AtomicBool = AtomicBool::new(false);
/// A window's surface couldn't be made on the GPU: Haul starts again drawing in software.
static FALLBACK: AtomicBool = AtomicBool::new(false);

pub(crate) fn selected_gpu() {
    GPU_RENDERER.store(true, Ordering::Relaxed);
}

/// A window failed to show with `error`. With the GPU renderer that's its surface (the adapter
/// was made, but can't draw into this window): the event loop ends and Haul is to start again
/// drawing in software ([`software_fallback_needed`]). True if that's what happens.
pub(crate) fn show_failed(error: &slint::PlatformError) -> bool {
    if !GPU_RENDERER.load(Ordering::Relaxed) || FALLBACK.swap(true, Ordering::Relaxed) {
        return false;
    }
    tracing::warn!(%error, "the GPU renderer can't draw this window; starting again in software");
    if let Err(e) = slint::quit_event_loop() {
        tracing::debug!(error = %e, "no event loop to quit");
    }
    true
}

/// Reports that a window's GPU surface failed. After shutdown, the caller should restart
/// Haul with `HAUL_RENDERER=software`.
pub fn software_fallback_needed() -> bool {
    FALLBACK.load(Ordering::Relaxed)
}

/// Hooks for testing the software fallback without a GPU or a display.
#[cfg(feature = "testing")]
pub mod testing {
    use std::sync::atomic::{AtomicBool, Ordering};

    static FAIL_NEXT: AtomicBool = AtomicBool::new(false);

    /// Acts as if the GPU renderer had been selected.
    pub fn pretend_gpu_renderer() {
        super::selected_gpu();
    }

    /// The next window shown fails as one whose surface can't be made.
    pub fn fail_next_surface() {
        FAIL_NEXT.store(true, Ordering::Relaxed);
    }

    pub(crate) fn injected() -> Option<slint::PlatformError> {
        FAIL_NEXT
            .swap(false, Ordering::Relaxed)
            .then(|| slint::PlatformError::Other("injected: no surface for this adapter".into()))
    }
}

/// Whether [`RENDERER_ENV`] asks for the software renderer.
pub(crate) fn forced_software() -> bool {
    std::env::var(RENDERER_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("software"))
}

/// Native wgpu resolves these futures immediately; anything else falls back.
fn ready<F: Future>(future: F) -> Option<F::Output> {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(out) => Some(out),
        Poll::Pending => None,
    }
}
