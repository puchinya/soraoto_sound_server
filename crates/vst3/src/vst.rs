//! VST3 instrument inspection, parameter/unit/preset extraction, state persistence, and offline rendering.
use crate::{
    com::{
        ComponentHandler, EventList, HandlerEvents, HostApplication, MemoryStream,
        ParameterChanges, host_context_ptr, parse_canonical_id, string128_to_string,
    },
    editor,
    module::Vst3Module,
    scanner::ScannedVst3,
};
use plugin::{Answer, Begin, Call, Instrument, SlotFile, Sound, block::Event as BlockEvent, unsupported, window};
use plugin_host_common::{
    OfflineHost, RenderPlan, StateStore, TimelineEvent,
    audio::sound_is_silent,
    descriptor::{ParamSpec, ParamType, PluginMeta, PresetSpec, UnitSpec, sanitize_param_path},
    presets::{
        MAX_PRESET_FILE_BYTES, MIDI_UNIT_ID, MidiParamIds, PresetSource,
        append_midi_params, merge_presets, midi_bank_from_plain, midi_program_from_plain,
        parse_vstpreset, scan_preset_files_in_dirs, vst3_preset_search_dirs,
        vstpreset_matches_class_id,
    },
    notes::{NoteExpressions, NoteSetup, NoteSupport, PerNote},
    outputs::{OutputBlock, OutputSpec, name_outputs, place_output},
    tempo::{SongClock, TimelineNeed},
    render_offline,
    state::state_hash,
    timeline::{MovedControllers, send_setup},
    ui::StatusLine,
};
use protocol::{Failure, Value, map, status};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::c_void,
    mem::MaybeUninit,
    path::Path,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use vst3::{
    ComPtr, ComWrapper, Interface,
    Steinberg::{
        FIDString, IBStream, IPluginBaseTrait, IPluginFactoryTrait, TUID,
        Vst::{
            AudioBusBuffers, AudioBusBuffers__type0, BusDirections_, BusInfo, ControllerNumbers_,
            Event, Event_::EventTypes_, Event__type0, IAudioProcessor, IAudioProcessorTrait,
            IComponent, IComponentHandler, IComponentTrait, IConnectionPoint,
            IConnectionPointTrait, IEditController, IEditControllerTrait, IEventList,
            IMidiMapping, IMidiMappingTrait, INoteExpressionController,
            INoteExpressionControllerTrait, INoteExpressionPhysicalUIMapping,
            INoteExpressionPhysicalUIMappingTrait, IParameterChanges, IProcessContextRequirements,
            IProcessContextRequirementsTrait, IProcessContextRequirements_, IUnitInfo, IUnitInfoTrait,
            MediaTypes_, NoteExpressionTypeIDs_, NoteExpressionTypeInfo, NoteExpressionValueEvent, NoteOffEvent, NoteOnEvent, ParameterInfo, ParameterInfo_::ParameterFlags_, PhysicalUIMap, PhysicalUIMapList, PhysicalUITypeIDs_,
            ProcessContext, ProcessContext_::StatesAndFlags_, ProcessData, ProcessModes_,
            ProcessSetup, ProgramListInfo, RestartFlags_, SpeakerArr, SymbolicSampleSizes_,
            UnitInfo, kInfiniteTail, kNoProgramListId,
        },
        kResultOk, tresult,
    },
};

const MAX_FRAMES_PER_BLOCK: i32 = 4096;
const MAX_INSPECTED_PARAMS: usize = 1024;
/// A plugin that takes more MIDI controllers than one channel has gives each of them a parameter of its own.
const CONTROLLERS_PER_CHANNEL: usize = ControllerNumbers_::kCountCtrlNumber as usize;
/// With the preset files these are as many as the generated screen shows.
const MAX_PROGRAMS: i32 = 512;
static NEXT_INSTANCE_KEY: AtomicU64 = AtomicU64::new(1);

/// Transfers non-`Send` VST3 COM wrappers/pointers synchronously across `editor::run_on_main`.
/// Safe because the calling worker thread blocks until the main-thread closure finishes.
struct SyncSend<T>(T);
unsafe impl<T> Send for SyncSend<T> {}

impl ScannedVst3 {
    pub fn to_plugin_meta(&self) -> PluginMeta {
        PluginMeta {
            id: self.id.clone(),
            name: self.name.clone(),
            vendor: self.vendor.clone(),
            version: self.version.clone(),
            format: "vst3",
        }
    }
}

/// Extracted detailed VST3 metadata (units, typed parameters, factory & OS presets, program change param).
#[derive(Clone, Debug)]
pub struct Vst3Details {
    pub units: Vec<UnitSpec>,
    pub params: Vec<ParamSpec>,
    pub presets: Vec<PresetSpec>,
    pub preset_sources: BTreeMap<i32, PresetSource>,
    pub program_change_param: Option<(u32, i32)>,
    pub midi_params: MidiParamIds,
    pub outputs: Vec<OutputSpec>,
    pub timeline: TimelineNeed,
}

impl Default for Vst3Details {
    fn default() -> Self {
        let mut units = Vec::new();
        let mut params = Vec::new();
        let midi_params = append_midi_params(&mut units, &mut params, true);
        Self {
            units,
            params,
            presets: Vec::new(),
            preset_sources: BTreeMap::new(),
            program_change_param: None,
            midi_params,
            outputs: Vec::new(),
            timeline: TimelineNeed::Position,
        }
    }
}

struct ActivePlugin {
    info: ScannedVst3,
    params_by_id: HashMap<u32, ParamSpec>,
    preset_sources: BTreeMap<i32, PresetSource>,
    program_change_param: Option<(u32, i32)>,
    midi_params: MidiParamIds,
}

static ACTIVE_PLUGIN: OnceLock<ActivePlugin> = OnceLock::new();

pub fn set_active_plugin(info: ScannedVst3, details: &Vst3Details) {
    let params_by_id = details.params.iter().map(|p| (p.id, p.clone())).collect();
    let _ = ACTIVE_PLUGIN.set(ActivePlugin {
        info,
        params_by_id,
        preset_sources: details.preset_sources.clone(),
        program_change_param: details.program_change_param,
        midi_params: details.midi_params,
    });
}

fn vst_err(what: &str, code: tresult) -> Failure {
    Failure::new(status::INTERNAL, format!("{what} failed (tresult {code})"))
}

fn is_zero_tuid(tuid: &TUID) -> bool {
    tuid.iter().all(|&b| b == 0)
}

struct LoadedCore {
    controller: Option<ComPtr<IEditController>>,
    split_controller: bool,
    processor: ComPtr<IAudioProcessor>,
    component: ComPtr<IComponent>,
    _host_app: ComWrapper<HostApplication>,
    _module: Vst3Module,
}

impl LoadedCore {
    fn open(bundle_path: &Path, id: &str) -> Result<Self, Failure> {
        let cid = parse_canonical_id(id)
            .ok_or_else(|| Failure::new(status::INVALID_ARGUMENT, format!("invalid VST3 id: {id}")))?;
        let module = Vst3Module::open(bundle_path)
            .map_err(|e| Failure::new(status::ASSET_UNAVAILABLE, e))?;
        let factory = module.factory();

        let mut raw_comp: *mut c_void = ptr::null_mut();
        let st = unsafe {
            factory.createInstance(
                cid.as_ptr() as FIDString,
                IComponent::IID.as_ptr() as FIDString,
                &mut raw_comp,
            )
        };
        let Some(component) = (unsafe { ComPtr::<IComponent>::from_raw(raw_comp as *mut IComponent) }) else {
            return Err(vst_err("IPluginFactory::createInstance(IComponent)", st));
        };

        let host_app = ComWrapper::new(HostApplication);
        let ctx = host_context_ptr(&host_app);
        let st = unsafe { component.initialize(ctx) };
        if st != kResultOk {
            return Err(vst_err("IComponent::initialize", st));
        }

        let Some(processor) = component.cast::<IAudioProcessor>() else {
            unsafe { let _ = component.terminate(); }
            return Err(Failure::new(status::INTERNAL, "VST3 component does not implement IAudioProcessor"));
        };

        // Single-component plugins implement IEditController directly on the component; split plugins
        // provide a separate controller CID via `getControllerClassId`.
        let mut split_controller = false;
        let controller = if let Some(ctrl) = component.cast::<IEditController>() {
            Some(ctrl)
        } else {
            let mut ctrl_cid: TUID = [0; 16];
            if unsafe { component.getControllerClassId(&mut ctrl_cid) } == kResultOk && !is_zero_tuid(&ctrl_cid) {
                let mut raw_ctrl: *mut c_void = ptr::null_mut();
                let cst = unsafe {
                    factory.createInstance(
                        ctrl_cid.as_ptr() as FIDString,
                        IEditController::IID.as_ptr() as FIDString,
                        &mut raw_ctrl,
                    )
                };
                if cst == kResultOk
                    && let Some(ctrl) = (unsafe { ComPtr::<IEditController>::from_raw(raw_ctrl as *mut IEditController) })
                {
                    if unsafe { ctrl.initialize(ctx) } == kResultOk {
                        split_controller = true;
                        // Connect processor <-> controller via IConnectionPoint if supported.
                        if let (Some(comp_cp), Some(ctrl_cp)) = (
                            component.cast::<IConnectionPoint>(),
                            ctrl.cast::<IConnectionPoint>(),
                        ) {
                            unsafe {
                                let _ = comp_cp.connect(ctrl_cp.as_ptr());
                                let _ = ctrl_cp.connect(comp_cp.as_ptr());
                            }
                        }
                        // Sync initial processor state into the newly initialized controller.
                        let stream = ComWrapper::new(MemoryStream::new());
                        if let Some(sref) = stream.as_com_ref::<IBStream>()
                            && unsafe { component.getState(sref.as_ptr()) } == kResultOk
                        {
                            stream.reset();
                            unsafe { let _ = ctrl.setComponentState(sref.as_ptr()); }
                        }
                        Some(ctrl)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        Ok(Self {
            controller,
            split_controller,
            processor,
            component,
            _host_app: host_app,
            _module: module,
        })
    }

    fn shutdown(&mut self) {
        if let Some(ctrl) = &self.controller {
            unsafe { let _ = ctrl.setComponentHandler(ptr::null_mut()); }
            if self.split_controller {
                if let (Some(comp_cp), Some(ctrl_cp)) = (
                    self.component.cast::<IConnectionPoint>(),
                    ctrl.cast::<IConnectionPoint>(),
                ) {
                    unsafe {
                        let _ = comp_cp.disconnect(ctrl_cp.as_ptr());
                        let _ = ctrl_cp.disconnect(comp_cp.as_ptr());
                    }
                }
                unsafe { let _ = ctrl.terminate(); }
            }
        }
        unsafe { let _ = self.component.terminate(); }
    }
}

fn map_vst3_unit(raw: &str) -> &'static str {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "hz" | "khz" => "hz",
        "db" => "db",
        "%" | "percent" => "percent",
        "ms" => "ms",
        "s" | "sec" | "secs" | "seconds" => "seconds",
        "st" | "semitone" | "semitones" => "semitones",
        "ct" | "cent" | "cents" => "cents",
        "deg" | "degrees" | "°" => "degrees",
        "" => "none",
        _ => "norm",
    }
}

/// What a plugin needs of the song, from the flags of `IProcessContextRequirements`. No flag at all is what the SDK says for a
/// plugin that never set them, and some of those follow the tempo.
fn timeline_need(flags: u32) -> TimelineNeed {
    use IProcessContextRequirements_::Flags_::*;
    let any = |of: &[u32]| of.iter().any(|f| flags & f != 0);
    if flags == 0 || any(&[kNeedProjectTimeMusic as u32, kNeedBarPositionMusic as u32, kNeedCycleMusic as u32, kNeedSamplesToNextClock as u32]) {
        TimelineNeed::Position
    } else if any(&[kNeedTempo as u32, kNeedTimeSignature as u32]) {
        TimelineNeed::Tempo
    } else {
        TimelineNeed::None
    }
}

/// Instantiates a short-lived VST3 component/controller to extract units, parameters, factory & OS presets.
pub fn inspect_details(info: &ScannedVst3) -> Vst3Details {
    let Ok(mut core) = LoadedCore::open(Path::new(&info.bundle_path), &info.id) else {
        return Vst3Details::default();
    };
    let (mut units, mut params, factory_presets, program_change_param) = if let Some(ctrl) = &core.controller {
        extract_details_from_controller(ctrl)
    } else {
        (Vec::new(), Vec::new(), Vec::new(), None)
    };
    let timeline = core.processor.cast::<IProcessContextRequirements>().map_or(TimelineNeed::Position, |of| timeline_need(unsafe { of.getProcessContextRequirements() }));
    let outputs = name_outputs(output_buses(&core.component).into_iter().skip(1).filter(|(_, channels, _)| *channels > 0).map(|(place, _, name)| (place, name)));
    core.shutdown();

    let midi_params = append_midi_params(&mut units, &mut params, true);
    let expected_tuid = info.id.strip_prefix("vst.").unwrap_or("");
    let file_presets = scan_preset_files_in_dirs(&vst3_preset_search_dirs(&info.vendor, &info.name), "vstpreset")
        .into_iter()
        .filter(|p| expected_tuid.len() != 32 || vstpreset_matches_class_id(&p.path, expected_tuid))
        .collect();
    let (presets, preset_sources) = merge_presets(factory_presets, file_presets);

    Vst3Details {
        units,
        params,
        presets,
        preset_sources,
        program_change_param,
        midi_params,
        outputs,
        timeline,
    }
}

/// The audio outputs of a plugin, each with its place, its channels and its name.
fn output_buses(component: &ComPtr<IComponent>) -> Vec<(usize, usize, String)> {
    let count = unsafe { component.getBusCount(MediaTypes_::kAudio as i32, BusDirections_::kOutput as i32) }.max(0);
    let one = |i: i32| {
        let mut info = MaybeUninit::<BusInfo>::zeroed();
        let told = unsafe { component.getBusInfo(MediaTypes_::kAudio as i32, BusDirections_::kOutput as i32, i, info.as_mut_ptr()) };
        if told != kResultOk {
            return (i as usize, 2, String::new());
        }
        let info = unsafe { info.assume_init() };
        (i as usize, info.channelCount.clamp(0, 8) as usize, string128_to_string(&info.name))
    };
    (0..count).map(one).collect()
}

/// The parameters that only stand for a MIDI controller of a channel, from the controllers that each parameter takes.
///
/// VST3 has no MIDI controllers, so frameworks such as JUCE add up to 2,080 parameters for them. A plugin that lets a
/// controller move one of its real parameters has few of these, or moves the same one from every channel.
fn controller_proxies(assigned: impl IntoIterator<Item = u32>) -> HashSet<u32> {
    let mut times: HashMap<u32, usize> = HashMap::new();
    for id in assigned {
        *times.entry(id).or_default() += 1;
    }
    let once: HashSet<u32> = times.into_iter().filter(|&(_, n)| n == 1).map(|(id, _)| id).collect();
    if once.len() > CONTROLLERS_PER_CHANNEL { once } else { HashSet::new() }
}

/// The note expressions of a plugin that can do for one note what a song asks for.
fn note_expressions(ctrl: &ComPtr<IEditController>) -> NoteExpressions {
    let Some(of) = ctrl.cast::<INoteExpressionController>() else { return NoteExpressions::default() };
    let count = unsafe { of.getNoteExpressionCount(0, 0) }.clamp(0, 256);
    let known: Vec<u32> = (0..count)
        .filter_map(|i| {
            let mut info = MaybeUninit::<NoteExpressionTypeInfo>::zeroed();
            (unsafe { of.getNoteExpressionInfo(0, 0, i, info.as_mut_ptr()) } == kResultOk).then(|| unsafe { info.assume_init() }.typeId)
        })
        .collect();
    let has = |id: u32| known.contains(&id).then_some(id);

    // VST3 has no number for the pressure. A plugin names its own for the ways a finger moves.
    let invalid = NoteExpressionTypeIDs_::kInvalidTypeID as u32;
    let mut moves = [PhysicalUITypeIDs_::kPUIPressure, PhysicalUITypeIDs_::kPUIYMovement]
        .map(|ui| PhysicalUIMap { physicalUITypeID: ui as u32, noteExpressionTypeID: invalid });
    if let Some(mapping) = ctrl.cast::<INoteExpressionPhysicalUIMapping>() {
        let mut list = PhysicalUIMapList { count: moves.len() as u32, map: moves.as_mut_ptr() };
        if unsafe { mapping.getPhysicalUIMapping(0, 0, &mut list) } != kResultOk {
            moves.iter_mut().for_each(|m| m.noteExpressionTypeID = invalid);
        }
    }
    let [pressure, timbre] = moves.map(|m| has(m.noteExpressionTypeID));
    NoteExpressions {
        tuning: has(NoteExpressionTypeIDs_::kTuningTypeID as u32),
        pressure,
        timbre: timbre.or(has(NoteExpressionTypeIDs_::kBrightnessTypeID as u32)),
        expression: has(NoteExpressionTypeIDs_::kExpressionTypeID as u32),
        pan: has(NoteExpressionTypeIDs_::kPanTypeID as u32),
    }
}

fn note_expression_event(note_id: i32, kind: u32, value: f64, offset: i32) -> Event {
    Event {
        busIndex: 0,
        sampleOffset: offset,
        ppqPosition: 0.0,
        flags: 0,
        r#type: EventTypes_::kNoteExpressionValueEvent as u16,
        __field0: Event__type0 {
            noteExpressionValue: NoteExpressionValueEvent { typeId: kind, noteId: note_id, value: value.clamp(0.0, 1.0) },
        },
    }
}

fn assigned_controllers(ctrl: &ComPtr<IEditController>) -> Vec<u32> {
    let Some(mapping) = ctrl.cast::<IMidiMapping>() else { return Vec::new() };
    (0..16i16)
        .flat_map(|channel| (0..CONTROLLERS_PER_CHANNEL as i16).map(move |cc| (channel, cc)))
        .filter_map(|(channel, cc)| {
            let mut id = 0u32;
            (unsafe { mapping.getMidiControllerAssignment(0, channel, cc, &mut id) } == kResultOk).then_some(id)
        })
        .collect()
}

fn extract_details_from_controller(
    ctrl: &ComPtr<IEditController>,
) -> (Vec<UnitSpec>, Vec<ParamSpec>, Vec<PresetSpec>, Option<(u32, i32)>) {
    let mut units = Vec::new();
    let mut presets = Vec::new();
    let mut root_program_list_id = kNoProgramListId;

    if let Some(uinfo_if) = ctrl.cast::<IUnitInfo>() {
        let ucount = unsafe { uinfo_if.getUnitCount() }.max(0);
        for i in 0..ucount {
            let mut u = MaybeUninit::<UnitInfo>::zeroed();
            if unsafe { uinfo_if.getUnitInfo(i, u.as_mut_ptr()) } == kResultOk {
                let u = unsafe { u.assume_init() };
                if u.id == 0 {
                    root_program_list_id = u.programListId;
                    continue;
                }
                let name = string128_to_string(&u.name);
                let name = if name.is_empty() { format!("Unit {}", u.id) } else { name };
                let parent_id = if u.parentUnitId >= 0 { Some(u.parentUnitId as u32) } else { Some(0) };
                if u.id > 0 {
                    units.push(UnitSpec { id: u.id as u32, parent_id, name });
                }
            }
        }

        let pl_count = unsafe { uinfo_if.getProgramListCount() }.max(0);
        let mut chosen_list: Option<(i32, i32)> = None;
        for i in 0..pl_count {
            let mut pl = MaybeUninit::<ProgramListInfo>::zeroed();
            if unsafe { uinfo_if.getProgramListInfo(i, pl.as_mut_ptr()) } == kResultOk {
                let pl = unsafe { pl.assume_init() };
                if pl.programCount <= 0 {
                    continue;
                }
                if pl.id == root_program_list_id {
                    chosen_list = Some((pl.id, pl.programCount));
                    break;
                }
                if chosen_list.is_none() {
                    chosen_list = Some((pl.id, pl.programCount));
                }
            }
        }

        if let Some((list_id, prog_count)) = chosen_list {
            for idx in 0..prog_count.min(MAX_PROGRAMS) {
                let mut name_buf = [0u16; 128];
                let name = if unsafe { uinfo_if.getProgramName(list_id, idx, &mut name_buf) } == kResultOk {
                    let s = string128_to_string(&name_buf);
                    if s.is_empty() { format!("Preset {}", idx + 1) } else { s }
                } else {
                    format!("Preset {}", idx + 1)
                };
                presets.push(PresetSpec { id: idx, name });
            }
        }
    }

    let pcount = unsafe { ctrl.getParameterCount() }.max(0);
    let proxies = controller_proxies(assigned_controllers(ctrl));
    let mut used_paths = HashSet::new();
    let mut params = Vec::new();
    let mut program_change_param = None;

    for i in 0..pcount {
        if params.len() >= MAX_INSPECTED_PARAMS {
            break;
        }
        let mut raw = MaybeUninit::<ParameterInfo>::zeroed();
        if unsafe { ctrl.getParameterInfo(i, raw.as_mut_ptr()) } != kResultOk {
            continue;
        }
        let info = unsafe { raw.assume_init() };
        if proxies.contains(&info.id) {
            continue;
        }
        let flags = info.flags;
        let is_program_change = (flags & ParameterFlags_::kIsProgramChange as i32) != 0;
        if is_program_change && program_change_param.is_none() {
            program_change_param = Some((info.id, info.stepCount));
        }

        let title = string128_to_string(&info.title);
        let display_name = if title.is_empty() { format!("Parameter {}", info.id) } else { title };
        let path = sanitize_param_path(&display_name, info.id, &mut used_paths);
        let units_str = string128_to_string(&info.units);
        let live_norm = unsafe { ctrl.getParamNormalized(info.id) };
        let def_norm = if live_norm.is_finite() && (0.0..=1.0).contains(&live_norm) {
            live_norm
        } else if info.defaultNormalizedValue.is_finite() {
            info.defaultNormalizedValue.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let kind = if info.stepCount == 1 {
            ParamType::Bool { default: def_norm >= 0.5 }
        } else if info.stepCount > 1 && info.stepCount <= 64 && (flags & ParameterFlags_::kIsList as i32) != 0 {
            let steps = info.stepCount as usize;
            let mut values = Vec::with_capacity(steps + 1);
            for s in 0..=steps {
                let norm = s as f64 / steps as f64;
                let mut buf = [0u16; 128];
                if unsafe { ctrl.getParamStringByValue(info.id, norm, &mut buf) } == kResultOk {
                    let text = string128_to_string(&buf);
                    values.push(if text.is_empty() { s.to_string() } else { text });
                } else {
                    values.push(s.to_string());
                }
            }
            let def_idx = (def_norm * steps as f64).round().clamp(0.0, steps as f64) as usize;
            ParamType::Enum { default: values[def_idx].clone(), values, first: 0 }
        } else if info.stepCount > 1 {
            let max_i = info.stepCount as i64;
            let def_i = (def_norm * info.stepCount as f64).round().clamp(0.0, info.stepCount as f64) as i64;
            ParamType::Int { min: 0, max: max_i, default: def_i }
        } else {
            let p0 = unsafe { ctrl.normalizedParamToPlain(info.id, 0.0) };
            let p1 = unsafe { ctrl.normalizedParamToPlain(info.id, 1.0) };
            let pd = unsafe { ctrl.normalizedParamToPlain(info.id, def_norm) };
            if p0.is_finite() && p1.is_finite() && p0 < p1 && pd.is_finite() {
                let is_log = if p0 > 0.0 && p1 / p0 >= 50.0 {
                    let pmid = unsafe { ctrl.normalizedParamToPlain(info.id, 0.5) };
                    let geo = (p0 * p1).sqrt();
                    let arith = 0.5 * (p0 + p1);
                    pmid.is_finite() && (pmid - geo).abs() < (pmid - arith).abs()
                } else {
                    false
                };
                ParamType::Float { min: p0, max: p1, default: pd.clamp(p0, p1), log: is_log }
            } else {
                ParamType::Float { min: 0.0, max: 1.0, default: def_norm, log: false }
            }
        };

        let read_only = (flags & ParameterFlags_::kIsReadOnly as i32) != 0;
        let hidden = (flags & ParameterFlags_::kIsHidden as i32) != 0
            || (flags & ParameterFlags_::kIsBypass as i32) != 0;

        params.push(ParamSpec {
            id: info.id,
            path,
            name: display_name,
            unit_id: if info.unitId > 0 { info.unitId as u32 } else { 0 },
            kind,
            unit: map_vst3_unit(&units_str).to_string(),
            read_only,
            hidden,
        });
    }

    // Without a parameter that changes the program, nothing could load them.
    if program_change_param.is_none() {
        presets.clear();
    }
    (units, params, presets, program_change_param)
}

struct UiState {
    status: StatusLine,
    last_synced_hash: Option<[u8; 32]>,
    pending_actions: Vec<Value>,
}

/// Live VST3 instrument instance for one `soraoto_sound_server` plugin instance.
pub struct Vst3Instance {
    instance_key: u64,
    plugin_tuid_hex: String,
    title: String,
    local: bool,
    /// It makes sound while somebody plays.
    realtime: bool,
    sample_rate: f64,
    active: bool,
    processing: bool,
    main_channels: usize,
    num_audio_outputs: usize,
    extra_output_channels: Vec<usize>,
    params_by_id: HashMap<u32, ParamSpec>,
    preset_sources: BTreeMap<i32, PresetSource>,
    midi_params: MidiParamIds,
    midi_program: Option<u8>,
    midi_bank_msb: u8,
    midi_bank_lsb: u8,
    overridden_params: HashSet<u32>,
    warmed_up: bool,
    program_change_param: Option<(u32, i32)>,
    midi_cc_cache: HashMap<(i16, i16), Option<u32>>,
    store: Mutex<StateStore>,
    last_state_hash: Option<[u8; 32]>,
    /// What the plugin had right after its last restore.
    restored_digest: Option<[u8; 32]>,
    sample_cursor: u64,
    clock: Arc<SongClock>,
    active_notes: HashMap<u64, u8>,
    moved: MovedControllers,
    support: NoteSupport,
    /// How the plugin gets the notes now.
    setup: NoteSetup,
    ui: Mutex<UiState>,
    /// Where the sound of the native window goes, and what makes it.
    listener: Option<window::Listener>,
    window_sound: Option<window::WindowSound>,
    /// Whoever calls the processor holds this.
    processes: Arc<Mutex<()>>,
    handler_events: Arc<Mutex<HandlerEvents>>,
    input_events: ComWrapper<EventList>,
    output_events: ComWrapper<EventList>,
    input_params: ComWrapper<ParameterChanges>,
    output_params: ComWrapper<ParameterChanges>,
    _handler: ComWrapper<ComponentHandler>,
    core_inner: Option<LoadedCore>,
}

impl Drop for Vst3Instance {
    fn drop(&mut self) {
        // Its thread must not touch the processor any more.
        self.window_sound = None;
        let instance_key = self.instance_key;
        let processing = self.processing;
        let active = self.active;
        self.processing = false;
        self.active = false;
        let core = self.core_inner.take().map(SyncSend);
        // Close native IPlugView/window, terminate component/controller, and drop all `ComPtr`s
        // (`IUnknown::Release`) atomically on the main UI thread so JUCE/AppKit/Win32 UI callbacks
        // cannot execute against a freed VST3 plugin (`SIGBUS`).
        editor::run_on_main(move || {
            editor::close_editor_window(instance_key);
            if let Some(SyncSend(mut core)) = core {
                if processing {
                    unsafe { let _ = core.processor.setProcessing(0); }
                }
                if active {
                    unsafe { let _ = core.component.setActive(0); }
                }
                core.shutdown();
                drop(core);
            }
        });
    }
}

impl Vst3Instance {
    fn core_ref(&self) -> &LoadedCore {
        self.core_inner.as_ref().expect("Vst3Instance core is live until Drop")
    }

    pub fn new(
        info: &ScannedVst3,
        params_by_id: HashMap<u32, ParamSpec>,
        preset_sources: BTreeMap<i32, PresetSource>,
        program_change_param: Option<(u32, i32)>,
        midi_params: MidiParamIds,
        begin: &Begin,
    ) -> Answer<Self> {
        let bundle_path = info.bundle_path.clone();
        let plugin_id = info.id.clone();
        let handler_events = Arc::new(Mutex::new(HandlerEvents::default()));
        let handler_events_for_main = Arc::clone(&handler_events);
        let SyncSend((core, handler)) = editor::run_on_main(move || -> Answer<SyncSend<(LoadedCore, ComWrapper<ComponentHandler>)>> {
            let core = LoadedCore::open(Path::new(&bundle_path), &plugin_id)?;
            let handler = ComWrapper::new(ComponentHandler::new(handler_events_for_main));
            if let Some(ctrl) = &core.controller
                && let Some(href) = handler.as_com_ref::<IComponentHandler>()
            {
                unsafe { let _ = ctrl.setComponentHandler(href.as_ptr()); }
            }
            Ok(SyncSend((core, handler)))
        })?;

        let rate = if begin.sample_rate.is_finite() && begin.sample_rate >= 8000.0 {
            begin.sample_rate
        } else {
            48000.0
        };

        let core_addr = &core as *const LoadedCore as usize;
        let expressions = editor::run_on_main(move || {
            let core = unsafe { &*(core_addr as *const LoadedCore) };
            core.controller.as_ref().map(note_expressions).unwrap_or_default()
        });
        let mut inst = Self {
            instance_key: NEXT_INSTANCE_KEY.fetch_add(1, Ordering::Relaxed),
            plugin_tuid_hex: info.id.strip_prefix("vst.").unwrap_or("").to_ascii_lowercase(),
            title: info.to_plugin_meta().window_title(),
            local: begin.local,
            realtime: begin.realtime(),
            sample_rate: rate,
            active: false,
            processing: false,
            main_channels: 2,
            num_audio_outputs: 1,
            extra_output_channels: Vec::new(),
            params_by_id,
            preset_sources,
            midi_params,
            midi_program: None,
            midi_bank_msb: 0,
            midi_bank_lsb: 0,
            overridden_params: HashSet::new(),
            warmed_up: false,
            program_change_param,
            midi_cc_cache: HashMap::new(),
            store: Mutex::new(StateStore::new("vst3", begin.home.clone())),
            last_state_hash: None,
            restored_digest: None,
            sample_cursor: 0,
            clock: Arc::new(SongClock::plain(rate)),
            active_notes: HashMap::new(),
            moved: MovedControllers::default(),
            support: NoteSupport { params: Some((midi_params.per_note, midi_params.bend_range)), mpe: false, expressions },
            setup: NoteSetup::default(),
            ui: Mutex::new(UiState {
                status: StatusLine::new(begin.local),
                last_synced_hash: None,
                pending_actions: Vec::new(),
            }),
            listener: begin.window.clone(),
            window_sound: None,
            processes: Arc::default(),
            handler_events,
            input_events: ComWrapper::new(EventList::new()),
            output_events: ComWrapper::new(EventList::new()),
            input_params: ComWrapper::new(ParameterChanges::new()),
            output_params: ComWrapper::new(ParameterChanges::new()),
            _handler: handler,
            core_inner: Some(core),
        };
        inst.configure_audio(rate)?;
        Ok(inst)
    }

    fn configure_audio(&mut self, rate: f64) -> Answer<()> {
        self.window_sound = None;
        let was_processing = self.processing;
        let was_active = self.active;
        let process_mode = self.process_mode();
        self.processing = false;
        self.active = false;
        let core_addr = self.core_ref() as *const LoadedCore as usize;
        let (main_channels, num_audio_outputs, extra_output_channels) = editor::run_on_main(move || -> Answer<(usize, usize, Vec<usize>)> {
            let core = unsafe { &*(core_addr as *const LoadedCore) };
            if was_processing {
                unsafe { let _ = core.processor.setProcessing(0); }
            }
            if was_active {
                unsafe { let _ = core.component.setActive(0); }
            }

            // Request stereo arrangement on main audio output bus.
            let mut out_arr = [SpeakerArr::kStereo];
            unsafe {
                let _ = core.processor.setBusArrangements(
                    ptr::null_mut(),
                    0,
                    out_arr.as_mut_ptr(),
                    1,
                );
            }

            // All outputs are heard, in the main sound or apart from it.
            let outputs = output_buses(&core.component);
            let num_audio_outputs = outputs.len().max(1);
            let mut extra_output_channels = Vec::new();
            // Not every plugin takes the stereo arrangement.
            let mut main_channels = 2;
            for (i, channels, _) in outputs {
                unsafe {
                    let _ = core.component.activateBus(MediaTypes_::kAudio as i32, BusDirections_::kOutput as i32, i as i32, 1);
                }
                if i > 0 {
                    extra_output_channels.push(channels);
                } else if channels > 0 {
                    main_channels = channels;
                }
            }

            let in_audio_count = unsafe {
                core.component
                    .getBusCount(MediaTypes_::kAudio as i32, BusDirections_::kInput as i32)
            }
            .max(0);
            for i in 0..in_audio_count {
                unsafe {
                    let _ = core.component.activateBus(
                        MediaTypes_::kAudio as i32,
                        BusDirections_::kInput as i32,
                        i,
                        0,
                    );
                }
            }

            // Activate main event input bus (index 0) for NoteOn/NoteOff events.
            let in_event_count = unsafe {
                core.component
                    .getBusCount(MediaTypes_::kEvent as i32, BusDirections_::kInput as i32)
            }
            .max(0);
            for i in 0..in_event_count {
                unsafe {
                    let _ = core.component.activateBus(
                        MediaTypes_::kEvent as i32,
                        BusDirections_::kInput as i32,
                        i,
                        if i == 0 { 1 } else { 0 },
                    );
                }
            }

            let mut setup = ProcessSetup {
                processMode: process_mode,
                symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
                maxSamplesPerBlock: MAX_FRAMES_PER_BLOCK,
                sampleRate: rate,
            };
            let st = unsafe { core.processor.setupProcessing(&mut setup) };
            if st != kResultOk {
                return Err(vst_err("IAudioProcessor::setupProcessing", st));
            }

            let st = unsafe { core.component.setActive(1) };
            if st != kResultOk {
                return Err(vst_err("IComponent::setActive(true)", st));
            }

            let st = unsafe { core.processor.setProcessing(1) };
            if st != kResultOk && st != vst3::Steinberg::kNotImplemented {
                return Err(vst_err("IAudioProcessor::setProcessing(true)", st));
            }
            Ok((main_channels, num_audio_outputs, extra_output_channels))
        })?;
        self.main_channels = main_channels;
        self.num_audio_outputs = num_audio_outputs;
        self.extra_output_channels = extra_output_channels;
        self.active = true;
        self.processing = true;
        self.sample_rate = rate;
        Ok(())
    }

    fn process_mode(&self) -> i32 {
        // The sound of a window is made in real time.
        (if self.realtime || self.listener.is_some() { ProcessModes_::kRealtime } else { ProcessModes_::kOffline }) as i32
    }

    fn capture_raw_state(&self) -> (Vec<u8>, Option<Vec<u8>>) {
        let core_addr = self.core_ref() as *const LoadedCore as usize;
        editor::run_on_main(move || {
            let core = unsafe { &*(core_addr as *const LoadedCore) };
            let comp_stream = ComWrapper::new(MemoryStream::new());
            let comp_bytes = if let Some(sref) = comp_stream.as_com_ref::<IBStream>()
                && unsafe { core.component.getState(sref.as_ptr()) } == kResultOk
            {
                comp_stream.bytes()
            } else {
                Vec::new()
            };

            let ctrl_bytes = if core.split_controller
                && let Some(ctrl) = &core.controller
            {
                let ctrl_stream = ComWrapper::new(MemoryStream::new());
                if let Some(sref) = ctrl_stream.as_com_ref::<IBStream>()
                    && unsafe { ctrl.getState(sref.as_ptr()) } == kResultOk
                {
                    let b = ctrl_stream.bytes();
                    if b.is_empty() { None } else { Some(b) }
                } else {
                    None
                }
            } else {
                None
            };

            (comp_bytes, ctrl_bytes)
        })
    }

    fn current_state_digest(&self) -> Option<[u8; 32]> {
        let (comp, ctrl) = self.capture_raw_state();
        let mut hasher = Sha256::new();
        hasher.update(&(comp.len() as u64).to_le_bytes());
        hasher.update(&comp);
        if let Some(c) = ctrl {
            hasher.update(&(c.len() as u64).to_le_bytes());
            hasher.update(&c);
        }
        Some(hasher.finalize().into())
    }

    fn blocks(&self, plays: bool) -> Blocks {
        Blocks {
            processor: self.core_ref().processor.clone(),
            process_mode: self.process_mode(),
            sample_rate: self.sample_rate,
            main_channels: self.main_channels,
            num_audio_outputs: self.num_audio_outputs,
            extra_output_channels: self.extra_output_channels.clone(),
            clock: plays.then(|| self.clock.clone()),
            processes: self.processes.clone(),
            handler_events: self.handler_events.clone(),
            input_events: self.input_events.clone(),
            output_events: self.output_events.clone(),
            input_params: self.input_params.clone(),
            output_params: self.output_params.clone(),
        }
    }

    /// Makes what the user plays in the native window heard, until it closes.
    fn sound_window(&mut self) {
        if self.window_sound.as_ref().is_some_and(|s| s.plays()) {
            return;
        }
        let Some(to) = self.listener.clone() else { return };
        // Joins the threads of the window before.
        self.window_sound = None;
        let key = self.instance_key;
        // It has lists of its own, as those of the instance are filled while nobody holds `processes`.
        let blocks = SyncSend(Blocks {
            input_events: ComWrapper::new(EventList::new()),
            output_events: ComWrapper::new(EventList::new()),
            input_params: ComWrapper::new(ParameterChanges::new()),
            output_params: ComWrapper::new(ParameterChanges::new()),
            ..self.blocks(false)
        });
        self.window_sound = Some(window::WindowSound::start(
            to,
            self.sample_rate,
            move || editor::is_window_open(key),
            move |left, right, at| {
                let whole: &SyncSend<Blocks> = &blocks;
                whole.0.run(left, right, &mut [], at).is_ok()
            },
        ));
    }

    fn lookup_midi_cc_param(&mut self, channel: i16, cc: i16) -> Option<u32> {
        if let Some(&cached) = self.midi_cc_cache.get(&(channel, cc)) {
            return cached;
        }
        let param_id = self
            .core_ref()
            .controller
            .as_ref()
            .and_then(|ctrl| ctrl.cast::<IMidiMapping>())
            .and_then(|map| {
                let mut pid: u32 = 0;
                let st = unsafe { map.getMidiControllerAssignment(0, channel, cc, &mut pid) };
                if st == kResultOk { Some(pid) } else { None }
            });
        self.midi_cc_cache.insert((channel, cc), param_id);
        param_id
    }

    fn push_note_on(&self, channel: i16, key: i16, tuning: f32, velocity: f32, note_id: i32, offset: i32) {
        let ev = Event {
            busIndex: 0,
            sampleOffset: offset,
            ppqPosition: 0.0,
            flags: 0,
            r#type: EventTypes_::kNoteOnEvent as u16,
            __field0: Event__type0 {
                noteOn: NoteOnEvent {
                    channel,
                    pitch: key,
                    tuning,
                    velocity: velocity.clamp(0.0, 1.0),
                    length: 0,
                    noteId: note_id,
                },
            },
        };
        self.input_events.push(ev);
    }

    fn push_note_off(&self, channel: i16, key: i16, note_id: i32, offset: i32) {
        let ev = Event {
            busIndex: 0,
            sampleOffset: offset,
            ppqPosition: 0.0,
            flags: 0,
            r#type: EventTypes_::kNoteOffEvent as u16,
            __field0: Event__type0 {
                noteOff: NoteOffEvent {
                    channel,
                    pitch: key,
                    velocity: 0.0,
                    noteId: note_id,
                    tuning: 0.0,
                },
            },
        };
        self.input_events.push(ev);
    }

    fn is_host_param(&self, id: u32) -> bool {
        id == self.midi_params.program || id == self.midi_params.bank_msb || id == self.midi_params.bank_lsb || self.support.owns(id)
    }

    fn send_midi_program(&mut self, offset: i32) {
        let Some(program) = self.midi_program else {
            return;
        };
        if let Some(pid) = self.lookup_midi_cc_param(0, 0) {
            self.input_params
                .add_point(pid, offset, (self.midi_bank_msb as f64 / 127.0).clamp(0.0, 1.0));
        }
        if let Some(pid) = self.lookup_midi_cc_param(0, 32) {
            self.input_params
                .add_point(pid, offset, (self.midi_bank_lsb as f64 / 127.0).clamp(0.0, 1.0));
        }
        if let Some((pid, step_count)) = self.program_change_param {
            let steps = if step_count > 0 { step_count as f64 } else { 127.0 };
            let norm = (program as f64 / steps).clamp(0.0, 1.0);
            self.apply_normalized_parameter(pid, norm, offset);
        }
    }

    fn apply_raw_state(&mut self, comp_bytes: Vec<u8>, ctrl_bytes: Option<Vec<u8>>) -> Answer<()> {
        let core_addr = self.core_ref() as *const LoadedCore as usize;
        editor::run_on_main(move || -> Answer<()> {
            let core = unsafe { &*(core_addr as *const LoadedCore) };
            let comp_stream = ComWrapper::new(MemoryStream::from_bytes(comp_bytes));
            if let Some(sref) = comp_stream.as_com_ref::<IBStream>() {
                let st = unsafe { core.component.setState(sref.as_ptr()) };
                if st != kResultOk && st != vst3::Steinberg::kNotImplemented {
                    return Err(vst_err("IComponent::setState", st));
                }
                if let Some(ctrl) = &core.controller {
                    comp_stream.reset();
                    unsafe { let _ = ctrl.setComponentState(sref.as_ptr()); }
                }
            }
            if core.split_controller
                && let Some(ctrl) = &core.controller
                && let Some(cb) = ctrl_bytes
            {
                let ctrl_stream = ComWrapper::new(MemoryStream::from_bytes(cb));
                if let Some(sref) = ctrl_stream.as_com_ref::<IBStream>() {
                    unsafe { let _ = ctrl.setState(sref.as_ptr()); }
                }
            }
            Ok(())
        })?;
        self.overridden_params.clear();
        self.warmed_up = false;
        // Whoever knows the song state that this was sets its hash.
        self.last_state_hash = None;
        {
            // Many plugins say that their values have changed when the host restores them. That is no news.
            let mut ev = self.handler_events.lock().unwrap();
            ev.dirty = false;
            ev.restart_flags &= !(RestartFlags_::kParamValuesChanged as i32);
        }
        let digest = self.current_state_digest();
        self.restored_digest = digest;
        self.ui.lock().unwrap().last_synced_hash = digest;
        Ok(())
    }

    fn apply_normalized_parameter(&mut self, id: u32, normalized: f64, offset: i32) {
        if self.is_host_param(id) {
            let plain = self
                .params_by_id
                .get(&id)
                .map_or(normalized, |spec| spec.denormalize(normalized));
            self.apply_plain_parameter(id, plain, offset);
            return;
        }
        let norm = normalized.clamp(0.0, 1.0);
        self.input_params.add_point(id, offset, norm);
        if let Some(ctrl) = &self.core_ref().controller {
            unsafe { let _ = ctrl.setParamNormalized(id, norm); }
        }
    }

    fn apply_plain_parameter(&mut self, id: u32, plain: f64, offset: i32) {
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
        let norm = match (self.params_by_id.get(&id), &self.core_ref().controller) {
            (Some(spec), Some(ctrl)) => spec
                .normalize_with(
                    plain,
                    |n| unsafe { ctrl.normalizedParamToPlain(id, n) },
                    |p| unsafe { ctrl.plainParamToNormalized(id, p) },
                )
                .unwrap_or_else(|| spec.normalize(plain)),
            (Some(spec), None) => spec.normalize(plain),
            (None, _) => plain.clamp(0.0, 1.0),
        };
        self.apply_normalized_parameter(id, norm, offset);
    }

    fn reset_voices(&mut self) {
        self.input_events.clear();
        self.active_notes.clear();
        if self.processing {
            let _one = self.processes.lock().unwrap();
            unsafe {
                let _ = self.core_ref().processor.setProcessing(0);
                let _ = self.core_ref().processor.setProcessing(1);
            }
        }
        // `setProcessing` keeps the values of parameters, so those of the last phrase would stay.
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
        let sent = send_setup(self, &before, &setup);
        // The setup is no expression that returns to neutral.
        self.moved = MovedControllers::default();
        sent
    }

    fn open_native_editor(&mut self) -> Answer {
        if !self.local {
            return Err(Failure::new(
                status::UNSUPPORTED,
                "native plugin editor is only available on local connections",
            ));
        }
        let Some(ctrl) = self.core_ref().controller.clone() else {
            return Err(Failure::new(
                status::UNSUPPORTED,
                "VST3 plugin does not expose an IEditController",
            ));
        };
        editor::open_editor_window(self.instance_key, ctrl, &self.title)
            .map_err(|e| Failure::new(status::INTERNAL, e))?;
        self.sound_window();
        let digest = self.current_state_digest();
        let mut ui = self.ui.lock().unwrap();
        ui.status.editor_open = true;
        ui.last_synced_hash = digest;
        Ok(())
    }

    /// Processes deferred `IComponentHandler::restartComponent` flags and
    /// `IComponentHandler2::requestOpenEditor` requests safely outside plugin callbacks.
    /// Returns `true` if any restart flag was processed.
    fn sync_handler_restart(&mut self) -> bool {
        let (flags, open_requested) = {
            let mut ev = self.handler_events.lock().unwrap();
            let flags = std::mem::replace(&mut ev.restart_flags, 0);
            let open_requested = std::mem::replace(&mut ev.request_open_editor, false);
            (flags, open_requested)
        };

        if open_requested && self.local && !editor::is_window_open(self.instance_key) {
            let _ = self.open_native_editor();
        }

        if flags == 0 {
            return false;
        }

        let needs_reconfigure = (flags
            & (RestartFlags_::kReloadComponent | RestartFlags_::kIoChanged) as i32)
            != 0;
        let latency_changed = (flags & RestartFlags_::kLatencyChanged as i32) != 0;
        let param_values_changed = (flags & RestartFlags_::kParamValuesChanged as i32) != 0;
        let param_meta_changed = (flags
            & (RestartFlags_::kParamTitlesChanged | RestartFlags_::kParamIDMappingChanged) as i32)
            != 0;
        let midi_cc_changed = (flags & RestartFlags_::kMidiCCAssignmentChanged as i32) != 0;

        if needs_reconfigure {
            let had_window_sound = self.window_sound.as_ref().is_some_and(|s| s.plays());
            let _ = self.configure_audio(self.sample_rate);
            if had_window_sound && editor::is_window_open(self.instance_key) {
                self.sound_window();
            }
            self.midi_cc_cache.clear();
            self.overridden_params.clear();
            self.warmed_up = false;
            self.last_state_hash = None;
        } else if latency_changed && self.active {
            // Re-cycle activation on the main thread so the processor finalizes its new latency
            // before subsequent `getLatencySamples()` queries.
            let _one = self.processes.lock().unwrap();
            let was_processing = self.processing;
            let core_addr = self.core_ref() as *const LoadedCore as usize;
            editor::run_on_main(move || {
                let core = unsafe { &*(core_addr as *const LoadedCore) };
                if was_processing {
                    unsafe { let _ = core.processor.setProcessing(0); }
                }
                unsafe {
                    let _ = core.component.setActive(0);
                    let _ = core.component.setActive(1);
                }
                if was_processing {
                    unsafe { let _ = core.processor.setProcessing(1); }
                }
            });
        }

        if midi_cc_changed {
            self.midi_cc_cache.clear();
        }

        if param_meta_changed {
            let core_addr = self.core_ref() as *const LoadedCore as usize;
            let refreshed = editor::run_on_main(move || {
                let core = unsafe { &*(core_addr as *const LoadedCore) };
                core.controller.as_ref().map(|ctrl| {
                    let (_, params, _, program_change_param) = extract_details_from_controller(ctrl);
                    (params, program_change_param)
                })
            });
            if let Some((params, program_change_param)) = refreshed {
                self.params_by_id.retain(|_, spec| spec.unit_id == MIDI_UNIT_ID);
                for p in params {
                    self.params_by_id.insert(p.id, p);
                }
                self.program_change_param = program_change_param;
            }
        }

        // A plugin may say so for the restore only later, from its own thread.
        if param_values_changed && (self.restored_digest.is_none() || self.current_state_digest() != self.restored_digest) {
            // Per VST3 spec, do not push stale host values back into the plugin; invalidate host
            // parameter/state caches so the next sync/render pulls the plugin's new state.
            self.overridden_params.clear();
            self.warmed_up = false;
            self.last_state_hash = None;
        }

        true
    }
}

/// What the processor needs to make sound, so that another thread can do it as well.
struct Blocks {
    processor: ComPtr<IAudioProcessor>,
    process_mode: i32,
    sample_rate: f64,
    main_channels: usize,
    num_audio_outputs: usize,
    extra_output_channels: Vec<usize>,
    /// Where the song runs. In a window it stands still, so that nothing plays before the user plays it.
    clock: Option<Arc<SongClock>>,
    processes: Arc<Mutex<()>>,
    handler_events: Arc<Mutex<HandlerEvents>>,
    input_events: ComWrapper<EventList>,
    output_events: ComWrapper<EventList>,
    input_params: ComWrapper<ParameterChanges>,
    output_params: ComWrapper<ParameterChanges>,
}

impl Blocks {
    fn flush_handler_edits_to_processor(&self) {
        let pending = {
            let mut ev = self.handler_events.lock().unwrap();
            std::mem::take(&mut ev.pending_params)
        };
        for (id, value) in pending {
            self.input_params.add_point(id, 0, value);
        }
    }

    /// The sound of the outputs that are not among `apart` goes to the main one.
    fn run(&self, left: &mut [f32], right: &mut [f32], apart: &mut [OutputBlock], sample_time: u64) -> Answer<()> {
        let frames = left.len().min(right.len());
        if frames == 0 {
            return Ok(());
        }
        left[..frames].fill(0.0);
        right[..frames].fill(0.0);

        let _one = self.processes.lock().unwrap();
        self.flush_handler_edits_to_processor();

        // Of a surround sound only the first two channels are heard.
        let mut more: Vec<Vec<f32>> = vec![vec![0.0; frames]; self.main_channels.saturating_sub(2)];
        let mut main_ptrs = vec![left.as_mut_ptr()];
        if self.main_channels > 1 {
            main_ptrs.push(right.as_mut_ptr());
        }
        main_ptrs.extend(more.iter_mut().map(|c| c.as_mut_ptr()));
        let mut extra_storage: Vec<Vec<Vec<f32>>> = self
            .extra_output_channels
            .iter()
            .map(|&ch| (0..ch).map(|_| vec![0.0f32; frames]).collect())
            .collect();
        let mut extra_ptr_vecs: Vec<Vec<*mut f32>> = extra_storage
            .iter_mut()
            .map(|bus| bus.iter_mut().map(|c| c.as_mut_ptr()).collect())
            .collect();

        let mut output_buses: Vec<AudioBusBuffers> = Vec::with_capacity(self.num_audio_outputs);
        output_buses.push(AudioBusBuffers {
            numChannels: main_ptrs.len() as i32,
            silenceFlags: 0,
            __field0: AudioBusBuffers__type0 { channelBuffers32: main_ptrs.as_mut_ptr() },
        });
        for ptrs in &mut extra_ptr_vecs {
            output_buses.push(AudioBusBuffers {
                numChannels: ptrs.len() as i32,
                silenceFlags: 0,
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: if ptrs.is_empty() { ptr::null_mut() } else { ptrs.as_mut_ptr() },
                },
            });
        }

        let mut ctx: ProcessContext = unsafe { std::mem::zeroed() };
        let song = if self.clock.is_some() { StatesAndFlags_::kPlaying } else { 0 };
        let now = self.clock.as_ref().map_or_else(|| SongClock::plain(self.sample_rate).at(0), |c| c.at(sample_time));
        ctx.state = (song
            | StatesAndFlags_::kTempoValid
            | StatesAndFlags_::kTimeSigValid
            | StatesAndFlags_::kProjectTimeMusicValid
            | StatesAndFlags_::kBarPositionValid
            | StatesAndFlags_::kContTimeValid) as u32;
        ctx.sampleRate = self.sample_rate;
        ctx.projectTimeSamples = now.sample;
        ctx.continousTimeSamples = sample_time as i64;
        ctx.tempo = now.bpm;
        ctx.timeSigNumerator = now.numerator as i32;
        ctx.timeSigDenominator = now.denominator as i32;
        ctx.projectTimeMusic = now.beat;
        ctx.barPositionMusic = now.bar_beat;

        let mut data = ProcessData {
            processMode: self.process_mode,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            numSamples: frames as i32,
            numInputs: 0,
            numOutputs: output_buses.len() as i32,
            inputs: ptr::null_mut(),
            outputs: output_buses.as_mut_ptr(),
            inputParameterChanges: self
                .input_params
                .as_com_ref::<IParameterChanges>()
                .map_or(ptr::null_mut(), |r| r.as_ptr()),
            outputParameterChanges: self
                .output_params
                .as_com_ref::<IParameterChanges>()
                .map_or(ptr::null_mut(), |r| r.as_ptr()),
            inputEvents: self
                .input_events
                .as_com_ref::<IEventList>()
                .map_or(ptr::null_mut(), |r| r.as_ptr()),
            outputEvents: self
                .output_events
                .as_com_ref::<IEventList>()
                .map_or(ptr::null_mut(), |r| r.as_ptr()),
            processContext: &mut ctx,
        };

        let st = unsafe { self.processor.process(&mut data) };
        self.input_events.clear();
        self.output_events.clear();
        self.input_params.clear();
        self.output_params.clear();

        if st != kResultOk {
            return Err(vst_err("IAudioProcessor::process", st));
        }
        if self.main_channels == 1 {
            right[..frames].copy_from_slice(&left[..frames]);
        }
        for (i, bus) in extra_storage.iter().enumerate() {
            let channels: Vec<&[f32]> = bus.iter().take(2).map(Vec::as_slice).collect();
            place_output(i + 1, &channels, left, right, apart);
        }
        Ok(())
    }
}

/// The tuning of a note in cents. `bends` is whether the plugin takes pitch bends, which carry the fraction of the pitch then.
/// Many plugins ignore the tuning, and one that takes both would add them up.
fn note_tuning(pitch: f64, key: u8, bends: bool) -> f32 {
    if bends { 0.0 } else { ((pitch - key as f64) * 100.0) as f32 }
}

impl OfflineHost for Vst3Instance {
    fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    fn latency_samples(&self) -> usize {
        unsafe { self.core_ref().processor.getLatencySamples() as usize }
    }

    fn tail_samples(&self) -> usize {
        let raw = unsafe { self.core_ref().processor.getTailSamples() };
        if raw == kInfiniteTail {
            // Bounded cap handled by plugin_host_common::timeline (early silence trim).
            (self.sample_rate * 8.0) as usize
        } else {
            raw as usize
        }
    }

    fn set_parameter(&mut self, id: u32, value: f64) {
        // `DO.RENDER` parameter lanes from `soraoto_dsl` (`phrasesOf`) carry native/plain values.
        self.apply_plain_parameter(id, value, 0);
    }

    fn handle_event(&mut self, event: &TimelineEvent, frame_offset: u32) {
        self.moved.follow(event);
        let offset = frame_offset as i32;
        match *event {
            TimelineEvent::NoteOn { note_id, channel, key, pitch, velocity, .. } => {
                // One of them alone, as both would tune a note twice.
                let bends = self.setup.per_note == PerNote::NoteExpression || self.lookup_midi_cc_param(channel as i16, ControllerNumbers_::kPitchBend as i16).is_some();
                let cents = note_tuning(pitch, key, bends);
                self.push_note_on(channel as i16, key as i16, cents, velocity as f32, note_id as i32, offset);
            }
            TimelineEvent::NoteOff { note_id, channel, key, .. } => {
                self.push_note_off(channel as i16, key as i16, note_id as i32, offset);
            }
            TimelineEvent::PitchBend { channel, semitones, .. } => {
                if let Some(pid) = self.lookup_midi_cc_param(channel as i16, ControllerNumbers_::kPitchBend as i16) {
                    let norm = (0.5 + semitones / (2.0 * self.setup.bend_range)).clamp(0.0, 1.0);
                    self.input_params.add_point(pid, offset, norm);
                }
            }
            TimelineEvent::ControlChange { channel, cc, value, .. } => {
                if let Some(pid) = self.lookup_midi_cc_param(channel as i16, cc as i16) {
                    self.input_params.add_point(pid, offset, (value as f64 / 127.0).clamp(0.0, 1.0));
                }
            }
            TimelineEvent::ChannelPressure { channel, value, .. } => {
                if let Some(pid) = self.lookup_midi_cc_param(channel as i16, ControllerNumbers_::kAfterTouch as i16) {
                    self.input_params.add_point(pid, offset, (value as f64 / 127.0).clamp(0.0, 1.0));
                }
            }
            TimelineEvent::Parameter { id, value, .. } => {
                self.apply_plain_parameter(id, value, offset);
            }
            TimelineEvent::NoteExpression { note_id, kind, value, .. } => {
                self.input_events.push(note_expression_event(note_id as i32, kind, value, offset));
            }
        }
    }

    fn render_outputs(&mut self, left: &mut [f32], right: &mut [f32], apart: &mut [OutputBlock], sample_time: u64) -> Answer<()> {
        // Nobody plays an editor, and its song stands still as in its window.
        self.blocks(self.listener.is_none()).run(left, right, apart, sample_time)
    }
}

impl Instrument for Vst3Instance {
    fn set_parameter(&mut self, id: u32, value: f64) {
        // `SET_PARAMETER_VALUES` from the Web Player passes `0.0..=1.0` on the scale of the descriptor, which need not be
        // the one of the plugin.
        match self.params_by_id.get(&id).map(|spec| spec.denormalize(value)) {
            Some(plain) => self.apply_plain_parameter(id, plain, 0),
            None => self.apply_normalized_parameter(id, value, 0),
        }
        // Nobody edits an instance that plays right now, and its next block brings the value to the processor.
        if self.realtime {
            return;
        }
        // Apply immediately so subsequent `getState` reflects Web Player knob edits even before render.
        let mut l = [0.0f32; 1];
        let mut r = [0.0f32; 1];
        let _ = self.render_block(&mut l, &mut r, self.sample_cursor);

        let hash = self.current_state_digest();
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
        if let Some((comp_bytes, ctrl_bytes)) = decoded {
            self.apply_raw_state(comp_bytes, ctrl_bytes)?;
            self.last_state_hash = Some(state_hash(state));
        }
        Ok(())
    }

    fn state(&self, target: &str) -> Answer<Value> {
        if target != "song" {
            return Ok(map! {});
        }
        let (comp_bytes, ctrl_bytes) = self.capture_raw_state();
        self.store
            .lock()
            .unwrap()
            .encode(&comp_bytes, ctrl_bytes.as_deref())
    }

    fn set_file(&mut self, file: SlotFile) -> Answer {
        self.store.lock().unwrap().set_file(file)
    }

    fn files(&self) -> Vec<SlotFile> {
        self.store.lock().unwrap().files()
    }

    fn command(&mut self, id: &str, arguments: &[Value], _call: &Call) -> Answer {
        match id {
            "open_editor" => self.open_native_editor(),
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
                        let preset = parse_vstpreset(&bytes).map_err(plugin::invalid)?;
                        if self.plugin_tuid_hex.len() == 32 && preset.class_id_hex != self.plugin_tuid_hex {
                            return Err(plugin::invalid("vstpreset belongs to a different plugin"));
                        }
                        self.apply_raw_state(preset.component_state, preset.controller_state)?;
                    }
                    source => {
                        let idx = match source {
                            Some(PresetSource::Factory(i)) => i,
                            _ => preset_id,
                        };
                        let Some((param_id, step_count)) = self.program_change_param else {
                            return Err(Failure::new(
                                status::UNSUPPORTED,
                                "VST3 plugin does not expose a program-change parameter",
                            ));
                        };
                        let norm = if step_count > 0 {
                            (idx as f64 / step_count as f64).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        Instrument::set_parameter(self, param_id, norm);
                    }
                }
                let mut ui = self.ui.lock().unwrap();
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
        let restarted = self.sync_handler_restart();
        let open = editor::is_window_open(self.instance_key);
        let (handler_dirty, in_group_edit) = {
            let mut ev = self.handler_events.lock().unwrap();
            let in_group = ev.group_edit_depth > 0;
            if in_group {
                (false, true)
            } else {
                let d = ev.dirty;
                ev.dirty = false;
                (d, false)
            }
        };
        let sync_needed = handler_dirty || restarted;
        // The sound of the window brings them by itself.
        if sync_needed && !self.window_sound.as_ref().is_some_and(|s| s.plays()) {
            // Pump one silent sample so processor receives queued native GUI parameter edits before hashing state.
            let mut l = [0.0f32; 1];
            let mut r = [0.0f32; 1];
            let _ = self.render_block(&mut l, &mut r, self.sample_cursor);
        }

        let current_hash = if !in_group_edit && (open || sync_needed) {
            self.current_state_digest()
        } else {
            None
        };
        let mut ui = self.ui.lock().unwrap();
        ui.status.editor_open = open;
        if sync_needed {
            ui.pending_actions.push(map! { "kind" => "state_changed", "target" => "song" });
            if current_hash.is_some() {
                ui.last_synced_hash = current_hash;
            }
        } else if open && !in_group_edit && let Some(hash) = current_hash {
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
        self.sync_handler_restart();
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
        self.clock = Arc::new(plan.clock.clone());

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

    fn event(&mut self, event: &BlockEvent) {
        match *event {
            BlockEvent::NoteOn { id, pitch, velocity } => {
                let key = pitch.round().clamp(0.0, 127.0) as u8;
                // No bend comes with it, as `reset_voices` left the bend at the center.
                let cents = note_tuning(pitch, key, false);
                self.active_notes.insert(id, key);
                self.push_note_on(0, key as i16, cents, velocity as f32, id as i32, 0);
            }
            BlockEvent::NoteOff { id } => {
                if let Some(key) = self.active_notes.remove(&id) {
                    self.push_note_off(0, key as i16, id as i32, 0);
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
        .ok_or_else(|| Failure::new(status::INTERNAL, "VST3 plugin not configured"))?;
    Ok(Box::new(Vst3Instance::new(
        &active.info,
        active.params_by_id.clone(),
        active.preset_sources.clone(),
        active.program_change_param,
        active.midi_params,
        begin,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{default_search_dirs, discover_bundles, probe_bundle_in_process};
    use protocol::sound::Samples;
    use vst3::Steinberg::Vst::{IParamValueQueueTrait, IParameterChangesTrait};

    #[test]
    fn a_plugin_gets_no_more_of_the_song_than_it_needs() {
        use IProcessContextRequirements_::Flags_::*;
        for (flags, need) in [
            (0, TimelineNeed::Position),
            (kNeedContinousTimeSamples | kNeedTransportState, TimelineNeed::None),
            (kNeedTempo, TimelineNeed::Tempo),
            (kNeedTimeSignature | kNeedTransportState, TimelineNeed::Tempo),
            (kNeedTempo | kNeedProjectTimeMusic, TimelineNeed::Position),
            (kNeedBarPositionMusic, TimelineNeed::Position),
        ] {
            assert_eq!(timeline_need(flags as u32), need, "{flags}");
        }
    }

    #[test]
    fn maps_vst3_unit_strings() {
        assert_eq!(map_vst3_unit("Hz"), "hz");
        assert_eq!(map_vst3_unit("dB"), "db");
        assert_eq!(map_vst3_unit("%"), "percent");
        assert_eq!(map_vst3_unit("ms"), "ms");
        assert_eq!(map_vst3_unit("semitones"), "semitones");
        assert_eq!(map_vst3_unit("cents"), "cents");
        assert_eq!(map_vst3_unit(""), "none");
        assert_eq!(map_vst3_unit("octaves"), "norm");
    }

    #[test]
    fn the_fraction_of_a_pitch_goes_to_the_plugin_only_once() {
        // The pitch bend carries it for a plugin that takes one, and the tuning of the note for the others.
        assert_eq!(note_tuning(60.4, 60, true), 0.0);
        assert!((note_tuning(60.4, 60, false) - 40.0).abs() < 1e-3);
        assert!((note_tuning(59.75, 60, false) + 25.0).abs() < 1e-3);
    }

    #[test]
    fn parameters_that_stand_for_a_controller_are_told_from_real_ones() {
        // One for each controller of each channel, and a real one that all channels move.
        let mut assigned: Vec<u32> = (1000..1000 + 16 * 130).collect();
        assigned.extend([7; 16]);
        let proxies = controller_proxies(assigned);
        assert_eq!(proxies.len(), 16 * 130);
        assert!(!proxies.contains(&7));
        // A plugin that moves its own parameters from one channel keeps them all.
        assert!(controller_proxies(0..CONTROLLERS_PER_CHANNEL as u32).is_empty());
        assert!(controller_proxies([]).is_empty());
    }

    /// The values that wait for a parameter, as `(offset, value)`.
    fn waiting(inst: &Vst3Instance, id: u32) -> Vec<(i32, f64)> {
        let mut out = Vec::new();
        unsafe {
            for i in 0..inst.input_params.getParameterCount() {
                let queue = vst3::ComRef::from_raw(inst.input_params.getParameterData(i)).unwrap();
                for n in (0..queue.getPointCount()).filter(|_| queue.getParameterId() == id) {
                    let (mut at, mut value) = (0, 0.0);
                    queue.getPoint(n, &mut at, &mut value);
                    out.push((at, value));
                }
            }
        }
        out
    }

    #[test]
    fn installed_vst3_instrument_renders_and_roundtrips_state_if_present() {
        // Not `scan_dirs`, as its probes need the program itself, and a test is another one.
        let bundles = discover_bundles(&default_search_dirs());
        let Some(info) = &bundles.iter().find_map(|b| probe_bundle_in_process(b).ok()?.into_iter().next()) else {
            // CI runners typically have no commercial VST3 instruments installed.
            return;
        };

        let details = inspect_details(info);
        let ui = plugin_host_common::ui::generate_soraotoui(
            &info.to_plugin_meta(),
            &details.units,
            &details.params,
            &details.presets,
        );
        assert!(ui.starts_with("ui "));
        assert!(ui.contains("use plugin"));
        assert!(ui.contains("open_editor()"));
        assert!(ui.contains("canvas status"));

        let cfg = map! { "sample_rate" => 48000.0, "role" => "processor" };
        let begin = Begin {
            config: &cfg,
            sample_rate: 48000.0,
            editor: false,
            local: false,
            window: None,
            home: std::env::temp_dir().join(format!("soraoto_vst3_test_{}", std::process::id())),
        };
        let params_by_id: HashMap<u32, ParamSpec> = details.params.iter().map(|p| (p.id, p.clone())).collect();
        let mut inst = Vst3Instance::new(
            info,
            params_by_id,
            details.preset_sources.clone(),
            details.program_change_param,
            details.midi_params,
            &begin,
        )
        .expect("instantiate discovered VST3 instrument");

        // Remote WebRTC connection must refuse native editor window.
        let ui_out = inst.ui_output();
        assert_eq!(ui_out.get("next_timer_ms"), &Value::Null);

        // State roundtrip (inline or > 768 KiB spillover to states/).
        let state = inst.state("song").expect("save VST3 state");
        assert!(inst.check_state("song", &state).is_empty());
        assert_eq!(state.get("format").text(), Some("vst3"));
        inst.set_state("song", &state).expect("restore VST3 state");

        // The plugin may say that its values have changed, but the state is still the same.
        assert!(inst.last_state_hash.is_some());
        inst.handler_events.lock().unwrap().restart_flags |= RestartFlags_::kParamValuesChanged as i32;
        inst.sync_handler_restart();
        assert_eq!(inst.last_state_hash, Some(state_hash(&state)));

        // The bend of a phrase does not reach the next one.
        if let Some(bend) = inst.lookup_midi_cc_param(0, ControllerNumbers_::kPitchBend as i16) {
            inst.handle_event(&TimelineEvent::PitchBend { sample: 0, channel: 0, semitones: 0.4 }, 0);
            inst.reset_voices();
            assert_eq!(waiting(&inst, bend), [(0, 0.5)]);
        }

        // Offline render a middle-C note and confirm valid audio output.
        let mut left = vec![0.0f32; 4096];
        let mut right = vec![0.0f32; 4096];
        inst.handle_event(
            &TimelineEvent::NoteOn {
                sample: 0,
                note_id: 1,
                channel: 0,
                key: 60,
                pitch: 60.0,
                velocity: 0.9,
            },
            0,
        );
        for block in 0..8 {
            let start = block * 512;
            inst.render_block(&mut left[start..start + 512], &mut right[start..start + 512], start as u64)
                .expect("IAudioProcessor::process");
        }
        let sound = plugin_host_common::encode_sound(48000.0, &left, &right);
        assert!(matches!(sound.samples, Samples::S24(_) | Samples::F32(_)));

        // The sound of a window comes from a thread of its own, while the state is read as by a screen.
        let heard: Arc<Mutex<usize>> = Arc::default();
        let blocks = SyncSend(inst.blocks(false));
        blocks.0.input_events.clear();
        inst.push_note_on(0, 60, 0.0, 0.9, 2, 0);
        let own = heard.clone();
        let window = window::WindowSound::start(window::Listener::new(1, move |m| *own.lock().unwrap() += m.body.len()), 48000.0, || true, move |l, r, at| {
            let whole: &SyncSend<Blocks> = &blocks;
            whole.0.run(l, r, &mut [], at).expect("IAudioProcessor::process");
            true
        });
        for _ in 0..10 {
            assert!(inst.current_state_digest().is_some());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(window);
        // A player of samples may have none here, so silence is no fault.
        eprintln!("{}: {} bytes heard", info.name, heard.lock().unwrap());
        let _ = std::fs::remove_dir_all(&begin.home);
    }

    /// A plugin with a stereo output, a mono one, one without channels and another stereo one. Each gives its own value.
    struct Outputs;
    const CHANNELS: [i32; 4] = [2, 1, 0, 2];
    impl vst3::Class for Outputs {
        type Interfaces = (IComponent, IAudioProcessor);
    }
    impl IPluginBaseTrait for Outputs {
        unsafe fn initialize(&self, _: *mut vst3::Steinberg::FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }
    impl IComponentTrait for Outputs {
        unsafe fn getControllerClassId(&self, _: *mut TUID) -> tresult {
            kResultOk
        }
        unsafe fn setIoMode(&self, _: i32) -> tresult {
            kResultOk
        }
        unsafe fn getBusCount(&self, _: i32, direction: i32) -> i32 {
            if direction == BusDirections_::kOutput as i32 { CHANNELS.len() as i32 } else { 0 }
        }
        unsafe fn getBusInfo(&self, _: i32, _: i32, index: i32, bus: *mut BusInfo) -> tresult {
            let bus = unsafe { &mut *bus };
            bus.channelCount = CHANNELS[index as usize];
            bus.name.iter_mut().zip(["Main", "Kick", "Nothing", "Hat"][index as usize].encode_utf16()).for_each(|(to, c)| *to = c as _);
            kResultOk
        }
        unsafe fn getRoutingInfo(&self, _: *mut vst3::Steinberg::Vst::RoutingInfo, _: *mut vst3::Steinberg::Vst::RoutingInfo) -> tresult {
            kResultOk
        }
        unsafe fn activateBus(&self, _: i32, _: i32, _: i32, _: u8) -> tresult {
            kResultOk
        }
        unsafe fn setActive(&self, _: u8) -> tresult {
            kResultOk
        }
        unsafe fn setState(&self, _: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getState(&self, _: *mut IBStream) -> tresult {
            kResultOk
        }
    }
    impl IAudioProcessorTrait for Outputs {
        unsafe fn setBusArrangements(&self, _: *mut u64, _: i32, _: *mut u64, _: i32) -> tresult {
            kResultOk
        }
        unsafe fn getBusArrangement(&self, _: i32, _: i32, _: *mut u64) -> tresult {
            kResultOk
        }
        unsafe fn canProcessSampleSize(&self, _: i32) -> tresult {
            kResultOk
        }
        unsafe fn getLatencySamples(&self) -> u32 {
            0
        }
        unsafe fn setupProcessing(&self, _: *mut ProcessSetup) -> tresult {
            kResultOk
        }
        unsafe fn setProcessing(&self, _: u8) -> tresult {
            kResultOk
        }
        unsafe fn process(&self, data: *mut ProcessData) -> tresult {
            let data = unsafe { &*data };
            assert_eq!(data.numOutputs, 4);
            for (b, value) in [1.0, 0.5, 0.0, 0.25].into_iter().enumerate() {
                let bus = unsafe { &*data.outputs.add(b) };
                assert_eq!(bus.numChannels, CHANNELS[b]);
                for c in 0..CHANNELS[b] as usize {
                    let to = unsafe { std::slice::from_raw_parts_mut(*bus.__field0.channelBuffers32.add(c), data.numSamples as usize) };
                    // The right channel is half as loud.
                    to.fill(if c == 0 { value } else { value / 2.0 });
                }
            }
            kResultOk
        }
        unsafe fn getTailSamples(&self) -> u32 {
            0
        }
    }

    #[test]
    fn every_output_is_heard_apart_or_in_the_main_one() {
        let plugin = ComWrapper::new(Outputs);
        let buses = output_buses(&plugin.to_com_ptr::<IComponent>().unwrap());
        assert_eq!(buses, [(0, 2, "Main".into()), (1, 1, "Kick".into()), (2, 0, "Nothing".into()), (3, 2, "Hat".into())]);
        let blocks = Blocks {
            processor: plugin.to_com_ptr::<IAudioProcessor>().unwrap(),
            process_mode: 0,
            sample_rate: 48000.0,
            main_channels: 2,
            num_audio_outputs: buses.len(),
            extra_output_channels: buses[1..].iter().map(|b| b.1).collect(),
            clock: None,
            processes: Arc::default(),
            handler_events: Arc::default(),
            input_events: ComWrapper::new(EventList::new()),
            output_events: ComWrapper::new(EventList::new()),
            input_params: ComWrapper::new(ParameterChanges::new()),
            output_params: ComWrapper::new(ParameterChanges::new()),
        };
        let run = |places: &[usize]| {
            let (mut left, mut right) = ([9.0f32; 16], [9.0f32; 16]);
            let mut apart: Vec<OutputBlock> = places.iter().map(|&p| OutputBlock::new(p, 16)).collect();
            blocks.run(&mut left, &mut right, &mut apart, 0).unwrap();
            let same = |x: &[f32]| x.iter().all(|s| *s == x[0]).then_some(x[0]).unwrap();
            (same(&left), same(&right), apart.iter().map(|o| (same(&o.left), same(&o.right))).collect::<Vec<_>>())
        };
        // A mono output sounds on both sides.
        assert_eq!(run(&[]), (1.75, 1.125, vec![]));
        assert_eq!(run(&[1]), (1.25, 0.625, vec![(0.5, 0.5)]));
        assert_eq!(run(&[1, 3]), (1.0, 0.5, vec![(0.5, 0.5), (0.25, 0.125)]));
    }
}
