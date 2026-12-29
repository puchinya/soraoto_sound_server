//! macOS AppKit main-thread `NSWindow` host for Audio Unit native Cocoa / AUGenericView editors.
use crate::ffi::*;
use dispatch2::DispatchQueue;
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
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

static MAIN_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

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
pub fn run_appkit_main_loop() -> ! {
    let mtm = MainThreadMarker::new().expect("AppKit run loop must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    MAIN_LOOP_RUNNING.store(true, Ordering::Release);
    app.run();
    std::process::exit(0);
}

/// Opens (or brings to front) the native AU editor window for `instance_key` on the main thread.
pub fn open_editor_window(instance_key: u64, unit: AudioUnit, title: &str) -> Result<(), String> {
    if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return Err("AppKit main loop is not active in this process".into());
    }
    let unit_addr = unit as usize;
    let mut result = Err("failed to dispatch editor window".into());
    DispatchQueue::main().exec_sync(|| {
        result = open_on_main(instance_key, unit_addr as AudioUnit, title);
    });
    result
}

/// Returns whether the native AU editor window for `instance_key` is currently visible.
pub fn is_window_open(instance_key: u64) -> bool {
    if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return false;
    }
    let mut open = false;
    DispatchQueue::main().exec_sync(|| {
        open = WINDOWS.with(|map| {
            let mut map = map.borrow_mut();
            let visible = map.get(&instance_key).is_some_and(|w| w.window.isVisible());
            if !visible {
                map.remove(&instance_key);
            }
            visible
        });
    });
    open
}

/// Synchronously closes and detaches the native AU editor window for `instance_key` before disposing its `AudioUnit`.
pub fn close_editor_window(instance_key: u64) {
    if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
        return;
    }
    DispatchQueue::main().exec_sync(move || {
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
