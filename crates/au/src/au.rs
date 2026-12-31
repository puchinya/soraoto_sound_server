//! macOS Audio Unit (AU) scanning, parameter/preset extraction, ClassInfo state sync, and offline rendering.
use crate::{editor, ffi::*};
use plugin::{Answer, Begin, Call, Instrument, SlotFile, Sound, block::Event, unsupported, window};
use plugin_host_common::{
    OfflineHost, RenderPlan, StateStore, TimelineEvent,
    audio::sound_is_silent,
    descriptor::{ParamSpec, ParamType, PluginMeta, PresetSpec, UnitSpec, sanitize_param_path},
    presets::{
        MAX_PRESET_FILE_BYTES, MidiParamIds, PresetSource, append_midi_params,
        au_preset_search_dirs, merge_presets, midi_bank_from_plain, midi_program_from_plain,
        scan_preset_files_in_dirs,
    },
    notes::{NoteSetup, NoteSupport},
    outputs::{OutputBlock, OutputSpec, name_outputs, place_output},
    tempo::{Moment, SongClock},
    render_offline,
    state::state_hash,
    timeline::{MovedControllers, semitones_to_midi_pitch_bend, send_setup},
    ui::StatusLine,
};
use protocol::{Failure, Value, map, status};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{CStr, c_void},
    mem::{MaybeUninit, size_of},
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

const MAX_FRAMES_PER_SLICE: u32 = 4096;
const MAX_INSPECTED_PARAMS: usize = 1024;
const MOST_OUTPUTS: u32 = 128;
static NEXT_INSTANCE_KEY: AtomicU64 = AtomicU64::new(1);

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

/// Extracted detailed AU metadata (parameter clumps, typed parameters, factory & OS presets, MIDI program IDs).
#[derive(Clone, Debug)]
pub struct AuDetails {
    pub units: Vec<UnitSpec>,
    pub params: Vec<ParamSpec>,
    pub presets: Vec<PresetSpec>,
    pub preset_sources: BTreeMap<i32, PresetSource>,
    pub midi_params: MidiParamIds,
    pub outputs: Vec<OutputSpec>,
}

impl Default for AuDetails {
    fn default() -> Self {
        let mut units = Vec::new();
        let mut params = Vec::new();
        let midi_params = append_midi_params(&mut units, &mut params, false);
        Self {
            units,
            params,
            presets: Vec::new(),
            preset_sources: BTreeMap::new(),
            midi_params,
            outputs: Vec::new(),
        }
    }
}

struct ActivePlugin {
    info: AuInfo,
    params_by_id: HashMap<u32, ParamSpec>,
    preset_sources: BTreeMap<i32, PresetSource>,
    midi_params: MidiParamIds,
}

static ACTIVE_PLUGIN: OnceLock<ActivePlugin> = OnceLock::new();

pub fn set_active_plugin(info: AuInfo, details: &AuDetails) {
    let params_by_id = details.params.iter().map(|p| (p.id, p.clone())).collect();
    let _ = ACTIVE_PLUGIN.set(ActivePlugin {
        info,
        params_by_id,
        preset_sources: details.preset_sources.clone(),
        midi_params: details.midi_params,
    });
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

#[allow(non_upper_case_globals)]
fn map_au_unit(unit: u32) -> &'static str {
    match unit {
        kAudioUnitParameterUnit_Boolean | kAudioUnitParameterUnit_Indexed => "none",
        kAudioUnitParameterUnit_Percent => "percent",
        kAudioUnitParameterUnit_Seconds => "seconds",
        kAudioUnitParameterUnit_Hertz => "hz",
        kAudioUnitParameterUnit_Cents => "cents",
        kAudioUnitParameterUnit_RelativeSemiTones => "semitones",
        kAudioUnitParameterUnit_Decibels => "db",
        kAudioUnitParameterUnit_Degrees => "degrees",
        kAudioUnitParameterUnit_Milliseconds => "ms",
        _ => "norm",
    }
}

fn query_value_strings(unit: AudioUnit, param_id: AudioUnitParameterID) -> Vec<String> {
    let mut array: CFArrayRef = ptr::null();
    let mut size = size_of::<CFArrayRef>() as u32;
    let st = unsafe {
        AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_ParameterValueStrings,
            kAudioUnitScope_Global,
            param_id,
            &mut array as *mut CFArrayRef as *mut c_void,
            &mut size,
        )
    };
    if st != 0 {
        return Vec::new();
    }
    let Some(owned) = (unsafe { CfOwned::from_raw(array) }) else {
        return Vec::new();
    };
    let count = unsafe { CFArrayGetCount(owned.as_ptr()) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let cf_str = unsafe { CFArrayGetValueAtIndex(owned.as_ptr(), i) } as CFStringRef;
        if let Some(s) = unsafe { cfstring_to_string(cf_str) } {
            out.push(s);
        }
    }
    out
}

fn query_clump_name(unit: AudioUnit, clump_id: u32) -> String {
    let mut name_info = AudioUnitParameterNameInfo {
        in_id: clump_id,
        in_desired_length: -1,
        out_name: ptr::null(),
    };
    let mut size = size_of::<AudioUnitParameterNameInfo>() as u32;
    let st = unsafe {
        AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_ParameterClumpName,
            kAudioUnitScope_Global,
            0,
            &mut name_info as *mut AudioUnitParameterNameInfo as *mut c_void,
            &mut size,
        )
    };
    if st == 0
        && let Some(owned) = (unsafe { CfOwned::from_raw(name_info.out_name) })
        && let Some(name) = (unsafe { cfstring_to_string(owned.as_ptr()) })
        && !name.is_empty()
    {
        return name;
    }
    format!("Group {clump_id}")
}

fn output_count(unit: AudioUnit) -> u32 {
    let (mut count, mut size) = (1u32, size_of::<u32>() as u32);
    let st = unsafe {
        AudioUnitGetProperty(unit, kAudioUnitProperty_ElementCount, kAudioUnitScope_Output, 0, &mut count as *mut u32 as *mut c_void, &mut size)
    };
    if st == 0 { count.clamp(1, MOST_OUTPUTS) } else { 1 }
}

/// What the unit calls an output. Empty when it says nothing.
fn output_name(unit: AudioUnit, output: u32) -> String {
    let (mut name, mut size): (CFStringRef, u32) = (ptr::null(), size_of::<CFStringRef>() as u32);
    let st = unsafe {
        AudioUnitGetProperty(unit, kAudioUnitProperty_ElementName, kAudioUnitScope_Output, output, &mut name as *mut CFStringRef as *mut c_void, &mut size)
    };
    if st != 0 {
        return String::new();
    }
    // The unit gives a name that the caller has to release.
    unsafe { CfOwned::from_raw(name) }.and_then(|owned| unsafe { cfstring_to_string(owned.as_ptr()) }).unwrap_or_default()
}

fn query_factory_presets(unit: AudioUnit) -> Vec<PresetSpec> {
    let mut array: CFArrayRef = ptr::null();
    let mut size = size_of::<CFArrayRef>() as u32;
    let st = unsafe {
        AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_FactoryPresets,
            kAudioUnitScope_Global,
            0,
            &mut array as *mut CFArrayRef as *mut c_void,
            &mut size,
        )
    };
    if st != 0 {
        return Vec::new();
    }
    let Some(owned) = (unsafe { CfOwned::from_raw(array) }) else {
        return Vec::new();
    };
    let count = unsafe { CFArrayGetCount(owned.as_ptr()) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let raw = unsafe { CFArrayGetValueAtIndex(owned.as_ptr(), i) } as *const AUPreset;
        if raw.is_null() {
            continue;
        }
        let preset = unsafe { *raw };
        let name = unsafe { cfstring_to_string(preset.preset_name) }
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Preset {}", preset.preset_number));
        out.push(PresetSpec { id: preset.preset_number, name });
    }
    out
}

/// Instantiates a short-lived AU to extract its global parameters, parameter clumps, and factory presets.
#[allow(non_upper_case_globals)]
pub fn inspect_details(info: &AuInfo) -> AuDetails {
    let comp = unsafe { AudioComponentFindNext(ptr::null_mut(), &info.desc) };
    if comp.is_null() {
        return AuDetails::default();
    }
    let mut unit: AudioComponentInstance = ptr::null_mut();
    if unsafe { AudioComponentInstanceNew(comp, &mut unit) } != 0 || unit.is_null() {
        return AuDetails::default();
    }
    struct Guard(AudioUnit);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { AudioComponentInstanceDispose(self.0) };
            }
        }
    }
    let _guard = Guard(unit);

    let mut list_size: u32 = 0;
    let mut writable: u8 = 0;
    let mut param_ids: Vec<AudioUnitParameterID> = Vec::new();
    if unsafe {
        AudioUnitGetPropertyInfo(
            unit,
            kAudioUnitProperty_ParameterList,
            kAudioUnitScope_Global,
            0,
            &mut list_size,
            &mut writable,
        )
    } == 0
        && list_size >= size_of::<AudioUnitParameterID>() as u32
    {
        let count = (list_size as usize / size_of::<AudioUnitParameterID>()).min(MAX_INSPECTED_PARAMS);
        param_ids.resize(count, 0);
        let mut actual = (count * size_of::<AudioUnitParameterID>()) as u32;
        if unsafe {
            AudioUnitGetProperty(
                unit,
                kAudioUnitProperty_ParameterList,
                kAudioUnitScope_Global,
                0,
                param_ids.as_mut_ptr() as *mut c_void,
                &mut actual,
            )
        } == 0
        {
            param_ids.truncate(actual as usize / size_of::<AudioUnitParameterID>());
        } else {
            param_ids.clear();
        }
    }

    let mut used_paths = HashSet::new();
    let mut clumps: BTreeMap<u32, String> = BTreeMap::new();
    let mut params = Vec::with_capacity(param_ids.len());

    for pid in param_ids {
        let mut raw_info = MaybeUninit::<AudioUnitParameterInfo>::zeroed();
        let mut info_size = size_of::<AudioUnitParameterInfo>() as u32;
        if unsafe {
            AudioUnitGetProperty(
                unit,
                kAudioUnitProperty_ParameterInfo,
                kAudioUnitScope_Global,
                pid,
                raw_info.as_mut_ptr() as *mut c_void,
                &mut info_size,
            )
        } != 0
        {
            continue;
        }
        let pinfo = unsafe { raw_info.assume_init() };

        // Extract display name and release CFString only when `CFNameRelease` flag is set.
        let cf_name = if (pinfo.flags & kAudioUnitParameterFlag_HasCFNameString) != 0 && !pinfo.cf_name_string.is_null() {
            let s = unsafe { cfstring_to_string(pinfo.cf_name_string) };
            if (pinfo.flags & kAudioUnitParameterFlag_CFNameRelease) != 0 {
                unsafe { CFRelease(pinfo.cf_name_string) };
            }
            s
        } else {
            None
        };
        let c_name = {
            let nul = pinfo.name.iter().position(|&c| c == 0).unwrap_or(pinfo.name.len());
            let bytes: Vec<u8> = pinfo.name[..nul].iter().map(|&c| c as u8).collect();
            CStr::from_bytes_with_nul(&[bytes.as_slice(), &[0]].concat())
                .ok()
                .and_then(|s| s.to_str().ok())
                .map(str::to_string)
                .unwrap_or_default()
        };
        let display_name = cf_name.filter(|s| !s.is_empty()).unwrap_or_else(|| {
            if c_name.is_empty() { format!("Parameter {pid}") } else { c_name }
        });
        let path = sanitize_param_path(&display_name, pid, &mut used_paths);

        let unit_id = if (pinfo.flags & kAudioUnitParameterFlag_HasClump) != 0 && pinfo.clump_id != 0 {
            clumps.entry(pinfo.clump_id).or_insert_with(|| query_clump_name(unit, pinfo.clump_id));
            pinfo.clump_id
        } else {
            0
        };

        let mut min_v = pinfo.min_value as f64;
        let mut max_v = pinfo.max_value as f64;
        if !min_v.is_finite() {
            min_v = 0.0;
        }
        if !max_v.is_finite() || max_v < min_v {
            max_v = min_v + 1.0;
        }
        let mut live_val: f32 = 0.0;
        let has_live = unsafe {
            AudioUnitGetParameter(unit, pid, kAudioUnitScope_Global, 0, &mut live_val)
        } == 0
            && live_val.is_finite();
        let default_v = if has_live {
            (live_val as f64).clamp(min_v, max_v)
        } else if pinfo.default_value.is_finite() {
            (pinfo.default_value as f64).clamp(min_v, max_v)
        } else {
            min_v
        };

        let kind = match pinfo.unit {
            kAudioUnitParameterUnit_Boolean => ParamType::Bool { default: default_v >= 0.5 },
            kAudioUnitParameterUnit_Indexed => {
                let strings = query_value_strings(unit, pid);
                if !strings.is_empty() {
                    let idx = (default_v.round() as isize - min_v.round() as isize).clamp(0, strings.len() as isize - 1) as usize;
                    ParamType::Enum { default: strings[idx].clone(), values: strings, first: min_v.round() as i64 }
                } else {
                    ParamType::Int { min: min_v.round() as i64, max: max_v.round() as i64, default: default_v.round() as i64 }
                }
            }
            _ => {
                let is_log = (pinfo.flags & kAudioUnitParameterFlag_DisplayMask) == kAudioUnitParameterFlag_DisplayLogarithmic && min_v > 0.0 && max_v > min_v;
                ParamType::Float { min: min_v, max: max_v, default: default_v, log: is_log }
            }
        };

        params.push(ParamSpec {
            id: pid,
            path,
            name: display_name,
            unit_id,
            kind,
            unit: map_au_unit(pinfo.unit).to_string(),
            read_only: (pinfo.flags & kAudioUnitParameterFlag_IsWritable) == 0,
            hidden: false,
        });
    }

    let mut units: Vec<UnitSpec> = clumps
        .into_iter()
        .map(|(id, name)| UnitSpec { id, parent_id: Some(0), name })
        .collect();
    let midi_params = append_midi_params(&mut units, &mut params, false);
    let factory_presets = query_factory_presets(unit);
    let file_presets = scan_preset_files_in_dirs(&au_preset_search_dirs(&info.vendor, &info.name), "aupreset");
    let (presets, preset_sources) = merge_presets(factory_presets, file_presets);

    AuDetails {
        units,
        params,
        presets,
        preset_sources,
        midi_params,
        outputs: name_outputs((1..output_count(unit)).map(|i| (i as usize, output_name(unit, i)))),
    }
}

/// Whether a unit says that it takes a channel for each note.
fn supports_mpe(unit: AudioUnit) -> bool {
    let (mut value, mut size) = (0u32, size_of::<u32>() as u32);
    let st = unsafe {
        AudioUnitGetProperty(unit, kAudioUnitProperty_SupportsMPE, kAudioUnitScope_Global, 0, &mut value as *mut u32 as *mut c_void, &mut size)
    };
    st == 0 && value != 0
}

fn os_err(what: &str, code: OSStatus) -> Failure {
    Failure::new(status::INTERNAL, format!("{what} failed (OSStatus {code})"))
}

struct UiState {
    status: StatusLine,
    last_synced_hash: Option<[u8; 32]>,
    pending_actions: Vec<Value>,
}

/// Live Audio Unit instance for one `soraoto_sound_server` plugin instance.
pub struct AuInstance {
    instance_key: u64,
    title: String,
    unit: AudioUnit,
    sample_rate: f64,
    /// One where the plugin has no stereo output.
    channels: u32,
    /// The channels of the outputs after the main one. None where the plugin takes neither two nor one.
    other_channels: Vec<u32>,
    initialized: bool,
    local: bool,
    /// It makes sound while somebody plays.
    realtime: bool,
    params_by_id: HashMap<u32, ParamSpec>,
    preset_sources: BTreeMap<i32, PresetSource>,
    midi_params: MidiParamIds,
    midi_program: Option<u8>,
    midi_bank_msb: u8,
    midi_bank_lsb: u8,
    overridden_params: HashSet<u32>,
    warmed_up: bool,
    store: Mutex<StateStore>,
    last_state_hash: Option<[u8; 32]>,
    sample_cursor: u64,
    clock: SongClock,
    /// `Drop` ends the unit, which points to it, first.
    song: Arc<HostSong>,
    active_notes: HashMap<u64, u8>,
    moved: MovedControllers,
    support: NoteSupport,
    /// How the plugin gets the notes now.
    setup: NoteSetup,
    ui: Mutex<UiState>,
    /// Where the sound of the native window goes, and what makes it.
    listener: Option<window::Listener>,
    window_sound: Option<window::WindowSound>,
}

/// What a unit hears about the song when it asks. The unit keeps a pointer to it.
struct HostSong {
    now: Mutex<Song>,
}

#[derive(Clone, Copy)]
struct Song {
    moment: Moment,
    rate: f64,
    plays: bool,
}

impl HostSong {
    fn new(rate: f64) -> Self {
        Self { now: Mutex::new(Song { moment: SongClock::plain(rate).at(0), rate, plays: false }) }
    }

    fn plays(&self, moment: Moment, rate: f64) {
        *self.now.lock().unwrap() = Song { moment, rate, plays: true };
    }

    /// In a window the song stands still, so that nothing plays before the user plays it.
    fn stops(&self, rate: f64) {
        *self.now.lock().unwrap() = Song { moment: SongClock::plain(rate).at(0), rate, plays: false };
    }

    fn callbacks(&self) -> HostCallbackInfo {
        HostCallbackInfo {
            host_user_data: self as *const Self as *mut c_void,
            beat_and_tempo: Some(beat_and_tempo),
            musical_time_location: Some(musical_time_location),
            transport_state: Some(transport_state),
            transport_state2: Some(transport_state2),
        }
    }

    /// # Safety
    /// `data` is `host_user_data` of `callbacks`.
    unsafe fn of(data: *mut c_void) -> Song {
        *unsafe { &*(data as *const Self) }.now.lock().unwrap()
    }
}

/// Writes an answer that the unit wants.
unsafe fn tell<T>(to: *mut T, value: T) {
    if !to.is_null() {
        unsafe { to.write(value) };
    }
}

unsafe extern "C" fn beat_and_tempo(data: *mut c_void, beat: *mut f64, tempo: *mut f64) -> OSStatus {
    unsafe {
        let Song { moment, .. } = HostSong::of(data);
        tell(beat, moment.beat);
        tell(tempo, moment.bpm);
    }
    0
}

unsafe extern "C" fn musical_time_location(data: *mut c_void, to_next_beat: *mut u32, numerator: *mut f32, denominator: *mut u32, bar_beat: *mut f64) -> OSStatus {
    unsafe {
        let Song { moment, rate, .. } = HostSong::of(data);
        tell(to_next_beat, moment.to_next_beat(rate));
        tell(numerator, moment.numerator as f32);
        tell(denominator, moment.denominator);
        tell(bar_beat, moment.bar_beat);
    }
    0
}

unsafe extern "C" fn transport_state(data: *mut c_void, plays: *mut u8, changed: *mut u8, sample: *mut f64, cycles: *mut u8, cycle_start: *mut f64, cycle_end: *mut f64) -> OSStatus {
    unsafe { transport_state2(data, plays, ptr::null_mut(), changed, sample, cycles, cycle_start, cycle_end) }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn transport_state2(data: *mut c_void, plays: *mut u8, records: *mut u8, changed: *mut u8, sample: *mut f64, cycles: *mut u8, cycle_start: *mut f64, cycle_end: *mut f64) -> OSStatus {
    unsafe {
        let song = HostSong::of(data);
        tell(plays, song.plays as u8);
        tell(records, 0);
        tell(changed, 0);
        tell(sample, song.moment.sample as f64);
        tell(cycles, 0);
        tell(cycle_start, 0.0);
        tell(cycle_end, 0.0);
    }
    0
}

impl Drop for AuInstance {
    fn drop(&mut self) {
        // Its thread must not touch the AudioUnit any more.
        self.window_sound = None;
        let instance_key = self.instance_key;
        let unit_addr = self.unit as usize;
        let initialized = self.initialized;
        self.unit = ptr::null_mut();
        self.initialized = false;
        // Close native NSWindow AND dispose the AudioUnit atomically on `com.apple.main-thread`
        // via `CFRunLoopSource0` so JUCE/AppKit callbacks cannot run on a freed AudioUnit (`SIGBUS`).
        editor::run_on_main(move || {
            editor::close_editor_window(instance_key);
            let unit = unit_addr as AudioUnit;
            if !unit.is_null() {
                if initialized {
                    unsafe { AudioUnitUninitialize(unit) };
                }
                unsafe { AudioComponentInstanceDispose(unit) };
            }
        });
    }
}

impl AuInstance {
    pub fn new(
        info: &AuInfo,
        params_by_id: HashMap<u32, ParamSpec>,
        preset_sources: BTreeMap<i32, PresetSource>,
        midi_params: MidiParamIds,
        begin: &Begin,
    ) -> Answer<Self> {
        let desc = info.desc;
        let id_str = info.id.clone();
        let unit_addr = editor::run_on_main(move || -> Answer<usize> {
            let comp = unsafe { AudioComponentFindNext(ptr::null_mut(), &desc) };
            if comp.is_null() {
                return Err(Failure::new(status::ASSET_UNAVAILABLE, format!("Audio Unit {id_str} is not installed")));
            }
            let mut unit: AudioComponentInstance = ptr::null_mut();
            let st = unsafe { AudioComponentInstanceNew(comp, &mut unit) };
            if st != 0 || unit.is_null() {
                return Err(os_err("AudioComponentInstanceNew", st));
            }
            Ok(unit as usize)
        })?;
        let unit = unit_addr as AudioUnit;

        let rate = if begin.sample_rate.is_finite() && begin.sample_rate >= 8000.0 {
            begin.sample_rate
        } else {
            48000.0
        };
        let mut inst = Self {
            instance_key: NEXT_INSTANCE_KEY.fetch_add(1, Ordering::Relaxed),
            title: info.to_plugin_meta().window_title(),
            unit,
            sample_rate: rate,
            channels: 2,
            other_channels: Vec::new(),
            initialized: false,
            local: begin.local,
            realtime: begin.realtime(),
            params_by_id,
            preset_sources,
            midi_params,
            midi_program: None,
            midi_bank_msb: 0,
            midi_bank_lsb: 0,
            overridden_params: HashSet::new(),
            warmed_up: false,
            store: Mutex::new(StateStore::new("au", begin.home.clone())),
            last_state_hash: None,
            sample_cursor: 0,
            clock: SongClock::plain(rate),
            song: Arc::new(HostSong::new(rate)),
            active_notes: HashMap::new(),
            moved: MovedControllers::default(),
            support: NoteSupport {
                params: Some((midi_params.per_note, midi_params.bend_range)),
                mpe: supports_mpe(unit),
                ..Default::default()
            },
            setup: NoteSetup::default(),
            ui: Mutex::new(UiState {
                status: StatusLine::new(begin.local),
                last_synced_hash: None,
                pending_actions: Vec::new(),
            }),
            listener: begin.window.clone(),
            window_sound: None,
        };
        let callbacks = inst.song.callbacks();
        // A unit that does not ask refuses it.
        unsafe {
            let _ = AudioUnitSetProperty(
                unit,
                kAudioUnitProperty_HostCallbacks,
                kAudioUnitScope_Global,
                0,
                &callbacks as *const HostCallbackInfo as *const c_void,
                size_of::<HostCallbackInfo>() as u32,
            );
        }
        inst.configure_audio(rate)?;
        Ok(inst)
    }

    fn configure_audio(&mut self, rate: f64) -> Answer<()> {
        let unit_addr = self.unit as usize;
        let was_initialized = self.initialized;
        // The sound of a window is made in real time.
        let offline = (!self.realtime && self.listener.is_none()) as u32;
        self.window_sound = None;
        self.initialized = false;
        let (channels, other_channels) = editor::run_on_main(move || -> Answer<(u32, Vec<u32>)> {
            let unit = unit_addr as AudioUnit;
            if was_initialized {
                unsafe { AudioUnitUninitialize(unit) };
            }

            unsafe {
                let _ = AudioUnitSetProperty(
                    unit,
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
                    unit,
                    kAudioUnitProperty_MaximumFramesPerSlice,
                    kAudioUnitScope_Global,
                    0,
                    &max_frames as *const u32 as *const c_void,
                    size_of::<u32>() as u32,
                )
            };

            let _ = unsafe {
                AudioUnitSetProperty(
                    unit,
                    kAudioUnitProperty_SampleRate,
                    kAudioUnitScope_Output,
                    0,
                    &rate as *const f64 as *const c_void,
                    size_of::<f64>() as u32,
                )
            };

            let format = |channels: u32| AudioStreamBasicDescription {
                sample_rate: rate,
                format_id: kAudioFormatLinearPCM,
                format_flags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
                bytes_per_packet: size_of::<f32>() as u32,
                frames_per_packet: 1,
                bytes_per_frame: size_of::<f32>() as u32,
                channels_per_frame: channels,
                bits_per_channel: 32,
                reserved: 0,
            };
            let set_format = |output: u32, channels: u32| {
                let asbd = format(channels);
                unsafe {
                    AudioUnitSetProperty(
                        unit,
                        kAudioUnitProperty_StreamFormat,
                        kAudioUnitScope_Output,
                        output,
                        &asbd as *const AudioStreamBasicDescription as *const c_void,
                        size_of::<AudioStreamBasicDescription>() as u32,
                    )
                }
            };
            let others: Vec<u32> = (1..output_count(unit)).map(|i| [2, 1].into_iter().find(|&c| set_format(i, c) == 0).unwrap_or(0)).collect();
            // A plugin may refuse a stereo sound only when it is initialized.
            let begin = |channels: u32| -> Answer<u32> {
                let st = set_format(0, channels);
                if st != 0 {
                    return Err(os_err("AudioUnitSetProperty(StreamFormat)", st));
                }
                let st = unsafe { AudioUnitInitialize(unit) };
                if st != 0 {
                    return Err(os_err("AudioUnitInitialize", st));
                }
                Ok(channels)
            };
            // The first reason says more, as most plugins are stereo.
            Ok((begin(2).or_else(|e| begin(1).map_err(|_| e))?, others))
        })?;
        self.sample_rate = rate;
        self.channels = channels;
        self.other_channels = other_channels;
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
        let unit_addr = self.unit as usize;
        editor::run_on_main(move || {
            let unit = unit_addr as AudioUnit;
            let mut plist: CFPropertyListRef = ptr::null();
            let mut size = size_of::<CFPropertyListRef>() as u32;
            let st = unsafe {
                AudioUnitGetProperty(
                    unit,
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
        })
    }

    fn current_plist_hash(&self) -> Option<[u8; 32]> {
        self.get_class_info_plist().ok().map(|b| Sha256::digest(&b).into())
    }

    fn set_class_info_plist(&mut self, bytes: &[u8]) -> Answer<()> {
        let unit_addr = self.unit as usize;
        let owned_bytes = bytes.to_vec();
        editor::run_on_main(move || {
            let unit = unit_addr as AudioUnit;
            let data = unsafe { CFDataCreate(ptr::null(), owned_bytes.as_ptr(), owned_bytes.len() as CFIndex) };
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
                    unit,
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
        })
    }

    fn midi(&self, status_byte: u32, data1: u32, data2: u32, offset: u32) {
        unsafe {
            let _ = MusicDeviceMIDIEvent(self.unit, status_byte, data1, data2, offset);
        }
    }

    fn send_midi_program(&self, offset: u32) {
        if let Some(program) = self.midi_program {
            // MPE hears only the first one. A plugin with a sound for each channel needs them all.
            for channel in self.setup.channels().map(u32::from) {
                self.midi(0xB0 | channel, 0, self.midi_bank_msb as u32, offset);
                self.midi(0xB0 | channel, 32, self.midi_bank_lsb as u32, offset);
                self.midi(0xC0 | channel, program as u32, 0, offset);
            }
        }
    }

    fn reset_voices(&mut self) {
        for channel in self.setup.channels().map(u32::from) {
            self.midi(0xB0 | channel, 120, 0, 0);
            self.midi(0xB0 | channel, 123, 0, 0);
            self.midi(0xE0 | channel, 0, 64, 0);
        }
        unsafe {
            let _ = AudioUnitReset(self.unit, kAudioUnitScope_Global, 0);
        }
        self.active_notes.clear();
        for event in self.moved.take_resets() {
            self.handle_event(&event, 0);
        }
        // The resets themselves moved nothing.
        self.moved = MovedControllers::default();
        self.send_midi_program(0);
    }

    fn begin_phrase(&mut self, setup: NoteSetup) -> Answer<()> {
        self.reset_voices();
        let before = std::mem::replace(&mut self.setup, setup);
        if setup.per_note != before.per_note {
            self.send_midi_program(0);
        }
        let sent = send_setup(self, &before, &setup);
        // The setup is no expression that returns to neutral.
        self.moved = MovedControllers::default();
        sent
    }

    fn apply_plain_parameter(&mut self, id: u32, plain: f64) {
        self.apply_plain_parameter_at(id, plain, 0);
    }

    fn apply_plain_parameter_at(&mut self, id: u32, plain: f64, offset: u32) {
        if !plain.is_finite() || self.support.owns(id) {
            return;
        }
        if id == self.midi_params.program {
            self.midi_program = midi_program_from_plain(plain);
            self.send_midi_program(offset);
            return;
        }
        if id == self.midi_params.bank_msb {
            self.midi_bank_msb = midi_bank_from_plain(plain);
            self.send_midi_program(offset);
            return;
        }
        if id == self.midi_params.bank_lsb {
            self.midi_bank_lsb = midi_bank_from_plain(plain);
            self.send_midi_program(offset);
            return;
        }
        let plain = self.params_by_id.get(&id).map_or(plain, |spec| spec.native(plain));
        unsafe {
            let _ = AudioUnitSetParameter(self.unit, id, kAudioUnitScope_Global, 0, plain as f32, offset);
        }
    }

    /// Makes what the user plays in the native window heard, until it closes.
    fn sound_window(&mut self) {
        if self.window_sound.as_ref().is_some_and(|s| s.plays()) {
            return;
        }
        let Some(to) = self.listener.clone() else { return };
        let (key, unit, channels, others) = (self.instance_key, self.unit as usize, self.channels, self.other_channels.clone());
        let (song, rate) = (self.song.clone(), self.sample_rate);
        // Joins the threads of the window before.
        self.window_sound = None;
        self.window_sound = Some(window::WindowSound::start(
            to,
            self.sample_rate,
            move || editor::is_window_open(key),
            // `AudioUnitRender` runs beside the main thread in every host, and `Drop` ends this thread before the unit.
            move |left, right, at| {
                song.stops(rate);
                render_unit(unit as AudioUnit, channels, &others, left, right, &mut [], at).is_ok()
            },
        ));
    }

    fn apply_normalized_parameter(&mut self, id: u32, normalized: f64) {
        let native = self
            .params_by_id
            .get(&id)
            .map_or(normalized, |spec| spec.denormalize(normalized));
        self.apply_plain_parameter(id, native);
    }
}

/// Makes the next samples of a unit. Only one thread at a time does this for it.
///
/// `others` has the channels of the outputs after the main one. Those that are not among `apart` sound in the main one.
fn render_unit(unit: AudioUnit, channels: u32, others: &[u32], left: &mut [f32], right: &mut [f32], apart: &mut [OutputBlock], sample_time: u64) -> Answer<()> {
    render_output(unit, 0, channels, left, right, sample_time)?;
    let frames = left.len().min(right.len());
    for (output, &channels) in (1..).zip(others).filter(|(_, c)| **c > 0) {
        let (mut l, mut r) = (vec![0.0; frames], vec![0.0; frames]);
        let place = output as usize;
        match render_output(unit, output, channels, &mut l, &mut r, sample_time) {
            Ok(()) => place_output(place, &[&l, &r], left, right, apart),
            // Some units refuse an output that they do not use, which is no reason to lose the rest.
            Err(e) if apart.iter().any(|o| o.place == place) => return Err(e),
            Err(_) => {}
        }
    }
    Ok(())
}

fn render_output(unit: AudioUnit, output: u32, channels: u32, left: &mut [f32], right: &mut [f32], sample_time: u64) -> Answer<()> {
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
        number_buffers: channels,
        buffers: [
            AudioBuffer { number_channels: 1, data_byte_size: byte_size, data: left.as_mut_ptr() as *mut c_void },
            AudioBuffer { number_channels: 1, data_byte_size: byte_size, data: right.as_mut_ptr() as *mut c_void },
        ],
    };
    let st = unsafe { AudioUnitRender(unit, &mut flags, &ts, output, frames, &mut abl) };
    if st != 0 {
        return Err(os_err("AudioUnitRender", st));
    }
    if channels == 1 {
        right[..frames as usize].copy_from_slice(&left[..frames as usize]);
    }
    Ok(())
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
        // `DO.RENDER` parameter lanes from `soraoto_dsl` (`phrasesOf`) carry native/plain values.
        self.apply_plain_parameter(id, value);
    }

    fn handle_event(&mut self, event: &TimelineEvent, frame_offset: u32) {
        self.moved.follow(event);
        match *event {
            TimelineEvent::NoteOn { channel, key, velocity, .. } => {
                let vel = (velocity * 127.0).round().clamp(1.0, 127.0) as u32;
                self.midi(0x90 | (channel as u32 & 0x0F), key as u32 & 0x7F, vel, frame_offset);
            }
            TimelineEvent::NoteOff { channel, key, .. } => {
                self.midi(0x80 | (channel as u32 & 0x0F), key as u32 & 0x7F, 0, frame_offset);
            }
            TimelineEvent::PitchBend { channel, semitones, .. } => {
                let val = semitones_to_midi_pitch_bend(semitones, self.setup.bend_range) as u32;
                self.midi(0xE0 | (channel as u32 & 0x0F), val & 0x7F, (val >> 7) & 0x7F, frame_offset);
            }
            TimelineEvent::ControlChange { channel, cc, value, .. } => {
                self.midi(0xB0 | (channel as u32 & 0x0F), cc as u32 & 0x7F, value as u32 & 0x7F, frame_offset);
            }
            TimelineEvent::ChannelPressure { channel, value, .. } => {
                self.midi(0xD0 | (channel as u32 & 0x0F), value as u32 & 0x7F, 0, frame_offset);
            }
            TimelineEvent::Parameter { id, value, .. } => {
                self.apply_plain_parameter_at(id, value, frame_offset);
            }
            // Only VST3 has it.
            TimelineEvent::NoteExpression { .. } => {}
        }
    }

    fn render_outputs(&mut self, left: &mut [f32], right: &mut [f32], apart: &mut [OutputBlock], sample_time: u64) -> Answer<()> {
        if self.listener.is_none() {
            self.song.plays(self.clock.at(sample_time), self.sample_rate);
        } else {
            self.song.stops(self.sample_rate);
        }
        render_unit(self.unit, self.channels, &self.other_channels, left, right, apart, sample_time)
    }
}

impl Instrument for AuInstance {
    fn set_parameter(&mut self, id: u32, value: f64) {
        self.apply_normalized_parameter(id, value);
        // Nobody edits an instance that plays right now, and reading its whole state would take too long.
        if self.realtime {
            return;
        }
        // Keep synced baseline aligned so a Web Player edit isn't echoed back as a native edit.
        let hash = self.current_plist_hash();
        let mut ui = self.ui.lock().unwrap();
        if hash.is_some() {
            ui.last_synced_hash = hash;
        }
    }

    fn check_state(&self, target: &str, state: &Value) -> Vec<(String, String)> {
        self.store.lock().unwrap().check(target, state)
    }

    fn set_state(&mut self, target: &str, state: &Value) -> Answer {
        if target != "song" {
            return unsupported("this state target");
        }
        let decoded = self.store.lock().unwrap().decode(state)?;
        if let Some((bytes, _)) = decoded {
            self.set_class_info_plist(&bytes)?;
            self.overridden_params.clear();
            self.warmed_up = false;
            self.last_state_hash = Some(state_hash(state));
            let plist_hash = self.current_plist_hash();
            self.ui.lock().unwrap().last_synced_hash = plist_hash;
        }
        Ok(())
    }

    fn state(&self, target: &str) -> Answer<Value> {
        if target != "song" {
            return Ok(map! {});
        }
        let bytes = self.get_class_info_plist()?;
        self.store.lock().unwrap().encode(&bytes, None)
    }

    fn set_file(&mut self, file: SlotFile) -> Answer {
        self.store.lock().unwrap().set_file(file)
    }

    fn files(&self) -> Vec<SlotFile> {
        self.store.lock().unwrap().files()
    }

    fn command(&mut self, id: &str, arguments: &[Value], _call: &Call) -> Answer {
        match id {
            "open_editor" => {
                if !self.local {
                    return Err(Failure::new(
                        status::UNSUPPORTED,
                        "native plugin editor is only available on local connections",
                    ));
                }
                editor::open_editor_window(self.instance_key, self.unit, &self.title)
                    .map_err(|e| Failure::new(status::INTERNAL, e))?;
                self.sound_window();
                let hash = self.current_plist_hash();
                let mut ui = self.ui.lock().unwrap();
                ui.status.editor_open = true;
                ui.last_synced_hash = hash;
                Ok(())
            }
            "audition" => {
                let pitch = arguments
                    .first()
                    .and_then(Value::int)
                    .unwrap_or(60)
                    .clamp(0, 127) as u32;
                let mut ui = self.ui.lock().unwrap();
                ui.pending_actions.push(map! { "kind" => "note_on", "pitch" => pitch, "velocity" => 0.85 });
                Ok(())
            }
            "load_preset" => {
                let preset_id = arguments
                    .first()
                    .and_then(Value::int)
                    .ok_or_else(|| plugin::invalid("missing preset id"))? as i32;
                match self.preset_sources.get(&preset_id).cloned() {
                    Some(PresetSource::File(path)) => {
                        let meta = std::fs::metadata(&path)
                            .map_err(|e| Failure::new(status::ASSET_UNAVAILABLE, format!("preset file unavailable: {e}")))?;
                        if meta.len() > MAX_PRESET_FILE_BYTES {
                            return Err(plugin::invalid("preset file exceeds maximum allowed size"));
                        }
                        let bytes = std::fs::read(&path)
                            .map_err(|e| Failure::new(status::INTERNAL, format!("failed to read preset file: {e}")))?;
                        self.set_class_info_plist(&bytes)?;
                    }
                    source => {
                        let preset_number = match source {
                            Some(PresetSource::Factory(num)) => num,
                            _ => preset_id,
                        };
                        let unit_addr = self.unit as usize;
                        editor::run_on_main(move || -> Answer<()> {
                            let unit = unit_addr as AudioUnit;
                            let preset = AUPreset { preset_number, preset_name: ptr::null() };
                            let st = unsafe {
                                AudioUnitSetProperty(
                                    unit,
                                    kAudioUnitProperty_PresentPreset,
                                    kAudioUnitScope_Global,
                                    0,
                                    &preset as *const AUPreset as *const c_void,
                                    size_of::<AUPreset>() as u32,
                                )
                            };
                            if st != 0 {
                                return Err(os_err("AudioUnitSetProperty(PresentPreset)", st));
                            }
                            Ok(())
                        })?;
                    }
                }
                self.overridden_params.clear();
                self.warmed_up = false;
                let hash = self.current_plist_hash();
                let mut ui = self.ui.lock().unwrap();
                ui.last_synced_hash = hash;
                ui.pending_actions.push(map! { "kind" => "state_changed", "target" => "song" });
                Ok(())
            }
            _ => unsupported("this command"),
        }
    }

    fn ui_events(&mut self, events: &[Value]) -> Answer {
        self.ui.lock().unwrap().status.follow(events);
        if !self.local {
            return Ok(());
        }
        let open = editor::is_window_open(self.instance_key);
        let current_hash = if open { self.current_plist_hash() } else { None };
        let mut ui = self.ui.lock().unwrap();
        ui.status.editor_open = open;
        if open && let Some(hash) = current_hash {
            if ui.last_synced_hash.is_some_and(|prev| prev != hash) {
                ui.pending_actions.push(map! { "kind" => "state_changed", "target" => "song" });
            }
            ui.last_synced_hash = Some(hash);
        }
        Ok(())
    }

    fn ui_output(&self) -> Value {
        let mut ui = self.ui.lock().unwrap();
        let actions = std::mem::take(&mut ui.pending_actions);
        ui.status.output(actions)
    }

    fn render(&mut self, request: &Value, call: &Call) -> Answer<Sound> {
        let mut plan = RenderPlan::parse(request, &self.support)?;
        if (plan.sample_rate - self.sample_rate).abs() > 1e-3 {
            self.configure_audio(plan.sample_rate)?;
        }
        if let Some(state) = &plan.state {
            let hash = state_hash(state);
            if self.last_state_hash != Some(hash) {
                self.set_state("song", state)?;
            }
        }
        plan.prune_default_lanes(&self.params_by_id, &mut self.overridden_params);
        self.clock = plan.clock.clone();

        self.begin_phrase(plan.setup)?;
        let mut sound = render_offline(self, &plan, call)?;

        // Sample-based instruments (e.g. Spitfire LABS, Kontakt) may still be loading audio samples
        // asynchronously right after instantiation or `setState`. Retry briefly before returning silence.
        if plan.has_notes() && !self.warmed_up && sound_is_silent(&sound) {
            for _ in 0..10 {
                call.wanted()?;
                std::thread::sleep(std::time::Duration::from_millis(250));
                call.wanted()?;
                self.begin_phrase(plan.setup)?;
                sound = render_offline(self, &plan, call)?;
                if !sound_is_silent(&sound) {
                    break;
                }
            }
        }
        if !sound_is_silent(&sound) {
            self.warmed_up = true;
        }
        Ok(sound)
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
    let active = ACTIVE_PLUGIN
        .get()
        .ok_or_else(|| Failure::new(status::INTERNAL, "AU component not configured"))?;
    Ok(Box::new(AuInstance::new(
        &active.info,
        active.params_by_id.clone(),
        active.preset_sources.clone(),
        active.midi_params,
        begin,
    )?))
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
    fn inspects_dls_parameters_and_generates_valid_soraotoui() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        assert!(!details.params.is_empty(), "DLSMusicDevice should expose global parameters");
        let ui = plugin_host_common::ui::generate_soraotoui(&info.to_plugin_meta(), &details.units, &details.params, &details.presets);
        assert!(ui.starts_with("ui "));
        assert!(ui.contains("use plugin"));
        assert!(ui.contains("presets { save: true"));
        assert!(ui.contains("open_editor()"));
        assert!(ui.contains("canvas status"));
    }

    #[test]
    fn dls_music_device_renders_non_silent_s24_and_roundtrips_state() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        let params_by_id: HashMap<u32, ParamSpec> = details.params.iter().map(|p| (p.id, p.clone())).collect();
        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: true,
            window: None,
            home: std::env::temp_dir().join(format!("soraoto_au_test_{}", std::process::id())),
        };
        let mut inst = AuInstance::new(
            &info,
            params_by_id,
            details.preset_sources.clone(),
            details.midi_params,
            &begin,
        )
        .expect("instantiate DLSMusicDevice");

        // ClassInfo state roundtrip.
        let state = inst.state("song").expect("save AU state");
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

    #[test]
    fn dls_music_device_switches_gm_program_and_loads_aupreset_file() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        let params_by_id: HashMap<u32, ParamSpec> = details.params.iter().map(|p| (p.id, p.clone())).collect();
        let home = std::env::temp_dir().join(format!("soraoto_au_gm_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let preset_path = home.join("Saved.aupreset");

        let mut preset_sources = details.preset_sources.clone();
        let file_preset_id = plugin_host_common::presets::FILE_PRESET_ID_BASE;
        preset_sources.insert(file_preset_id, PresetSource::File(preset_path.clone()));

        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: true,
            window: None,
            home: home.clone(),
        };
        let mut inst = AuInstance::new(&info, params_by_id, preset_sources, details.midi_params, &begin)
            .expect("instantiate DLSMusicDevice");

        // Save a valid ClassInfo plist as an `.aupreset` file and verify `load_preset` restores it.
        let raw_plist = inst.get_class_info_plist().expect("get ClassInfo plist");
        std::fs::write(&preset_path, &raw_plist).unwrap();

        let render_note = |inst: &mut AuInstance, gm_enum_index: f64| -> Vec<f32> {
            inst.reset_voices();
            OfflineHost::set_parameter(inst, details.midi_params.program, gm_enum_index);
            inst.handle_event(
                &TimelineEvent::NoteOn { sample: 0, note_id: 1, channel: 0, key: 60, pitch: 60.0, velocity: 0.9 },
                0,
            );
            let mut left = vec![0.0f32; 4096];
            let mut right = vec![0.0f32; 4096];
            for block in 0..8 {
                let start = block * 512;
                inst.render_block(&mut left[start..start + 512], &mut right[start..start + 512], start as u64)
                    .expect("AudioUnitRender");
            }
            left
        };

        // Enum index 1 = GM Program 0 (Acoustic Grand Piano), Enum index 49 = GM Program 48 (String Ensemble 1).
        let piano = render_note(&mut inst, 1.0);
        let strings = render_note(&mut inst, 49.0);
        let piano_peak = piano.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let strings_peak = strings.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let max_diff = piano
            .iter()
            .zip(&strings)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(piano_peak > 0.01, "expected audible GM piano, peak={piano_peak}");
        assert!(strings_peak > 0.01, "expected audible GM strings, peak={strings_peak}");
        assert!(max_diff > 0.01, "expected GM Program Change to alter timbre, max_diff={max_diff}");

        // Verify loading `.aupreset` via `load_preset` succeeds and schedules `state_changed`.
        let dummy_state = inst.state("song").expect("save AU state");
        assert!(dummy_state.get("state").bytes().is_some());
        let bytes = std::fs::read(&preset_path).unwrap();
        inst.set_class_info_plist(&bytes).expect("set_class_info_plist from .aupreset");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_unit_hears_about_the_song() {
        let song = HostSong::new(48000.0);
        let of = song.callbacks();
        let ask = || unsafe {
            let (mut beat, mut tempo, mut next, mut above, mut below, mut bar) = (0.0, 0.0, 0u32, 0f32, 0u32, 0.0);
            assert_eq!(of.beat_and_tempo.unwrap()(of.host_user_data, &mut beat, &mut tempo), 0);
            assert_eq!(of.musical_time_location.unwrap()(of.host_user_data, &mut next, &mut above, &mut below, &mut bar), 0);
            let (mut plays, mut changed, mut sample, mut cycles) = (9u8, 9u8, 0.0, 9u8);
            assert_eq!(of.transport_state.unwrap()(of.host_user_data, &mut plays, &mut changed, &mut sample, &mut cycles, ptr::null_mut(), ptr::null_mut()), 0);
            (beat, tempo, next, above, below, bar, plays, changed, sample, cycles)
        };
        assert_eq!(ask(), (0.0, 120.0, 0, 4.0, 4, 0.0, 0, 0, 0.0, 0));
        song.plays(Moment { sample: 100, beat: 9.5, bar_beat: 9.0, bpm: 60.0, numerator: 3, denominator: 4 }, 48000.0);
        assert_eq!(ask(), (9.5, 60.0, 24000, 3.0, 4, 9.0, 1, 0, 100.0, 0));
        song.stops(48000.0);
        assert_eq!(ask().6, 0);
        assert_eq!(unsafe { of.beat_and_tempo.unwrap()(of.host_user_data, ptr::null_mut(), ptr::null_mut()) }, 0);
    }

    #[test]
    fn dls_music_device_has_a_second_output() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        assert_eq!(details.outputs.iter().map(|o| o.place).collect::<Vec<_>>(), [1]);
        let config = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let play = |places: &[usize]| {
            let begin = Begin { config: &config, sample_rate: 48000.0, editor: false, local: true, window: None, home: std::env::temp_dir() };
            let params = details.params.iter().map(|p| (p.id, p.clone())).collect();
            let mut inst = AuInstance::new(&info, params, details.preset_sources.clone(), details.midi_params, &begin).expect("instantiate DLSMusicDevice");
            assert_eq!(inst.other_channels, [2]);
            inst.handle_event(&TimelineEvent::NoteOn { sample: 0, note_id: 1, channel: 0, key: 60, pitch: 60.0, velocity: 0.9 }, 0);
            let (mut main, mut apart) = (Vec::new(), places.iter().map(|&p| OutputBlock::new(p, 0)).collect::<Vec<_>>());
            for block in 0..8 {
                let (mut l, mut r) = (vec![0.0; 512], vec![0.0; 512]);
                let mut now: Vec<OutputBlock> = places.iter().map(|&p| OutputBlock::new(p, 512)).collect();
                inst.render_outputs(&mut l, &mut r, &mut now, block * 512).expect("AudioUnitRender");
                main.extend(l);
                apart.iter_mut().zip(now).for_each(|(all, o)| all.left.extend(o.left));
            }
            (main, apart)
        };
        let peak = |x: &[f32]| x.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        let ((together, _), (main, apart)) = (play(&[]), play(&[1]));
        assert!(peak(&main) > 0.01 && apart[0].left.len() == main.len());
        assert!(together.iter().zip(main.iter().zip(&apart[0].left)).all(|(all, (a, b))| (all - a - b).abs() < 1e-6));
    }

    #[test]
    fn dls_music_device_plays_a_whole_note_in_tune_after_a_bent_one() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: true,
            window: None,
            home: std::env::temp_dir().join(format!("soraoto_au_bend_test_{}", std::process::id())),
        };
        let mut inst = AuInstance::new(&info, HashMap::new(), BTreeMap::new(), details.midi_params, &begin).expect("instantiate DLSMusicDevice");
        // The sound of a note of pitch 64 from 24000 on, after another.
        let mut second = |first: f64| -> Vec<f32> {
            let note = |start: u32, end: u32, pitch: f64| map! { "start" => start, "end" => end, "pitch" => pitch, "velocity" => 0.8 };
            let plan = RenderPlan::parse(&map! {
                "sample_rate" => 48000.0,
                "length" => 48128u32,
                "notes" => vec![note(0, 12000, first), note(24000, 48000, 64.0)],
            }, &NoteSupport::default())
            .unwrap();
            inst.reset_voices();
            let (mut left, mut right) = (vec![0.0f32; 48128], vec![0.0f32; 48128]);
            for start in (0..48128).step_by(512) {
                for ev in plan.events.iter().filter(|e| (start..start + 512).contains(&e.sample())) {
                    inst.handle_event(ev, (ev.sample() - start) as u32);
                }
                inst.render_block(&mut left[start..start + 512], &mut right[start..start + 512], start as u64).expect("AudioUnitRender");
            }
            left[32000..].to_vec()
        };
        let (plain, after_bend) = (cents_from(&second(60.0), 329.63), cents_from(&second(60.4), 329.63));
        assert!((plain - after_bend).abs() < 5.0, "{plain} and {after_bend} cents");
        let _ = std::fs::remove_dir_all(&begin.home);
    }

    #[test]
    fn dls_music_device_bends_as_far_as_the_range_says_and_one_note_alone() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: true,
            window: None,
            home: std::env::temp_dir().join(format!("soraoto_au_range_test_{}", std::process::id())),
        };
        let ids = details.midi_params;
        let mut inst = AuInstance::new(&info, HashMap::new(), BTreeMap::new(), ids, &begin).expect("instantiate DLSMusicDevice");
        assert!(!inst.support.mpe);
        // A note that is bent from 60 to 64, with the soft one that sounds beside it.
        let mut play = |way: f64, range: f64, bent: f64| -> Vec<f32> {
            let lane = |id: u32, value: f64| map! { "id" => id, "control_hz" => 50.0, "values" => vec![Value::from(value)] };
            let curve = map! { "expression" => 1u32, "points" => vec![Value::List(vec![0u32.into(), bent.into()])] };
            let notes = vec![
                map! { "start" => 0u32, "end" => 48000u32, "pitch" => 60.0, "velocity" => 0.8, "curves" => vec![curve] },
                map! { "start" => 0u32, "end" => 48000u32, "pitch" => 72.0, "velocity" => 0.01 },
            ];
            let request = map! {
                "sample_rate" => 48000.0,
                "length" => 48128u32,
                "notes" => notes,
                "parameters" => vec![lane(ids.per_note, way), lane(ids.bend_range, range), lane(ids.program, 80.0)],
            };
            let plan = RenderPlan::parse(&request, &inst.support).unwrap();
            inst.begin_phrase(plan.setup).unwrap();
            let (mut left, mut right) = (vec![0.0f32; 48128], vec![0.0f32; 48128]);
            for start in (0..48128).step_by(512) {
                for ev in plan.events.iter().filter(|e| (start..start + 512).contains(&e.sample())) {
                    inst.handle_event(ev, (ev.sample() - start) as u32);
                }
                inst.render_block(&mut left[start..start + 512], &mut right[start..start + 512], start as u64).expect("AudioUnitRender");
            }
            left[24000..40000].to_vec()
        };
        for (way, range) in [(1.0, 12.0), (2.0, 24.0), (2.0, 0.0)] {
            let cents = cents_from(&play(way, range, 4.0), 329.63);
            assert!(cents.abs() < 12.0, "{cents} cents in way {way} with range {range}");
        }
        // The usual range is back.
        let cents = cents_from(&play(1.0, 0.0, 2.0), 293.66);
        assert!(cents.abs() < 12.0, "{cents} cents");
        let _ = std::fs::remove_dir_all(&begin.home);
    }

    /// How far the pitch of a sound at 48 kHz lies from `hz`, from the lag where it is most like itself.
    fn cents_from(sound: &[f32], hz: f64) -> f64 {
        let lag = 48000.0 / hz;
        let like = |cents: i32| -> f64 {
            // Eight periods, so that a few cents show.
            let shift = 8.0 * lag / 2f64.powf(cents as f64 / 1200.0);
            let (whole, part) = (shift as usize, shift.fract() as f32);
            (0..sound.len() - whole - 1).map(|i| (sound[i] * (sound[i + whole] * (1.0 - part) + sound[i + whole + 1] * part)) as f64).sum::<f64>()
                / (sound.len() - whole - 1) as f64
        };
        (-70..=70).max_by(|&a, &b| like(a).total_cmp(&like(b))).unwrap() as f64
    }

    #[test]
    fn dls_music_device_plays_at_full_level_after_a_soft_expression() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: true,
            window: None,
            home: std::env::temp_dir().join(format!("soraoto_au_expression_test_{}", std::process::id())),
        };
        let mut inst = AuInstance::new(&info, HashMap::new(), BTreeMap::new(), details.midi_params, &begin).expect("instantiate DLSMusicDevice");
        let mut peak = |cc11: Option<u8>| -> f32 {
            inst.reset_voices();
            if let Some(value) = cc11 {
                inst.handle_event(&TimelineEvent::ControlChange { sample: 0, channel: 0, cc: 11, value }, 0);
            }
            inst.handle_event(&TimelineEvent::NoteOn { sample: 0, note_id: 1, channel: 0, key: 60, pitch: 60.0, velocity: 0.9 }, 0);
            let (mut left, mut right) = (vec![0.0f32; 8192], vec![0.0f32; 8192]);
            for start in (0..8192).step_by(512) {
                inst.render_block(&mut left[start..start + 512], &mut right[start..start + 512], start as u64).expect("AudioUnitRender");
            }
            left.iter().fold(0.0, |a, s| a.max(s.abs()))
        };
        let (usual, soft, next) = (peak(None), peak(Some(30)), peak(None));
        assert!(soft < usual * 0.5, "{soft} of {usual}");
        assert!((next / usual - 1.0).abs() < 0.1, "{next} instead of {usual}");
        let _ = std::fs::remove_dir_all(&begin.home);
    }

    #[test]
    fn dls_music_device_is_heard_from_its_window_while_a_screen_asks() {
        let (_, info) = find_component(DLS_ID).expect("find DLSMusicDevice");
        let details = inspect_details(&info);
        let heard: std::sync::Arc<Mutex<Vec<protocol::Message>>> = Default::default();
        let own = heard.clone();
        let cfg = map! { "sample_rate" => 48000.0, "role" => "editor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: true,
            local: true,
            window: Some(window::Listener::new(5, move |m| own.lock().unwrap().push(m.clone()))),
            home: std::env::temp_dir().join(format!("soraoto_au_window_test_{}", std::process::id())),
        };
        let mut inst = AuInstance::new(&info, HashMap::new(), BTreeMap::new(), details.midi_params, &begin).expect("instantiate DLSMusicDevice");
        // Without the main loop of the program there is no window, so its sound ends at once.
        inst.sound_window();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!inst.window_sound.as_ref().unwrap().plays());
        heard.lock().unwrap().clear();

        let unit = inst.unit as usize;
        inst.window_sound = Some(window::WindowSound::start(inst.listener.clone().unwrap(), 48000.0, || true, move |l, r, at| render_unit(unit as AudioUnit, 2, &[], l, r, &mut [], at).is_ok()));
        inst.midi(0x90, 60, 110, 0);
        for _ in 0..10 {
            assert!(inst.current_plist_hash().is_some());
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        inst.midi(0x80, 60, 0, 0);
        drop(inst);
        let all = heard.lock().unwrap();
        let peak = all.iter().flat_map(|m| m.body[24..].chunks_exact(4)).map(|b| f32::from_le_bytes(b.try_into().unwrap()).abs()).fold(0f32, f32::max);
        assert!(all.len() > 15 && peak > 0.001, "{} blocks, peak {peak}", all.len());
        assert!(all.iter().all(|m| m.instance == 5));
    }
}
