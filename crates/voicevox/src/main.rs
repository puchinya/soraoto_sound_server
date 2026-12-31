//! VOICEVOX as an instrument of the sound server. It sings with the official engine and voices, which the user gets
//! after agreeing to their terms.
mod score;
mod voice;

use plugin::{Answer, Begin, Call, Instrument, Samples, SlotFile, Sound, invalid};
use protocol::{Value, map};
use score::{BEFORE, FRAMES, Phrase};
use std::path::PathBuf;
use voice::Style;

const MODELS: &str = "models";
const VOLUME: u32 = 4;

/// What the song says.
#[derive(Clone, PartialEq)]
struct Chosen {
    file: SlotFile,
    style: u32,
    teacher: u32,
}
/// What a menu on the screen offers.
enum Menu {
    Characters { singer: bool, all: Vec<(PathBuf, String, Vec<Style>)> },
    Styles { singer: bool, all: Vec<(PathBuf, Style)> },
}
struct Voicevox {
    home: PathBuf,
    /// Files that the Host gave.
    files: Vec<SlotFile>,
    chosen: Option<Chosen>,
    width: f64,
    theme: Value,
    english: bool,
    menu: Option<Menu>,
    /// The output of the last command or events.
    result: Value,
    actions: Vec<Value>,
}

fn main() {
    plugin::main(plugin::program!(|b: &Begin| {
        Ok(Box::new(Voicevox { home: b.home.clone(), files: Vec::new(), chosen: None, width: 0.0, theme: Value::Null, english: false, menu: None, result: Value::Null, actions: Vec::new() }))
    }));
}

impl Voicevox {
    /// The models on this computer.
    fn models(&self) -> Vec<PathBuf> {
        let mut all: Vec<_> = std::fs::read_dir(self.home.join(MODELS)).into_iter().flatten().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "vvm")).collect();
        all.sort();
        all
    }
    /// The voice that a state names, or none.
    fn named(&self, state: &Value) -> Answer<Option<Chosen>> {
        let Some(name) = state.get("model").text() else { return Ok(None) };
        let id = |key| state.get(key).int().unwrap_or(0) as u32;
        let file = self.files.iter().chain(self.chosen.iter().map(|c| &c.file)).find(|f| f.name == name).cloned().ok_or_else(|| plugin::missing(name))?;
        Ok(Some(Chosen { file, style: id("style"), teacher: id("teacher") }))
    }
    fn choose(&mut self, path: PathBuf, style: u32, teacher: u32) -> Answer {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let file = SlotFile { slot: MODELS.into(), name, size: std::fs::metadata(&path)?.len(), path };
        voice::warm(&self.home, &file.path);
        self.chosen = Some(Chosen { file, style, teacher });
        self.actions.push(map! { "kind" => "state_changed", "target" => "song" });
        Ok(())
    }
    /// The song has one model, so the teacher is one of the same model.
    fn pick(&mut self, path: PathBuf, singer: bool, id: u32) -> Answer {
        let styles = voice::styles(&path)?;
        let same = self.chosen.as_ref().filter(|c| c.file.path == path);
        let first = |singer: bool| styles.iter().find(|s| if singer { s.sings } else { s.teaches }).map(|s| s.id);
        let other = same.map(|c| if singer { c.teacher } else { c.style }).or_else(|| first(!singer)).ok_or_else(|| invalid("この音声モデルには、歌う声と手本がそろっていません"))?;
        if singer { self.choose(path, id, other) } else { self.choose(path, other, id) }
    }
    fn style(&self, id: impl Fn(&Chosen) -> u32) -> Option<Style> {
        let c = self.chosen.as_ref()?;
        voice::styles(&c.file.path).ok()?.into_iter().find(|s| s.id == id(c))
    }
    fn credit(&self) -> String {
        self.style(|c| c.style).map_or(String::new(), |s| voice::credit(&s.character))
    }
    fn show(&mut self, menu: Menu) {
        let now = self.chosen.as_ref();
        let item = |i: usize, label: &str, checked: bool| map! { "id" => i, "label" => label, "checked" => checked };
        let has = |singer: &bool, id: u32| now.is_some_and(|c| id == if *singer { c.style } else { c.teacher });
        let items: Vec<Value> = match &menu {
            Menu::Characters { singer, all } => all.iter().enumerate().map(|(i, (_, name, styles))| item(i, name, styles.iter().any(|s| has(singer, s.id)))).collect(),
            Menu::Styles { singer, all } => all.iter().enumerate().map(|(i, (_, s))| item(i, &s.name, has(singer, s.id))).collect(),
        };
        self.actions.push(map! { "kind" => "show_menu", "items" => items });
        self.menu = Some(menu);
    }
    fn open(&mut self, singer: bool) {
        let mut all: Vec<(PathBuf, String, Vec<Style>)> = Vec::new();
        for path in self.models() {
            for s in voice::styles(&path).unwrap_or_default().into_iter().filter(|s| if singer { s.sings } else { s.teaches }) {
                match all.iter_mut().find(|(p, name, _)| *p == path && *name == s.character) {
                    Some((_, _, styles)) => styles.push(s),
                    None => all.push((path.clone(), s.character.clone(), vec![s])),
                }
            }
        }
        if !all.is_empty() {
            self.show(Menu::Characters { singer, all });
        }
    }
    fn take(&mut self, id: Option<usize>) -> Answer {
        match (self.menu.take(), id) {
            (Some(Menu::Characters { singer, mut all }), Some(i)) if i < all.len() => {
                let (path, _, mut styles) = all.swap_remove(i);
                if styles.len() == 1 {
                    return self.pick(path, singer, styles.remove(0).id);
                }
                self.show(Menu::Styles { singer, all: styles.into_iter().map(|s| (path.clone(), s)).collect() });
                Ok(())
            }
            (Some(Menu::Styles { singer, all }), Some(i)) if i < all.len() => self.pick(all[i].0.clone(), singer, all[i].1.id),
            _ => Ok(()),
        }
    }
    fn color(&self, name: &str, usual: u32) -> Value {
        match self.theme.get(name) {
            Value::Null => usual.into(),
            c => c.clone(),
        }
    }
    /// The two boxes to choose from, side by side.
    fn draw(&self) -> Value {
        let (gap, high) = (12.0, 32.0);
        let wide = ((self.width - gap) / 2.0).max(60.0);
        let titles = if self.english { ["Singer", "Teacher"] } else { ["歌う声", "歌い方の手本"] };
        let empty = match (self.models().is_empty(), self.english) {
            (true, false) => "音声モデルがありません",
            (true, true) => "No voice model",
            (false, false) => "選んでください",
            (false, true) => "Choose",
        };
        let names = [self.style(|c| c.style), self.style(|c| c.teacher)].map(|s| s.map_or(empty.to_string(), |s| format!("{} ({})", s.character, s.name)));
        let (mut commands, mut regions) = (Vec::new(), Vec::new());
        let mut say = |c: Vec<Value>| commands.push(Value::List(c));
        for (i, (title, name)) in titles.iter().zip(&names).enumerate() {
            let x = i as f64 * (wide + gap);
            let top = 24.0;
            say(vec!["save".into()]);
            say(vec!["clip".into(), x.into(), 0.0.into(), wide.into(), 64.0.into()]);
            say(vec!["fill".into(), self.color("dim", 0x909090ff)]);
            say(vec!["text".into(), (*title).into(), x.into(), 14.0.into(), 12.0.into(), 400u32.into(), "left".into()]);
            say(vec!["fill".into(), self.color("background", 0x202020ff)]);
            say(vec!["stroke".into(), self.color("line", 0x606060ff), 1.0.into()]);
            say(vec!["rect".into(), (x + 0.5).into(), (top + 0.5).into(), (wide - 1.0).into(), (high - 1.0).into(), 6.0.into(), "both".into()]);
            say(vec!["fill".into(), self.color("text", 0xffffffff)]);
            say(vec!["clip".into(), x.into(), 0.0.into(), (wide - 24.0).into(), 64.0.into()]);
            say(vec!["text".into(), name.as_str().into(), (x + 10.0).into(), (top + 21.0).into(), 14.0.into(), 400u32.into(), "left".into()]);
            say(vec!["restore".into()]);
            say(vec!["text".into(), "▾".into(), (x + wide - 12.0).into(), (top + 21.0).into(), 12.0.into(), 400u32.into(), "center".into()]);
            regions.push(map! { "id" => ["singer", "teacher"][i], "role" => "button", "label" => format!("{title}: {name}"), "x" => x, "y" => top, "width" => wide, "height" => high });
        }
        map! { "canvas" => "voice", "commands" => commands, "regions" => regions, "cursor" => "pointer" }
    }
    fn draw_credit(&self) -> Value {
        let credit = self.credit();
        let commands = vec![
            Value::List(vec!["fill".into(), self.color("text", 0xffffffff)]),
            Value::List(vec!["text".into(), if credit.is_empty() { "—" } else { &credit }.into(), 0.0.into(), 19.0.into(), 14.0.into(), 400u32.into(), "left".into()]),
        ];
        let regions = vec![map! { "id" => "credit", "role" => "image", "label" => credit, "x" => 0.0, "y" => 0.0, "width" => 200.0, "height" => 28.0 }];
        map! { "canvas" => "credit_text", "commands" => commands, "regions" => regions, "cursor" => "default" }
    }
    fn first(arguments: &[Value]) -> Answer<Vec<SlotFile>> {
        arguments[0].list().iter().map(SlotFile::read).collect()
    }
}

impl Instrument for Voicevox {
    fn check_state(&self, _: &str, state: &Value) -> Vec<(String, String)> {
        let Value::Map(m) = state else { return Vec::new() };
        let mut out: Vec<(String, String)> = m
            .iter()
            .filter_map(|(k, v)| match (k.as_str(), v) {
                ("model", Value::Text(_)) => None,
                ("style" | "teacher", v) if v.int().is_some_and(|i| u32::try_from(i).is_ok()) => None,
                ("model", _) => Some((k.clone(), "ファイルの名前を書く".into())),
                ("style" | "teacher", _) => Some((k.clone(), "スタイルIDを整数で書く".into())),
                _ => Some((k.clone(), "知らない項目".into())),
            })
            .collect();
        if !m.is_empty() {
            out.extend(["model", "style", "teacher"].iter().filter(|k| *state.get(k) == Value::Null).map(|k| (k.to_string(), "必要な項目がない".into())));
        }
        out
    }
    fn set_state(&mut self, _: &str, state: &Value) -> Answer {
        self.chosen = self.named(state)?;
        Ok(())
    }
    fn state(&self, _: &str) -> Answer<Value> {
        Ok(self.chosen.as_ref().map_or(map! {}, |c| map! { "model" => c.file.name.as_str(), "style" => c.style, "teacher" => c.teacher }))
    }
    fn set_file(&mut self, file: SlotFile) -> Answer {
        if file.slot != MODELS {
            return Err(invalid("曲が使うのは音声モデルだけです"));
        }
        self.files.retain(|f| f.name != file.name);
        self.files.push(file);
        Ok(())
    }
    fn files(&self) -> Vec<SlotFile> {
        self.chosen.iter().map(|c| c.file.clone()).collect()
    }

    fn command(&mut self, id: &str, arguments: &[Value], _: &Call) -> Answer {
        (self.result, self.actions) = (Value::Null, Vec::new());
        match id {
            "voices" | "teachers" => {
                let voices = id == "voices";
                let mut all = Vec::new();
                for f in Self::first(arguments)? {
                    for s in voice::styles(&f.path)?.into_iter().filter(|s| if voices { s.sings } else { s.teaches }) {
                        all.push(choice(&s, &f.name, voices));
                    }
                }
                self.result = all.into();
            }
            "choose" => {
                let [style, teacher] = [1, 2].map(|i| arguments[i].int().and_then(|n| u32::try_from(n).ok()));
                for f in Self::first(arguments)? {
                    let styles = voice::styles(&f.path)?;
                    if styles.iter().any(|s| s.sings && Some(s.id) == style) && styles.iter().any(|s| s.teaches && Some(s.id) == teacher) {
                        return self.choose(f.path, style.unwrap(), teacher.unwrap());
                    }
                }
                return Err(invalid("この2つを持つ音声モデルがありません"));
            }
            _ => self.result = self.credit().into(),
        }
        Ok(())
    }
    fn ui_events(&mut self, events: &[Value]) -> Answer {
        (self.result, self.actions) = (Value::Null, Vec::new());
        for e in events {
            let voice = e.get("canvas").text() == Some("voice");
            match e.get("kind").text().unwrap_or_default() {
                "open" | "resize" => {
                    self.theme = e.get("theme").clone();
                    self.english = !e.get("language").text().unwrap_or("ja").starts_with("ja");
                    if voice {
                        self.width = e.get("width").number().unwrap_or(0.0);
                        // Someone who opens the screen will sing soon.
                        if let Some(model) = self.chosen.as_ref().map(|c| c.file.path.clone()).or_else(|| self.models().into_iter().next()) {
                            voice::warm(&self.home, &model);
                        }
                    }
                }
                "pointer_up" if voice => {
                    let half = (self.width + 12.0) / 2.0;
                    if e.get("y").number().is_some_and(|y| (0.0..64.0).contains(&y)) {
                        self.open(e.get("x").number().unwrap_or(0.0) < half);
                    }
                }
                "key_down" if voice && matches!(e.get("key").text(), Some("Enter" | " " | "ArrowDown")) => self.open(e.get("region").text() == Some("singer")),
                "menu" => self.take(e.get("id").int().map(|i| i as usize))?,
                _ => {}
            }
        }
        Ok(())
    }
    fn ui_output(&self) -> Value {
        let drawings = if self.width > 0.0 { vec![self.draw(), self.draw_credit()] } else { Vec::new() };
        map! { "result" => self.result.clone(), "actions" => self.actions.clone(), "drawings" => drawings, "next_timer_ms" => Value::Null }
    }

    fn render(&mut self, request: &Value, call: &Call) -> Answer<Sound> {
        let phrase = Phrase::read(request)?;
        let chosen = self.named(request.get("state"))?.ok_or_else(|| {
            invalid(if self.models().is_empty() { "まだ声がありません。音源の画面の「声と規約」で、音声モデルと歌を作る部品を入れてください" } else { "歌う声が選ばれていません。音源の画面で選んでください" })
        })?;
        let made = voice::sing(&self.home, &chosen.file.path, chosen.style, chosen.teacher, &phrase, request, call)?;
        let lead = (BEFORE as f64 / FRAMES * phrase.rate).round();
        // A second after the phrase is enough for its end.
        let seconds = (lead + phrase.length as f64) / phrase.rate + 1.0;
        let mut audio = made.audio;
        if audio.len() as f64 > seconds * made.rate {
            audio = audio[..(seconds * made.rate) as usize].to_vec().into();
        }
        let (gain_hz, gain) = phrase.volume(VOLUME, lead / phrase.rate, audio.len() as f64 / made.rate);
        call.progress(1.0, "")?;
        Ok(Sound { lead: lead as u32, rate: made.rate, samples: Samples::S16(vec![audio]), gain_hz, gain, phonemes: Some(made.phonemes), outputs: Vec::new() })
    }
}

fn choice(s: &Style, file: &str, voice: bool) -> Value {
    let mut fields = vec![
        ("value".into(), s.id.to_string().into()),
        ("label".into(), format!("{} ({}) {}", s.character, s.name, file).into()),
    ];
    let description = if voice { s.voice_description() } else { s.teacher_description() };
    if let Some(d) = description {
        fields.push(("description".into(), d.into()));
    }
    Value::Map(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(id: u32, character: &str, name: &str, sings: bool, teaches: bool) -> Style {
        Style { id, character: character.into(), name: name.into(), sings, teaches }
    }

    #[test]
    fn voices_distinguish_humming_and_song() {
        let humming = choice(&style(3011, "玄野武宏", "ノーマル", true, false), "s0.vvm", true);
        assert_eq!(humming.get("value").text(), Some("3011"));
        assert_eq!(humming.get("label").text(), Some("玄野武宏 (ノーマル) s0.vvm"));
        assert_eq!(humming.get("description").text(), Some("ハミング(喋り声に近い声)"));

        let song = choice(&style(6000, "波音リツ", "ノーマル", true, true), "s0.vvm", true);
        assert_eq!(song.get("value").text(), Some("6000"));
        assert_eq!(song.get("description").text(), Some("ソング(歌声らしい声)。音域の基準は key_range: 0"));
    }

    #[test]
    fn teachers_omit_description_when_unknown() {
        let song_teacher = choice(&style(6000, "波音リツ", "ノーマル", true, true), "s0.vvm", false);
        assert_eq!(song_teacher.get("description").text(), Some("ソングの手本。音域の基準は key_range: 0"));

        let teacher_only = choice(&style(7000, "手本", "ノーマル", false, true), "s1.vvm", false);
        assert_eq!(teacher_only.get("value").text(), Some("7000"));
        assert_eq!(teacher_only.get("description"), &Value::Null);
        let Value::Map(fields) = teacher_only else { panic!("expected map") };
        assert_eq!(fields.len(), 2);
    }
}
