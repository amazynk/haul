//! Windows native integration: AppUserModelID, taskbar progress (`ITaskbarList3`), immersive
//! dark/light titlebar (`DwmSetWindowAttribute`), Explorer `/select,` reveal, and foreground
//! handoff for Zynk.
#![allow(unsafe_code)]

use std::{
    cell::RefCell,
    ffi::c_void,
    io,
    mem::ManuallyDrop,
    os::windows::process::CommandExt as _,
    path::Path,
    process::{Command, Stdio},
};

use raw_window_handle::RawWindowHandle;
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Registry::{
                HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
            },
        },
        UI::{
            Shell::{
                ITaskbarList3, SetCurrentProcessExplicitAppUserModelID, TBPF_ERROR, TBPF_INDETERMINATE,
                TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
            },
            WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::{Progress, TaskbarState, WindowAppearance};

/// Matches `ITaskbarList3` precision: 1000 steps avoids jitter while staying smooth.
const PROGRESS_SCALE: f64 = 1000.0;

struct TaskbarSlot {
    com_inited: bool,
    /// Released explicitly before `CoUninitialize` in `Drop`.
    list: ManuallyDrop<ITaskbarList3>,
}

impl Drop for TaskbarSlot {
    fn drop(&mut self) {
        // SAFETY: `list` is dropped exactly once here, strictly before `CoUninitialize`.
        unsafe { ManuallyDrop::drop(&mut self.list) };
        if self.com_inited {
            // SAFETY: balances `CoInitializeEx` on the UI thread when this slot initialized it.
            unsafe { CoUninitialize() };
        }
    }
}

thread_local! {
    static TASKBAR: RefCell<Option<TaskbarSlot>> = const { RefCell::new(None) };
}

fn hwnd_of(handle: RawWindowHandle) -> Option<HWND> {
    match handle {
        RawWindowHandle::Win32(win32) => Some(HWND(win32.hwnd.get() as *mut c_void)),
        _ => None,
    }
}

pub(crate) fn set_app_user_model_id(id: &str) {
    let h = HSTRING::from(id);
    // SAFETY: `h` is a valid NUL-terminated UTF-16 string that outlives the Win32 call.
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR::from_raw(h.as_ptr())) };
}

pub(crate) fn reveal_in_folder(path: &Path) -> io::Result<()> {
    let mut cmd = Command::new("explorer.exe");
    if path.is_dir() {
        cmd.arg(path);
    } else {
        // Explorer expects `/select,"C:\path with spaces\file"` with the quote *after* `/select,`.
        let mut raw = std::ffi::OsString::from("/select,\"");
        raw.push(path);
        raw.push("\"");
        cmd.raw_arg(raw);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    Ok(())
}

pub(crate) fn sync_window_appearance(handle: RawWindowHandle, appearance: WindowAppearance) {
    let Some(hwnd) = hwnd_of(handle) else { return };
    let dark = match appearance {
        WindowAppearance::Dark => true,
        WindowAppearance::Light => false,
        WindowAppearance::System => system_prefers_dark().unwrap_or(true),
    };
    let flag: i32 = i32::from(dark);
    // SAFETY: `hwnd` is from the live window; `flag` is a valid 4-byte `BOOL` for DWM.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&flag).cast::<c_void>(),
            u32::try_from(std::mem::size_of::<i32>()).unwrap_or(4),
        )
    };
}

fn system_prefers_dark() -> Option<bool> {
    let mut value: u32 = 0;
    let mut size: u32 = u32::try_from(std::mem::size_of::<u32>()).ok()?;
    // SAFETY: reads a 4-byte DWORD into stack-allocated `value`.
    let res = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut value).cast::<c_void>()),
            Some(&raw mut size),
        )
    };
    res.is_ok().then_some(value == 0)
}

pub(crate) fn set_progress(handle: RawWindowHandle, progress: Progress) {
    let Some(hwnd) = hwnd_of(handle) else { return };
    TASKBAR.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            // SAFETY: initializes COM on this thread (balanced in Drop) and instantiates
            // Windows' shell `TaskbarList` COM object.
            let com_inited = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
            let list =
                unsafe { CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER) };
            match list {
                Ok(list) => {
                    // SAFETY: `HrInit` must be called once before other `ITaskbarList3` methods.
                    if unsafe { list.HrInit() }.is_ok() {
                        *guard = Some(TaskbarSlot { com_inited, list: ManuallyDrop::new(list) });
                    } else {
                        drop(list);
                        if com_inited {
                            unsafe { CoUninitialize() };
                        }
                    }
                }
                Err(_) => {
                    if com_inited {
                        unsafe { CoUninitialize() };
                    }
                }
            }
        }
        let Some(tb) = guard.as_ref() else { return };
        let flag = match progress.state {
            TaskbarState::None => TBPF_NOPROGRESS,
            TaskbarState::Normal => TBPF_NORMAL,
            TaskbarState::Paused => TBPF_PAUSED,
            TaskbarState::Error => TBPF_ERROR,
            TaskbarState::Indeterminate => TBPF_INDETERMINATE,
        };
        // SAFETY: `hwnd` is a live top-level window handle and `tb.list` is initialized.
        let _ = unsafe { tb.list.SetProgressState(hwnd, flag) };
        if matches!(progress.state, TaskbarState::Normal | TaskbarState::Paused | TaskbarState::Error) {
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped 0..=1000")]
            let completed = (progress.fraction.clamp(0.0, 1.0) * PROGRESS_SCALE).round() as u64;
            // SAFETY: `hwnd` is valid; `completed <= 1000`.
            let _ = unsafe { tb.list.SetProgressValue(hwnd, completed, 1000) };
        }
    });
}

pub(crate) fn allow_foreground_handoff() {
    // SAFETY: `AllowSetForegroundWindow` takes only an integer process id (`ASFW_ANY`).
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

pub(crate) fn windows_build() -> Option<u32> {
    let mut buf = [0u16; 32];
    let mut bytes = u32::try_from(std::mem::size_of_val(&buf)).ok()?;
    // SAFETY: writes a NUL-terminated UTF-16 string into `buf` bounded by `bytes`.
    let res = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&raw mut bytes),
        )
    };
    if !res.is_ok() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).trim().parse().ok()
}
