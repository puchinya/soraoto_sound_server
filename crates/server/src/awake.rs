//! Keeps the computer from falling asleep by itself. The screen may still turn off and lock.
//! The system takes the request back when the process ends, however it ends.

const WHY: &str = "Soraoto Sound Server is running";

#[cfg(target_os = "macos")]
mod system {
    use std::ffi::{CString, c_char, c_void};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
        fn CFRelease(value: *const c_void);
    }
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(kind: *const c_void, level: u32, name: *const c_void, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }
    const UTF8: u32 = 0x0800_0100;
    const ON: u32 = 255;

    pub struct Awake(u32);
    impl Awake {
        pub fn new() -> Result<Self, String> {
            let (kind, name) = (c"PreventUserIdleSystemSleep", CString::new(super::WHY).unwrap());
            let mut id = 0;
            // SAFETY: both strings end with a zero and outlive the calls, and what was created is released once.
            let answer = unsafe {
                let kind = CFStringCreateWithCString(std::ptr::null(), kind.as_ptr(), UTF8);
                let name = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
                let answer = IOPMAssertionCreateWithName(kind, ON, name, &mut id);
                CFRelease(kind);
                CFRelease(name);
                answer
            };
            if answer == 0 { Ok(Self(id)) } else { Err(format!("IOPMAssertionCreateWithName: {answer:#x}")) }
        }
    }
    impl Drop for Awake {
        fn drop(&mut self) {
            // SAFETY: the ID is ours and is released once.
            unsafe { IOPMAssertionRelease(self.0) };
        }
    }
}

#[cfg(windows)]
mod system {
    use std::io::Error;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Power::{PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest},
            Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0},
        },
    };

    pub struct Awake(HANDLE);
    impl Awake {
        pub fn new() -> Result<Self, String> {
            let mut why: Vec<u16> = super::WHY.encode_utf16().chain([0]).collect();
            let context = REASON_CONTEXT { Version: 0, Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING, Reason: REASON_CONTEXT_0 { SimpleReasonString: why.as_mut_ptr() } };
            // SAFETY: the reason ends with a zero and outlives the call.
            let made = unsafe { PowerCreateRequest(&context) };
            if made == INVALID_HANDLE_VALUE || made == 0 {
                return Err(format!("PowerCreateRequest: {}", Error::last_os_error()));
            }
            // SAFETY: the handle is ours.
            if unsafe { PowerSetRequest(made, PowerRequestSystemRequired) } == 0 {
                let e = Error::last_os_error();
                unsafe { CloseHandle(made) };
                return Err(format!("PowerSetRequest: {e}"));
            }
            Ok(Self(made))
        }
    }
    impl Drop for Awake {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and is closed once.
            unsafe {
                PowerClearRequest(self.0, PowerRequestSystemRequired);
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    pub struct Awake;
    impl Awake {
        pub fn new() -> Result<Self, String> {
            Err("this system is not supported".into())
        }
    }
}

/// The computer stays awake as long as this lives.
pub use system::Awake;
