//! `PluginDescriptorV1` and stored-ZIP archive builder shared by AU and VST3 hosts.
use crate::{outputs::OutputSpec, tempo::TimelineNeed};
use crate::state::{MOST_STATE_BYTES, MOST_STATES, STATE_SLOT};
use protocol::{Value, map};
use std::collections::HashSet;

/// Metadata used to build a `PluginDescriptorV1` for an external plugin.
#[derive(Clone, Debug)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub format: &'static str,
}

impl PluginMeta {
    /// The title of its native window, like `Diva (u-he) – VST3`.
    pub fn window_title(&self) -> String {
        let format = if self.format == "au" { "Audio Unit" } else { "VST3" };
        if self.vendor.is_empty() || self.name.contains(&self.vendor) {
            format!("{} – {format}", self.name)
        } else {
            format!("{} ({}) – {format}", self.name, self.vendor)
        }
    }
}

/// Typed range/domain of a plugin parameter.
#[derive(Clone, Debug, PartialEq)]
pub enum ParamType {
    Float { min: f64, max: f64, default: f64, log: bool },
    Int { min: i64, max: i64, default: i64 },
    Bool { default: bool },
    /// The first value has the number `first` in the plugin. Everywhere else they count from 0.
    Enum { values: Vec<String>, default: String, first: i64 },
}

/// One parameter exposed by an external AU / VST3 plugin.
#[derive(Clone, Debug)]
pub struct ParamSpec {
    pub id: u32,
    pub path: String,
    pub name: String,
    pub unit_id: u32,
    pub kind: ParamType,
    pub unit: String,
    pub read_only: bool,
    pub hidden: bool,
}

impl ParamSpec {
    /// Converts a normalized `0.0..=1.0` value (from `SET_PARAMETER_VALUES`) to the native parameter range.
    pub fn denormalize(&self, normalized: f64) -> f64 {
        let t = normalized.clamp(0.0, 1.0);
        match &self.kind {
            ParamType::Float { min, max, log, .. } => {
                if *log && *min > 0.0 && *max > *min {
                    min * (max / min).powf(t)
                } else {
                    min + (max - min) * t
                }
            }
            ParamType::Int { min, max, .. } => {
                let lo = *min as f64;
                let hi = *max as f64;
                (lo + (hi - lo) * t).round()
            }
            ParamType::Bool { .. } => {
                if t >= 0.5 { 1.0 } else { 0.0 }
            }
            ParamType::Enum { values, .. } => {
                if values.len() <= 1 {
                    0.0
                } else {
                    (t * (values.len() - 1) as f64).round()
                }
            }
        }
    }

    /// Converts a native/plain value (from `DO.RENDER` `parameters[].values`) into normalized `0.0..=1.0`.
    pub fn normalize(&self, plain: f64) -> f64 {
        if !plain.is_finite() {
            return 0.0;
        }
        match &self.kind {
            ParamType::Float { min, max, log, .. } => {
                if *max <= *min {
                    return 0.0;
                }
                let v = plain.clamp(*min, *max);
                if *log && *min > 0.0 {
                    ((v / min).ln() / (max / min).ln()).clamp(0.0, 1.0)
                } else {
                    ((v - min) / (max - min)).clamp(0.0, 1.0)
                }
            }
            ParamType::Int { min, max, .. } => {
                if max <= min {
                    return 0.0;
                }
                let lo = *min as f64;
                let hi = *max as f64;
                ((plain.clamp(lo, hi) - lo) / (hi - lo)).clamp(0.0, 1.0)
            }
            ParamType::Bool { .. } => {
                if plain >= 0.5 { 1.0 } else { 0.0 }
            }
            ParamType::Enum { values, .. } => {
                if values.len() <= 1 {
                    0.0
                } else {
                    (plain.clamp(0.0, (values.len() - 1) as f64) / (values.len() - 1) as f64).clamp(0.0, 1.0)
                }
            }
        }
    }

    /// The number that the plugin itself has for a plain value.
    pub fn native(&self, plain: f64) -> f64 {
        match &self.kind {
            ParamType::Enum { values, first, .. } => plain.round().clamp(0.0, values.len().saturating_sub(1) as f64) + *first as f64,
            _ => plain,
        }
    }

    /// Like `normalize`, but with the scale of the plugin, which may be neither linear nor logarithmic.
    ///
    /// None when its scale does not fit to the range of this parameter, or when its two directions do not agree.
    pub fn normalize_with(&self, plain: f64, to_plain: impl Fn(f64) -> f64, to_normalized: impl Fn(f64) -> f64) -> Option<f64> {
        let ParamType::Float { min, max, .. } = self.kind else { return None };
        let near = |a: f64, b: f64| (a - b).abs() <= (max - min) * 1e-3;
        if !near(to_plain(0.0), min) || !near(to_plain(1.0), max) {
            return None;
        }
        let plain = plain.clamp(min, max);
        let normalized = to_normalized(plain);
        ((0.0..=1.0).contains(&normalized) && near(to_plain(normalized), plain)).then_some(normalized)
    }

    /// Returns this parameter's default value in native/plain numeric units (matching `phrasesOf` in `soraoto_dsl`).
    pub fn default_plain(&self) -> f64 {
        match &self.kind {
            ParamType::Float { default, .. } => *default,
            ParamType::Int { default, .. } => *default as f64,
            ParamType::Bool { default } => if *default { 1.0 } else { 0.0 },
            ParamType::Enum { values, default, .. } => values.iter().position(|v| v == default).unwrap_or(0) as f64,
        }
    }

    pub fn to_cbor(&self) -> Value {
        let (ty, default_val, min_val, max_val, enum_vals, scale_kind, is_list) = match &self.kind {
            ParamType::Float { min, max, default, log } => (
                "float",
                Value::from(*default),
                Value::from(*min),
                Value::from(*max),
                Value::Null,
                if *log && *min > 0.0 && *max > *min { "log" } else { "linear" },
                false,
            ),
            ParamType::Int { min, max, default } => (
                "int",
                Value::Int(*default as i128),
                Value::Int(*min as i128),
                Value::Int(*max as i128),
                Value::Null,
                "linear",
                false,
            ),
            ParamType::Bool { default } => (
                "bool",
                Value::Bool(*default),
                Value::Null,
                Value::Null,
                Value::Null,
                "linear",
                false,
            ),
            ParamType::Enum { values, default, .. } => (
                "enum",
                Value::from(default.as_str()),
                Value::Null,
                Value::Null,
                Value::List(values.iter().map(|s| Value::from(s.as_str())).collect()),
                "linear",
                true,
            ),
        };

        map! {
            "id" => self.id,
            "path" => self.path.as_str(),
            "name" => self.name.as_str(),
            "unit_id" => self.unit_id,
            "type" => ty,
            "unit" => self.unit.as_str(),
            "default" => default_val,
            "min" => min_val,
            "max" => max_val,
            "enum_values" => enum_vals,
            "scale" => map! { "kind" => scale_kind },
            "interpolation" => "linear",
            "automation" => "sample_accurate",
            "modulation" => map! { "kind" => "none" },
            "read_only" => self.read_only,
            "hidden" => self.hidden,
            "meter" => false,
            "bypass" => false,
            "program_selector" => false,
            "wrap_around" => false,
            "list" => is_list,
            "function" => Value::Null,
            "display_precision" => Value::Null,
        }
    }
}

/// Parameter unit / clump grouping hierarchy.
#[derive(Clone, Debug)]
pub struct UnitSpec {
    pub id: u32,
    pub parent_id: Option<u32>,
    pub name: String,
}

/// Factory preset reported by an AU / VST3 plugin.
#[derive(Clone, Debug)]
pub struct PresetSpec {
    pub id: i32,
    pub name: String,
}

const RESERVED_UI_WORDS: &[&str] = &["not", "and", "or", "else", "true", "false", "ui", "use", "size", "theme", "style", "text", "state", "when", "repeat", "tabs"];

/// Turns an arbitrary plugin parameter label into a unique, `.soraotoui`-safe identifier.
pub fn sanitize_param_path(raw: &str, id: u32, used: &mut HashSet<String>) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out = if out.is_empty() { format!("p_{id}") } else { format!("p_{out}") };
    }
    if RESERVED_UI_WORDS.contains(&out.as_str()) {
        out = format!("p_{out}");
    }
    if used.insert(out.clone()) {
        return out;
    }
    let mut candidate = format!("{out}_{id}");
    let mut n = 2u32;
    while !used.insert(candidate.clone()) {
        candidate = format!("{out}_{id}_{n}");
        n += 1;
    }
    candidate
}

/// Builds a full `PluginDescriptorV1` CBOR value with units, parameters, factory presets,
/// writable `states` slot, `status` canvas, and `open_editor` / `audition` / `load_preset` commands.
pub fn build_full_descriptor(
    meta: &PluginMeta,
    units: &[UnitSpec],
    params: &[ParamSpec],
    presets: &[PresetSpec],
    outputs: &[OutputSpec],
    timeline: TimelineNeed,
) -> Value {
    let stereo = || vec![map! { "kind" => "speakers", "channels" => vec![Value::from("L"), Value::from("R")] }];
    let other_buses = outputs.iter().flat_map(|o| {
        let bus = |id: u32, name: String, direction: &str, role: &str| {
            map! {
                "id" => id,
                "name" => name,
                "unit_id" => 0u32,
                "direction" => direction,
                "role" => role,
                "default_active" => false,
                "required" => false,
                "supported_layouts" => stereo(),
            }
        };
        let mut out = bus(o.bus(), o.name.clone(), "output", "aux");
        if let Value::Map(entries) = &mut out {
            entries.push(("path".into(), Value::from(o.path.as_str())));
        }
        [out, bus(o.rendered_bus(), format!("Rendered {}", o.name), "input", "rendered")]
    });
    let rendered_outputs: Vec<Value> = outputs.iter().map(|o| map! { "bus_id" => o.bus(), "rendered_id" => o.rendered_bus() }).collect();
    let io_modes: Vec<Value> = [Some("offline"), (!outputs.is_empty()).then_some("advanced")].into_iter().flatten().map(Value::from).collect();

    let mut unit_values: Vec<Value> = Vec::with_capacity(units.len() + 1);
    if !units.iter().any(|u| u.id == 0) {
        unit_values.push(map! {
            "id" => 0u32,
            "parent_id" => Value::Null,
            "name" => "Root",
            "program_list_id" => Value::Null,
        });
    }
    for u in units {
        let parent = match u.parent_id {
            Some(pid) => Value::from(pid),
            None => Value::Null,
        };
        unit_values.push(map! {
            "id" => u.id,
            "parent_id" => parent,
            "name" => u.name.as_str(),
            "program_list_id" => Value::Null,
        });
    }

    let param_values: Vec<Value> = params.iter().map(ParamSpec::to_cbor).collect();
    let render_param_ids: Vec<Value> = params
        .iter()
        .filter(|p| !p.read_only && !p.hidden)
        .map(|p| Value::from(p.id))
        .collect();
    let preset_values: Vec<Value> = presets
        .iter()
        .map(|p| map! { "id" => p.id, "meta" => map! { "name" => p.name.as_str() } })
        .collect();
    let format_label = match meta.format {
        "au" => "Audio Unit (AU)",
        "vst3" => "VST3",
        other => other,
    };
    let license_text = if meta.vendor.is_empty() {
        format!(
            "{} is a locally installed {} plugin on this computer. Its use is governed by the license terms provided by its vendor.",
            meta.name, format_label
        )
    } else {
        format!(
            "{} by {} is a locally installed {} plugin on this computer. Its use is governed by the license terms provided by its vendor.",
            meta.name, meta.vendor, format_label
        )
    };
    let copyright = if meta.vendor.is_empty() { meta.name.as_str() } else { meta.vendor.as_str() };

    map! {
        "abi_major" => 1u32,
        "abi_minor" => 0u32,
        "id" => meta.id.as_str(),
        "vendor" => meta.vendor.as_str(),
        "name" => meta.name.as_str(),
        "version" => meta.version.as_str(),
        "license" => map! {
            "copyright" => copyright,
            "license" => "LicenseRef-local-plugin",
            "text" => license_text.as_str(),
        },
        "third_party" => Vec::<Value>::new(),
        "archive" => true,
        "kinds" => vec![Value::from("instrument")],
        "units" => unit_values,
        "audio_buses" => [
            map! {
                "id" => 2u32,
                "name" => "Main Out",
                "unit_id" => 0u32,
                "direction" => "output",
                "role" => "main",
                "channels" => 2u32,
                "main" => true,
                "default_active" => true,
                "required" => true,
                "supported_layouts" => stereo(),
            },
            map! {
                "id" => 3u32,
                "name" => "Rendered",
                "unit_id" => 0u32,
                "direction" => "input",
                "role" => "rendered",
                "default_active" => true,
                "required" => true,
                "supported_layouts" => stereo(),
            },
        ].into_iter().chain(other_buses).collect::<Vec<_>>(),
        "event_buses" => vec![
            map! {
                "id" => 1u32,
                "name" => "Notes",
                "unit_id" => 0u32,
                "direction" => "input",
                "main" => true,
                "dialects" => Vec::<Value>::new(),
            },
        ],
        "parameters" => param_values,
        "factory_presets" => preset_values,
        "io_modes" => io_modes,
        "process_modes" => vec![Value::from("offline"), Value::from("realtime")],
        "renderer" => map! {
            "bus_id" => 3u32,
            "outputs" => rendered_outputs,
            "parameters" => render_param_ids,
            "control_hz" => 50u32,
            "timeout_ms" => 30000u32,
            "timeline" => timeline.as_str(),
            "repeatable" => false,
        },
        "state_targets" => vec![Value::from("song")],
        "file_slots" => vec![
            map! {
                "id" => STATE_SLOT,
                "name" => "Plugin States",
                "required" => false,
                "writable" => true,
                "extensions" => vec![Value::from("bin")],
                "max_bytes" => MOST_STATE_BYTES,
                "max_count" => MOST_STATES,
            },
        ],
        "commands" => vec![
            map! {
                "id" => "open_editor",
                "name" => "Open Editor",
                "description" => "Opens the native plugin editor window on the host computer.",
                "parameters" => Vec::<Value>::new(),
                "result" => "none",
                "timeout_ms" => 5000u32,
            },
            map! {
                "id" => "audition",
                "name" => "Audition Note",
                "description" => "Plays a short preview note.",
                "parameters" => vec![map! { "name" => "pitch", "type" => "int" }],
                "result" => "none",
                "timeout_ms" => 2000u32,
            },
            map! {
                "id" => "load_preset",
                "name" => "Load Preset",
                "description" => "Applies a factory or OS-standard preset by number.",
                "parameters" => vec![map! { "name" => "id", "type" => "int" }],
                "result" => "none",
                "timeout_ms" => 3000u32,
            },
        ],
        "canvases" => vec![
            map! {
                "id" => "status",
                "description" => "Native editor status and bidirectional sync",
                "parameters" => Vec::<Value>::new(),
                "queues" => Vec::<Value>::new(),
            },
        ],
    }
}

/// Convenience wrapper for callers that have no extracted units/parameters/presets yet.
pub fn build_descriptor(meta: &PluginMeta, parameters: Vec<Value>) -> Value {
    let mut base = build_full_descriptor(meta, &[], &[], &[], &[], TimelineNeed::Position);
    if !parameters.is_empty()
        && let Value::Map(entries) = &mut base
    {
        for (k, v) in entries.iter_mut() {
            if k == "parameters" {
                *v = Value::List(parameters.clone());
            }
        }
    }
    base
}

/// Builds a minimal valid stored (uncompressed) ZIP archive from `(path, bytes)` entries.
pub fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;

        // Local file header (30 bytes + name)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: store
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes()); // compressed size
        out.extend_from_slice(&size.to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header (46 bytes + name)
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method: store
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory record (22 bytes)
    let count = entries.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // central dir disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

/// Builds a `.soraotoui` archive for the given plugin metadata, units, parameters, and presets.
pub fn build_ui_archive(
    meta: &PluginMeta,
    units: &[UnitSpec],
    params: &[ParamSpec],
    presets: &[PresetSpec],
) -> Vec<u8> {
    let source = crate::ui::generate_soraotoui(meta, units, params, presets);
    build_zip(&[("ui/main.soraotoui", source.as_bytes())])
}

/// Builds a minimal `/ui/main.soraotoui` archive when no parameters are provided.
pub fn build_minimal_archive(meta: &PluginMeta) -> Vec<u8> {
    build_ui_archive(meta, &[], &[], &[])
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: ParamType) -> ParamSpec {
        ParamSpec { id: 1, path: "p".into(), name: "P".into(), unit_id: 0, kind, unit: "hz".into(), read_only: false, hidden: false }
    }

    #[test]
    fn a_value_follows_the_scale_of_the_plugin() {
        let cutoff = spec(ParamType::Float { min: 0.0, max: 1000.0, default: 0.0, log: false });
        // A plugin with a square scale: 250 is in the middle.
        let found = cutoff.normalize_with(250.0, |n| n * n * 1000.0, |p| (p / 1000.0).sqrt()).unwrap();
        assert!((found - 0.5).abs() < 1e-9);
        // Another range, and directions that do not agree.
        assert_eq!(cutoff.normalize_with(250.0, |n| n, |p| p), None);
        assert_eq!(cutoff.normalize_with(250.0, |n| n * 1000.0, |_| 0.9), None);
        assert_eq!(cutoff.normalize_with(250.0, |n| n * 1000.0, |_| f64::NAN), None);
    }

    #[test]
    fn a_choice_has_the_number_of_the_plugin() {
        let mode = spec(ParamType::Enum { values: vec!["A".into(), "B".into()], default: "A".into(), first: 1 });
        assert_eq!((mode.native(0.0), mode.native(1.0), mode.native(9.0)), (1.0, 2.0, 2.0));
        assert_eq!((mode.default_plain(), mode.denormalize(1.0)), (0.0, 1.0));
        assert_eq!(spec(ParamType::Bool { default: false }).native(1.0), 1.0);
    }

    #[test]
    fn builds_valid_stored_zip_and_descriptor() {
        let meta = PluginMeta {
            id: "au.aumu.646c7320.6170706c".into(),
            name: "DLSMusicDevice".into(),
            vendor: "Apple".into(),
            version: "1.0.0".into(),
            format: "au",
        };
        let desc = build_descriptor(&meta, Vec::new());
        assert_eq!(desc.get("id").text(), Some("au.aumu.646c7320.6170706c"));
        assert_eq!(desc.get("license").get("license").text(), Some("LicenseRef-local-plugin"));
        assert!(desc.get("license").get("text").text().is_some_and(|t| !t.is_empty()));
        assert!(matches!(desc.get("third_party"), Value::List(_)));
        assert_eq!(desc.get("file_slots").list()[0].get("id").text(), Some("states"));
        assert_eq!(desc.get("canvases").list()[0].get("id").text(), Some("status"));
        assert_eq!(desc.get("renderer").get("timeline").text(), Some("position"));

        // An output beside the main one has a bus for its rendered sound.
        let split = build_full_descriptor(&meta, &[], &[], &[], &crate::outputs::name_outputs([(1, "Kick Out".to_string())]), TimelineNeed::None);
        let (buses, told) = (split.get("audio_buses").list(), split.get("renderer").get("outputs").list());
        let ids: Vec<_> = buses.iter().map(|b| (b.get("id").int().unwrap(), b.get("role").text().unwrap(), b.get("path").text())).collect();
        assert_eq!(ids, [(2, "main", None), (3, "rendered", None), (4, "aux", Some("kick_out")), (5, "rendered", None)]);
        assert_eq!((told[0].get("bus_id").int(), told[0].get("rendered_id").int()), (Some(4), Some(5)));
        assert!(desc.get("renderer").get("outputs").list().is_empty());

        let zip = build_minimal_archive(&meta);
        assert!(zip.starts_with(b"PK\x03\x04"));
        assert!(zip.windows(4).any(|w| w == b"PK\x05\x06"));
        let target = b"ui/main.soraotoui";
        assert!(zip.windows(target.len()).any(|w| w == target));
    }

    #[test]
    fn a_window_title_tells_the_plugin_its_vendor_and_its_format() {
        let meta = |name: &str, vendor: &str, format| PluginMeta { id: "x".into(), name: name.into(), vendor: vendor.into(), version: "1".into(), format };
        assert_eq!(meta("Diva", "u-he", "vst3").window_title(), "Diva (u-he) – VST3");
        assert_eq!(meta("Diva", "", "au").window_title(), "Diva – Audio Unit");
        assert_eq!(meta("Acme Synth", "Acme", "au").window_title(), "Acme Synth – Audio Unit");
    }

    #[test]
    fn sanitizes_parameter_paths_and_denormalizes_log_ranges() {
        let mut used = HashSet::new();
        assert_eq!(sanitize_param_path("Master Gain (dB)", 1, &mut used), "master_gain_db");
        assert_eq!(sanitize_param_path("Master Gain (dB)", 2, &mut used), "master_gain_db_2");
        assert_eq!(sanitize_param_path("12dB Filter", 3, &mut used), "p_12db_filter");
        assert_eq!(sanitize_param_path("true", 4, &mut used), "p_true");

        let log_param = ParamSpec {
            id: 10,
            path: "cutoff".into(),
            name: "Cutoff".into(),
            unit_id: 0,
            kind: ParamType::Float { min: 20.0, max: 20000.0, default: 1000.0, log: true },
            unit: "hz".into(),
            read_only: false,
            hidden: false,
        };
        let mid = log_param.denormalize(0.5);
        assert!((mid - (20.0f64 * 20000.0).sqrt()).abs() < 1e-3);
        assert!((log_param.normalize(mid) - 0.5).abs() < 1e-6);
        assert_eq!(log_param.default_plain(), 1000.0);

        let vol_param = ParamSpec {
            id: 1,
            path: "volume".into(),
            name: "Volume".into(),
            unit_id: 0,
            kind: ParamType::Float { min: -120.0, max: 40.0, default: 0.0, log: false },
            unit: "db".into(),
            read_only: false,
            hidden: false,
        };
        assert!((vol_param.normalize(0.0) - 0.75).abs() < 1e-6);
        assert!((vol_param.denormalize(0.75) - 0.0).abs() < 1e-6);
        assert_eq!(vol_param.default_plain(), 0.0);
    }
}
