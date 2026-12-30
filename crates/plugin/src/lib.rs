//! The program of an instrument: it speaks the messages of the server over its standard input and output, and has one
//! thread for each instance, so that a screen answers while another instance sings.
pub mod block;
pub mod window;
pub use protocol::sound::{Samples, Sound};
use protocol::{Failure, Kind, Message, Value, event, instance, map, pipe, status};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::File,
    io::{self, BufReader, Write},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, atomic::AtomicBool, atomic::Ordering, mpsc},
    thread,
};

pub type Answer<T = ()> = Result<T, Failure>;
pub fn unsupported<T>(what: &str) -> Answer<T> {
    Err(Failure::new(status::UNSUPPORTED, format!("{what} is not supported")))
}
pub fn invalid(reason: impl Into<String>) -> Failure {
    Failure::new(status::INVALID_ARGUMENT, reason)
}

/// Opcodes of spec §23.4 and §70.4.
pub mod opcode {
    pub const GET_DESCRIPTOR: i32 = 1;
    pub const CONFIGURE: i32 = 2;
    pub const SET_PARAMETER_VALUES: i32 = 9;
    pub const GET_STATE: i32 = 36;
    pub const SET_STATE: i32 = 37;
    pub const CHECK_STATE: i32 = 38;
    pub const LIST_FILES: i32 = 39;
    pub const GET_FILE: i32 = 40;
    pub const SET_FILE: i32 = 41;
    pub const RUN_COMMAND: i32 = 42;
    pub const UI_EVENTS: i32 = 43;
    pub const GET_UI_OUTPUT: i32 = 44;
}

/// A file in a place of the user. It stays where it is.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotFile {
    pub slot: String,
    pub name: String,
    pub size: u64,
    pub path: PathBuf,
}
impl SlotFile {
    pub fn read(v: &Value) -> Answer<Self> {
        let text = |key| v.get(key).text().map(str::to_string);
        (|| Some(Self { slot: text("slot")?, name: text("name")?, size: v.get("size").int()? as u64, path: text("uri")?.into() }))().ok_or_else(|| invalid("a file needs its slot, name, size and uri"))
    }
    fn listed(&self) -> Value {
        map! { "slot" => self.slot.as_str(), "name" => self.name.as_str(), "size" => self.size, "revision" => 0u32 }
    }
}

/// What a call that takes time can say and ask.
pub struct Call {
    number: u32,
    instance: u32,
    cancelled: Arc<AtomicBool>,
    out: Out,
}
impl Call {
    /// An error once nobody wants the answer any more.
    pub fn progress(&self, share: f64, title: &str) -> Answer {
        self.wanted()?;
        self.out.send(&Message::event(event::PROGRESS, self.instance, self.number, &map! { "share" => share, "title" => title }));
        Ok(())
    }
    pub fn wanted(&self) -> Answer {
        if self.cancelled.load(Ordering::Relaxed) { Err(Failure::new(status::CANCELLED, "not needed any more")) } else { Ok(()) }
    }
}

/// One instance. Calls come one after the other.
#[allow(unused_variables)]
pub trait Instrument {
    /// `value` is from 0 to 1.
    fn set_parameter(&mut self, id: u32, value: f64) {}
    /// `target` is "song" or "user". The place and the reason of each problem.
    fn check_state(&self, target: &str, state: &Value) -> Vec<(String, String)> {
        Vec::new()
    }
    fn set_state(&mut self, target: &str, state: &Value) -> Answer {
        unsupported("a state")
    }
    fn state(&self, target: &str) -> Answer<Value> {
        Ok(map! {})
    }
    fn set_file(&mut self, file: SlotFile) -> Answer {
        unsupported("a file")
    }
    /// Those that the state uses.
    fn files(&self) -> Vec<SlotFile> {
        Vec::new()
    }
    fn command(&mut self, id: &str, arguments: &[Value], call: &Call) -> Answer {
        unsupported("a command")
    }
    fn ui_events(&mut self, events: &[Value]) -> Answer {
        unsupported("a screen event")
    }
    /// `UiOutputV1` of the last command or events.
    fn ui_output(&self) -> Value {
        map! { "actions" => Vec::<Value>::new(), "drawings" => Vec::<Value>::new(), "next_timer_ms" => Value::Null }
    }
    /// Makes the sound of a phrase (spec §31.16), as its source has it: the Host changes the rate and the volume.
    fn render(&mut self, request: &Value, call: &Call) -> Answer<Sound> {
        unsupported("render")
    }
    /// Makes the sound between two events. `outputs` has the channels of the main output.
    fn process(&mut self, outputs: &mut [&mut [f32]]) {
        outputs.iter_mut().for_each(|c| c.fill(0.0));
    }
    fn event(&mut self, event: &block::Event) {}
    fn reset(&mut self) {}
}

/// What an instrument knows from the start.
pub struct Begin<'a> {
    pub config: &'a Value,
    pub sample_rate: f64,
    pub editor: bool,
    /// True when the client is connected directly over local WebSocket, false over remote WebRTC.
    pub local: bool,
    /// Where the sound of a window goes that an editor opens. None where it cannot open one.
    pub window: Option<window::Listener>,
    /// The folder with the places of the user, `<slot>/<name>`.
    pub home: PathBuf,
}
impl Begin<'_> {
    /// Its sound comes block by block while somebody plays, not from `render`.
    pub fn realtime(&self) -> bool {
        self.config.get("process_mode").text() == Some("realtime")
    }
}
pub struct Program {
    /// CBOR of `PluginDescriptorV1`.
    pub descriptor: Cow<'static, [u8]>,
    /// The ZIP of spec §70.1.
    pub archive: Cow<'static, [u8]>,
    pub make: fn(&Begin) -> Answer<Box<dyn Instrument>>,
}
/// Takes what `soraoto_plugin_build::generate` wrote.
#[macro_export]
macro_rules! program {
    ($make:expr) => {
        $crate::Program {
            descriptor: std::borrow::Cow::Borrowed(include_bytes!(concat!(env!("OUT_DIR"), "/descriptor.cbor"))),
            archive: std::borrow::Cow::Borrowed(include_bytes!(concat!(env!("OUT_DIR"), "/archive.zip"))),
            make: $make,
        }
    };
}

#[derive(Clone)]
struct Out(Arc<Mutex<File>>);
impl Out {
    fn send(&self, m: &Message) {
        // Without the server there is nobody left to work for.
        if pipe::write(&mut *self.0.lock().unwrap(), m).is_err() {
            std::process::exit(0);
        }
    }
}
/// The standard output for the program alone. What a library or a plugin prints goes to the errors from now on, so this
/// comes before any of them is loaded. Every call gives the same output.
pub fn own_stdout() -> File {
    static OWN: OnceLock<File> = OnceLock::new();
    OWN.get_or_init(pipe_out).try_clone().expect("stdout")
}

/// Keeps the pipe for the messages. What a library prints goes to the errors instead.
#[cfg(unix)]
fn pipe_out() -> File {
    use std::os::fd::FromRawFd;
    // SAFETY: the descriptors 1 and 2 are open, and nothing else owns the copy.
    unsafe {
        let own = libc::dup(1);
        libc::dup2(2, 1);
        File::from_raw_fd(own)
    }
}

/// Keeps the pipe for the messages. What a library prints goes to the errors instead.
#[cfg(windows)]
fn pipe_out() -> File {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    unsafe extern "C" {
        fn _dup2(fd1: i32, fd2: i32) -> i32;
    }

    // SAFETY: stdout is duplicated into a private handle owned solely by the returned `File`,
    // then both Win32 STD_OUTPUT_HANDLE and UCRT fd 1 are redirected to stderr so library prints
    // do not corrupt the framed binary pipe.
    unsafe {
        let process = GetCurrentProcess();
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        assert!(stdout != INVALID_HANDLE_VALUE && stdout != 0, "missing stdout handle");
        let mut own: HANDLE = 0;
        let ok = DuplicateHandle(process, stdout, process, &mut own, 0, 0, DUPLICATE_SAME_ACCESS);
        assert!(ok != 0, "DuplicateHandle(stdout) failed");

        let stderr = GetStdHandle(STD_ERROR_HANDLE);
        if stderr != INVALID_HANDLE_VALUE && stderr != 0 {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, stderr);
        }
        let _ = _dup2(2, 1);

        File::from_raw_handle(own as RawHandle)
    }
}

/// With `--describe` it writes its descriptor and its archive, and otherwise works until its input ends.
pub fn main(program: Program) {
    let home = PathBuf::from(std::env::var_os("SORAOTO_HOME").unwrap_or_default());
    if std::env::args().skip(1).any(|a| a == "--describe") {
        let v = map! { "descriptor" => program.descriptor.to_vec(), "archive" => program.archive.to_vec() };
        own_stdout().write_all(&v.encode()).expect("stdout");
        return;
    }
    let (out, program) = (Out(Arc::new(Mutex::new(own_stdout()))), Arc::new(program));
    let mut from = BufReader::new(io::stdin().lock());
    let mut threads: HashMap<u32, mpsc::Sender<(Message, Arc<AtomicBool>)>> = HashMap::new();
    let mut calls: HashMap<u32, Arc<AtomicBool>> = HashMap::new();
    while let Ok(Some(m)) = pipe::read(&mut from) {
        match m.kind {
            Kind::Cancel => {
                if let Some(c) = calls.get(&m.call) {
                    c.store(true, Ordering::Relaxed);
                }
            }
            Kind::Call if m.function == protocol::server::DESTROY => drop(threads.remove(&m.instance)),
            Kind::Call => {
                let flag = Arc::new(AtomicBool::new(false));
                calls.retain(|_, c| Arc::strong_count(c) > 1);
                calls.insert(m.call, flag.clone());
                if m.function == protocol::server::CREATE {
                    let (tx, rx) = mpsc::channel();
                    threads.insert(m.instance, tx);
                    let (program, out, home) = (program.clone(), out.clone(), home.clone());
                    thread::spawn(move || work(program, out, home, rx));
                }
                let (instance, call) = (m.instance, m.call);
                if threads.get(&instance).is_none_or(|t| t.send((m, flag)).is_err()) {
                    out.send(&Message::answer(instance, call, Err(Failure::new(status::BAD_STATE, "there is no such instance"))));
                }
            }
            _ => {}
        }
    }
    std::process::exit(0);
}

#[derive(PartialEq, PartialOrd, Clone, Copy)]
enum State {
    Initialized,
    Configured,
    Active,
    Processing,
}
struct Instance {
    program: Arc<Program>,
    home: PathBuf,
    made: Option<Box<dyn Instrument>>,
    descriptor: Value,
    editor: bool,
    state: State,
}

fn work(program: Arc<Program>, out: Out, home: PathBuf, calls: mpsc::Receiver<(Message, Arc<AtomicBool>)>) {
    let descriptor = Value::decode(program.descriptor.as_ref()).expect("descriptor");
    let mut own = Instance { program, home, made: None, descriptor, editor: false, state: State::Initialized };
    for (m, cancelled) in calls {
        let call = Call { number: m.call, instance: m.instance, cancelled, out: out.clone() };
        // After a panic nothing is sure any more. The server begins again.
        let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call.wanted().and_then(|_| own.call(&m, &call)))).unwrap_or_else(|_| std::process::exit(101));
        out.send(&Message::answer(m.instance, m.call, answer));
    }
}

impl Instance {
    fn step(&mut self, from: State, to: State) -> Answer<Vec<u8>> {
        if self.state != from || (self.editor && to == State::Active) {
            return Err(Failure::new(status::BAD_STATE, "not possible now"));
        }
        self.state = to;
        Ok(Vec::new())
    }
    fn call(&mut self, m: &Message, call: &Call) -> Answer<Vec<u8>> {
        use instance::*;
        match m.function {
            protocol::server::CREATE => Ok(Vec::new()),
            CONTROL => {
                let (op, body) = m.body.split_at_checked(4).ok_or_else(|| invalid("no opcode"))?;
                let request = Value::decode(body).map_err(|_| invalid("no CBOR"))?;
                self.control(i32::from_le_bytes(op.try_into().unwrap()), &request, call)
            }
            ACTIVATE => self.step(State::Configured, State::Active),
            DEACTIVATE => self.step(State::Active, State::Configured),
            START_PROCESSING => self.step(State::Active, State::Processing),
            STOP_PROCESSING => self.step(State::Processing, State::Active),
            RESET => {
                self.step(State::Active, State::Active)?;
                self.made()?.reset();
                Ok(Vec::new())
            }
            LATENCY_SAMPLES => Ok(0i32.to_le_bytes().to_vec()),
            TAIL_SAMPLES => Ok(0i64.to_le_bytes().to_vec()),
            PROCESS => {
                if self.state != State::Processing {
                    return Err(Failure::new(status::BAD_STATE, "it is not processing"));
                }
                let mut body = m.body.clone();
                block::run(&mut body, self.made()?.as_mut())?;
                Ok(body)
            }
            RENDER => {
                let request = Value::decode(&m.body).map_err(|_| invalid("no CBOR"))?;
                Ok(self.made()?.render(&request, call)?.encode())
            }
            _ => unsupported("this function"),
        }
    }
    fn made(&mut self) -> Answer<&mut Box<dyn Instrument>> {
        self.made.as_mut().ok_or_else(|| Failure::new(status::BAD_STATE, "it is not configured"))
    }
    fn control(&mut self, op: i32, request: &Value, call: &Call) -> Answer<Vec<u8>> {
        use opcode::*;
        if self.state == State::Processing {
            return Err(Failure::new(status::BAD_STATE, "it is processing"));
        }
        match op {
            GET_DESCRIPTOR => return Ok(self.program.descriptor.to_vec()),
            CONFIGURE => {
                let (editor, local) = (request.get("role").text() == Some("editor"), request.get("local") != &Value::Bool(false));
                let out = call.out.clone();
                let begin = Begin {
                    config: request,
                    sample_rate: request.get("sample_rate").number().ok_or_else(|| invalid("no sample rate"))?,
                    editor,
                    local,
                    window: (editor && local).then(|| window::Listener { instance: call.instance, send: Arc::new(move |m| out.send(m)) }),
                    home: self.home.clone(),
                };
                self.editor = begin.editor;
                self.made = Some((self.program.make)(&begin)?);
                self.state = State::Configured;
                return Ok(Vec::new());
            }
            _ => {}
        }
        if matches!(op, RUN_COMMAND | UI_EVENTS | GET_UI_OUTPUT) && !self.editor {
            return Err(Failure::new(status::BAD_STATE, "only an editor does this"));
        }
        let types: Vec<Value> = match op {
            RUN_COMMAND => {
                let id = request.get("id").text();
                let command = self.descriptor.get("commands").list().iter().find(|c| c.get("id").text() == id).ok_or_else(|| invalid("there is no such command"))?;
                command.get("parameters").list().iter().map(|p| p.get("type").clone()).collect()
            }
            _ => Vec::new(),
        };
        let editor = self.editor;
        let made = self.made()?;
        let target = || match request.get("target").text() {
            Some(t @ "song") => Ok(t.to_string()),
            Some(t @ "user") if editor => Ok(t.to_string()),
            _ => Err(invalid("no such target")),
        };
        let done = |v: Value| Ok(v.encode());
        let check = |made: &dyn Instrument, target: &str| {
            let state = request.get("state");
            if matches!(state, Value::Map(_)) { Ok(made.check_state(target, state)) } else { Err(invalid("a state is a map")) }
        };
        match op {
            SET_PARAMETER_VALUES => {
                let values = request.get("values").list().iter().map(|v| Some((u32::try_from(v.get("parameter_id").int()?).ok()?, v.get("value").get("normalized").number().filter(|n| (0.0..=1.0).contains(n))?)));
                for (id, value) in values.collect::<Option<Vec<_>>>().ok_or_else(|| invalid("a value is not from 0 to 1"))? {
                    made.set_parameter(id, value);
                }
            }
            GET_STATE => return done(map! { "state" => made.state(&target()?)? }),
            CHECK_STATE => {
                let found = check(made.as_ref(), &target()?)?;
                return done(map! { "problems" => found.into_iter().map(|(path, message)| map! { "path" => path, "message" => message }).collect::<Vec<_>>() });
            }
            SET_STATE => {
                let target = target()?;
                if let Some((path, message)) = check(made.as_ref(), &target)?.first() {
                    return Err(invalid(format!("{path}: {message}")));
                }
                made.set_state(&target, request.get("state"))?;
            }
            LIST_FILES => return done(map! { "files" => made.files().iter().map(SlotFile::listed).collect::<Vec<_>>() }),
            SET_FILE => made.set_file(SlotFile::read(request)?)?,
            RUN_COMMAND => {
                let given = request.get("arguments").list();
                if given.len() != types.len() || !given.iter().zip(&types).all(|(v, t)| fits(v, t.text().unwrap_or_default())) {
                    return Err(invalid("an argument has another type"));
                }
                made.command(request.get("id").text().unwrap(), given, call)?;
            }
            UI_EVENTS => made.ui_events(request.get("events").list())?,
            GET_UI_OUTPUT => return done(made.ui_output()),
            _ => return unsupported("this opcode"),
        }
        Ok(Vec::new())
    }
}
fn fits(v: &Value, kind: &str) -> bool {
    match kind {
        "bool" => matches!(v, Value::Bool(_)),
        "int" => v.int().is_some(),
        "float" => v.number().is_some(),
        "string" => v.text().is_some(),
        "bytes" => v.bytes().is_some(),
        "files" => matches!(v, Value::List(_)) && v.list().iter().all(|f| SlotFile::read(f).is_ok()),
        _ => false,
    }
}
pub fn missing(name: &str) -> Failure {
    Failure::new(status::ASSET_UNAVAILABLE, format!("{name} is not there"))
}
