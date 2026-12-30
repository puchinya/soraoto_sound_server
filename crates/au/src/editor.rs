//! macOS AppKit main-thread `NSWindow` host for Audio Unit native Cocoa / AUv3 / AUGenericView editors.
use crate::ffi::*;
use block2::RcBlock;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, ProtocolObject},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventModifierFlags, NSMenu,
    NSMenuItem, NSNormalWindowLevel, NSView, NSViewController, NSViewFrameDidChangeNotification,
    NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString,
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    static kCFRunLoopDefaultMode: CFStringRef;
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: u8) -> i32;
    fn CFRunLoopSourceCreate(
        allocator: CFAllocatorRef,
        order: CFIndex,
        context: *mut CFRunLoopSourceContext,
    ) -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: CFStringRef);
    fn CFRunLoopSourceSignal(source: *mut c_void);
    fn CFRunLoopWakeUp(rl: *mut c_void);
}

#[repr(C)]
struct CFRunLoopSourceContext {
    version: CFIndex,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
    hash: *const c_void,
    schedule: *const c_void,
    cancel: *const c_void,
    perform: extern "C" fn(*mut c_void),
}

struct MainDispatcher {
    run_loop: usize,
    source: usize,
    queue: Mutex<VecDeque<(Box<dyn FnOnce() + Send>, mpsc::Sender<()>)>>,
}

static MAIN_DISPATCHER: OnceLock<MainDispatcher> = OnceLock::new();
static MAIN_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

extern "C" fn perform_main_jobs(_info: *mut c_void) {
    let Some(dispatcher) = MAIN_DISPATCHER.get() else {
        return;
    };
    // Run one job per CFRunLoopSource0 turn and re-signal if more are queued so plugin
    // frameworks (e.g. JUCE's own CFRunLoopSource0) can interleave between host calls.
    let (next, has_more) = {
        let mut queue = dispatcher.queue.lock().unwrap();
        let next = queue.pop_front();
        let has_more = !queue.is_empty();
        (next, has_more)
    };
    if has_more {
        unsafe { CFRunLoopSourceSignal(dispatcher.source as *mut c_void) };
    }
    if let Some((job, done)) = next {
        job();
        let _ = done.send(());
    }
}

/// Runs `f` synchronously on macOS `com.apple.main-thread` via a `CFRunLoopSource0` (NOT GCD's
/// `dispatch_get_main_queue()`).
///
/// Using `CFRunLoopSource0` avoids both:
/// 1. Worker-thread `AudioComponentInstanceDispose` racing with JUCE's `CFRunLoopSource0` (`SIGBUS`), and
/// 2. Deadlocking plugins (such as Spitfire LABS) whose teardown waits on a worker thread that
///    dispatches back to `dispatch_get_main_queue()`.
pub fn run_on_main<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(f: F) -> T {
    if MainThreadMarker::new().is_some() || !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return f();
    }
    let Some(dispatcher) = MAIN_DISPATCHER.get() else {
        return f();
    };
    let (tx, rx) = mpsc::channel();
    let result_slot: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
    let slot_clone = Arc::clone(&result_slot);
    let job: Box<dyn FnOnce() + Send> = Box::new(move || {
        let val = f();
        *slot_clone.lock().unwrap() = Some(val);
    });
    dispatcher.queue.lock().unwrap().push_back((job, tx));
    unsafe {
        CFRunLoopSourceSignal(dispatcher.source as *mut c_void);
        CFRunLoopWakeUp(dispatcher.run_loop as *mut c_void);
    }
    let _ = rx.recv();
    result_slot
        .lock()
        .unwrap()
        .take()
        .expect("main-thread job must produce a result")
}

/// Computes a new window frame keeping the top-left corner fixed when the content size changes.
fn frame_for_content_size_anchored_top_left(
    current_frame: NSRect,
    target_frame_size: NSSize,
) -> NSRect {
    let delta_h = target_frame_size.height - current_frame.size.height;
    NSRect::new(
        NSPoint::new(current_frame.origin.x, current_frame.origin.y - delta_h),
        target_frame_size,
    )
}

struct AuEditorDelegateIvars {
    instance_key: u64,
    resizing_window: Cell<bool>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "SoraotoAuEditorDelegate"]
    #[ivars = AuEditorDelegateIvars]
    struct AuEditorDelegate;

    unsafe impl NSObjectProtocol for AuEditorDelegate {}

    unsafe impl NSWindowDelegate for AuEditorDelegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let key = self.ivars().instance_key;
            WINDOWS.with(|map| {
                if let Ok(mut guard) = map.try_borrow_mut()
                    && let Some(open) = guard.remove(&key)
                {
                    open.detach_without_closing();
                }
            });
        }
    }

    impl AuEditorDelegate {
        #[unsafe(method(viewFrameDidChange:))]
        fn view_frame_did_change(&self, _notification: &NSNotification) {
            if self.ivars().resizing_window.get() {
                return;
            }
            let key = self.ivars().instance_key;
            let update: Option<(Retained<NSWindow>, NSSize)> = WINDOWS.with(|map| {
                let Ok(guard) = map.try_borrow() else {
                    return None;
                };
                let open = guard.get(&key)?;
                if open.window.inLiveResize() {
                    return None;
                }
                let view_size = open.view.frame().size;
                if !view_size.width.is_finite()
                    || !view_size.height.is_finite()
                    || view_size.width < 100.0
                    || view_size.height < 80.0
                {
                    return None;
                }
                let content_size = open.window.contentRectForFrameRect(open.window.frame()).size;
                if (view_size.width - content_size.width).abs() < 1.0
                    && (view_size.height - content_size.height).abs() < 1.0
                {
                    return None;
                }
                Some((open.window.clone(), view_size))
            });

            if let Some((window, view_size)) = update {
                self.ivars().resizing_window.set(true);
                let current_frame = window.frame();
                let target_frame_size = window
                    .frameRectForContentRect(NSRect::new(NSPoint::new(0.0, 0.0), view_size))
                    .size;
                let new_frame =
                    frame_for_content_size_anchored_top_left(current_frame, target_frame_size);
                window.setFrame_display(new_frame, true);
                self.ivars().resizing_window.set(false);
            }
        }
    }
);

impl AuEditorDelegate {
    fn new(mtm: MainThreadMarker, instance_key: u64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AuEditorDelegateIvars {
            instance_key,
            resizing_window: Cell::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }
}

struct OpenWindow {
    window: Retained<NSWindow>,
    view: Retained<NSView>,
    delegate: Retained<AuEditorDelegate>,
    _view_controller: Option<Retained<NSViewController>>,
    _factory: Option<Retained<AnyObject>>,
}

impl OpenWindow {
    fn detach_without_closing(self) {
        let center = NSNotificationCenter::defaultCenter();
        unsafe {
            center.removeObserver(&self.delegate);
        }
        self.window.setDelegate(None);
        self.window.setContentView(None);
    }

    fn detach_and_close(self) {
        let window = self.window.clone();
        self.detach_without_closing();
        window.close();
    }
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u64, OpenWindow>> = RefCell::new(HashMap::new());
}

/// Installs standard Edit (Cmd+C/V/X/A/Z/Shift+Cmd+Z) and Window (Cmd+W/M) menu shortcuts on
/// `NSApplication` so text fields and preset search boxes inside plugin UIs respond to standard
/// macOS editing shortcuts even under `Accessory` activation policy.
fn install_main_menu(mtm: MainThreadMarker, app: &NSApplication) {
    let main_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));

    // Item 0 is always treated as the application menu by AppKit.
    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Soraoto"));
    app_item.setSubmenu(Some(&app_menu));
    main_menu.addItem(&app_item);

    // Edit menu (routes via responder chain because target is nil).
    let edit_item = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Edit"));
    let add_item = |menu: &NSMenu,
                    title: &str,
                    action: objc2::runtime::Sel,
                    key: &str,
                    modifiers: Option<NSEventModifierFlags>| {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        };
        if let Some(mask) = modifiers {
            item.setKeyEquivalentModifierMask(mask);
        }
        menu.addItem(&item);
    };

    add_item(&edit_menu, "Undo", sel!(undo:), "z", None);
    add_item(
        &edit_menu,
        "Redo",
        sel!(redo:),
        "z",
        Some(NSEventModifierFlags::Command | NSEventModifierFlags::Shift),
    );
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(&edit_menu, "Cut", sel!(cut:), "x", None);
    add_item(&edit_menu, "Copy", sel!(copy:), "c", None);
    add_item(&edit_menu, "Paste", sel!(paste:), "v", None);
    add_item(&edit_menu, "Delete", sel!(delete:), "", None);
    add_item(&edit_menu, "Select All", sel!(selectAll:), "a", None);
    edit_item.setSubmenu(Some(&edit_menu));
    main_menu.addItem(&edit_item);

    // Window menu (Cmd+W to close editor window, Cmd+M to minimize).
    let window_item = NSMenuItem::new(mtm);
    let window_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Window"));
    add_item(&window_menu, "Close", sel!(performClose:), "w", None);
    add_item(&window_menu, "Minimize", sel!(performMiniaturize:), "m", None);
    window_item.setSubmenu(Some(&window_menu));
    main_menu.addItem(&window_item);

    app.setMainMenu(Some(&main_menu));
}

/// Runs the AppKit `NSApplication` main run loop with `Accessory` policy (hidden from macOS Dock).
/// Must be called on the main thread when `soraoto-au` is hosting live plugin instances.
///
/// `on_ready` is invoked **after** `NSApplication` and the `CFRunLoopSource0` main-thread dispatcher
/// are initialized, so spawned worker threads can never race ahead and instantiate plugins off the
/// main thread.
pub fn run_appkit_main_loop(on_ready: impl FnOnce()) -> ! {
    let mtm = MainThreadMarker::new().expect("AppKit run loop must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    install_main_menu(mtm, &app);

    let run_loop = unsafe { CFRunLoopGetMain() };
    let mut ctx = CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: ptr::null(),
        release: ptr::null(),
        copy_description: ptr::null(),
        equal: ptr::null(),
        hash: ptr::null(),
        schedule: ptr::null(),
        cancel: ptr::null(),
        perform: perform_main_jobs,
    };
    let source = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &mut ctx) };
    assert!(!source.is_null(), "CFRunLoopSourceCreate failed");
    unsafe { CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes) };
    let _ = MAIN_DISPATCHER.set(MainDispatcher {
        run_loop: run_loop as usize,
        source: source as usize,
        queue: Mutex::new(VecDeque::new()),
    });

    MAIN_LOOP_RUNNING.store(true, Ordering::Release);
    on_ready();
    app.run();
    std::process::exit(0);
}

/// Opens (or brings to front) the native AU editor window for `instance_key` on the main thread.
pub fn open_editor_window(instance_key: u64, unit: AudioUnit, title: &str) -> Result<(), String> {
    if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return Err("AppKit main loop is not active in this process".into());
    }
    let unit_addr = unit as usize;
    let title = title.to_string();
    run_on_main(move || open_on_main(instance_key, unit_addr as AudioUnit, &title))
}

/// Returns whether the native AU editor window for `instance_key` is currently visible.
pub fn is_window_open(instance_key: u64) -> bool {
    if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return false;
    }
    run_on_main(move || {
        WINDOWS.with(|map| {
            let mut map = map.borrow_mut();
            let visible = map.get(&instance_key).is_some_and(|w| w.window.isVisible());
            if !visible
                && let Some(stale) = map.remove(&instance_key)
            {
                stale.detach_and_close();
            }
            visible
        })
    })
}

/// Synchronously closes and detaches the native AU editor window for `instance_key` before disposing its `AudioUnit`.
pub fn close_editor_window(instance_key: u64) {
    if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return;
    }
    run_on_main(move || {
        WINDOWS.with(|map| {
            if let Some(open) = map.borrow_mut().remove(&instance_key) {
                open.detach_and_close();
            }
        });
    });
}

fn resolve_initial_size(view_frame: NSSize, preferred: Option<NSSize>) -> (f64, f64) {
    let pref = preferred.unwrap_or(NSSize::new(0.0, 0.0));
    let raw_w = if view_frame.width >= 200.0 {
        view_frame.width
    } else if pref.width >= 200.0 {
        pref.width
    } else {
        640.0
    };
    let raw_h = if view_frame.height >= 120.0 {
        view_frame.height
    } else if pref.height >= 120.0 {
        pref.height
    } else {
        400.0
    };
    (raw_w, raw_h)
}

fn open_on_main(instance_key: u64, unit: AudioUnit, title: &str) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or_else(|| "not on main thread".to_string())?;
    let app = NSApplication::sharedApplication(mtm);

    // If window already exists and is visible, just bring it to front.
    let already = WINDOWS.with(|map| {
        let mut map = map.borrow_mut();
        if let Some(existing) = map.get(&instance_key)
            && existing.window.isVisible()
        {
            existing.window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            return true;
        }
        if let Some(stale) = map.remove(&instance_key) {
            stale.detach_and_close();
        }
        false
    });
    if already {
        return Ok(());
    }

    let created = create_au_view(unit)?;
    let preferred = created
        .view_controller
        .as_ref()
        .map(|vc| vc.preferredContentSize());
    let (width, height) = resolve_initial_size(created.view.frame().size, preferred);

    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // Prevent double-free when the user clicks the red close button.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(title));
    // Use normal window level so plugin file panels, auth popups, and other apps are never obscured.
    window.setLevel(NSNormalWindowLevel);

    let delegate = AuEditorDelegate::new(mtm, instance_key);
    let delegate_proto = ProtocolObject::from_ref(&*delegate);
    window.setDelegate(Some(delegate_proto));

    created.view.setPostsFrameChangedNotifications(true);
    window.setContentView(Some(&created.view));

    let center = NSNotificationCenter::defaultCenter();
    unsafe {
        center.addObserver_selector_name_object(
            &delegate,
            sel!(viewFrameDidChange:),
            Some(NSViewFrameDidChangeNotification),
            Some(&created.view),
        );
    }

    window.center();
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    WINDOWS.with(|map| {
        map.borrow_mut().insert(
            instance_key,
            OpenWindow {
                window,
                view: created.view,
                delegate,
                _view_controller: created.view_controller,
                _factory: created.factory,
            },
        );
    });
    Ok(())
}

struct CreatedAuView {
    view: Retained<NSView>,
    view_controller: Option<Retained<NSViewController>>,
    factory: Option<Retained<AnyObject>>,
}

/// Attempts to instantiate a native AU editor view in order:
/// 1. AUv2 Cocoa view via `kAudioUnitProperty_CocoaUI`
/// 2. AUv3 custom view controller via `kAudioUnitProperty_RequestViewController`
///    (`AUAudioUnit::requestViewControllerWithCompletionHandler:`)
/// 3. Apple's universal `AUGenericView` from `CoreAudioKit`.
fn create_au_view(unit: AudioUnit) -> Result<CreatedAuView, String> {
    if let Some((view, factory)) = try_cocoa_ui_view(unit) {
        return Ok(CreatedAuView {
            view,
            view_controller: None,
            factory: Some(factory),
        });
    }
    if let Some((view, vc)) = try_auv3_view_controller(unit) {
        return Ok(CreatedAuView {
            view,
            view_controller: Some(vc),
            factory: None,
        });
    }
    if let Some(view) = try_generic_au_view(unit) {
        return Ok(CreatedAuView {
            view,
            view_controller: None,
            factory: None,
        });
    }
    Err("Audio Unit does not provide a Cocoa view, AUv3 view controller, or AUGenericView".into())
}

/// Wrapper to transfer a retained `NSViewController` pointer back from an AUv3 completion queue
/// to the main thread before calling AppKit UI methods (`view()`).
struct SendViewController(Retained<NSViewController>);
unsafe impl Send for SendViewController {}

fn try_auv3_view_controller(unit: AudioUnit) -> Option<(Retained<NSView>, Retained<NSViewController>)> {
    let done = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let slot: Arc<Mutex<Option<SendViewController>>> = Arc::new(Mutex::new(None));

    let done_cb = Arc::clone(&done);
    let cancelled_cb = Arc::clone(&cancelled);
    let slot_cb = Arc::clone(&slot);

    let block = RcBlock::new(move |vc_ptr: *mut NSViewController| {
        if !cancelled_cb.load(Ordering::Acquire) && !vc_ptr.is_null() {
            // Objective-C completion handler arguments follow +0 convention; retain to take ownership.
            if let Some(vc) = unsafe { Retained::retain(vc_ptr) } {
                *slot_cb.lock().unwrap() = Some(SendViewController(vc));
            }
        }
        done_cb.store(true, Ordering::Release);
        if let Some(dispatcher) = MAIN_DISPATCHER.get() {
            unsafe { CFRunLoopWakeUp(dispatcher.run_loop as *mut c_void) };
        }
    });

    let block_ptr: *const c_void = (&*block as *const block2::Block<dyn Fn(*mut NSViewController)>)
        .cast::<c_void>();
    let st = unsafe {
        AudioUnitSetProperty(
            unit,
            kAudioUnitProperty_RequestViewController,
            kAudioUnitScope_Global,
            0,
            &block_ptr as *const *const c_void as *const c_void,
            size_of::<*const c_void>() as u32,
        )
    };
    if st != 0 {
        cancelled.store(true, Ordering::Release);
        return None;
    }

    // Pump the main run loop so out-of-process AUv3 XPC view services can deliver the controller
    // without deadlocking the main thread.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done.load(Ordering::Acquire) && Instant::now() < deadline {
        unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.02, 1);
        }
    }
    if !done.load(Ordering::Acquire) {
        cancelled.store(true, Ordering::Release);
        return None;
    }

    let vc = slot.lock().unwrap().take()?.0;
    let view = vc.view();
    Some((view, vc))
}

fn try_cocoa_ui_view(unit: AudioUnit) -> Option<(Retained<NSView>, Retained<AnyObject>)> {
    let mut prop_size: u32 = 0;
    let mut writable: u8 = 0;
    let st = unsafe {
        AudioUnitGetPropertyInfo(
            unit,
            kAudioUnitProperty_CocoaUI,
            kAudioUnitScope_Global,
            0,
            &mut prop_size,
            &mut writable,
        )
    };
    if st != 0 || (prop_size as usize) < size_of::<AudioUnitCocoaViewInfo>() {
        return None;
    }

    let mut raw_buf = vec![0u8; prop_size as usize];
    let st = unsafe {
        AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_CocoaUI,
            kAudioUnitScope_Global,
            0,
            raw_buf.as_mut_ptr() as *mut c_void,
            &mut prop_size,
        )
    };
    if st != 0 {
        return None;
    }

    let info = unsafe { &*(raw_buf.as_ptr() as *const AudioUnitCocoaViewInfo) };
    let bundle_url = unsafe { CfOwned::from_raw(info.bundle_location) }?;
    let class_count = ((prop_size as usize).saturating_sub(size_of::<CFURLRef>())) / size_of::<CFStringRef>();
    if class_count == 0 {
        return None;
    }

    let class_ptrs = unsafe { std::slice::from_raw_parts(info.view_class.as_ptr(), class_count) };
    let owned_classes: Vec<CfOwned> = class_ptrs
        .iter()
        .filter_map(|&p| unsafe { CfOwned::from_raw(p) })
        .collect();
    let first_class = owned_classes.first()?;

    let ns_bundle_cls = AnyClass::get(c"NSBundle")?;
    let bundle: Option<Retained<AnyObject>> = unsafe {
        msg_send![ns_bundle_cls, bundleWithURL: bundle_url.as_ptr()]
    };
    let bundle = bundle?;
    let view_factory_cls: *const AnyClass = unsafe {
        msg_send![&*bundle, classNamed: first_class.as_ptr()]
    };
    if view_factory_cls.is_null() {
        return None;
    }

    let factory_alloc: *mut AnyObject = unsafe { msg_send![view_factory_cls, alloc] };
    if factory_alloc.is_null() {
        return None;
    }
    let factory_raw: *mut AnyObject = unsafe { msg_send![factory_alloc, init] };
    let factory = unsafe { Retained::from_raw(factory_raw) }?;

    let responds: Bool = unsafe {
        msg_send![&*factory, respondsToSelector: sel!(uiViewForAudioUnit:withSize:)]
    };
    if !responds.as_bool() {
        return None;
    }

    let preferred = NSSize::new(640.0, 400.0);
    let view: Option<Retained<NSView>> = unsafe {
        msg_send![&*factory, uiViewForAudioUnit: unit, withSize: preferred]
    };
    view.map(|v| (v, factory))
}

fn try_generic_au_view(unit: AudioUnit) -> Option<Retained<NSView>> {
    let cls = AnyClass::get(c"AUGenericView")?;
    let alloc: *mut AnyObject = unsafe { msg_send![cls, alloc] };
    if alloc.is_null() {
        return None;
    }
    let raw: *mut NSView = unsafe { msg_send![alloc, initWithAudioUnit: unit] };
    let view = unsafe { Retained::from_raw(raw) }?;
    let _: () = unsafe { msg_send![&*view, setShowsExpertParameters: Bool::YES] };
    Some(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_left_anchor_adjusts_origin_y_when_height_changes() {
        let current = NSRect::new(NSPoint::new(100.0, 200.0), NSSize::new(600.0, 400.0));
        // Growing taller by 100pt moves bottom-left origin down by 100pt so top edge (600) stays fixed.
        let taller = frame_for_content_size_anchored_top_left(current, NSSize::new(700.0, 500.0));
        assert_eq!(taller.origin.x, 100.0);
        assert_eq!(taller.origin.y, 100.0);
        assert_eq!(taller.size.width, 700.0);
        assert_eq!(taller.size.height, 500.0);
        assert_eq!(taller.origin.y + taller.size.height, current.origin.y + current.size.height);
    }

    #[test]
    fn initial_size_prefers_view_frame_then_vc_preferred_then_default() {
        assert_eq!(
            resolve_initial_size(NSSize::new(800.0, 500.0), Some(NSSize::new(400.0, 300.0))),
            (800.0, 500.0)
        );
        assert_eq!(
            resolve_initial_size(NSSize::new(0.0, 0.0), Some(NSSize::new(720.0, 480.0))),
            (720.0, 480.0)
        );
        assert_eq!(
            resolve_initial_size(NSSize::new(50.0, 40.0), Some(NSSize::new(0.0, 0.0))),
            (640.0, 400.0)
        );
    }
}
