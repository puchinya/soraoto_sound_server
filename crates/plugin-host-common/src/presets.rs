//! OS-standard preset discovery (`.aupreset` / `.vstpreset`), Steinberg `.vstpreset` binary parsing,
//! and General MIDI (GM) Program Change / Bank Select parameter helpers shared by AU and VST3 hosts.
use crate::notes::{MOST_BEND, PER_NOTE_VALUES};
use crate::descriptor::{ParamSpec, ParamType, PresetSpec, UnitSpec, sanitize_param_path};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

/// Reserved unit ID for host-provided MIDI Program Change / Bank Select controls.
pub const MIDI_UNIT_ID: u32 = 0x7FFF_0000;
/// Base reserved parameter ID for host-provided MIDI Program / Bank controls.
pub const MIDI_PARAM_ID_BASE: u32 = 0x7FFF_0001;
/// Base preset ID offset assigned to OS file presets so they never collide with native factory preset numbers.
pub const FILE_PRESET_ID_BASE: i32 = 10_000;

/// Maximum directory depth when recursively scanning standard OS preset folders.
const MAX_SCAN_DEPTH: usize = 4;
/// Maximum OS preset files collected per plugin to keep descriptors and `.soraotoui` bounded.
const MAX_PRESET_FILES: usize = 256;
/// Maximum `.vstpreset` or `.aupreset` file size read into memory (16 MiB).
pub const MAX_PRESET_FILE_BYTES: u64 = 16 << 20;

/// Complete General MIDI Level 1 (GM1) 128 program names formatted as valid `.soraoto` bare identifiers.
/// Index `0` in the `midi_program` enum is `"plugin_default"` (no Program Change sent);
/// indices `1..=128` map to MIDI Program Change `0..=127`.
pub const GM_PROGRAM_IDENTIFIERS: [&str; 128] = [
    "p001_acoustic_grand_piano",
    "p002_bright_acoustic_piano",
    "p003_electric_grand_piano",
    "p004_honky_tonk_piano",
    "p005_electric_piano_1",
    "p006_electric_piano_2",
    "p007_harpsichord",
    "p008_clavinet",
    "p009_celesta",
    "p010_glockenspiel",
    "p011_music_box",
    "p012_vibraphone",
    "p013_marimba",
    "p014_xylophone",
    "p015_tubular_bells",
    "p016_dulcimer",
    "p017_drawbar_organ",
    "p018_percussive_organ",
    "p019_rock_organ",
    "p020_church_organ",
    "p021_reed_organ",
    "p022_accordion",
    "p023_harmonica",
    "p024_tango_accordion",
    "p025_acoustic_guitar_nylon",
    "p026_acoustic_guitar_steel",
    "p027_electric_guitar_jazz",
    "p028_electric_guitar_clean",
    "p029_electric_guitar_muted",
    "p030_overdriven_guitar",
    "p031_distortion_guitar",
    "p032_guitar_harmonics",
    "p033_acoustic_bass",
    "p034_electric_bass_finger",
    "p035_electric_bass_pick",
    "p036_fretless_bass",
    "p037_slap_bass_1",
    "p038_slap_bass_2",
    "p039_synth_bass_1",
    "p040_synth_bass_2",
    "p041_violin",
    "p042_viola",
    "p043_cello",
    "p044_contrabass",
    "p045_tremolo_strings",
    "p046_pizzicato_strings",
    "p047_orchestral_harp",
    "p048_timpani",
    "p049_string_ensemble_1",
    "p050_string_ensemble_2",
    "p051_synth_strings_1",
    "p052_synth_strings_2",
    "p053_choir_aahs",
    "p054_voice_oohs",
    "p055_synth_voice",
    "p056_orchestra_hit",
    "p057_trumpet",
    "p058_trombone",
    "p059_tuba",
    "p060_muted_trumpet",
    "p061_french_horn",
    "p062_brass_section",
    "p063_synth_brass_1",
    "p064_synth_brass_2",
    "p065_soprano_sax",
    "p066_alto_sax",
    "p067_tenor_sax",
    "p068_baritone_sax",
    "p069_oboe",
    "p070_english_horn",
    "p071_bassoon",
    "p072_clarinet",
    "p073_piccolo",
    "p074_flute",
    "p075_recorder",
    "p076_pan_flute",
    "p077_blown_bottle",
    "p078_shakuhachi",
    "p079_whistle",
    "p080_ocarina",
    "p081_lead_1_square",
    "p082_lead_2_sawtooth",
    "p083_lead_3_calliope",
    "p084_lead_4_chiff",
    "p085_lead_5_charang",
    "p086_lead_6_voice",
    "p087_lead_7_fifths",
    "p088_lead_8_bass_lead",
    "p089_pad_1_new_age",
    "p090_pad_2_warm",
    "p091_pad_3_polysynth",
    "p092_pad_4_choir",
    "p093_pad_5_bowed",
    "p094_pad_6_metallic",
    "p095_pad_7_halo",
    "p096_pad_8_sweep",
    "p097_fx_1_rain",
    "p098_fx_2_soundtrack",
    "p099_fx_3_crystal",
    "p100_fx_4_atmosphere",
    "p101_fx_5_brightness",
    "p102_fx_6_goblins",
    "p103_fx_7_echoes",
    "p104_fx_8_sci_fi",
    "p105_sitar",
    "p106_banjo",
    "p107_shamisen",
    "p108_koto",
    "p109_kalimba",
    "p110_bagpipe",
    "p111_fiddle",
    "p112_shanai",
    "p113_tinkle_bell",
    "p114_agogo",
    "p115_steel_drums",
    "p116_woodblock",
    "p117_taiko_drum",
    "p118_melodic_tom",
    "p119_synth_drum",
    "p120_reverse_cymbal",
    "p121_guitar_fret_noise",
    "p122_breath_noise",
    "p123_seashore",
    "p124_bird_tweet",
    "p125_telephone_ring",
    "p126_helicopter",
    "p127_applause",
    "p128_gunshot",
];

/// Parameter IDs allocated for what the host does with MIDI: Program Change, Bank Select, and the way of the notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiParamIds {
    pub program: u32,
    pub bank_msb: u32,
    pub bank_lsb: u32,
    pub per_note: u32,
    pub bend_range: u32,
}

/// Allocates collision-free `midi_program`, `midi_bank_msb`, `midi_bank_lsb`, `midi_per_note`, and `midi_bend_range`
/// parameters under a dedicated `"MIDI"` unit and appends them to `units` / `params`.
pub fn append_midi_params(
    units: &mut Vec<UnitSpec>,
    params: &mut Vec<ParamSpec>,
    note_expression: bool,
) -> MidiParamIds {
    let mut used_ids: HashSet<u32> = params.iter().map(|p| p.id).collect();
    let mut used_paths: HashSet<String> = params.iter().map(|p| p.path.clone()).collect();
    let mut alloc_id = |mut candidate: u32| -> u32 {
        while used_ids.contains(&candidate) {
            candidate = candidate.wrapping_add(1);
        }
        used_ids.insert(candidate);
        candidate
    };

    let unit_id = if units.iter().any(|u| u.id == MIDI_UNIT_ID) {
        let mut uid = MIDI_UNIT_ID.wrapping_add(1);
        while units.iter().any(|u| u.id == uid) || uid == 0 {
            uid = uid.wrapping_add(1);
        }
        uid
    } else {
        MIDI_UNIT_ID
    };
    units.push(UnitSpec {
        id: unit_id,
        parent_id: Some(0),
        name: "MIDI".into(),
    });

    let prog_id = alloc_id(MIDI_PARAM_ID_BASE);
    let bank_msb_id = alloc_id(MIDI_PARAM_ID_BASE + 1);
    let bank_lsb_id = alloc_id(MIDI_PARAM_ID_BASE + 2);
    let per_note_id = alloc_id(MIDI_PARAM_ID_BASE + 3);
    let bend_range_id = alloc_id(MIDI_PARAM_ID_BASE + 4);

    let mut values = Vec::with_capacity(129);
    values.push("plugin_default".to_string());
    values.extend(GM_PROGRAM_IDENTIFIERS.iter().map(|s| (*s).to_string()));

    let prog_path = sanitize_param_path("midi_program", prog_id, &mut used_paths);
    let msb_path = sanitize_param_path("midi_bank_msb", bank_msb_id, &mut used_paths);
    let lsb_path = sanitize_param_path("midi_bank_lsb", bank_lsb_id, &mut used_paths);
    let per_note_path = sanitize_param_path("midi_per_note", per_note_id, &mut used_paths);
    let bend_range_path = sanitize_param_path("midi_bend_range", bend_range_id, &mut used_paths);

    params.push(ParamSpec {
        id: prog_id,
        path: prog_path,
        name: "MIDI Program (GM)".into(),
        unit_id,
        kind: ParamType::Enum {
            values,
            default: "plugin_default".into(),
            first: 0,
        },
        unit: "norm".into(),
        read_only: false,
        hidden: false,
    });
    params.push(ParamSpec {
        id: bank_msb_id,
        path: msb_path,
        name: "Bank Select MSB (CC 0)".into(),
        unit_id,
        kind: ParamType::Int { min: 0, max: 127, default: 0 },
        unit: "norm".into(),
        read_only: false,
        hidden: false,
    });
    params.push(ParamSpec {
        id: bank_lsb_id,
        path: lsb_path,
        name: "Bank Select LSB (CC 32)".into(),
        unit_id,
        kind: ParamType::Int { min: 0, max: 127, default: 0 },
        unit: "norm".into(),
        read_only: false,
        hidden: false,
    });

    let ways = &PER_NOTE_VALUES[..PER_NOTE_VALUES.len() - !note_expression as usize];
    params.push(ParamSpec {
        id: per_note_id,
        path: per_note_path,
        name: "Per-Note Expression".into(),
        unit_id,
        kind: ParamType::Enum { values: ways.iter().map(|s| (*s).to_string()).collect(), default: ways[0].into(), first: 0 },
        unit: "norm".into(),
        read_only: false,
        hidden: false,
    });
    params.push(ParamSpec {
        id: bend_range_id,
        path: bend_range_path,
        name: "Pitch Bend Range (0 = Auto)".into(),
        unit_id,
        kind: ParamType::Int { min: 0, max: MOST_BEND, default: 0 },
        unit: "norm".into(),
        read_only: false,
        hidden: false,
    });

    MidiParamIds {
        program: prog_id,
        bank_msb: bank_msb_id,
        bank_lsb: bank_lsb_id,
        per_note: per_note_id,
        bend_range: bend_range_id,
    }
}

/// Converts a `midi_program` plain enum index (`0..=128`) into an optional MIDI Program Change (`0..=127`).
/// Index `0` (`"plugin_default"`) returns `None`.
pub fn midi_program_from_plain(plain: f64) -> Option<u8> {
    if !plain.is_finite() {
        return None;
    }
    let idx = plain.round() as i64;
    if (1..=128).contains(&idx) {
        Some((idx - 1) as u8)
    } else {
        None
    }
}

/// Converts a bank select plain integer (`0..=127`) into a clamped MIDI CC value.
pub fn midi_bank_from_plain(plain: f64) -> u8 {
    if !plain.is_finite() {
        return 0;
    }
    plain.round().clamp(0.0, 127.0) as u8
}

/// Where a preset advertised in `factory_presets` / `load_preset(id)` comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresetSource {
    /// Native plugin factory preset (`AUPreset::preset_number` or VST3 program index).
    Factory(i32),
    /// OS-standard preset file on disk (`.aupreset` or `.vstpreset`).
    File(PathBuf),
}

/// Discovered OS preset file entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedPresetFile {
    pub name: String,
    pub path: PathBuf,
}

/// Merges native factory presets with OS-standard preset files into a single `PresetSpec` list
/// plus a lookup map from exposed preset ID to `PresetSource`.
pub fn merge_presets(
    factory: Vec<PresetSpec>,
    files: Vec<ScannedPresetFile>,
) -> (Vec<PresetSpec>, BTreeMap<i32, PresetSource>) {
    let mut specs = Vec::with_capacity(factory.len() + files.len());
    let mut sources = BTreeMap::new();
    let mut next_file_id = factory
        .iter()
        .map(|p| p.id)
        .max()
        .map_or(FILE_PRESET_ID_BASE, |m| m.saturating_add(1).max(FILE_PRESET_ID_BASE));

    for preset in factory {
        sources.insert(preset.id, PresetSource::Factory(preset.id));
        specs.push(preset);
    }
    for file in files {
        let id = next_file_id;
        next_file_id = next_file_id.saturating_add(1);
        sources.insert(id, PresetSource::File(file.path));
        specs.push(PresetSpec { id, name: file.name });
    }
    (specs, sources)
}

/// Returns the standard macOS Audio Unit preset search directories for `(vendor, plugin_name)`.
pub fn au_preset_search_dirs(vendor: &str, plugin_name: &str) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        bases.push(PathBuf::from(home).join("Library/Audio/Presets"));
    }
    bases.push(PathBuf::from("/Library/Audio/Presets"));
    expand_vendor_plugin_dirs(&bases, vendor, plugin_name)
}

/// Returns the standard OS VST3 preset search directories for `(vendor, plugin_name)`.
pub fn vst3_preset_search_dirs(vendor: &str, plugin_name: &str) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home = PathBuf::from(home);
            bases.push(home.join("Library/Audio/Presets"));
            bases.push(home.join("Documents/VST3 Presets"));
        }
        bases.push(PathBuf::from("/Library/Audio/Presets"));
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|p| !p.is_empty()) {
            bases.push(PathBuf::from(profile).join("Documents").join("VST3 Presets"));
        }
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|p| !p.is_empty()) {
            bases.push(PathBuf::from(appdata).join("VST3 Presets"));
        }
        if let Some(programdata) = std::env::var_os("PROGRAMDATA").filter(|p| !p.is_empty()) {
            bases.push(PathBuf::from(programdata).join("VST3 Presets"));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            bases.push(PathBuf::from(home).join(".vst3/presets"));
        }
        bases.push(PathBuf::from("/usr/local/share/vst3/presets"));
        bases.push(PathBuf::from("/usr/share/vst3/presets"));
    }
    expand_vendor_plugin_dirs(&bases, vendor, plugin_name)
}

fn sanitize_dir_component(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.contains(['/', '\\', '\0']) {
        return None;
    }
    Some(trimmed.to_string())
}

fn expand_vendor_plugin_dirs(bases: &[PathBuf], vendor: &str, plugin_name: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let vendor_clean = sanitize_dir_component(vendor);
    let plugin_clean = sanitize_dir_component(plugin_name);
    let Some(plugin_dir) = plugin_clean else {
        return dirs;
    };
    for base in bases {
        if let Some(v) = &vendor_clean {
            dirs.push(base.join(v).join(&plugin_dir));
        }
        dirs.push(base.join(&plugin_dir));
    }
    dirs
}

/// Scans `roots` recursively for files matching `extension` (case-insensitive, without leading dot),
/// returning deterministically sorted, deduplicated preset entries.
pub fn scan_preset_files_in_dirs(roots: &[PathBuf], extension: &str) -> Vec<ScannedPresetFile> {
    let ext_lower = extension.trim_start_matches('.').to_ascii_lowercase();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut found: Vec<ScannedPresetFile> = Vec::new();

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let Ok(canon_root) = fs::canonicalize(root) else {
            continue;
        };
        collect_presets_recursive(
            &canon_root,
            &canon_root,
            &ext_lower,
            0,
            &mut seen_paths,
            &mut found,
        );
        if found.len() >= MAX_PRESET_FILES {
            break;
        }
    }

    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.path.cmp(&b.path)));
    found.truncate(MAX_PRESET_FILES);
    found
}

fn collect_presets_recursive(
    root: &Path,
    dir: &Path,
    ext_lower: &str,
    depth: usize,
    seen_paths: &mut HashSet<PathBuf>,
    out: &mut Vec<ScannedPresetFile>,
) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_PRESET_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if out.len() >= MAX_PRESET_FILES {
            break;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_presets_recursive(root, &path, ext_lower, depth + 1, seen_paths, out);
        } else if meta.is_file() && meta.len() <= MAX_PRESET_FILE_BYTES {
            let matches_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(ext_lower));
            if !matches_ext {
                continue;
            }
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if !seen_paths.insert(canon.clone()) {
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let name = preset_display_name(rel);
            if !name.is_empty() {
                out.push(ScannedPresetFile { name, path: canon });
            }
        }
    }
}

fn preset_display_name(rel: &Path) -> String {
    let stem = rel
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    if stem.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = rel
        .parent()
        .into_iter()
        .flat_map(|p| p.components())
        .filter_map(|c| c.as_os_str().to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(ToString::to_string)
        .collect();
    parts.push(stem.to_string());
    parts.join(" / ")
}

/// Parsed Steinberg `.vstpreset` container payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VstPresetData {
    /// Lowercase 32-char hex class ID from the `.vstpreset` header.
    pub class_id_hex: String,
    /// `Comp` chunk payload (`IComponent::setState`).
    pub component_state: Vec<u8>,
    /// Optional `Cont` chunk payload (`IEditController::setState`).
    pub controller_state: Option<Vec<u8>>,
}

/// Checks the 48-byte header of a `.vstpreset` file without loading the full payload, returning `true`
/// if it is a valid v1 `.vstpreset` whose 32-hex class ID matches `expected_tuid_hex` (case-insensitive).
pub fn vstpreset_matches_class_id(path: &Path, expected_tuid_hex: &str) -> bool {
    use std::io::Read;
    if expected_tuid_hex.len() != 32 {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 48];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    if &header[0..4] != b"VST3" {
        return false;
    }
    if i32::from_le_bytes(header[4..8].try_into().unwrap()) != 1 {
        return false;
    }
    let Ok(class_id) = std::str::from_utf8(&header[8..40]) else {
        return false;
    };
    class_id.eq_ignore_ascii_case(expected_tuid_hex)
}

/// Parses a Steinberg VST3 `.vstpreset` binary file.
///
/// Format:
/// - `[0..4]` `"VST3"`
/// - `[4..8]` version (`i32` LE, expected `1`)
/// - `[8..40]` 32 ASCII hex characters of the plugin class TUID
/// - `[40..48]` `chunk_list_offset` (`i64` LE)
/// - At `chunk_list_offset`: `"List"`, `entry_count` (`i32` LE), followed by `entry_count` entries of
///   `[chunk_id: 4 bytes, offset: i64 LE, size: i64 LE]`.
pub fn parse_vstpreset(bytes: &[u8]) -> Result<VstPresetData, String> {
    const HEADER_SIZE: usize = 48;
    const ENTRY_SIZE: usize = 20;

    if bytes.len() < HEADER_SIZE {
        return Err("vstpreset file is smaller than 48-byte header".into());
    }
    if &bytes[0..4] != b"VST3" {
        return Err("vstpreset missing 'VST3' header magic".into());
    }
    let version = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != 1 {
        return Err(format!("unsupported vstpreset version {version}"));
    }
    let class_id_raw = std::str::from_utf8(&bytes[8..40])
        .map_err(|_| "vstpreset class ID is not valid UTF-8".to_string())?;
    if !class_id_raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("vstpreset class ID is not 32 hex characters".into());
    }
    let class_id_hex = class_id_raw.to_ascii_lowercase();

    let list_off_raw = i64::from_le_bytes(bytes[40..48].try_into().unwrap());
    let list_off = usize::try_from(list_off_raw)
        .ok()
        .filter(|&o| o >= HEADER_SIZE && o.saturating_add(8) <= bytes.len())
        .ok_or_else(|| "vstpreset chunk list offset out of bounds".to_string())?;

    if &bytes[list_off..list_off + 4] != b"List" {
        return Err("vstpreset chunk list missing 'List' magic".into());
    }
    let entry_count_raw = i32::from_le_bytes(bytes[list_off + 4..list_off + 8].try_into().unwrap());
    let entry_count = usize::try_from(entry_count_raw)
        .map_err(|_| "vstpreset negative chunk count".to_string())?;
    let table_end = list_off
        .checked_add(8)
        .and_then(|s| s.checked_add(entry_count.checked_mul(ENTRY_SIZE)?))
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| "vstpreset chunk list table exceeds file size".to_string())?;

    let mut component_state: Option<Vec<u8>> = None;
    let mut controller_state: Option<Vec<u8>> = None;

    let mut pos = list_off + 8;
    while pos + ENTRY_SIZE <= table_end {
        let chunk_id = &bytes[pos..pos + 4];
        let offset_raw = i64::from_le_bytes(bytes[pos + 4..pos + 12].try_into().unwrap());
        let size_raw = i64::from_le_bytes(bytes[pos + 12..pos + 20].try_into().unwrap());
        pos += ENTRY_SIZE;

        let (Ok(offset), Ok(size)) = (usize::try_from(offset_raw), usize::try_from(size_raw)) else {
            return Err("vstpreset chunk offset or size is negative".into());
        };
        let Some(end) = offset.checked_add(size) else {
            return Err("vstpreset chunk range overflow".into());
        };
        if offset < HEADER_SIZE || end > bytes.len() {
            return Err("vstpreset chunk data out of bounds".into());
        }

        match chunk_id {
            b"Comp" => component_state = Some(bytes[offset..end].to_vec()),
            b"Cont" => controller_state = Some(bytes[offset..end].to_vec()),
            _ => {}
        }
    }

    let component_state = component_state.ok_or_else(|| "vstpreset missing 'Comp' component state chunk".to_string())?;
    Ok(VstPresetData {
        class_id_hex,
        component_state,
        controller_state,
    })
}

/// Helper to build a valid `.vstpreset` buffer (used in tests).
#[cfg(test)]
pub fn build_vstpreset(class_id_hex: &str, comp: &[u8], cont: Option<&[u8]>) -> Vec<u8> {
    assert_eq!(class_id_hex.len(), 32);
    let mut out = Vec::new();
    out.extend_from_slice(b"VST3");
    out.extend_from_slice(&1i32.to_le_bytes());
    out.extend_from_slice(class_id_hex.to_ascii_uppercase().as_bytes());
    out.extend_from_slice(&0i64.to_le_bytes()); // placeholder for list offset

    let comp_off = out.len() as i64;
    out.extend_from_slice(comp);
    let cont_entry = cont.map(|c| {
        let off = out.len() as i64;
        out.extend_from_slice(c);
        (off, c.len() as i64)
    });

    let list_off = out.len() as i64;
    out[40..48].copy_from_slice(&list_off.to_le_bytes());

    let count = if cont_entry.is_some() { 2i32 } else { 1i32 };
    out.extend_from_slice(b"List");
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(b"Comp");
    out.extend_from_slice(&comp_off.to_le_bytes());
    out.extend_from_slice(&(comp.len() as i64).to_le_bytes());
    if let Some((off, len)) = cont_entry {
        out.extend_from_slice(b"Cont");
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gm_program_table_has_128_valid_identifiers_and_appends_cleanly() {
        assert_eq!(GM_PROGRAM_IDENTIFIERS.len(), 128);
        let mut uniq = HashSet::new();
        for id in GM_PROGRAM_IDENTIFIERS {
            assert!(id.starts_with('p'));
            assert!(id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
            assert!(uniq.insert(id), "duplicate GM identifier: {id}");
        }

        let mut units = Vec::new();
        let mut params = Vec::new();
        let ids = append_midi_params(&mut units, &mut params, false);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].name, "MIDI");
        assert_eq!(params.len(), 5);
        assert_eq!((params[3].id, params[4].id), (ids.per_note, ids.bend_range));
        assert_eq!((params[3].default_plain(), params[3].denormalize(1.0), params[4].default_plain()), (0.0, 2.0, 0.0));
        assert_eq!(params[0].id, ids.program);
        assert_eq!(params[0].path, "midi_program");
        assert_eq!(params[0].default_plain(), 0.0);
        assert_eq!(midi_program_from_plain(0.0), None);
        assert_eq!(midi_program_from_plain(1.0), Some(0));
        assert_eq!(midi_program_from_plain(49.0), Some(48));
        assert_eq!(midi_program_from_plain(128.0), Some(127));
        assert_eq!(midi_bank_from_plain(12.0), 12);
        assert_eq!(midi_bank_from_plain(-5.0), 0);
        assert_eq!(midi_bank_from_plain(200.0), 127);
    }

    #[test]
    fn parses_valid_vstpreset_and_rejects_corrupt_inputs() {
        let tuid = "56535456697461766974616c00000000";
        let bytes = build_vstpreset(tuid, b"COMP-DATA", Some(b"CONT-DATA"));
        let parsed = parse_vstpreset(&bytes).expect("parse valid vstpreset");
        assert_eq!(parsed.class_id_hex, tuid);
        assert_eq!(parsed.component_state, b"COMP-DATA");
        assert_eq!(parsed.controller_state.as_deref(), Some(b"CONT-DATA".as_slice()));

        assert!(parse_vstpreset(b"short").is_err());
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(parse_vstpreset(&bad_magic).is_err());
    }

    #[test]
    fn scans_preset_files_recursively_and_merges_ids_without_collision() {
        let tmp = std::env::temp_dir().join(format!("soraoto_presets_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Pads")).unwrap();
        fs::write(tmp.join("Init.aupreset"), b"plist1").unwrap();
        fs::write(tmp.join("Pads/Warm.aupreset"), b"plist2").unwrap();
        fs::write(tmp.join("Ignored.txt"), b"nope").unwrap();
        fs::write(tmp.join(".Hidden.aupreset"), b"nope").unwrap();

        let scanned = scan_preset_files_in_dirs(&[tmp.clone()], "aupreset");
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].name, "Init");
        assert_eq!(scanned[1].name, "Pads / Warm");

        let factory = vec![PresetSpec { id: 0, name: "Default".into() }];
        let (merged, map) = merge_presets(factory, scanned);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].id, 0);
        assert_eq!(merged[1].id, FILE_PRESET_ID_BASE);
        assert_eq!(merged[2].id, FILE_PRESET_ID_BASE + 1);
        assert!(matches!(map.get(&0), Some(PresetSource::Factory(0))));
        assert!(matches!(map.get(&FILE_PRESET_ID_BASE), Some(PresetSource::File(_))));

        let _ = fs::remove_dir_all(&tmp);
    }
}
