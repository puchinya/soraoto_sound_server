//! WebRTC-optimized conversion of rendered stereo float buffers into `protocol::sound::Sound`.
use protocol::sound::{Samples, Sound};
use std::sync::Arc;

/// Maximum positive magnitude of a signed 24-bit integer (`2^23 - 1`).
const S24_MAX: f32 = 8_388_607.0;
const S24_MIN_I32: i32 = -(1 << 23);
const S24_MAX_I32: i32 = (1 << 23) - 1;

#[inline]
pub fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Returns `true` when every sample in `sound`, and in its other outputs, is effectively silent (below `-96 dBFS`).
pub fn sound_is_silent(sound: &Sound) -> bool {
    if !sound.outputs.iter().all(|(_, s)| sound_is_silent(s)) {
        return false;
    }
    match &sound.samples {
        Samples::S16(chs) => chs.iter().all(|c| c.iter().all(|&s| s.abs() <= 1)),
        Samples::S24(chs) => chs.iter().all(|c| c.iter().all(|&s| s.abs() <= 133)),
        Samples::F32(chs) => chs.iter().all(|c| c.iter().all(|&s| sanitize(s).abs() < 1.5848932e-5)),
    }
}

/// Converts stereo `f32` audio into a `protocol::sound::Sound`:
///
/// 1. Replaces non-finite values (`NaN` / `±Inf`) with `0.0`.
/// 2. Collapses stereo to 1-channel mono if left and right are bit-for-bit identical.
/// 3. Uses `Samples::S24` whenever `peak <= 1.0` (high compression with `sound::filter` + `PACKED`),
///    automatically falling back to `Samples::F32` when `peak > 1.0` to avoid clipping.
pub fn encode_sound(rate: f64, left: &[f32], right: &[f32]) -> Sound {
    let len = left.len().min(right.len());
    let mut peak = 0.0f32;
    let mut mono = true;

    for i in 0..len {
        let l = sanitize(left[i]);
        let r = sanitize(right[i]);
        peak = peak.max(l.abs()).max(r.abs());
        if l != r {
            mono = false;
        }
    }

    let samples = if peak <= 1.0 {
        let to_s24 = |src: &[f32]| -> Arc<Vec<i32>> {
            let mut out = Vec::with_capacity(len);
            for &s in &src[..len] {
                let v = (sanitize(s) * S24_MAX).round().clamp(S24_MIN_I32 as f32, S24_MAX_I32 as f32) as i32;
                out.push(v);
            }
            Arc::new(out)
        };
        if mono {
            Samples::S24(vec![to_s24(left)])
        } else {
            Samples::S24(vec![to_s24(left), to_s24(right)])
        }
    } else {
        let to_f32 = |src: &[f32]| -> Arc<Vec<f32>> {
            Arc::new(src[..len].iter().map(|&s| sanitize(s)).collect())
        };
        if mono {
            Samples::F32(vec![to_f32(left)])
        } else {
            Samples::F32(vec![to_f32(left), to_f32(right)])
        }
    };

    Sound { lead: 0, rate, samples, gain_hz: 0.0, gain: Vec::new(), phonemes: None, outputs: Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_s24_and_folds_identical_stereo_to_mono() {
        let left = vec![0.0, 0.5, -0.5, 1.0, -1.0];
        let right = left.clone();
        let sound = encode_sound(48000.0, &left, &right);
        assert_eq!(sound.rate, 48000.0);
        match sound.samples {
            Samples::S24(ch) => {
                assert_eq!(ch.len(), 1);
                assert_eq!(ch[0].as_slice(), &[0, 4_194_304, -4_194_304, 8_388_607, -8_388_607]);
            }
            other => panic!("expected S24 mono, got {other:?}"),
        }
    }

    #[test]
    fn keeps_stereo_and_sanitizes_non_finite() {
        let left = vec![0.25, f32::NAN, f32::INFINITY];
        let right = vec![-0.25, f32::NEG_INFINITY, 0.0];
        let sound = encode_sound(44100.0, &left, &right);
        match sound.samples {
            Samples::S24(ch) => {
                assert_eq!(ch.len(), 2);
                assert_eq!(ch[0][1], 0);
                assert_eq!(ch[0][2], 0);
                assert_eq!(ch[1][1], 0);
                assert!(ch[0][0] > 0 && ch[1][0] < 0);
            }
            other => panic!("expected S24 stereo, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_f32_when_peak_exceeds_unit() {
        let left = vec![0.5, 1.25];
        let right = vec![0.5, -0.5];
        let sound = encode_sound(48000.0, &left, &right);
        match sound.samples {
            Samples::F32(ch) => {
                assert_eq!(ch.len(), 2);
                assert_eq!(ch[0].as_slice(), &[0.5, 1.25]);
                assert_eq!(ch[1].as_slice(), &[0.5, -0.5]);
            }
            other => panic!("expected F32 stereo, got {other:?}"),
        }
    }
}
