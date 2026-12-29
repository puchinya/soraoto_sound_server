//! macOS AppKit main-thread `NSWindow` host for Audio Unit native Cocoa / AUGenericView editors.
use crate::ffi::*;
use objc2::{
    MainThreadMarker, MainThreadOnly, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSView, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFRunLoopGetMain() -> *mut c_void;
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
    let result_slot: std::sync::Arc<Mutex<Option<T>>> = std::sync::Arc::new(Mutex::new(None));
    let slot_clone = std::sync::Arc::clone(&result_slot);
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

struct OpenWindow {
    window: Retained<NSWindow>,
    _view: Retained<NSView>,
    _factory: Option<Retained<AnyObject>>,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u64, OpenWindow>> = RefCell::new(HashMap::new());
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
            if !visible {
                map.remove(&instance_key);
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
                open.window.setContentView(None);
                open.window.close();
            }
        });
    });
}

fn open_on_main(instance_key: u64, unit: AudioUnit, title: &str) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or_else(|| "not on main thread".to_string())?;
    let app = NSApplication::sharedApplication(mtm);

    // If window already exists, just bring it to front.
    let already = WINDOWS.with(|map| {
        if let Some(existing) = map.borrow().get(&instance_key) {
            existing.window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            true
        } else {
            false
        }
    });
    if already {
        return Ok(());
    }

    let (view, factory) = create_au_view(unit)?;
    let frame = view.frame();
    let width = if frame.size.width >= 200.0 { frame.size.width } else { 640.0 };
    let height = if frame.size.height >= 120.0 { frame.size.height } else { 400.0 };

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
    // Keep editor floating above browser while tweaking sound parameters.
    window.setLevel(3); // NSFloatingWindowLevel
    window.setContentView(Some(&view));
    window.center();
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    WINDOWS.with(|map| {
        map.borrow_mut().insert(
            instance_key,
            OpenWindow {
                window,
                _view: view,
                _factory: factory,
            },
        );
    });
    Ok(())
}

/// Attempts to instantiate an AUv2 Cocoa view via `kAudioUnitProperty_CocoaUI`, falling back to
/// Apple's universal `AUGenericView` from `CoreAudioKit`.
fn create_au_view(unit: AudioUnit) -> Result<(Retained<NSView>, Option<Retained<AnyObject>>), String> {
    if let Some((view, factory)) = try_cocoa_ui_view(unit) {
        return Ok((view, Some(factory)));
    }
    if let Some(view) = try_generic_au_view(unit) {
        return Ok((view, None));
    }
    Err("Audio Unit does not provide a Cocoa view or AUGenericView".into())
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
