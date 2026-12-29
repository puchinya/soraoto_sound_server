//! macOS Audio Unit (AU) scanning, instantiation, ClassInfo state serialization, and offline rendering.
use crate::ffi::*;
use plugin::{Answer, Begin, Call, Instrument, SlotFile, Sound, block::Event, unsupported};
use plugin_host_common::{
    OfflineHost, RenderPlan, StateStore, TimelineEvent,
    descriptor::PluginMeta,
    render_offline,
    state::state_hash,
    timeline::semitones_to_midi_pitch_bend,
};
use protocol::{Failure, Value, map, status};
use std::{
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::OnceLock,
};

const MAX_FRAMES_PER_SLICE: u32 = 4096;

/// Metadata for a single discovered Audio Unit instrument.
#[derive(Clone, Debug)]
pub struct AuInfo {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub desc: AudioComponentDescription,
}

impl AuInfo {
    pub fn to_plugin_meta(&self) -> PluginMeta {
        PluginMeta {
            id: self.id.clone(),
            name: self.name.clone(),
            vendor: self.vendor.clone(),
            version: self.version.clone(),
            format: "au",
        }
    }
}

static ACTIVE_INFO: OnceLock<AuInfo> = OnceLock::new();

pub fn set_active_info(info: AuInfo) {
    let _ = ACTIVE_INFO.set(info);
}

/// Formats an `AudioComponentDescription` into canonical `au.<type>.<subtype-hex>.<mfr-hex>` ID.
pub fn format_canonical_id(desc: &AudioComponentDescription) -> String {
    let type_bytes = desc.component_type.to_be_bytes();
    let type_str = if type_bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        std::str::from_utf8(&type_bytes).unwrap().to_string()
    } else {
        format!("{:08x}", desc.component_type)
    };
    format!("au.{type_str}.{:08x}.{:08x}", desc.component_sub_type, desc.component_manufacturer)
}

/// Parses a canonical `au.<type>.<subtype-hex>.<mfr-hex>` ID back into an `AudioComponentDescription`.
pub fn parse_canonical_id(id: &str) -> Option<AudioComponentDescription> {
    let rest = id.strip_prefix("au.")?;
    let mut parts = rest.split('.');
    let (ty, sub, mfr, None) = (parts.next()?, parts.next()?, parts.next()?, parts.next()) else {
        return None;
    };
    let component_type = if ty.len() == 4 && ty.bytes().all(|b| b.is_ascii_alphanumeric()) {
        let b = ty.as_bytes();
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    } else if ty.len() == 8 {
        u32::from_str_radix(ty, 16).ok()?
    } else {
        return None;
    };
    if sub.len() != 8 || mfr.len() != 8 {
        return None;
    }
    let component_sub_type = u32::from_str_radix(sub, 16).ok()?;
    let component_manufacturer = u32::from_str_radix(mfr, 16).ok()?;
    Some(AudioComponentDescription {
        component_type,
        component_sub_type,
        component_manufacturer,
        component_flags: 0,
        component_flags_mask: 0,
    })
}

fn format_version(ver: u32) -> String {
    let major = (ver >> 16) & 0xffff;
    let minor = (ver >> 8) & 0xff;
    let patch = ver & 0xff;
    format!("{major}.{minor}.{patch}")
}

fn split_vendor_name(full: &str) -> (String, String) {
    if let Some((vendor, name)) = full.split_once(": ") {
        (vendor.trim().to_string(), name.trim().to_string())
    } else {
        (String::new(), full.trim().to_string())
    }
}

fn inspect_component(comp: AudioComponent) -> Option<AuInfo> {
    let mut desc = AudioComponentDescription::default();
    if unsafe { AudioComponentGetDescription(comp, &mut desc) } != 0 {
        return None;
    }
    let id = format_canonical_id(&desc);

    let mut cf_name: CFStringRef = ptr::null();
    let full_name = if unsafe { AudioComponentCopyName(comp, &mut cf_name) } == 0 {
        let owned = unsafe { CfOwned::from_raw(cf_name) };
        owned
            .as_ref()
            .and_then(|s| unsafe { cfstring_to_string(s.as_ptr()) })
            .unwrap_or_else(|| id.clone())
    } else {
        id.clone()
    };
    let (vendor, name) = split_vendor_name(&full_name);
    let name = if name.is_empty() { id.clone() } else { name };

    let mut raw_ver: u32 = 0;
    let version = if unsafe { AudioComponentGetVersion(comp, &mut raw_ver) } == 0 {
        format_version(raw_ver)
    } else {
        "0.0.0".to_string()
    };

    // Zero flags for lookup reproducibility.
    desc.component_flags = 0;
    desc.component_flags_mask = 0;
    Some(AuInfo { id, name, vendor, version, desc })
}

/// Enumerates all installed macOS Audio Unit instruments (`'aumu'`) without loading plugin binaries.
pub fn scan_instruments() -> Vec<AuInfo> {
    let query = AudioComponentDescription {
        component_type: kAudioUnitType_MusicDevice,
        component_sub_type: 0,
        component_manufacturer: 0,
        component_flags: 0,
        component_flags_mask: 0,
    };
    let mut found = Vec::new();
    let mut comp = ptr::null_mut();
    loop {
        comp = unsafe { AudioComponentFindNext(comp, &query) };
        if comp.is_null() {
            break;
        }
        if let Some(info) = inspect_component(comp) {
            found.push(info);
        }
    }
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    found.dedup_by(|a, b| a.id == b.id);
    found
}

/// Looks up a single Audio Unit component by its canonical ID.
pub fn find_component(id: &str) -> Option<(AudioComponent, AuInfo)> {
    let query = parse_canonical_id(id)?;
    let comp = unsafe { AudioComponentFindNext(ptr::null_mut(), &query) };
    if comp.is_null() {
        return None;
    }
    let info = inspect_component(comp)?;
    Some((comp, info))
}

/// Encodes `--scan` output in the CBOR schema expected by `server::catalog::scan_host`.
pub fn scan_cbor() -> Vec<u8> {
    let plugins: Vec<Value> = scan_instruments()
        .into_iter()
        .map(|p| {
            map! {
                "id" => p.id.as_str(),
                "name" => p.name.as_str(),
                "vendor" => p.vendor.as_str(),
                "version" => p.version.as_str(),
                "kind" => "instrument",
            }
        })
        .collect();
    map! {
        "plugins" => plugins,
        "blacklist" => Vec::<Value>::new(),
    }
    .encode()
}

fn os_err(what: &str, code: OSStatus) -> Failure {
    Failure::new(status::INTERNAL, format!("{what} failed (OSStatus {code})"))
}

/// Live headless Audio Unit instance for one `soraoto_sound_server` plugin instance.
pub struct AuInstance {
    unit: AudioUnit,
    sample_rate: f64,
    initialized: bool,
    local: bool,
    store: StateStore,
    last_state_hash: Option<[u8; 32]>,
    sample_cursor: u64,
    active_notes: HashMap<u64, u8>,
}

impl Drop for AuInstance {
    fn drop(&mut self) {
        if !self.unit.is_null() {
            if self.initialized {
                unsafe { AudioUnitUninitialize(self.unit) };
            }
            unsafe { AudioComponentInstanceDispose(self.unit) };
            self.unit = ptr::null_mut();
        }
    }
}

impl AuInstance {
    pub fn new(info: &AuInfo, begin: &Begin) -> Answer<Self> {
        let comp = unsafe { AudioComponentFindNext(ptr::null_mut(), &info.desc) };
        if comp.is_null() {
            return Err(Failure::new(status::ASSET_UNAVAILABLE, format!("Audio Unit {} is not installed", info.id)));
        }
        let mut unit: AudioComponentInstance = ptr::null_mut();
        let st = unsafe { AudioComponentInstanceNew(comp, &mut unit) };
        if st != 0 || unit.is_null() {
            return Err(os_err("AudioComponentInstanceNew", st));
        }

        let rate = if begin.sample_rate.is_finite() && begin.sample_rate >= 8000.0 {
            begin.sample_rate
        } else {
            48000.0
        };
        let mut inst = Self {
            unit,
            sample_rate: rate,
            initialized: false,
            local: begin.local,
            store: StateStore::new("au", begin.home.clone()),
            last_state_hash: None,
            sample_cursor: 0,
            active_notes: HashMap::new(),
        };
        inst.configure_audio(rate)?;
        Ok(inst)
    }

    fn configure_audio(&mut self, rate: f64) -> Answer<()> {
        if self.initialized {
            unsafe { AudioUnitUninitialize(self.unit) };
            self.initialized = false;
        }

        // Request offline rendering mode where supported (ignore errors on units that don't expose it).
        let offline: u32 = 1;
        unsafe {
            let _ = AudioUnitSetProperty(
                self.unit,
                kAudioUnitProperty_OfflineRender,
                kAudioUnitScope_Global,
                0,
                &offline as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let max_frames = MAX_FRAMES_PER_SLICE;
        let _ = unsafe {
            AudioUnitSetProperty(
                self.unit,
                kAudioUnitProperty_MaximumFramesPerSlice,
                kAudioUnitScope_Global,
                0,
                &max_frames as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            )
        };

        let _ = unsafe {
            AudioUnitSetProperty(
                self.unit,
                kAudioUnitProperty_SampleRate,
                kAudioUnitScope_Output,
                0,
                &rate as *const f64 as *const c_void,
                size_of::<f64>() as u32,
            )
        };

        let asbd = AudioStreamBasicDescription {
            sample_rate: rate,
            format_id: kAudioFormatLinearPCM,
            format_flags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
            bytes_per_packet: size_of::<f32>() as u32,
            frames_per_packet: 1,
            bytes_per_frame: size_of::<f32>() as u32,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };
        let st = unsafe {
            AudioUnitSetProperty(
                self.unit,
                kAudioUnitProperty_StreamFormat,
                kAudioUnitScope_Output,
                0,
                &asbd as *const AudioStreamBasicDescription as *const c_void,
                size_of::<AudioStreamBasicDescription>() as u32,
            )
        };
        if st != 0 {
            return Err(os_err("AudioUnitSetProperty(StreamFormat)", st));
        }

        let st = unsafe { AudioUnitInitialize(self.unit) };
        if st != 0 {
            return Err(os_err("AudioUnitInitialize", st));
        }
        self.sample_rate = rate;
        self.initialized = true;
        Ok(())
    }

    fn get_f64_property(&self, prop: AudioUnitPropertyID) -> f64 {
        let mut val: f64 = 0.0;
        let mut size = size_of::<f64>() as u32;
        let st = unsafe {
            AudioUnitGetProperty(
                self.unit,
                prop,
                kAudioUnitScope_Global,
                0,
                &mut val as *mut f64 as *mut c_void,
                &mut size,
            )
        };
        if st == 0 && val.is_finite() && val > 0.0 { val } else { 0.0 }
    }

    fn get_class_info_plist(&self) -> Answer<Vec<u8>> {
        let mut plist: CFPropertyListRef = ptr::null();
        let mut size = size_of::<CFPropertyListRef>() as u32;
        let st = unsafe {
            AudioUnitGetProperty(
                self.unit,
                kAudioUnitProperty_ClassInfo,
                kAudioUnitScope_Global,
                0,
                &mut plist as *mut CFPropertyListRef as *mut c_void,
                &mut size,
            )
        };
        if st != 0 {
            return Err(os_err("AudioUnitGetProperty(ClassInfo)", st));
        }
        let Some(plist_owned) = (unsafe { CfOwned::from_raw(plist) }) else {
            return Ok(Vec::new());
        };
        let mut cf_err: CFErrorRef = ptr::null();
        let data = unsafe {
            CFPropertyListCreateData(
                ptr::null(),
                plist_owned.as_ptr(),
                kCFPropertyListBinaryFormat_v1_0,
                0,
                &mut cf_err,
            )
        };
        let _err_owned = unsafe { CfOwned::from_raw(cf_err) };
        let Some(data_owned) = (unsafe { CfOwned::from_raw(data) }) else {
            return Err(Failure::new(status::INTERNAL, "CFPropertyListCreateData failed"));
        };
        let len = unsafe { CFDataGetLength(data_owned.as_ptr()) };
        if len <= 0 {
            return Ok(Vec::new());
        }
        let ptr = unsafe { CFDataGetBytePtr(data_owned.as_ptr()) };
        if ptr.is_null() {
            return Ok(Vec::new());
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        Ok(slice.to_vec())
    }

    fn set_class_info_plist(&mut self, bytes: &[u8]) -> Answer<()> {
        let data = unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), bytes.len() as CFIndex) };
        let Some(data_owned) = (unsafe { CfOwned::from_raw(data) }) else {
            return Err(Failure::new(status::INTERNAL, "CFDataCreate failed"));
        };
        let mut cf_err: CFErrorRef = ptr::null();
        let plist = unsafe {
            CFPropertyListCreateWithData(
                ptr::null(),
                data_owned.as_ptr(),
                kCFPropertyListImmutable,
                ptr::null_mut(),
                &mut cf_err,
            )
        };
        let _err_owned = unsafe { CfOwned::from_raw(cf_err) };
        let Some(plist_owned) = (unsafe { CfOwned::from_raw(plist) }) else {
            return Err(Failure::new(status::INVALID_ARGUMENT, "invalid AU ClassInfo plist bytes"));
        };
        let raw_plist = plist_owned.as_ptr();
        let st = unsafe {
            AudioUnitSetProperty(
                self.unit,
                kAudioUnitProperty_ClassInfo,
                kAudioUnitScope_Global,
                0,
                &raw_plist as *const CFPropertyListRef as *const c_void,
                size_of::<CFPropertyListRef>() as u32,
            )
        };
        if st != 0 {
            return Err(os_err("AudioUnitSetProperty(ClassInfo)", st));
        }
        Ok(())
    }

    fn midi(&self, status_byte: u32, data1: u32, data2: u32, offset: u32) {
        unsafe {
            let _ = MusicDeviceMIDIEvent(self.unit, status_byte, data1, data2, offset);
        }
    }

    fn reset_voices(&mut self) {
        self.midi(0xB0, 120, 0, 0); // All Sound Off
        self.midi(0xB0, 123, 0, 0); // All Notes Off
        self.midi(0xE0, 0, 64, 0); // Pitch Bend center (8192)
        unsafe {
            let _ = AudioUnitReset(self.unit, kAudioUnitScope_Global, 0);
        }
        self.active_notes.clear();
    }
}

impl OfflineHost for AuInstance {
    fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    fn latency_samples(&self) -> usize {
        (self.get_f64_property(kAudioUnitProperty_Latency) * self.sample_rate).round() as usize
    }

    fn tail_samples(&self) -> usize {
        (self.get_f64_property(kAudioUnitProperty_TailTime) * self.sample_rate).round() as usize
    }

    fn set_parameter(&mut self, id: u32, value: f64) {
        unsafe {
            let _ = AudioUnitSetParameter(self.unit, id, kAudioUnitScope_Global, 0, value as f32, 0);
        }
    }

    fn handle_event(&mut self, event: &TimelineEvent, frame_offset: u32) {
        match *event {
            TimelineEvent::NoteOn { channel, key, velocity, .. } => {
                let vel = (velocity * 127.0).round().clamp(1.0, 127.0) as u32;
                self.midi(0x90 | (channel as u32 & 0x0F), key as u32 & 0x7F, vel, frame_offset);
            }
            TimelineEvent::NoteOff { channel, key, .. } => {
                self.midi(0x80 | (channel as u32 & 0x0F), key as u32 & 0x7F, 0, frame_offset);
            }
            TimelineEvent::PitchBend { channel, semitones, .. } => {
                let val = semitones_to_midi_pitch_bend(semitones, 2.0) as u32;
                self.midi(0xE0 | (channel as u32 & 0x0F), val & 0x7F, (val >> 7) & 0x7F, frame_offset);
            }
            TimelineEvent::ControlChange { channel, cc, value, .. } => {
                self.midi(0xB0 | (channel as u32 & 0x0F), cc as u32 & 0x7F, value as u32 & 0x7F, frame_offset);
            }
            TimelineEvent::ChannelPressure { channel, value, .. } => {
                self.midi(0xD0 | (channel as u32 & 0x0F), value as u32 & 0x7F, 0, frame_offset);
            }
            TimelineEvent::Parameter { id, value, .. } => {
                OfflineHost::set_parameter(self, id, value);
            }
        }
    }

    fn render_block(&mut self, left: &mut [f32], right: &mut [f32], sample_time: u64) -> Answer<()> {
        let frames = left.len().min(right.len()) as u32;
        if frames == 0 {
            return Ok(());
        }
        let byte_size = frames * (size_of::<f32>() as u32);
        let mut flags: AudioUnitRenderActionFlags = 0;
        let ts = AudioTimeStamp {
            sample_time: sample_time as f64,
            flags: kAudioTimeStampSampleTimeValid,
            ..Default::default()
        };
        let mut abl = AudioBufferList2 {
            number_buffers: 2,
            buffers: [
                AudioBuffer { number_channels: 1, data_byte_size: byte_size, data: left.as_mut_ptr() as *mut c_void },
                AudioBuffer { number_channels: 1, data_byte_size: byte_size, data: right.as_mut_ptr() as *mut c_void },
            ],
        };
        let st = unsafe { AudioUnitRender(self.unit, &mut flags, &ts, 0, frames, &mut abl) };
        if st != 0 {
            return Err(os_err("AudioUnitRender", st));
        }
        Ok(())
    }
}

impl Instrument for AuInstance {
    fn set_parameter(&mut self, id: u32, value: f64) {
        OfflineHost::set_parameter(self, id, value);
    }

    fn check_state(&self, target: &str, state: &Value) -> Vec<(String, String)> {
        self.store.check(target, state)
    }

    fn set_state(&mut self, target: &str, state: &Value) -> Answer {
        if target != "song" {
            return unsupported("this state target");
        }
        if let Some((bytes, _)) = self.store.decode(state)? {
            self.set_class_info_plist(&bytes)?;
            self.last_state_hash = Some(state_hash(state));
        }
        Ok(())
    }

    fn state(&self, target: &str) -> Value {
        if target != "song" {
            return map! {};
        }
        let Ok(bytes) = self.get_class_info_plist() else {
            return map! {};
        };
        let mut store = self.store.clone();
        store.encode(&bytes, None)
    }

    fn set_file(&mut self, file: SlotFile) -> Answer {
        self.store.set_file(file)
    }

    fn files(&self) -> Vec<SlotFile> {
        self.store.files()
    }

    fn command(&mut self, id: &str, _arguments: &[Value], _call: &Call) -> Answer {
        match id {
            "open_editor" => {
                if !self.local {
                    Err(Failure::new(status::UNSUPPORTED, "native plugin editor is only available on local connections"))
                } else {
                    Err(Failure::new(status::UNSUPPORTED, "native AU editor window is not enabled in this headless build"))
                }
            }
            _ => unsupported("this command"),
        }
    }

    fn render(&mut self, request: &Value, call: &Call) -> Answer<Sound> {
        let plan = RenderPlan::parse(request)?;
        if (plan.sample_rate - self.sample_rate).abs() > 1e-3 {
            self.configure_audio(plan.sample_rate)?;
        }
        if let Some(state) = &plan.state {
            let hash = state_hash(state);
            if self.last_state_hash != Some(hash) {
                self.set_state("song", state)?;
            }
        }
        self.reset_voices();
        render_offline(self, &plan, call)
    }

    fn event(&mut self, event: &Event) {
        match *event {
            Event::NoteOn { id, pitch, velocity } => {
                let key = pitch.round().clamp(0.0, 127.0) as u8;
                let vel = (velocity * 127.0).round().clamp(1.0, 127.0) as u32;
                self.active_notes.insert(id, key);
                self.midi(0x90, key as u32, vel, 0);
            }
            Event::NoteOff { id } => {
                if let Some(key) = self.active_notes.remove(&id) {
                    self.midi(0x80, key as u32, 0, 0);
                }
            }
        }
    }

    fn process(&mut self, outputs: &mut [&mut [f32]]) {
        let Some(frames) = outputs.first().map(|c| c.len()) else { return };
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        if self.render_block(&mut left, &mut right, self.sample_cursor).is_ok() {
            self.sample_cursor = self.sample_cursor.saturating_add(frames as u64);
            if let Some(ch0) = outputs.get_mut(0) {
                ch0.copy_from_slice(&left);
            }
            if let Some(ch1) = outputs.get_mut(1) {
                ch1.copy_from_slice(&right);
            }
        }
    }

    fn reset(&mut self) {
        self.reset_voices();
    }
}

pub fn make_instance(begin: &Begin) -> Answer<Box<dyn Instrument>> {
    let info = ACTIVE_INFO
        .get()
        .ok_or_else(|| Failure::new(status::INTERNAL, "AU component not configured"))?;
    Ok(Box::new(AuInstance::new(info, begin)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::sound::Samples;

    const DLS_ID: &str = "au.aumu.646c7320.6170706c";

    #[test]
    fn canonical_id_roundtrip() {
        let desc = parse_canonical_id(DLS_ID).expect("parse DLS id");
        assert_eq!(desc.component_type, u32::from_be_bytes(*b"aumu"));
        assert_eq!(desc.component_sub_type, u32::from_be_bytes(*b"dls "));
        assert_eq!(desc.component_manufacturer, u32::from_be_bytes(*b"appl"));
        assert_eq!(format_canonical_id(&desc), DLS_ID);
        assert!(parse_canonical_id("au.invalid").is_none());
        assert!(parse_canonical_id("vst.56535456697461766974616c00000000").is_none());
    }

    #[test]
    fn scans_installed_au_instruments_including_dls() {
        let list = scan_instruments();
        assert!(!list.is_empty(), "expected at least one macOS built-in AU instrument");
        let dls = list.iter().find(|p| p.id == DLS_ID).expect("Apple DLSMusicDevice should be present on macOS");
        assert_eq!(dls.vendor, "Apple");
        assert!(dls.name.contains("DLS"), "unexpected DLS name: {}", dls.name);
    }

    #[test]
    fn dls_music_device_renders_non_silent_s24_and_roundtrips_state() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: true,
            home: std::env::temp_dir().join(format!("soraoto_au_test_{}", std::process::id())),
        };
        let mut inst = AuInstance::new(&info, &begin).expect("instantiate DLSMusicDevice");

        // ClassInfo state roundtrip.
        let state = inst.state("song");
        assert!(inst.check_state("song", &state).is_empty());
        assert!(state.get("state").bytes().is_some_and(|b| !b.is_empty()));
        inst.set_state("song", &state).expect("restore ClassInfo state");

        // Render a middle-C note and verify real non-silent audio output.
        let mut left = vec![0.0f32; 4096];
        let mut right = vec![0.0f32; 4096];
        inst.handle_event(
            &TimelineEvent::NoteOn { sample: 0, note_id: 1, channel: 0, key: 60, pitch: 60.0, velocity: 0.9 },
            0,
        );
        for block in 0..8 {
            let start = block * 512;
            inst.render_block(&mut left[start..start + 512], &mut right[start..start + 512], start as u64)
                .expect("AudioUnitRender");
        }
        let sound = plugin_host_common::encode_sound(48000.0, &left, &right);
        match sound.samples {
            Samples::S24(ch) => {
                let peak = ch.iter().flat_map(|c| c.iter()).map(|s| s.abs()).max().unwrap_or(0);
                assert!(peak > 1000, "expected audible S24 output from DLSMusicDevice, got peak={peak}");
            }
            Samples::F32(ch) => {
                let peak = ch.iter().flat_map(|c| c.iter()).map(|s| s.abs()).fold(0.0f32, f32::max);
                assert!(peak > 0.001, "expected audible F32 output from DLSMusicDevice, got peak={peak}");
            }
            Samples::S16(_) => panic!("unexpected S16 output"),
        }
        let _ = std::fs::remove_dir_all(&begin.home);
    }
}
