//! Native VST3 `IPlugView` editor window host (`NSWindow` + `kPlatformTypeNSView` on macOS).
#[cfg(target_os = "macos")]
mod imp {
    use dispatch2::DispatchQueue;
    use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSView, NSWindow,
        NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
    use std::{
        cell::RefCell,
        collections::HashMap,
        ffi::c_void,
        ptr,
        sync::atomic::{AtomicBool, Ordering},
    };
    use vst3::{
        Class, ComPtr, ComRef, ComWrapper,
        Steinberg::{
            IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewTrait, ViewRect,
            Vst::{IEditController, IEditControllerTrait, ViewType::kEditor},
            kInvalidArgument, kPlatformTypeNSView, kResultOk, tresult,
        },
    };

    static MAIN_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

    struct PlugFrame {
        instance_key: u64,
    }

    impl Class for PlugFrame {
        type Interfaces = (IPlugFrame,);
    }

    impl IPlugFrameTrait for PlugFrame {
        unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
            if new_size.is_null() {
                return kInvalidArgument;
            }
            let rect = unsafe { *new_size };
            let width = (rect.right - rect.left).max(200) as f64;
            let height = (rect.bottom - rect.top).max(120) as f64;
            let key = self.instance_key;

            let apply = move || {
                WINDOWS.with(|map| {
                    if let Some(open) = map.borrow().get(&key) {
                        open.window.setContentSize(NSSize::new(width, height));
                    }
                });
            };

            if MainThreadMarker::new().is_some() {
                apply();
            } else {
                DispatchQueue::main().exec_sync(apply);
            }

            if let Some(view_ref) = unsafe { ComRef::<IPlugView>::from_raw(view) } {
                let mut adjusted = rect;
                let _ = unsafe { view_ref.onSize(&mut adjusted) };
            }
            kResultOk
        }
    }

    struct OpenWindow {
        window: Retained<NSWindow>,
        _container: Retained<NSView>,
        view: ComPtr<IPlugView>,
        _frame: ComWrapper<PlugFrame>,
        _controller: ComPtr<IEditController>,
    }

    impl OpenWindow {
        fn detach_and_close(self) {
            unsafe {
                let _ = self.view.removed();
                let _ = self.view.setFrame(ptr::null_mut());
            }
            self.window.setContentView(None);
            self.window.close();
        }
    }

    thread_local! {
        static WINDOWS: RefCell<HashMap<u64, OpenWindow>> = RefCell::new(HashMap::new());
    }

    /// Runs the AppKit `NSApplication` main run loop with `Accessory` policy (hidden from macOS Dock).
    pub fn run_appkit_main_loop() -> ! {
        let mtm = MainThreadMarker::new().expect("AppKit run loop must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        MAIN_LOOP_RUNNING.store(true, Ordering::Release);
        app.run();
        std::process::exit(0);
    }

    /// Opens (or brings to front) the native VST3 `IPlugView` window for `instance_key` on the main thread.
    pub fn open_editor_window(
        instance_key: u64,
        controller: ComPtr<IEditController>,
        title: &str,
    ) -> Result<(), String> {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return Err("AppKit main loop is not active in this process".into());
        }
        let ctrl_addr = controller.into_raw() as usize;
        let mut result = Err("failed to dispatch editor window".into());
        DispatchQueue::main().exec_sync(|| {
            let ctrl = unsafe { ComPtr::<IEditController>::from_raw(ctrl_addr as *mut IEditController) }
                .expect("controller ComPtr transferred to main thread");
            result = open_on_main(instance_key, ctrl, title);
        });
        result
    }

    /// Returns whether the native VST3 editor window for `instance_key` is currently visible.
    pub fn is_window_open(instance_key: u64) -> bool {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return false;
        }
        let mut open = false;
        DispatchQueue::main().exec_sync(|| {
            open = WINDOWS.with(|map| {
                let mut map = map.borrow_mut();
                let visible = map.get(&instance_key).is_some_and(|w| w.window.isVisible());
                if !visible
                    && let Some(stale) = map.remove(&instance_key)
                {
                    stale.detach_and_close();
                }
                visible
            });
        });
        open
    }

    /// Synchronously detaches `IPlugView` and closes the native `NSWindow` before terminating the plugin.
    pub fn close_editor_window(instance_key: u64) {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return;
        }
        DispatchQueue::main().exec_sync(move || {
            WINDOWS.with(|map| {
                if let Some(open) = map.borrow_mut().remove(&instance_key) {
                    open.detach_and_close();
                }
            });
        });
    }

    fn open_on_main(
        instance_key: u64,
        controller: ComPtr<IEditController>,
        title: &str,
    ) -> Result<(), String> {
        let mtm = MainThreadMarker::new().ok_or_else(|| "not on main thread".to_string())?;
        let app = NSApplication::sharedApplication(mtm);

        let already = WINDOWS.with(|map| {
            let mut map = map.borrow_mut();
            if let Some(existing) = map.get(&instance_key) {
                if existing.window.isVisible() {
                    existing.window.makeKeyAndOrderFront(None);
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                    return true;
                }
            }
            if let Some(stale) = map.remove(&instance_key) {
                stale.detach_and_close();
            }
            false
        });
        if already {
            return Ok(());
        }

        let raw_view = unsafe { controller.createView(kEditor) };
        let Some(view) = (unsafe { ComPtr::<IPlugView>::from_raw(raw_view) }) else {
            return Err("VST3 plugin does not provide a native editor view".into());
        };
        if unsafe { view.isPlatformTypeSupported(kPlatformTypeNSView) } != kResultOk {
            return Err("VST3 editor view does not support macOS NSView".into());
        }

        let mut rect = ViewRect { left: 0, top: 0, right: 800, bottom: 500 };
        let _ = unsafe { view.getSize(&mut rect) };
        let width = ((rect.right - rect.left) as f64).max(200.0);
        let height = ((rect.bottom - rect.top) as f64).max(120.0);
        let resizable = unsafe { view.canResize() } == kResultOk;

        let mut style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        if resizable {
            style |= NSWindowStyleMask::Resizable;
        }
        let ns_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                ns_rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(title));
        window.setLevel(3); // NSFloatingWindowLevel

        let container = NSView::initWithFrame(NSView::alloc(mtm), ns_rect);
        window.setContentView(Some(&container));

        let frame = ComWrapper::new(PlugFrame { instance_key });
        if let Some(frame_ref) = frame.as_com_ref::<IPlugFrame>() {
            let _ = unsafe { view.setFrame(frame_ref.as_ptr()) };
        }

        let parent_ptr = Retained::as_ptr(&container) as *mut c_void;
        let attached = unsafe { view.attached(parent_ptr, kPlatformTypeNSView) };
        if attached != kResultOk {
            unsafe { let _ = view.setFrame(ptr::null_mut()); }
            window.setContentView(None);
            window.close();
            return Err(format!("IPlugView::attached(NSView) failed ({attached})"));
        }

        // Re-query size after attach in case the plugin adjusted its layout during attach.
        let mut after_rect = rect;
        if unsafe { view.getSize(&mut after_rect) } == kResultOk {
            let aw = ((after_rect.right - after_rect.left) as f64).max(200.0);
            let ah = ((after_rect.bottom - after_rect.top) as f64).max(120.0);
            if (aw - width).abs() > 1.0 || (ah - height).abs() > 1.0 {
                window.setContentSize(NSSize::new(aw, ah));
            }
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
                    _container: container,
                    view,
                    _frame: frame,
                    _controller: controller,
                },
            );
        });
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use vst3::{ComPtr, Steinberg::Vst::IEditController};

    pub fn open_editor_window(
        _instance_key: u64,
        _controller: ComPtr<IEditController>,
        _title: &str,
    ) -> Result<(), String> {
        Err("native VST3 editor window is not yet implemented on this platform".into())
    }

    pub fn is_window_open(_instance_key: u64) -> bool {
        false
    }

    pub fn close_editor_window(_instance_key: u64) {}
}

pub use imp::*;
