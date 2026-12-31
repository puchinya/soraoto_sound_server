//! Tray-only resident server application powered by `elwindui`.
//!
//! Launches with zero windows and `ActivationPolicy::Accessory` (hidden from the macOS Dock),
//! presenting a status icon in the menu bar / system tray with both a left-click status popup
//! and a right-click native menu.

#![cfg_attr(all(target_os = "windows", not(debug_assertions), not(test)), windows_subsystem = "windows")]
#![allow(macro_expanded_macro_exports_accessed_by_absolute_paths)]

mod icon;
mod lang;
mod phone;
mod service;
mod system;

use elwindui::application::ActivationPolicy;
use elwindui::core::graphics::{Brush, Color, FontWeight, IconSource, SystemIcon, TextWrapping};
use elwindui::core::layout::{GridLength, HorizontalAlignment, VerticalAlignment};
use elwindui::core::reactive::Subscription;
use elwindui::core::theme::BrushStyle;
use elwindui::core::ui::{TrayIconExt, WindowExt, WindowLifecycleHost};
use icon::TrayVisualState;
use lang::msg;
use server::{Options, config::Language};
use service::{Command, ServerPhase, UiSnapshot};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use tokio::sync::{mpsc, oneshot};

struct TrayRuntime {
    options: Options,
    commands: mpsc::UnboundedSender<Command>,
    home: PathBuf,
    quitting: bool,
    approval_window: Option<(String, Rc<ApprovalWindow>)>,
    license_window: Option<Rc<LicenseWindow>>,
    help_window: Option<Rc<HelpWindow>>,
    phones: Rc<phone::PhoneViewModel>,
    phone_window: Option<Rc<phone::PhoneWindow>>,
    _subscriptions: Vec<Subscription>,
}

thread_local! {
    static RUNTIME: RefCell<Option<TrayRuntime>> = const { RefCell::new(None) };
    static SYNCING_SWITCHES: Cell<bool> = const { Cell::new(false) };
}

fn with_runtime<T>(f: impl FnOnce(&mut TrayRuntime) -> Option<T>) -> Option<T> {
    RUNTIME.with(|rt| rt.borrow_mut().as_mut().and_then(f))
}

fn show_phones() {
    if let Some(vm) = with_runtime(|r| Some(r.phones.clone())) {
        phone::show(&vm);
    }
}

fn with_switch_sync_guard(f: impl FnOnce()) {
    let prev = SYNCING_SWITCHES.replace(true);
    f();
    SYNCING_SWITCHES.set(prev);
}

fn is_syncing_switches() -> bool {
    SYNCING_SWITCHES.get()
}

fn send_command(cmd: Command) {
    RUNTIME.with(|rt| {
        if let Some(rt) = rt.borrow().as_ref() {
            let _ = rt.commands.send(cmd);
        }
    });
}

fn current_home() -> PathBuf {
    RUNTIME.with(|rt| {
        rt.borrow()
            .as_ref()
            .map(|r| r.home.clone())
            .unwrap_or_else(|| PathBuf::from("~/.soraoto_sound_server"))
    })
}

fn update_runtime_home(home: &PathBuf) {
    RUNTIME.with(|rt| {
        if let Some(rt) = rt.borrow_mut().as_mut() {
            rt.home = home.clone();
        }
    });
}

fn current_options() -> Options {
    RUNTIME.with(|rt| rt.borrow().as_ref().map(|r| r.options.clone()).unwrap_or_default())
}

fn status_dot_brush(visual: TrayVisualState) -> BrushStyle {
    let color = match visual {
        TrayVisualState::Starting => Color::rgb(130, 140, 155),
        TrayVisualState::RunningIdle => Color::rgb(46, 175, 120),
        TrayVisualState::RunningConnected => Color::rgb(37, 132, 245),
        TrayVisualState::WaitingApproval => Color::rgb(240, 150, 20),
        TrayVisualState::Stopped => Color::rgb(142, 142, 147),
        TrayVisualState::Error => Color::rgb(235, 68, 68),
    };
    BrushStyle::Value(Brush::Solid(color))
}

fn plugin_dot_brush(state: &str) -> BrushStyle {
    let color = match state {
        "running" => Color::rgb(37, 132, 245),
        "ready" => Color::rgb(46, 175, 120),
        "stopped" => Color::rgb(142, 142, 147),
        "broken" => Color::rgb(235, 68, 68),
        _ => Color::rgb(142, 142, 147),
    };
    BrushStyle::Value(Brush::Solid(color))
}

fn plugin_state_label(state: &str) -> String {
    match state {
        "running" => msg!("state-running"),
        "ready" => msg!("state-ready"),
        "stopped" => msg!("state-stopped"),
        "broken" => msg!("state-broken"),
        _ => msg!("state-unknown"),
    }
}

fn format_plugin_title(name: &str, version: &str) -> String {
    if version.is_empty() {
        name.to_string()
    } else {
        format!("{name} {version}")
    }
}

fn format_plugin_detail(state: &str, reason: &str) -> String {
    let label = plugin_state_label(state);
    if reason.is_empty() {
        label.to_string()
    } else {
        format!("{label} — {reason}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginKind {
    Builtin,
    Au,
    Vst3,
}

impl PluginKind {
    fn from_id(id: Option<&str>) -> Self {
        match id {
            Some(s) if s.starts_with("vst.") => Self::Vst3,
            Some(s) if s.starts_with("au.") => Self::Au,
            _ => Self::Builtin,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Builtin => msg!("builtin"),
            Self::Au => "AU".into(),
            Self::Vst3 => "VST3".into(),
        }
    }

    fn sort_rank(self) -> u8 {
        match self {
            Self::Builtin => 0,
            Self::Au => 1,
            Self::Vst3 => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PluginFilter {
    #[default]
    All,
    Running,
    Builtin,
    Vst3,
    Au,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PluginCatalog(Vec<server::PluginInfo>);

const COLLAPSED_PLUGIN_LIMIT: usize = 12;
const EXPANDED_PLUGIN_LIMIT: usize = 60;

fn plugin_state_rank(state: &str) -> u8 {
    match state {
        "running" => 0,
        "broken" => 1,
        "ready" => 2,
        "stopped" => 3,
        _ => 4,
    }
}

fn format_plugin_row_detail(kind: PluginKind, state: &str, reason: &str, show_kind_prefix: bool) -> String {
    let base = format_plugin_detail(state, reason);
    if show_kind_prefix {
        format!("{} · {base}", kind.label())
    } else {
        base
    }
}

fn count_plugins(all: &[server::PluginInfo]) -> (usize, usize, usize, usize, usize) {
    let mut builtin = 0;
    let mut au = 0;
    let mut vst3 = 0;
    let mut running = 0;
    for p in all {
        match PluginKind::from_id(p.id.as_deref()) {
            PluginKind::Builtin => builtin += 1,
            PluginKind::Au => au += 1,
            PluginKind::Vst3 => vst3 += 1,
        }
        if p.state == "running" || p.state == "broken" {
            running += 1;
        }
    }
    (all.len(), builtin, au, vst3, running)
}

fn format_plugin_summary(all: &[server::PluginInfo]) -> String {
    let (total, builtin, au, vst3, _) = count_plugins(all);
    if total == 0 {
        return msg!("none-count");
    }
    let active = all.iter().filter(|p| p.state == "running").count();
    if au == 0 && vst3 == 0 {
        return if active > 0 {
            msg!("total-running", total: total, active: active)
        } else {
            msg!("total", total: total)
        };
    }
    let mut parts = Vec::new();
    if builtin > 0 {
        parts.push(msg!("builtin-count", builtin: builtin));
    }
    if au > 0 {
        parts.push(format!("AU {au}"));
    }
    if vst3 > 0 {
        parts.push(format!("VST3 {vst3}"));
    }
    let breakdown = parts.join(" / ");
    if active > 0 {
        msg!("breakdown-running", total: total, breakdown: breakdown, active: active)
    } else {
        msg!("breakdown", total: total, breakdown: breakdown)
    }
}

fn format_choice(active: bool, label: &str) -> String {
    if active { format!("● {label}") } else { label.to_string() }
}

fn format_filter_button(active: bool, label: &str, count: usize) -> String {
    if active {
        format!("● {label} ({count})")
    } else {
        format!("{label} ({count})")
    }
}

fn filter_and_sort_plugins<'a>(
    all: &'a [server::PluginInfo],
    filter: PluginFilter,
    query: &str,
) -> Vec<&'a server::PluginInfo> {
    let q = query.trim().to_lowercase();
    let mut list: Vec<&server::PluginInfo> = all
        .iter()
        .filter(|p| {
            let kind = PluginKind::from_id(p.id.as_deref());
            let kind_ok = match filter {
                PluginFilter::All => true,
                PluginFilter::Running => p.state == "running" || p.state == "broken",
                PluginFilter::Builtin => kind == PluginKind::Builtin,
                PluginFilter::Vst3 => kind == PluginKind::Vst3,
                PluginFilter::Au => kind == PluginKind::Au,
            };
            if !kind_ok {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            p.name.to_lowercase().contains(&q)
                || p.id.as_deref().is_some_and(|id| id.to_lowercase().contains(&q))
                || kind.label().to_lowercase().contains(&q)
                || plugin_state_label(&p.state).to_lowercase().contains(&q)
        })
        .collect();

    list.sort_by(|a, b| {
        plugin_state_rank(&a.state)
            .cmp(&plugin_state_rank(&b.state))
            .then_with(|| PluginKind::from_id(a.id.as_deref()).sort_rank().cmp(&PluginKind::from_id(b.id.as_deref()).sort_rank()))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    list
}

fn format_home_display(home: &std::path::Path) -> String {
    match std::env::home_dir().and_then(|h| home.strip_prefix(h).ok().map(|p| p.to_path_buf())) {
        Some(p) if cfg!(windows) => format!("%USERPROFILE%\\{}", p.display()),
        Some(p) => format!("~/{}", p.display()),
        None => home.display().to_string(),
    }
}

fn parse_port_input(raw: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    match trimmed.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(msg!("port-range")),
    }
}

fn parse_sound_memory(raw: &str, most: u64) -> Result<u64, String> {
    let least = server::config::LEAST_MEMORY;
    raw.trim().parse().ok().filter(|mb| (least..=most).contains(mb)).ok_or_else(|| msg!("memory-range", least: least, most: most))
}

fn devices_line(devices: usize) -> String {
    msg!("devices-count", devices: devices)
}

fn sound_memory_line(most: u64) -> String {
    msg!("memory-note", least: server::config::LEAST_MEMORY, most: most)
}

fn format_connections(connections: &[String]) -> String {
    if connections.is_empty() {
        return msg!("connected-none");
    }
    let mut unique: Vec<&str> = Vec::new();
    for origin in connections {
        if !unique.contains(&origin.as_str()) {
            unique.push(origin.as_str());
        }
    }
    msg!("connected-list", count: connections.len(), sites: unique.join(", "))
}

#[elwindui::viewmodel]
mod plugin_item_view_model {
    use super::{BrushStyle, Command, plugin_dot_brush, send_command};

    struct PluginItemViewModel {
        #[observable(default = String::new())]
        plugin_id: String,

        #[observable(default = String::new())]
        title: String,

        #[observable(default = String::new())]
        detail: String,

        #[observable(default = plugin_dot_brush("ready"))]
        dot_brush: BrushStyle,

        #[observable(default = false)]
        can_restart: bool,
    }

    impl PluginItemViewModel {
        fn restart(&self) {
            if !plugin_id.is_empty() {
                send_command(Command::RestartPlugin(plugin_id.clone()));
            }
        }
    }
}

#[elwindui::viewmodel]
mod site_item_view_model {
    use super::{Command, send_command};

    struct SiteItemViewModel {
        #[observable(default = String::new())]
        origin: String,
    }

    impl SiteItemViewModel {
        fn revoke(&self) {
            if !origin.is_empty() {
                send_command(Command::RevokeSite(origin.clone()));
            }
        }
    }
}

#[elwindui::viewmodel]
mod tray_view_model {
    use super::{
        Brush, BrushStyle, COLLAPSED_PLUGIN_LIMIT, Color, Command, EXPANDED_PLUGIN_LIMIT,
        IconSource, PluginCatalog, PluginFilter, PluginItemViewModel, PluginKind, ServerPhase,
        SiteItemViewModel, TrayVisualState, UiSnapshot, close_approval_window, count_plugins,
        current_home, current_options, filter_and_sort_plugins, format_connections,
        format_filter_button, format_home_display, format_plugin_row_detail, format_plugin_summary,
        devices_line, format_plugin_title, icon, parse_port_input, parse_sound_memory, sound_memory_line, plugin_dot_brush, Language, format_choice, front_approval_window, msg, show_help, request_quit, send_command,
        show_licenses, show_phones, status_dot_brush, system, update_runtime_home,
        with_switch_sync_guard,
    };

    struct TrayViewModel {
        #[observable(default = Some(icon::tray_icon(TrayVisualState::Starting)))]
        tray_icon: Option<IconSource>,

        #[observable(default = status_dot_brush(TrayVisualState::Starting))]
        status_dot: BrushStyle,

        #[observable(default = msg!("tip-starting"))]
        tooltip_text: String,

        #[observable(default = msg!("starting"))]
        status_badge: String,

        #[observable(default = msg!("starting"))]
        status_line: String,

        #[observable(default = String::from("ws://127.0.0.1:47810/v1"))]
        endpoint_text: String,

        #[observable(default = msg!("connected-none"))]
        connection_line: String,

        #[observable(default = false)]
        is_running: bool,

        #[observable(default = false)]
        server_switch_on: bool,

        #[observable(default = false)]
        has_error: bool,

        #[observable(default = String::new())]
        error_text: String,

        #[observable(default = false)]
        has_waiting: bool,

        #[observable(default = String::new())]
        waiting_origin: String,

        #[observable(default = String::new())]
        waiting_code: String,

        #[observable(default = Vec::new())]
        plugins: Vec<PluginItemViewModel>,

        #[observable(default = None)]
        all_plugins: Option<PluginCatalog>,

        #[observable(default = msg!("none-count"))]
        plugin_summary: String,

        #[observable(default = false)]
        show_plugin_controls: bool,

        #[observable(default = String::new())]
        plugin_search: String,

        #[observable(default = PluginFilter::All)]
        plugin_filter: PluginFilter,

        #[observable(default = false)]
        plugins_expanded: bool,

        #[observable(default = false)]
        has_more_plugins: bool,

        #[observable(default = String::new())]
        more_plugins_label: String,

        #[observable(default = msg!("no-plugins"))]
        plugin_empty_message: String,

        #[observable(default = msg!("filter-all-zero"))]
        filter_all_label: String,

        #[observable(default = msg!("filter-running-zero"))]
        filter_running_label: String,

        #[observable(default = msg!("filter-builtin-zero"))]
        filter_builtin_label: String,

        #[observable(default = String::from("VST3 (0)"))]
        filter_vst3_label: String,

        #[observable(default = String::from("AU (0)"))]
        filter_au_label: String,

        #[observable(default = false)]
        show_filter_vst3: bool,

        #[observable(default = false)]
        show_filter_au: bool,

        #[observable(default = false)]
        has_plugins: bool,

        #[observable(default = Vec::new())]
        sites: Vec<SiteItemViewModel>,

        #[observable(default = false)]
        has_sites: bool,

        #[observable(default = String::new())]
        phone_line: String,

        #[observable(default = 0usize)]
        selected_tab: usize,

        #[observable(default = server::config::PORT.to_string())]
        port_input: String,

        #[observable(default = 0u16)]
        synced_port: u16,

        #[observable(default = 2usize)]
        devices: usize,

        // What the user types, and what the server has: MB for each device, and the most of it.
        #[observable(default = String::from("500"))]
        sound_memory_input: String,

        #[observable(default = (500u64, 500u64))]
        sound_memory: (u64, u64),

        #[computed(expr = devices_line(devices))]
        devices_text: String,

        #[computed(expr = sound_memory_line(sound_memory.1))]
        sound_memory_hint: String,

        #[observable(default = String::from("~/.soraoto_sound_server"))]
        home_display: String,

        #[observable(default = system::is_login_item_enabled())]
        login_item_enabled: bool,

        #[observable(default = false)]
        keep_awake: bool,

        #[observable(default = false)]
        development: bool,

        #[observable(default = String::new())]
        language_auto_label: String,

        #[observable(default = String::new())]
        language_ja_label: String,

        #[observable(default = String::new())]
        language_en_label: String,

        #[observable(default = true)]
        websocket_on: bool,

        #[observable(default = false)]
        webrtc_on: bool,

        #[computed(expr = is_running && websocket_on)]
        can_copy: bool,

        #[observable(default = false)]
        vst3_enabled: bool,

        #[observable(default = false)]
        au_enabled: bool,

        #[observable(default = cfg!(target_os = "macos"))]
        supports_au: bool,

        #[observable(default = msg!("right-click"))]
        footer_message: String,

        #[computed(expr = if is_running {
            msg!("server-stop")
        } else {
            msg!("server-start")
        })]
        start_stop_label: String,

        #[computed(expr = if login_item_enabled {
            msg!("login-on")
        } else {
            msg!("login")
        })]
        login_item_label: String,

        #[computed(expr = if keep_awake {
            msg!("awake-on")
        } else {
            msg!("awake")
        })]
        keep_awake_label: String,

        #[computed(expr = format!("v{}", server::VERSION))]
        version_label: String,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(128, 128, 128, 48))))]
        divider_brush: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(128, 128, 128, 20))))]
        surface_fill: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(128, 128, 128, 56))))]
        surface_border: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(245, 158, 11, 32))))]
        waiting_bg: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(245, 158, 11, 140))))]
        waiting_border: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgb(217, 119, 6))))]
        waiting_accent: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgb(220, 38, 38))))]
        error_brush: BrushStyle,
    }

    impl TrayViewModel {
        fn apply_snapshot(&self, snap: UiSnapshot) {
            update_runtime_home(&snap.home);
            home_display = format_home_display(&snap.home);
            if let Some(port) = snap.port
                && port != synced_port
            {
                synced_port = port;
                port_input = port.to_string();
            }
            devices = snap.devices;
            if snap.sound_memory != sound_memory {
                sound_memory = snap.sound_memory;
                sound_memory_input = snap.sound_memory.0.to_string();
            }

            let (visual, running, badge, status, endpoint, err_flag, err_msg, tooltip) = match &snap.phase {
                ServerPhase::Starting => (
                    TrayVisualState::Starting,
                    false,
                    msg!("starting"),
                    msg!("starting"),
                    msg!("preparing"),
                    false,
                    String::new(),
                    msg!("tip-starting"),
                ),
                ServerPhase::Running => {
                    let port = snap.port.unwrap_or(server::config::PORT);
                    let ws_url = format!("ws://127.0.0.1:{port}/v1");
                    let visual = if snap.waiting.is_some() {
                        TrayVisualState::WaitingApproval
                    } else if !snap.connections.is_empty() {
                        TrayVisualState::RunningConnected
                    } else {
                        TrayVisualState::RunningIdle
                    };
                    let badge = if snap.waiting.is_some() {
                        msg!("badge-waiting")
                    } else if !snap.connections.is_empty() {
                        msg!("badge-connected")
                    } else {
                        msg!("state-running")
                    };
                    let tip = if let Some(w) = &snap.waiting {
                        msg!("tip-waiting", port: port, site: w.origin, code: w.code)
                    } else if !snap.connections.is_empty() {
                        msg!("tip-connected", port: port, count: snap.connections.len())
                    } else {
                        format!("SoraotoSoundServer ({ws_url})")
                    };
                    (
                        visual,
                        true,
                        badge,
                        msg!("status-running", ws_url: ws_url),
                        ws_url,
                        false,
                        String::new(),
                        tip,
                    )
                }
                ServerPhase::Stopped => (
                    TrayVisualState::Stopped,
                    false,
                    msg!("state-stopped"),
                    msg!("status-stopped"),
                    msg!("server-is-stopped"),
                    false,
                    String::new(),
                    msg!("tip-stopped"),
                ),
                ServerPhase::Error(msg) => (
                    TrayVisualState::Error,
                    false,
                    msg!("start-error"),
                    msg!("status-start-error"),
                    msg!("listen-failed"),
                    true,
                    msg.clone(),
                    msg!("tip-error", msg: msg),
                ),
            };

            tray_icon = Some(icon::tray_icon(visual));
            status_dot = status_dot_brush(visual);
            tooltip_text = tooltip;
            status_badge = badge;
            status_line = status;
            language_auto_label = format_choice(snap.language == Language::Auto, &msg!("language-auto"));
            language_ja_label = format_choice(snap.language == Language::Ja, "日本語");
            language_en_label = format_choice(snap.language == Language::En, "English");
            endpoint_text = if running && !snap.websocket { msg!("off") } else { endpoint };
            connection_line = format_connections(&snap.connections);
            is_running = running;
            with_switch_sync_guard(|| {
                server_switch_on = running;
            });
            with_switch_sync_guard(|| {
                keep_awake = snap.keep_awake;
                development = snap.development;
                websocket_on = snap.websocket;
                webrtc_on = snap.webrtc;
                vst3_enabled = snap.vst3;
                au_enabled = snap.au;
            });
            if let Some(reason) = &snap.awake_error {
                footer_message = msg!("awake-failed", reason: reason);
            }
            if let Some(reason) = &snap.setting_error {
                footer_message = msg!("save-failed", reason: reason);
            }
            phone_line = crate::phone::summary(&snap.link, snap.webrtc);
            has_error = err_flag;
            error_text = err_msg;

            if let Some(w) = snap.waiting {
                has_waiting = true;
                waiting_origin = w.origin;
                waiting_code = w.code;
            } else {
                has_waiting = false;
                waiting_origin = String::new();
                waiting_code = String::new();
            }

            all_plugins = Some(PluginCatalog(snap.plugins));
            self.refresh_plugin_list();

            // Reconcile allowed sites in place.
            let existing_sites = sites.clone();
            for (i, s) in snap.sites.iter().enumerate() {
                let item = if i < existing_sites.len() {
                    existing_sites[i].clone()
                } else {
                    let created = SiteItemViewModel::new();
                    sites.push(created.clone());
                    created
                };
                item.set_origin(s.origin.clone());
            }
            while sites.len() > snap.sites.len() {
                let last = sites.len() - 1;
                sites.remove(last);
            }
            has_sites = !sites.is_empty();
        }

        fn apply_server_switch(&self) {
            let want_running = server_switch_on;
            if want_running == is_running {
                return;
            }
            if want_running {
                send_command(Command::Start);
                footer_message = msg!("did-start");
            } else {
                send_command(Command::Stop);
                footer_message = msg!("did-stop");
            }
        }

        fn toggle_running(&self) {
            if is_running {
                send_command(Command::Stop);
                footer_message = msg!("did-stop");
            } else {
                send_command(Command::Start);
                footer_message = msg!("did-start");
            }
        }

        fn restart_server(&self) {
            send_command(Command::Restart);
            footer_message = msg!("did-restart");
        }

        fn copy_endpoint(&self) {
            if !is_running {
                footer_message = msg!("not-running");
                return;
            }
            if !websocket_on {
                footer_message = msg!("websocket-is-off");
                return;
            }
            let current = endpoint_text.clone();
            match system::copy_to_clipboard(&current) {
                Ok(()) => {
                    footer_message = msg!("copied", text: current);
                }
                Err(e) => {
                    footer_message = msg!("copy-failed", reason: e);
                }
            }
        }

        fn allow_waiting(&self) {
            close_approval_window(false);
            send_command(Command::AnswerWaiting(true));
            footer_message = msg!("site-allowed");
        }

        fn refuse_waiting(&self) {
            close_approval_window(false);
            send_command(Command::AnswerWaiting(false));
            footer_message = msg!("site-refused");
        }

        fn open_approval(&self) {
            front_approval_window(None);
        }

        fn rescan_plugins(&self) {
            send_command(Command::Rescan);
            footer_message = msg!("rescanned");
        }

        fn refresh_plugin_list(&self) {
            let catalog = all_plugins.clone().unwrap_or_default();
            let all = &catalog.0;
            let (total, builtin, au, vst3, running) = count_plugins(all);
            let current_filter = plugin_filter;
            let query = plugin_search.clone();
            let expanded = plugins_expanded;
            let has_external = au > 0 || vst3 > 0;

            plugin_summary = format_plugin_summary(all);
            show_plugin_controls = total > 3 || vst3_enabled || au_enabled;
            show_filter_vst3 = vst3_enabled || vst3 > 0;
            show_filter_au = supports_au && (au_enabled || au > 0);

            filter_all_label = format_filter_button(current_filter == PluginFilter::All, &msg!("filter-all"), total);
            filter_running_label = format_filter_button(current_filter == PluginFilter::Running, &msg!("state-running"), running);
            filter_builtin_label = format_filter_button(current_filter == PluginFilter::Builtin, &msg!("builtin"), builtin);
            filter_vst3_label = format_filter_button(current_filter == PluginFilter::Vst3, "VST3", vst3);
            filter_au_label = format_filter_button(current_filter == PluginFilter::Au, "AU", au);

            let filtered = filter_and_sort_plugins(all, current_filter, &query);
            let limit = if expanded { EXPANDED_PLUGIN_LIMIT } else { COLLAPSED_PLUGIN_LIMIT };
            let visible_len = filtered.len().min(limit);

            let existing_plugins = plugins.clone();
            for (i, p) in filtered.iter().take(visible_len).enumerate() {
                let item = if i < existing_plugins.len() {
                    existing_plugins[i].clone()
                } else {
                    let created = PluginItemViewModel::new();
                    plugins.push(created.clone());
                    created
                };
                let kind = PluginKind::from_id(p.id.as_deref());
                item.set_plugin_id(p.id.clone().unwrap_or_default());
                item.set_title(format_plugin_title(&p.name, &p.version));
                item.set_detail(format_plugin_row_detail(kind, &p.state, &p.reason, has_external));
                item.set_dot_brush(plugin_dot_brush(&p.state));
                item.set_can_restart(p.id.is_some());
            }
            while plugins.len() > visible_len {
                let last = plugins.len() - 1;
                plugins.remove(last);
            }
            has_plugins = visible_len > 0;
            plugin_empty_message = if total == 0 {
                msg!("no-plugins")
            } else {
                msg!("no-match")
            };

            if filtered.len() > COLLAPSED_PLUGIN_LIMIT {
                has_more_plugins = true;
                if expanded {
                    if filtered.len() > EXPANDED_PLUGIN_LIMIT {
                        more_plugins_label = msg!("fold-most", most: EXPANDED_PLUGIN_LIMIT, count: filtered.len());
                    } else {
                        more_plugins_label = msg!("fold");
                    }
                } else {
                    more_plugins_label = msg!("show-more", count: filtered.len() - visible_len);
                }
            } else {
                has_more_plugins = false;
                more_plugins_label = String::new();
            }
        }

        fn select_filter_all(&self) {
            plugin_filter = PluginFilter::All;
            plugins_expanded = false;
            self.refresh_plugin_list();
        }

        fn select_filter_running(&self) {
            plugin_filter = PluginFilter::Running;
            plugins_expanded = false;
            self.refresh_plugin_list();
        }

        fn select_filter_builtin(&self) {
            plugin_filter = PluginFilter::Builtin;
            plugins_expanded = false;
            self.refresh_plugin_list();
        }

        fn select_filter_vst3(&self) {
            plugin_filter = PluginFilter::Vst3;
            plugins_expanded = false;
            self.refresh_plugin_list();
        }

        fn select_filter_au(&self) {
            plugin_filter = PluginFilter::Au;
            plugins_expanded = false;
            self.refresh_plugin_list();
        }

        fn toggle_plugins_expanded(&self) {
            plugins_expanded = !plugins_expanded;
            self.refresh_plugin_list();
        }

        fn open_data_folder(&self) {
            let home = current_home();
            if let Err(e) = system::open_path(&home) {
                footer_message = msg!("folder-failed", reason: e);
            }
        }

        fn open_config_file(&self) {
            let config = current_home().join("config.yaml");
            if let Err(e) = system::open_path(&config) {
                footer_message = msg!("config-failed", reason: e);
            }
        }

        fn apply_port(&self) {
            let port = match parse_port_input(&port_input) {
                Ok(port) => port,
                Err(msg) => {
                    footer_message = msg.to_string();
                    return;
                }
            };
            port_input = port.to_string();
            if is_running && synced_port == port {
                footer_message = msg!("port-same", port: port);
                return;
            }
            send_command(Command::ChangePort(port));
            footer_message = if is_running {
                msg!("port-restart", port: port)
            } else {
                msg!("port-changed", port: port)
            };
        }

        fn fewer_devices(&self) {
            self.change_devices(devices.saturating_sub(1));
        }

        fn more_devices(&self) {
            self.change_devices(devices + 1);
        }

        fn change_devices(&self, to: usize) {
            if !(1..=server::config::MOST_DEVICES).contains(&to) {
                return;
            }
            devices = to;
            send_command(Command::Devices(to));
            footer_message = msg!("devices-changed", to: to);
        }

        fn apply_sound_memory(&self) {
            match parse_sound_memory(&sound_memory_input, sound_memory.1) {
                Ok(mb) => {
                    sound_memory_input = mb.to_string();
                    send_command(Command::SoundMemory(mb));
                    footer_message = msg!("memory-changed", mb: mb);
                }
                Err(msg) => footer_message = msg,
            }
        }

        fn apply_login_item_switch(&self) {
            let want_enabled = login_item_enabled;
            let options = current_options();
            match system::set_login_item_enabled(want_enabled, &options) {
                Ok(()) => {
                    footer_message = if want_enabled {
                        msg!("login-enabled")
                    } else {
                        msg!("login-disabled")
                    };
                }
                Err(e) => {
                    with_switch_sync_guard(|| {
                        login_item_enabled = !want_enabled;
                    });
                    footer_message = msg!("login-failed", reason: e);
                }
            }
        }

        fn toggle_login_item(&self) {
            let next = !login_item_enabled;
            let options = current_options();
            match system::set_login_item_enabled(next, &options) {
                Ok(()) => {
                    with_switch_sync_guard(|| {
                        login_item_enabled = next;
                    });
                    footer_message = if next {
                        msg!("login-enabled")
                    } else {
                        msg!("login-disabled")
                    };
                }
                Err(e) => {
                    footer_message = msg!("login-failed", reason: e);
                }
            }
        }

        fn apply_keep_awake_switch(&self) {
            let on = keep_awake;
            send_command(Command::KeepAwake(on));
            footer_message = if on {
                msg!("awake-enabled")
            } else {
                msg!("awake-disabled")
            };
        }

        fn apply_development_switch(&self) {
            let on = development;
            send_command(Command::Development(on));
            footer_message = if on {
                msg!("development-on")
            } else {
                msg!("development-off")
            };
        }

        fn language_auto(&self) {
            self.set_language(Language::Auto);
        }
        fn language_ja(&self) {
            self.set_language(Language::Ja);
        }
        fn language_en(&self) {
            self.set_language(Language::En);
        }
        // What is on the screen already keeps its language, so it changes with the next start.
        fn set_language(&self, language: Language) {
            send_command(Command::Language(language));
            footer_message = msg!("language-changed");
        }

        fn open_help(&self) {
            show_help();
        }

        fn apply_websocket_switch(&self) {
            let on = websocket_on;
            send_command(Command::WebSocket(on));
            footer_message = if on {
                msg!("websocket-enabled")
            } else {
                msg!("websocket-disabled")
            };
        }

        fn apply_webrtc_switch(&self) {
            let on = webrtc_on;
            send_command(Command::WebRtc(on));
            footer_message = if on {
                msg!("webrtc-enabled")
            } else {
                msg!("webrtc-disabled")
            };
        }

        fn toggle_keep_awake(&self) {
            keep_awake = !keep_awake;
        }

        fn apply_vst3_switch(&self) {
            let on = vst3_enabled;
            send_command(Command::SetVst3(on));
            footer_message = if on {
                msg!("vst3-enabled")
            } else {
                msg!("vst3-disabled")
            };
        }

        fn apply_au_switch(&self) {
            let on = au_enabled;
            send_command(Command::SetAu(on));
            footer_message = if on {
                msg!("au-enabled")
            } else {
                msg!("au-disabled")
            };
        }

        fn open_phones(&self) {
            show_phones();
        }

        fn open_licenses(&self) {
            show_licenses();
        }

        fn quit(&self) {
            request_quit();
        }
    }
}

/// Only while no window is open.
fn hide_from_dock() {
    let open = RUNTIME.with(|rt| rt.borrow().as_ref().is_some_and(|r| r.approval_window.is_some() || r.license_window.is_some() || r.help_window.is_some() || r.phone_window.is_some()));
    if !open {
        elwindui::application::set_activation_policy(ActivationPolicy::Accessory);
    }
}

fn close_approval_window(refuse_if_open: bool) {
    let existing = RUNTIME.with(|rt| {
        rt.borrow_mut()
            .as_mut()
            .and_then(|r| r.approval_window.take())
    });
    if let Some((_, window)) = existing {
        if refuse_if_open {
            send_command(Command::AnswerWaiting(false));
        }
        window.close();
        hide_from_dock();
    }
}

fn request_quit() {
    close_approval_window(true);
    let tx = RUNTIME.with(|rt| {
        let mut guard = rt.borrow_mut();
        let Some(rt) = guard.as_mut() else {
            return None;
        };
        if rt.quitting {
            return None;
        }
        rt.quitting = true;
        Some(rt.commands.clone())
    });

    let Some(tx) = tx else {
        elwindui::application::exit();
        return;
    };

    let (done_tx, done_rx) = oneshot::channel();
    if tx.send(Command::Shutdown(done_tx)).is_err() {
        elwindui::application::exit();
        return;
    }

    elwindui::core::task::spawn_local(async move {
        let _ = done_rx.await;
        elwindui::application::exit();
    });
}

#[elwindui::component(inherits Grid)]
struct PluginRow {
    #[bindable]
    item: Rc<PluginItemViewModel>,

    body: view! {
        columns: vec![GridLength::Auto, GridLength::Star(1.0), GridLength::Auto]
        column_spacing: 8.0

        Ellipse {
            Grid::column: 0
            width: 8.0
            height: 8.0
            vertical_alignment: VerticalAlignment::Center
            fill: item.dot_brush
        }

        VerticalLayout {
            Grid::column: 1
            spacing: 2.0
            vertical_alignment: VerticalAlignment::Center

            TextBlock {
                text: item.title
                font_size: 13.0
                font_weight: FontWeight::MEDIUM
                text_wrapping: TextWrapping::Wrap
            }
            TextBlock {
                text: item.detail
                font_size: 11.0
                opacity: 0.65
                text_wrapping: TextWrapping::Wrap
            }
        }

        if item.can_restart {
            Button {
                Grid::column: 2
                vertical_alignment: VerticalAlignment::Center
                text: t!("restart")
                on_click: item.restart
            }
        }
    },
}

#[elwindui::component]
impl PluginRow {}

#[elwindui::component(inherits Grid)]
struct SiteRow {
    #[bindable]
    item: Rc<SiteItemViewModel>,

    body: view! {
        columns: vec![GridLength::Star(1.0), GridLength::Auto]
        column_spacing: 8.0

        TextBlock {
            Grid::column: 0
            vertical_alignment: VerticalAlignment::Center
            text: item.origin
            font_size: 12.0
            text_wrapping: TextWrapping::Wrap
        }

        Button {
            Grid::column: 1
            vertical_alignment: VerticalAlignment::Center
            text: t!("revoke")
            role: elwindui::core::ui::ButtonRole::Destructive
            on_click: item.revoke
        }
    },
}

#[elwindui::component]
impl SiteRow {}

fn on_approval_window_unmount() {
    let was_still_pending = RUNTIME.with(|rt| {
        let mut guard = rt.borrow_mut();
        guard.as_mut().and_then(|r| r.approval_window.take()).is_some()
    });
    if was_still_pending {
        send_command(Command::AnswerWaiting(false));
    }
    hide_from_dock();
}

#[elwindui::component(inherits Window)]
struct ApprovalWindow {
    #[bindable]
    vm: Rc<TrayViewModel>,

    body: view! {
        on_unmount: { on_approval_window_unmount(); }

        title: t!("title-allow")
        always_on_top: true
        width: 440.0
        height: 296.0
        content: Grid {
            margin: 18.0
            rows: vec![
                GridLength::Auto,
                GridLength::Star(1.0),
                GridLength::Auto,
                GridLength::Auto,
            ]
            columns: vec![GridLength::Star(1.0)]
            row_spacing: 12.0

            TextBlock {
                Grid::row: 0
                text: t!("allow-question")
                font_size: 16.0
                font_weight: FontWeight::BOLD
            }

            Grid {
                Grid::row: 1
                columns: vec![GridLength::Star(1.0)]
                vertical_alignment: VerticalAlignment::Top

                Rectangle {
                    fill: vm.surface_fill
                    stroke: vm.surface_border
                    stroke_width: 1.0
                    corner_radius: 8.0
                }
                VerticalLayout {
                    margin: 12.0
                    spacing: 6.0

                    TextBlock {
                        text: vm.waiting_origin
                        font_size: 13.0
                        font_weight: FontWeight::SEMI_BOLD
                        text_wrapping: TextWrapping::Wrap
                    }
                    TextBlock {
                        text: t!("allow-text")
                        font_size: 11.5
                        opacity: 0.75
                        text_wrapping: TextWrapping::Wrap
                    }
                    TextBlock {
                        text: t!("allow-compare")
                        font_size: 11.5
                        opacity: 0.75
                        text_wrapping: TextWrapping::Wrap
                    }
                }
            }

            Grid {
                Grid::row: 2
                columns: vec![GridLength::Star(1.0)]

                Rectangle {
                    fill: vm.waiting_bg
                    stroke: vm.waiting_border
                    stroke_width: 1.0
                    corner_radius: 8.0
                }
                HorizontalLayout {
                    margin: 10.0
                    spacing: 10.0
                    horizontal_alignment: HorizontalAlignment::Center

                    TextBlock {
                        vertical_alignment: VerticalAlignment::Center
                        text: t!("code")
                        font_size: 12.0
                        font_weight: FontWeight::SEMI_BOLD
                        foreground: vm.waiting_accent
                    }
                    TextBlock {
                        vertical_alignment: VerticalAlignment::Center
                        text: vm.waiting_code
                        font_size: 26.0
                        font_weight: FontWeight::BOLD
                    }
                }
            }

            Grid {
                Grid::row: 3
                columns: vec![GridLength::Star(1.0), GridLength::Auto, GridLength::Auto]
                column_spacing: 8.0

                Button {
                    Grid::column: 1
                    text: t!("refuse")
                    role: elwindui::core::ui::ButtonRole::Destructive
                    on_click: vm.refuse_waiting
                }
                Button {
                    Grid::column: 2
                    text: t!("allow")
                    role: elwindui::core::ui::ButtonRole::Primary
                    on_click: vm.allow_waiting
                }
            }
        }
    },
}

#[elwindui::component]
impl ApprovalWindow {}

/// Brings the open window to the front: any, or only that of `key`. False when there is none.
fn front_approval_window(key: Option<&str>) -> bool {
    let window = RUNTIME.with(|rt| {
        rt.borrow()
            .as_ref()
            .and_then(|r| r.approval_window.as_ref())
            .and_then(|(k, win)| key.is_none_or(|key| k == key).then(|| win.clone()))
    });
    let Some(window) = window else { return false };
    system::activate_app();
    window.base.activate();
    true
}

fn sync_approval_window(vm: &Rc<TrayViewModel>, waiting: Option<&server::WaitingInfo>) {
    match waiting {
        Some(w) => {
            let key = format!("{}|{}", w.origin, w.code);
            if front_approval_window(Some(&key)) {
                return;
            }
            close_approval_window(false);
            let window = elwindui::new!(ApprovalWindow(vm: vm.clone()));
            RUNTIME.with(|rt| {
                if let Some(rt) = rt.borrow_mut().as_mut() {
                    rt.approval_window = Some((key, window.clone()));
                }
            });
            window.show();
            system::center(&window.base);
            system::activate_app();
            window.base.activate();
        }
        None => {
            close_approval_window(false);
        }
    }
}

#[elwindui::viewmodel]
mod license_part_view_model {
    struct LicensePartViewModel {
        #[observable(default = String::new())]
        title: String,

        #[observable(default = String::new())]
        text: String,
    }

    impl LicensePartViewModel {}
}

#[elwindui::viewmodel]
mod license_view_model {
    use super::{LicensePartViewModel, license_part, license_parts, msg};

    struct LicenseViewModel {
        #[observable(default = Vec::new())]
        parts: Vec<LicensePartViewModel>,
    }

    impl LicenseViewModel {
        fn add(&self, title: String, text: String) {
            parts.push(license_part(title, text));
        }

        fn fill(&self) {
            parts.push(license_part(format!("SoraotoSoundServer v{}", server::VERSION), server::LICENSE.trim().to_string()));
            for (title, text) in license_parts(server::THIRD_PARTY_LICENSES) {
                // One block of text can only be so tall.
                for (i, lines) in text.lines().collect::<Vec<_>>().chunks(200).enumerate() {
                    let title = if i == 0 { title.clone() } else { msg!("continued", title: title) };
                    parts.push(license_part(title, lines.join("\n")));
                }
            }
        }
    }
}

fn license_part(title: String, text: String) -> Rc<LicensePartViewModel> {
    let part = LicensePartViewModel::new();
    part.set_title(title);
    part.set_text(text);
    part
}

/// The titles and texts of `THIRD_PARTY_LICENSES.txt`, which have lines of `=` around the titles.
fn license_parts(text: &str) -> Vec<(String, String)> {
    let line = "=".repeat(80);
    let mut parts = text.split(&line).map(|p| p.trim().to_string());
    let mut all = vec![(msg!("third-party"), parts.next().unwrap_or_default())];
    if let Some(list) = parts.next() {
        all[0].1 += &format!("\n\n{list}");
    }
    while let (Some(title), Some(text)) = (parts.next(), parts.next()) {
        all.push((title.lines().collect::<Vec<_>>().join(", "), text));
    }
    all
}

#[elwindui::component(inherits VerticalLayout)]
struct LicensePart {
    #[bindable]
    item: Rc<LicensePartViewModel>,

    body: view! {
        spacing: 4.0

        TextBlock {
            text: item.title
            font_size: 12.5
            font_weight: FontWeight::SEMI_BOLD
            text_wrapping: TextWrapping::Wrap
        }
        TextBlock {
            text: item.text
            font_size: 11.0
            opacity: 0.8
            text_wrapping: TextWrapping::Wrap
        }
    },
}

#[elwindui::component]
impl LicensePart {}

fn on_license_window_unmount() {
    RUNTIME.with(|rt| rt.borrow_mut().as_mut().and_then(|r| r.license_window.take()));
    hide_from_dock();
}

#[elwindui::component(inherits Window)]
struct LicenseWindow {
    #[bindable]
    vm: Rc<LicenseViewModel>,

    body: view! {
        on_unmount: { on_license_window_unmount(); }

        title: t!("title-licenses")
        width: 640.0
        height: 560.0
        content: Grid {
            rows: vec![GridLength::Star(1.0)]
            columns: vec![GridLength::Star(1.0)]

            ScrollView {
                content: VerticalLayout {
                    margin: 16.0
                    spacing: 18.0
                    for part in vm.parts {
                        LicensePart {
                            item: part
                        }
                    }
                }
            }
        }
    },
}

#[elwindui::component]
impl LicenseWindow {}

fn show_licenses() {
    let open = RUNTIME.with(|rt| rt.borrow().as_ref().and_then(|r| r.license_window.clone()));
    let window = open.unwrap_or_else(|| {
        let vm = LicenseViewModel::new();
        vm.fill();
        let window = elwindui::new!(LicenseWindow(vm: vm));
        RUNTIME.with(|rt| {
            if let Some(rt) = rt.borrow_mut().as_mut() {
                rt.license_window = Some(window.clone());
            }
        });
        window.show();
        system::center(&window.base);
        window
    });
    system::activate_app();
    window.base.activate();
}

fn on_help_window_unmount() {
    RUNTIME.with(|rt| rt.borrow_mut().as_mut().and_then(|r| r.help_window.take()));
    hide_from_dock();
}

#[elwindui::component(inherits Window)]
struct HelpWindow {
    #[bindable]
    vm: Rc<LicenseViewModel>,

    body: view! {
        on_unmount: { on_help_window_unmount(); }

        title: t!("title-help")
        width: 560.0
        height: 560.0
        content: Grid {
            rows: vec![GridLength::Star(1.0)]
            columns: vec![GridLength::Star(1.0)]

            ScrollView {
                content: VerticalLayout {
                    margin: 16.0
                    spacing: 18.0
                    for part in vm.parts {
                        LicensePart {
                            item: part
                        }
                    }
                }
            }
        }
    },
}

#[elwindui::component]
impl HelpWindow {}

fn show_help() {
    let open = RUNTIME.with(|rt| rt.borrow().as_ref().and_then(|r| r.help_window.clone()));
    let window = open.unwrap_or_else(|| {
        let vm = LicenseViewModel::new();
        for (title, text) in lang::help() {
            vm.add(title, text);
        }
        let window = elwindui::new!(HelpWindow(vm: vm));
        RUNTIME.with(|rt| {
            if let Some(rt) = rt.borrow_mut().as_mut() {
                rt.help_window = Some(window.clone());
            }
        });
        window.show();
        system::center(&window.base);
        window
    });
    system::activate_app();
    window.base.activate();
}

#[elwindui::component(inherits Grid)]
struct TrayPopupView {
    #[bindable]
    vm: Rc<TrayViewModel>,

    body: view! {
        min_width: 380.0
        max_width: 420.0
        // The popup does not count what is in a tab, so this is its height. The settings need 430 on macOS.
        min_height: 480.0
        rows: vec![GridLength::Auto, GridLength::Star(1.0), GridLength::Auto]
        columns: vec![GridLength::Star(1.0)]

        // Row 0: Header + top divider
        VerticalLayout {
            Grid::row: 0

            Grid {
                margin: 14.0
                columns: vec![GridLength::Auto, GridLength::Star(1.0), GridLength::Auto]
                column_spacing: 10.0

                Ellipse {
                    Grid::column: 0
                    width: 10.0
                    height: 10.0
                    vertical_alignment: VerticalAlignment::Center
                    fill: vm.status_dot
                }

                VerticalLayout {
                    Grid::column: 1
                    spacing: 1.0
                    vertical_alignment: VerticalAlignment::Center

                    TextBlock {
                        text: "SoraotoSoundServer"
                        font_size: 14.5
                        font_weight: FontWeight::BOLD
                    }
                    HorizontalLayout {
                        spacing: 6.0
                        TextBlock {
                            text: vm.status_badge
                            font_size: 11.5
                            font_weight: FontWeight::SEMI_BOLD
                        }
                        TextBlock {
                            text: vm.version_label
                            font_size: 11.5
                            opacity: 0.65
                        }
                    }
                }

                ToggleSwitch {
                    Grid::column: 2
                    is_on <=> vm.server_switch_on
                    vertical_alignment: VerticalAlignment::Center
                }
            }

            Rectangle {
                height: 1.0
                fill: vm.divider_brush
            }
        }

        // Row 1: CustomTabView stretches to fill remaining height so Footer never shifts across tabs.
        // Only a tab with more than usual in it scrolls, such as many sites.
        elwindui_custom_controls::CustomTabView {
            Grid::row: 1
            margin: 8.0
            tab_width_mode: elwindui_custom_controls::TabWidthMode::SizeToContent
            show_add_button: false
            selected_index <=> vm.selected_tab

            elwindui_custom_controls::CustomTabViewItem {
                header: t!("tab-control")
                closable: false
                ScrollView {
                    content: VerticalLayout {
                        margin: 12.0
                        spacing: 10.0

                        if vm.has_waiting {
                            Grid {
                                columns: vec![GridLength::Star(1.0)]

                                Rectangle {
                                    fill: vm.waiting_bg
                                    stroke: vm.waiting_border
                                    stroke_width: 1.0
                                    corner_radius: 8.0
                                }
                                VerticalLayout {
                                    margin: 10.0
                                    spacing: 6.0

                                    TextBlock {
                                        text: t!("site-waiting")
                                        font_size: 11.5
                                        font_weight: FontWeight::SEMI_BOLD
                                        foreground: vm.waiting_accent
                                    }
                                    TextBlock {
                                        text: vm.waiting_origin
                                        font_size: 12.0
                                        font_weight: FontWeight::MEDIUM
                                        text_wrapping: TextWrapping::Wrap
                                    }
                                    Grid {
                                        columns: vec![GridLength::Star(1.0), GridLength::Auto, GridLength::Auto]
                                        column_spacing: 6.0

                                        TextBlock {
                                            Grid::column: 0
                                            vertical_alignment: VerticalAlignment::Center
                                            text: vm.waiting_code
                                            font_size: 18.0
                                            font_weight: FontWeight::BOLD
                                        }
                                        Button {
                                            Grid::column: 1
                                            vertical_alignment: VerticalAlignment::Center
                                            text: t!("refuse")
                                            role: elwindui::core::ui::ButtonRole::Destructive
                                            on_click: vm.refuse_waiting
                                        }
                                        Button {
                                            Grid::column: 2
                                            vertical_alignment: VerticalAlignment::Center
                                            text: t!("allow")
                                            role: elwindui::core::ui::ButtonRole::Primary
                                            on_click: vm.allow_waiting
                                        }
                                    }
                                }
                            }
                        }

                        // Connection & endpoint section
                        VerticalLayout {
                            spacing: 8.0

                            VerticalLayout {
                                spacing: 2.0
                                TextBlock {
                                    text: t!("this-computer")
                                    font_size: 11.0
                                    font_weight: FontWeight::SEMI_BOLD
                                    opacity: 0.65
                                }
                                TextBlock {
                                    text: vm.endpoint_text
                                    font_size: 13.0
                                    font_weight: FontWeight::SEMI_BOLD
                                    text_wrapping: TextWrapping::Wrap
                                }
                                TextBlock {
                                    text: vm.connection_line
                                    font_size: 11.5
                                    opacity: 0.65
                                    text_wrapping: TextWrapping::Wrap
                                }
                            }

                            if vm.has_error {
                                TextBlock {
                                    text: vm.error_text
                                    font_size: 11.5
                                    foreground: vm.error_brush
                                    text_wrapping: TextWrapping::Wrap
                                }
                            }

                            Grid {
                                columns: vec![GridLength::Star(1.0), GridLength::Star(1.0)]
                                column_spacing: 8.0

                                Button {
                                    Grid::column: 0
                                    horizontal_alignment: HorizontalAlignment::Stretch
                                    text: t!("copy-address")
                                    on_click: vm.copy_endpoint
                                }
                                Button {
                                    Grid::column: 1
                                    horizontal_alignment: HorizontalAlignment::Stretch
                                    text: t!("restart-server")
                                    on_click: vm.restart_server
                                }
                            }
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        // Plugins section
                        VerticalLayout {
                            spacing: 8.0

                            Grid {
                                columns: vec![GridLength::Star(1.0), GridLength::Auto]
                                column_spacing: 8.0

                                VerticalLayout {
                                    Grid::column: 0
                                    spacing: 1.0
                                    vertical_alignment: VerticalAlignment::Center

                                    TextBlock {
                                        text: t!("tab-plugins")
                                        font_size: 11.5
                                        font_weight: FontWeight::SEMI_BOLD
                                        opacity: 0.65
                                    }
                                    TextBlock {
                                        text: vm.plugin_summary
                                        font_size: 10.5
                                        opacity: 0.6
                                        text_wrapping: TextWrapping::Wrap
                                    }
                                }
                                Button {
                                    Grid::column: 1
                                    vertical_alignment: VerticalAlignment::Center
                                    text: t!("rescan")
                                    on_click: vm.rescan_plugins
                                }
                            }

                            if vm.show_plugin_controls {
                                VerticalLayout {
                                    spacing: 6.0

                                    TextBox {
                                        text <=> vm.plugin_search
                                        placeholder: t!("search")
                                    }

                                    HorizontalLayout {
                                        spacing: 4.0

                                        Button {
                                            text: vm.filter_all_label
                                            on_click: vm.select_filter_all
                                        }
                                        Button {
                                            text: vm.filter_running_label
                                            on_click: vm.select_filter_running
                                        }
                                        Button {
                                            text: vm.filter_builtin_label
                                            on_click: vm.select_filter_builtin
                                        }
                                    }

                                    if vm.show_filter_vst3 {
                                        HorizontalLayout {
                                            spacing: 4.0

                                            Button {
                                                text: vm.filter_vst3_label
                                                on_click: vm.select_filter_vst3
                                            }
                                            if vm.show_filter_au {
                                                Button {
                                                    text: vm.filter_au_label
                                                    on_click: vm.select_filter_au
                                                }
                                            }
                                        }
                                    } else if vm.show_filter_au {
                                        HorizontalLayout {
                                            spacing: 4.0

                                            Button {
                                                text: vm.filter_au_label
                                                on_click: vm.select_filter_au
                                            }
                                        }
                                    }
                                }
                            }

                            if vm.has_plugins {
                                VerticalLayout {
                                    spacing: 8.0
                                    for plugin in vm.plugins {
                                        PluginRow {
                                            item: plugin
                                        }
                                    }
                                }
                            } else {
                                TextBlock {
                                    text: vm.plugin_empty_message
                                    font_size: 12.0
                                    opacity: 0.65
                                }
                            }

                            if vm.has_more_plugins {
                                Button {
                                    horizontal_alignment: HorizontalAlignment::Stretch
                                    text: vm.more_plugins_label
                                    on_click: vm.toggle_plugins_expanded
                                }
                            }
                        }
                    }
                }
            }

            elwindui_custom_controls::CustomTabViewItem {
                header: t!("tab-allowed")
                closable: false
                ScrollView {
                    content: VerticalLayout {
                        margin: 12.0
                        spacing: 8.0

                        TextBlock {
                            text: t!("other-devices")
                            font_size: 11.5
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }
                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: vm.phone_line
                                font_size: 12.0
                                text_wrapping: TextWrapping::Wrap
                            }
                            Button {
                                Grid::column: 1
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("add-device")
                                on_click: vm.open_phones
                            }
                        }

                        TextBlock {
                            text: t!("allowed-sites")
                            font_size: 11.5
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        if vm.has_sites {
                            VerticalLayout {
                                spacing: 6.0
                                for site in vm.sites {
                                    SiteRow {
                                        item: site
                                    }
                                }
                            }
                        } else {
                            TextBlock {
                                text: t!("no-sites")
                                font_size: 12.0
                                opacity: 0.65
                                text_wrapping: TextWrapping::Wrap
                            }
                        }
                    }
                }
            }

            elwindui_custom_controls::CustomTabViewItem {
                header: t!("tab-settings")
                closable: false
                ScrollView {
                    content: VerticalLayout {
                        margin: 12.0
                        spacing: 10.0

                        TextBlock {
                            text: t!("this-computer")
                            font_size: 11.0
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }
                        TextBlock {
                            text: t!("websocket-note")
                            font_size: 11.0
                            opacity: 0.65
                            text_wrapping: TextWrapping::Wrap
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("use-websocket")
                                font_size: 12.5
                            }
                            ToggleSwitch {
                                Grid::column: 1
                                is_on <=> vm.websocket_on
                                vertical_alignment: VerticalAlignment::Center
                            }
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Fixed(88.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("port")
                                font_size: 12.5
                            }
                            TextBox {
                                text <=> vm.port_input
                                Grid::column: 1
                                vertical_alignment: VerticalAlignment::Center
                                placeholder: "47810"
                                max_length: Some(5)
                            }
                            Button {
                                Grid::column: 2
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("apply")
                                on_click: vm.apply_port
                            }
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        TextBlock {
                            text: t!("other-devices")
                            font_size: 11.0
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }
                        TextBlock {
                            text: t!("webrtc-note")
                            font_size: 11.0
                            opacity: 0.65
                            text_wrapping: TextWrapping::Wrap
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("use-webrtc")
                                font_size: 12.5
                            }
                            ToggleSwitch {
                                Grid::column: 1
                                is_on <=> vm.webrtc_on
                                vertical_alignment: VerticalAlignment::Center
                            }
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: vm.phone_line
                                font_size: 12.5
                                text_wrapping: TextWrapping::Wrap
                            }
                            Button {
                                Grid::column: 1
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("add-device")
                                on_click: vm.open_phones
                            }
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto, GridLength::Fixed(40.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("devices-at-once")
                                font_size: 12.5
                            }
                            Button {
                                Grid::column: 1
                                vertical_alignment: VerticalAlignment::Center
                                text: "−"
                                on_click: vm.fewer_devices
                            }
                            TextBlock {
                                Grid::column: 2
                                vertical_alignment: VerticalAlignment::Center
                                horizontal_alignment: HorizontalAlignment::Center
                                text: vm.devices_text
                                font_size: 12.5
                            }
                            Button {
                                Grid::column: 3
                                vertical_alignment: VerticalAlignment::Center
                                text: "+"
                                on_click: vm.more_devices
                            }
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            VerticalLayout {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                TextBlock {
                                    text: t!("development")
                                    font_size: 12.5
                                }
                                TextBlock {
                                    text: t!("development-note")
                                    font_size: 11.0
                                    opacity: 0.65
                                    text_wrapping: TextWrapping::Wrap
                                }
                            }
                            ToggleSwitch {
                                Grid::column: 1
                                is_on <=> vm.development
                                vertical_alignment: VerticalAlignment::Center
                            }
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        TextBlock {
                            text: t!("sound-memory")
                            font_size: 11.0
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Fixed(88.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("memory-each")
                                font_size: 12.5
                            }
                            TextBox {
                                text <=> vm.sound_memory_input
                                Grid::column: 1
                                vertical_alignment: VerticalAlignment::Center
                                placeholder: "500"
                                max_length: Some(7)
                            }
                            Button {
                                Grid::column: 2
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("apply")
                                on_click: vm.apply_sound_memory
                            }
                        }
                        TextBlock {
                            text: vm.sound_memory_hint
                            font_size: 11.0
                            opacity: 0.65
                            text_wrapping: TextWrapping::Wrap
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        TextBlock {
                            text: t!("startup")
                            font_size: 11.0
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("login")
                                font_size: 12.5
                            }
                            ToggleSwitch {
                                Grid::column: 1
                                is_on <=> vm.login_item_enabled
                                vertical_alignment: VerticalAlignment::Center
                            }
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("awake")
                                font_size: 12.5
                            }
                            ToggleSwitch {
                                Grid::column: 1
                                is_on <=> vm.keep_awake
                                vertical_alignment: VerticalAlignment::Center
                            }
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        TextBlock {
                            text: t!("language")
                            font_size: 11.0
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }
                        HorizontalLayout {
                            spacing: 6.0
                            Button {
                                text: vm.language_auto_label
                                on_click: vm.language_auto
                            }
                            Button {
                                text: vm.language_ja_label
                                on_click: vm.language_ja
                            }
                            Button {
                                text: vm.language_en_label
                                on_click: vm.language_en
                            }
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        TextBlock {
                            text: t!("external-plugins")
                            font_size: 11.0
                            font_weight: FontWeight::SEMI_BOLD
                            opacity: 0.65
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Auto]
                            column_spacing: 8.0

                            TextBlock {
                                Grid::column: 0
                                vertical_alignment: VerticalAlignment::Center
                                text: t!("use-vst3")
                                font_size: 12.5
                            }
                            ToggleSwitch {
                                Grid::column: 1
                                is_on <=> vm.vst3_enabled
                                vertical_alignment: VerticalAlignment::Center
                            }
                        }

                        if vm.supports_au {
                            Grid {
                                columns: vec![GridLength::Star(1.0), GridLength::Auto]
                                column_spacing: 8.0

                                TextBlock {
                                    Grid::column: 0
                                    vertical_alignment: VerticalAlignment::Center
                                    text: t!("use-au")
                                    font_size: 12.5
                                }
                                ToggleSwitch {
                                    Grid::column: 1
                                    is_on <=> vm.au_enabled
                                    vertical_alignment: VerticalAlignment::Center
                                }
                            }
                        }

                        Rectangle {
                            height: 1.0
                            fill: vm.divider_brush
                        }

                        VerticalLayout {
                            spacing: 2.0
                            TextBlock {
                                text: t!("home-folder")
                                font_size: 11.0
                                font_weight: FontWeight::SEMI_BOLD
                                opacity: 0.65
                            }
                            TextBlock {
                                text: vm.home_display
                                font_size: 12.0
                                text_wrapping: TextWrapping::Wrap
                            }
                        }

                        Grid {
                            columns: vec![GridLength::Star(1.0), GridLength::Star(1.0), GridLength::Star(1.0)]
                            column_spacing: 8.0

                            Button {
                                Grid::column: 0
                                horizontal_alignment: HorizontalAlignment::Stretch
                                text: t!("data-folder")
                                on_click: vm.open_data_folder
                            }
                            Button {
                                Grid::column: 1
                                horizontal_alignment: HorizontalAlignment::Stretch
                                text: "config.yaml"
                                on_click: vm.open_config_file
                            }
                            Button {
                                Grid::column: 2
                                horizontal_alignment: HorizontalAlignment::Stretch
                                text: t!("licenses")
                                on_click: vm.open_licenses
                            }
                        }
                    }
                }
            }
        }

        // Row 2: Bottom divider + Footer pinned to the bottom edge
        VerticalLayout {
            Grid::row: 2

            Rectangle {
                height: 1.0
                fill: vm.divider_brush
            }

            Grid {
                margin: 12.0
                columns: vec![GridLength::Star(1.0), GridLength::Auto, GridLength::Auto]
                column_spacing: 8.0

                TextBlock {
                    Grid::column: 0
                    vertical_alignment: VerticalAlignment::Center
                    text: vm.footer_message
                    font_size: 11.5
                    opacity: 0.7
                    text_wrapping: TextWrapping::NoWrap
                }
                Button {
                    Grid::column: 1
                    vertical_alignment: VerticalAlignment::Center
                    text: t!("help")
                    on_click: vm.open_help
                }
                Button {
                    Grid::column: 2
                    vertical_alignment: VerticalAlignment::Center
                    text: t!("quit")
                    role: elwindui::core::ui::ButtonRole::Destructive
                    on_click: vm.quit
                }
            }
        }
    },
}

#[elwindui::component]
impl TrayPopupView {}

#[elwindui::component(inherits TrayIcon)]
struct SoundServerTray {
    #[bindable]
    vm: Rc<TrayViewModel>,

    body: view! {
        icon: vm.tray_icon
        tooltip: vm.tooltip_text
        menu_presentation: elwindui::core::ui::popup::ContextMenuPresentation::Native

        menu: Menu {
            MenuItem {
                text: vm.status_line
                enabled: false
            }
            MenuItem {
                text: vm.start_stop_label
                on_select: vm.toggle_running
            }
            MenuItem {
                text: t!("restart-server")
                icon: Some(IconSource::System(SystemIcon::Refresh))
                on_select: vm.restart_server
            }
            MenuItem {
                text: t!("copy-address")
                icon: Some(IconSource::System(SystemIcon::Copy))
                enabled: vm.can_copy
                on_select: vm.copy_endpoint
            }
            MenuItem {
                text: t!("open-approval")
                enabled: vm.has_waiting
                on_select: vm.open_approval
            }
            MenuItem {
                text: t!("add-device")
                on_select: vm.open_phones
            }
            MenuItem {
                text: t!("rescan-plugins")
                icon: Some(IconSource::System(SystemIcon::Search))
                enabled: vm.is_running
                on_select: vm.rescan_plugins
            }
            MenuItem {
                text: t!("open-data")
                icon: Some(IconSource::System(SystemIcon::Settings))
                on_select: vm.open_data_folder
            }
            MenuItem {
                text: t!("open-config")
                icon: Some(IconSource::System(SystemIcon::Edit))
                on_select: vm.open_config_file
            }
            MenuItem {
                text: vm.login_item_label
                on_select: vm.toggle_login_item
            }
            MenuItem {
                text: vm.keep_awake_label
                on_select: vm.toggle_keep_awake
            }
            MenuItem {
                text: t!("help")
                on_select: vm.open_help
            }
            MenuItem {
                text: t!("licenses")
                on_select: vm.open_licenses
            }
            MenuItem {
                text: t!("quit")
                icon: Some(IconSource::System(SystemIcon::Delete))
                on_select: vm.quit
            }
        }

        popup: view! {
            TrayPopupView {
                vm: vm
            }
        }
    },
}

#[elwindui::component]
impl SoundServerTray {}

#[elwindui::main]
fn main() {
    let options = match Options::parse_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(1);
        }
    };

    // Hide from the macOS Dock / app switcher so the app lives purely in the task tray.
    elwindui::application::set_activation_policy(ActivationPolicy::Accessory);

    let language = options.resolve_home().ok().and_then(|home| server::config::Config::open(home.join("config.yaml")).ok());
    lang::start(language.map(|c| c.language()).unwrap_or_default());

    let initial_home = options
        .resolve_home()
        .unwrap_or_else(|_| PathBuf::from("~/.soraoto_sound_server"));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (upd_tx, mut upd_rx) = mpsc::unbounded_channel();

    let phones = phone::PhoneViewModel::new();
    let vm = TrayViewModel::new();
    let vm_for_switches = vm.clone();
    let switch_sub = vm.subscribe_property_changed(move |prop| {
        if is_syncing_switches() {
            return;
        }
        match prop {
            TrayViewModelProperty::server_switch_on => vm_for_switches.apply_server_switch(),
            TrayViewModelProperty::login_item_enabled => vm_for_switches.apply_login_item_switch(),
            TrayViewModelProperty::keep_awake => vm_for_switches.apply_keep_awake_switch(),
            TrayViewModelProperty::development => vm_for_switches.apply_development_switch(),
            TrayViewModelProperty::websocket_on => vm_for_switches.apply_websocket_switch(),
            TrayViewModelProperty::webrtc_on => vm_for_switches.apply_webrtc_switch(),
            TrayViewModelProperty::vst3_enabled => vm_for_switches.apply_vst3_switch(),
            TrayViewModelProperty::au_enabled => vm_for_switches.apply_au_switch(),
            TrayViewModelProperty::plugin_search => vm_for_switches.refresh_plugin_list(),
            _ => {}
        }
    });

    RUNTIME.with(|rt| {
        *rt.borrow_mut() = Some(TrayRuntime {
            options: options.clone(),
            commands: cmd_tx,
            home: initial_home,
            quitting: false,
            approval_window: None,
            license_window: None,
            help_window: None,
            phones: phones.clone(),
            phone_window: None,
            _subscriptions: vec![switch_sub],
        });
    });

    let tray = elwindui::new!(SoundServerTray(vm: vm.clone()));
    tray.show();

    service::spawn_supervisor(options, cmd_rx, upd_tx);

    elwindui::core::task::spawn_local(async move {
        let mut paired = None;
        while let Some(snapshot) = upd_rx.recv().await {
            let waiting = snapshot.waiting.clone();
            phones.apply(&snapshot);
            // The user has to see that somebody new came in.
            if snapshot.link.paired.is_some() && snapshot.link.paired != paired {
                phone::show(&phones);
            }
            paired = snapshot.link.paired.clone();
            vm.apply_snapshot(snapshot);
            sync_approval_window(&vm, waiting.as_ref());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use server::{PluginInfo, SiteInfo};

    #[test]
    fn formats_plugin_and_connection_summaries() {
        assert_eq!(format_plugin_title("VOICEVOX", "0.1.0"), "VOICEVOX 0.1.0");
        assert_eq!(format_plugin_title("VOICEVOX", ""), "VOICEVOX");
        assert_eq!(format_plugin_detail("ready", ""), "待機中");
        assert_eq!(format_plugin_detail("running", ""), "稼働中");
        assert_eq!(format_plugin_detail("broken", "missing"), "エラー — missing");
        assert_eq!(format_connections(&[]), "接続中のサイト: なし");
        assert_eq!(
            format_connections(&["https://a.example".into(), "https://a.example".into(), "https://b.example".into()]),
            "接続中: 3件 (https://a.example, https://b.example)"
        );
        assert_eq!(parse_port_input("47810"), Ok(47810));
        assert_eq!(parse_port_input(" 47811 "), Ok(47811));
        assert!(parse_port_input("0").is_err());
        assert!(parse_port_input("70000").is_err());
        assert!(parse_port_input("abc").is_err());
        assert_eq!(parse_sound_memory(" 501 ", 900), Ok(501));
        assert!(["199", "901", "", "1.5"].iter().all(|t| parse_sound_memory(t, 900).is_err()));
    }

    #[test]
    fn every_license_has_its_title() {
        let parts = license_parts(server::THIRD_PARTY_LICENSES);
        assert!(parts.len() > 100 && parts[0].1.contains("\ntokio 1."));
        assert!(parts.iter().all(|(title, text)| !title.is_empty() && !text.is_empty()));
        assert!(parts.last().unwrap().0 == "Rust standard library");
    }

    #[test]
    fn builds_vector_icons_for_all_states() {
        for state in [
            TrayVisualState::Starting,
            TrayVisualState::RunningIdle,
            TrayVisualState::RunningConnected,
            TrayVisualState::WaitingApproval,
            TrayVisualState::Stopped,
            TrayVisualState::Error,
        ] {
            let _ = icon::tray_icon(state);
        }
    }

    #[test]
    fn apply_snapshot_reconciles_plugins_and_sites_without_duplication() {
        let vm = TrayViewModel::new();
        let make_snap = |plugin_state: &str, site_count: usize| UiSnapshot {
            phase: ServerPhase::Running,
            port: Some(47810),
            home: PathBuf::from("/tmp/soraoto-test"),
            connections: Vec::new(),
            waiting: None,
            plugins: vec![PluginInfo {
                id: Some("voicevox".into()),
                name: "VOICEVOX".into(),
                version: "0.1.0".into(),
                state: plugin_state.into(),
                reason: String::new(),
                path: PathBuf::from("/tmp/soraoto-voicevox"),
            }],
            sites: (0..site_count)
                .map(|i| SiteInfo {
                    origin: format!("https://site{i}.example"),
                    added: i as u64,
                })
                .collect(),
            keep_awake: site_count == 1,
            development: site_count == 1,
            language: Language::Auto,
            websocket: site_count != 1,
            webrtc: site_count == 1,
            devices: 1 + site_count,
            sound_memory: (200 + site_count as u64, 900),
            awake_error: None,
            setting_error: None,
            vst3: site_count == 1,
            au: cfg!(target_os = "macos") && site_count == 1,
            link: Default::default(),
            records: Vec::new(),
            note: None,
        };

        vm.apply_snapshot(make_snap("ready", 2));
        assert_eq!(vm.plugins().len(), 1);
        assert_eq!(vm.sites().len(), 2);
        let first_ptr = Rc::as_ptr(&vm.plugins()[0]);

        // Repeated rescans must never duplicate plugins or sites, and preserve Rc identity.
        vm.apply_snapshot(make_snap("running", 1));
        assert_eq!(vm.plugins().len(), 1);
        assert_eq!(Rc::as_ptr(&vm.plugins()[0]), first_ptr);
        assert_eq!(vm.plugins()[0].detail(), "稼働中");
        assert_eq!(vm.sites().len(), 1);
        assert!(vm.devices_text() == "2台" && vm.sound_memory_input() == "201" && vm.sound_memory_hint().contains("200〜900 MB"));
        assert!(vm.keep_awake() && vm.keep_awake_label().starts_with('✓') && vm.development());
        assert!(!vm.websocket_on() && vm.webrtc_on() && !vm.can_copy() && !vm.endpoint_text().contains("ws:"));

        vm.apply_snapshot(make_snap("ready", 0));
        assert_eq!(vm.plugins().len(), 1);
        assert_eq!(vm.sites().len(), 0);
        assert!(!vm.has_sites() && !vm.development());
        assert!(vm.websocket_on() && !vm.webrtc_on() && vm.can_copy() && vm.endpoint_text().contains("ws:"));
    }

    #[test]
    fn large_plugin_catalog_prioritizes_running_filters_searches_and_folds() {
        let vm = TrayViewModel::new();
        assert_eq!(vm.supports_au(), cfg!(target_os = "macos"));

        let mut list = vec![PluginInfo {
            id: Some("voicevox".into()),
            name: "VOICEVOX".into(),
            version: "0.1.0".into(),
            state: "ready".into(),
            reason: String::new(),
            path: PathBuf::from("/tmp/soraoto-voicevox"),
        }];
        for i in 0..20u32 {
            list.push(PluginInfo {
                id: Some(format!("vst.{i:032x}")),
                name: format!("Synth {i:02}"),
                version: "1.0.0".into(),
                state: if i == 15 { "running" } else { "ready" }.into(),
                reason: String::new(),
                path: PathBuf::from("/tmp/soraoto-vst3"),
            });
        }
        list.push(PluginInfo {
            id: Some("au.aumu.646c7320.6170706c".into()),
            name: "DLSMusicDevice".into(),
            version: "1.0.0".into(),
            state: "ready".into(),
            reason: String::new(),
            path: PathBuf::from("/tmp/soraoto-au"),
        });

        let snap = UiSnapshot {
            phase: ServerPhase::Running,
            port: Some(47810),
            home: PathBuf::from("/tmp/soraoto-test"),
            connections: Vec::new(),
            waiting: None,
            plugins: list,
            sites: Vec::new(),
            keep_awake: false,
            development: false,
            language: Language::Auto,
            websocket: true,
            webrtc: false,
            devices: 2,
            sound_memory: (500, 1000),
            awake_error: None,
            setting_error: None,
            vst3: true,
            au: cfg!(target_os = "macos"),
            link: Default::default(),
            records: Vec::new(),
            note: None,
        };
        vm.apply_snapshot(snap);

        // Collapsed cap keeps DOM small and puts running VST3 first.
        assert!(vm.show_plugin_controls());
        assert_eq!(vm.plugins().len(), COLLAPSED_PLUGIN_LIMIT);
        assert!(vm.has_more_plugins());
        assert_eq!(vm.plugins()[0].title(), "Synth 15 1.0.0");
        assert!(vm.plugins()[0].detail().contains("VST3") && vm.plugins()[0].detail().contains("稼働中"));
        assert!(vm.plugin_summary().contains("全 22件"));
        assert!(vm.plugin_summary().contains("VST3 20"));

        // Expanding reveals all 22 plugins.
        vm.toggle_plugins_expanded();
        assert_eq!(vm.plugins().len(), 22);

        // Filter to Running shows only the running plugin.
        vm.select_filter_running();
        assert_eq!(vm.plugins().len(), 1);
        assert_eq!(vm.plugins()[0].title(), "Synth 15 1.0.0");

        // Search narrows across all plugins cleanly.
        vm.select_filter_all();
        vm.set_plugin_search("dls".into());
        vm.refresh_plugin_list();
        assert_eq!(vm.plugins().len(), 1);
        assert_eq!(vm.plugins()[0].title(), "DLSMusicDevice 1.0.0");
    }
}
