//! Host-side VST3 COM implementations (`IHostApplication`, `IMessage`, `IAttributeList`, `IBStream`,
//! `IEventList`, `IParameterChanges`, `IComponentHandler`) and TUID/UTF-16 helpers.
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    ptr,
    sync::{Arc, Mutex},
};
use vst3::{
    Class, ComWrapper, Interface,
    Steinberg::{
        FIDString, FUnknown, IBStream, IBStreamTrait, IBStream_::IStreamSeekMode_, TBool, TUID,
        Vst::{
            Event, IAttributeList, IAttributeListTrait, IAttributeList_::AttrID, IComponentHandler,
            IComponentHandler2, IComponentHandler2Trait, IComponentHandlerTrait, IEventList,
            IEventListTrait, IHostApplication, IHostApplicationTrait, IMessage, IMessageTrait,
            IParamValueQueue, IParamValueQueueTrait, IParameterChanges, IParameterChangesTrait,
            ParamID, ParamValue, String128, TChar,
        },
        int32, int64, kInvalidArgument, kNotImplemented, kResultFalse, kResultOk, tresult, uint32,
    },
    uid,
};

/// Formats a platform-native VST3 `TUID` into its portable 32-char lowercase hex representation
/// (matching `moduleinfo.json` `"CID"` across macOS, Linux, and Windows).
pub fn tuid_to_hex(tuid: &TUID) -> String {
    let b: [u8; 16] = std::array::from_fn(|i| tuid[i] as u8);
    let (w0, w1, w2, w3) = tuid_bytes_to_words(b);
    format!("{w0:08x}{w1:08x}{w2:08x}{w3:08x}")
}

#[cfg(target_os = "windows")]
fn tuid_bytes_to_words(b: [u8; 16]) -> (u32, u32, u32, u32) {
    let w0 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let w1_hi = u16::from_le_bytes([b[4], b[5]]) as u32;
    let w1_lo = u16::from_le_bytes([b[6], b[7]]) as u32;
    let w1 = (w1_hi << 16) | w1_lo;
    let w2 = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
    let w3 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
    (w0, w1, w2, w3)
}

#[cfg(not(target_os = "windows"))]
fn tuid_bytes_to_words(b: [u8; 16]) -> (u32, u32, u32, u32) {
    let w0 = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let w1 = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    let w2 = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
    let w3 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
    (w0, w1, w2, w3)
}

/// Normalizes a CID hex string (from `moduleinfo.json` or CLI) into 32 lowercase hex characters.
pub fn normalize_cid_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('{').trim_end_matches('}');
    let mut hex = String::with_capacity(32);
    for ch in trimmed.chars() {
        if ch == '-' {
            continue;
        }
        if !ch.is_ascii_hexdigit() {
            return None;
        }
        hex.push(ch.to_ascii_lowercase());
    }
    if hex.len() == 32 { Some(hex) } else { None }
}

/// Parses a 32-char hex string into a platform-native VST3 `TUID`.
pub fn hex_to_tuid(hex: &str) -> Option<TUID> {
    let clean = normalize_cid_hex(hex)?;
    let w0 = u32::from_str_radix(&clean[0..8], 16).ok()?;
    let w1 = u32::from_str_radix(&clean[8..16], 16).ok()?;
    let w2 = u32::from_str_radix(&clean[16..24], 16).ok()?;
    let w3 = u32::from_str_radix(&clean[24..32], 16).ok()?;
    Some(uid(w0, w1, w2, w3))
}

/// Formats a `TUID` as a canonical `vst.<32 lowercase hex>` plugin ID.
pub fn format_canonical_id(tuid: &TUID) -> String {
    format!("vst.{}", tuid_to_hex(tuid))
}

/// Parses a canonical `vst.<32 lowercase hex>` plugin ID back into a platform-native `TUID`.
pub fn parse_canonical_id(id: &str) -> Option<TUID> {
    let hex = id.strip_prefix("vst.")?;
    if hex.len() != 32 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    hex_to_tuid(hex)
}

/// Decodes a NUL-terminated `char8` (`i8`) array into a trimmed UTF-8 string.
pub fn cstr_array_to_string(buf: &[c_char]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let bytes: Vec<u8> = buf[..len].iter().map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Decodes a NUL-terminated UTF-16 `String128` into a Rust `String`.
pub fn string128_to_string(buf: &String128) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let units: Vec<u16> = buf[..len].iter().map(|&c| c as u16).collect();
    String::from_utf16_lossy(&units).trim().to_string()
}

/// Writes a Rust `&str` into a UTF-16 `String128`, always NUL-terminated.
pub fn write_string128(dst: &mut String128, src: &str) {
    dst.fill(0);
    for (slot, unit) in dst.iter_mut().take(127).zip(src.encode_utf16()) {
        *slot = unit as TChar;
    }
}

// ---------------------------------------------------------------------------
// IAttributeList & IMessage (used by split processor/controller VST3 plugins)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AttrStore {
    ints: HashMap<String, i64>,
    floats: HashMap<String, f64>,
    strings: HashMap<String, Vec<u16>>,
    binaries: HashMap<String, Vec<u8>>,
    retired_binaries: Vec<Vec<u8>>,
}

pub struct HostAttributeList {
    store: Mutex<AttrStore>,
}

impl HostAttributeList {
    pub fn new() -> Self {
        Self { store: Mutex::new(AttrStore::default()) }
    }
}

impl Class for HostAttributeList {
    type Interfaces = (IAttributeList,);
}

unsafe fn attr_key(id: AttrID) -> Option<String> {
    if id.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(id) };
    Some(s.to_string_lossy().into_owned())
}

impl IAttributeListTrait for HostAttributeList {
    unsafe fn setInt(&self, id: AttrID, value: int64) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        self.store.lock().unwrap().ints.insert(key, value);
        kResultOk
    }

    unsafe fn getInt(&self, id: AttrID, value: *mut int64) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        if value.is_null() {
            return kInvalidArgument;
        }
        match self.store.lock().unwrap().ints.get(&key) {
            Some(&v) => {
                unsafe { *value = v };
                kResultOk
            }
            None => kResultFalse,
        }
    }

    unsafe fn setFloat(&self, id: AttrID, value: f64) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        self.store.lock().unwrap().floats.insert(key, value);
        kResultOk
    }

    unsafe fn getFloat(&self, id: AttrID, value: *mut f64) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        if value.is_null() {
            return kInvalidArgument;
        }
        match self.store.lock().unwrap().floats.get(&key) {
            Some(&v) => {
                unsafe { *value = v };
                kResultOk
            }
            None => kResultFalse,
        }
    }

    unsafe fn setString(&self, id: AttrID, string: *const TChar) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        if string.is_null() {
            return kInvalidArgument;
        }
        let mut units = Vec::new();
        let mut p = string;
        while unsafe { *p } != 0 {
            units.push(unsafe { *p } as u16);
            p = unsafe { p.add(1) };
            if units.len() >= 65536 {
                break;
            }
        }
        units.push(0);
        self.store.lock().unwrap().strings.insert(key, units);
        kResultOk
    }

    unsafe fn getString(&self, id: AttrID, string: *mut TChar, size_in_bytes: uint32) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        if string.is_null() || size_in_bytes < 2 {
            return kInvalidArgument;
        }
        let store = self.store.lock().unwrap();
        let Some(units) = store.strings.get(&key) else { return kResultFalse };
        let max_units = (size_in_bytes as usize) / std::mem::size_of::<TChar>();
        let copy_len = units.len().min(max_units);
        for (i, &u) in units[..copy_len].iter().enumerate() {
            unsafe { *string.add(i) = u as TChar };
        }
        if max_units > 0 {
            unsafe { *string.add(copy_len.saturating_sub(1)) = 0 };
        }
        kResultOk
    }

    unsafe fn setBinary(&self, id: AttrID, data: *const c_void, size_in_bytes: uint32) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        let bytes = if data.is_null() || size_in_bytes == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data as *const u8, size_in_bytes as usize) }.to_vec()
        };
        let mut store = self.store.lock().unwrap();
        if let Some(prev) = store.binaries.insert(key, bytes) {
            store.retired_binaries.push(prev);
        }
        kResultOk
    }

    unsafe fn getBinary(&self, id: AttrID, data: *mut *const c_void, size_in_bytes: *mut uint32) -> tresult {
        let Some(key) = (unsafe { attr_key(id) }) else { return kInvalidArgument };
        if data.is_null() || size_in_bytes.is_null() {
            return kInvalidArgument;
        }
        let store = self.store.lock().unwrap();
        let Some(bytes) = store.binaries.get(&key) else { return kResultFalse };
        unsafe {
            *data = bytes.as_ptr() as *const c_void;
            *size_in_bytes = bytes.len() as uint32;
        }
        kResultOk
    }
}

pub struct HostMessage {
    id: Mutex<(CString, Vec<CString>)>,
    attributes: ComWrapper<HostAttributeList>,
}

impl HostMessage {
    pub fn new() -> Self {
        Self {
            id: Mutex::new((CString::new("").unwrap(), Vec::new())),
            attributes: ComWrapper::new(HostAttributeList::new()),
        }
    }
}

impl Class for HostMessage {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for HostMessage {
    unsafe fn getMessageID(&self) -> FIDString {
        let guard = self.id.lock().unwrap();
        guard.0.as_ptr()
    }

    unsafe fn setMessageID(&self, id: FIDString) {
        let next = if id.is_null() {
            CString::new("").unwrap()
        } else {
            let s = unsafe { CStr::from_ptr(id) };
            CString::new(s.to_bytes()).unwrap_or_else(|_| CString::new("").unwrap())
        };
        let mut guard = self.id.lock().unwrap();
        let prev = std::mem::replace(&mut guard.0, next);
        guard.1.push(prev);
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        self.attributes
            .as_com_ref::<IAttributeList>()
            .map_or(ptr::null_mut(), |r| r.as_ptr())
    }
}

// ---------------------------------------------------------------------------
// IHostApplication
// ---------------------------------------------------------------------------

pub struct HostApplication;

impl Class for HostApplication {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        unsafe { write_string128(&mut *name, "SoraotoSoundServer") };
        kResultOk
    }

    unsafe fn createInstance(&self, cid: *mut TUID, _iid: *mut TUID, obj: *mut *mut c_void) -> tresult {
        if cid.is_null() || obj.is_null() {
            return kInvalidArgument;
        }
        unsafe { *obj = ptr::null_mut() };
        let cid_bytes: [u8; 16] = unsafe {
            let raw = &*cid;
            std::array::from_fn(|i| raw[i] as u8)
        };
        if cid_bytes == IMessage::IID {
            let msg = ComWrapper::new(HostMessage::new());
            if let Some(p) = msg.to_com_ptr::<IMessage>() {
                unsafe { *obj = p.into_raw() as *mut c_void };
                return kResultOk;
            }
        } else if cid_bytes == IAttributeList::IID {
            let attrs = ComWrapper::new(HostAttributeList::new());
            if let Some(p) = attrs.to_com_ptr::<IAttributeList>() {
                unsafe { *obj = p.into_raw() as *mut c_void };
                return kResultOk;
            }
        }
        kNotImplemented
    }
}

// ---------------------------------------------------------------------------
// IBStream (in-memory stream for processor / controller state getState/setState)
// ---------------------------------------------------------------------------

struct StreamInner {
    data: Vec<u8>,
    pos: usize,
}

pub struct MemoryStream {
    inner: Mutex<StreamInner>,
}

impl MemoryStream {
    pub fn new() -> Self {
        Self { inner: Mutex::new(StreamInner { data: Vec::new(), pos: 0 }) }
    }

    pub fn from_bytes(data: Vec<u8>) -> Self {
        Self { inner: Mutex::new(StreamInner { data, pos: 0 }) }
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.inner.lock().unwrap().data.clone()
    }

    pub fn reset(&self) {
        self.inner.lock().unwrap().pos = 0;
    }
}

impl Class for MemoryStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemoryStream {
    unsafe fn read(&self, buffer: *mut c_void, num_bytes: int32, num_bytes_read: *mut int32) -> tresult {
        if buffer.is_null() || num_bytes < 0 {
            return kInvalidArgument;
        }
        let mut inner = self.inner.lock().unwrap();
        let avail = inner.data.len().saturating_sub(inner.pos);
        let to_read = (num_bytes as usize).min(avail);
        if to_read > 0 {
            unsafe {
                ptr::copy_nonoverlapping(inner.data.as_ptr().add(inner.pos), buffer as *mut u8, to_read);
            }
            inner.pos += to_read;
        }
        if !num_bytes_read.is_null() {
            unsafe { *num_bytes_read = to_read as int32 };
        }
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, num_bytes: int32, num_bytes_written: *mut int32) -> tresult {
        if buffer.is_null() || num_bytes < 0 {
            return kInvalidArgument;
        }
        let count = num_bytes as usize;
        let mut inner = self.inner.lock().unwrap();
        let end = inner.pos.saturating_add(count);
        if end > inner.data.len() {
            inner.data.resize(end, 0);
        }
        if count > 0 {
            let src = unsafe { std::slice::from_raw_parts(buffer as *const u8, count) };
            let start = inner.pos;
            inner.data[start..end].copy_from_slice(src);
            inner.pos = end;
        }
        if !num_bytes_written.is_null() {
            unsafe { *num_bytes_written = count as int32 };
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        let mut inner = self.inner.lock().unwrap();
        let base: i64 = match mode {
            x if x == IStreamSeekMode_::kIBSeekSet as i32 => 0,
            x if x == IStreamSeekMode_::kIBSeekCur as i32 => inner.pos as i64,
            x if x == IStreamSeekMode_::kIBSeekEnd as i32 => inner.data.len() as i64,
            _ => return kInvalidArgument,
        };
        let next = base.saturating_add(pos);
        if next < 0 {
            return kInvalidArgument;
        }
        inner.pos = next as usize;
        if !result.is_null() {
            unsafe { *result = inner.pos as int64 };
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        if pos.is_null() {
            return kInvalidArgument;
        }
        unsafe { *pos = self.inner.lock().unwrap().pos as int64 };
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// IEventList (per-block NoteOn / NoteOff events into IAudioProcessor::process)
// ---------------------------------------------------------------------------

pub struct EventList {
    events: Mutex<Vec<Event>>,
}

impl EventList {
    pub fn new() -> Self {
        Self { events: Mutex::new(Vec::new()) }
    }

    pub fn push(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }

    pub fn clear(&self) {
        self.events.lock().unwrap().clear();
    }
}

impl Class for EventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for EventList {
    unsafe fn getEventCount(&self) -> int32 {
        self.events.lock().unwrap().len() as int32
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        if e.is_null() || index < 0 {
            return kInvalidArgument;
        }
        let guard = self.events.lock().unwrap();
        match guard.get(index as usize) {
            Some(&ev) => {
                unsafe { *e = ev };
                kResultOk
            }
            None => kResultFalse,
        }
    }

    unsafe fn addEvent(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        self.events.lock().unwrap().push(unsafe { *e });
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// IParamValueQueue & IParameterChanges (sample-accurate parameter changes)
// ---------------------------------------------------------------------------

pub struct ParamValueQueue {
    id: ParamID,
    points: Mutex<Vec<(i32, f64)>>,
}

impl ParamValueQueue {
    pub fn new(id: ParamID) -> Self {
        Self { id, points: Mutex::new(Vec::new()) }
    }

    pub fn add(&self, offset: i32, value: f64) -> i32 {
        let mut pts = self.points.lock().unwrap();
        // Keep points ordered by sample offset; overwrite duplicate sample offsets.
        if let Some(existing) = pts.iter_mut().find(|(o, _)| *o == offset) {
            existing.1 = value;
            return pts.iter().position(|(o, _)| *o == offset).unwrap_or(0) as i32;
        }
        let pos = pts.iter().position(|(o, _)| *o > offset).unwrap_or(pts.len());
        pts.insert(pos, (offset, value));
        pos as i32
    }
}

impl Class for ParamValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParamValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id
    }

    unsafe fn getPointCount(&self) -> int32 {
        self.points.lock().unwrap().len() as int32
    }

    unsafe fn getPoint(&self, index: int32, sample_offset: *mut int32, value: *mut ParamValue) -> tresult {
        if index < 0 || sample_offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        let pts = self.points.lock().unwrap();
        match pts.get(index as usize) {
            Some(&(off, val)) => {
                unsafe {
                    *sample_offset = off;
                    *value = val;
                }
                kResultOk
            }
            None => kResultFalse,
        }
    }

    unsafe fn addPoint(&self, sample_offset: int32, value: ParamValue, index: *mut int32) -> tresult {
        let idx = self.add(sample_offset, value);
        if !index.is_null() {
            unsafe { *index = idx };
        }
        kResultOk
    }
}

pub struct ParameterChanges {
    queues: Mutex<Vec<ComWrapper<ParamValueQueue>>>,
}

impl ParameterChanges {
    pub fn new() -> Self {
        Self { queues: Mutex::new(Vec::new()) }
    }

    pub fn add_point(&self, id: ParamID, sample_offset: i32, value: f64) {
        let mut queues = self.queues.lock().unwrap();
        if let Some(q) = queues.iter().find(|q| q.id == id) {
            q.add(sample_offset, value);
            return;
        }
        let q = ComWrapper::new(ParamValueQueue::new(id));
        q.add(sample_offset, value);
        queues.push(q);
    }

    pub fn clear(&self) {
        self.queues.lock().unwrap().clear();
    }
}

impl Class for ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParameterChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.queues.lock().unwrap().len() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        if index < 0 {
            return ptr::null_mut();
        }
        let queues = self.queues.lock().unwrap();
        queues
            .get(index as usize)
            .and_then(|q| q.as_com_ref::<IParamValueQueue>())
            .map_or(ptr::null_mut(), |r| r.as_ptr())
    }

    unsafe fn addParameterData(&self, id: *const ParamID, index: *mut int32) -> *mut IParamValueQueue {
        if id.is_null() {
            return ptr::null_mut();
        }
        let pid = unsafe { *id };
        let mut queues = self.queues.lock().unwrap();
        if let Some(pos) = queues.iter().position(|q| q.id == pid) {
            if !index.is_null() {
                unsafe { *index = pos as int32 };
            }
            return queues[pos]
                .as_com_ref::<IParamValueQueue>()
                .map_or(ptr::null_mut(), |r| r.as_ptr());
        }
        let pos = queues.len();
        queues.push(ComWrapper::new(ParamValueQueue::new(pid)));
        if !index.is_null() {
            unsafe { *index = pos as int32 };
        }
        queues[pos]
            .as_com_ref::<IParamValueQueue>()
            .map_or(ptr::null_mut(), |r| r.as_ptr())
    }
}

// ---------------------------------------------------------------------------
// IComponentHandler / IComponentHandler2 (bidirectional sync with native IPlugView)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct HandlerEvents {
    pub dirty: bool,
    pub pending_params: Vec<(u32, f64)>,
    pub restart_flags: i32,
    pub request_open_editor: bool,
    pub group_edit_depth: u32,
}

pub struct ComponentHandler {
    events: Arc<Mutex<HandlerEvents>>,
}

impl ComponentHandler {
    pub fn new(events: Arc<Mutex<HandlerEvents>>) -> Self {
        Self { events }
    }
}

impl Class for ComponentHandler {
    type Interfaces = (IComponentHandler, IComponentHandler2);
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value_normalized: ParamValue) -> tresult {
        let mut ev = self.events.lock().unwrap();
        ev.dirty = true;
        ev.pending_params.push((id, value_normalized.clamp(0.0, 1.0)));
        kResultOk
    }

    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        self.events.lock().unwrap().dirty = true;
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        let mut ev = self.events.lock().unwrap();
        ev.dirty = true;
        ev.restart_flags |= flags;
        kResultOk
    }
}

impl IComponentHandler2Trait for ComponentHandler {
    unsafe fn setDirty(&self, state: TBool) -> tresult {
        if state != 0 {
            self.events.lock().unwrap().dirty = true;
        }
        kResultOk
    }

    unsafe fn requestOpenEditor(&self, _name: FIDString) -> tresult {
        self.events.lock().unwrap().request_open_editor = true;
        kResultOk
    }

    unsafe fn startGroupEdit(&self) -> tresult {
        let mut ev = self.events.lock().unwrap();
        ev.group_edit_depth = ev.group_edit_depth.saturating_add(1);
        kResultOk
    }

    unsafe fn finishGroupEdit(&self) -> tresult {
        let mut ev = self.events.lock().unwrap();
        ev.group_edit_depth = ev.group_edit_depth.saturating_sub(1);
        ev.dirty = true;
        kResultOk
    }
}

/// Converts a `ComWrapper<HostApplication>` into a raw `*mut FUnknown` borrowed pointer for `IPluginBase::initialize`.
pub fn host_context_ptr(host: &ComWrapper<HostApplication>) -> *mut FUnknown {
    host.as_com_ref::<IHostApplication>()
        .map_or(ptr::null_mut(), |r| r.as_ptr() as *mut FUnknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuid_hex_roundtrip_is_canonical() {
        let hex = "56535456697461766974616c00000000";
        let tuid = hex_to_tuid(hex).expect("parse hex");
        assert_eq!(tuid_to_hex(&tuid), hex);
        assert_eq!(format_canonical_id(&tuid), format!("vst.{hex}"));
        assert_eq!(parse_canonical_id(&format!("vst.{hex}")).unwrap(), tuid);

        // Uppercase/dashed normalization works for moduleinfo.json but canonical ID requires lowercase.
        assert_eq!(normalize_cid_hex("{56535456-6974-6176-6974-616C00000000}").as_deref(), Some(hex));
        assert!(parse_canonical_id("vst.56535456697461766974616C00000000").is_none());
        assert!(parse_canonical_id("vst.1234").is_none());
    }

    #[test]
    fn memory_stream_read_write_seek_tell() {
        let stream = ComWrapper::new(MemoryStream::new());
        let ptr = stream.to_com_ptr::<IBStream>().unwrap();
        let payload = b"hello vst3 state";
        let mut written = 0;
        assert_eq!(unsafe { ptr.write(payload.as_ptr() as *mut c_void, payload.len() as i32, &mut written) }, kResultOk);
        assert_eq!(written as usize, payload.len());

        let mut pos = -1i64;
        assert_eq!(unsafe { ptr.tell(&mut pos) }, kResultOk);
        assert_eq!(pos as usize, payload.len());

        let mut seek_res = -1i64;
        assert_eq!(unsafe { ptr.seek(0, IStreamSeekMode_::kIBSeekSet as i32, &mut seek_res) }, kResultOk);
        assert_eq!(seek_res, 0);

        let mut out = vec![0u8; payload.len()];
        let mut read = 0;
        assert_eq!(unsafe { ptr.read(out.as_mut_ptr() as *mut c_void, out.len() as i32, &mut read) }, kResultOk);
        assert_eq!(read as usize, payload.len());
        assert_eq!(out, payload);
    }

    #[test]
    fn parameter_changes_orders_points_by_offset() {
        let changes = ComWrapper::new(ParameterChanges::new());
        changes.add_point(42, 128, 0.75);
        changes.add_point(42, 0, 0.25);
        changes.add_point(7, 64, 0.5);

        let ptr = changes.to_com_ptr::<IParameterChanges>().unwrap();
        assert_eq!(unsafe { ptr.getParameterCount() }, 2);
        let q = unsafe { ptr.getParameterData(0) };
        assert!(!q.is_null());
        let q_ref = unsafe { vst3::ComRef::<IParamValueQueue>::from_raw(q).unwrap() };
        assert_eq!(unsafe { q_ref.getParameterId() }, 42);
        assert_eq!(unsafe { q_ref.getPointCount() }, 2);
        let (mut off, mut val) = (0, 0.0);
        assert_eq!(unsafe { q_ref.getPoint(0, &mut off, &mut val) }, kResultOk);
        assert_eq!((off, val), (0, 0.25));
        assert_eq!(unsafe { q_ref.getPoint(1, &mut off, &mut val) }, kResultOk);
        assert_eq!((off, val), (128, 0.75));
    }

    #[test]
    fn host_application_creates_message_and_attributes() {
        let host = ComWrapper::new(HostApplication);
        let host_ptr = host.to_com_ptr::<IHostApplication>().unwrap();
        let mut name: String128 = [0; 128];
        assert_eq!(unsafe { host_ptr.getName(&mut name) }, kResultOk);
        assert_eq!(string128_to_string(&name), "SoraotoSoundServer");

        let mut msg_cid: TUID = std::array::from_fn(|i| IMessage::IID[i] as c_char);
        let mut raw: *mut c_void = ptr::null_mut();
        assert_eq!(unsafe { host_ptr.createInstance(&mut msg_cid, &mut msg_cid, &mut raw) }, kResultOk);
        let msg = unsafe { vst3::ComPtr::<IMessage>::from_raw(raw as *mut IMessage).unwrap() };
        unsafe { msg.setMessageID(c"test-msg".as_ptr()) };
        let got_id = unsafe { CStr::from_ptr(msg.getMessageID()) }.to_str().unwrap();
        assert_eq!(got_id, "test-msg");

        let attrs_raw = unsafe { msg.getAttributes() };
        let attrs = unsafe { vst3::ComRef::<IAttributeList>::from_raw(attrs_raw).unwrap() };
        assert_eq!(unsafe { attrs.setInt(c"k".as_ptr(), 1234) }, kResultOk);
        let mut out_int = 0i64;
        assert_eq!(unsafe { attrs.getInt(c"k".as_ptr(), &mut out_int) }, kResultOk);
        assert_eq!(out_int, 1234);
    }

    #[test]
    fn component_handler_supports_handler1_and_handler2_callbacks() {
        use vst3::Steinberg::Vst::RestartFlags_;

        let events = Arc::new(Mutex::new(HandlerEvents::default()));
        let wrapper = ComWrapper::new(ComponentHandler::new(Arc::clone(&events)));

        let h1 = wrapper.to_com_ptr::<IComponentHandler>().expect("IComponentHandler");
        let h2 = h1.cast::<IComponentHandler2>().expect("QueryInterface IComponentHandler2");

        // Group edit tracks nesting depth and marks dirty on finish.
        assert_eq!(unsafe { h2.startGroupEdit() }, kResultOk);
        assert_eq!(events.lock().unwrap().group_edit_depth, 1);
        assert_eq!(unsafe { h1.performEdit(42, 1.5) }, kResultOk);
        assert_eq!(unsafe { h2.finishGroupEdit() }, kResultOk);
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.group_edit_depth, 0);
            assert!(ev.dirty);
            assert_eq!(ev.pending_params, vec![(42, 1.0)]);
        }

        // setDirty(0) does not force dirty; setDirty(1) marks dirty.
        events.lock().unwrap().dirty = false;
        assert_eq!(unsafe { h2.setDirty(0) }, kResultOk);
        assert!(!events.lock().unwrap().dirty);
        assert_eq!(unsafe { h2.setDirty(1) }, kResultOk);
        assert!(events.lock().unwrap().dirty);

        // restartComponent accumulates flags via bitwise OR.
        assert_eq!(unsafe { h1.restartComponent(RestartFlags_::kParamValuesChanged as i32) }, kResultOk);
        assert_eq!(unsafe { h1.restartComponent(RestartFlags_::kLatencyChanged as i32) }, kResultOk);
        let expected_flags =
            (RestartFlags_::kParamValuesChanged | RestartFlags_::kLatencyChanged) as i32;
        assert_eq!(events.lock().unwrap().restart_flags, expected_flags);

        // requestOpenEditor sets the request flag.
        assert_eq!(unsafe { h2.requestOpenEditor(c"editor".as_ptr()) }, kResultOk);
        assert!(events.lock().unwrap().request_open_editor);
    }
}
