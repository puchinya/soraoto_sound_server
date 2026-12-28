//! Contents in parts: those of one instance never hold up the others (spec §71.3).
use crate::{Kind, LAST, Message, PACKED, PART, WINDOW};
use std::collections::{HashMap, VecDeque};

/// What waits to go out.
#[derive(Default)]
pub struct Outbox {
    /// Without a content, or with a short one that is a notice. They go first.
    small: VecDeque<Message>,
    /// The messages of each instance, how much of the first one has gone, and in whose turn they are.
    large: HashMap<u32, (VecDeque<Message>, usize)>,
    turns: VecDeque<u32>,
    /// Bytes that each instance may still send.
    credit: HashMap<u32, usize>,
}
/// Says to which content a part belongs, as both sides choose their own call numbers.
fn part_of(m: &Message) -> u16 {
    (m.kind == Kind::Return) as u16
}
impl Outbox {
    pub fn push(&mut self, m: Message) {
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
        self.large.remove(&instance);
        self.credit.remove(&instance);
        self.turns.retain(|i| *i != instance);
    }
    /// The next message, or none before there is more credit.
    pub fn pop(&mut self) -> Option<Message> {
        if let Some(m) = self.small.pop_front() {
            return Some(m);
        }
        for _ in 0..self.turns.len() {
            let instance = self.turns.pop_front()?;
            let credit = self.credit.entry(instance).or_insert(WINDOW);
            if *credit == 0 {
                self.turns.push_back(instance);
                continue;
            }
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
