//! Native VST3 `IPlugView` editor window host (`NSWindow` on macOS, Win32 `HWND` on Windows).
#[cfg(target_os = "macos")]
mod imp {
    use objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::ProtocolObject,
        sel,
    };
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent,
        NSEventModifierFlags, NSMenu, NSMenuItem, NSNormalWindowLevel, NSView, NSWindow,
        NSWindowDelegate, NSWindowStyleMask,
    };
    use objc2_foundation::{
        NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
    };
    use std::{
        cell::{Cell, RefCell},
        collections::{HashMap, VecDeque},
        ffi::c_void,
        ptr,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
    };
    use vst3::{
        Class, ComPtr, ComRef, ComWrapper,
        Steinberg::{
            IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewTrait, KeyModifier_, ViewRect,
            VirtualKeyCodes_,
            Vst::{IEditController, IEditControllerTrait, ViewType::kEditor},
            kInvalidArgument, kPlatformTypeNSView, kResultOk, tresult,
        },
    };

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopSourceCreate(
            allocator: *const c_void,
            order: isize,
            context: *mut CFRunLoopSourceContext,
        ) -> *mut c_void;
        fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
        fn CFRunLoopSourceSignal(source: *mut c_void);
        fn CFRunLoopWakeUp(rl: *mut c_void);
    }

    #[repr(C)]
    struct CFRunLoopSourceContext {
        version: isize,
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

    /// Runs `f` synchronously on macOS `com.apple.main-thread` via `CFRunLoopSource0` (NOT GCD's
    /// `dispatch_get_main_queue()`) to avoid both JUCE `SIGBUS` races and main-queue deadlocks.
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

    /// Translates a macOS virtual key code, optional UTF-8 character text, and modifier flags into
    /// VST3 `IPlugView::onKeyDown` / `onKeyUp` arguments `(char16_key, virtual_key_code, modifiers)`.
    fn map_macos_key_to_vst3(
        mac_key_code: u16,
        chars: Option<&str>,
        flags: NSEventModifierFlags,
    ) -> (u16, i16, i16) {
        let mut mods: i16 = 0;
        if flags.contains(NSEventModifierFlags::Shift) {
            mods |= KeyModifier_::kShiftKey as i16;
        }
        if flags.contains(NSEventModifierFlags::Option) {
            mods |= KeyModifier_::kAlternateKey as i16;
        }
        if flags.contains(NSEventModifierFlags::Command) {
            mods |= KeyModifier_::kCommandKey as i16;
        }
        if flags.contains(NSEventModifierFlags::Control) {
            mods |= KeyModifier_::kControlKey as i16;
        }

        // Carbon / HIToolbox macOS virtual key codes mapped to Steinberg `VirtualKeyCodes`.
        let vkey: i16 = match mac_key_code {
            0x24 => VirtualKeyCodes_::KEY_RETURN as i16,
            0x30 => VirtualKeyCodes_::KEY_TAB as i16,
            0x31 => VirtualKeyCodes_::KEY_SPACE as i16,
            0x33 => VirtualKeyCodes_::KEY_BACK as i16,
            0x35 => VirtualKeyCodes_::KEY_ESCAPE as i16,
            0x4C => VirtualKeyCodes_::KEY_ENTER as i16,
            0x47 => VirtualKeyCodes_::KEY_CLEAR as i16,
            0x72 => VirtualKeyCodes_::KEY_HELP as i16,
            0x73 => VirtualKeyCodes_::KEY_HOME as i16,
            0x74 => VirtualKeyCodes_::KEY_PAGEUP as i16,
            0x75 => VirtualKeyCodes_::KEY_DELETE as i16,
            0x77 => VirtualKeyCodes_::KEY_END as i16,
            0x79 => VirtualKeyCodes_::KEY_PAGEDOWN as i16,
            0x7B => VirtualKeyCodes_::KEY_LEFT as i16,
            0x7C => VirtualKeyCodes_::KEY_RIGHT as i16,
            0x7D => VirtualKeyCodes_::KEY_DOWN as i16,
            0x7E => VirtualKeyCodes_::KEY_UP as i16,
            0x52 => VirtualKeyCodes_::KEY_NUMPAD0 as i16,
            0x53 => VirtualKeyCodes_::KEY_NUMPAD1 as i16,
            0x54 => VirtualKeyCodes_::KEY_NUMPAD2 as i16,
            0x55 => VirtualKeyCodes_::KEY_NUMPAD3 as i16,
            0x56 => VirtualKeyCodes_::KEY_NUMPAD4 as i16,
            0x57 => VirtualKeyCodes_::KEY_NUMPAD5 as i16,
            0x58 => VirtualKeyCodes_::KEY_NUMPAD6 as i16,
            0x59 => VirtualKeyCodes_::KEY_NUMPAD7 as i16,
            0x5B => VirtualKeyCodes_::KEY_NUMPAD8 as i16,
            0x5C => VirtualKeyCodes_::KEY_NUMPAD9 as i16,
            0x43 => VirtualKeyCodes_::KEY_MULTIPLY as i16,
            0x45 => VirtualKeyCodes_::KEY_ADD as i16,
            0x4E => VirtualKeyCodes_::KEY_SUBTRACT as i16,
            0x41 => VirtualKeyCodes_::KEY_DECIMAL as i16,
            0x4B => VirtualKeyCodes_::KEY_DIVIDE as i16,
            0x51 => VirtualKeyCodes_::KEY_EQUALS as i16,
            0x7A => VirtualKeyCodes_::KEY_F1 as i16,
            0x78 => VirtualKeyCodes_::KEY_F2 as i16,
            0x63 => VirtualKeyCodes_::KEY_F3 as i16,
            0x76 => VirtualKeyCodes_::KEY_F4 as i16,
            0x60 => VirtualKeyCodes_::KEY_F5 as i16,
            0x61 => VirtualKeyCodes_::KEY_F6 as i16,
            0x62 => VirtualKeyCodes_::KEY_F7 as i16,
            0x64 => VirtualKeyCodes_::KEY_F8 as i16,
            0x65 => VirtualKeyCodes_::KEY_F9 as i16,
            0x6D => VirtualKeyCodes_::KEY_F10 as i16,
            0x67 => VirtualKeyCodes_::KEY_F11 as i16,
            0x6F => VirtualKeyCodes_::KEY_F12 as i16,
            _ => 0,
        };

        let ch_utf16: u16 = if vkey != 0 {
            0
        } else {
            chars
                .and_then(|s| s.encode_utf16().next())
                .filter(|&u| u >= 0x20 && !(0xF700..=0xF8FF).contains(&u))
                .unwrap_or(0)
        };

        (ch_utf16, vkey, mods)
    }

    fn forward_key_event(instance_key: u64, event: &NSEvent, is_down: bool) -> bool {
        let view = WINDOWS.with(|map| {
            map.try_borrow()
                .ok()
                .and_then(|guard| guard.get(&instance_key).map(|open| open.view.clone()))
        });
        let Some(view) = view else {
            return false;
        };

        let chars_str = event.characters().map(|s| s.to_string());
        let (key, vkey, mods) = map_macos_key_to_vst3(
            event.keyCode(),
            chars_str.as_deref(),
            event.modifierFlags(),
        );
        if key == 0 && vkey == 0 {
            return false;
        }
        let res = unsafe {
            if is_down {
                view.onKeyDown(key, vkey, mods)
            } else {
                view.onKeyUp(key, vkey, mods)
            }
        };
        res == kResultOk
    }

    struct Vst3EditorWindowIvars {
        instance_key: u64,
    }

    define_class!(
        #[unsafe(super = NSWindow)]
        #[thread_kind = MainThreadOnly]
        #[name = "SoraotoVst3EditorWindow"]
        #[ivars = Vst3EditorWindowIvars]
        struct Vst3EditorWindow;

        impl Vst3EditorWindow {
            /// Forwards unhandled `keyDown:` events (at the end of the AppKit responder chain so
            /// plugin `NSTextField` / `NSView` handlers and Edit menu shortcuts run first without
            /// duplicating input) to `IPlugView::onKeyDown`.
            #[unsafe(method(keyDown:))]
            fn key_down(&self, event: &NSEvent) {
                if forward_key_event(self.ivars().instance_key, event, true) {
                    return;
                }
                unsafe {
                    let _: () = msg_send![super(self), keyDown: event];
                }
            }

            #[unsafe(method(keyUp:))]
            fn key_up(&self, event: &NSEvent) {
                if forward_key_event(self.ivars().instance_key, event, false) {
                    return;
                }
                unsafe {
                    let _: () = msg_send![super(self), keyUp: event];
                }
            }
        }
    );

    impl Vst3EditorWindow {
        fn new(
            mtm: MainThreadMarker,
            instance_key: u64,
            content_rect: NSRect,
            style: NSWindowStyleMask,
        ) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Vst3EditorWindowIvars { instance_key });
            unsafe {
                msg_send![
                    super(this),
                    initWithContentRect: content_rect,
                    styleMask: style,
                    backing: NSBackingStoreType::Buffered,
                    defer: false
                ]
            }
        }
    }

    struct Vst3WindowDelegateIvars {
        instance_key: u64,
        resizing_from_plugin: Cell<bool>,
    }

    define_class!(
        #[unsafe(super = NSObject)]
        #[thread_kind = MainThreadOnly]
        #[name = "SoraotoVst3WindowDelegate"]
        #[ivars = Vst3WindowDelegateIvars]
        struct Vst3WindowDelegate;

        unsafe impl NSObjectProtocol for Vst3WindowDelegate {}

        unsafe impl NSWindowDelegate for Vst3WindowDelegate {
            #[unsafe(method(windowWillResize:toSize:))]
            fn window_will_resize(&self, sender: &NSWindow, frame_size: NSSize) -> NSSize {
                if self.ivars().resizing_from_plugin.get() {
                    return frame_size;
                }
                let key = self.ivars().instance_key;
                let view = WINDOWS.with(|map| {
                    map.try_borrow()
                        .ok()
                        .and_then(|guard| guard.get(&key).map(|open| open.view.clone()))
                });
                let Some(view) = view else {
                    return frame_size;
                };

                let proposed_content = sender
                    .contentRectForFrameRect(NSRect::new(NSPoint::new(0.0, 0.0), frame_size))
                    .size;
                let mut rect = ViewRect {
                    left: 0,
                    top: 0,
                    right: proposed_content.width.round().max(1.0) as i32,
                    bottom: proposed_content.height.round().max(1.0) as i32,
                };
                if unsafe { view.checkSizeConstraint(&mut rect) } == kResultOk {
                    let cw = (rect.right - rect.left).max(1) as f64;
                    let ch = (rect.bottom - rect.top).max(1) as f64;
                    return sender
                        .frameRectForContentRect(NSRect::new(
                            NSPoint::new(0.0, 0.0),
                            NSSize::new(cw, ch),
                        ))
                        .size;
                }
                frame_size
            }

            #[unsafe(method(windowDidResize:))]
            fn window_did_resize(&self, _notification: &NSNotification) {
                if self.ivars().resizing_from_plugin.get() {
                    return;
                }
                let key = self.ivars().instance_key;
                let info = WINDOWS.with(|map| {
                    map.try_borrow().ok().and_then(|guard| {
                        let open = guard.get(&key)?;
                        let content = open
                            .window
                            .contentRectForFrameRect(open.window.frame())
                            .size;
                        Some((open.view.clone(), content))
                    })
                });
                if let Some((view, content)) = info {
                    let w = content.width.round() as i32;
                    let h = content.height.round() as i32;
                    if w > 0 && h > 0 {
                        let mut rect = ViewRect {
                            left: 0,
                            top: 0,
                            right: w,
                            bottom: h,
                        };
                        unsafe {
                            let _ = view.onSize(&mut rect);
                        }
                    }
                }
            }

            #[unsafe(method(windowDidBecomeKey:))]
            fn window_did_become_key(&self, _notification: &NSNotification) {
                let key = self.ivars().instance_key;
                let view = WINDOWS.with(|map| {
                    map.try_borrow()
                        .ok()
                        .and_then(|guard| guard.get(&key).map(|open| open.view.clone()))
                });
                if let Some(view) = view {
                    unsafe {
                        let _ = view.onFocus(1);
                    }
                }
            }

            #[unsafe(method(windowDidResignKey:))]
            fn window_did_resign_key(&self, _notification: &NSNotification) {
                let key = self.ivars().instance_key;
                let view = WINDOWS.with(|map| {
                    map.try_borrow()
                        .ok()
                        .and_then(|guard| guard.get(&key).map(|open| open.view.clone()))
                });
                if let Some(view) = view {
                    unsafe {
                        let _ = view.onFocus(0);
                    }
                }
            }

            #[unsafe(method(windowWillClose:))]
            fn window_will_close(&self, _notification: &NSNotification) {
                let key = self.ivars().instance_key;
                let removed = WINDOWS.with(|map| {
                    map.try_borrow_mut()
                        .ok()
                        .and_then(|mut guard| guard.remove(&key))
                });
                if let Some(open) = removed {
                    open.detach_without_closing();
                }
            }
        }
    );

    impl Vst3WindowDelegate {
        fn new(mtm: MainThreadMarker, instance_key: u64) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Vst3WindowDelegateIvars {
                instance_key,
                resizing_from_plugin: Cell::new(false),
            });
            unsafe { msg_send![super(this), init] }
        }
    }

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
                let target = WINDOWS.with(|map| {
                    map.try_borrow().ok().and_then(|guard| {
                        let open = guard.get(&key)?;
                        Some((open.window.clone(), open.delegate.clone()))
                    })
                });
                if let Some((window, delegate)) = target {
                    delegate.ivars().resizing_from_plugin.set(true);
                    let current_frame = window.frame();
                    let target_frame_size = window
                        .frameRectForContentRect(NSRect::new(
                            NSPoint::new(0.0, 0.0),
                            NSSize::new(width, height),
                        ))
                        .size;
                    let new_frame =
                        frame_for_content_size_anchored_top_left(current_frame, target_frame_size);
                    window.setFrame_display(new_frame, true);
                    delegate.ivars().resizing_from_plugin.set(false);
                }
            };

            run_on_main(apply);

            if let Some(view_ref) = unsafe { ComRef::<IPlugView>::from_raw(view) } {
                let mut adjusted = ViewRect {
                    left: 0,
                    top: 0,
                    right: width.round() as i32,
                    bottom: height.round() as i32,
                };
                let _ = unsafe { view_ref.onSize(&mut adjusted) };
            }
            kResultOk
        }
    }

    struct OpenWindow {
        window: Retained<Vst3EditorWindow>,
        delegate: Retained<Vst3WindowDelegate>,
        _container: Retained<NSView>,
        view: ComPtr<IPlugView>,
        _frame: ComWrapper<PlugFrame>,
        _controller: ComPtr<IEditController>,
    }

    impl OpenWindow {
        fn detach_without_closing(self) {
            self.window.setDelegate(None);
            unsafe {
                let _ = self.view.removed();
                let _ = self.view.setFrame(ptr::null_mut());
            }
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
    /// `NSApplication` so text fields and preset search boxes inside plugin UIs work seamlessly
    /// even under `Accessory` activation policy.
    fn install_main_menu(mtm: MainThreadMarker, app: &NSApplication) {
        let main_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));

        let app_item = NSMenuItem::new(mtm);
        let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Soraoto"));
        app_item.setSubmenu(Some(&app_menu));
        main_menu.addItem(&app_item);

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

        let window_item = NSMenuItem::new(mtm);
        let window_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Window"));
        add_item(&window_menu, "Close", sel!(performClose:), "w", None);
        add_item(&window_menu, "Minimize", sel!(performMiniaturize:), "m", None);
        window_item.setSubmenu(Some(&window_menu));
        main_menu.addItem(&window_item);

        app.setMainMenu(Some(&main_menu));
    }

    /// Runs the AppKit `NSApplication` main run loop with `Accessory` policy (hidden from macOS Dock).
    ///
    /// `on_ready` is invoked **after** `NSApplication` and the `CFRunLoopSource0` main-thread
    /// dispatcher are initialized, so spawned worker threads cannot race ahead and instantiate
    /// plugins off the main thread.
    pub fn run_main_loop(on_ready: impl FnOnce()) -> ! {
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
        let title = title.to_string();
        run_on_main(move || {
            let ctrl = unsafe { ComPtr::<IEditController>::from_raw(ctrl_addr as *mut IEditController) }
                .expect("controller ComPtr transferred to main thread");
            open_on_main(instance_key, ctrl, &title)
        })
    }

    /// Returns whether the native VST3 editor window for `instance_key` is currently visible.
    pub fn is_window_open(instance_key: u64) -> bool {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return false;
        }
        run_on_main(move || {
            let (visible, stale) = WINDOWS.with(|map| {
                let mut map = map.borrow_mut();
                let visible = map.get(&instance_key).is_some_and(|w| w.window.isVisible());
                let stale = if !visible {
                    map.remove(&instance_key)
                } else {
                    None
                };
                (visible, stale)
            });
            if let Some(stale) = stale {
                stale.detach_and_close();
            }
            visible
        })
    }

    /// Synchronously detaches `IPlugView` and closes the native `NSWindow` before terminating the plugin.
    pub fn close_editor_window(instance_key: u64) {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return;
        }
        run_on_main(move || {
            let removed = WINDOWS.with(|map| map.borrow_mut().remove(&instance_key));
            if let Some(open) = removed {
                open.detach_and_close();
            }
        });
    }

    fn open_on_main(
        instance_key: u64,
        controller: ComPtr<IEditController>,
        title: &str,
    ) -> Result<(), String> {
        let mtm = MainThreadMarker::new().ok_or_else(|| "not on main thread".to_string())?;
        let app = NSApplication::sharedApplication(mtm);

        let (already, stale) = WINDOWS.with(|map| {
            let mut map = map.borrow_mut();
            if let Some(existing) = map.get(&instance_key)
                && existing.window.isVisible()
            {
                existing.window.makeKeyAndOrderFront(None);
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
                return (true, None);
            }
            (false, map.remove(&instance_key))
        });
        if let Some(stale) = stale {
            stale.detach_and_close();
        }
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
        let window = Vst3EditorWindow::new(mtm, instance_key, ns_rect, style);
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(title));
        // Use normal window level so plugin file panels, auth popups, and other apps are never obscured.
        window.setLevel(NSNormalWindowLevel);

        let delegate = Vst3WindowDelegate::new(mtm, instance_key);
        let delegate_proto = ProtocolObject::from_ref(&*delegate);
        window.setDelegate(Some(delegate_proto));

        let container = NSView::initWithFrame(NSView::alloc(mtm), ns_rect);
        window.setContentView(Some(&container));

        let frame = ComWrapper::new(PlugFrame { instance_key });
        if let Some(frame_ref) = frame.as_com_ref::<IPlugFrame>() {
            let _ = unsafe { view.setFrame(frame_ref.as_ptr()) };
        }

        let parent_ptr = Retained::as_ptr(&container) as *mut c_void;
        let attached = unsafe { view.attached(parent_ptr, kPlatformTypeNSView) };
        if attached != kResultOk {
            window.setDelegate(None);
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
                delegate.ivars().resizing_from_plugin.set(true);
                window.setContentSize(NSSize::new(aw, ah));
                delegate.ivars().resizing_from_plugin.set(false);
            }
        }

        WINDOWS.with(|map| {
            map.borrow_mut().insert(
                instance_key,
                OpenWindow {
                    window: window.clone(),
                    delegate,
                    _container: container,
                    view,
                    _frame: frame,
                    _controller: controller,
                },
            );
        });

        window.center();
        window.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn maps_macos_keys_and_modifiers_to_vst3() {
            assert_eq!(
                map_macos_key_to_vst3(0x24, Some("\r"), NSEventModifierFlags::empty()),
                (0, VirtualKeyCodes_::KEY_RETURN as i16, 0)
            );
            assert_eq!(
                map_macos_key_to_vst3(0x33, Some("\x7f"), NSEventModifierFlags::Shift),
                (
                    0,
                    VirtualKeyCodes_::KEY_BACK as i16,
                    KeyModifier_::kShiftKey as i16
                )
            );
            assert_eq!(
                map_macos_key_to_vst3(
                    0x75,
                    None,
                    NSEventModifierFlags::Command | NSEventModifierFlags::Option
                ),
                (
                    0,
                    VirtualKeyCodes_::KEY_DELETE as i16,
                    (KeyModifier_::kCommandKey | KeyModifier_::kAlternateKey) as i16
                )
            );
            assert_eq!(
                map_macos_key_to_vst3(0x00, Some("a"), NSEventModifierFlags::Control),
                ('a' as u16, 0, KeyModifier_::kControlKey as i16)
            );
            assert_eq!(
                map_macos_key_to_vst3(0x7E, Some("\u{F700}"), NSEventModifierFlags::empty()),
                (0, VirtualKeyCodes_::KEY_UP as i16, 0)
            );
        }

        #[test]
        fn top_left_anchor_keeps_top_edge_fixed() {
            let cur = NSRect::new(NSPoint::new(50.0, 300.0), NSSize::new(800.0, 500.0));
            let next = frame_for_content_size_anchored_top_left(cur, NSSize::new(900.0, 600.0));
            assert_eq!(next.origin.x, 50.0);
            assert_eq!(next.origin.y, 200.0);
            assert_eq!(next.origin.y + next.size.height, cur.origin.y + cur.size.height);
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::{
        cell::RefCell,
        collections::HashMap,
        ffi::c_void,
        mem::size_of,
        ptr,
        sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    };
    use vst3::{
        Class, ComPtr, ComRef, ComWrapper,
        Steinberg::{
            IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewContentScaleSupport,
            IPlugViewContentScaleSupportTrait, IPlugViewTrait, KeyModifier_, ViewRect,
            VirtualKeyCodes_,
            Vst::{IEditController, IEditControllerTrait, ViewType::kEditor},
            kInvalidArgument, kPlatformTypeHWND, kResultOk, tresult,
        },
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            LibraryLoader::GetModuleHandleW,
            Threading::GetCurrentThreadId,
        },
        UI::{
            HiDpi::{
                AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                GetDpiForWindow, SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                GetKeyState, VK_ADD, VK_BACK, VK_CLEAR, VK_CONTROL, VK_DECIMAL, VK_DELETE,
                VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F12, VK_HOME, VK_INSERT, VK_LEFT,
                VK_MENU, VK_MULTIPLY, VK_NEXT, VK_NUMPAD0, VK_NUMPAD9, VK_PRIOR, VK_RETURN,
                VK_RIGHT, VK_SHIFT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
            },
            WindowsAndMessaging::{
                CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
                DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GWL_STYLE, GWLP_USERDATA,
                GetMessageW, GetWindowLongPtrW, GetWindowLongW, HWND_MESSAGE, IDC_ARROW, IsWindow,
                IsWindowVisible, LoadCursorW, MSG, RegisterClassExW, SW_RESTORE, SW_SHOW,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
                SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE,
                WM_DPICHANGED, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_SETFOCUS, WM_SIZE, WM_SIZING,
                WMSZ_BOTTOMLEFT, WMSZ_LEFT, WMSZ_TOP, WMSZ_TOPLEFT, WMSZ_TOPRIGHT, WNDCLASSEXW,
                WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_SYSMENU,
            },
        },
    };

    const WM_DISPATCH: u32 = WM_APP + 1;

    static MAIN_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);
    static UI_THREAD_ID: AtomicU32 = AtomicU32::new(0);
    static DISPATCH_HWND: AtomicIsize = AtomicIsize::new(0);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Runs `f` synchronously on the Win32 STA UI thread (or directly when already on it / before loop start).
    pub fn run_on_main<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(f: F) -> T {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) || DISPATCH_HWND.load(Ordering::Acquire) == 0 {
            return f();
        }
        let mut slot = Some(f);
        let mut result: Option<T> = None;
        dispatch_sync(|| {
            if let Some(func) = slot.take() {
                result = Some(func());
            }
        });
        result.expect("UI-thread closure must execute")
    }

    fn dispatch_sync<F: FnOnce()>(f: F) {
        if unsafe { GetCurrentThreadId() } == UI_THREAD_ID.load(Ordering::Acquire) {
            f();
            return;
        }
        let hwnd = DISPATCH_HWND.load(Ordering::Acquire);
        if hwnd == 0 {
            return;
        }
        let mut slot: Option<F> = Some(f);
        let mut runner = || {
            if let Some(func) = slot.take() {
                func();
            }
        };
        let ptr: *mut &mut dyn FnMut() = &mut (&mut runner as &mut dyn FnMut());
        unsafe {
            SendMessageW(hwnd, WM_DISPATCH, 0, ptr as LPARAM);
        }
    }

    fn win32_modifiers() -> i16 {
        let mut mods: i16 = 0;
        unsafe {
            if (GetKeyState(VK_SHIFT as i32) as u16 & 0x8000) != 0 {
                mods |= KeyModifier_::kShiftKey as i16;
            }
            if (GetKeyState(VK_MENU as i32) as u16 & 0x8000) != 0 {
                mods |= KeyModifier_::kAlternateKey as i16;
            }
            if (GetKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0 {
                mods |= KeyModifier_::kCommandKey as i16;
            }
        }
        mods
    }

    fn map_win32_vk_to_vst3(vk: u16) -> (u16, i16) {
        let vkey: i16 = match vk {
            x if x == VK_BACK => VirtualKeyCodes_::KEY_BACK as i16,
            x if x == VK_TAB => VirtualKeyCodes_::KEY_TAB as i16,
            x if x == VK_CLEAR => VirtualKeyCodes_::KEY_CLEAR as i16,
            x if x == VK_RETURN => VirtualKeyCodes_::KEY_RETURN as i16,
            x if x == VK_ESCAPE => VirtualKeyCodes_::KEY_ESCAPE as i16,
            x if x == VK_SPACE => VirtualKeyCodes_::KEY_SPACE as i16,
            x if x == VK_PRIOR => VirtualKeyCodes_::KEY_PAGEUP as i16,
            x if x == VK_NEXT => VirtualKeyCodes_::KEY_PAGEDOWN as i16,
            x if x == VK_END => VirtualKeyCodes_::KEY_END as i16,
            x if x == VK_HOME => VirtualKeyCodes_::KEY_HOME as i16,
            x if x == VK_LEFT => VirtualKeyCodes_::KEY_LEFT as i16,
            x if x == VK_UP => VirtualKeyCodes_::KEY_UP as i16,
            x if x == VK_RIGHT => VirtualKeyCodes_::KEY_RIGHT as i16,
            x if x == VK_DOWN => VirtualKeyCodes_::KEY_DOWN as i16,
            x if x == VK_INSERT => VirtualKeyCodes_::KEY_INSERT as i16,
            x if x == VK_DELETE => VirtualKeyCodes_::KEY_DELETE as i16,
            x if x == VK_MULTIPLY => VirtualKeyCodes_::KEY_MULTIPLY as i16,
            x if x == VK_ADD => VirtualKeyCodes_::KEY_ADD as i16,
            x if x == VK_SUBTRACT => VirtualKeyCodes_::KEY_SUBTRACT as i16,
            x if x == VK_DECIMAL => VirtualKeyCodes_::KEY_DECIMAL as i16,
            x if x == VK_DIVIDE => VirtualKeyCodes_::KEY_DIVIDE as i16,
            x if (VK_NUMPAD0..=VK_NUMPAD9).contains(&x) => {
                VirtualKeyCodes_::KEY_NUMPAD0 as i16 + (x - VK_NUMPAD0) as i16
            }
            x if (VK_F1..=VK_F12).contains(&x) => {
                VirtualKeyCodes_::KEY_F1 as i16 + (x - VK_F1) as i16
            }
            _ => 0,
        };
        let ch = if vkey != 0 {
            0
        } else if (0x30..=0x39).contains(&vk) || (0x41..=0x5A).contains(&vk) {
            vk
        } else {
            0
        };
        (ch, vkey)
    }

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
            let width = (rect.right - rect.left).max(200);
            let height = (rect.bottom - rect.top).max(120);
            let key = self.instance_key;

            dispatch_sync(move || {
                let hwnd = WINDOWS.with(|map| map.borrow().get(&key).map(|open| open.hwnd));
                if let Some(hwnd) = hwnd {
                    resize_client_area(hwnd, width, height);
                }
            });

            if let Some(view_ref) = unsafe { ComRef::<IPlugView>::from_raw(view) } {
                let mut adjusted = ViewRect {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                };
                let _ = unsafe { view_ref.onSize(&mut adjusted) };
            }
            kResultOk
        }
    }

    fn window_frame_overhead(hwnd: HWND) -> (i32, i32) {
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let dpi = GetDpiForWindow(hwnd).max(96);
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            let _ = AdjustWindowRectExForDpi(&mut rc, style, 0, ex_style, dpi);
            (rc.right - rc.left, rc.bottom - rc.top)
        }
    }

    fn resize_client_area(hwnd: HWND, client_w: i32, client_h: i32) {
        let (border_w, border_h) = window_frame_overhead(hwnd);
        let win_w = (client_w + border_w).max(200);
        let win_h = (client_h + border_h).max(120);
        unsafe {
            let _ = SetWindowPos(hwnd, 0, 0, 0, win_w, win_h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    struct OpenWindow {
        hwnd: HWND,
        view: ComPtr<IPlugView>,
        _frame: ComWrapper<PlugFrame>,
        _controller: ComPtr<IEditController>,
    }

    impl OpenWindow {
        fn detach_and_destroy(self) {
            unsafe {
                let _ = self.view.removed();
                let _ = self.view.setFrame(ptr::null_mut());
                if self.hwnd != 0 && IsWindow(self.hwnd) != 0 {
                    SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(self.hwnd);
                }
            }
        }
    }

    thread_local! {
        static WINDOWS: RefCell<HashMap<u64, OpenWindow>> = RefCell::new(HashMap::new());
    }

    unsafe extern "system" fn dispatch_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DISPATCH && lparam != 0 {
            let fn_ptr = lparam as *mut &mut dyn FnMut();
            unsafe { (**fn_ptr)() };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe extern "system" fn editor_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                if key != 0 {
                    let removed = WINDOWS.with(|map| map.borrow_mut().remove(&key));
                    if let Some(open) = removed {
                        open.detach_and_destroy();
                    }
                } else {
                    unsafe { let _ = DestroyWindow(hwnd); }
                }
                0
            }
            WM_SIZING => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                let view = if key != 0 {
                    WINDOWS.with(|map| {
                        map.try_borrow()
                            .ok()
                            .and_then(|g| g.get(&key).map(|open| open.view.clone()))
                    })
                } else {
                    None
                };
                if let Some(view) = view
                    && lparam != 0
                {
                    let rc = unsafe { &mut *(lparam as *mut RECT) };
                    let (border_w, border_h) = window_frame_overhead(hwnd);
                    let cw = (rc.right - rc.left - border_w).max(1);
                    let ch = (rc.bottom - rc.top - border_h).max(1);
                    let mut vr = ViewRect { left: 0, top: 0, right: cw, bottom: ch };
                    if unsafe { view.checkSizeConstraint(&mut vr) } == kResultOk {
                        let nw = (vr.right - vr.left).max(1) + border_w;
                        let nh = (vr.bottom - vr.top).max(1) + border_h;
                        let edge = wparam as u32;
                        if edge == WMSZ_LEFT || edge == WMSZ_TOPLEFT || edge == WMSZ_BOTTOMLEFT {
                            rc.left = rc.right - nw;
                        } else {
                            rc.right = rc.left + nw;
                        }
                        if edge == WMSZ_TOP || edge == WMSZ_TOPLEFT || edge == WMSZ_TOPRIGHT {
                            rc.top = rc.bottom - nh;
                        } else {
                            rc.bottom = rc.top + nh;
                        }
                    }
                    return 1;
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_SIZE => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                let width = (lparam & 0xFFFF) as i32;
                let height = ((lparam >> 16) & 0xFFFF) as i32;
                if key != 0 && width > 0 && height > 0 {
                    let view = WINDOWS.with(|map| {
                        map.try_borrow()
                            .ok()
                            .and_then(|g| g.get(&key).map(|open| open.view.clone()))
                    });
                    if let Some(view) = view {
                        let mut rect = ViewRect { left: 0, top: 0, right: width, bottom: height };
                        unsafe { let _ = view.onSize(&mut rect); }
                    }
                }
                0
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                if key != 0 {
                    let view = WINDOWS.with(|map| {
                        map.try_borrow()
                            .ok()
                            .and_then(|g| g.get(&key).map(|open| open.view.clone()))
                    });
                    if let Some(view) = view {
                        unsafe { let _ = view.onFocus(if msg == WM_SETFOCUS { 1 } else { 0 }); }
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_KEYDOWN | WM_KEYUP => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                if key != 0 {
                    let (ch, vkey) = map_win32_vk_to_vst3(wparam as u16);
                    if ch != 0 || vkey != 0 {
                        let view = WINDOWS.with(|map| {
                            map.try_borrow()
                                .ok()
                                .and_then(|g| g.get(&key).map(|open| open.view.clone()))
                        });
                        if let Some(view) = view {
                            let mods = win32_modifiers();
                            let res = unsafe {
                                if msg == WM_KEYDOWN {
                                    view.onKeyDown(ch, vkey, mods)
                                } else {
                                    view.onKeyUp(ch, vkey, mods)
                                }
                            };
                            if res == kResultOk {
                                return 0;
                            }
                        }
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_DPICHANGED => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                let new_dpi = (wparam & 0xFFFF) as u32;
                if key != 0 && new_dpi > 0 {
                    let scale = new_dpi as f32 / 96.0;
                    let view = WINDOWS.with(|map| {
                        map.try_borrow()
                            .ok()
                            .and_then(|g| g.get(&key).map(|open| open.view.clone()))
                    });
                    if let Some(view) = view
                        && let Some(scale_if) = view.cast::<IPlugViewContentScaleSupport>()
                    {
                        unsafe { let _ = scale_if.setContentScaleFactor(scale); }
                    }
                }
                if lparam != 0 {
                    let suggested = unsafe { &*(lparam as *const RECT) };
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            0,
                            suggested.left,
                            suggested.top,
                            suggested.right - suggested.left,
                            suggested.bottom - suggested.top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Runs the Win32 Per-Monitor DPI v2 STA message loop on the main thread.
    ///
    /// `on_ready` is invoked **after** COM STA and the hidden dispatch `HWND` are ready, so
    /// spawned worker threads cannot race ahead and instantiate plugins off the UI thread.
    pub fn run_main_loop(on_ready: impl FnOnce()) -> ! {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let hinst = GetModuleHandleW(ptr::null());

            let dispatch_cls = wide("SoraotoVst3Dispatcher");
            let d_wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(dispatch_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: 0,
                hCursor: 0,
                hbrBackground: 0,
                lpszMenuName: ptr::null(),
                lpszClassName: dispatch_cls.as_ptr(),
                hIconSm: 0,
            };
            let _ = RegisterClassExW(&d_wc);

            let editor_cls = wide("SoraotoVst3Editor");
            let e_wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(editor_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: 0,
                hCursor: LoadCursorW(0, IDC_ARROW),
                hbrBackground: 0,
                lpszMenuName: ptr::null(),
                lpszClassName: editor_cls.as_ptr(),
                hIconSm: 0,
            };
            let _ = RegisterClassExW(&e_wc);

            let dispatch_hwnd = CreateWindowExW(
                0,
                dispatch_cls.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                0,
                hinst,
                ptr::null(),
            );
            UI_THREAD_ID.store(GetCurrentThreadId(), Ordering::Release);
            DISPATCH_HWND.store(dispatch_hwnd, Ordering::Release);
            MAIN_LOOP_RUNNING.store(true, Ordering::Release);
            on_ready();

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
        std::process::exit(0);
    }

    /// Opens (or brings to front) the native VST3 `IPlugView` `HWND` window on the UI thread.
    pub fn open_editor_window(
        instance_key: u64,
        controller: ComPtr<IEditController>,
        title: &str,
    ) -> Result<(), String> {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return Err("Win32 UI loop is not active in this process".into());
        }
        let ctrl_addr = controller.into_raw() as usize;
        let title_owned = title.to_string();
        let mut result = Err("failed to dispatch editor window".into());
        dispatch_sync(|| {
            let ctrl = unsafe { ComPtr::<IEditController>::from_raw(ctrl_addr as *mut IEditController) }
                .expect("controller ComPtr transferred to UI thread");
            result = open_on_ui_thread(instance_key, ctrl, &title_owned);
        });
        result
    }

    /// Returns whether the native VST3 editor window for `instance_key` is currently visible.
    pub fn is_window_open(instance_key: u64) -> bool {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return false;
        }
        let mut open = false;
        dispatch_sync(|| {
            let (visible, stale) = WINDOWS.with(|map| {
                let mut map = map.borrow_mut();
                let visible = map
                    .get(&instance_key)
                    .is_some_and(|w| unsafe { IsWindow(w.hwnd) != 0 && IsWindowVisible(w.hwnd) != 0 });
                let stale = if !visible {
                    map.remove(&instance_key)
                } else {
                    None
                };
                (visible, stale)
            });
            if let Some(stale) = stale {
                stale.detach_and_destroy();
            }
            open = visible;
        });
        open
    }

    /// Synchronously detaches `IPlugView` and destroys the `HWND` before terminating the plugin.
    pub fn close_editor_window(instance_key: u64) {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return;
        }
        dispatch_sync(move || {
            let removed = WINDOWS.with(|map| map.borrow_mut().remove(&instance_key));
            if let Some(open) = removed {
                open.detach_and_destroy();
            }
        });
    }

    fn open_on_ui_thread(
        instance_key: u64,
        controller: ComPtr<IEditController>,
        title: &str,
    ) -> Result<(), String> {
        let (already, stale) = WINDOWS.with(|map| {
            let mut map = map.borrow_mut();
            if let Some(existing) = map.get(&instance_key) {
                if unsafe { IsWindow(existing.hwnd) != 0 && IsWindowVisible(existing.hwnd) != 0 } {
                    unsafe {
                        let _ = ShowWindow(existing.hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(existing.hwnd);
                    }
                    return (true, None);
                }
            }
            (false, map.remove(&instance_key))
        });
        if let Some(stale) = stale {
            stale.detach_and_destroy();
        }
        if already {
            return Ok(());
        }

        let raw_view = unsafe { controller.createView(kEditor) };
        let Some(view) = (unsafe { ComPtr::<IPlugView>::from_raw(raw_view) }) else {
            return Err("VST3 plugin does not provide a native editor view".into());
        };
        if unsafe { view.isPlatformTypeSupported(kPlatformTypeHWND) } != kResultOk {
            return Err("VST3 editor view does not support Windows HWND".into());
        }

        let mut rect = ViewRect { left: 0, top: 0, right: 800, bottom: 500 };
        let _ = unsafe { view.getSize(&mut rect) };
        let width = (rect.right - rect.left).max(200);
        let height = (rect.bottom - rect.top).max(120);
        let resizable = unsafe { view.canResize() } == kResultOk;

        let style = if resizable {
            WS_OVERLAPPEDWINDOW
        } else {
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX
        };
        // Normal window z-order so plugin file dialogs, auth popups, and other apps are never obscured.
        let ex_style = 0;
        let cls = wide("SoraotoVst3Editor");
        let title_w = wide(title);

        let hwnd = unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            CreateWindowExW(
                ex_style,
                cls.as_ptr(),
                title_w.as_ptr(),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width,
                height,
                0,
                0,
                hinst,
                ptr::null(),
            )
        };
        if hwnd == 0 {
            return Err("CreateWindowExW failed for VST3 editor".into());
        }
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, instance_key as isize) };

        resize_client_area(hwnd, width, height);

        let frame = ComWrapper::new(PlugFrame { instance_key });
        if let Some(frame_ref) = frame.as_com_ref::<IPlugFrame>() {
            let _ = unsafe { view.setFrame(frame_ref.as_ptr()) };
        }

        // Apply current monitor DPI scale before/after attaching the view.
        if let Some(scale_if) = view.cast::<IPlugViewContentScaleSupport>() {
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            unsafe { let _ = scale_if.setContentScaleFactor(dpi as f32 / 96.0); }
        }

        let attached = unsafe { view.attached(hwnd as *mut c_void, kPlatformTypeHWND) };
        if attached != kResultOk {
            unsafe {
                let _ = view.setFrame(ptr::null_mut());
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
            }
            return Err(format!("IPlugView::attached(HWND) failed ({attached})"));
        }

        let mut after_rect = rect;
        if unsafe { view.getSize(&mut after_rect) } == kResultOk {
            let aw = (after_rect.right - after_rect.left).max(200);
            let ah = (after_rect.bottom - after_rect.top).max(120);
            if aw != width || ah != height {
                resize_client_area(hwnd, aw, ah);
            }
        }

        WINDOWS.with(|map| {
            map.borrow_mut().insert(
                instance_key,
                OpenWindow {
                    hwnd,
                    view,
                    _frame: frame,
                    _controller: controller,
                },
            );
        });

        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(())
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
mod imp {
    use vst3::{ComPtr, Steinberg::Vst::IEditController};

    pub fn run_on_main<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(f: F) -> T {
        f()
    }

    pub fn open_editor_window(
        _instance_key: u64,
        _controller: ComPtr<IEditController>,
        _title: &str,
    ) -> Result<(), String> {
        Err("native VST3 editor window is not supported on this platform".into())
    }

    pub fn is_window_open(_instance_key: u64) -> bool {
        false
    }

    pub fn close_editor_window(_instance_key: u64) {}
}

pub use imp::*;
