//! Cross-platform VST3 bundle/module loader (`CFBundle` on macOS, `libloading` on Windows/Linux).
use std::path::Path;
use vst3::{ComPtr, Steinberg::IPluginFactory};

type GetPluginFactoryFn = unsafe extern "system" fn() -> *mut IPluginFactory;

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::{ffi::c_void, os::unix::ffi::OsStrExt, ptr};

    type CFAllocatorRef = *const c_void;
    type CFBundleRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CFURLRef = *const c_void;
    type CFIndex = isize;
    type CFStringEncoding = u32;
    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;

    type BundleEntryFn = unsafe extern "C" fn(CFBundleRef) -> bool;
    type BundleExitFn = unsafe extern "C" fn() -> bool;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: CFAllocatorRef,
            buffer: *const u8,
            buf_len: CFIndex,
            is_directory: u8,
        ) -> CFURLRef;
        fn CFBundleCreate(allocator: CFAllocatorRef, bundle_url: CFURLRef) -> CFBundleRef;
        fn CFBundleLoadExecutable(bundle: CFBundleRef) -> u8;
        fn CFBundleGetFunctionPointerForName(bundle: CFBundleRef, function_name: CFStringRef) -> *mut c_void;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: CFStringEncoding,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    fn cf_str(s: &str) -> CFStringRef {
        unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                s.as_ptr(),
                s.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        }
    }

    unsafe fn get_symbol(bundle: CFBundleRef, name: &str) -> *mut c_void {
        let sym = cf_str(name);
        if sym.is_null() {
            return ptr::null_mut();
        }
        let ptr = unsafe { CFBundleGetFunctionPointerForName(bundle, sym) };
        unsafe { CFRelease(sym) };
        ptr
    }

    pub struct Vst3Module {
        factory: Option<ComPtr<IPluginFactory>>,
        bundle: CFBundleRef,
        bundle_exit: Option<BundleExitFn>,
    }

    // SAFETY: Each `Vst3Module` is owned by a single `Vst3Instance` or probe process.
    unsafe impl Send for Vst3Module {}

    impl Vst3Module {
        pub fn open(bundle_path: &Path) -> Result<Self, String> {
            let path_bytes = bundle_path.as_os_str().as_bytes();
            let cf_url = unsafe {
                CFURLCreateFromFileSystemRepresentation(
                    ptr::null(),
                    path_bytes.as_ptr(),
                    path_bytes.len() as CFIndex,
                    1,
                )
            };
            if cf_url.is_null() {
                return Err(format!("invalid VST3 bundle path: {}", bundle_path.display()));
            }
            let bundle = unsafe { CFBundleCreate(ptr::null(), cf_url) };
            unsafe { CFRelease(cf_url) };
            if bundle.is_null() {
                return Err(format!("CFBundleCreate failed for {}", bundle_path.display()));
            }

            if unsafe { CFBundleLoadExecutable(bundle) } == 0 {
                unsafe { CFRelease(bundle) };
                return Err(format!("CFBundleLoadExecutable failed for {}", bundle_path.display()));
            }

            // macOS VST3 spec requires calling `bundleEntry(CFBundleRef)` before `GetPluginFactory()`.
            let entry_ptr = unsafe { get_symbol(bundle, "bundleEntry") };
            let mut called_entry = false;
            if !entry_ptr.is_null() {
                let entry: BundleEntryFn = unsafe { std::mem::transmute(entry_ptr) };
                if !unsafe { entry(bundle) } {
                    unsafe { CFRelease(bundle) };
                    return Err(format!("bundleEntry returned false for {}", bundle_path.display()));
                }
                called_entry = true;
            }

            let exit_ptr = if called_entry {
                unsafe { get_symbol(bundle, "bundleExit") }
            } else {
                ptr::null_mut()
            };
            let bundle_exit = if !exit_ptr.is_null() {
                Some(unsafe { std::mem::transmute::<*mut c_void, BundleExitFn>(exit_ptr) })
            } else {
                None
            };

            let get_factory_ptr = unsafe { get_symbol(bundle, "GetPluginFactory") };
            if get_factory_ptr.is_null() {
                if let Some(exit) = bundle_exit {
                    unsafe { let _ = exit(); }
                }
                unsafe { CFRelease(bundle) };
                return Err(format!("missing GetPluginFactory symbol in {}", bundle_path.display()));
            }

            let get_factory: GetPluginFactoryFn = unsafe { std::mem::transmute(get_factory_ptr) };
            let raw_factory = unsafe { get_factory() };
            let Some(factory) = (unsafe { ComPtr::from_raw(raw_factory) }) else {
                if let Some(exit) = bundle_exit {
                    unsafe { let _ = exit(); }
                }
                unsafe { CFRelease(bundle) };
                return Err(format!("GetPluginFactory returned null for {}", bundle_path.display()));
            };

            Ok(Self { factory: Some(factory), bundle, bundle_exit })
        }

        pub fn factory(&self) -> &ComPtr<IPluginFactory> {
            self.factory.as_ref().expect("Vst3Module factory alive until drop")
        }
    }

    impl Drop for Vst3Module {
        fn drop(&mut self) {
            // Release COM factory BEFORE calling bundleExit / CFRelease.
            self.factory.take();
            if let Some(exit) = self.bundle_exit.take() {
                unsafe { let _ = exit(); }
            }
            if !self.bundle.is_null() {
                unsafe { CFRelease(self.bundle) };
                self.bundle = ptr::null_mut();
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;
    use libloading::Library;
    use std::path::PathBuf;

    #[cfg(target_os = "windows")]
    fn resolve_binary_path(bundle_path: &Path) -> Result<PathBuf, String> {
        if bundle_path.is_file() {
            return Ok(bundle_path.to_path_buf());
        }
        let arch_dir = if cfg!(target_arch = "aarch64") { "arm64-win" } else { "x86_64-win" };
        let dir = bundle_path.join("Contents").join(arch_dir);
        if let Some(name) = bundle_path.file_name() {
            let exact = dir.join(name);
            if exact.is_file() {
                return Ok(exact);
            }
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("vst3")) {
                    return Ok(p);
                }
            }
        }
        Err(format!("no VST3 binary found inside {}", bundle_path.display()))
    }

    #[cfg(not(target_os = "windows"))]
    fn resolve_binary_path(bundle_path: &Path) -> Result<PathBuf, String> {
        if bundle_path.is_file() {
            return Ok(bundle_path.to_path_buf());
        }
        let arch_dir = format!("{}-linux", std::env::consts::ARCH);
        let dir = bundle_path.join("Contents").join(arch_dir);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("so")) {
                    return Ok(p);
                }
            }
        }
        Err(format!("no VST3 binary found inside {}", bundle_path.display()))
    }

    pub struct Vst3Module {
        factory: Option<ComPtr<IPluginFactory>>,
        called_init: bool,
        lib: Option<Library>,
    }

    unsafe impl Send for Vst3Module {}

    impl Vst3Module {
        pub fn open(bundle_path: &Path) -> Result<Self, String> {
            let bin_path = resolve_binary_path(bundle_path)?;
            let lib = unsafe { Library::new(&bin_path) }
                .map_err(|e| format!("failed to load {}: {e}", bin_path.display()))?;

            let mut called_init = false;
            #[cfg(target_os = "windows")]
            if let Ok(init_fn) = unsafe { lib.get::<unsafe extern "system" fn() -> bool>(b"InitDll\0") } {
                if !unsafe { init_fn() } {
                    return Err(format!("InitDll returned false for {}", bin_path.display()));
                }
                called_init = true;
            }

            let get_factory = unsafe { lib.get::<GetPluginFactoryFn>(b"GetPluginFactory\0") }
                .map_err(|e| format!("missing GetPluginFactory in {}: {e}", bin_path.display()))?;
            let raw_factory = unsafe { get_factory() };
            let Some(factory) = (unsafe { ComPtr::from_raw(raw_factory) }) else {
                return Err(format!("GetPluginFactory returned null for {}", bin_path.display()));
            };

            Ok(Self { factory: Some(factory), called_init, lib: Some(lib) })
        }

        pub fn factory(&self) -> &ComPtr<IPluginFactory> {
            self.factory.as_ref().expect("Vst3Module factory alive until drop")
        }
    }

    impl Drop for Vst3Module {
        fn drop(&mut self) {
            self.factory.take();
            #[cfg(target_os = "windows")]
            if self.called_init
                && let Some(lib) = &self.lib
                && let Ok(exit_fn) = unsafe { lib.get::<unsafe extern "system" fn() -> bool>(b"ExitDll\0") }
            {
                unsafe { let _ = exit_fn(); }
            }
            let _ = self.called_init;
            self.lib.take();
        }
    }
}

pub use imp::Vst3Module;
