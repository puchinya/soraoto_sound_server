//! The programs of the instruments. Each runs as a process of its own, and may end without harm to the others.
use crate::shelf::{Answer, Shelf, hex, invalid};
use protocol::{Failure, Kind, Message, Value, event, pipe, server, status};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{mpsc, oneshot},
};

/// Numbers for the instances and calls of all programs.
static NEXT: AtomicU32 = AtomicU32::new(1);
pub fn number() -> u32 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}
/// It ended again after it was started again.
const MOST_ENDS: u32 = 2;

type Progress = Box<dyn Fn(Value) + Send + Sync>;
struct Wait {
    done: oneshot::Sender<Answer<Vec<u8>>>,
    progress: Progress,
}
/// A process that runs.
struct Running {
    to: mpsc::UnboundedSender<Message>,
    waiting: Arc<Mutex<Option<HashMap<u32, Wait>>>>,
    /// Which start of the program this is.
    turn: u32,
    /// Ends the process.
    _stop: oneshot::Sender<()>,
}
#[derive(Default)]
struct State {
    running: Option<Running>,
    turn: u32,
    ends: u32,
    reason: String,
}
pub struct Program {
    pub id: String,
    pub descriptor: Value,
    pub descriptor_bytes: Vec<u8>,
    pub archive: Vec<u8>,
    pub archive_sha256: String,
    pub shelf: Shelf,
    path: PathBuf,
    state: Mutex<State>,
    /// Tells that the state is another one.
    told: Box<dyn Fn() + Send + Sync>,
}
/// An instance in a process. It is gone with it.
#[derive(Clone, Copy, PartialEq)]
pub struct Place {
    pub instance: u32,
    turn: u32,
}

impl Program {
    /// Asks the program what it is.
    pub async fn open(path: &Path, homes: &Path, told: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        let fail = |e: String| format!("{}: {e}", path.display());
        let mut cmd = Command::new(path);
        cmd.arg("--describe").stdin(Stdio::null()).stderr(Stdio::inherit());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let out = cmd.output().await.map_err(|e| fail(e.to_string()))?;
        let v = Value::decode(&out.stdout).map_err(|_| fail("it does not say what it is".into()))?;
        let bytes = |key: &str| v.get(key).bytes().map(<[u8]>::to_vec).ok_or_else(|| fail(format!("it has no {key}")));
        let (descriptor_bytes, archive) = (bytes("descriptor")?, bytes("archive")?);
        let descriptor = Value::decode(&descriptor_bytes).map_err(|_| fail("its descriptor is broken".into()))?;
        let id = descriptor.get("id").text().filter(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && !i.starts_with('.')).ok_or_else(|| fail("its id is wrong".into()))?.to_string();
        let shelf = Shelf::open(homes.join(&id), &descriptor).map_err(|e| fail(e.to_string()))?;
        Ok(Self { id, descriptor, descriptor_bytes, archive_sha256: hex(&Sha256::digest(&archive)), archive, shelf, path: path.into(), state: Mutex::default(), told: Box::new(told) })
    }
    pub fn text(&self, key: &str) -> &str {
        self.descriptor.get(key).text().unwrap_or_default()
    }
    /// `ready`, `running` or `stopped`, and why.
    pub fn state(&self) -> (&'static str, String) {
        let s = self.state.lock().unwrap();
        (if s.running.is_some() { "running" } else if s.ends >= MOST_ENDS { "stopped" } else { "ready" }, s.reason.clone())
    }
    /// Ends the process, and lets it begin again when it is needed.
    pub fn restart(&self) {
        let mut s = self.state.lock().unwrap();
        (s.running, s.ends, s.reason) = (None, 0, String::new());
        drop(s);
        (self.told)();
    }
    /// Ends the process without clearing its state counter.
    pub fn stop(&self) {
        let mut s = self.state.lock().unwrap();
        s.running = None;
    }
    /// A phrase was made, so an end before it does not count any more.
    pub fn works(&self) {
        self.state.lock().unwrap().ends = 0;
    }

    fn start(self: &Arc<Self>, s: &mut State) -> io::Result<()> {
        let mut cmd = Command::new(&self.path);
        cmd.env("SORAOTO_HOME", &self.shelf.folder).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd.spawn()?;
        let (mut input, mut output) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let (to, mut from) = mpsc::unbounded_channel::<Message>();
        let (stop, stopped) = oneshot::channel();
        let waiting: Arc<Mutex<Option<HashMap<u32, Wait>>>> = Arc::new(Mutex::new(Some(HashMap::new())));
        s.turn += 1;
        s.running = Some(Running { to, waiting: waiting.clone(), turn: s.turn, _stop: stop });
        let (own, turn) = (self.clone(), s.turn);
        tokio::spawn(async move {
            while let Some(m) = from.recv().await {
                let bytes = m.encode();
                if input.write_u32_le(bytes.len() as u32).await.is_err() || input.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let read = async {
                while let Ok(n) = output.read_u32_le().await {
                    let mut bytes = vec![0; n as usize];
                    if n as usize > pipe::MOST || output.read_exact(&mut bytes).await.is_err() {
                        break;
                    }
                    let Some(m) = Message::decode(&bytes) else { break };
                    let mut all = waiting.lock().unwrap();
                    let Some(all) = all.as_mut() else { break };
                    match m.kind {
                        Kind::Return => {
                            if let Some(w) = all.remove(&m.call) {
                                let failed = || Failure::new(m.status, String::from_utf8_lossy(&m.body));
                                let _ = w.done.send(if m.status < 0 { Err(failed()) } else { Ok(m.body) });
                            }
                        }
                        Kind::Event if m.function == event::PROGRESS => {
                            if let (Some(w), Ok(v)) = (all.get(&m.call), Value::decode(&m.body)) {
                                (w.progress)(v);
                            }
                        }
                        _ => {}
                    }
                }
            };
            let asked = tokio::select! { _ = read => false, _ = stopped => true };
            let _ = child.start_kill();
            let code = child.wait().await.map_or_else(|e| e.to_string(), |c| c.to_string());
            if !asked {
                let mut s = own.state.lock().unwrap();
                if s.running.as_ref().is_some_and(|r| r.turn == turn) {
                    s.running = None;
                    s.ends += 1;
                    s.reason = format!("the program ended ({code})");
                }
            }
            // Dropping them tells everybody who waits.
            waiting.lock().unwrap().take();
            (own.told)();
        });
        (self.told)();
        Ok(())
    }

    /// Begins an instance, and the process when it does not run.
    pub async fn create(self: &Arc<Self>) -> Answer<Place> {
        let place = {
            let mut s = self.state.lock().unwrap();
            if s.running.is_none() {
                if s.ends >= MOST_ENDS {
                    return Err(Failure::new(status::BAD_STATE, s.reason.clone()));
                }
                self.start(&mut s).map_err(|e| Failure::new(status::INTERNAL, format!("{}: {e}", self.path.display())))?;
            }
            Place { instance: number(), turn: s.turn }
        };
        self.call(place, number(), server::CREATE, Vec::new(), Box::new(|_| ())).await?;
        Ok(place)
    }
    fn send(&self, place: Place, m: Message, wait: Option<Wait>) -> Answer {
        let s = self.state.lock().unwrap();
        let gone = || Failure::new(status::BAD_STATE, if s.reason.is_empty() { "the program was started again".into() } else { s.reason.clone() });
        let running = s.running.as_ref().filter(|r| r.turn == place.turn).ok_or_else(gone)?;
        if let Some(w) = wait {
            running.waiting.lock().unwrap().as_mut().ok_or_else(gone)?.insert(m.call, w);
        }
        running.to.send(m).map_err(|_| gone())
    }
    /// `call` comes from `number`, so that `cancel` can name it.
    pub async fn call(&self, place: Place, call: u32, function: u16, body: Vec<u8>, progress: Progress) -> Answer<Vec<u8>> {
        let (done, answer) = oneshot::channel();
        self.send(place, Message::call(function, place.instance, call, body), Some(Wait { done, progress }))?;
        answer.await.unwrap_or_else(|_| Err(Failure::new(status::BAD_STATE, "the program ended")))
    }
    pub fn cancel(&self, place: Place, call: u32) {
        let _ = self.send(place, Message { kind: Kind::Cancel, ..Message::call(0, place.instance, call, Vec::new()) }, None);
    }
    pub fn destroy(&self, place: Place) {
        let _ = self.send(place, Message::call(server::DESTROY, place.instance, number(), Vec::new()), None);
    }
}

/// Puts the place of a file on this computer where the site names its content. Nothing else can be named.
pub fn with_paths(v: &Value, shelf: &Shelf) -> Answer<Value> {
    Ok(match v {
        Value::Map(m) => Value::Map(
            m.iter()
                .map(|(k, v)| {
                    let Value::Text(uri) = v else { return Ok((k.clone(), with_paths(v, shelf)?)) };
                    if k != "uri" {
                        return Ok((k.clone(), v.clone()));
                    }
                    let sha256 = uri.strip_prefix("asset://").ok_or_else(|| invalid(format!("{uri} is not an asset")))?;
                    let path = shelf.find(sha256).ok_or_else(|| Failure::new(status::ASSET_UNAVAILABLE, "a file is not on this computer"))?;
                    Ok((k.clone(), path.to_string_lossy().into_owned().into()))
                })
                .collect::<Answer<_>>()?,
        ),
        Value::List(l) => Value::List(l.iter().map(|v| with_paths(v, shelf)).collect::<Answer<_>>()?),
        v => v.clone(),
    })
}
