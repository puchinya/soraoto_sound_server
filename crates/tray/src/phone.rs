//! The window for phones: the QR code, the devices, the relay, and the record of the connections (spec §71.9).
//! It is a window of its own, as the popup goes when the user looks at anything else.
use crate::{
    hide_from_dock, send_command,
    service::{Command, UiSnapshot},
    system,
    with_runtime,
};
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, Utc};
use elwindui::core::graphics::{AlphaMode, BitmapImage, Brush, Color, FontWeight, ImageSource, TextWrapping};
use elwindui::core::layout::{GridLength, HorizontalAlignment, VerticalAlignment};
use elwindui::core::theme::BrushStyle;
use elwindui::core::ui::{WindowExt, WindowLifecycleHost};
use server::{
    link::{self, Broker, LinkInfo, RelayStatus},
    traffic::{Bytes, Record},
};
use std::rc::Rc;

/// The month of the relay begins on this day, as its bill does (UTC).
const PERIOD_DAY: u32 = 28;
const RECORDS: usize = 30;
/// Pixels for each square of the QR code, and how large it is on the screen.
const DOTS: usize = 10;
const SQUARE: f32 = 5.0;

fn size(n: u64) -> String {
    match n {
        0 => "0".into(),
        1..1_000_000 => format!("{:.1} KB", n as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", n as f64 / 1e6),
        _ => format!("{:.2} GB", n as f64 / 1e9),
    }
}
fn date(ms: u64) -> Option<DateTime<Local>> {
    DateTime::<Utc>::from_timestamp_millis(ms as i64).map(|t| t.with_timezone(&Local))
}
fn day(ms: u64) -> String {
    date(ms).map(|t| format!("{}月{}日", t.month(), t.day())).unwrap_or_default()
}
/// When the month of the relay began that is now.
fn period(now: DateTime<Utc>) -> u64 {
    let first = NaiveDate::from_ymd_opt(now.year(), now.month(), 1).unwrap();
    let begins = if now.day() >= PERIOD_DAY { first } else { (first - Days::new(1)).with_day(1).unwrap() };
    begins.with_day(PERIOD_DAY).unwrap().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis() as u64
}
/// How much went on which way.
fn ways<'a>(all: impl Iterator<Item = &'a Record>) -> String {
    let (mut lan, mut direct, mut relay) = (0, 0, 0);
    let sum = |b: Bytes| b.sent + b.received;
    for r in all {
        lan += sum(r.lan);
        direct += sum(r.direct);
        relay += sum(r.relay);
    }
    format!("{}(同じLAN {}、直接 {}、中継 {})", size(lan + direct + relay), size(lan), size(direct), size(relay))
}
fn record_title(r: &Record) -> String {
    let (Some(a), Some(b)) = (date(r.began), date(r.until)) else { return r.name.clone() };
    format!("{}〜{} {}", a.format("%-m/%-d %H:%M"), b.format("%H:%M"), r.name)
}
fn record_detail(r: &Record, online: bool) -> String {
    let way = |name: &str, b: Bytes| (b != Bytes::default()).then(|| format!("{name}: 送信 {}・受信 {}", size(b.sent), size(b.received)));
    let mut parts: Vec<String> = [way("同じLAN", r.lan), way("直接", r.direct), way("中継", r.relay)].into_iter().flatten().collect();
    parts.push(
        match r.end.as_deref() {
            None if online => "接続中",
            None => "記録は途中まで",
            Some("silent") => "応答がなくなった",
            Some("broken") => "データが壊れていた",
            Some("revoked") => "許可を解除した",
            Some("stopped") => "サーバーを止めた",
            Some("replaced") => "同じデバイスが再接続した",
            Some(_) => "切断した",
        }
        .into(),
    );
    parts.join(" / ")
}
/// Why devices cannot use the relay, in words for the user.
fn relay_line(relay: Option<&RelayStatus>) -> String {
    let Some(relay) = relay else { return "状態はまだ確認していません".into() };
    match relay.reason.as_deref() {
        None => "使用できます",
        Some("none") => "登録コードがありません。直接接続できる場合は、コードがなくても使用できます",
        Some("code") => "この登録コードの今月の上限に達しました。直接接続できる場合は使用できます",
        Some("total") => "全体の今月の上限に達しました。直接接続できる場合は使用できます",
        Some("stopped") => "この登録コードは止められています",
        Some("unknown") => "使用量を確認できないため、現在は使用できません",
        Some("many") => "短い間に何度も求めました。少し待ってください",
        Some(_) => "中継サービスに接続できません",
    }
    .into()
}
fn usage_line(relay: Option<&RelayStatus>) -> String {
    relay.and_then(|r| r.usage).map(|u| format!("中継(TURN)の今月の使用量(推計): {} / 上限 {}。{}に数え直します", size(u.used), size(u.cap), day(u.until))).unwrap_or_default()
}
pub fn code_line(answer: &Result<(), String>) -> String {
    match answer.as_ref().map_err(String::as_str) {
        Ok(()) => "登録コードを登録しました",
        Err("wrong") => "登録コードが違います",
        Err("expired") => "この登録コードは期限が切れています",
        Err("many") => "何度も間違えたため、しばらく登録できません",
        Err(_) => "仲介サーバーに接続できません",
    }
    .into()
}
/// What the user has to know about the broker. The second part tells whether they can connect again.
fn broker_line(link: &LinkInfo) -> (String, bool) {
    match &link.broker {
        Broker::Moved => ("登録コードが他のコンピューターで使用されたため、切断しました。".into(), true),
        Broker::Replaced => ("別の音源サーバーが同じ設定で接続したため、切断しました。".into(), true),
        Broker::Lost(_) => ("仲介サーバーに接続できません。自動で再接続しています。".into(), false),
        Broker::Connecting if link.qr.is_some() => ("仲介サーバーに接続しています...".into(), false),
        _ => (String::new(), false),
    }
}
/// One line for the popup.
pub fn summary(link: &LinkInfo) -> String {
    let online = link.devices.iter().filter(|d| d.online).count();
    match (&link.broker, link.devices.len()) {
        (Broker::Moved | Broker::Replaced, _) => "他のコンピューターで使用中のため、切断しました".into(),
        (_, 0) => "登録済みのデバイスはありません".into(),
        (_, n) if online > 0 => format!("登録済みのデバイス: {n}台(接続中 {online}台)"),
        (_, n) => format!("登録済みのデバイス: {n}台"),
    }
}
/// The picture with its white edge, and its width on the screen.
fn picture(url: &str) -> Option<(ImageSource, f32)> {
    let rows = link::qr(url);
    let squares = rows.len() + 8;
    let wide = squares * DOTS;
    let mut pixels = vec![255u8; wide * wide * 4];
    for (i, dot) in pixels.chunks_exact_mut(4).enumerate() {
        let at = |n: usize| (n / DOTS).checked_sub(4);
        if let (Some(y), Some(x)) = (at(i / wide), at(i % wide))
            && rows.get(y).and_then(|r| r.get(x)) == Some(&true)
        {
            dot[..3].fill(0);
        }
    }
    let image = BitmapImage::from_rgba8(wide as u32, wide as u32, wide as u32 * 4, pixels, AlphaMode::Straight).ok()?;
    (!rows.is_empty()).then_some((ImageSource::Raster(image), squares as f32 * SQUARE))
}

#[elwindui::viewmodel]
mod device_item_view_model {
    use super::{Command, send_command};

    struct DeviceItemViewModel {
        #[observable(default = String::new())]
        id: String,

        #[observable(default = String::new())]
        title: String,

        #[observable(default = String::new())]
        detail: String,
    }

    impl DeviceItemViewModel {
        fn revoke(&self) {
            if !id.is_empty() {
                send_command(Command::RevokeDevice(id.clone()));
            }
        }
    }
}

#[elwindui::viewmodel]
mod record_item_view_model {
    struct RecordItemViewModel {
        #[observable(default = String::new())]
        title: String,

        #[observable(default = String::new())]
        detail: String,
    }

    impl RecordItemViewModel {}
}

#[elwindui::viewmodel]
mod phone_view_model {
    use super::{
        Brush, BrushStyle, Color, Command, DeviceItemViewModel, ImageSource, RECORDS, RecordItemViewModel, UiSnapshot, Utc, broker_line, day, period, picture, record_detail, record_title,
        relay_line, send_command, usage_line, ways,
    };

    struct PhoneViewModel {
        #[observable(default = false)]
        is_running: bool,

        #[observable(default = false)]
        has_paired: bool,

        #[observable(default = String::new())]
        paired_id: String,

        #[observable(default = String::new())]
        paired_text: String,

        #[observable(default = false)]
        advise_awake: bool,

        #[observable(default = String::new())]
        broker_text: String,

        #[observable(default = false)]
        has_broker_text: bool,

        #[observable(default = false)]
        can_reconnect: bool,

        #[observable(default = false)]
        has_code: bool,

        #[observable(default = String::new())]
        code_url: String,

        #[observable(default = None)]
        code_picture: Option<ImageSource>,

        #[observable(default = 0.0f32)]
        code_size: f32,

        #[observable(default = Vec::new())]
        devices: Vec<DeviceItemViewModel>,

        #[observable(default = false)]
        has_devices: bool,

        #[observable(default = String::new())]
        relay_text: String,

        #[observable(default = String::new())]
        usage_text: String,

        #[observable(default = false)]
        has_usage: bool,

        #[observable(default = String::new())]
        code_input: String,

        #[observable(default = String::new())]
        note: String,

        #[observable(default = false)]
        has_note: bool,

        #[observable(default = String::new())]
        total_text: String,

        #[observable(default = Vec::new())]
        records: Vec<RecordItemViewModel>,

        #[observable(default = false)]
        has_records: bool,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(128, 128, 128, 48))))]
        divider_brush: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(245, 158, 11, 32))))]
        notice_fill: BrushStyle,

        #[observable(default = BrushStyle::Value(Brush::Solid(Color::rgba(245, 158, 11, 140))))]
        notice_border: BrushStyle,
    }

    impl PhoneViewModel {
        fn apply(&self, snap: &UiSnapshot) {
            let link = &snap.link;
            is_running = snap.phase == crate::service::ServerPhase::Running;
            if let Some((id, name)) = &link.paired {
                paired_id = id.clone();
                paired_text = format!("新しいデバイスを登録しました: {name}");
            }
            has_paired = link.paired.is_some();
            advise_awake = link.advise_awake && !snap.keep_awake;

            let (text, again) = broker_line(link);
            has_broker_text = !text.is_empty();
            broker_text = text;
            can_reconnect = again;

            let url = link.qr.as_ref().map(|q| q.0.clone()).unwrap_or_default();
            if url != code_url {
                let made = if url.is_empty() { None } else { picture(&url) };
                code_size = made.as_ref().map_or(0.0, |m| m.1);
                has_code = made.is_some();
                code_picture = made.map(|m| m.0);
                code_url = url;
            }

            relay_text = relay_line(link.relay.as_ref());
            let usage = usage_line(link.relay.as_ref());
            has_usage = !usage.is_empty();
            usage_text = usage;
            if let Some(text) = &snap.note {
                note = text.clone();
                has_note = true;
            }

            let first = period(Utc::now());
            let month: Vec<_> = snap.records.iter().filter(|r| r.until >= first).collect();
            total_text = format!("{}から: {}", day(first), ways(month.iter().copied()));

            let was = devices.clone();
            for (i, d) in link.devices.iter().enumerate() {
                let item = if i < was.len() {
                    was[i].clone()
                } else {
                    let created = DeviceItemViewModel::new();
                    devices.push(created.clone());
                    created
                };
                let state = if d.online { "接続中".to_string() } else { format!("最後に使った日: {}", day(d.used)) };
                item.set_id(d.id.clone());
                item.set_title(d.name.clone());
                item.set_detail(format!("{state} / 今月 {}", ways(month.iter().copied().filter(|r| r.device == d.id))));
            }
            while devices.len() > link.devices.len() {
                let last = devices.len() - 1;
                devices.remove(last);
            }
            has_devices = !devices.is_empty();

            let was = records.clone();
            for (i, r) in snap.records.iter().rev().take(RECORDS).enumerate() {
                let item = if i < was.len() {
                    was[i].clone()
                } else {
                    let created = RecordItemViewModel::new();
                    records.push(created.clone());
                    created
                };
                // Only the newest connection of a device can still be there.
                let newest = snap.records.iter().rev().find(|o| o.device == r.device).is_some_and(|o| o.began == r.began);
                item.set_title(record_title(r));
                item.set_detail(record_detail(r, newest && link.devices.iter().any(|d| d.id == r.device && d.online)));
            }
            while records.len() > snap.records.len().min(RECORDS) {
                let last = records.len() - 1;
                records.remove(last);
            }
            has_records = !records.is_empty();
        }

        fn show_code(&self) {
            send_command(Command::ShowCode);
        }
        fn hide_code(&self) {
            send_command(Command::HideCode);
        }
        fn reconnect(&self) {
            send_command(Command::Reconnect);
        }
        fn keep_awake(&self) {
            send_command(Command::KeepAwake(true));
            send_command(Command::SeenPhone);
        }
        fn seen(&self) {
            send_command(Command::SeenPhone);
        }
        fn revoke_paired(&self) {
            send_command(Command::RevokeDevice(paired_id.clone()));
        }
        fn register(&self) {
            let code = code_input.trim().to_string();
            if code.is_empty() {
                return;
            }
            code_input = String::new();
            note = "確認しています...".to_string();
            has_note = true;
            send_command(Command::RegisterCode(code));
        }
        fn check(&self) {
            note = "確認しています...".to_string();
            has_note = true;
            send_command(Command::CheckRelay);
        }
    }
}

#[elwindui::component(inherits Grid)]
struct DeviceRow {
    #[bindable]
    item: Rc<DeviceItemViewModel>,

    body: view! {
        columns: vec![GridLength::Star(1.0), GridLength::Auto]
        column_spacing: 8.0

        VerticalLayout {
            Grid::column: 0
            spacing: 2.0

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
        Button {
            Grid::column: 1
            vertical_alignment: VerticalAlignment::Center
            text: "許可を解除"
            role: elwindui::core::ui::ButtonRole::Destructive
            on_click: item.revoke
        }
    },
}

#[elwindui::component]
impl DeviceRow {}

#[elwindui::component(inherits VerticalLayout)]
struct RecordRow {
    #[bindable]
    item: Rc<RecordItemViewModel>,

    body: view! {
        spacing: 1.0

        TextBlock {
            text: item.title
            font_size: 12.0
            text_wrapping: TextWrapping::Wrap
        }
        TextBlock {
            text: item.detail
            font_size: 11.0
            opacity: 0.65
            text_wrapping: TextWrapping::Wrap
        }
    },
}

#[elwindui::component]
impl RecordRow {}

fn on_unmount() {
    with_runtime(|r| r.phone_window.take());
    // Nobody can see the code any more, so nobody shall use it.
    send_command(Command::HideCode);
    send_command(Command::SeenPhone);
    hide_from_dock();
}

#[elwindui::component(inherits Window)]
pub struct PhoneWindow {
    #[bindable]
    vm: Rc<PhoneViewModel>,

    body: view! {
        on_unmount: { on_unmount(); }

        title: "SoraotoSoundServer — デバイスを追加"
        width: 460.0
        height: 660.0
        content: Grid {
            rows: vec![GridLength::Star(1.0)]
            columns: vec![GridLength::Star(1.0)]

            ScrollView {
                content: VerticalLayout {
                    margin: 18.0
                    spacing: 14.0

                    if vm.has_paired {
                        Grid {
                            columns: vec![GridLength::Star(1.0)]

                            Rectangle {
                                fill: vm.notice_fill
                                stroke: vm.notice_border
                                stroke_width: 1.0
                                corner_radius: 8.0
                            }
                            VerticalLayout {
                                margin: 12.0
                                spacing: 8.0

                                TextBlock {
                                    text: vm.paired_text
                                    font_size: 13.0
                                    font_weight: FontWeight::SEMI_BOLD
                                    text_wrapping: TextWrapping::Wrap
                                }
                                TextBlock {
                                    text: "このデバイスは、外出先からもこのコンピューターの音源を使用できます。心当たりがない場合は、許可を解除してください。"
                                    font_size: 11.5
                                    opacity: 0.75
                                    text_wrapping: TextWrapping::Wrap
                                }
                                HorizontalLayout {
                                    spacing: 8.0
                                    Button {
                                        text: "許可を解除"
                                        role: elwindui::core::ui::ButtonRole::Destructive
                                        on_click: vm.revoke_paired
                                    }
                                    Button {
                                        text: "OK"
                                        on_click: vm.seen
                                    }
                                }
                            }
                        }
                    }

                    if vm.advise_awake {
                        Grid {
                            columns: vec![GridLength::Star(1.0)]

                            Rectangle {
                                fill: vm.notice_fill
                                stroke: vm.notice_border
                                stroke_width: 1.0
                                corner_radius: 8.0
                            }
                            VerticalLayout {
                                margin: 12.0
                                spacing: 8.0

                                TextBlock {
                                    text: "スリープ中は、他のデバイスから接続できません。サーバーの起動中は、スリープを防止できます。"
                                    font_size: 11.5
                                    text_wrapping: TextWrapping::Wrap
                                }
                                HorizontalLayout {
                                    Button {
                                        text: "起動中はスリープを防止"
                                        on_click: vm.keep_awake
                                    }
                                }
                            }
                        }
                    }

                    if vm.has_broker_text {
                        VerticalLayout {
                            spacing: 6.0
                            TextBlock {
                                text: vm.broker_text
                                font_size: 12.0
                                text_wrapping: TextWrapping::Wrap
                            }
                            if vm.can_reconnect {
                                HorizontalLayout {
                                    Button {
                                        text: "このコンピューターで再接続"
                                        on_click: vm.reconnect
                                    }
                                }
                            }
                        }
                    }

                    if vm.has_code {
                        VerticalLayout {
                            spacing: 8.0

                            Image {
                                source: vm.code_picture
                                width: vm.code_size
                                height: vm.code_size
                                horizontal_alignment: HorizontalAlignment::Center
                            }
                            TextBlock {
                                text: "追加するデバイスのカメラで読み取ってください。有効期限は5分で、1台だけ登録できます。"
                                font_size: 11.5
                                opacity: 0.75
                                text_wrapping: TextWrapping::Wrap
                            }
                            TextBlock {
                                text: "他の人に見せないでください。"
                                font_size: 11.5
                                opacity: 0.75
                                text_wrapping: TextWrapping::Wrap
                            }
                            Button {
                                horizontal_alignment: HorizontalAlignment::Center
                                text: "QRコードを非表示"
                                on_click: vm.hide_code
                            }
                        }
                    } else {
                        VerticalLayout {
                            spacing: 8.0
                            TextBlock {
                                text: "スマートフォンなどのWeb Playerから、外出先でもこのコンピューターの音源を使用できます。"
                                font_size: 12.0
                                text_wrapping: TextWrapping::Wrap
                            }
                            HorizontalLayout {
                                Button {
                                    text: "QRコードを表示"
                                    role: elwindui::core::ui::ButtonRole::Primary
                                    enabled: vm.is_running
                                    on_click: vm.show_code
                                }
                            }
                        }
                    }

                    Rectangle {
                        height: 1.0
                        fill: vm.divider_brush
                    }

                    TextBlock {
                        text: "登録済みのデバイス"
                        font_size: 12.5
                        font_weight: FontWeight::SEMI_BOLD
                    }
                    if vm.has_devices {
                        VerticalLayout {
                            spacing: 8.0
                            for device in vm.devices {
                                DeviceRow {
                                    item: device
                                }
                            }
                        }
                    } else {
                        TextBlock {
                            text: "まだありません"
                            font_size: 12.0
                            opacity: 0.65
                        }
                    }

                    Rectangle {
                        height: 1.0
                        fill: vm.divider_brush
                    }

                    TextBlock {
                        text: "中継(TURN。直接接続できないときに使用します。上限があるのは中継だけです)"
                        font_size: 12.5
                        font_weight: FontWeight::SEMI_BOLD
                    }
                    TextBlock {
                        text: vm.relay_text
                        font_size: 12.0
                        text_wrapping: TextWrapping::Wrap
                    }
                    if vm.has_usage {
                        TextBlock {
                            text: vm.usage_text
                            font_size: 12.0
                            text_wrapping: TextWrapping::Wrap
                        }
                    }
                    Grid {
                        columns: vec![GridLength::Star(1.0), GridLength::Auto, GridLength::Auto]
                        column_spacing: 8.0

                        TextBox {
                            text <=> vm.code_input
                            Grid::column: 0
                            vertical_alignment: VerticalAlignment::Center
                            placeholder: "登録コード"
                            max_length: Some(64)
                        }
                        Button {
                            Grid::column: 1
                            vertical_alignment: VerticalAlignment::Center
                            text: "登録"
                            enabled: vm.is_running
                            on_click: vm.register
                        }
                        Button {
                            Grid::column: 2
                            vertical_alignment: VerticalAlignment::Center
                            text: "状態を確認"
                            enabled: vm.is_running
                            on_click: vm.check
                        }
                    }
                    if vm.has_note {
                        TextBlock {
                            text: vm.note
                            font_size: 11.5
                            opacity: 0.75
                            text_wrapping: TextWrapping::Wrap
                        }
                    }

                    Rectangle {
                        height: 1.0
                        fill: vm.divider_brush
                    }

                    TextBlock {
                        text: "接続履歴(このコンピューターだけに保存されます)"
                        font_size: 12.5
                        font_weight: FontWeight::SEMI_BOLD
                    }
                    TextBlock {
                        text: vm.total_text
                        font_size: 12.0
                        text_wrapping: TextWrapping::Wrap
                    }
                    if vm.has_records {
                        VerticalLayout {
                            spacing: 8.0
                            for record in vm.records {
                                RecordRow {
                                    item: record
                                }
                            }
                        }
                    }
                }
            }
        }
    },
}

#[elwindui::component]
impl PhoneWindow {}

pub fn show(vm: &Rc<PhoneViewModel>) {
    let open = with_runtime(|r| r.phone_window.clone());
    let window = open.unwrap_or_else(|| {
        let window = elwindui::new!(PhoneWindow(vm: vm.clone()));
        with_runtime(|r| {
            r.phone_window = Some(window.clone());
            None::<()>
        });
        window.show();
        system::center(&window.base);
        window
    });
    system::activate_app();
    window.base.activate();
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use server::link::{DeviceInfo, Usage};

    #[test]
    fn the_lines_say_what_is_there() {
        let at = |m, d| Utc.with_ymd_and_hms(2027, m, d, 12, 0, 0).unwrap();
        let begins = |t| DateTime::<Utc>::from_timestamp_millis(period(t) as i64).unwrap().to_string();
        assert_eq!([begins(at(1, 5)), begins(at(3, 28)), begins(at(3, 27))], ["2026-12-28 00:00:00 UTC", "2027-03-28 00:00:00 UTC", "2027-02-28 00:00:00 UTC"]);
        assert_eq!([size(0), size(1500), size(2_000_000), size(10_000_000_000)], ["0", "1.5 KB", "2.0 MB", "10.00 GB"]);
        let noon = at(3, 28).timestamp_millis() as u64;
        let relay = RelayStatus { reason: None, usage: Some(Usage { used: 1_200_000_000, cap: 10_000_000_000, until: noon }) };
        assert!(usage_line(Some(&relay)).starts_with("中継(TURN)の今月の使用量(推計): 1.20 GB / 上限 10.00 GB。3月2"));
        assert_eq!(relay_line(Some(&relay)), "使用できます");
        let mut link = LinkInfo::default();
        assert_eq!(summary(&link), "登録済みのデバイスはありません");
        link.devices.push(DeviceInfo { id: "a".into(), name: "iPhone".into(), added: 1, used: noon, online: true });
        assert_eq!(summary(&link), "登録済みのデバイス: 1台(接続中 1台)");
        link.broker = Broker::Moved;
        assert!(broker_line(&link).1 && summary(&link).contains("切断"));
        let r = Record { device: "a".into(), name: "iPhone".into(), began: noon, until: noon + 60_000, end: None, lan: Bytes { sent: 2_000_000, received: 1000 }, ..Default::default() };
        assert_eq!(record_detail(&r, true), "同じLAN: 送信 2.0 MB・受信 1.0 KB / 接続中");
        assert_eq!(ways([&r, &r].into_iter()), "4.0 MB(同じLAN 4.0 MB、直接 0、中継 0)");
    }
}
