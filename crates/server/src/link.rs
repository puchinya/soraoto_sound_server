//! Devices that come from elsewhere (spec §71.9): the line to the broker, and the handshake through it.
//! The broker is only there when somebody can come, and it cannot read what they say.
use crate::{
    App, News,
    devices::{Devices, Grant},
    line,
    rtc::{self, Made, Rtc},
    seal::{self, Key, Seal},
    shelf::{hex, now},
    traffic::{Bytes, Record, Route, Traffic},
};
use futures_util::{SinkExt, StreamExt};
use protocol::{Failure, Value, map, status};
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinSet,
    time::{Instant, interval, sleep, timeout, timeout_at},
};
use tokio_tungstenite::{
    Connector, connect_async_tls_with_config,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};

/// Handshakes at once, and how long one may take.
const SHAKES: usize = 4;
const SHAKE: Duration = Duration::from_secs(30);
const QR: Duration = Duration::from_secs(300);
const PING: Duration = Duration::from_secs(30);
/// How long the broker stays after somebody asked it.
const HOLD: Duration = Duration::from_secs(30);
const ANSWER: Duration = Duration::from_secs(12);
const STUN: &str = "stun:stun.cloudflare.com:3478";
const UNREACHABLE: &str = "unreachable";

/// How the line to the broker is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Broker {
    /// Nobody needs it.
    #[default]
    Off,
    Connecting,
    Ready,
    /// Why it broke off. It tries again by itself.
    Lost(String),
    /// Another program is the owner of the room now. Only the user can take it back.
    Replaced,
    /// Another sound server uses the code now. Only the user can connect again.
    Moved,
}
/// Whether devices may use a relay, and how much of it (spec §71.9).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelayStatus {
    /// Why there is none.
    pub reason: Option<String>,
    pub usage: Option<Usage>,
}
/// An estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub cap: u64,
    /// When the next month begins, in milliseconds since 1970.
    pub until: u64,
}
impl RelayStatus {
    fn read(v: &Value) -> Self {
        let number = |v: &Value, key: &str| v.get(key).int().and_then(|n| u64::try_from(n).ok());
        let u = v.get("usage");
        let usage = || Some(Usage { used: number(u, "used")?, cap: number(u, "cap")?, until: number(u, "until")? });
        Self { reason: v.get("relay").text().map(str::to_string), usage: usage() }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub added: u64,
    pub used: u64,
    pub online: bool,
}
/// What the user sees of all this.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkInfo {
    pub broker: Broker,
    /// None before the broker said it.
    pub relay: Option<RelayStatus>,
    /// The address in the QR code, and when it ends.
    pub qr: Option<(String, u64)>,
    pub devices: Vec<DeviceInfo>,
    /// The ID and the name of a device that came in just now, until the user has seen it.
    pub paired: Option<(String, String)>,
    /// The first device is here, but the computer may fall asleep.
    pub advise_awake: bool,
}

/// The rows of a QR code. True is dark.
pub fn qr(url: &str) -> Vec<Vec<bool>> {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(url, qrcode::EcLevel::M) else { return Vec::new() };
    let dark: Vec<bool> = code.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect();
    dark.chunks(code.width()).map(<[bool]>::to_vec).collect()
}

struct Code {
    secret: [u8; 16],
    ends: Instant,
    until: u64,
    /// The line that uses it.
    user: Option<u64>,
}
#[derive(Default)]
struct State {
    broker: Broker,
    relay: Option<RelayStatus>,
    qr: Option<Code>,
    hold: Option<Instant>,
    online: Vec<Arc<Phone>>,
    paired: Option<(String, String)>,
    advise_awake: bool,
}
/// Something that only the broker can answer.
enum Ask {
    /// The servers for a device. The answer is a `RelayV1`.
    Relay(oneshot::Sender<Value>),
    Status(oneshot::Sender<Value>),
    Code(String, oneshot::Sender<Value>),
}

pub struct Link {
    pub devices: Devices,
    pub traffic: Traffic,
    /// The addresses of the broker and of the site.
    place: Mutex<(String, String)>,
    /// Whether devices may come at all. Without it nothing goes to the broker.
    on: AtomicBool,
    state: Mutex<State>,
    /// Something about who needs the broker is different.
    changed: Notify,
    asks: mpsc::UnboundedSender<Ask>,
    asked: Mutex<Option<mpsc::UnboundedReceiver<Ask>>>,
    next: AtomicU64,
    /// Active device lines that have yet to write their closing traffic record.
    serving: AtomicUsize,
    drained: Notify,
}
impl Link {
    pub fn new(devices: Devices, traffic: Traffic, broker: String, site: String, on: bool) -> Self {
        let (asks, asked) = mpsc::unbounded_channel();
        Self {
            devices,
            traffic,
            place: Mutex::new((broker, site)),
            on: AtomicBool::new(on),
            state: Mutex::default(),
            changed: Notify::new(),
            asks,
            asked: Mutex::new(Some(asked)),
            next: AtomicU64::new(1),
            serving: AtomicUsize::new(0),
            drained: Notify::new(),
        }
    }
    /// Waits for active device lines to flush their closing traffic records on shutdown.
    pub async fn wait_drained(&self, limit: Duration) {
        let _ = timeout(limit, async {
            loop {
                let notified = self.drained.notified();
                if self.serving.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }
    /// Uses another broker and site from now on. The devices that are here stay.
    pub fn go(&self, app: &App, broker: String, site: String) {
        *self.place.lock().unwrap() = (broker, site);
        // The code is for the other site, and what the other broker said is not true here.
        self.want(app, |s| (s.qr, s.hold, s.relay) = (None, None, None));
    }
    fn is_on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }
    /// Lets devices come, or leaves the broker. The lines that are there hear of it from `News::WebRtcOff`.
    pub fn switch(&self, app: &App, on: bool) {
        self.on.store(on, Ordering::SeqCst);
        self.want(app, |s| (s.qr, s.hold) = (None, None));
    }
    fn broker(&self) -> String {
        self.place.lock().unwrap().0.clone()
    }
    pub fn info(&self) -> LinkInfo {
        let site = self.place.lock().unwrap().1.clone();
        let s = self.state.lock().unwrap();
        let devices = self.devices.list().into_iter().map(|d| DeviceInfo { online: s.online.iter().any(|p| p.id == d.id), id: d.id, name: d.name, added: d.added, used: d.used }).collect();
        let qr = s.qr.as_ref().filter(|q| q.ends > Instant::now()).map(|q| (format!("{site}#pair=1.{}.{}", seal::text(&self.devices.room()), seal::text(&q.secret)), q.until));
        LinkInfo { broker: s.broker.clone(), relay: s.relay.clone(), qr, devices, paired: s.paired.clone(), advise_awake: s.advise_awake }
    }
    fn set(&self, app: &App, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        app.tell(News::Link);
    }
    /// The user wants the broker, so a line that another one took may be taken back.
    fn want(&self, app: &App, f: impl FnOnce(&mut State)) {
        self.set(app, |s| {
            if matches!(s.broker, Broker::Replaced | Broker::Moved) {
                s.broker = Broker::Off;
            }
            f(s);
        });
        self.changed.notify_one();
    }
    fn wanted(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        if s.qr.as_ref().is_some_and(|q| q.ends <= now) {
            s.qr = None;
        }
        self.is_on() && !matches!(s.broker, Broker::Replaced | Broker::Moved) && (s.qr.is_some() || s.hold.is_some_and(|h| h > now) || !self.devices.is_empty())
    }
    /// Shows a new QR code. The last one is worth nothing any more.
    pub fn show_code(&self, app: &App) {
        if !self.is_on() {
            return;
        }
        let code = Code { secret: seal::random(), ends: Instant::now() + QR, until: now() + QR.as_millis() as u64, user: None };
        self.want(app, |s| (s.qr, s.paired) = (Some(code), None));
        // Nothing else says that its time is over.
        let news = app.news.clone();
        tokio::spawn(async move {
            sleep(QR + Duration::from_millis(10)).await;
            let _ = news.send(News::Link);
        });
    }
    pub fn hide_code(&self, app: &App) {
        self.set(app, |s| s.qr = None);
        self.changed.notify_one();
    }
    pub fn reconnect(&self, app: &App) {
        self.want(app, |_| ());
    }
    /// The user has seen who came in, and the advice.
    pub fn seen(&self, app: &App) {
        self.set(app, |s| (s.paired, s.advise_awake) = (None, false));
    }

    async fn ask(&self, app: &App, make: impl FnOnce(oneshot::Sender<Value>) -> Ask) -> Option<Value> {
        if !self.is_on() {
            return None;
        }
        let (to, answer) = oneshot::channel();
        self.state.lock().unwrap().hold = Some(Instant::now() + HOLD);
        let _ = self.asks.send(make(to));
        self.changed.notify_one();
        let answer = timeout(ANSWER, answer).await.ok().and_then(Result::ok);
        app.tell(News::Link);
        answer
    }
    /// A `RelayV1`. Without the broker a device can still come directly.
    pub async fn relay(&self, app: &App) -> Value {
        let none = || map! { "servers" => vec![map! { "urls" => vec![Value::from(STUN)], "username" => Value::Null, "credential" => Value::Null }], "until" => Value::Null, "reason" => UNREACHABLE };
        self.ask(app, Ask::Relay).await.unwrap_or_else(none)
    }
    /// A `RelayStatusV1`.
    pub async fn status(&self, app: &App) -> Value {
        match self.ask(app, Ask::Status).await {
            Some(v) => v,
            None => map! { "relay" => UNREACHABLE, "usage" => Value::Null },
        }
    }
    /// Uses the code that the user got from the owner of the broker. The reason says why it does not work.
    pub async fn register(&self, app: &App, code: &str) -> Result<(), String> {
        self.want(app, |_| ());
        let v = self.ask(app, |to| Ask::Code(code.trim().to_string(), to)).await.ok_or(UNREACHABLE)?;
        if !v.get("code").bool() {
            return Err(v.get("reason").text().unwrap_or("wrong").to_string());
        }
        self.status(app).await;
        Ok(())
    }

    pub fn revoke(&self, app: &App, id: &str) -> io::Result<bool> {
        let was = self.devices.revoke(id)?;
        self.set(app, |s| {
            if s.paired.as_ref().is_some_and(|p| p.0 == id) {
                s.paired = None;
            }
        });
        self.changed.notify_one();
        Ok(was)
    }
    /// The device has kept its keys, so it is one of ours from now on.
    pub fn confirm(&self, app: &App, phone: &Phone) -> Result<(), Failure> {
        let mut pending = phone.pending.lock().unwrap();
        let Some(grant) = &*pending else { return Ok(()) };
        let mut s = self.state.lock().unwrap();
        let good = match phone.kind {
            Way::Pair => s.qr.as_ref().is_some_and(|q| q.user == Some(phone.n) && q.ends > Instant::now()),
            Way::Registration => self.devices.registration_key() == phone.used,
            Way::Device => true,
        };
        if !good {
            return Err(Failure::new(status::BAD_STATE, "the code for this device has ended"));
        }
        let first = self.devices.is_empty();
        self.devices.add(grant, &phone.name)?;
        if phone.kind == Way::Pair {
            s.qr = None;
        }
        s.paired = Some((phone.id.clone(), phone.name.clone()));
        s.advise_awake = first && !app.config.keep_awake() && self.devices.advise();
        *pending = None;
        drop(s);
        app.tell(News::Link);
        Ok(())
    }
    /// Lets the device in. Its last line goes, and there are not too many.
    fn enter(&self, app: &App, phone: &Arc<Phone>) -> bool {
        // It may have lost its permission in the meantime.
        let mut good = phone.is_new() || self.devices.key(&phone.id).is_some();
        if !good {
            return false;
        }
        self.set(app, |s| {
            // Whoever is here before it is switched off hears of it.
            good = self.is_on();
            if !good {
                return;
            }
            s.online.retain(|p| p.id != phone.id || {
                p.over.notify_one();
                false
            });
            good = s.online.len() < app.config.devices();
            if good {
                s.online.push(phone.clone());
            }
        });
        good
    }
    fn leave(&self, app: &App, phone: &Phone) {
        self.set(app, |s| s.online.retain(|p| p.n != phone.n));
    }
    fn full(&self, app: &App, id: &str) -> bool {
        self.state.lock().unwrap().online.iter().filter(|p| p.id != id).count() >= app.config.devices()
    }
}

/// The key that a device used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Pair,
    Registration,
    Device,
}
/// A device on its line.
pub struct Phone {
    n: u64,
    /// The ID of its permission, also of one that it gets only now.
    pub id: String,
    pub name: String,
    kind: Way,
    /// The registration key of then.
    used: Key,
    /// What it gets, until it has kept it.
    pending: Mutex<Option<Grant>>,
    pub rtc: Arc<Rtc>,
    /// The call that asked to look for the ways again, and its offer.
    again: Mutex<Option<(u32, String)>>,
    channel: OnceLock<rtc::Channel>,
    over: Notify,
    sent: AtomicU64,
    received: AtomicU64,
}
impl Phone {
    pub fn is_new(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }
    pub fn grant(&self) -> Option<Value> {
        self.pending.lock().unwrap().as_ref().map(Grant::value)
    }
    /// The answer to an offer. The offer itself is taken when the device has the answer.
    pub async fn restart(&self, call: u32, offer: String) -> Option<String> {
        let answer = self.rtc.answer_again().await?;
        *self.again.lock().unwrap() = Some((call, offer));
        Some(answer)
    }
    /// The answer of this call has gone out.
    pub fn answered(self: &Arc<Self>, call: u32) {
        let Some((_, offer)) = self.again.lock().unwrap().take_if(|a| a.0 == call) else { return };
        let (own, all) = (self.clone(), self.sent.load(Ordering::Relaxed));
        tokio::spawn(async move {
            let Some(channel) = own.channel.get() else { return };
            // Everything up to the answer has to be there. What comes after it may still be on its way.
            let there = async {
                while channel.outstanding_bytes().await.is_ok_and(|waits| own.sent.load(Ordering::Relaxed).saturating_sub(waits as u64) < all) {
                    sleep(Duration::from_millis(20)).await;
                }
            };
            let _ = timeout(Duration::from_secs(5), there).await;
            let _ = own.rtc.restart(offer).await;
        });
    }
    /// A newer line of the same device is there.
    pub async fn over(&self) {
        self.over.notified().await
    }
}

// The line to the broker

enum End {
    /// Nobody needs it.
    Unwanted,
    /// Another broker is used now.
    Elsewhere,
    Lost(String),
    Replaced,
    Moved,
}
type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The provider has to be said, as the programs that we build together have two of them.
#[allow(deprecated)]
static TLS: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider())).with_safe_default_protocol_versions().expect("the versions of the provider");
    Arc::new(config.with_root_certificates(roots).with_no_client_auth())
});

/// Keeps the line to the broker as long as somebody needs it, and lets go of what is old once a day.
pub async fn keep(app: Arc<App>) {
    let sounds = async {
        let mut look = interval(Duration::from_secs(20));
        loop {
            look.tick().await;
            app.sounds.tidy(crate::sounds::STAYS);
        }
    };
    let tidy = async {
        let mut day = interval(Duration::from_secs(86_400));
        loop {
            day.tick().await;
            old(&app);
        }
    };
    tokio::join!(tidy, sounds, stay(app.clone()));
}
async fn stay(app: Arc<App>) {
    let link = &app.link;
    let Some(mut asked) = link.asked.lock().unwrap().take() else { return };
    let mut failures = 0u32;
    loop {
        while !link.wanted() {
            let now = link.state.lock().unwrap().broker.clone();
            let taken = matches!(now, Broker::Replaced | Broker::Moved);
            let silent = taken || !link.is_on();
            if !taken && now != Broker::Off {
                link.set(&app, |s| s.broker = Broker::Off);
            }
            tokio::select! {
                _ = link.changed.notified() => {}
                // Whoever asks without being allowed to connect hears nothing, and so knows it.
                Some(ask) = asked.recv(), if silent => drop(ask),
            }
        }
        link.set(&app, |s| s.broker = Broker::Connecting);
        let began = Instant::now();
        let end = talk(&app, &mut asked).await;
        if began.elapsed() > Duration::from_secs(60) {
            failures = 0;
        }
        match end {
            End::Unwanted => failures = 0,
            End::Elsewhere => {
                failures = 0;
                link.set(&app, |s| s.relay = None);
            }
            End::Replaced => link.set(&app, |s| (s.broker, s.hold) = (Broker::Replaced, None)),
            End::Moved => link.set(&app, |s| (s.broker, s.hold, s.relay) = (Broker::Moved, None, None)),
            End::Lost(why) => {
                link.set(&app, |s| s.broker = Broker::Lost(why));
                let wait = Duration::from_secs(1 << failures.min(6)).min(Duration::from_secs(60)) + Duration::from_millis(u16::from_le_bytes(seal::random()) as u64 / 64);
                failures += 1;
                tokio::select! { _ = sleep(wait) => {}, _ = link.changed.notified() => {} }
            }
        }
    }
}
/// Forgets the devices that were not here for a long time, and old records.
fn old(app: &App) {
    for id in app.link.devices.forget(now()).unwrap_or_default() {
        app.tell(News::Revoked(id));
    }
    let _ = app.link.traffic.tidy();
}

async fn talk(app: &Arc<App>, asked: &mut mpsc::UnboundedReceiver<Ask>) -> End {
    let link = &app.link;
    let lost = |why: &str| End::Lost(why.to_string());
    let broker = link.broker();
    let url = format!("{}/v1/rooms/{}/owner", broker.trim_end_matches('/'), seal::text(&link.devices.room()));
    let connect = async {
        let request = url.into_client_request().map_err(|e| e.to_string())?;
        let connector = Connector::Rustls(TLS.clone());
        let (mut ws, _) = connect_async_tls_with_config(request, None, true, Some(connector)).await.map_err(|e| e.to_string())?;
        ws.send(Frame::Binary(map! { "own" => link.devices.secret().to_vec() }.encode().into())).await.map_err(|e| e.to_string())?;
        Ok::<Socket, String>(ws)
    };
    let mut ws = match timeout(Duration::from_secs(15), connect).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => return End::Lost(e),
        Err(_) => return lost("the broker does not answer"),
    };
    let (out, mut outs) = mpsc::unbounded_channel::<Value>();
    let mut devices: HashMap<u32, mpsc::UnboundedSender<Vec<u8>>> = HashMap::new();
    let (mut relays, mut next) = (HashMap::<u32, oneshot::Sender<Value>>::new(), 0u32);
    let (mut statuses, mut codes) = (VecDeque::<oneshot::Sender<Value>>::new(), VecDeque::<oneshot::Sender<Value>>::new());
    // They end with this line, but not the devices that came in through them.
    let mut shakes = JoinSet::new();
    let (mut ready, mut heard) = (false, Instant::now());
    let mut ping = interval(PING);
    loop {
        tokio::select! {
            frame = ws.next() => {
                heard = Instant::now();
                let bytes = match frame {
                    Some(Ok(Frame::Binary(b))) => b,
                    Some(Ok(Frame::Close(c))) => return match c.map(|c| u16::from(c.code)) {
                        Some(4409) => End::Replaced,
                        Some(4410) => End::Moved,
                        Some(code) => End::Lost(format!("the broker closed the line: {code}")),
                        None => lost("the broker closed the line"),
                    },
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return End::Lost(e.to_string()),
                    None => return lost("the line broke off"),
                };
                let Ok(v) = Value::decode(&bytes) else { return lost("the broker says what nobody understands") };
                let number = |key: &str| v.get(key).int().and_then(|n| u32::try_from(n).ok());
                if *v.get("ready") != Value::Null {
                    ready = true;
                    link.set(app, |s| (s.broker, s.relay) = (Broker::Ready, Some(RelayStatus::read(v.get("ready")))));
                } else if *v.get("status") != Value::Null {
                    link.set(app, |s| s.relay = Some(RelayStatus::read(v.get("status"))));
                    if let Some(to) = statuses.pop_front() {
                        let _ = to.send(v.get("status").clone());
                    }
                } else if let Some(n) = number("joined") {
                    devices.retain(|_, d| !d.is_closed());
                    if devices.len() >= SHAKES {
                        let _ = out.send(say(n, &refuse("busy")));
                        let _ = out.send(map! { "left" => n });
                        continue;
                    }
                    let (to, from) = mpsc::unbounded_channel();
                    devices.insert(n, to);
                    let (app, out) = (app.clone(), out.clone());
                    shakes.spawn(async move {
                        shake(&app, n, from, &out).await;
                        let _ = out.send(map! { "left" => n });
                    });
                } else if let (Some(n), Some(data)) = (number("peer"), v.get("data").bytes()) {
                    if let Some(d) = devices.get(&n) {
                        let _ = d.send(data.to_vec());
                    }
                } else if let Some(n) = number("left") {
                    devices.remove(&n);
                } else if let Some(n) = number("relay") {
                    if let Some(to) = relays.remove(&n) {
                        let _ = to.send(v.get("value").clone());
                    }
                } else if matches!(v.get("code"), Value::Bool(_)) && let Some(to) = codes.pop_front() {
                    let _ = to.send(v);
                }
            }
            Some(v) = outs.recv() => {
                if let Err(e) = ws.send(Frame::Binary(v.encode().into())).await {
                    return End::Lost(e.to_string());
                }
            }
            Some(ask) = asked.recv(), if ready => {
                let v = match ask {
                    // Nobody waits for it any more.
                    Ask::Relay(to) | Ask::Status(to) | Ask::Code(_, to) if to.is_closed() => continue,
                    Ask::Relay(to) => {
                        next += 1;
                        relays.insert(next, to);
                        map! { "relay" => next }
                    }
                    Ask::Status(to) => {
                        statuses.push_back(to);
                        map! { "status" => true }
                    }
                    Ask::Code(code, to) => {
                        codes.push_back(to);
                        map! { "code" => code }
                    }
                };
                let _ = out.send(v);
            }
            Some(_) = shakes.join_next() => {}
            _ = ping.tick() => {
                if heard.elapsed() > PING * 5 / 2 {
                    return lost("the broker is silent");
                }
                if link.broker() != broker {
                    let _ = ws.close(None).await;
                    return End::Elsewhere;
                }
                if !link.wanted() {
                    let _ = ws.close(None).await;
                    return End::Unwanted;
                }
                if let Err(e) = ws.send(Frame::Text("ping".into())).await {
                    return End::Lost(e.to_string());
                }
            }
            _ = link.changed.notified() => {
                if link.broker() != broker {
                    let _ = ws.close(None).await;
                    return End::Elsewhere;
                }
                if !link.wanted() {
                    let _ = ws.close(None).await;
                    return End::Unwanted;
                }
            }
        }
    }
}
fn say(n: u32, v: &Value) -> Value {
    map! { "peer" => n, "data" => v.encode() }
}
fn refuse(why: &str) -> Value {
    map! { "refuse" => why }
}

// The handshake

/// The QR code is free again when a line goes that did not finish.
struct Using(Arc<App>, u64);
impl Drop for Using {
    fn drop(&mut self) {
        if let Some(q) = self.0.link.state.lock().unwrap().qr.as_mut().filter(|q| q.user == Some(self.1)) {
            q.user = None;
        }
    }
}

async fn shake(app: &Arc<App>, n: u32, mut from: mpsc::UnboundedReceiver<Vec<u8>>, out: &mpsc::UnboundedSender<Value>) {
    let ends = Instant::now() + SHAKE;
    let link = &app.link;
    let plain = |v: Value| drop(out.send(say(n, &v)));
    let mut next = async || timeout_at(ends, from.recv()).await.ok().flatten();
    let Some(knock) = next().await.and_then(|b| Value::decode(&b).ok()) else { return };
    if knock.get("version").int() != Some(1) {
        return plain(refuse("version"));
    }
    let (Some(nonce), room) = (knock.get("nonce").bytes().filter(|n| n.len() == 16), link.devices.room()) else { return plain(refuse("version")) };
    let device = knock.get("device").bytes().unwrap_or_default();
    let kind_text = knock.get("kind").text().unwrap_or_default();
    let (kind, key): (Way, Option<Vec<u8>>) = match kind_text {
        "pair" => (Way::Pair, link.state.lock().unwrap().qr.as_ref().filter(|q| q.ends > Instant::now()).map(|q| q.secret.to_vec())),
        "registration" => (Way::Registration, Some(link.devices.registration_key().to_vec())),
        "device" => (Way::Device, link.devices.key(&hex(device)).map(|k| k.to_vec())),
        _ => return plain(refuse("version")),
    };
    let Some(key) = key.filter(|_| (kind == Way::Device) == (device.len() == 16) && (kind == Way::Device || device.is_empty())) else { return plain(refuse("unknown")) };
    let own: [u8; 16] = seal::random();
    let mut seal = Seal::new(&key, nonce, &own, kind_text, &room, device);
    plain(map! { "nonce" => own.to_vec() });

    // From here on only who has the key can say something, and whatever else comes ends it.
    let Some(hello) = next().await.and_then(|b| seal.open(b)).and_then(|b| Value::decode(&b).ok()) else { return };
    let name: String = hello.get("name").text().unwrap_or_default().chars().filter(|c| !c.is_control()).take(64).collect();
    let line = link.next.fetch_add(1, Ordering::Relaxed);
    let pending = (kind != Way::Device).then(Grant::new);
    let id = pending.as_ref().map_or_else(|| hex(device), |g| hex(&g.id));
    let send = |seal: &mut Seal, v: Value| drop(out.send(map! { "peer" => n, "data" => seal.close(&v.encode()) }));
    let read = |seal: &mut Seal, b: Vec<u8>| seal.open(b).and_then(|b| Value::decode(&b).ok());
    if link.full(app, &id) {
        return send(&mut seal, refuse("full"));
    }
    let mut _using = None;
    if kind == Way::Pair {
        {
            let mut s = link.state.lock().unwrap();
            match s.qr.as_mut().filter(|q| q.secret[..] == key[..]) {
                None => return send(&mut seal, refuse("unknown")),
                Some(q) if q.user.is_some() => return send(&mut seal, refuse("busy")),
                Some(q) => q.user = Some(line),
            }
        }
        _using = Some(Using(app.clone(), line));
    }
    let relay = link.relay(app).await;
    // The server needs no relay: it is enough that one side has it.
    let stun = relay.get("servers").list().iter().filter(|s| *s.get("credential") == Value::Null).flat_map(|s| s.get("urls").list()).filter_map(|u| u.text()).map(str::to_string).collect();
    send(&mut seal, map! { "relay" => relay });
    let Some(offer) = next().await.and_then(|b| read(&mut seal, b)).and_then(|v| v.get("offer").text().map(str::to_string)) else { return };
    let Ok(Made { rtc, answer, mut found, mut channel }) = Rtc::answer(offer, stun).await else { return };
    send(&mut seal, map! { "answer" => answer });
    let phone = Arc::new(Phone { n: line, id, name, kind, used: link.devices.registration_key(), pending: Mutex::new(pending), rtc: rtc.clone(), again: Mutex::default(), channel: OnceLock::new(), over: Notify::new(), sent: AtomicU64::new(0), received: AtomicU64::new(0) });
    // Whatever becomes of the broker, the line goes on by itself. It has as long as the handshake to open.
    let task = app.clone();
    let served = tokio::spawn(async move {
        let _using = _using;
        if let Ok(Some(c)) = timeout_at(ends, channel.recv()).await {
            serve(&task, &phone, c).await;
        }
        phone.rtc.close().await;
    });
    let mut more = true;
    loop {
        tokio::select! {
            c = found.recv(), if more => match c {
                Some(Some(c)) => send(&mut seal, map! { "candidate" => c }),
                Some(None) => send(&mut seal, map! { "candidate" => Value::Null }),
                None => more = false,
            },
            b = next() => {
                // The device is there, or gone, or its time is over.
                let Some(b) = b else { return };
                let Some(v) = read(&mut seal, b) else {
                    // Somebody meddles. A line that is there already does not depend on this one any more.
                    if !link.state.lock().unwrap().online.iter().any(|p| p.n == line) {
                        served.abort();
                        rtc.close().await;
                    }
                    return;
                };
                if let Some(c) = v.get("candidate").text().filter(|c| !c.is_empty()) {
                    // One that is of no use harms nobody.
                    let _ = rtc.add(c.to_string()).await;
                }
            }
        }
    }
}
// The line of a device

/// Counts what goes through.
struct Counted<T>(T, Arc<Phone>);
impl line::From for Counted<rtc::From> {
    async fn next(&mut self) -> Option<Vec<u8>> {
        let b = self.0.next().await?;
        self.1.received.fetch_add(b.len() as u64, Ordering::Relaxed);
        Some(b)
    }
}
impl line::To for Counted<rtc::To> {
    async fn room(&mut self, live: bool) -> bool {
        self.0.room(live).await
    }
    async fn send(&mut self, bytes: Vec<u8>) -> bool {
        let n = bytes.len() as u64;
        let sent = self.0.send(bytes).await;
        self.1.sent.fetch_add(if sent { n } else { 0 }, Ordering::Relaxed);
        sent
    }
}

async fn serve(app: &Arc<App>, phone: &Arc<Phone>, channel: rtc::Channel) {
    let (mut to, mut from) = (Counted(rtc::To(channel.clone()), phone.clone()), Counted(rtc::From(channel.clone()), phone.clone()));
    let _ = phone.channel.set(channel.clone());
    let news = app.news.subscribe();
    let Some(peer) = line::greet(app, phone, &mut to, &mut from).await else { return };
    if !app.link.enter(app, phone) {
        return;
    }
    struct ServingGuard(Arc<App>);
    impl Drop for ServingGuard {
        fn drop(&mut self) {
            if self.0.link.serving.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.0.link.drained.notify_waiters();
            }
        }
    }
    app.link.serving.fetch_add(1, Ordering::AcqRel);
    let serving = ServingGuard(app.clone());
    if !phone.is_new() {
        let _ = app.link.devices.uses(&phone.id, &phone.name);
    }
    let _connection = app.connect(&phone.name);
    let began = now();
    let mut meter = Meter { record: Record { device: phone.id.clone(), name: phone.name.clone(), began, until: began, ..Default::default() }, seen: Bytes::default(), route: None };
    let end = tokio::select! {
        end = line::run(app.clone(), peer, to, from, news) => end,
        end = meter.run(app, phone) => end,
    };
    app.link.leave(app, phone);
    meter.look(phone).await;
    meter.record.end = Some(end.to_string());
    let _ = app.link.traffic.put(meter.record);
    app.tell(News::Link);
    drop(serving);
    let _ = channel.close().await;
}
/// Knows how much went on which way.
struct Meter {
    record: Record,
    seen: Bytes,
    route: Option<Route>,
}
impl Meter {
    /// Notes everything once a minute, so that little is lost when the server is killed.
    async fn run(&mut self, app: &App, phone: &Phone) -> &'static str {
        let mut look = interval(Duration::from_secs(2));
        for i in 0u64.. {
            look.tick().await;
            self.look(phone).await;
            if i % 30 == 1 {
                let _ = app.link.traffic.put(self.record.clone());
                app.tell(News::Link);
            }
        }
        unreachable!()
    }
    async fn look(&mut self, phone: &Phone) {
        self.route = phone.rtc.route().await.or(self.route);
        let all = Bytes { sent: phone.sent.load(Ordering::Relaxed), received: phone.received.load(Ordering::Relaxed) };
        self.record.until = now();
        if let Some(route) = self.route {
            self.record.add(route, Bytes { sent: all.sent - self.seen.sent, received: all.received - self.seen.received });
            self.seen = all;
        }
    }
}
