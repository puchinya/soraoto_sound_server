//! The programs of the instruments. Each runs as a process of its own, and may end without harm to the others.
use crate::{
    catalog::{self, PluginFormat},
    shelf::{Answer, Shelf, hex, invalid},
};
use protocol::{Failure, Kind, Message, Value, event, pipe, server, status, window};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

/// Numbers for the instances and calls of all programs.
static NEXT: AtomicU32 = AtomicU32::new(1);
pub fn number() -> u32 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}
/// It ended again after it was started again.
const MOST_ENDS: u32 = 2;
/// Default idle spin-down timeout for dynamic plugin child processes (VST3 / AU).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// A plugin may wait for its user while it is loaded, such as with a window for its license, and nobody sees that here.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs a program to its end, but not longer than `limit`.
async fn output_within(cmd: &mut Command, limit: Duration) -> io::Result<std::process::Output> {
    let late = |_| io::Error::new(io::ErrorKind::TimedOut, format!("--describe did not end within {} seconds", limit.as_secs()));
    tokio::time::timeout(limit, cmd.kill_on_drop(true).output()).await.map_err(late)?
}

type Progress = Box<dyn Fn(Value) + Send + Sync>;
type Heard = Box<dyn Fn(Message) + Send + Sync>;
type OnDetailed = Box<dyn Fn(&str, &[u8], &str) + Send + Sync>;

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
    /// Active instance IDs belonging to this process turn.
    instances: HashSet<u32>,
    /// Pending idle-shutdown timer scheduled once `instances` becomes empty.
    idle: Option<JoinHandle<()>>,
    /// Ends the process.
    _stop: oneshot::Sender<()>,
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(idle) = self.idle.take() {
            idle.abort();
        }
    }
}
#[derive(Default)]
struct State {
    running: Option<Running>,
    turn: u32,
    ends: u32,
    reason: String,
}

#[derive(Clone)]
pub struct Meta {
    pub descriptor: Value,
    pub descriptor_bytes: Vec<u8>,
    pub archive: Vec<u8>,
    pub archive_sha256: String,
    pub detailed: bool,
    pub archive_loaded: bool,
}

/// Parameters for creating a dynamic (VST3 / AU) plugin `Program` entry.
pub struct DynamicProgramSpec {
    pub format: PluginFormat,
    pub id: String,
    pub path: PathBuf,
    pub args: Vec<String>,
    pub descriptor: Value,
    pub descriptor_bytes: Vec<u8>,
    pub archive: Vec<u8>,
    pub archive_sha256: String,
    pub detailed: bool,
    pub archive_loaded: bool,
    pub idle_timeout: Option<Duration>,
}

pub struct Program {
    pub id: String,
    pub format: PluginFormat,
    pub shelf: Shelf,
    path: PathBuf,
    args: Vec<String>,
    idle_timeout: Option<Duration>,
    meta: Mutex<Meta>,
    refresh_lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Who hears the windows, by the instance.
    windows: Mutex<HashMap<u32, Heard>>,
    /// Tells that the state or metadata is another one.
    told: Box<dyn Fn() + Send + Sync>,
    /// Called when lazy `--describe` resolves a detailed descriptor and archive hash.
    on_detailed: Option<OnDetailed>,
}
/// An instance in a process. It is gone with it.
#[derive(Clone, Copy, PartialEq)]
pub struct Place {
    pub instance: u32,
    turn: u32,
}

impl Program {
    /// Asks a builtin program what it is via `--describe`.
    pub async fn open(path: &Path, homes: &Path, told: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        let fail = |e: String| format!("{}: {e}", path.display());
        let mut cmd = Command::new(path);
        cmd.arg("--describe").stdin(Stdio::null()).stderr(Stdio::inherit());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let out = output_within(&mut cmd, DESCRIBE_TIMEOUT).await.map_err(|e| fail(e.to_string()))?;
        let v = Value::decode(&out.stdout).map_err(|_| fail("it does not say what it is".into()))?;
        let bytes = |key: &str| v.get(key).bytes().map(<[u8]>::to_vec).ok_or_else(|| fail(format!("it has no {key}")));
        let (descriptor_bytes, archive) = (bytes("descriptor")?, bytes("archive")?);
        let descriptor = Value::decode(&descriptor_bytes).map_err(|_| fail("its descriptor is broken".into()))?;
        let id = descriptor
            .get("id")
            .text()
            .filter(|i| catalog::valid_id(PluginFormat::Builtin, i))
            .ok_or_else(|| fail("its id is wrong".into()))?
            .to_string();
        let shelf = Shelf::open(homes.join(&id), &descriptor).map_err(|e| fail(e.to_string()))?;
        let archive_sha256 = hex(&Sha256::digest(&archive));
        Ok(Self {
            id,
            format: PluginFormat::Builtin,
            shelf,
            path: path.into(),
            args: Vec::new(),
            idle_timeout: None,
            meta: Mutex::new(Meta { descriptor, descriptor_bytes, archive, archive_sha256, detailed: true, archive_loaded: true }),
            refresh_lock: tokio::sync::Mutex::new(()),
            state: Mutex::default(),
            windows: Mutex::default(),
            told: Box::new(told),
            on_detailed: None,
        })
    }

    /// Creates a lazy dynamic (VST3 / AU) plugin entry backed by a multi-plugin host binary.
    pub fn open_dynamic(
        spec: DynamicProgramSpec,
        homes: &Path,
        told: impl Fn() + Send + Sync + 'static,
        on_detailed: impl Fn(&str, &[u8], &str) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let fail = |e: String| format!("{}: {e}", spec.path.display());
        if !catalog::valid_id(spec.format, &spec.id) {
            return Err(fail(format!("invalid {} id {}", spec.format.as_str(), spec.id)));
        }
        let shelf = Shelf::open_lazy(homes.join(&spec.id), &spec.descriptor).map_err(|e| fail(e.to_string()))?;
        Ok(Self {
            id: spec.id,
            format: spec.format,
            shelf,
            path: spec.path,
            args: spec.args,
            idle_timeout: spec.idle_timeout,
            meta: Mutex::new(Meta {
                descriptor: spec.descriptor,
                descriptor_bytes: spec.descriptor_bytes,
                archive: spec.archive,
                archive_sha256: spec.archive_sha256,
                detailed: spec.detailed,
                archive_loaded: spec.archive_loaded,
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
            state: Mutex::default(),
            windows: Mutex::default(),
            told: Box::new(told),
            on_detailed: Some(Box::new(on_detailed)),
        })
    }

    pub fn text(&self, key: &str) -> String {
        self.meta.lock().unwrap().descriptor.get(key).text().unwrap_or_default().to_string()
    }
    pub fn meta(&self) -> Meta {
        self.meta.lock().unwrap().clone()
    }
    pub fn archive(&self) -> Vec<u8> {
        self.meta.lock().unwrap().archive.clone()
    }
    pub fn is_detailed(&self) -> bool {
        self.meta.lock().unwrap().detailed
    }
    pub fn is_archive_loaded(&self) -> bool {
        self.meta.lock().unwrap().archive_loaded
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lazily runs `<host> <args...> --describe` for a dynamic plugin to populate its full descriptor and archive.
    pub async fn refresh_details(&self) -> Answer<()> {
        let _guard = self.refresh_lock.lock().await;
        {
            let m = self.meta.lock().unwrap();
            if m.detailed && m.archive_loaded {
                return Ok(());
            }
        }
        self.shelf.ensure_ready().map_err(|e| Failure::new(status::INTERNAL, e.to_string()))?;
        let mut cmd = Command::new(&self.path);
        cmd.args(&self.args)
            .arg("--describe")
            .env("SORAOTO_HOME", &self.shelf.folder)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let out = output_within(&mut cmd, DESCRIBE_TIMEOUT).await.map_err(|e| Failure::new(status::INTERNAL, format!("{}: {e}", self.path.display())))?;
        if !out.status.success() {
            return Err(Failure::new(status::INTERNAL, format!("{}: --describe exited with {}", self.path.display(), out.status)));
        }
        let v = Value::decode(&out.stdout).map_err(|_| Failure::new(status::INTERNAL, "it does not say what it is"))?;
        let bytes = |key: &str| v.get(key).bytes().map(<[u8]>::to_vec).ok_or_else(|| Failure::new(status::INTERNAL, format!("it has no {key}")));
        let (descriptor_bytes, archive) = (bytes("descriptor")?, bytes("archive")?);
        let descriptor = Value::decode(&descriptor_bytes).map_err(|_| Failure::new(status::INTERNAL, "its descriptor is broken"))?;
        if descriptor.get("id").text() != Some(self.id.as_str()) {
            return Err(Failure::new(status::INTERNAL, format!("descriptor id mismatch for {}", self.id)));
        }
        let archive_sha256 = hex(&Sha256::digest(&archive));
        self.shelf.update_slots(&descriptor).map_err(|e| Failure::new(status::INTERNAL, e.to_string()))?;
        {
            let mut m = self.meta.lock().unwrap();
            m.descriptor = descriptor;
            m.descriptor_bytes = descriptor_bytes.clone();
            m.archive = archive;
            m.archive_sha256 = archive_sha256.clone();
            m.detailed = true;
            m.archive_loaded = true;
        }
        if let Some(cb) = &self.on_detailed {
            cb(&self.id, &descriptor_bytes, &archive_sha256);
        }
        (self.told)();
        Ok(())
    }

    /// Returns the plugin archive ZIP, lazily fetching it via `--describe` if not yet loaded.
    pub async fn get_archive(&self) -> Answer<Vec<u8>> {
        if !self.is_archive_loaded() {
            self.refresh_details().await?;
        }
        Ok(self.archive())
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

    fn schedule_idle_locked(self: &Arc<Self>, running: &mut Running) {
        if let Some(old) = running.idle.take() {
            old.abort();
        }
        if !running.instances.is_empty() {
            return;
        }
        let Some(delay) = self.idle_timeout else { return };
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let own = self.clone();
        let turn = running.turn;
        running.idle = Some(handle.spawn(async move {
            tokio::time::sleep(delay).await;
            let stopped = {
                let mut s = own.state.lock().unwrap();
                if s.running.as_ref().is_some_and(|r| r.turn == turn && r.instances.is_empty()) {
                    s.running = None;
                    true
                } else {
                    false
                }
            };
            if stopped {
                (own.told)();
            }
        }));
    }

    fn start(self: &Arc<Self>, s: &mut State) -> io::Result<()> {
        self.shelf.ensure_ready()?;
        let mut cmd = Command::new(&self.path);
        cmd.args(&self.args)
            .env("SORAOTO_HOME", &self.shelf.folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd.spawn()?;
        let (mut input, mut output) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let (to, mut from) = mpsc::unbounded_channel::<Message>();
        let (stop, stopped) = oneshot::channel();
        let waiting: Arc<Mutex<Option<HashMap<u32, Wait>>>> = Arc::new(Mutex::new(Some(HashMap::new())));
        s.turn += 1;
        s.running = Some(Running {
            to,
            waiting: waiting.clone(),
            turn: s.turn,
            instances: HashSet::new(),
            idle: None,
            _stop: stop,
        });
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
                    if m.kind == Kind::Event && m.function == event::SOUND {
                        // What has another form would break the line.
                        if window::seconds(&m.body).is_some() && let Some(heard) = own.windows.lock().unwrap().get(&m.instance) {
                            heard(m);
                        }
                        continue;
                    }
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
            let instance = number();
            let turn = s.turn;
            if let Some(r) = s.running.as_mut() {
                if let Some(idle) = r.idle.take() {
                    idle.abort();
                }
                r.instances.insert(instance);
            }
            Place { instance, turn }
        };
        if let Err(e) = self.call(place, number(), server::CREATE, Vec::new(), Box::new(|_| ())).await {
            let mut s = self.state.lock().unwrap();
            if let Some(r) = s.running.as_mut().filter(|r| r.turn == place.turn) {
                r.instances.remove(&place.instance);
                self.schedule_idle_locked(r);
            }
            return Err(e);
        }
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
    /// Hears the sound of the window of an instance, until it is destroyed.
    pub fn window(&self, place: Place, heard: impl Fn(Message) + Send + Sync + 'static) {
        self.windows.lock().unwrap().insert(place.instance, Box::new(heard));
    }
    pub fn destroy(self: &Arc<Self>, place: Place) {
        self.windows.lock().unwrap().remove(&place.instance);
        let _ = self.send(place, Message::call(server::DESTROY, place.instance, number(), Vec::new()), None);
        let mut s = self.state.lock().unwrap();
        if let Some(r) = s.running.as_mut().filter(|r| r.turn == place.turn) {
            r.instances.remove(&place.instance);
            self.schedule_idle_locked(r);
        }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_program_that_never_says_what_it_is_ends() {
        let mut cmd = Command::new("sleep");
        let e = output_within(cmd.arg("30"), Duration::from_millis(100)).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }
}
