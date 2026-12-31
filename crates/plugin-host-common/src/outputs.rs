//! The outputs that a plugin has beside its main one (spec §25.1), and their sound in a phrase (spec §31.16).
use crate::descriptor::sanitize_param_path;
use protocol::Value;
use std::collections::HashSet;

/// The most that a descriptor may name (spec §25.1). The sound of any further one goes to the main output.
const MOST: usize = 32;

/// An output that a song can lead elsewhere.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputSpec {
    /// Its place among the audio outputs of the plugin, where the main one is 0.
    pub place: usize,
    /// What a song calls it.
    pub path: String,
    pub name: String,
}

impl OutputSpec {
    /// Its bus in the descriptor. The main buses are 2 and 3.
    pub fn bus(&self) -> u32 {
        Self::bus_of(self.place)
    }

    pub fn bus_of(place: usize) -> u32 {
        2 * place as u32 + 2
    }

    /// The bus that takes its rendered sound.
    pub fn rendered_bus(&self) -> u32 {
        self.bus() + 1
    }
}

/// Names the outputs from their places and what the plugin calls them.
pub fn name_outputs(found: impl IntoIterator<Item = (usize, String)>) -> Vec<OutputSpec> {
    let mut used = HashSet::from(["main".to_string()]);
    let named = found.into_iter().take(MOST).map(|(place, name)| {
        let name = if name.trim().is_empty() { format!("Output {}", place + 1) } else { name.trim().to_string() };
        OutputSpec { place, path: sanitize_param_path(&name, place as u32 + 1, &mut used), name }
    });
    let mut out: Vec<OutputSpec> = named.collect();
    // Some plugins call all of them the same, and a screen shows only the name.
    let names: Vec<String> = out.iter().map(|o| o.name.clone()).collect();
    for o in &mut out {
        if names.iter().filter(|n| **n == o.name).count() > 1 {
            o.name = format!("{} {}", o.name, o.place + 1);
        }
    }
    out
}

/// The place of each output that a phrase wants apart, from the buses in its request.
pub fn wanted_outputs(request: &Value) -> Vec<usize> {
    let place = |v: &Value| v.int().filter(|n| *n >= 4 && n % 2 == 0).map(|n| (n / 2 - 1) as usize);
    request.get("outputs").list().iter().filter_map(place).collect()
}

/// The next samples of an output that a phrase wants apart.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputBlock {
    pub place: usize,
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl OutputBlock {
    pub fn new(place: usize, frames: usize) -> Self {
        Self { place, left: vec![0.0; frames], right: vec![0.0; frames] }
    }
}

/// Puts the sound of the output at `place` where the phrase wants it: apart, or into the main one.
///
/// `channels` has no more than the first two channels, and none of an output without any.
pub fn place_output(place: usize, channels: &[&[f32]], left: &mut [f32], right: &mut [f32], apart: &mut [OutputBlock]) {
    let Some(first) = channels.first() else { return };
    let second = channels.get(1).unwrap_or(first);
    let (left, right) = match apart.iter_mut().find(|o| o.place == place) {
        Some(o) => (&mut o.left[..], &mut o.right[..]),
        None => (left, right),
    };
    left.iter_mut().zip(*first).for_each(|(to, x)| *to += x);
    right.iter_mut().zip(*second).for_each(|(to, x)| *to += x);
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::map;

    #[test]
    fn names_are_words_and_differ() {
        let made = name_outputs([(1, "Kick".to_string()), (2, String::new()), (3, "Stereo Out".into()), (4, "Stereo Out".into()), (5, "Main".into())]);
        let told: Vec<_> = made.iter().map(|o| (o.path.as_str(), o.name.as_str())).collect();
        assert_eq!(told, [("kick", "Kick"), ("output_3", "Output 3"), ("stereo_out", "Stereo Out 4"), ("stereo_out_5", "Stereo Out 5"), ("main_6", "Main")]);
        assert_eq!(name_outputs((1..80).map(|i| (i, format!("St.{i}")))).len(), MOST);
    }

    #[test]
    fn a_request_names_the_buses_of_the_descriptor() {
        let made = name_outputs([(1, "A".to_string()), (7, "B".to_string())]);
        let request = map! { "outputs" => made.iter().map(|o| Value::from(o.bus())).collect::<Vec<_>>() };
        assert_eq!(wanted_outputs(&request), [1, 7]);
        assert_eq!(wanted_outputs(&map! {}), [0; 0]);
        // Never one of the main buses, nor one for rendered sound.
        assert_eq!(wanted_outputs(&map! { "outputs" => vec![Value::from(2u32), Value::from(3u32), Value::from(5u32)] }), [0; 0]);
    }

    #[test]
    fn an_output_is_apart_or_in_the_main_one() {
        let (mut left, mut right, mut apart) = ([1.0; 2], [1.0; 2], [OutputBlock::new(2, 2)]);
        place_output(1, &[&[0.5, 0.5]], &mut left, &mut right, &mut apart);
        place_output(2, &[&[0.25, 0.0], &[0.0, 0.25]], &mut left, &mut right, &mut apart);
        place_output(3, &[], &mut left, &mut right, &mut apart);
        assert_eq!((left, right), ([1.5; 2], [1.5; 2]));
        assert_eq!((&apart[0].left[..], &apart[0].right[..]), (&[0.25, 0.0][..], &[0.0, 0.25][..]));
    }
}
