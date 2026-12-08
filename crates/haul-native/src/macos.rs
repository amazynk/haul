//! macOS `AppKit` integration: the menu bar and Dock menu built from a [`MenuBar`], Dock
//! reopen/badge/progress, `application:openURLs:`, quitting the app's way from the Dock and other
//! apps, the "Download with Haul" service, window appearance, Finder reveal and handing files to
//! another app's service.
#![allow(unsafe_code)]

use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, c_void},
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
};

use objc2::{
    AnyThread, MainThreadMarker, MainThreadOnly, define_class, ffi, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Imp, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSColor, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSEventType,
    NSImageView, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeString,
    NSPasteboardTypeURL, NSPasteboardWriting, NSPerformService, NSProgressIndicator,
    NSProgressIndicatorStyle, NSRunningApplication, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWorkspace,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSArray, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString, NSURL,
};
use raw_window_handle::RawWindowHandle;

use crate::{
    AppHandlers, Edit, Menu, MenuBar, MenuCommand, MenuEntry, MenuRole, Progress, Shortcut, Standard,
    TaskbarState, WindowAppearance, collect_open_inputs,
};

/// Dedicated pasteboard reused for macOS Services handoffs (e.g., Zynk).
const SERVICE_PASTEBOARD: &str = "com.amazynk.Haul.service";
/// Added to a command item's tag when its shortcut, typed, goes to the window.
const TO_WINDOW: isize = 1 << 16;
/// The Edit items' tags: this plus the edit's place in `EDITS`.
const EDIT_TAG: isize = 1 << 20;
const EDITS: [Edit; 6] = [Edit::Undo, Edit::Redo, Edit::Cut, Edit::Copy, Edit::Paste, Edit::SelectAll];
/// `NSApplicationTerminateReply`.
const TERMINATE_CANCEL: usize = 0;
const TERMINATE_NOW: usize = 1;

thread_local! {
    static HANDLERS: RefCell<Option<Rc<AppHandlers>>> = const { RefCell::new(None) };
    static MENU_TARGET: RefCell<Option<Retained<HaulMenuTarget>>> = const { RefCell::new(None) };
    static DOCK_MENU: RefCell<Vec<MenuEntry>> = const { RefCell::new(Vec::new()) };
    static DOCK_PROGRESS: RefCell<Option<DockProgressView>> = const { RefCell::new(None) };
    static LIBRARY_WINDOW: Cell<Option<isize>> = const { Cell::new(None) };
}

struct DockProgressView {
    container: Retained<NSView>,
    bar: Retained<NSProgressIndicator>,
}

/// Initializes the shared `AppKit` application on the main thread while the GPU starts.
pub fn prepare_application() {
    if let Some(mtm) = MainThreadMarker::new() {
        let _ = NSApplication::sharedApplication(mtm);
    }
}

fn handlers() -> Option<Rc<AppHandlers>> {
    HANDLERS.with(|h| h.borrow().clone())
}

/// Runs a callback invoked by `AppKit` without allowing Rust panics to unwind across FFI.
fn guarded<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    if let Ok(v) = catch_unwind(AssertUnwindSafe(f)) {
        Some(v)
    } else {
        tracing::error!("panic in macOS {what} callback");
        None
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "HaulMenuTarget"]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct HaulMenuTarget;

    unsafe impl NSObjectProtocol for HaulMenuTarget {}

    impl HaulMenuTarget {
        #[unsafe(method(haulMenuAction:))]
        fn menu_action(&self, sender: &NSMenuItem) {
            guarded("menu action", || run_command(sender));
        }

        // The Edit menu's standard actions, so AppKit treats it as the Edit menu.
        #[unsafe(method(undo:))]
        fn edit_undo(&self, sender: &NSMenuItem) {
            edit(sender);
        }

        #[unsafe(method(redo:))]
        fn edit_redo(&self, sender: &NSMenuItem) {
            edit(sender);
        }

        #[unsafe(method(cut:))]
        fn edit_cut(&self, sender: &NSMenuItem) {
            edit(sender);
        }

        #[unsafe(method(copy:))]
        fn edit_copy(&self, sender: &NSMenuItem) {
            edit(sender);
        }

        #[unsafe(method(paste:))]
        fn edit_paste(&self, sender: &NSMenuItem) {
            edit(sender);
        }

        #[unsafe(method(selectAll:))]
        fn edit_select_all(&self, sender: &NSMenuItem) {
            edit(sender);
        }

        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            guarded("menu validation", || validate(item)).unwrap_or(true)
        }

        /// The "Download with Haul" service (`NSServices` in Info.plist).
        #[unsafe(method(downloadWithHaul:userData:error:))]
        fn download_with_haul(&self, pboard: &NSPasteboard, _data: Option<&NSString>, _error: *mut c_void) {
            guarded("service", || service(pboard));
        }
    }
);

impl HaulMenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let alloc = mtm.alloc::<Self>().set_ivars(());
        // SAFETY: `HaulMenuTarget` inherits `NSObject`'s default `init`.
        unsafe { msg_send![super(alloc), init] }
    }
}

fn run_command(item: &NSMenuItem) {
    let tag = item.tag();
    if tag & TO_WINDOW != 0 && to_window(item) {
        return;
    }
    if let (Some(h), Some(command)) = (handlers(), MenuCommand::from_tag(tag & !TO_WINDOW)) {
        (h.on_command)(command);
    }
}

/// Library edits use the current selection. Text fields and native panels receive the key.
fn edit(item: &NSMenuItem) {
    guarded("edit", || {
        let Some(edit) = usize::try_from(item.tag() - EDIT_TAG).ok().and_then(|i| EDITS.get(i)) else {
            return;
        };
        if key_window()
            .is_some_and(|w| Some(w.windowNumber()) == LIBRARY_WINDOW.get() && w.attachedSheet().is_none())
            && handlers().is_some_and(|h| (h.on_library_edit)(*edit))
        {
            return;
        }
        if !to_window(item) {
            type_into_window(edit.shortcut());
        }
    });
}

fn validate(item: &NSMenuItem) -> bool {
    let tag = item.tag();
    // A key equivalent that's typed must always be taken and handed on: AppKit swallows the key
    // of an item that says it's disabled.
    if tag >= EDIT_TAG {
        return typed_event(item).is_some() || key_window().is_some();
    }
    if tag & TO_WINDOW != 0 && typed_event(item).is_some() {
        return true;
    }
    let (Some(h), Some(command)) = (handlers(), MenuCommand::from_tag(tag & !TO_WINDOW)) else {
        return true;
    };
    let state = (h.menu_state)(command);
    item.setState(if state.checked { NSControlStateValueOn } else { NSControlStateValueOff });
    if let Some(title) = &state.title {
        item.setTitle(&NSString::from_str(title));
    }
    state.enabled
}

/// The key press that set off `item`'s key equivalent, when it was typed rather than chosen.
fn typed_event(item: &NSMenuItem) -> Option<Retained<NSEvent>> {
    let mtm = MainThreadMarker::new()?;
    let event = NSApplication::sharedApplication(mtm).currentEvent()?;
    if event.r#type() != NSEventType::KeyDown {
        return None;
    }
    let key = item.keyEquivalent().to_string();
    let typed = event.charactersIgnoringModifiers()?.to_string();
    let relevant = NSEventModifierFlags::Command
        | NSEventModifierFlags::Shift
        | NSEventModifierFlags::Option
        | NSEventModifierFlags::Control;
    let same_mods = item.keyEquivalentModifierMask() & relevant == event.modifierFlags() & relevant;
    (!key.is_empty() && typed.to_lowercase() == key.to_lowercase() && same_mods).then_some(event)
}

/// Hands the key that set off `item` to the window in front, as if no menu had that key.
fn to_window(item: &NSMenuItem) -> bool {
    let (Some(event), Some(window)) = (typed_event(item), key_window()) else {
        return false;
    };
    window.sendEvent(&event);
    true
}

fn key_window() -> Option<Retained<NSWindow>> {
    NSApplication::sharedApplication(MainThreadMarker::new()?).keyWindow()
}

/// Presses and releases `shortcut` in the window in front.
fn type_into_window(shortcut: Shortcut) {
    let Some(window) = key_window() else { return };
    let key = if shortcut.shift { shortcut.key.to_uppercase() } else { shortcut.key.to_owned() };
    let text = NSString::from_str(&key);
    for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
        let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::ZERO,
            modifiers(shortcut),
            0.0,
            window.windowNumber(),
            None,
            &text,
            &text,
            false,
            key_code(shortcut.key),
        );
        if let Some(event) = event {
            window.sendEvent(&event);
        }
    }
}

/// The ANSI virtual key code of an Edit shortcut's key.
fn key_code(key: &str) -> u16 {
    match key {
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        _ => 0,
    }
}

fn modifiers(shortcut: Shortcut) -> NSEventModifierFlags {
    let mut flags = NSEventModifierFlags::empty();
    for (on, flag) in [
        (shortcut.command, NSEventModifierFlags::Command),
        (shortcut.shift, NSEventModifierFlags::Shift),
        (shortcut.option, NSEventModifierFlags::Option),
        (shortcut.control, NSEventModifierFlags::Control),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

fn service(pboard: &NSPasteboard) {
    // SAFETY: AppKit's pasteboard type names are immutable statics.
    let (string, url) = unsafe { (NSPasteboardTypeString, NSPasteboardTypeURL) };
    let text = pboard.stringForType(string).or_else(|| pboard.stringForType(url));
    if let (Some(h), Some(text)) = (handlers(), text) {
        (h.on_service)(text.to_string());
    }
}

type OpenUrlsImp = extern "C-unwind" fn(&AnyObject, Sel, &AnyObject, &NSArray<NSURL>);
type ReopenImp = extern "C-unwind" fn(&AnyObject, Sel, &AnyObject, Bool) -> Bool;
type DockMenuImp = extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> *mut NSMenu;
type ShouldTerminateImp = extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> usize;

extern "C-unwind" fn open_urls(_this: &AnyObject, _cmd: Sel, _app: &AnyObject, urls: &NSArray<NSURL>) {
    guarded("open URLs", || {
        let inputs = collect_open_inputs(urls.iter().map(|u| {
            (u.isFileURL(), u.path().map(|p| p.to_string()), u.absoluteString().map(|s| s.to_string()))
        }));
        if let (Some(h), false) = (handlers(), inputs.is_empty()) {
            (h.on_open_urls)(inputs);
        }
    });
}

extern "C-unwind" fn should_handle_reopen(
    _this: &AnyObject,
    _cmd: Sel,
    _app: &AnyObject,
    has_visible_windows: Bool,
) -> Bool {
    guarded("dock reopen", || {
        if !has_visible_windows.as_bool()
            && let Some(h) = handlers()
        {
            (h.on_reopen)();
        }
    });
    Bool::YES
}

extern "C-unwind" fn dock_menu(_this: &AnyObject, _cmd: Sel, _app: &AnyObject) -> *mut NSMenu {
    guarded("dock menu", build_dock_menu).flatten().map_or(std::ptr::null_mut(), Retained::autorelease_return)
}

/// The Dock's Quit, or another app asking Haul to quit: quit the way Haul's own Quit does, so
/// downloads and settings are saved before the process ends (winit would end it at once).
/// Logging out, restarting and shutting down go ahead now, since cancelling would stop them;
/// `on_terminate` saves what it can first.
extern "C-unwind" fn should_terminate(_this: &AnyObject, _cmd: Sel, _app: &AnyObject) -> usize {
    guarded("quit", || {
        let Some(h) = handlers() else { return TERMINATE_NOW };
        if system_quit() {
            (h.on_terminate)();
            TERMINATE_NOW
        } else {
            (h.on_command)(MenuCommand::Quit);
            TERMINATE_CANCEL
        }
    })
    .unwrap_or(TERMINATE_NOW)
}

/// The system is logging out, restarting or shutting down: its quit event says why.
fn system_quit() -> bool {
    /// `keyAEQuitReason`.
    const QUIT_REASON: u32 = u32::from_be_bytes(*b"why?");
    let Some(event) = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent() else {
        return false;
    };
    // SAFETY: `attributeDescriptorForKeyword:` takes an `AEKeyword` (a `u32`) and returns an
    // autoreleased descriptor or nil.
    let reason: Option<Retained<NSAppleEventDescriptor>> =
        unsafe { msg_send![&*event, attributeDescriptorForKeyword: QUIT_REASON] };
    reason.is_some()
}

fn build_dock_menu() -> Option<Retained<NSMenu>> {
    let mtm = MainThreadMarker::new()?;
    let target = MENU_TARGET.with(|t| t.borrow().clone())?;
    let app = NSApplication::sharedApplication(mtm);
    let menu = NSMenu::new(mtm);
    DOCK_MENU.with_borrow(|entries| {
        for entry in entries.iter().filter(|e| !matches!(e, MenuEntry::Services { .. })) {
            menu.addItem(&build_entry(mtm, &app, &target, entry));
        }
    });
    Some(menu)
}

fn add_method(cls: &AnyClass, sel: Sel, imp: Imp, types: &CStr) -> bool {
    // SAFETY: `imp` matches the Obj-C signature in `types` and `sel`; `class_addMethod` is
    // permitted on registered Objective-C classes.
    unsafe { ffi::class_addMethod(std::ptr::from_ref(cls).cast_mut(), sel, imp, types.as_ptr()) }.as_bool()
}

fn new_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    target: Option<&AnyObject>,
    shortcut: Shortcut,
) -> Retained<NSMenuItem> {
    // SAFETY: `action` names a `v@:@` method on `target`, which `MENU_TARGET` keeps alive, or with
    // no target a standard AppKit action that goes to the first responder.
    let item = unsafe {
        let item = NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(shortcut.key),
        );
        item.setTarget(target);
        item
    };
    if !shortcut.is_none() {
        item.setKeyEquivalentModifierMask(modifiers(shortcut));
    }
    item
}

fn submenu_item(mtm: MainThreadMarker, title: &str, menu: &NSMenu) -> Retained<NSMenuItem> {
    let empty = NSString::from_str("");
    // SAFETY: container menu item with no action holds a submenu.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            None,
            &empty,
        )
    };
    item.setSubmenu(Some(menu));
    item
}

fn standard_action(action: Standard) -> Sel {
    match action {
        Standard::Hide => sel!(hide:),
        Standard::HideOthers => sel!(hideOtherApplications:),
        Standard::ShowAll => sel!(unhideAllApplications:),
        Standard::CloseWindow => sel!(performClose:),
        Standard::Minimize => sel!(performMiniaturize:),
        Standard::Zoom => sel!(performZoom:),
        Standard::BringAllToFront => sel!(arrangeInFront:),
        Standard::ToggleFullScreen => sel!(toggleFullScreen:),
    }
}

fn edit_action(edit: Edit) -> Sel {
    match edit {
        Edit::Undo => sel!(undo:),
        Edit::Redo => sel!(redo:),
        Edit::Cut => sel!(cut:),
        Edit::Copy => sel!(copy:),
        Edit::Paste => sel!(paste:),
        Edit::SelectAll => sel!(selectAll:),
    }
}

fn build_entry(
    mtm: MainThreadMarker,
    app: &NSApplication,
    target: &HaulMenuTarget,
    entry: &MenuEntry,
) -> Retained<NSMenuItem> {
    match entry {
        MenuEntry::Command { title, command, shortcut, to_window } => {
            let item = new_item(mtm, title, sel!(haulMenuAction:), Some(target.as_ref()), *shortcut);
            item.setTag(*command as isize | if *to_window { TO_WINDOW } else { 0 });
            item
        }
        MenuEntry::Standard { title, action, shortcut } => {
            new_item(mtm, title, standard_action(*action), None, *shortcut)
        }
        MenuEntry::Edit { title, edit } => {
            let item = new_item(mtm, title, edit_action(*edit), Some(target.as_ref()), edit.shortcut());
            let place = EDITS.iter().position(|e| e == edit).and_then(|i| isize::try_from(i).ok());
            item.setTag(EDIT_TAG + place.unwrap_or_default());
            item
        }
        MenuEntry::Services { title } => {
            let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
            app.setServicesMenu(Some(&menu));
            submenu_item(mtm, title, &menu)
        }
        MenuEntry::Separator => NSMenuItem::separatorItem(mtm),
    }
}

fn build_menu(
    mtm: MainThreadMarker,
    app: &NSApplication,
    target: &HaulMenuTarget,
    menu: &Menu,
) -> Retained<NSMenu> {
    let built = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(&menu.title));
    for entry in &menu.entries {
        built.addItem(&build_entry(mtm, app, target, entry));
    }
    match menu.role {
        MenuRole::Window => app.setWindowsMenu(Some(&built)),
        MenuRole::Help => app.setHelpMenu(Some(&built)),
        MenuRole::Plain => {}
    }
    built
}

pub(crate) fn install_desktop(menus: MenuBar, app_handlers: AppHandlers) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::warn!("install_macos_desktop called off the main thread");
        return;
    };
    let MenuBar { menus, dock } = menus;
    HANDLERS.with(|h| *h.borrow_mut() = Some(Rc::new(app_handlers)));
    DOCK_MENU.with(|d| *d.borrow_mut() = dock);
    let target = MENU_TARGET.with(|slot| {
        if let Some(existing) = slot.borrow().clone() {
            return existing;
        }
        let created = HaulMenuTarget::new(mtm);
        *slot.borrow_mut() = Some(created.clone());
        created
    });

    let app = NSApplication::sharedApplication(mtm);
    install_delegate_hooks(&app);
    // Haul's windows aren't documents: no tab bar, and no "Show Tab Bar" in the View menu.
    NSWindow::setAllowsAutomaticWindowTabbing(false, mtm);
    let main_menu = NSMenu::new(mtm);
    for menu in &menus {
        let built = build_menu(mtm, &app, &target, menu);
        main_menu.addItem(&submenu_item(mtm, &menu.title, &built));
    }
    app.setMainMenu(Some(&main_menu));
    tracing::debug!(menus = menus.len(), "installed the menu bar");
    // SAFETY: the target has the service's method and lives in `MENU_TARGET` for the app's life.
    unsafe { app.setServicesProvider(Some(target.as_ref())) };
}

fn install_delegate_hooks(app: &NSApplication) {
    let Some(delegate) = app.delegate() else {
        return;
    };
    let delegate_obj: &AnyObject = delegate.as_ref();
    let cls = delegate_obj.class();
    // SAFETY: function pointers cast to untyped `Imp` match their declared Obj-C signatures.
    let methods: [(Sel, Imp, &CStr); 4] = [
        (
            sel!(application:openURLs:),
            unsafe { std::mem::transmute::<OpenUrlsImp, Imp>(open_urls) },
            c"v@:@@",
        ),
        (
            sel!(applicationShouldHandleReopen:hasVisibleWindows:),
            unsafe { std::mem::transmute::<ReopenImp, Imp>(should_handle_reopen) },
            c"B@:@B",
        ),
        (sel!(applicationDockMenu:), unsafe { std::mem::transmute::<DockMenuImp, Imp>(dock_menu) }, c"@@:@"),
        (
            sel!(applicationShouldTerminate:),
            unsafe { std::mem::transmute::<ShouldTerminateImp, Imp>(should_terminate) },
            c"Q@:@",
        ),
    ];
    for (sel, imp, types) in methods {
        let _ = add_method(cls, sel, imp, types);
    }
}

/// The `NSWindow` of a winit window, on the main thread.
fn ns_window(handle: RawWindowHandle) -> Option<Retained<NSWindow>> {
    let RawWindowHandle::AppKit(appkit) = handle else {
        return None;
    };
    MainThreadMarker::new()?;
    // SAFETY: `appkit.ns_view` comes from the live winit window, used on the main thread.
    let view: &NSView = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
    view.window()
}

pub(crate) fn reveal_in_folder(path: &Path) -> io::Result<()> {
    let mut cmd = Command::new("/usr/bin/open");
    if path.is_dir() {
        cmd.arg(path);
    } else {
        cmd.arg("-R").arg(path);
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    // Reap asynchronously so revealing never blocks the UI thread or leaves zombies.
    let _ = std::thread::Builder::new().name("haul-reveal-reap".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn native_appearance(appearance: WindowAppearance) -> Option<Retained<NSAppearance>> {
    match appearance {
        WindowAppearance::System => None,
        // SAFETY: AppKit global appearance name constants are immutable statics.
        WindowAppearance::Dark => NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }),
        // SAFETY: AppKit global appearance name constants are immutable statics.
        WindowAppearance::Light => NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }),
    }
}

/// `AppKit` creates the title bar and native panels using the application's current appearance.
pub fn set_application_appearance(appearance: WindowAppearance) {
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm).setAppearance(native_appearance(appearance).as_deref());
    }
}

/// Keeps a background run's window (screenshots, automation) off the user's screen. macOS moves
/// a window placed outside every display back onto one, so everything it draws is made
/// transparent and click-through instead, and it is left out of Mission Control and window
/// cycling. It still renders, so snapshots and accessibility keep working.
pub(crate) fn conceal_window(handle: RawWindowHandle) {
    let Some(window) = ns_window(handle) else { return };
    // The window's own alpha belongs to Slint, which restores it after the first frame. The
    // frame view holds the title bar and the content, and nothing else sets its alpha.
    // SAFETY: The content view belongs to a live window on the main thread (`ns_window` checked);
    // its superview is AppKit's frame view, retained for this call.
    if let Some(frame) = window.contentView().and_then(|content| unsafe { content.superview() }) {
        frame.setAlphaValue(0.0);
    }
    window.setHasShadow(false);
    window.setIgnoresMouseEvents(true);
    window.setExcludedFromWindowsMenu(true);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient | NSWindowCollectionBehavior::IgnoresCycle,
    );
}

/// Lets the standard title and traffic lights sit over the same surface as Haul's toolbar.
pub fn set_title_bar_color(handle: RawWindowHandle, rgb: [u8; 3]) {
    if let Some(window) = ns_window(handle) {
        let [r, g, b] = rgb.map(|channel| f64::from(channel) / 255.0);
        let color = NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0);
        window.setTitlebarAppearsTransparent(true);
        window.setBackgroundColor(Some(&color));
    }
}

pub(crate) fn sync_window_appearance(handle: RawWindowHandle, appearance: WindowAppearance) {
    if let Some(window) = ns_window(handle) {
        window.setAppearance(native_appearance(appearance).as_deref());
    }
}

pub(crate) fn set_progress(progress: Progress) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let tile = app.dockTile();
    if progress.active_count > 0 {
        tile.setBadgeLabel(Some(&NSString::from_str(&progress.active_count.to_string())));
    } else {
        tile.setBadgeLabel(None);
    }

    DOCK_PROGRESS.with(|slot| {
        if progress.state == TaskbarState::None {
            if slot.borrow_mut().take().is_some() {
                tile.setContentView(None);
                tile.display();
            }
            return;
        }
        let mut guard = slot.borrow_mut();
        let view = guard.get_or_insert_with(|| {
            let size = tile.size();
            let rect = NSRect::new(NSPoint::new(0.0, 0.0), size);
            let container = NSView::initWithFrame(NSView::alloc(mtm), rect);
            let icon = NSImageView::initWithFrame(NSImageView::alloc(mtm), rect);
            let app_icon = app.applicationIconImage();
            icon.setImage(app_icon.as_deref());
            container.addSubview(&icon);

            let pad = (size.width * 0.08).max(8.0);
            let bar_rect =
                NSRect::new(NSPoint::new(pad, pad), NSSize::new((size.width - pad * 2.0).max(16.0), 14.0));
            let bar = NSProgressIndicator::initWithFrame(NSProgressIndicator::alloc(mtm), bar_rect);
            bar.setStyle(NSProgressIndicatorStyle::Bar);
            bar.setMinValue(0.0);
            bar.setMaxValue(1.0);
            container.addSubview(&bar);
            tile.setContentView(Some(&container));
            DockProgressView { container, bar }
        });
        let _ = &view.container;
        view.bar.setIndeterminate(progress.state == TaskbarState::Indeterminate);
        if progress.state != TaskbarState::Indeterminate {
            view.bar.setDoubleValue(progress.fraction.clamp(0.0, 1.0));
        }
        tile.display();
    });
}

pub(crate) fn app_running(bundle_id: &str) -> Option<bool> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id));
    if apps.is_empty() {
        return None;
    }
    Some(apps.iter().any(|a| a.isFinishedLaunching()))
}

pub(crate) fn app_for_bundle_id(bundle_id: &str) -> Option<PathBuf> {
    let url = NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
    url.path().map(|p| PathBuf::from(p.to_string()))
}

pub(crate) fn perform_service(service_name: &str, paths: &[PathBuf]) -> io::Result<()> {
    let name = service_name.to_owned();
    let paths = paths.to_vec();
    dispatch2::run_on_main(move |_mtm| {
        let items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
            .iter()
            .map(|p| {
                ProtocolObject::from_retained(NSURL::fileURLWithPath(&NSString::from_str(
                    &p.to_string_lossy(),
                )))
            })
            .collect();
        let pboard = NSPasteboard::pasteboardWithName(&NSString::from_str(SERVICE_PASTEBOARD));
        pboard.clearContents();
        if !pboard.writeObjects(&NSArray::from_retained_slice(&items)) {
            return Err(io::Error::other("could not write files to pasteboard"));
        }
        if NSPerformService(&NSString::from_str(&name), Some(&pboard)) {
            Ok(())
        } else {
            Err(io::Error::other(format!("the \u{201c}{name}\u{201d} service did not run")))
        }
    })
}

use objc2_app_kit::{
    NSDragOperation, NSDraggingContext, NSDraggingInfo, NSDraggingItem, NSDraggingSession, NSDraggingSource,
};

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "HaulFileDragSource"]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct FileDragSource;

    unsafe impl NSObjectProtocol for FileDragSource {}

    unsafe impl NSDraggingSource for FileDragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }
    }
);

/// Starts a Finder-compatible copy using each file's icon and URL.
pub fn drag_files(handle: RawWindowHandle, paths: &[PathBuf]) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let Some(window) = ns_window(handle) else { return false };
    let (Some(view), Some(event)) =
        (window.contentView(), NSApplication::sharedApplication(mtm).currentEvent())
    else {
        return false;
    };
    if !matches!(event.r#type(), NSEventType::LeftMouseDragged | NSEventType::LeftMouseDown) {
        return false;
    }
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let frame = NSRect::new(NSPoint::new(at.x - 16., at.y - 16.), NSSize::new(32., 32.));
    let items: Vec<_> = paths
        .iter()
        .filter(|p| p.exists())
        .filter_map(|p| {
            let url =
                NSURL::from_file_path(p).map(ProtocolObject::<dyn NSPasteboardWriting>::from_retained)?;
            let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), &url);
            let icon = NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(&p.to_string_lossy()));
            // SAFETY: AppKit accepts an NSImage as the contents of a dragging item.
            unsafe {
                item.setDraggingFrame_contents(frame, Some(&icon));
            }
            Some(item)
        })
        .collect();
    if items.is_empty() {
        return false;
    }
    // SAFETY: This NSObject subclass has no additional initialization beyond its empty ivars.
    let source: Retained<FileDragSource> =
        unsafe { msg_send![super(mtm.alloc::<FileDragSource>().set_ivars(())), init] };
    let _session = view.beginDraggingSessionWithItems_event_source(
        &NSArray::from_retained_slice(&items),
        &event,
        ProtocolObject::from_ref(&*source),
    );
    true
}

fn dropped_inputs(board: &NSPasteboard) -> Vec<String> {
    let mut links = Vec::new();
    let Some(items) = board.pasteboardItems() else { return links };
    for item in &items {
        // SAFETY: These pasteboard types are immutable AppKit string constants.
        if let Some(file) = unsafe { item.stringForType(NSPasteboardTypeFileURL) } {
            if let Some(path) =
                NSURL::URLWithString(&file).filter(|u| u.isFileURL()).and_then(|u| u.to_file_path())
                && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
            {
                links.push(path.to_string_lossy().into_owned());
            }
            continue;
        }
        let text = unsafe {
            item.stringForType(NSPasteboardTypeURL).or_else(|| item.stringForType(NSPasteboardTypeString))
        };
        let Some(text) = text else { continue };
        for word in text.to_string().split_whitespace() {
            if word.starts_with("http://")
                || word.starts_with("https://")
                || word.starts_with("ftp://")
                || word.starts_with("ftps://")
                || word.starts_with("sftp://")
                || word.starts_with("magnet:?")
            {
                links.push(word.to_owned());
            }
        }
    }
    links
}

type DragEntered = extern "C-unwind" fn(&AnyObject, Sel, &ProtocolObject<dyn NSDraggingInfo>) -> usize;
type DragPerform = extern "C-unwind" fn(&AnyObject, Sel, &ProtocolObject<dyn NSDraggingInfo>) -> Bool;

#[cfg(test)]
mod drop_tests {
    use objc2_app_kit::NSPasteboardItem;

    use super::*;

    #[test]
    fn the_drag_pasteboard_preserves_file_paths_and_accepts_web_links() {
        let board = NSPasteboard::pasteboardWithUniqueName();
        let make = |value: &str, ty: &NSString| {
            let item = NSPasteboardItem::new();
            assert!(item.setString_forType(&NSString::from_str(value), ty));
            ProtocolObject::<dyn NSPasteboardWriting>::from_retained(item)
        };
        // SAFETY: These are the immutable file, URL and text type constants from AppKit.
        let items = unsafe {
            [
                make("file:///tmp/seed%20list.torrent", NSPasteboardTypeFileURL),
                make("file:///tmp/unrelated.txt", NSPasteboardTypeFileURL),
                make("https://example.com/notes", NSPasteboardTypeURL),
                make("second https://example.com/data", NSPasteboardTypeString),
            ]
        };
        assert!(board.writeObjects(&NSArray::from_retained_slice(&items)));
        let inputs = dropped_inputs(&board);
        board.clearContents();
        assert_eq!(
            inputs,
            ["/tmp/seed list.torrent", "https://example.com/notes", "https://example.com/data"]
        );
    }
}

extern "C-unwind" fn enter_links(
    _view: &AnyObject,
    _cmd: Sel,
    info: &ProtocolObject<dyn NSDraggingInfo>,
) -> usize {
    guarded("enter links", || {
        if dropped_inputs(&info.draggingPasteboard()).is_empty() { 0 } else { NSDragOperation::Copy.0 }
    })
    .unwrap_or(0)
}

extern "C-unwind" fn perform_links(
    _view: &AnyObject,
    _cmd: Sel,
    info: &ProtocolObject<dyn NSDraggingInfo>,
) -> Bool {
    Bool::new(
        guarded("drop links", || {
            let links = dropped_inputs(&info.draggingPasteboard());
            let Some(h) = handlers() else { return false };
            if links.is_empty() {
                return false;
            }
            (h.on_open_urls)(links);
            true
        })
        .unwrap_or(false),
    )
}

/// Registers the main library window for edits and incoming file, URL and text drags.
pub fn install_link_drops(handle: RawWindowHandle) {
    let Some(window) = ns_window(handle) else { return };
    let Some(view) = window.contentView() else { return };
    LIBRARY_WINDOW.set(Some(window.windowNumber()));
    let cls = view.class();
    // SAFETY: The selectors' AppKit signatures on 64-bit macOS match the typed C functions.
    // add_method only adds overrides on winit's concrete view class. Other windows keep their
    // native file destination on NSWindow unless this view is registered for text or URLs.
    unsafe {
        add_method(
            cls,
            sel!(draggingEntered:),
            std::mem::transmute::<DragEntered, Imp>(enter_links),
            c"Q@:@",
        );
        add_method(
            cls,
            sel!(draggingUpdated:),
            std::mem::transmute::<DragEntered, Imp>(enter_links),
            c"Q@:@",
        );
        let encoding = if cfg!(target_arch = "aarch64") { c"B@:@" } else { c"c@:@" };
        add_method(
            cls,
            sel!(performDragOperation:),
            std::mem::transmute::<DragPerform, Imp>(perform_links),
            encoding,
        );
        view.registerForDraggedTypes(&NSArray::from_slice(&[
            NSPasteboardTypeFileURL,
            NSPasteboardTypeURL,
            NSPasteboardTypeString,
        ]));
    }
}

/// Notification Center for an installed Mac app. Each request carries its own actions so it
/// can still be opened from Notification Center after Haul has relaunched. A request's slot is
/// its identifier: a later one in the same slot replaces it, and slots that share the part
/// before a `:` stack together in Notification Center.
pub mod notifications {
    use std::{
        cell::RefCell,
        collections::BTreeSet,
        ptr::NonNull,
        sync::{OnceLock, mpsc},
    };

    use block2::{DynBlock, RcBlock};
    use objc2::{
        AnyThread, define_class, msg_send,
        rc::Retained,
        runtime::{Bool, ProtocolObject},
    };
    use objc2_foundation::{
        NSArray, NSBundle, NSDictionary, NSError, NSObject, NSObjectProtocol, NSSet, NSString,
    };
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
        UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
        UNNotificationContent, UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
        UNNotificationRequest, UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    static REPLY: OnceLock<fn(String)> = OnceLock::new();
    thread_local! {
        static DELEGATE: RefCell<Option<Retained<Delegate>>> = const { RefCell::new(None) };
        static CATEGORIES: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "HaulNotificationDelegate"]
        #[ivars = ()]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}
        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            // Haul only posts while its window isn't in front, so a banner is wanted even when
            // Haul is the active app (the window closed to the menu bar, say). Without this
            // macOS files such a notification silently.
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                done.call((PRESENTED,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn received_response(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                done: &DynBlock<dyn Fn()>,
            ) {
                super::guarded("notification response", || {
                    let action = response.actionIdentifier();
                    let content = response.notification().request().content();
                    if let Some(callback) = REPLY.get()
                        && let Some(reply) = action_value(&content, &action)
                    {
                        callback(reply);
                    }
                });
                done.call(());
            }
        }
    );

    /// How a notification shows while Haul is the active app: as it would otherwise.
    const PRESENTED: UNNotificationPresentationOptions = UNNotificationPresentationOptions::Banner
        .union(UNNotificationPresentationOptions::List)
        .union(UNNotificationPresentationOptions::Sound);

    pub fn available() -> bool {
        let bundle = NSBundle::mainBundle();
        bundle.bundleIdentifier().is_some()
            && std::path::Path::new(&bundle.bundlePath().to_string())
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    }

    pub fn install(reply: fn(String)) {
        if !available() {
            return;
        }
        let _ = REPLY.set(reply);
        DELEGATE.with_borrow_mut(|slot| {
            let delegate = slot.get_or_insert_with(|| {
                let alloc = Delegate::alloc().set_ivars(());
                // SAFETY: Delegate inherits NSObject's initializer and has empty ivars.
                unsafe { msg_send![super(alloc), init] }
            });
            UNUserNotificationCenter::currentNotificationCenter()
                .setDelegate(Some(ProtocolObject::from_ref(&**delegate)));
        });
    }

    /// Called only on the notification worker. The first request may wait for the user's choice.
    pub fn authorized() -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        let completion = RcBlock::new(move |granted: Bool, error: *mut NSError| {
            // SAFETY: Cocoa supplies either nil or a live NSError for this callback.
            if let Some(error) = unsafe { error.as_ref() } {
                tracing::debug!(code = error.code(), "Notification Center refused Haul");
            }
            let _ = tx.send(granted.as_bool());
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &completion,
            );
        rx.recv().unwrap_or(false)
    }

    fn action_value(content: &UNNotificationContent, action: &NSString) -> Option<String> {
        Some(content.userInfo().objectForKey(action)?.downcast::<NSString>().ok()?.to_string())
    }

    /// What one notification says and where it goes.
    #[derive(Debug, Clone, Copy)]
    pub struct Notice<'a> {
        pub title: &'a str,
        pub body: &'a str,
        /// Replaces the delivered notification in the same slot.
        pub slot: &'a str,
        pub sound: bool,
        /// What clicking the notification itself sends back.
        pub default: Option<&'a str>,
        /// Buttons: label and what each sends back.
        pub actions: &'a [(String, String)],
    }

    fn request(
        notice: &Notice<'_>,
    ) -> (Retained<UNNotificationRequest>, Option<Retained<UNNotificationCategory>>) {
        let Notice { title, body, slot, sound, default, actions } = *notice;
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setThreadIdentifier(&NSString::from_str(slot.split(':').next().unwrap_or(slot)));
        if sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }
        let mut keys = Vec::new();
        let mut values = Vec::new();
        let mut buttons = Vec::new();
        if let Some(default) = default {
            // SAFETY: This immutable system constant lives for the lifetime of the app.
            keys.push(unsafe { UNNotificationDefaultActionIdentifier }.to_string());
            values.push(NSString::from_str(default));
        }
        for (index, (label, action)) in actions.iter().enumerate() {
            let id = format!("action-{index}");
            buttons.push(UNNotificationAction::actionWithIdentifier_title_options(
                &NSString::from_str(&id),
                &NSString::from_str(label),
                UNNotificationActionOptions::empty(),
            ));
            keys.push(id);
            values.push(NSString::from_str(action));
        }
        let category = (!buttons.is_empty()).then(|| {
            let id = actions.iter().map(|(title, _)| title.as_str()).collect::<Vec<_>>().join("|");
            let category = NSString::from_str(&id);
            content.setCategoryIdentifier(&category);
            UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                &category,
                &NSArray::from_retained_slice(&buttons),
                &NSArray::new(),
                UNNotificationCategoryOptions::empty(),
            )
        });
        let keys: Vec<_> = keys.iter().map(|s| NSString::from_str(s)).collect();
        let keys: Vec<_> = keys.iter().map(|s| &**s).collect();
        let info = NSDictionary::<NSString, NSString>::from_retained_objects(&keys, &values);
        // SAFETY: Only property-list strings are stored in userInfo. Erasure matches the API's untyped dictionary.
        unsafe {
            content.setUserInfo(&Retained::cast_unchecked(info));
        }
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(slot),
            &content,
            None,
        );
        (request, category)
    }

    /// Takes every delivered notification out of Notification Center: the user is looking at
    /// Haul, which shows the same news itself.
    pub fn clear() {
        if available() {
            UNUserNotificationCenter::currentNotificationCenter().removeAllDeliveredNotifications();
        }
    }

    pub fn post(notice: &Notice<'_>) {
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let (request, category) = request(notice);
        if let Some(category) = category
            && CATEGORIES.with_borrow_mut(|known| known.insert(category.identifier().to_string()))
        {
            // Previously delivered notifications may still use categories from the last launch.
            let (tx, rx) = mpsc::sync_channel(1);
            let merge = RcBlock::new(move |existing: NonNull<NSSet<UNNotificationCategory>>| {
                // SAFETY: Notification Center supplies a live set for the duration of this callback.
                let all = unsafe { existing.as_ref() }.setByAddingObject(&category);
                UNUserNotificationCenter::currentNotificationCenter().setNotificationCategories(&all);
                let _ = tx.send(());
            });
            center.getNotificationCategoriesWithCompletionHandler(&merge);
            let _ = rx.recv();
        }
        let posted = RcBlock::new(|error: *mut NSError| {
            // SAFETY: Cocoa supplies either nil or a live NSError for this callback.
            if let Some(error) = unsafe { error.as_ref() } {
                tracing::warn!(code = error.code(), "could not post a desktop notification");
            } else {
                tracing::debug!("Notification Center took the notification");
            }
        });
        center.addNotificationRequest_withCompletionHandler(&request, Some(&posted));
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn notification_center_keeps_actions_with_the_file_that_finished() {
            let actions = [("Open".into(), "open-almond".into()), ("Reveal".into(), "reveal-almond".into())];
            let almond = Notice {
                title: "Finished",
                body: "almond.txt",
                slot: "task:1",
                sound: true,
                default: Some("show-almond"),
                actions: &actions,
            };
            let (first, Some(category)) = request(&almond) else {
                panic!("completion needs its action category");
            };
            let birch = Notice {
                body: "birch.txt",
                slot: "task:2",
                default: Some("show-birch"),
                actions: &[],
                ..almond
            };
            let (second, _) = request(&birch);
            let content = first.content();
            assert_eq!(content.categoryIdentifier(), category.identifier());
            assert_eq!(content.body().to_string(), "almond.txt");
            let buttons = category.actions();
            assert_eq!(buttons.len(), 2);
            for (button, (label, reply)) in buttons.iter().zip(&actions) {
                assert_eq!(button.title().to_string(), *label);
                assert_eq!(action_value(&content, &button.identifier()).as_ref(), Some(reply));
                assert!(action_value(&second.content(), &button.identifier()).is_none());
            }
            // SAFETY: This is Notification Center's immutable default-action identifier.
            let default = unsafe { UNNotificationDefaultActionIdentifier };
            assert_eq!(action_value(&content, default).as_deref(), Some("show-almond"));
            assert_eq!(action_value(&second.content(), default).as_deref(), Some("show-birch"));
        }

        #[test]
        fn a_later_notice_in_the_same_slot_replaces_the_first_and_stacks_with_its_kind() {
            let one = Notice {
                title: "Download finished",
                body: "almond.txt",
                slot: "finished",
                sound: true,
                default: None,
                actions: &[],
            };
            let two =
                Notice { title: "2 downloads finished", body: "birch.txt, almond.txt", sound: false, ..one };
            let failed = Notice { title: "Download failed", slot: "task:7", ..one };
            let (first, _) = request(&one);
            let (update, _) = request(&two);
            let (other, _) = request(&failed);
            // Notification Center replaces a delivered request that has the same identifier.
            assert_eq!(first.identifier(), update.identifier());
            assert_ne!(first.identifier(), other.identifier());
            assert_eq!(other.content().threadIdentifier().to_string(), "task");
            assert_eq!(first.content().threadIdentifier().to_string(), "finished");
            assert!(first.content().sound().is_some());
            assert!(update.content().sound().is_none(), "an update arrives quietly");
        }
    }
}
