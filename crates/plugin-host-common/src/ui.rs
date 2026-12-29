//! Dynamic `soraoto_dsl` §69 `/ui/main.soraotoui` generator for external AU / VST3 plugins.
use crate::descriptor::{ParamSpec, ParamType, PluginMeta, PresetSpec, UnitSpec};
use std::collections::BTreeMap;

/// Hard budget below §69.10 limits (256 KiB / 2,000 parts).
pub const MAX_UI_BYTES: usize = 240 * 1024;
/// Maximum interactive parameter widgets generated before showing a truncation note.
pub const MAX_VISIBLE_PARAMS: usize = 256;
/// Maximum factory preset quick-select buttons shown in the preset drawer tab.
const MAX_FACTORY_PRESET_BUTTONS: usize = 64;
/// Maximum parameters per tab page when paging large parameter lists.
const PARAMS_PER_PAGE: usize = 32;

/// Escapes a string literal for `.soraotoui` (including `{{`/`}}` so literal braces aren't parsed as repeat interpolations).
pub fn escape_ui_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '{' => out.push_str("{{"),
            '}' => out.push_str("}}"),
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn safe_ui_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        }
    }
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out = format!("Plugin{out}");
    }
    out
}

fn widget_line(param: &ParamSpec) -> String {
    let label = escape_ui_string(&param.name);
    if param.read_only {
        return format!("value {} {{ label: \"{label}\" }}", param.path);
    }
    match &param.kind {
        ParamType::Bool { .. } => format!("toggle {} {{ label: \"{label}\" }}", param.path),
        ParamType::Enum { .. } => format!("select {} {{ label: \"{label}\" }}", param.path),
        ParamType::Float { .. } | ParamType::Int { .. } => {
            format!("knob {} {{ label: \"{label}\" }}", param.path)
        }
    }
}

/// Generates a spec §69 compliant `/ui/main.soraotoui` screen for an external AU / VST3 plugin.
///
/// Works identically over local WebSocket and remote WebRTC:
/// - Toolbar: `presets { save: true }`, `open_editor()`, and `audition(60)` (C4 preview).
/// - Live status strip: `canvas status` (also drives `next_timer_ms` sync polling when native editor is open).
/// - Parameters grouped by unit/clump (using `tabs` when multiple groups or pages exist, keeping total parts << 2,000 and bytes << 256 KiB).
pub fn generate_soraotoui(
    meta: &PluginMeta,
    units: &[UnitSpec],
    params: &[ParamSpec],
    presets: &[PresetSpec],
) -> String {
    let ui_name = safe_ui_name(&meta.name);
    let visible: Vec<&ParamSpec> = params.iter().filter(|p| !p.hidden).collect();
    // Always preserve host-provided MIDI Program controls even when a plugin exposes > MAX_VISIBLE_PARAMS parameters.
    let (midi_visible, regular_visible): (Vec<&ParamSpec>, Vec<&ParamSpec>) = visible
        .into_iter()
        .partition(|p| p.unit_id == crate::presets::MIDI_UNIT_ID);
    let regular_limit = MAX_VISIBLE_PARAMS.saturating_sub(midi_visible.len());
    let truncated = regular_visible.len() > regular_limit;
    let mut shown: Vec<&ParamSpec> = regular_visible.into_iter().take(regular_limit).collect();
    shown.extend(midi_visible);

    // Group parameters by unit_id (preserving unit display names).
    let unit_names: BTreeMap<u32, String> = units.iter().map(|u| (u.id, u.name.clone())).collect();
    let mut groups: Vec<(String, Vec<&ParamSpec>)> = Vec::new();
    let mut by_unit: BTreeMap<u32, Vec<&ParamSpec>> = BTreeMap::new();
    for p in shown {
        by_unit.entry(p.unit_id).or_default().push(p);
    }

    for (unit_id, list) in by_unit {
        let base_title = unit_names
            .get(&unit_id)
            .filter(|n| !n.is_empty() && n.as_str() != "Root")
            .cloned()
            .unwrap_or_else(|| "Parameters".to_string());
        if list.len() <= PARAMS_PER_PAGE {
            groups.push((base_title, list));
        } else {
            for (idx, chunk) in list.chunks(PARAMS_PER_PAGE).enumerate() {
                groups.push((format!("{base_title} {}", idx + 1), chunk.to_vec()));
            }
        }
    }

    // Add a factory presets tab if the plugin exposes factory presets.
    let shown_presets: &[PresetSpec] = &presets[..presets.len().min(MAX_FACTORY_PRESET_BUTTONS)];
    let has_preset_tab = !shown_presets.is_empty();
    let use_tabs = groups.len() > 1 || (groups.len() == 1 && has_preset_tab);

    let mut out = String::new();
    out.push_str(&format!("ui {ui_name} {{\n"));
    out.push_str("  use plugin\n");
    out.push_str("  size { min_width: 360  width: 600 }\n");
    out.push_str("  text {\n");
    out.push_str("    ja {\n");
    out.push_str("      open_editor: \"プラグイン画面を開く\"\n");
    out.push_str("      audition: \"C4 試聴\"\n");
    out.push_str("      params_title: \"パラメータ\"\n");
    out.push_str("      factory_presets: \"プリセット\"\n");
    out.push_str("      no_params: \"操作可能なパラメータはありません。プリセットまたはプラグイン画面から音色を設定してください。\"\n");
    out.push_str("      truncated: \"パラメータ数が多いため主要な項目のみ表示しています。全項目はプラグイン画面で編集してください。\"\n");
    out.push_str("    }\n");
    out.push_str("    en {\n");
    out.push_str("      open_editor: \"Open Plugin Window\"\n");
    out.push_str("      audition: \"Preview C4\"\n");
    out.push_str("      params_title: \"Parameters\"\n");
    out.push_str("      factory_presets: \"Presets\"\n");
    out.push_str("      no_params: \"No editable parameters exposed. Use presets or open the plugin window.\"\n");
    out.push_str("      truncated: \"Showing primary parameters. Open the plugin window for all controls.\"\n");
    out.push_str("    }\n");
    out.push_str("  }\n");

    let mut page_ids: Vec<String> = Vec::new();
    if use_tabs {
        for i in 0..groups.len() {
            page_ids.push(format!("p{i}"));
        }
        if has_preset_tab {
            page_ids.push("factory".to_string());
        }
        out.push_str(&format!("  state page: [{}]\n", page_ids.join(", ")));
    }

    out.push_str("  column {\n");
    out.push_str("    gap: 10  padding: 12\n");
    out.push_str("    row {\n");
    out.push_str("      gap: 8  align: center\n");
    out.push_str("      presets { save: true  grow: 1 }\n");
    out.push_str("      button { label: @open_editor  run: open_editor() }\n");
    out.push_str("      button { label: @audition  run: audition(60) }\n");
    out.push_str("    }\n");
    out.push_str("    canvas status { height: 28 }\n");

    if truncated {
        out.push_str("    note @truncated { kind: info }\n");
    }

    if use_tabs {
        out.push_str("    tabs $page {\n");
        for (i, (title, list)) in groups.iter().enumerate() {
            let escaped = escape_ui_string(title);
            out.push_str(&format!("      p{i} {{\n"));
            out.push_str(&format!("        title: \"{escaped}\"  gap: 8\n"));
            out.push_str("        grid {\n");
            out.push_str("          columns: 4  gap: 8\n");
            for p in list {
                out.push_str(&format!("          {}\n", widget_line(p)));
            }
            out.push_str("        }\n");
            out.push_str("      }\n");
        }
        if has_preset_tab {
            out.push_str("      factory {\n");
            out.push_str("        title: @factory_presets  gap: 8\n");
            out.push_str("        grid {\n");
            out.push_str("          columns: 3  gap: 6\n");
            for preset in shown_presets {
                let label = escape_ui_string(&preset.name);
                out.push_str(&format!(
                    "          button {{ label: \"{label}\"  run: load_preset({}) }}\n",
                    preset.id
                ));
            }
            out.push_str("        }\n");
            out.push_str("      }\n");
        }
        out.push_str("    }\n");
    } else if let Some((title, list)) = groups.first() {
        out.push_str("    group {\n");
        if title == "Parameters" {
            out.push_str("      title: @params_title  gap: 8\n");
        } else {
            out.push_str(&format!("      title: \"{}\"  gap: 8\n", escape_ui_string(title)));
        }
        out.push_str("      grid {\n");
        out.push_str("        columns: 4  gap: 8\n");
        for p in list {
            out.push_str(&format!("        {}\n", widget_line(p)));
        }
        out.push_str("      }\n");
        out.push_str("    }\n");
    } else if has_preset_tab {
        out.push_str("    group {\n");
        out.push_str("      title: @factory_presets  gap: 8\n");
        out.push_str("      grid {\n");
        out.push_str("        columns: 3  gap: 6\n");
        for preset in shown_presets {
            let label = escape_ui_string(&preset.name);
            out.push_str(&format!(
                "        button {{ label: \"{label}\"  run: load_preset({}) }}\n",
                preset.id
            ));
        }
        out.push_str("      }\n");
        out.push_str("    }\n");
    } else {
        out.push_str("    note @no_params { kind: info }\n");
    }

    out.push_str("  }\n");
    out.push_str("}\n");

    // Safety guard against §69.10 256 KiB limit for extremely long labels.
    if out.len() > MAX_UI_BYTES && !params.is_empty() {
        let half = params.len() / 2;
        return generate_soraotoui(meta, units, &params[..half], &[]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> PluginMeta {
        PluginMeta {
            id: "au.aumu.646c7320.6170706c".into(),
            name: "DLS Music Device".into(),
            vendor: "Apple".into(),
            version: "1.0.0".into(),
            format: "au",
        }
    }

    #[test]
    fn generates_valid_ui_with_grouped_tabs_and_presets() {
        let units = vec![
            UnitSpec { id: 1, parent_id: Some(0), name: "Oscillator".into() },
            UnitSpec { id: 2, parent_id: Some(0), name: "Filter {LPF}".into() },
        ];
        let params = vec![
            ParamSpec {
                id: 1,
                path: "tuning".into(),
                name: "Tuning".into(),
                unit_id: 1,
                kind: ParamType::Float { min: -12.0, max: 12.0, default: 0.0, log: false },
                unit: "semitones".into(),
                read_only: false,
                hidden: false,
            },
            ParamSpec {
                id: 2,
                path: "bypass".into(),
                name: "Enable".into(),
                unit_id: 2,
                kind: ParamType::Bool { default: true },
                unit: "none".into(),
                read_only: false,
                hidden: false,
            },
            ParamSpec {
                id: 3,
                path: "mode".into(),
                name: "Mode".into(),
                unit_id: 2,
                kind: ParamType::Enum { values: vec!["LP".into(), "HP".into()], default: "LP".into() },
                unit: "none".into(),
                read_only: false,
                hidden: false,
            },
        ];
        let presets = vec![PresetSpec { id: 0, name: "Grand Piano".into() }];
        let ui = generate_soraotoui(&meta(), &units, &params, &presets);
        assert!(ui.starts_with("ui DLSMusicDevice {\n  use plugin\n"));
        assert!(ui.contains("state page: [p0, p1, factory]"));
        assert!(ui.contains("presets { save: true  grow: 1 }"));
        assert!(ui.contains("button { label: @open_editor  run: open_editor() }"));
        assert!(ui.contains("button { label: @audition  run: audition(60) }"));
        assert!(ui.contains("canvas status { height: 28 }"));
        assert!(ui.contains("knob tuning { label: \"Tuning\" }"));
        assert!(ui.contains("toggle bypass { label: \"Enable\" }"));
        assert!(ui.contains("select mode { label: \"Mode\" }"));
        // Braces inside titles must be escaped to avoid repeat-variable parse errors.
        assert!(ui.contains("Filter {{LPF}}"));
        assert!(ui.contains("load_preset(0)"));
        assert!(ui.len() < MAX_UI_BYTES);
    }

    #[test]
    fn enforces_node_and_byte_limits_for_huge_param_counts() {
        let params: Vec<ParamSpec> = (0..600)
            .map(|i| ParamSpec {
                id: i,
                path: format!("p_{i}"),
                name: format!("Param {i}"),
                unit_id: 0,
                kind: ParamType::Float { min: 0.0, max: 1.0, default: 0.5, log: false },
                unit: "norm".into(),
                read_only: false,
                hidden: false,
            })
            .collect();
        let ui = generate_soraotoui(&meta(), &[], &params, &[]);
        assert!(ui.contains("note @truncated"));
        assert!(ui.len() < MAX_UI_BYTES);
        assert!(!ui.contains("knob p_300 "));
    }
}
