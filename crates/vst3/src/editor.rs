//! Native VST3 `IPlugView` editor window host (`NSWindow` on macOS, Win32 `HWND` on Windows).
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
    pub fn run_main_loop() -> ! {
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
            IPlugViewContentScaleSupportTrait, IPlugViewTrait, ViewRect,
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
            WindowsAndMessaging::{
                CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
                DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GWL_STYLE, GWLP_USERDATA,
                GetMessageW, GetWindowLongPtrW, GetWindowLongW, HWND_MESSAGE, IDC_ARROW, IsWindow,
                IsWindowVisible, LoadCursorW, MSG, RegisterClassExW, SW_RESTORE, SW_SHOW,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
                SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE,
                WM_DPICHANGED, WM_SIZE, WNDCLASSEXW, WS_CAPTION, WS_EX_TOPMOST, WS_MINIMIZEBOX,
                WS_OVERLAPPEDWINDOW, WS_SYSMENU,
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
                WINDOWS.with(|map| {
                    if let Some(open) = map.borrow().get(&key) {
                        resize_client_area(open.hwnd, width, height);
                    }
                });
            });

            if let Some(view_ref) = unsafe { ComRef::<IPlugView>::from_raw(view) } {
                let mut adjusted = rect;
                let _ = unsafe { view_ref.onSize(&mut adjusted) };
            }
            kResultOk
        }
    }

    fn resize_client_area(hwnd: HWND, client_w: i32, client_h: i32) {
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let dpi = GetDpiForWindow(hwnd).max(96);
            let mut rc = RECT { left: 0, top: 0, right: client_w, bottom: client_h };
            let _ = AdjustWindowRectExForDpi(&mut rc, style, 0, ex_style, dpi);
            let win_w = (rc.right - rc.left).max(200);
            let win_h = (rc.bottom - rc.top).max(120);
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
                    WINDOWS.with(|map| {
                        if let Some(open) = map.borrow_mut().remove(&key) {
                            open.detach_and_destroy();
                        }
                    });
                } else {
                    unsafe { let _ = DestroyWindow(hwnd); }
                }
                0
            }
            WM_SIZE => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                let width = (lparam & 0xFFFF) as i32;
                let height = ((lparam >> 16) & 0xFFFF) as i32;
                if key != 0 && width > 0 && height > 0 {
                    WINDOWS.with(|map| {
                        if let Some(open) = map.borrow().get(&key) {
                            let mut rect = ViewRect { left: 0, top: 0, right: width, bottom: height };
                            unsafe { let _ = open.view.onSize(&mut rect); }
                        }
                    });
                }
                0
            }
            WM_DPICHANGED => {
                let key = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
                let new_dpi = (wparam & 0xFFFF) as u32;
                if key != 0 && new_dpi > 0 {
                    let scale = new_dpi as f32 / 96.0;
                    WINDOWS.with(|map| {
                        if let Some(open) = map.borrow().get(&key)
                            && let Some(scale_if) = open.view.cast::<IPlugViewContentScaleSupport>()
                        {
                            unsafe { let _ = scale_if.setContentScaleFactor(scale); }
                        }
                    });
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
    pub fn run_main_loop() -> ! {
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
            open = WINDOWS.with(|map| {
                let mut map = map.borrow_mut();
                let visible = map
                    .get(&instance_key)
                    .is_some_and(|w| unsafe { IsWindow(w.hwnd) != 0 && IsWindowVisible(w.hwnd) != 0 });
                if !visible
                    && let Some(stale) = map.remove(&instance_key)
                {
                    stale.detach_and_destroy();
                }
                visible
            });
        });
        open
    }

    /// Synchronously detaches `IPlugView` and destroys the `HWND` before terminating the plugin.
    pub fn close_editor_window(instance_key: u64) {
        if !MAIN_LOOP_RUNNING.load(Ordering::Acquire) {
            return;
        }
        dispatch_sync(move || {
            WINDOWS.with(|map| {
                if let Some(open) = map.borrow_mut().remove(&instance_key) {
                    open.detach_and_destroy();
                }
            });
        });
    }

    fn open_on_ui_thread(
        instance_key: u64,
        controller: ComPtr<IEditController>,
        title: &str,
    ) -> Result<(), String> {
        let already = WINDOWS.with(|map| {
            let mut map = map.borrow_mut();
            if let Some(existing) = map.get(&instance_key) {
                if unsafe { IsWindow(existing.hwnd) != 0 && IsWindowVisible(existing.hwnd) != 0 } {
                    unsafe {
                        let _ = ShowWindow(existing.hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(existing.hwnd);
                    }
                    return true;
                }
            }
            if let Some(stale) = map.remove(&instance_key) {
                stale.detach_and_destroy();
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
        let ex_style = WS_EX_TOPMOST;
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

        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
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
        Ok(())
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
mod imp {
    use vst3::{ComPtr, Steinberg::Vst::IEditController};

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
