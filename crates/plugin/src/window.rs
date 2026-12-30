//! The sound of a window that an instrument opens by itself (spec §71.8). A thread of its own makes it in real time while
//! the window is open, so that a call to the instrument and the sound do not wait for each other.
use protocol::{Message, window};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// A block is as long as this.
const BLOCK: f64 = 0.01;
/// How often to look whether the window is still open.
const LOOKS: Duration = Duration::from_millis(100);
/// Whoever is later than this goes on from now, and does not hurry after the time that is gone.
const LATE: Duration = Duration::from_millis(100);

/// Takes the sound of the window to the page that opened it.
#[derive(Clone)]
pub struct Listener {
    pub(crate) instance: u32,
    pub(crate) send: Arc<dyn Fn(&Message) + Send + Sync>,
}

impl Listener {
    /// For an instrument without a server, as in its tests.
    pub fn new(instance: u32, send: impl Fn(&Message) + Send + Sync + 'static) -> Self {
        Self { instance, send: Arc::new(send) }
    }
}

/// Makes the sound until the window closes, or until it is dropped.
pub struct WindowSound {
    over: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}
impl WindowSound {
    /// `open` says whether the window is still there, and may wait for its thread. `block` fills both channels with the
    /// sound from a position in samples, and is false when it could not.
    pub fn start(to: Listener, rate: f64, open: impl Fn() -> bool + Send + 'static, block: impl FnMut(&mut [f32], &mut [f32], u64) -> bool + Send + 'static) -> Self {
        let over = Arc::new(AtomicBool::new(false));
        let (looks, plays) = (over.clone(), over.clone());
        let threads = vec![
            guarded(move || {
                while !looks.load(Ordering::Relaxed) {
                    if !open() {
                        looks.store(true, Ordering::Relaxed);
                    }
                    thread::park_timeout(LOOKS);
                }
            }),
            guarded(move || play(to, rate, &plays, block)),
        ];
        Self { over, threads }
    }
    /// False once the window has closed.
    pub fn plays(&self) -> bool {
        !self.over.load(Ordering::Relaxed)
    }
}
impl Drop for WindowSound {
    /// After this, nothing touches the instrument any more.
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}
/// After a panic nothing is sure any more. The server begins the program again.
fn guarded(f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    thread::spawn(move || {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
            std::process::exit(101);
        }
    })
}

fn play(to: Listener, rate: f64, over: &AtomicBool, mut block: impl FnMut(&mut [f32], &mut [f32], u64) -> bool) {
    hurry();
    let frames = ((rate * BLOCK).round() as usize).clamp(1, window::most_frames(2));
    let (mut left, mut right) = (vec![0f32; frames], vec![0f32; frames]);
    let (mut position, mut blocks, mut began) = (0u64, 0u64, Instant::now());
    while !over.load(Ordering::Relaxed) {
        left.fill(0.0);
        right.fill(0.0);
        if block(&mut left, &mut right, position) && let Some(m) = window::message(to.instance, position, rate, &[&left, &right]) {
            (to.send)(&m);
        }
        position += frames as u64;
        blocks += 1;
        let next = began + Duration::from_secs_f64(blocks as f64 * frames as f64 / rate);
        let now = Instant::now();
        if now > next + LATE {
            (began, blocks) = (now, 0);
        } else {
            thread::sleep(next.saturating_duration_since(now));
        }
    }
}

/// The system lets a thread that makes sound wait less than others.
fn hurry() {
    #[cfg(target_os = "macos")]
    // SAFETY: it changes only the thread that calls it.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    #[cfg(windows)]
    // SAFETY: it changes only the thread that calls it.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicU64};

    type Heard = Arc<Mutex<Vec<Message>>>;
    fn listener() -> (Listener, Heard) {
        let heard = Heard::default();
        let own = heard.clone();
        (Listener::new(3, move |m| own.lock().unwrap().push(m.clone())), heard)
    }
    fn position(m: &Message) -> u64 {
        u64::from_le_bytes(m.body[..8].try_into().unwrap())
    }

    #[test]
    fn it_keeps_the_time_and_leaves_silence_out() {
        let (to, heard) = listener();
        let made = Arc::new(AtomicU64::new(0));
        let own = made.clone();
        let began = Instant::now();
        // Heard from 0.1 to 0.2 s.
        let sound = WindowSound::start(to, 48000.0, || true, move |l, r, at| {
            own.store(at + l.len() as u64, Ordering::Relaxed);
            if (4800..9600).contains(&at) {
                (l.fill(0.5), r.fill(-0.5));
            }
            true
        });
        thread::sleep(Duration::from_millis(500));
        drop(sound);
        let (took, made) = (began.elapsed().as_secs_f64(), made.load(Ordering::Relaxed));
        assert!((made as f64 / 48000.0 - took).abs() < 0.15, "{made} samples in {took} s");
        assert_eq!(heard.lock().unwrap().iter().map(position).collect::<Vec<_>>(), (10..20).map(|i| i * 480).collect::<Vec<_>>());
        thread::sleep(Duration::from_millis(50));
        assert_eq!(heard.lock().unwrap().len(), 10);
    }
    #[test]
    fn it_ends_with_the_window() {
        let (to, heard) = listener();
        let open = Arc::new(AtomicBool::new(true));
        let own = open.clone();
        let sound = WindowSound::start(to, 192000.0, move || own.load(Ordering::Relaxed), |l, _, _| {
            l.fill(0.1);
            true
        });
        thread::sleep(Duration::from_millis(60));
        assert!(sound.plays() && !heard.lock().unwrap().is_empty());
        assert!(heard.lock().unwrap().iter().all(|m| window::seconds(&m.body).is_some_and(|s| s <= 0.02)));
        open.store(false, Ordering::Relaxed);
        thread::sleep(LOOKS * 3);
        assert!(!sound.plays());
        let n = heard.lock().unwrap().len();
        thread::sleep(Duration::from_millis(60));
        assert_eq!(heard.lock().unwrap().len(), n);
    }
}
