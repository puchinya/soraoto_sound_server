//! Contents in parts: those of one instance never hold up the others (spec §71.3).
use crate::{Kind, LAST, Message, PACKED, PART, WINDOW, event, window};
use std::collections::{HashMap, HashSet, VecDeque};

/// What waits to go out.
#[derive(Default)]
pub struct Outbox {
    /// Without a content, or with a short one that is a notice. They go first.
    small: VecDeque<Message>,
    /// The sound of windows. It is worth nothing when it is late, so the oldest is left out.
    sounds: VecDeque<Message>,
    /// The messages of each instance, how much of the first one has gone, and in whose turn they are.
    large: HashMap<u32, (VecDeque<Message>, usize)>,
    turns: VecDeque<u32>,
    /// Bytes that each instance may still send.
    credit: HashMap<u32, usize>,
    /// Instances that somebody plays right now, whose messages go before those of the others.
    live: HashSet<u32>,
}
/// Says to which content a part belongs, as both sides choose their own call numbers.
fn part_of(m: &Message) -> u16 {
    (m.kind == Kind::Return) as u16
}
impl Outbox {
    pub fn push(&mut self, m: Message) {
        if m.kind == Kind::Event && m.function == event::SOUND {
            let instance = m.instance;
            self.sounds.push_back(m);
            let waits = |s: &Message| if s.instance == instance { window::seconds(&s.body).unwrap_or(0.0) } else { 0.0 };
            let mut all: f64 = self.sounds.iter().map(waits).sum();
            while all > window::WAITS + 1e-6 && let Some(first) = self.sounds.iter().position(|s| s.instance == instance) {
                all -= self.sounds.remove(first).as_ref().map_or(0.0, waits);
            }
            return;
        }
        // Calls stay in their order, even those without a content.
        if !matches!(m.kind, Kind::Call | Kind::Return) || (m.kind == Kind::Return && m.body.is_empty()) {
            self.small.push_back(m);
            return;
        }
        let q = self.large.entry(m.instance).or_default();
        if q.0.is_empty() {
            self.turns.push_back(m.instance);
        }
        q.0.push_back(m);
    }
    pub fn credit(&mut self, instance: u32, bytes: usize) {
        *self.credit.entry(instance).or_insert(WINDOW) += bytes;
    }
    /// The instance is gone, and nobody waits for its messages.
    pub fn forget(&mut self, instance: u32) {
        self.sounds.retain(|m| m.instance != instance);
        self.large.remove(&instance);
        self.credit.remove(&instance);
        self.turns.retain(|i| *i != instance);
        self.live.remove(&instance);
    }
    pub fn play(&mut self, instance: u32, on: bool) {
        if on { self.live.insert(instance) } else { self.live.remove(&instance) };
    }
    /// Somebody plays, so little may be on its way at once.
    pub fn is_live(&self) -> bool {
        !self.live.is_empty()
    }
    pub fn is_empty(&self) -> bool {
        self.small.is_empty() && self.sounds.is_empty() && self.turns.is_empty()
    }
    /// The next message, or none before there is more credit.
    pub fn pop(&mut self) -> Option<Message> {
        if let Some(m) = self.small.pop_front().or_else(|| self.sounds.pop_front()) {
            return Some(m);
        }
        let ready = |i: &u32| self.credit.get(i) != Some(&0);
        let next = self.turns.iter().position(|i| self.live.contains(i) && ready(i)).or_else(|| self.turns.iter().position(ready));
        if let Some(instance) = next.and_then(|i| self.turns.remove(i)) {
            let credit = self.credit.entry(instance).or_insert(WINDOW);
            let (queue, sent) = self.large.get_mut(&instance)?;
            let whole = queue.front()?;
            let n = PART.min(whole.body.len() - *sent).min(*credit);
            *credit -= n;
            let last = *sent + n == whole.body.len();
            let mut m = Message { kind: whole.kind, flags: if last { LAST } else { 0 } | if *sent == 0 { whole.flags & PACKED } else { 0 }, function: whole.function, instance, call: whole.call, status: whole.status, body: whole.body[*sent..*sent + n].to_vec() };
            if *sent > 0 {
                (m.kind, m.function) = (Kind::Part, part_of(whole));
            }
            *sent += n;
            if last {
                queue.pop_front();
                *sent = 0;
            }
            if !queue.is_empty() {
                self.turns.push_back(instance);
            }
            return Some(m);
        }
        None
    }
}

/// Puts the parts together again.
pub struct Inbox {
    open: HashMap<(u32, u32, u16), Message>,
    owed: HashMap<u32, usize>,
    most: usize,
}
#[derive(Debug, PartialEq)]
pub struct TooLarge;
impl Inbox {
    pub fn new(most: usize) -> Self {
        Self { open: HashMap::new(), owed: HashMap::new(), most }
    }
    /// A whole message, and the credit to give back.
    pub fn take(&mut self, m: Message) -> Result<(Option<Message>, Option<Message>), TooLarge> {
        let back = (matches!(m.kind, Kind::Call | Kind::Return | Kind::Part) && !m.body.is_empty()).then(|| self.owe(m.instance, m.body.len())).flatten();
        let last = m.flags & LAST != 0;
        let whole = match m.kind {
            Kind::Part => {
                let key = (m.instance, m.call, m.function);
                let Some(open) = self.open.get_mut(&key) else { return Ok((None, back)) };
                if open.body.len() + m.body.len() > self.most {
                    return Err(TooLarge);
                }
                open.body.extend(m.body);
                if last {
                    open.flags |= LAST;
                    self.open.remove(&key)
                } else {
                    None
                }
            }
            Kind::Call | Kind::Return if !last => {
                self.open.insert((m.instance, m.call, part_of(&m)), m);
                None
            }
            _ => Some(m),
        };
        Ok((whole, back))
    }
    fn owe(&mut self, instance: u32, bytes: usize) -> Option<Message> {
        let n = self.owed.entry(instance).or_default();
        *n += bytes;
        if *n < WINDOW / 2 {
            return None;
        }
        let body = (std::mem::take(n) as u32).to_le_bytes().to_vec();
        Some(Message { kind: Kind::Credit, flags: LAST, function: 0, instance, call: 0, status: 0, body })
    }
    pub fn forget(&mut self, instance: u32) {
        self.open.retain(|k, _| k.0 != instance);
        self.owed.remove(&instance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn answer(instance: u32, call: u32, bytes: usize) -> Message {
        Message::answer(instance, call, Ok((0..bytes).map(|i| (i * 7) as u8).collect()))
    }
    #[test]
    fn a_large_content_lets_the_others_through() {
        let mut out = Outbox::default();
        out.push(answer(1, 1, 700_000));
        out.push(answer(2, 2, 100));
        out.push(Message::event(1, 1, 1, &crate::Value::Null));
        let order: Vec<_> = (0..4).map(|_| out.pop().unwrap()).map(|m| (m.kind, m.instance)).collect();
        assert_eq!(order, [(Kind::Event, 1), (Kind::Return, 1), (Kind::Return, 2), (Kind::Part, 1)]);
    }
    #[test]
    fn who_plays_goes_before_a_large_content() {
        let mut out = Outbox::default();
        out.push(answer(1, 1, 100_000));
        out.push(answer(2, 1, 100));
        out.push(answer(3, 1, 20_000));
        out.play(3, true);
        assert!(out.is_live());
        let order = |out: &mut Outbox, n: usize| (0..n).map(|_| out.pop().unwrap().instance).collect::<Vec<_>>();
        assert_eq!(order(&mut out, 4), [3, 3, 1, 2]);
        out.push(answer(3, 2, 10));
        assert_eq!(order(&mut out, 2), [3, 1]);
        out.play(3, false);
        out.push(answer(3, 3, 10));
        assert!(!out.is_live() && !out.is_empty());
        assert_eq!(order(&mut out, 2), [1, 3]);
    }
    #[test]
    fn sound_of_a_window_that_waits_too_long_is_left_out() {
        let mut out = Outbox::default();
        let block = |instance: u32, i: u64| window::message(instance, i * 480, 48000.0, &[&[0.5; 480]]).unwrap();
        out.push(answer(1, 1, 100));
        out.push(block(3, 0));
        (0..80).for_each(|i| out.push(block(2, i)));
        out.push(answer(1, 2, 0));
        assert_eq!(out.pop().unwrap().kind, Kind::Return);
        // That of another window stays.
        assert_eq!(out.pop(), Some(block(3, 0)));
        assert_eq!(out.pop(), Some(block(2, 30)));
        out.forget(2);
        assert_eq!(out.pop().map(|m| (m.kind, m.call)), Some((Kind::Return, 1)));
        assert!(out.is_empty());
    }
    #[test]
    fn contents_come_back_whole_and_wait_for_credit() {
        let (mut out, mut into) = (Outbox::default(), Inbox::new(1 << 24));
        let large = Message { flags: LAST | PACKED, ..answer(1, 5, 3_000_000) };
        out.push(large.clone());
        out.push(answer(1, 6, 0));
        let mut sent = 0;
        let mut back = Vec::new();
        let mut got = Vec::new();
        while let Some(m) = out.pop() {
            sent += m.body.len();
            let (whole, credit) = into.take(m).unwrap();
            got.extend(whole);
            back.extend(credit);
        }
        assert_eq!((sent, got.len()), (WINDOW, 1));
        loop {
            for c in back.drain(..) {
                out.credit(1, u32::from_le_bytes(c.body.try_into().unwrap()) as usize);
            }
            let Some(m) = out.pop() else { break };
            let (whole, credit) = into.take(m).unwrap();
            got.extend(whole);
            back.extend(credit);
        }
        assert!(got.pop() == Some(large));
    }
    #[test]
    fn a_content_has_a_limit() {
        let (mut out, mut into) = (Outbox::default(), Inbox::new(20_000));
        out.push(answer(1, 5, 40_000));
        assert_eq!(into.take(out.pop().unwrap()), Ok((None, None)));
        assert_eq!(into.take(out.pop().unwrap()), Err(TooLarge));
    }
}
