//! One line: that of a site over a WebSocket, or that of a device over WebRTC (spec §71.9).
use crate::{
    App, News, VERSION, door, download,
    link::Phone,
    live::{Stream, bitrate},
    opus,
    program,
    program::{Place, Program},
    shelf::{Answer, Shelf, hex, invalid},
    sounds::Kept,
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use protocol::{Failure, Kind, LAST, Message, PACKED, Value, event, flow::Inbox, flow::Outbox, instance, map, pack, server, sound::{View, split}, status};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{Notify, broadcast, mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, interval, sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message as Frame, protocol::Role, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<TcpStream>;
/// The largest content of a call. Files come in pieces.
const MOST_CONTENT: usize = 16 << 20;
/// The most bytes of a file in one call.
const PIECE: usize = 1 << 20;
const ALIVE: Duration = Duration::from_secs(15);
const DEAD: Duration = Duration::from_secs(45);
const WAITS: Duration = Duration::from_secs(300);
/// How the sound is kept (spec §71.5). Bumped when host rendering semantics or wire format change so stale renders are not reused.
const FORM: &[u8] = b"source-v3";
const CONFIGURE: i32 = 2;
const SET_FILE: i32 = 41;
const RUN_COMMAND: i32 = 42;

/// A device says hello at once.
const GREET: Duration = Duration::from_secs(10);

/// What comes in on a line: whole messages, or None when it is closed.
pub trait From: Send {
    fn next(&mut self) -> impl Future<Output = Option<Vec<u8>>> + Send;
}
/// What goes out on a line. False when it is closed.
pub trait To: Send {
    /// Waits until little enough is on its way, which is less while somebody plays. False when the line is closed.
    fn room(&mut self, _live: bool) -> impl Future<Output = bool> + Send {
        async { true }
    }
    fn send(&mut self, message: Vec<u8>) -> impl Future<Output = bool> + Send;
    /// Shows the other side that the line is there, where the line itself does not.
    fn alive(&mut self) -> impl Future<Output = bool> + Send {
        async { true }
    }
}
struct FromSocket(SplitStream<Socket>);
struct ToSocket(SplitSink<Socket, Frame>);
impl From for FromSocket {
    async fn next(&mut self) -> Option<Vec<u8>> {
        match self.0.next().await?.ok()? {
            Frame::Binary(b) => Some(b.into()),
            // Nothing to do, but the other side is there.
            Frame::Ping(_) | Frame::Pong(_) => Some(Vec::new()),
            _ => None,
        }
    }
}
impl To for ToSocket {
    async fn send(&mut self, message: Vec<u8>) -> bool {
        self.0.send(Frame::Binary(message.into())).await.is_ok()
    }
    async fn alive(&mut self) -> bool {
        self.0.send(Frame::Ping(Vec::new().into())).await.is_ok()
    }
}

struct Out {
    box_: Mutex<Outbox>,
    more: Notify,
}
impl Out {
    fn send(&self, m: Message) {
        self.box_.lock().unwrap().push(m);
        self.more.notify_one();
    }
}

/// A call that works.
#[derive(Default)]
struct Job {
    stop: AtomicBool,
    /// Where it is in a program, and its number there.
    at: Mutex<Option<(Arc<Program>, Place, u32)>>,
}
impl Job {
    fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some((p, place, call)) = &*self.at.lock().unwrap() {
            p.cancel(*place, *call);
        }
    }
}
struct Instance {
    program: Arc<Program>,
    place: Place,
    calls: mpsc::UnboundedSender<(Message, Arc<Job>)>,
}
/// A site or a device that came in.
pub struct Peer {
    /// The ID of its permission.
    id: String,
    /// Both sides may pack their contents.
    compress: bool,
    phone: Option<Arc<Phone>>,
}
/// The content of an answer.
enum Body {
    Whole(Vec<u8>),
    /// It would not become smaller.
    Small(Vec<u8>),
    Sound(Kept),
    /// The instrument is done, but the sound has to become small. The next call need not wait for it.
    Later(Pin<Box<dyn Future<Output = Answer<Body>> + Send>>),
}
struct Line {
    app: Arc<App>,
    peer: Peer,
    out: Arc<Out>,
    instances: Mutex<HashMap<u32, Instance>>,
    jobs: Mutex<HashMap<(u32, u32), Arc<Job>>>,
}

pub async fn serve(app: Arc<App>, stream: TcpStream, origin: String) {
    let config = WebSocketConfig::default().max_message_size(Some(protocol::HEAD + protocol::PART)).max_frame_size(Some(protocol::HEAD + protocol::PART));
    let (mut to, mut from) = WebSocketStream::from_raw_socket(stream, Role::Server, Some(config)).await.split();
    let news = app.news.subscribe();
    let Some(peer) = hello(&app, &origin, &mut to, &mut from).await else {
        let _ = to.close().await;
        return;
    };
    let _connection = app.connect(&origin);
    run(app, peer, ToSocket(to), FromSocket(from), news).await;
}

/// Serves a peer until the line ends, and says why it did.
pub async fn run(app: Arc<App>, peer: Peer, mut to: impl To, mut from: impl From, mut news: broadcast::Receiver<News>) -> &'static str {
    let out = Arc::new(Out { box_: Mutex::default(), more: Notify::new() });
    let line = Arc::new(Line { app, peer, out: out.clone(), instances: Mutex::default(), jobs: Mutex::default() });
    let write = async {
        let mut alive = interval(ALIVE);
        loop {
            let (idle, live) = {
                let b = out.box_.lock().unwrap();
                (b.is_empty(), b.is_live())
            };
            if !idle && !to.room(live).await {
                return "closed";
            }
            let next = out.box_.lock().unwrap().pop();
            let sent = match next {
                Some(m) => {
                    let sent = to.send(m.encode()).await;
                    if let Some(p) = &line.peer.phone && m.instance == 0 && m.kind == Kind::Return {
                        p.answered(m.call);
                    }
                    sent
                }
                None => tokio::select! {
                    _ = out.more.notified() => true,
                    _ = alive.tick() => to.alive().await,
                },
            };
            if !sent {
                return "closed";
            }
        }
    };
    let read = async {
        let mut into = Inbox::new(MOST_CONTENT);
        loop {
            let bytes = match timeout(DEAD, from.next()).await {
                Ok(Some(b)) if b.is_empty() => continue,
                Ok(Some(b)) => b,
                Ok(None) => return "closed",
                Err(_) => return "silent",
            };
            let Some(m) = Message::decode(&bytes) else { return "broken" };
            // Too much in one content ends the line, as nothing on it is right any more.
            let Ok((whole, back)) = into.take(m) else { return "broken" };
            back.into_iter().for_each(|b| line.out.send(b));
            if let Some(m) = whole {
                line.take(m);
            }
        }
    };
    let hear = async {
        while let Ok(n) = news.recv().await {
            match n {
                News::Files(plugin) => line.out.send(Message::event(event::FILES, 0, 0, &map! { "plugin" => plugin })),
                News::Plugins => line.out.send(Message::event(event::PLUGINS, 0, 0, &Value::Null)),
                News::Revoked(id) if id == line.peer.id => return "revoked",
                News::WebSocketOff if line.peer.phone.is_none() => return "off",
                News::WebRtcOff if line.peer.phone.is_some() => return "off",
                News::WebSocketOff | News::WebRtcOff | News::Revoked(_) | News::Waiting | News::Connections | News::Awake | News::Link => {}
                News::Shutdown => break,
            }
        }
        "stopped"
    };
    let over = async {
        match &line.peer.phone {
            Some(p) => p.over().await,
            None => std::future::pending().await,
        }
        "replaced"
    };
    struct Stays(Arc<App>, String);
    impl Drop for Stays {
        fn drop(&mut self) {
            self.0.sounds.leave(&self.1);
        }
    }
    line.app.sounds.enter(line.store(), line.app.config.devices());
    let _stays = Stays(line.app.clone(), line.store().to_string());
    let end = tokio::select! { end = write => end, end = read => end, end = hear => end, end = over => end };
    line.end();
    end
}

fn right_version(v: &Value) -> Answer<()> {
    if v.get("version").int() == Some(protocol::VERSION as i128) {
        return Ok(());
    }
    Err(Failure::new(status::UNSUPPORTED, format!("the server speaks version {} of the messages", protocol::VERSION)))
}
fn hello_of(b: &[u8]) -> Option<(Message, Value)> {
    let m = Message::decode(b).filter(|m| m.kind == Kind::Call && m.function == server::HELLO && m.flags & LAST != 0 && m.flags & PACKED == 0)?;
    let v = Value::decode(&m.body).ok()?;
    Some((m, v))
}
/// Answers the hello of a device, which has shown already who it is.
pub async fn greet(app: &App, phone: &Arc<Phone>, to: &mut impl To, from: &mut impl From) -> Option<Peer> {
    let (m, v) = hello_of(&timeout(GREET, from.next()).await.ok()??)?;
    let answer = right_version(&v).map(|_| {
        map! { "version" => protocol::VERSION, "abi" => 1u32, "server" => VERSION, "name" => crate::computer(), "key" => Value::Null, "grant" => phone.grant(), "registration" => app.link.devices.registration(), "codecs" => vec![Value::from("opus")] }.encode()
    });
    let good = answer.is_ok();
    let sent = to.send(Message::answer(0, m.call, answer).encode()).await;
    (sent && good).then(|| Peer { id: phone.id.clone(), compress: v.get("compress").bool(), phone: Some(phone.clone()) })
}

/// Lets a site in that the user allowed. Another one waits for the user.
async fn hello(app: &Arc<App>, origin: &str, to: &mut SplitSink<Socket, Frame>, from: &mut SplitStream<Socket>) -> Option<Peer> {
    let Ok(Some(Ok(Frame::Binary(b)))) = timeout(ALIVE, from.next()).await else { return None };
    let (m, v) = hello_of(&b)?;
    let (mut key, mut id) = (None, None);
    let answer = async {
        right_version(&v)?;
        id = v.get("key").text().and_then(|k| app.config.enter(origin, k));
        if id.is_none() {
            let (done, answered) = oneshot::channel();
            let waiting = {
                let mut w = app.waiting.lock().unwrap();
                // It was switched off after this line opened, so the user must not be asked.
                if !app.config.websocket() {
                    return Err(Failure::new(status::BAD_STATE, "the WebSocket is switched off"));
                }
                if w.as_ref().is_some_and(|w| !w.done.is_closed()) {
                    return Err(Failure::new(status::BAD_STATE, "another site waits for the user"));
                }
                let made = door::Waiting::new(origin.into(), done);
                let body = map! { "code" => made.code.as_str() };
                *w = Some(made);
                Message::event(event::WAITING, 0, m.call, &body)
            };
            app.tell(News::Waiting);
            let _ = to.send(Frame::Binary(waiting.encode().into())).await;
            // Whoever goes away does not wait any more.
            let gone = async { while let Some(Ok(_)) = from.next().await {} };
            let yes = tokio::select! { yes = answered => yes.unwrap_or(false), _ = sleep(WAITS) => false, _ = gone => false };
            {
                let mut w = app.waiting.lock().unwrap();
                if w.as_ref().is_some_and(|w| w.done.is_closed()) {
                    *w = None;
                }
            }
            app.tell(News::Waiting);
            if !yes {
                return Err(Failure::new(status::CANCELLED, "the user did not allow this site"));
            }
            let made = app.config.allow(origin)?;
            (id, key) = (Some(made.0), Some(made.1));
        }
        Ok(map! { "version" => protocol::VERSION, "abi" => 1u32, "server" => VERSION, "name" => crate::computer(), "key" => key.take(), "grant" => Value::Null, "registration" => Value::Null }.encode())
    }
    .await;
    let good = answer.is_ok();
    let sent = to.send(Frame::Binary(Message::answer(0, m.call, answer).encode().into())).await.is_ok();
    id.filter(|_| sent && good).map(|id| Peer { id, compress: v.get("compress").bool(), phone: None })
}

impl Line {
    /// Whose sound is kept: that of all sites on this computer is together.
    fn store(&self) -> &str {
        self.peer.phone.as_ref().map_or("", |p| &p.id)
    }
    fn end(&self) {
        self.jobs.lock().unwrap().values().for_each(|j| j.cancel());
        for (_, i) in self.instances.lock().unwrap().drain() {
            i.program.destroy(i.place);
        }
    }
    fn take(self: &Arc<Self>, mut m: Message) {
        match m.kind {
            Kind::Call => {
                let job = Arc::new(Job::default());
                self.jobs.lock().unwrap().insert((m.instance, m.call), job.clone());
                if m.instance == 0 {
                    let own = self.clone();
                    tokio::spawn(async move {
                        let answer = match own.unpack(&mut m) {
                            Ok(()) => own.own(&m, &job).await.map(if m.function == server::MEASURE { Body::Small } else { Body::Whole }),
                            Err(e) => Err(e),
                        };
                        own.answer(&m, answer).await;
                    });
                    return;
                }
                let (id, call) = (m.instance, m.call);
                if self.instances.lock().unwrap().get(&id).is_none_or(|i| i.calls.send((m, job)).is_err()) {
                    self.finish(Message::answer(id, call, Err(Failure::new(status::BAD_STATE, "there is no such instance"))));
                }
            }
            Kind::Cancel => {
                if let Some(j) = self.jobs.lock().unwrap().get(&(m.instance, m.call)) {
                    j.cancel();
                }
            }
            Kind::Credit => {
                if let Ok(n) = m.body.try_into() {
                    self.out.box_.lock().unwrap().credit(m.instance, u32::from_le_bytes(n) as usize);
                    self.out.more.notify_one();
                }
            }
            _ => {}
        }
    }
    fn finish(&self, answer: Message) {
        self.jobs.lock().unwrap().remove(&(answer.instance, answer.call));
        self.out.send(answer);
    }
    async fn answer(&self, m: &Message, answer: Answer<Body>) {
        let small = match answer {
            Ok(Body::Whole(body)) if self.peer.compress && !body.is_empty() => tokio::task::spawn_blocking(move || match pack::pack(&body) {
                Some(p) => (p, LAST | PACKED),
                None => (body, LAST),
            })
            .await
            .map_err(Failure::from),
            Ok(Body::Whole(body) | Body::Small(body)) => Ok((body, LAST)),
            Ok(Body::Sound(kept)) => Ok((Arc::unwrap_or_clone(kept.body), kept.flags)),
            Ok(Body::Later(_)) => unreachable!("`begin` waits for it"),
            Err(e) => Err(e),
        };
        self.finish(match small {
            Ok((body, flags)) => Message { flags, ..Message::answer(m.instance, m.call, Ok(body)) },
            Err(e) => Message::answer(m.instance, m.call, Err(e)),
        });
    }
    fn unpack(&self, m: &mut Message) -> Answer<()> {
        if m.flags & PACKED != 0 && !self.peer.compress {
            return Err(invalid("this line does not pack its contents"));
        }
        pack::unpack(m, MOST_CONTENT)
    }
    fn progress(&self, m: &Message) -> impl Fn(Value) + Send + Sync + 'static {
        let (out, instance, call) = (self.out.clone(), m.instance, m.call);
        move |v| out.send(Message::event(event::PROGRESS, instance, call, &v))
    }

    // The server itself

    async fn own(self: &Arc<Self>, m: &Message, job: &Arc<Job>) -> Answer<Vec<u8>> {
        use server::*;
        let v = if m.body.is_empty() { Value::Null } else { Value::decode(&m.body).map_err(|_| invalid("no CBOR"))? };
        let text = |key: &str| v.get(key).text().map(str::to_string).ok_or_else(|| invalid(format!("no {key}")));
        let program = || self.app.program(&text("plugin")?);
        let done = |v: Value| Ok(v.encode());
        // What changes files runs beside the messages.
        async fn work<T: Send + 'static>(f: impl FnOnce() -> Answer<T> + Send + 'static) -> Answer<T> {
            tokio::task::spawn_blocking(f).await?
        }
        // Before it has kept its keys, a new device is nobody yet.
        if self.peer.phone.as_ref().is_some_and(|p| p.is_new()) && !matches!(m.function, CONFIRM | PING) {
            return Err(Failure::new(status::BAD_STATE, "the device has to confirm its key first"));
        }
        let phone = || self.peer.phone.as_ref().ok_or_else(|| Failure::new(status::BAD_STATE, "this line needs no relay"));
        let changed = |p: &Program| self.app.tell(News::Files(p.id.clone()));
        match m.function {
            PING => Ok(Vec::new()),
            LIST_PLUGINS => done(self.app.list()),
            RESCAN => {
                self.app.rescan().await;
                done(self.app.list())
            }
            MEASURE => {
                let size = v.get("size").int().and_then(|n| usize::try_from(n).ok()).filter(|n| *n <= PIECE).ok_or_else(|| invalid("no size up to 1 MiB"))?;
                let mut noise = vec![0; size];
                getrandom::fill(&mut noise).map_err(|e| Failure::new(status::BAD_STATE, e.to_string()))?;
                Ok(noise)
            }
            GET_ARCHIVE => program()?.get_archive().await,
            RESTART => {
                program()?.restart();
                Ok(Vec::new())
            }
            CREATE => {
                let p = program()?;
                if !p.is_detailed() {
                    // Its process would do the same again, and end or hang in the same way.
                    p.refresh_details().await?;
                }
                let place = p.create().await?;
                self.begin(p, place);
                done(map! { "instance" => place.instance })
            }
            DESTROY => {
                let id = v.get("instance").int().unwrap_or(0) as u32;
                if let Some(i) = self.instances.lock().unwrap().remove(&id) {
                    i.program.destroy(i.place);
                }
                self.jobs.lock().unwrap().iter().filter(|(k, _)| k.0 == id).for_each(|(_, j)| j.cancel());
                self.out.box_.lock().unwrap().forget(id);
                Ok(Vec::new())
            }
            LIST_FILES => {
                let p = program()?;
                done(work(move || Ok(p.shelf.list())).await?)
            }
            READ_FILE => {
                let (p, path) = (program()?, text("path")?);
                work(move || p.shelf.read_preset(&path)).await
            }
            WRITE_FILE => {
                let (p, path) = (program()?, text("path")?);
                let number = |key: &str| v.get(key).int().and_then(|n| u64::try_from(n).ok()).ok_or_else(|| invalid(format!("no {key}")));
                let (offset, size, data) = (number("offset")?, number("size")?, v.get("data").bytes().unwrap_or_default().to_vec());
                let q = p.clone();
                let whole = work(move || write(&q.shelf, &path, offset, size, &data)).await?;
                if whole {
                    changed(&p);
                }
                Ok(Vec::new())
            }
            RENAME_FILE => {
                let (p, path, to) = (program()?, text("path")?, text("to")?);
                p.shelf.rename(&path, &to)?;
                changed(&p);
                Ok(Vec::new())
            }
            REMOVE_FILE => {
                let (p, path) = (program()?, text("path")?);
                p.shelf.remove(&path)?;
                changed(&p);
                Ok(Vec::new())
            }
            DOWNLOAD => {
                let (p, slot, name) = (program()?, text("slot")?, text("name")?);
                if !v.get("agreed").bool() {
                    return Err(invalid("the user has to agree to the terms first"));
                }
                // The same file does not come twice at once.
                let _one = self.app.downloads.lock().await;
                let (q, job, say) = (p.clone(), job.clone(), self.progress(m));
                let title = name.clone();
                let told = Mutex::new(Instant::now() - ALIVE);
                let archive = p.get_archive().await?;
                work(move || {
                    let read = |file: &str| crate::zip::read(&archive, file).and_then(|b| String::from_utf8(b).ok());
                    download::get(&q.shelf, &slot, &name, read, &job.stop, |share| {
                        let mut last = told.lock().unwrap();
                        if last.elapsed() > Duration::from_millis(100) || share >= 1.0 {
                            *last = Instant::now();
                            say(map! { "share" => share, "title" => title.as_str() });
                        }
                    })
                })
                .await?;
                changed(&p);
                Ok(Vec::new())
            }
            CONFIRM => {
                self.app.link.confirm(&self.app, phone()?)?;
                Ok(Vec::new())
            }
            RENEW_ICE => {
                phone()?;
                done(self.app.link.relay(&self.app).await)
            }
            RESTART_ICE => {
                let answer = phone()?.restart(m.call, text("offer")?).await.ok_or_else(|| Failure::new(status::BAD_STATE, "the line has no ways yet"))?;
                done(map! { "answer" => answer })
            }
            ROUTE => done(map! { "route" => phone()?.rtc.route().await.map(|r| r.name()) }),
            _ => Err(Failure::new(status::UNSUPPORTED, "the server does not have this function")),
        }
    }

    // Instances

    fn begin(self: &Arc<Self>, program: Arc<Program>, place: Place) {
        let (calls, mut next) = mpsc::unbounded_channel::<(Message, Arc<Job>)>();
        // A window opens only for a site on this computer (spec §71.8).
        if self.peer.phone.is_none() {
            let out = self.out.clone();
            program.window(place, move |m| out.send(m));
        }
        self.instances.lock().unwrap().insert(place.instance, Instance { program: program.clone(), place, calls });
        let line = Arc::downgrade(self);
        tokio::spawn(async move {
            let (mut files, mut stream) = (Vec::new(), Stream::default());
            // The sound that becomes small while the instrument makes the next one.
            let mut packs: Option<JoinHandle<()>> = None;
            while let Some((mut m, job)) = next.recv().await {
                let Some(line) = line.upgrade() else { return };
                let answer = match line.unpack(&mut m) {
                    Ok(()) => line.call(&program, place, &m, &job, &mut files, &mut stream).await,
                    Err(e) => Err(e),
                };
                match &answer {
                    Ok(_) => stream.step(m.function),
                    Err(_) if matches!(m.function, instance::PROCESS | instance::PROCESS_SMALL) => stream.fail(),
                    Err(_) => {}
                }
                if answer.is_ok() && matches!(m.function, instance::START_PROCESSING | instance::STOP_PROCESSING) {
                    line.out.box_.lock().unwrap().play(place.instance, m.function == instance::START_PROCESSING);
                }
                if let Ok(Body::Later(body)) = answer {
                    // One at a time, so that sound does not pile up when it is made faster than it becomes small.
                    if let Some(before) = packs.take() {
                        let _ = before.await;
                    }
                    packs = Some(tokio::spawn(async move { line.answer(&m, body.await).await }));
                    continue;
                }
                line.answer(&m, answer).await;
            }
        });
    }
    async fn call(&self, p: &Arc<Program>, place: Place, m: &Message, job: &Job, files: &mut Vec<String>, stream: &mut Stream) -> Answer<Body> {
        if job.stop.load(Ordering::Relaxed) {
            return Err(Failure::new(status::CANCELLED, "not needed any more"));
        }
        // Only a device needs sound that is not exact (spec §71.5).
        if matches!(m.function, instance::RENDER_SMALL | instance::PROCESS_SMALL) && self.peer.phone.is_none() {
            return Err(Failure::new(status::UNSUPPORTED, "this line has exact sound only"));
        }
        let (mut function, mut small) = (m.function, None);
        let mut body = match m.function {
            instance::RENDER_SMALL => {
                let (rate, body) = bitrate(&m.body)?;
                (function, small) = (instance::RENDER, Some(rate));
                body.to_vec()
            }
            instance::PROCESS_SMALL => {
                function = instance::PROCESS;
                stream.small(&m.body)?.to_vec()
            }
            instance::PROCESS => {
                stream.exact()?;
                m.body.clone()
            }
            _ => m.body.clone(),
        };
        let mut rate = None;
        if function == instance::CONTROL {
            let op = i32::from_le_bytes(body.get(..4).ok_or_else(|| invalid("no opcode"))?.try_into().unwrap());
            if op == CONFIGURE {
                let mut v = Value::decode(&body[4..]).map_err(|_| invalid("no CBOR"))?;
                rate = v.get("sample_rate").number();
                if let Value::Map(entries) = &mut v {
                    entries.retain(|(k, _)| k != "local");
                    entries.push(("local".into(), Value::Bool(self.peer.phone.is_none())));
                }
                body.truncate(4);
                body.extend(v.encode());
            } else if matches!(op, SET_FILE | RUN_COMMAND) {
                let v = Value::decode(&body[4..]).map_err(|_| invalid("no CBOR"))?;
                let paths = program::with_paths(&v, &p.shelf)?;
                if op == SET_FILE {
                    files.push(format!("{:?} {:?} {:?}", v.get("slot").text(), v.get("name").text(), v.get("uri").text()));
                    files.sort();
                    files.dedup();
                }
                body.truncate(4);
                body.extend(paths.encode());
            }
        }
        let key = (function == instance::RENDER).then(|| {
            let mut h = Sha256::new();
            let version = p.text("version");
            for part in [FORM, VERSION.as_bytes(), p.id.as_bytes(), version.as_bytes(), files.join("\n").as_bytes(), &body] {
                h.update((part.len() as u64).to_le_bytes());
                h.update(part);
            }
            hex(&h.finalize())
        });
        if let Some(kept) = key.as_ref().and_then(|k| self.app.sounds.get(self.store(), k)) {
            return Ok(match small {
                None if self.peer.compress => Body::Sound(kept),
                _ => Body::Later(Box::pin(sing(kept, small, self.peer.compress))),
            });
        }
        let call = program::number();
        *job.at.lock().unwrap() = Some((p.clone(), place, call));
        let answer = p.call(place, call, function, body, Box::new(self.progress(m))).await?;
        if let Some(k) = key {
            p.works();
            // Silence is not kept, as a sample library may still be loading when it is used first.
            let keeps = !encoded_sound_is_silent(&answer);
            let (app, id) = (self.app.clone(), self.store().to_string());
            let put = move |kept: &Kept| {
                if keeps {
                    app.sounds.put(&id, k, kept.clone(), app.sound_bytes());
                }
            };
            if self.peer.compress || small.is_some() {
                let packs = self.peer.compress;
                return Ok(Body::Later(Box::pin(async move {
                    let whole = Arc::new(answer);
                    let own = whole.clone();
                    let keep = tokio::task::spawn_blocking(move || {
                        let kept = Kept::new(own.to_vec());
                        put(&kept);
                        kept
                    });
                    let Some(bitrate) = small else {
                        let kept = keep.await?;
                        return if packs { Ok(Body::Sound(kept)) } else { Ok(Body::Whole(Arc::unwrap_or_clone(whole))) };
                    };
                    // Both forms are made side by side.
                    let (little, kept) = tokio::join!(tokio::task::spawn_blocking(move || shrink(&whole, bitrate)), keep);
                    Ok(smaller(little??, kept?, packs))
                })));
            }
            // On this computer nobody waits until it is small.
            if keeps {
                let own = answer.clone();
                tokio::task::spawn_blocking(move || put(&Kept::new(own)));
            }
            return Ok(Body::Whole(answer));
        }
        if let Some(r) = rate {
            stream.rate = r;
        }
        if m.function == instance::PROCESS_SMALL {
            return stream.packets(&answer).map(Body::Small);
        }
        Ok(Body::Whole(answer))
    }
}

fn shrink(whole: &[u8], bitrate: u32) -> Answer<Vec<u8>> {
    opus::small(whole, bitrate).ok_or_else(|| Failure::new(status::INTERNAL, "the sound cannot become small"))
}
/// Exact sound may be the smaller one, as when it is very short.
fn smaller(little: Vec<u8>, kept: Kept, packs: bool) -> Body {
    if packs && little.len() >= kept.body.len() { Body::Sound(kept) } else { Body::Small(little) }
}
/// The answer with a sound that was made before, in the form that is asked for.
async fn sing(kept: Kept, small: Option<u32>, packs: bool) -> Answer<Body> {
    tokio::task::spawn_blocking(move || {
        let whole = kept.plain();
        Ok(match small {
            None => Body::Whole(whole),
            Some(bitrate) => smaller(shrink(&whole, bitrate)?, kept, packs),
        })
    })
    .await?
}

/// Returns `true` if nothing of an encoded `protocol::sound::Sound` can be heard, in any of its outputs.
fn encoded_sound_is_silent(bytes: &[u8]) -> bool {
    let silent = |one: &[u8]| View::new(one).is_none_or(|v| v.is_silent());
    split(bytes).is_none_or(|(main, others)| silent(&main) && others.iter().all(|(_, s)| silent(s)))
}

/// A piece of a file from the site. True when it was the last one.
fn write(shelf: &Shelf, path: &str, offset: u64, size: u64, data: &[u8]) -> Answer<bool> {
    shelf.may(path, size)?;
    let part = shelf.part(&format!("{}.upload", hex(&Sha256::digest(path))));
    if data.len() > PIECE || offset.checked_add(data.len() as u64).is_none_or(|end| end > size) {
        return Err(invalid("the piece is too large"));
    }
    let mut f = fs::File::options().create(offset == 0).truncate(offset == 0).write(true).append(offset > 0).open(&part)?;
    if offset > 0 && f.metadata()?.len() != offset {
        return Err(invalid("a piece is missing"));
    }
    f.write_all(data)?;
    if offset + (data.len() as u64) < size {
        return Ok(false);
    }
    drop(f);
    let sha256 = crate::shelf::hash_file(&part)?;
    shelf.put(path, &part, sha256, None)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::sound::{Samples, Sound};

    #[test]
    fn silence_check_skips_phonemes_payload() {
        let ph = vec![map! { "note" => 0u32, "index" => 0u32, "phoneme" => "a", "start" => 0i32, "end" => 100i32, "base_start" => 0i32, "base_end" => 100i32 }];
        let silent = Sound { lead: 0, rate: 24000.0, samples: Samples::S16(vec![Arc::new(vec![0; 64])]), gain_hz: 0.0, gain: Vec::new(), phonemes: Some(ph.clone()), outputs: Vec::new() }.encode();
        assert!(encoded_sound_is_silent(&silent));
        let loud = Sound { lead: 0, rate: 24000.0, samples: Samples::S16(vec![Arc::new(vec![0, 1000, -1000, 0])]), gain_hz: 0.0, gain: Vec::new(), phonemes: Some(ph), outputs: Vec::new() }.encode();
        assert!(!encoded_sound_is_silent(&loud));
    }
}
