//! A device that comes through a broker of our own, over a real WebRTC line. Nothing leaves the computer.
use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt};
use protocol::{Kind, Message, Value, flow::Inbox, flow::Outbox, instance::*, map, server::*, status};
use server::{
    Options, RunningServer,
    link::Broker as Phase,
    seal::{self, Seal},
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_tungstenite::tungstenite::{
    Message as Frame,
    handshake::server::{Request, Response},
    protocol::{CloseFrame, frame::coding::CloseCode},
};
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit},
    peer_connection::{PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState, RTCPeerConnectionIceEvent, RTCSessionDescription},
};

const WAIT: Duration = Duration::from_secs(10);

// The broker

#[derive(Default)]
struct Room {
    owner: Option<mpsc::UnboundedSender<Frame>>,
    owners: usize,
    devices: HashMap<u32, mpsc::UnboundedSender<Frame>>,
    next: u32,
    code: bool,
}
#[derive(Clone)]
struct Broker {
    room: Arc<Mutex<Room>>,
    port: u16,
}
impl Broker {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let own = Self { room: Arc::default(), port: listener.local_addr().unwrap().port() };
        let broker = own.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                let broker = broker.clone();
                tokio::spawn(async move {
                    let mut path = String::new();
                    #[allow(clippy::result_large_err)]
                    let ws = tokio_tungstenite::accept_hdr_async(s, |r: &Request, a: Response| {
                        path = r.uri().path().to_string();
                        Ok(a)
                    })
                    .await
                    .unwrap();
                    broker.line(ws, path.ends_with("/owner"), path.split('/').nth(3).unwrap().to_string()).await;
                });
            }
        });
        own
    }
    fn status(&self) -> Value {
        let usage = map! { "used" => 5u32, "cap" => 10u32, "until" => 99u32, "checked" => Value::Null };
        if self.room.lock().unwrap().code { map! { "relay" => Value::Null, "usage" => usage } } else { map! { "relay" => "none", "usage" => Value::Null } }
    }
    async fn line(&self, ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, owner: bool, room: String) {
        let (mut to, mut from) = ws.split();
        let (out, mut outs) = mpsc::unbounded_channel::<Frame>();
        tokio::spawn(async move {
            while let Some(f) = outs.recv().await {
                if to.send(f).await.is_err() {
                    return;
                }
            }
            let _ = to.close().await;
        });
        let tell = |v: Value| drop(self.room.lock().unwrap().owner.as_ref().map(|o| o.send(Frame::Binary(v.encode().into()))));
        if owner {
            let Some(Ok(Frame::Binary(b))) = from.next().await else { panic!("no secret") };
            let secret = Value::decode(&b).unwrap().get("own").bytes().unwrap().try_into().unwrap();
            assert_eq!(seal::text(&seal::room(&secret)), room);
            {
                let mut r = self.room.lock().unwrap();
                (r.owner, r.owners) = (Some(out), r.owners + 1);
            }
            tell(map! { "ready" => self.status() });
            while let Some(Ok(f)) = from.next().await {
                let Frame::Binary(b) = f else { continue };
                let v = Value::decode(&b).unwrap();
                if let (Some(n), Some(data)) = (v.get("peer").int(), v.get("data").bytes()) {
                    if let Some(d) = self.room.lock().unwrap().devices.get(&(n as u32)) {
                        let _ = d.send(Frame::Binary(data.to_vec().into()));
                    }
                } else if let Some(n) = v.get("left").int() {
                    self.room.lock().unwrap().devices.remove(&(n as u32));
                } else if let Some(n) = v.get("relay").int() {
                    tell(map! { "relay" => n as u32, "value" => map! { "servers" => Vec::<Value>::new(), "until" => Value::Null, "reason" => "none" } });
                } else if v.get("status").bool() {
                    tell(map! { "status" => self.status() });
                } else if let Some(c) = v.get("code").text() {
                    let good = c == "GOOD";
                    self.room.lock().unwrap().code |= good;
                    tell(map! { "code" => good, "reason" => (!good).then_some("wrong") });
                }
            }
            let mut r = self.room.lock().unwrap();
            (r.owner, r.devices) = (None, HashMap::new());
        } else {
            let n = {
                let mut r = self.room.lock().unwrap();
                r.next += 1;
                let n = r.next;
                r.devices.insert(n, out);
                n
            };
            tell(map! { "joined" => n });
            while let Some(Ok(f)) = from.next().await {
                if let Frame::Binary(b) = f {
                    tell(map! { "peer" => n, "data" => b.to_vec() });
                }
            }
            self.room.lock().unwrap().devices.remove(&n);
            tell(map! { "left" => n });
        }
    }
    fn close_owner(&self, code: u16) {
        let r = self.room.lock().unwrap();
        r.owner.as_ref().unwrap().send(Frame::Close(Some(CloseFrame { code: CloseCode::from(code), reason: "".into() }))).unwrap();
    }
}

// The server

struct Server {
    own: RunningServer,
    broker: Broker,
    home: PathBuf,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}
async fn start(name: &str) -> Server {
    let broker = Broker::start().await;
    let home = std::env::temp_dir().join(format!("sound-link-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.yaml"), format!("webrtc: true\nbroker: ws://127.0.0.1:{}\n", broker.port)).unwrap();
    Server { own: run(&home).await, broker, home }
}
async fn run(home: &PathBuf) -> RunningServer {
    let bin_dir = PathBuf::from(env!("CARGO_BIN_EXE_test-server"));
    let tone = bin_dir.with_file_name(format!("tone{}", std::env::consts::EXE_SUFFIX));
    #[cfg(target_os = "macos")]
    let au_host = Some(bin_dir.with_file_name(format!("soraoto-au{}", std::env::consts::EXE_SUFFIX)));
    #[cfg(not(target_os = "macos"))]
    let au_host = None;
    RunningServer::start(Options { port: Some(0), home: Some(home.clone()), plugins: vec![tone], au_host, ..Default::default() }).await.unwrap()
}
async fn until(what: &str, f: impl Fn() -> bool) {
    timeout(WAIT, async {
        while !f() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}
impl Server {
    fn info(&self) -> server::link::LinkInfo {
        self.own.app.link.info()
    }
    /// The secret in a new QR code, when the broker is there.
    async fn code(&self) -> Vec<u8> {
        self.own.app.link.show_code(&self.own.app);
        until("the broker is ready", || self.info().broker == Phase::Ready).await;
        let url = self.info().qr.unwrap().0;
        assert!(url.starts_with(&format!("https://soraoto.app/#pair=1.{}.", seal::text(&self.own.app.link.devices.room()))));
        let last = url.rsplit('.').next().unwrap().to_string();
        unbase(&last)
    }
}
fn unbase(t: &str) -> Vec<u8> {
    let all = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bits: Vec<u8> = t.bytes().flat_map(|c| { let v = all.iter().position(|a| *a == c).unwrap() as u8; (0..6).rev().map(move |i| v >> i & 1) }).collect();
    bits.chunks_exact(8).map(|b| b.iter().fold(0, |a, b| a << 1 | b)).collect()
}

// The device

struct Handler(mpsc::UnboundedSender<Option<String>>);
#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, e: RTCPeerConnectionIceEvent) {
        let _ = self.0.send(Some(e.candidate.to_json().unwrap().candidate));
    }
    async fn on_ice_gathering_state_change(&self, s: RTCIceGatheringState) {
        if s == RTCIceGatheringState::Complete {
            let _ = self.0.send(None);
        }
    }
}
struct Device {
    pc: Arc<dyn PeerConnection>,
    line: Arc<dyn DataChannel>,
    out: Outbox,
    into: Inbox,
    next: u32,
    answers: Vec<Message>,
}
#[derive(Clone)]
struct Key<'a> {
    kind: &'a str,
    key: Vec<u8>,
    device: Option<Vec<u8>>,
}
/// Comes in as far as it can. An error is the reason of a refusal, or "gone".
async fn come(s: &Server, key: &Key<'_>, meddle: impl Fn(String) -> String) -> Result<Device, String> {
    let room = s.own.app.link.devices.room();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/v1/rooms/{}", s.broker.port, seal::text(&room))).await.unwrap();
    macro_rules! hear {
        () => {
            match timeout(WAIT, ws.next()).await.expect("the server is silent") {
                Some(Ok(Frame::Binary(b))) => b.to_vec(),
                _ => return Err("gone".to_string()),
            }
        };
    }
    let refusal = |v: &Value| v.get("refuse").text().map(str::to_string);
    let nonce: [u8; 16] = seal::random();
    let knock = map! { "version" => 1u32, "kind" => key.kind, "device" => key.device.clone(), "nonce" => nonce.to_vec() };
    ws.send(Frame::Binary(knock.encode().into())).await.unwrap();
    let v = Value::decode(&hear!()).unwrap();
    if let Some(r) = refusal(&v) {
        return Err(r);
    }
    let mut seal = Seal::of_device(&key.key, &nonce, v.get("nonce").bytes().unwrap(), key.kind, &room, key.device.as_deref().unwrap_or_default());
    ws.send(Frame::Binary(seal.close(&map! { "name" => "iPhone" }.encode()).into())).await.unwrap();
    let v = Value::decode(&seal.open(hear!()).unwrap()).unwrap();
    if let Some(r) = refusal(&v) {
        return Err(r);
    }
    assert_eq!(v.get("relay").get("reason").text(), Some("none"));
    let (to, mut found) = mpsc::unbounded_channel();
    // The server tells only its addresses in the network. Windows brings nothing there from the loopback address, and macOS asks the user before a program may listen in the network.
    let place = if cfg!(windows) { "0.0.0.0:0" } else { "127.0.0.1:0" };
    let pc = PeerConnectionBuilder::new().with_configuration(RTCConfigurationBuilder::new().build()).with_handler(Arc::new(Handler(to))).with_udp_addrs(vec![place.to_string()]).build().await.unwrap();
    let pc: Arc<dyn PeerConnection> = Arc::new(pc);
    let line = pc.create_data_channel("line", Some(RTCDataChannelInit::default())).await.unwrap();
    let offer = pc.create_offer(None).await.unwrap();
    let sdp = meddle(offer.sdp.clone());
    pc.set_local_description(offer).await.unwrap();
    ws.send(Frame::Binary(seal.close(&map! { "offer" => sdp }.encode()).into())).await.unwrap();
    let v = Value::decode(&seal.open(hear!()).unwrap()).unwrap();
    pc.set_remote_description(RTCSessionDescription::answer(v.get("answer").text().unwrap().to_string()).unwrap()).await.unwrap();
    let mut more = true;
    let opened = timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                c = found.recv(), if more => {
                    more = !matches!(c, Some(None) | None);
                    ws.send(Frame::Binary(seal.close(&map! { "candidate" => c.flatten() }.encode()).into())).await.unwrap();
                }
                f = ws.next() => {
                    let Some(Ok(Frame::Binary(b))) = f else { continue };
                    let v = Value::decode(&seal.open(b.to_vec()).unwrap()).unwrap();
                    if let Some(c) = v.get("candidate").text() {
                        let _ = pc.add_ice_candidate(RTCIceCandidateInit { candidate: c.into(), sdp_mid: Some("0".into()), sdp_mline_index: Some(0), ..Default::default() }).await;
                    }
                }
                e = line.poll() => match e {
                    Some(DataChannelEvent::OnOpen) => return,
                    Some(_) => {}
                    None => std::future::pending().await,
                }
            }
        }
    })
    .await;
    if opened.is_err() {
        let _ = pc.close().await;
        return Err("no line".into());
    }
    Ok(Device { pc, line, out: Outbox::default(), into: Inbox::new(1 << 30), next: 0, answers: Vec::new() })
}
impl Device {
    async fn flush(&mut self) {
        while let Some(m) = self.out.pop() {
            let _ = self.line.send(BytesMut::from(&m.encode()[..])).await;
        }
    }
    async fn send(&mut self, function: u16, instance: u32, body: Vec<u8>) -> u32 {
        self.next += 1;
        self.out.push(Message::call(function, instance, self.next, body));
        self.flush().await;
        self.next
    }
    /// False when the line is closed.
    async fn step(&mut self) -> bool {
        let b = match timeout(WAIT, self.line.poll()).await.expect("nothing came") {
            Some(DataChannelEvent::OnMessage(m)) => m.data,
            Some(DataChannelEvent::OnClose) | None => return false,
            _ => return true,
        };
        let (whole, back) = self.into.take(Message::decode(&b).unwrap()).unwrap();
        back.into_iter().for_each(|m| self.out.push(m));
        match whole {
            Some(m) if m.kind == Kind::Credit => self.out.credit(m.instance, u32::from_le_bytes(m.body.try_into().unwrap()) as usize),
            Some(m) if m.kind == Kind::Return => self.answers.push(m),
            _ => {}
        }
        self.flush().await;
        true
    }
    async fn answer(&mut self, call: u32) -> Result<Vec<u8>, (i32, String)> {
        loop {
            if let Some(i) = self.answers.iter().position(|m| m.call == call) {
                let m = self.answers.remove(i);
                return if m.status < 0 { Err((m.status, String::from_utf8(m.body).unwrap())) } else { Ok(m.body) };
            }
            assert!(self.step().await, "the line was closed");
        }
    }
    async fn ask(&mut self, function: u16, v: Value) -> Result<Value, (i32, String)> {
        let call = self.send(function, 0, v.encode()).await;
        self.answer(call).await.map(|b| if b.is_empty() { Value::Null } else { Value::decode(&b).unwrap() })
    }
    /// A call to an instance.
    async fn tell(&mut self, function: u16, instance: u32, body: Vec<u8>) -> Result<Vec<u8>, (i32, String)> {
        let call = self.send(function, instance, body).await;
        self.answer(call).await
    }
    /// The next answer to an instance as it came.
    async fn raw(&mut self, function: u16, instance: u32, body: Vec<u8>) -> Message {
        let call = self.send(function, instance, body).await;
        while !self.answers.iter().any(|m| m.call == call) {
            assert!(self.step().await, "the line was closed");
        }
        self.answers.pop().unwrap()
    }
    /// An instance of the test instrument.
    async fn create(&mut self, rate: f64, mode: &str) -> u32 {
        let x = self.ask(CREATE, map! { "plugin" => "tone" }).await.unwrap().get("instance").int().unwrap() as u32;
        let setup = map! { "sample_rate" => rate, "role" => "processor", "process_mode" => mode };
        self.tell(CONTROL, x, [&2i32.to_le_bytes()[..], &setup.encode()].concat()).await.unwrap();
        x
    }
    async fn hello(&mut self) -> Value {
        self.ask(HELLO, map! { "version" => 1u32 }).await.unwrap()
    }
    async fn ends(&mut self) {
        while self.step().await {}
        let _ = self.pc.close().await;
    }
}
fn same(s: String) -> String {
    s
}
/// The keys that a new device gets.
fn keys(hello: &Value) -> (Key<'static>, Key<'static>) {
    let (g, r) = (hello.get("grant"), hello.get("registration"));
    (Key { kind: "device", key: g.get("key").bytes().unwrap().to_vec(), device: Some(g.get("device").bytes().unwrap().to_vec()) }, Key { kind: "registration", key: r.get("key").bytes().unwrap().to_vec(), device: None })
}
fn pair(secret: Vec<u8>) -> Key<'static> {
    Key { kind: "pair", key: secret, device: None }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_pairs_sings_comes_again_and_goes() {
    let s = start("pair").await;
    sleep(Duration::from_millis(300)).await;
    assert!(s.broker.room.lock().unwrap().owners == 0 && s.info().broker == Phase::Off);
    let code = pair(s.code().await);
    let mut a = come(&s, &code, same).await.unwrap();
    let v = a.hello().await;
    let (key, registration) = keys(&v);
    assert_eq!(v.get("registration").get("room").bytes().unwrap(), s.own.app.link.devices.room());
    // Until it has kept its keys, it can do nothing, and nobody else can use the code.
    assert_eq!(a.ask(LIST_PLUGINS, Value::Null).await.unwrap_err().0, status::BAD_STATE);
    assert_eq!(come(&s, &code, same).await.err().unwrap(), "busy");
    assert!(s.info().devices.is_empty() && come(&s, &key, same).await.err().unwrap() == "unknown");
    a.ask(CONFIRM, Value::Null).await.unwrap();
    let info = s.info();
    assert!(info.qr.is_none() && info.devices.len() == 1 && info.devices[0].online && info.advise_awake && info.paired.unwrap().1 == "iPhone");
    assert_eq!(come(&s, &code, same).await.err().unwrap(), "unknown");

    // The same calls as on a WebSocket, also with much to send.
    let v = a.ask(CREATE, map! { "plugin" => "tone" }).await.unwrap();
    let x = v.get("instance").int().unwrap() as u32;
    let setup = [&2i32.to_le_bytes()[..], &map! { "sample_rate" => 48000.0, "role" => "processor" }.encode()].concat();
    let call = a.send(protocol::instance::CONTROL, x, setup).await;
    a.answer(call).await.unwrap();
    let note = map! { "start" => 0u32, "end" => 48000u32, "pitch" => 60.0, "velocity" => 1.0, "lyric" => map! { "reading" => "long" } };
    let call = a.send(RENDER, x, map! { "sample_rate" => 48000.0, "length" => 48000u32, "notes" => vec![note] }.encode()).await;
    assert_eq!(a.answer(call).await.unwrap().len(), 32 + 48000 * 21 * 4);

    // A remote WebRTC editor always receives `local: false` even if the client sends `local: true`.
    let ed = a.ask(CREATE, map! { "plugin" => "tone" }).await.unwrap().get("instance").int().unwrap() as u32;
    let ed_cfg = [&2i32.to_le_bytes()[..], &map! { "sample_rate" => 48000.0, "role" => "editor", "local" => true }.encode()].concat();
    let call = a.send(protocol::instance::CONTROL, ed, ed_cfg).await;
    a.answer(call).await.unwrap();
    let get_user = [&36i32.to_le_bytes()[..], &map! { "target" => "user" }.encode()].concat();
    let call = a.send(protocol::instance::CONTROL, ed, get_user).await;
    let user_state = Value::decode(&a.answer(call).await.unwrap()).unwrap();
    assert!(!user_state.get("state").get("local").bool());
    // A window opens only for a site on the computer itself (spec §71.8).
    let window = [&42i32.to_le_bytes()[..], &map! { "id" => "window", "arguments" => Vec::<Value>::new() }.encode()].concat();
    let call = a.send(protocol::instance::CONTROL, ed, window).await;
    assert_eq!(a.answer(call).await.unwrap_err().0, status::UNSUPPORTED);
    a.ask(DESTROY, map! { "instance" => ed }).await.unwrap();

    // On macOS, a remote WebRTC client can use AU custom GUI (audition/parameters) while `open_editor` is refused and idle polling stays off.
    #[cfg(target_os = "macos")]
    {
        s.own.app.set_au(true).await.unwrap();
        let dls_id = "au.aumu.646c7320.6170706c";
        let au_ed = a.ask(CREATE, map! { "plugin" => dls_id }).await.unwrap().get("instance").int().unwrap() as u32;
        let au_cfg = [&2i32.to_le_bytes()[..], &map! { "sample_rate" => 48000.0, "role" => "editor", "local" => true }.encode()].concat();
        let call = a.send(protocol::instance::CONTROL, au_ed, au_cfg).await;
        a.answer(call).await.unwrap();

        let open_cmd = [&42i32.to_le_bytes()[..], &map! { "id" => "open_editor", "arguments" => Vec::<Value>::new() }.encode()].concat();
        let call = a.send(protocol::instance::CONTROL, au_ed, open_cmd).await;
        assert_eq!(a.answer(call).await.unwrap_err().0, status::UNSUPPORTED);

        let audition = [&42i32.to_le_bytes()[..], &map! { "id" => "audition", "arguments" => vec![Value::from(60u32)] }.encode()].concat();
        let call = a.send(protocol::instance::CONTROL, au_ed, audition).await;
        a.answer(call).await.unwrap();

        let get_ui = [&44i32.to_le_bytes()[..], &Value::Null.encode()].concat();
        let call = a.send(protocol::instance::CONTROL, au_ed, get_ui).await;
        let ui_out = Value::decode(&a.answer(call).await.unwrap()).unwrap();
        assert!(ui_out.get("actions").list().iter().any(|x| x.get("kind").text() == Some("note_on")));
        assert_eq!(*ui_out.get("next_timer_ms"), Value::Null);
        a.ask(DESTROY, map! { "instance" => au_ed }).await.unwrap();
    }

    // How the server is managed is for its own window only.
    assert!(*v.get("settings") == Value::Null && *v.get("resources") == Value::Null);
    for function in [11, 12, 21] {
        assert_eq!(a.ask(function, map! { "id" => "x" }).await.unwrap_err().0, status::UNSUPPORTED, "{function}");
    }
    assert_eq!(a.ask(RENEW_ICE, Value::Null).await.unwrap().get("reason").text(), Some("none"));

    // It looks for the ways again, and the line stays.
    // Our library drops the way of now with the offer, so it is only set when the answer is there. A browser keeps the way.
    a.pc.restart_ice().await.unwrap();
    let offer = a.pc.create_offer(None).await.unwrap();
    let v = a.ask(RESTART_ICE, map! { "offer" => offer.sdp.clone() }).await.unwrap();
    let answer = v.get("answer").text().unwrap().to_string();
    assert!(answer.contains("a=candidate:") && !a.pc.remote_description().await.unwrap().sdp.contains(answer.lines().find(|l| l.starts_with("a=ice-ufrag")).unwrap()));
    a.pc.set_local_description(offer).await.unwrap();
    a.pc.set_remote_description(RTCSessionDescription::answer(answer).unwrap()).await.unwrap();
    a.ask(LIST_PLUGINS, Value::Null).await.unwrap();

    // Its next line takes the place of this one, and the server knows it after a new start as well.
    let mut b = come(&s, &key, same).await.unwrap();
    let v = b.hello().await;
    assert!(*v.get("grant") == Value::Null && v.get("registration").get("generation").int() == Some(1));
    a.ends().await;
    until("one is online", || s.info().devices.iter().filter(|d| d.online).count() == 1).await;
    assert_eq!(server::devices::Devices::open(s.home.join("devices.json")).unwrap().list().len(), 1);

    // Another device of the same user comes without a code.
    let mut c = come(&s, &registration, same).await.unwrap();
    let (_, _) = keys(&c.hello().await);
    c.ask(CONFIRM, Value::Null).await.unwrap();
    assert_eq!(s.info().devices.len(), 2);
    // Without its permission the first one goes at once, and the keys that it knows are worth nothing.
    let id = s.info().devices[0].id.clone();
    s.own.app.revoke(&id).unwrap();
    b.ends().await;
    assert_eq!(come(&s, &key, same).await.err().unwrap(), "unknown");
    assert_eq!(come(&s, &registration, same).await.err().unwrap(), "gone");
    until("the records", || s.own.app.link.traffic.list().iter().filter(|r| r.end.is_some()).count() == 2).await;
    let records = s.own.app.link.traffic.list();
    assert_eq!([records[0].end.as_deref(), records[1].end.as_deref()], [Some("replaced"), Some("revoked")]);
    assert!(records[0].lan.sent > 4_000_000 && records[0].lan.received > 100 && records[0].relay.sent == 0, "{:?}", records[0]);
    c.pc.close().await.unwrap();
}

/// A block for the instrument, with a note that begins when `on` says so.
fn block(frames: u32, channels: u32, on: Option<u64>) -> Vec<u8> {
    let (events, bus, table, sound) = (176u32, 240, 272, 288);
    let mut b = vec![0u8; (sound + frames * 4 * channels).next_multiple_of(16) as usize];
    let mut put = |at: u32, bytes: &[u8]| b[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    for (at, n) in [(4, 1 << 16), (8, frames), (24, bus), (28, 1), (bus + 4, channels), (bus + 8, table), (table, sound), (table + 4, sound + frames * 4)] {
        put(at, &n.to_le_bytes());
    }
    if let Some(id) = on {
        put(32, &events.to_le_bytes());
        put(36, &1u32.to_le_bytes());
        put(events, &1u16.to_le_bytes());
        put(events + 16, &id.to_le_bytes());
        put(events + 24, &69f64.to_le_bytes());
        put(events + 32, &1f32.to_le_bytes());
    }
    [&(b.len() as u32).to_le_bytes()[..], &[0; 12], &b].concat()
}
fn small(bitrate: u32, body: &[u8]) -> Vec<u8> {
    [&bitrate.to_le_bytes()[..], body].concat()
}
#[tokio::test(flavor = "multi_thread")]
async fn a_device_gets_small_sound() {
    let s = start("small").await;
    let mut a = come(&s, &pair(s.code().await), same).await.unwrap();
    let v = a.ask(HELLO, map! { "version" => 1u32, "compress" => true }).await.unwrap();
    assert!(v.get("codecs").list()[0].text() == Some("opus"));
    a.ask(CONFIRM, Value::Null).await.unwrap();
    assert_eq!(a.ask(ROUTE, Value::Null).await.unwrap().get("route").text(), Some("lan"));

    // The same sound in both forms is made once.
    let x = a.create(48000.0, "offline").await;
    let note = |word: &str| map! { "start" => 0u32, "end" => 48000u32, "pitch" => 60.0, "velocity" => 1.0, "lyric" => map! { "reading" => word } };
    let request = |word: &str| map! { "sample_rate" => 48000.0, "length" => 48000u32, "notes" => vec![note(word)] }.encode();
    let little = a.tell(RENDER_SMALL, x, small(96_000, &request("slow"))).await.unwrap();
    assert!(little[12] == 4 && little.windows(4).any(|w| w == b"OggS") && little.len() < 40_000, "{}", little.len());
    let began = std::time::Instant::now();
    let mut m = a.raw(RENDER, x, request("slow")).await;
    assert!(m.flags & protocol::PACKED != 0 && s.own.app.sounds.bytes() == m.body.len() as u64);
    protocol::pack::unpack(&mut m, 1 << 24).unwrap();
    let whole = protocol::sound::unfilter(&m.body).unwrap();
    // "slow" takes a second to make.
    assert!(whole[12] == 3 && whole[8..12] == little[8..12] && whole.len() == 32 + 48000 * 4 && began.elapsed() < Duration::from_millis(700));
    assert!(a.tell(RENDER_SMALL, x, small(128_000, &request("slow"))).await.unwrap().len() > little.len());
    assert_eq!(a.tell(RENDER_SMALL, x, small(64_000, &request("slow"))).await.unwrap_err().0, status::INVALID_ARGUMENT);
    // What is very short is smaller without Opus.
    let tiny = map! { "sample_rate" => 48000.0, "length" => 40u32, "notes" => vec![note("la")] }.encode();
    assert!(a.raw(RENDER_SMALL, x, small(96_000, &tiny)).await.body[12] != 4);

    // A device may ask for the next phrases before the answers. Each one gets its own sound, and a failure stays with its call.
    let long = |pitch: f64, word: &str| map! { "sample_rate" => 48000.0, "length" => 480_000u32, "notes" => vec![map! { "start" => 0u32, "end" => 480_000u32, "pitch" => pitch, "velocity" => 1.0, "lyric" => map! { "reading" => word } }] }.encode();
    let mut ahead = Vec::new();
    for body in [long(60.0, "la"), long(64.0, "la"), long(60.0, "fail"), long(67.0, "la")] {
        ahead.push((a.send(RENDER_SMALL, x, small(96_000, &body)).await, body));
    }
    let mut made = Vec::new();
    for (call, body) in ahead {
        made.push((a.answer(call).await, body));
    }
    assert!(made[2].0.is_err() && made.iter().filter(|(m, _)| m.is_ok()).count() == 3);
    assert!(made[0].0 != made[1].0 && made[1].0 != made[3].0);
    for (m, body) in made.into_iter().filter(|(m, _)| m.is_ok()) {
        assert!(a.tell(RENDER_SMALL, x, small(96_000, &body)).await == m);
    }

    // Block by block, as somebody plays.
    let y = a.create(48000.0, "realtime").await;
    let go = async |a: &mut Device, y: u32| {
        a.tell(ACTIVATE, y, Vec::new()).await.unwrap();
        a.tell(START_PROCESSING, y, Vec::new()).await.unwrap();
    };
    let halt = async |a: &mut Device, y: u32| {
        a.tell(STOP_PROCESSING, y, Vec::new()).await.unwrap();
        a.tell(DEACTIVATE, y, Vec::new()).await.unwrap();
    };
    assert_eq!(a.tell(PROCESS_SMALL, y, small(96_000, &block(960, 2, None))).await.unwrap_err().0, status::BAD_STATE);
    go(&mut a, y).await;
    let calls = [a.send(PROCESS_SMALL, y, small(96_000, &[block(960, 2, None), block(960, 2, Some(5))].concat())).await, a.send(PROCESS_SMALL, y, small(96_000, &block(960, 2, None))).await];
    let mut silent = Vec::new();
    for call in calls {
        let b = a.answer(call).await.unwrap();
        let mut rest = &b[..];
        while !rest.is_empty() {
            let n = u32::from_le_bytes(rest[4..8].try_into().unwrap()) as usize;
            assert!((1..1000).contains(&n));
            silent.push(rest[0]);
            rest = &rest[8 + n..];
        }
    }
    assert_eq!(silent, [1, 0, 0]);
    // One stream keeps its form and its bit rate. What is wrong ends it.
    for wrong in [(PROCESS_SMALL, small(128_000, &block(960, 2, None))), (PROCESS_SMALL, small(96_000, &block(960, 1, None))), (PROCESS, block(960, 2, None))] {
        assert_eq!(a.tell(wrong.0, y, wrong.1).await.unwrap_err().0, status::BAD_STATE);
        assert_eq!(a.tell(PROCESS_SMALL, y, small(96_000, &block(960, 2, None))).await.unwrap_err().0, status::BAD_STATE);
        halt(&mut a, y).await;
        go(&mut a, y).await;
        a.tell(PROCESS_SMALL, y, small(96_000, &block(960, 2, None))).await.unwrap();
    }
    halt(&mut a, y).await;
    go(&mut a, y).await;
    let mut m = a.raw(PROCESS, y, block(960, 2, None)).await;
    protocol::pack::unpack(&mut m, 1 << 24).unwrap();
    assert!(m.status == status::OK && m.body.len() == block(960, 2, None).len());
    assert_eq!(a.tell(PROCESS_SMALL, y, small(96_000, &block(960, 2, None))).await.unwrap_err().0, status::BAD_STATE);
    let z = a.create(44100.0, "realtime").await;
    for (instance, body) in [(z, block(960, 2, None)), (y, block(480, 2, None)), (y, block(960, 3, None)), (y, vec![1, 2, 3]), (y, Vec::new())] {
        assert_eq!(a.tell(PROCESS_SMALL, instance, small(96_000, &body)).await.unwrap_err().0, status::INVALID_ARGUMENT);
    }

    // Without its permission nothing of it stays, and nothing was ever on the disk.
    s.own.app.revoke(&s.info().devices[0].id).unwrap();
    a.ends().await;
    assert!(s.own.app.sounds.bytes() == 0 && !s.home.join("resources/sounds").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn as_many_devices_as_the_user_wants() {
    let s = start("many").await;
    let mut a = come(&s, &pair(s.code().await), same).await.unwrap();
    let (own, registration) = keys(&a.hello().await);
    a.ask(CONFIRM, Value::Null).await.unwrap();
    let mut b = come(&s, &registration, same).await.unwrap();
    b.hello().await;
    b.ask(CONFIRM, Value::Null).await.unwrap();
    assert_eq!(come(&s, &registration, same).await.err().unwrap(), "full");
    s.own.app.set_devices(3).unwrap();
    let mut c = come(&s, &registration, same).await.unwrap();
    c.hello().await;
    c.ask(CONFIRM, Value::Null).await.unwrap();
    // Those that are here stay, and one of them may come again.
    s.own.app.set_devices(1).unwrap();
    b.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    assert_eq!(come(&s, &own, same).await.err().unwrap(), "full");
    b.pc.close().await.unwrap();
    c.pc.close().await.unwrap();
    until("the others are gone", || s.info().devices.iter().filter(|d| d.online).count() == 1).await;
    let mut d = come(&s, &own, same).await.unwrap();
    d.hello().await;
    a.ends().await;
    d.pc.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_comes_in() {
    let s = start("else").await;
    s.own.app.set_devices(5).unwrap();
    let code = pair(s.code().await);
    // A code that was not finished can be used again.
    let mut a = come(&s, &code, same).await.unwrap();
    a.hello().await;
    a.line.close().await.unwrap();
    a.pc.close().await.unwrap();
    until("the code is free again", || s.own.app.snapshot().connections.is_empty()).await;
    assert!(s.info().devices.is_empty());
    let mut a = come(&s, &code, same).await.unwrap();
    let (_, registration) = keys(&a.hello().await);
    // The user has closed the code in the meantime.
    s.own.app.link.hide_code(&s.own.app);
    assert_eq!(a.ask(CONFIRM, Value::Null).await.unwrap_err().0, status::BAD_STATE);
    a.pc.close().await.unwrap();
    assert!(s.info().devices.is_empty());

    let code = pair(s.code().await);
    assert_eq!(come(&s, &pair(vec![7; 16]), same).await.err().unwrap(), "gone");
    // Another certificate than the one in the offer.
    let other = |sdp: String| sdp.lines().map(|l| if l.starts_with("a=fingerprint:") { format!("a=fingerprint:sha-256 {}\r\n", ["AB"; 32].join(":")) } else { format!("{l}\r\n") }).collect();
    assert_eq!(come(&s, &code, other).await.err().unwrap(), "no line");
    // Five devices at once, and not one more.
    let mut all = Vec::new();
    for _ in 0..5 {
        let mut d = come(&s, &registration, same).await.unwrap();
        d.hello().await;
        d.ask(CONFIRM, Value::Null).await.unwrap();
        all.push(d);
    }
    assert_eq!(come(&s, &registration, same).await.err().unwrap(), "full");
    for d in all {
        d.pc.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_broker_is_there_only_when_it_is_needed() {
    let s = start("broker").await;
    let (app, link) = (&s.own.app, &s.own.app.link);
    assert_eq!(link.register(app, "BAD").await, Err("wrong".into()));
    assert_eq!(link.register(app, " GOOD ").await, Ok(()));
    let relay = s.info().relay.unwrap();
    assert!(relay.reason.is_none() && relay.usage.unwrap().cap == 10);
    assert_eq!(s.broker.room.lock().unwrap().owners, 1);
    // Another server uses the code now. This one does not fight for it.
    s.broker.close_owner(4410);
    until("the code moved", || s.info().broker == Phase::Moved).await;
    assert_eq!(link.status(app).await.get("relay").text(), Some("unreachable"));
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.broker.room.lock().unwrap().owners, 1);
    s.code().await;
    assert_eq!(s.broker.room.lock().unwrap().owners, 2);
    // A line that breaks off comes again by itself.
    s.broker.close_owner(1001);
    until("it comes again", || s.broker.room.lock().unwrap().owners == 3 && s.info().broker == Phase::Ready).await;
    s.broker.close_owner(4409);
    until("another program has the room", || s.info().broker == Phase::Replaced).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_webrtc_no_device_comes_and_nobody_asks_the_broker() {
    let s = start("off").await;
    let app = &s.own.app;
    let mut a = come(&s, &pair(s.code().await), same).await.unwrap();
    a.hello().await;
    a.ask(CONFIRM, Value::Null).await.unwrap();
    s.code().await;

    app.set_webrtc(false).unwrap();
    until("the device is gone", || !s.info().devices[0].online && app.snapshot().connections.is_empty()).await;
    until("the broker is left", || s.info().broker == Phase::Off && s.broker.room.lock().unwrap().owner.is_none()).await;
    until("the record says why", || app.link.traffic.list().last().is_some_and(|r| r.end.as_deref() == Some("off"))).await;
    let owners = s.broker.room.lock().unwrap().owners;
    app.link.show_code(app);
    app.link.reconnect(app);
    assert_eq!(app.link.register(app, "GOOD").await, Err("unreachable".into()));
    sleep(Duration::from_millis(300)).await;
    let info = s.info();
    // The device keeps its permission for the time when it is switched on again.
    assert!(info.qr.is_none() && info.devices.len() == 1 && s.broker.room.lock().unwrap().owners == owners);

    app.set_webrtc(true).unwrap();
    until("the broker is there again", || s.info().broker == Phase::Ready).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_broker_can_be_used_at_once() {
    let s = start("elsewhere").await;
    let (app, other) = (&s.own.app, Broker::start().await);
    app.link.register(app, "GOOD").await.unwrap();
    s.code().await;
    assert!(s.info().relay.is_some_and(|r| r.usage.is_some()));

    // The code was for the other site, and this broker does not know the registration.
    app.link.go(app, format!("ws://127.0.0.1:{}", other.port), "https://dev.example/".into());
    assert!(s.info().qr.is_none());
    until("the first broker is left", || s.broker.room.lock().unwrap().owner.is_none()).await;
    app.link.show_code(app);
    until("the other broker is ready", || s.info().broker == Phase::Ready && other.room.lock().unwrap().owner.is_some()).await;
    assert!(s.info().qr.unwrap().0.starts_with("https://dev.example/#pair=1."));
    assert!(s.info().relay.is_some_and(|r| r.usage.is_none()));

    // One that is not there does not keep the server from going back.
    app.link.go(app, "ws://127.0.0.1:1".into(), "https://dev.example/".into());
    app.link.show_code(app);
    until("nobody is there", || matches!(s.info().broker, Phase::Lost(_))).await;
    app.link.go(app, format!("ws://127.0.0.1:{}", s.broker.port), "https://soraoto.app/".into());
    s.code().await;
    until("the first one again", || s.info().relay.is_some_and(|r| r.usage.is_some())).await;
    assert!(s.broker.room.lock().unwrap().owner.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_device_and_shutdown_records_end_and_bytes() {
    struct TempHome(PathBuf);
    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let broker = Broker::start().await;
    let home = TempHome(std::env::temp_dir().join(format!("sound-link-restart-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&home.0);
    std::fs::create_dir_all(&home.0).unwrap();
    std::fs::write(home.0.join("config.yaml"), format!("webrtc: true\nbroker: ws://127.0.0.1:{}\n", broker.port)).unwrap();

    let own = run(&home.0).await;
    // Borrow `Server` semantics without transferring ownership of `home.0` deletion.
    let fake_home = std::env::temp_dir().join(format!("sound-link-restart-empty-{}", std::process::id()));
    let s = Server { own, broker: broker.clone(), home: fake_home };
    let mut a = come(&s, &pair(s.code().await), same).await.unwrap();
    let (key, _) = keys(&a.hello().await);
    a.ask(CONFIRM, Value::Null).await.unwrap();
    let call = a.send(MEASURE, 0, map! { "size" => 1u32 << 20 }.encode()).await;
    assert_eq!(a.answer(call).await.unwrap().len(), 1 << 20);

    // Graceful shutdown waits for active device lines to flush `end: "stopped"` and all transferred bytes.
    s.own.app.tell(server::News::Shutdown);
    s.own.app.link.wait_drained(Duration::from_secs(2)).await;
    drop(s);
    let _ = a.pc.close().await;

    let saved = server::traffic::Traffic::open(home.0.join("connections.jsonl"), 90).unwrap().list();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0].end.as_deref(), Some("stopped"), "{:?}", saved[0]);
    assert!(saved[0].lan.sent >= (1 << 20) && saved[0].lan.received > 0, "{:?}", saved[0]);

    // After restart, the paired device reconnects without a QR code.
    let restarted = Server { own: run(&home.0).await, broker, home: home.0.clone() };
    until("restarted broker is ready", || restarted.info().broker == Phase::Ready).await;
    let mut b = come(&restarted, &key, same).await.unwrap();
    b.hello().await;
    b.ask(LIST_PLUGINS, Value::Null).await.unwrap();
    b.pc.close().await.unwrap();
    drop(restarted);
}

#[tokio::test(flavor = "multi_thread")]
async fn ten_megabytes_over_webrtc_without_stall() {
    let s = start("tenmb").await;
    let mut a = come(&s, &pair(s.code().await), same).await.unwrap();
    a.hello().await;
    a.ask(CONFIRM, Value::Null).await.unwrap();

    let began = std::time::Instant::now();
    for _ in 0..10 {
        let call = a.send(MEASURE, 0, map! { "size" => 1u32 << 20 }.encode()).await;
        assert_eq!(a.answer(call).await.unwrap().len(), 1 << 20);
    }
    assert!(began.elapsed() < Duration::from_secs(10), "10 MiB took {:?}", began.elapsed());

    a.pc.close().await.unwrap();
    until("record saved", || s.own.app.link.traffic.list().iter().any(|r| r.end.is_some())).await;
    let saved = server::traffic::Traffic::open(s.home.join("connections.jsonl"), 90).unwrap().list();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(saved[0].lan.sent >= (10 << 20), "{:?}", saved[0]);
}
