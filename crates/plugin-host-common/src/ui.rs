//! Dynamic `soraoto_dsl` §69 `/ui/main.soraotoui` generator for external AU / VST3 plugins.
use crate::descriptor::{ParamSpec, ParamType, PluginMeta, PresetSpec, UnitSpec};
use protocol::{Value, map};
use std::collections::BTreeMap;

/// Hard budget below §69.10 limits (256 KiB / 2,000 parts).
pub const MAX_UI_BYTES: usize = 240 * 1024;
/// Hard budget of parts, counted as a Host counts them (tab pages themselves are not parts).
pub const MAX_UI_PARTS: usize = 1950;
/// Most parameters of one screen. It takes all that the AU / VST3 inspection reads (1,024 and the MIDI ones).
pub const MAX_VISIBLE_PARAMS: usize = 1100;
/// Most factory preset buttons of one screen.
pub const MAX_FACTORY_PRESET_BUTTONS: usize = 768;
/// Most parameters on one tab page.
const PARAMS_PER_PAGE: usize = 32;
/// Most preset buttons on one tab page.
const PRESETS_PER_PAGE: usize = 48;
/// Most parameter tabs in the first row. More pages go into a second row.
const MAX_TOP_TABS: usize = 12;
/// Most characters of a label, and of a name inside the title of a tab.
const LABEL_CHARS: usize = 64;
const TITLE_CHARS: usize = 16;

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
    let label = escape_ui_string(&clip(&param.name, LABEL_CHARS));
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

/// Cuts a text to `most` characters.
fn clip(raw: &str, most: usize) -> String {
    let raw = raw.trim();
    if raw.chars().count() <= most {
        return raw.to_string();
    }
    let cut: String = raw.chars().take(most - 1).collect();
    format!("{}…", cut.trim_end())
}

fn quoted(raw: &str) -> String {
    format!("\"{}\"", escape_ui_string(raw))
}

/// One page of widgets.
struct Page {
    title: String,
    lines: Vec<String>,
}

/// One tab of the first row. With several pages it has a second row of tabs.
struct Tab {
    id: String,
    /// As the screen file writes it: `"text"` or `@name`.
    title: String,
    columns: usize,
    pages: Vec<Page>,
}

/// Cuts a list into pages. The title of each tells its numbers and its first name, like `33–64 Cutoff`,
/// as a screen has no search (spec §69).
fn pages_of<T>(items: &[T], size: usize, name: impl Fn(&T) -> &str, line: impl Fn(&T) -> String) -> Vec<Page> {
    items
        .chunks(size)
        .enumerate()
        .map(|(i, chunk)| {
            let from = i * size + 1;
            Page {
                title: format!("{from}–{} {}", from + chunk.len() - 1, clip(name(&chunk[0]), TITLE_CHARS)),
                lines: chunk.iter().map(&line).collect(),
            }
        })
        .collect()
}

/// The name of each unit. Where several have the same one, the name of the parent comes first.
fn unit_titles(units: &[UnitSpec]) -> BTreeMap<u32, String> {
    let named = |u: &UnitSpec| !u.name.is_empty() && u.name != "Root";
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for u in units {
        *count.entry(u.name.as_str()).or_default() += 1;
    }
    units
        .iter()
        .filter(|u| named(u))
        .map(|u| {
            let parent = units.iter().find(|p| Some(p.id) == u.parent_id && p.id != u.id && named(p));
            let title = match parent {
                Some(p) if count[u.name.as_str()] > 1 => format!("{} / {}", p.name, u.name),
                _ => u.name.clone(),
            };
            (u.id, title)
        })
        .collect()
}

/// The tabs for the parameters: one for each unit, or, where these are too many or there is only one, for ranges of pages.
fn param_tabs(units: &[UnitSpec], shown: &[&ParamSpec]) -> Vec<Tab> {
    let titles = unit_titles(units);
    let mut by_unit: BTreeMap<u32, Vec<&ParamSpec>> = BTreeMap::new();
    for &p in shown {
        by_unit.entry(p.unit_id).or_default().push(p);
    }
    let sections: Vec<(Option<&String>, Vec<Page>)> = by_unit
        .iter()
        .map(|(id, list)| (titles.get(id), pages_of(list, PARAMS_PER_PAGE, |p| &p.name, |p| widget_line(p))))
        .collect();
    let tab = |i: usize, title: String, pages: Vec<Page>| Tab { id: format!("p{i}"), title, columns: 4, pages };

    if (2..=MAX_TOP_TABS).contains(&sections.len()) {
        return sections
            .into_iter()
            .enumerate()
            .map(|(i, (unit, pages))| tab(i, unit.map_or("@params_title".into(), |u| quoted(&clip(u, LABEL_CHARS))), pages))
            .collect();
    }

    // The title of a page names its unit, unless there is only one.
    let several = sections.len() > 1;
    let mut flat: Vec<Page> = Vec::new();
    for (unit, pages) in sections {
        let alone = pages.len() == 1;
        for mut page in pages {
            page.title = match unit {
                Some(u) if alone => clip(u, LABEL_CHARS),
                Some(u) if several => format!("{} {}", clip(u, TITLE_CHARS), page.title),
                None if alone && !several => String::new(),
                _ => page.title,
            };
            flat.push(page);
        }
    }
    let per_tab = flat.len().div_ceil(MAX_TOP_TABS).max(1);
    let mut tabs = Vec::new();
    let mut rest = flat.into_iter().peekable();
    while rest.peek().is_some() {
        let pages: Vec<Page> = rest.by_ref().take(per_tab).collect();
        let (first, last) = (&pages[0].title, &pages[pages.len() - 1].title);
        let title = if first.is_empty() {
            "@params_title".to_string()
        } else if pages.len() == 1 {
            quoted(first)
        } else {
            quoted(&format!("{} … {}", clip(first, TITLE_CHARS * 2), clip(last, TITLE_CHARS * 2)))
        };
        tabs.push(tab(tabs.len(), title, pages));
    }
    tabs
}

/// Writes lines with their indentation, and counts the parts.
struct Writer {
    out: String,
    level: usize,
    parts: usize,
}

impl Writer {
    fn line(&mut self, text: &str) {
        if text.starts_with('}') {
            self.level -= 1;
        }
        self.out.push_str(&"  ".repeat(self.level));
        self.out.push_str(text);
        self.out.push('\n');
        if text.ends_with('{') {
            self.level += 1;
        }
    }
    fn part(&mut self, text: &str) {
        self.parts += 1;
        self.line(text);
    }
    fn grid(&mut self, columns: usize, page: &Page) {
        self.part("grid {");
        self.line(&format!("columns: {columns}  gap: 8"));
        for l in &page.lines {
            self.part(l);
        }
        self.line("}");
    }
    /// What is inside of a tab: its only page, or a second row of tabs.
    fn content(&mut self, tab: &Tab) {
        if let [page] = &tab.pages[..] {
            return self.grid(tab.columns, page);
        }
        self.part(&format!("tabs ${}_page {{", tab.id));
        for (i, page) in tab.pages.iter().enumerate() {
            self.line(&format!("n{i} {{"));
            self.line(&format!("title: {}  gap: 8", quoted(&page.title)));
            self.grid(tab.columns, page);
            self.line("}");
        }
        self.line("}");
    }
}

/// Generates a spec §69 compliant `/ui/main.soraotoui` screen for an external AU / VST3 plugin.
///
/// Works identically over local WebSocket and remote WebRTC:
/// - Toolbar: `presets { save: true }`, `open_editor()`, and `audition(60)` (C4 preview).
/// - Live status strip: `canvas status` (also drives `next_timer_ms` sync polling when native editor is open).
/// - Parameters grouped by unit/clump and factory presets, in up to two rows of tabs.
///
/// Shows fewer parameters and presets, and says so, where all of them would exceed `MAX_UI_BYTES` or `MAX_UI_PARTS`.
pub fn generate_soraotoui(
    meta: &PluginMeta,
    units: &[UnitSpec],
    params: &[ParamSpec],
    presets: &[PresetSpec],
) -> String {
    let (mut most_params, mut most_presets) = (params.len().min(MAX_VISIBLE_PARAMS), presets.len().min(MAX_FACTORY_PRESET_BUTTONS));
    loop {
        let (ui, parts) = screen(meta, units, params, presets, most_params, most_presets);
        if (ui.len() <= MAX_UI_BYTES && parts <= MAX_UI_PARTS) || (most_params == 0 && most_presets == 0) {
            return ui;
        }
        (most_params, most_presets) = (most_params * 9 / 10, most_presets * 9 / 10);
    }
}

/// The screen with at most so many parameters and presets, and the number of its parts.
fn screen(
    meta: &PluginMeta,
    units: &[UnitSpec],
    params: &[ParamSpec],
    presets: &[PresetSpec],
    most_params: usize,
    most_presets: usize,
) -> (String, usize) {
    // Always preserve host-provided MIDI Program controls, however many parameters a plugin exposes.
    let (midi, mut regular): (Vec<&ParamSpec>, Vec<&ParamSpec>) = params
        .iter()
        .filter(|p| !p.hidden)
        .partition(|p| p.unit_id == crate::presets::MIDI_UNIT_ID);
    let limit = most_params.saturating_sub(midi.len());
    let fewer_params = regular.len() > limit;
    if fewer_params {
        // What can be changed is worth more than what can only be read.
        regular.sort_by_key(|p| p.read_only);
        regular.truncate(limit);
    }
    regular.extend(midi);

    let mut tabs = param_tabs(units, &regular);
    let shown_presets = &presets[..most_presets];
    if !shown_presets.is_empty() {
        tabs.push(Tab {
            id: "factory".into(),
            title: "@factory_presets".into(),
            columns: 3,
            pages: pages_of(shown_presets, PRESETS_PER_PAGE, |p| &p.name, |p| {
                format!("button {{ label: {}  run: load_preset({}) }}", quoted(&clip(&p.name, LABEL_CHARS)), p.id)
            }),
        });
    }

    let mut w = Writer { out: String::new(), level: 0, parts: 0 };
    w.line(&format!("ui {} {{", safe_ui_name(&meta.name)));
    w.line("use plugin");
    w.line("size { min_width: 360  width: 600 }");
    w.line("text {");
    w.line("ja {");
    w.line("open_editor: \"プラグイン画面を開く\"");
    w.line("audition: \"C4 試聴\"");
    w.line("params_title: \"パラメータ\"");
    w.line("factory_presets: \"プリセット\"");
    w.line("no_params: \"操作可能なパラメータはありません。プリセットまたはプラグイン画面から音色を設定してください。\"");
    w.line("fewer_params: \"パラメータ数が多いため、一部の項目だけを表示しています。全項目はプラグイン画面で編集してください。\"");
    w.line("fewer_presets: \"プリセット数が多いため、一部だけを表示しています。ほかのプリセットはプラグイン画面で選択してください。\"");
    w.line("}");
    w.line("en {");
    w.line("open_editor: \"Open Plugin Window\"");
    w.line("audition: \"Preview C4\"");
    w.line("params_title: \"Parameters\"");
    w.line("factory_presets: \"Presets\"");
    w.line("no_params: \"No editable parameters exposed. Use presets or open the plugin window.\"");
    w.line("fewer_params: \"There are too many parameters to show all of them. Open the plugin window for the others.\"");
    w.line("fewer_presets: \"There are too many presets to show all of them. Open the plugin window for the others.\"");
    w.line("}");
    w.line("}");

    if tabs.len() > 1 {
        let ids: Vec<&str> = tabs.iter().map(|t| t.id.as_str()).collect();
        w.line(&format!("state page: [{}]", ids.join(", ")));
    }
    for t in tabs.iter().filter(|t| t.pages.len() > 1) {
        let ids: Vec<String> = (0..t.pages.len()).map(|i| format!("n{i}")).collect();
        w.line(&format!("state {}_page: [{}]", t.id, ids.join(", ")));
    }

    w.part("column {");
    w.line("gap: 10  padding: 12");
    w.part("row {");
    w.line("gap: 8  align: center");
    w.part("presets { save: true  grow: 1 }");
    w.part("button { label: @open_editor  run: open_editor() }");
    w.part("button { label: @audition  run: audition(60) }");
    w.line("}");
    w.part("canvas status { height: 28 }");
    if fewer_params {
        w.part("note @fewer_params { kind: info }");
    }
    if shown_presets.len() < presets.len() {
        w.part("note @fewer_presets { kind: info }");
    }

    match &tabs[..] {
        [] => w.part("note @no_params { kind: info }"),
        [only] => {
            w.part("group {");
            w.line(&format!("title: {}  gap: 8", only.title));
            w.content(only);
            w.line("}");
        }
        _ => {
            w.part("tabs $page {");
            for t in &tabs {
                w.line(&format!("{} {{", t.id));
                w.line(&format!("title: {}  gap: 8", t.title));
                w.content(t);
                w.line("}");
            }
            w.line("}");
        }
    }
    w.line("}");
    w.line("}");
    (w.out, w.parts)
}

/// What the `status` canvas says.
#[derive(Clone, Copy, Debug)]
pub struct StatusLine {
    /// The device of the screen is this computer.
    pub local: bool,
    pub editor_open: bool,
    pub english: bool,
    /// `0xRRGGBBAA`
    pub color: u32,
}

impl StatusLine {
    pub fn new(local: bool) -> Self {
        Self { local, editor_open: false, english: false, color: 0x2626_2bff }
    }

    /// Takes the language and the colors that the Host tells.
    pub fn follow(&mut self, events: &[Value]) {
        for e in events {
            if let Some(language) = e.get("language").text() {
                self.english = !language.starts_with("ja");
            }
            if let Some(color) = e.get("theme").get("text").int().and_then(|c| u32::try_from(c).ok()) {
                self.color = color;
            }
        }
    }

    pub fn text(&self) -> &'static str {
        match (self.local, self.editor_open, self.english) {
            (false, _, false) => "他のデバイスから接続中: この画面で音色を編集できます",
            (false, _, true) => "Connected from another device: edit the sound here",
            (true, true, false) => "プラグイン画面を表示中: 変更を自動で反映します",
            (true, true, true) => "Plugin window is open: changes are applied here",
            (true, false, false) => "プラグイン画面は閉じています",
            (true, false, true) => "Plugin window is closed",
        }
    }

    /// `UiOutputV1` with the drawing of the line. Another device never asks again, as it has no window to follow.
    pub fn output(&self, actions: Vec<Value>) -> Value {
        let next_timer_ms = match (self.local, self.editor_open) {
            (false, _) => Value::Null,
            (true, true) => Value::from(250u32),
            (true, false) => Value::from(1000u32),
        };
        let drawing = map! {
            "canvas" => "status",
            "cursor" => "default",
            "commands" => vec![
                Value::List(vec!["fill".into(), self.color.into()]),
                Value::List(vec!["text".into(), self.text().into(), 8.0.into(), 18.0.into(), 12.0.into(), 400u32.into(), "left".into()]),
            ],
            "regions" => Vec::<Value>::new(),
        };
        map! {
            "actions" => actions,
            "drawings" => vec![drawing],
            "next_timer_ms" => next_timer_ms,
        }
    }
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
                kind: ParamType::Enum { values: vec!["LP".into(), "HP".into()], default: "LP".into(), first: 0 },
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

    fn params(count: u32, unit: impl Fn(u32) -> u32, name: impl Fn(u32) -> String) -> Vec<ParamSpec> {
        (0..count)
            .map(|i| ParamSpec {
                id: i,
                path: format!("p_{i}"),
                name: name(i),
                unit_id: unit(i),
                kind: ParamType::Float { min: 0.0, max: 1.0, default: 0.5, log: false },
                unit: "norm".into(),
                read_only: false,
                hidden: false,
            })
            .collect()
    }

    fn presets(count: i32) -> Vec<PresetSpec> {
        (0..count).map(|id| PresetSpec { id, name: format!("Preset {id}") }).collect()
    }

    /// Counts the parts of a screen from its text, without what the writer counted.
    fn parts_in(ui: &str) -> usize {
        const PARTS: [&str; 12] = ["column", "row", "grid", "group", "tabs", "presets", "button", "canvas", "note", "knob", "toggle", "select"];
        ui.lines().filter(|l| PARTS.contains(&l.split_whitespace().next().unwrap_or("")) || l.trim_start().starts_with("value ")).count()
    }

    fn fits(ui: &str) {
        assert!(ui.len() <= MAX_UI_BYTES, "{} bytes", ui.len());
        assert!(parts_in(ui) <= MAX_UI_PARTS, "{} parts", parts_in(ui));
    }

    #[test]
    fn shows_everything_that_an_inspection_can_read() {
        let mut list = params(1024, |_| 0, |i| format!("Param {i}"));
        list.extend(params(2, |_| crate::presets::MIDI_UNIT_ID, |i| format!("MIDI {i}")).into_iter().map(|p| ParamSpec { id: p.id + 5000, path: format!("midi_{}", p.id), ..p }));
        let units = [UnitSpec { id: crate::presets::MIDI_UNIT_ID, parent_id: Some(0), name: "MIDI".into() }];
        let ui = generate_soraotoui(&meta(), &units, &list, &presets(768));
        fits(&ui);
        assert!(!ui.contains("note @"));
        assert!(list.iter().all(|p| ui.contains(&format!("knob {} ", p.path))));
        assert!((0..768).all(|i| ui.contains(&format!("load_preset({i})"))));
        assert!(ui.contains("state page: [p0, p1, factory]"));
        assert!(ui.contains("title: \"33–64 Param 32\"") && ui.contains("title: \"49–96 Preset 48\""));
    }

    #[test]
    fn many_pages_go_into_two_rows_of_tabs() {
        // Everything in one unit.
        let ui = generate_soraotoui(&meta(), &[], &params(600, |_| 0, |i| format!("Param {i}")), &[]);
        fits(&ui);
        assert!(ui.contains("state page: [p0, p1, p2, p3, p4, p5, p6, p7, p8, p9]") && ui.contains("state p0_page: [n0, n1]"));
        // Many small units.
        let units: Vec<UnitSpec> = (0..40).map(|i| UnitSpec { id: i + 1, parent_id: Some(0), name: format!("Unit {i}") }).collect();
        let ui = generate_soraotoui(&meta(), &units, &params(200, |i| i % 40 + 1, |i| format!("Param {i}")), &[]);
        fits(&ui);
        assert!(ui.contains("title: \"Unit 0 … Unit 3\"") && ui.contains("title: \"Unit 39\""));
        assert!((0..200).all(|i| ui.contains(&format!("knob p_{i} "))));
    }

    #[test]
    fn units_with_the_same_name_tell_their_parent() {
        let unit = |id, parent, name: &str| UnitSpec { id, parent_id: Some(parent), name: name.into() };
        let units = [unit(1, 0, "Osc 1"), unit(2, 0, "Osc 2"), unit(3, 1, "Filter"), unit(4, 2, "Filter")];
        let ui = generate_soraotoui(&meta(), &units, &params(2, |i| i + 3, |i| format!("Cutoff {i}")), &[]);
        assert!(ui.contains("title: \"Osc 1 / Filter\"") && ui.contains("title: \"Osc 2 / Filter\""));
    }

    #[test]
    fn shows_fewer_and_says_so_when_all_would_be_too_much() {
        let midi = ParamSpec { id: 9000, path: "midi_program".into(), ..params(1, |_| crate::presets::MIDI_UNIT_ID, |_| "Program".into()).remove(0) };
        // Too many, too many units, and too long names.
        for (count, units, name) in [(3000, 1, "Param".to_string()), (1024, 1024, "Param".into()), (1024, 1, "長".repeat(200))] {
            let mut list = params(count, |i| i % units, |i| format!("{name} {i}"));
            list[0].read_only = true;
            list.push(midi.clone());
            let ui = generate_soraotoui(&meta(), &[], &list, &presets(2000));
            fits(&ui);
            assert!(ui.contains("note @fewer_params") && ui.contains("note @fewer_presets"));
            assert!(ui.contains("knob midi_program ") && ui.contains("knob p_1 ") && !ui.contains("value p_0 "));
            assert!(ui.contains("load_preset(0)"));
        }
    }

    /// Writes screens for the checker of `soraoto_dsl`, into the folder that `SORAOTO_UI_OUT` names.
    #[test]
    #[ignore]
    fn writes_samples() {
        let out = std::path::PathBuf::from(std::env::var_os("SORAOTO_UI_OUT").unwrap());
        let units: Vec<UnitSpec> = (0..60).map(|i| UnitSpec { id: i + 1, parent_id: Some(0), name: format!("Unit {{{i}}} \"q\"") }).collect();
        for (name, count, of, sounds) in [("empty", 0, 1, 0), ("presets", 0, 1, 500), ("small", 8, 1, 0), ("flat", 1024, 1, 768), ("units", 1024, 8, 128), ("many", 1024, 60, 768), ("over", 3000, 60, 2000)] {
            let ui = generate_soraotoui(&meta(), &units, &params(count, |i| i % of + 1, |i| format!("Param {i}")), &presets(sounds));
            std::fs::write(out.join(format!("{name}.soraotoui")), ui).unwrap();
        }
    }

    #[test]
    fn the_status_line_follows_the_window_and_the_language() {
        let mut line = StatusLine::new(true);
        assert_eq!(line.output(Vec::new()).get("next_timer_ms").int(), Some(1000));
        line.follow(&[map! { "kind" => "open", "language" => "en", "theme" => map! { "text" => 0xffff_ffffu32 } }, map! { "kind" => "timer" }]);
        line.editor_open = true;
        assert_eq!((line.text(), line.color), ("Plugin window is open: changes are applied here", 0xffff_ffff));
        assert_eq!(line.output(Vec::new()).get("next_timer_ms").int(), Some(250));
        assert_eq!(StatusLine::new(false).output(Vec::new()).get("next_timer_ms"), &Value::Null);
    }
}
