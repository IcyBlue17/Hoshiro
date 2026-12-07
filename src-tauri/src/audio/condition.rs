//! Light conditioning of a recording right before it is sent to a batch recognizer.
//!
//! - Removes DC offset (cheap USB / laptop mics often sit off-centre).
//! - Lifts quiet recordings towards a normal speech level. Recognizers are trained on audio
//!   peaking around -6..-3 dBFS; a far or low-gain mic that peaks at -30 dBFS loses consonants.
//!   Gain only goes up, never past 8x (+18 dB), and never so far that the loudest sample clips.
//! - Pads a short stretch of silence on both ends so the first and last phonemes are not at the
//!   very edge of the clip, where recognizers tend to drop them.
//!
//! The saved history audio stays untouched; this runs only on the copy sent to the provider.

use super::TARGET_SAMPLE_RATE;

/// Silence added before and after the speech.
const PAD_MS: usize = 200;
/// Level the loud part of the speech (99.9th percentile of |sample|) is lifted to: about -6 dBFS.
const TARGET_LEVEL: f32 = 0.5;
const MAX_GAIN: f32 = 8.0;
/// Below this the gain change is not worth applying.
const MIN_GAIN: f32 = 1.2;
/// The loudest sample may reach at most this fraction of full scale after gain.
const PEAK_CEILING: f32 = 0.95;
/// Smallest mean (in sample units) treated as a DC offset.
const DC_MIN: f64 = 64.0;

pub fn prepare_for_asr(samples: &[i16]) -> Vec<i16> {
    let pad = PAD_MS * TARGET_SAMPLE_RATE as usize / 1000;
    let mut out = Vec::with_capacity(samples.len() + 2 * pad);
    out.resize(pad, 0);
    if samples.is_empty() {
        out.resize(2 * pad, 0);
        return out;
    }

    let mean = samples.iter().map(|&s| s as f64).sum::<f64>() / samples.len() as f64;
    // A real DC offset is large; below ~-54 dBFS the "mean" is just the speech itself.
    let mean = if mean.abs() >= DC_MIN { mean } else { 0.0 };
    let centred = |s: i16| s as f32 - mean as f32;

    let mut mags: Vec<f32> = samples.iter().map(|&s| centred(s).abs()).collect();
    let peak = mags.iter().copied().fold(0.0f32, f32::max);
    let k = ((mags.len() as f64 * 0.999) as usize).min(mags.len() - 1);
    let (_, &mut loud, _) = mags.select_nth_unstable_by(k, f32::total_cmp);

    let mut gain = 1.0f32;
    if loud > 1.0 && peak > 1.0 {
        let want = (TARGET_LEVEL * 32767.0 / loud)
            .min(MAX_GAIN)
            .min(PEAK_CEILING * 32767.0 / peak);
        if want >= MIN_GAIN {
            gain = want;
        }
    }

    out.extend(
        samples
            .iter()
            .map(|&s| (centred(s) * gain).round().clamp(-32768.0, 32767.0) as i16),
    );
    out.resize(out.len() + pad, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAD: usize = PAD_MS * 16;

    fn tone(amp: f32, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| (amp * 32767.0 * (i as f32 * 0.07).sin()) as i16)
            .collect()
    }

    fn peak(x: &[i16]) -> i32 {
        x.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0)
    }

    #[test]
    fn pads_both_ends_with_silence() {
        let s = tone(0.5, 16_000);
        let out = prepare_for_asr(&s);
        assert_eq!(out.len(), s.len() + 2 * PAD);
        assert!(out[..PAD].iter().all(|&v| v == 0));
        assert!(out[out.len() - PAD..].iter().all(|&v| v == 0));
    }

    #[test]
    fn quiet_speech_is_lifted_without_clipping() {
        let s = tone(0.03, 16_000); // about -30 dBFS
        let out = prepare_for_asr(&s);
        let p = peak(&out);
        assert!(p > (0.03 * 32767.0 * 7.5) as i32, "peak {p}");
        assert!(p < 32767);
    }

    #[test]
    fn normal_speech_is_left_alone() {
        let s = tone(0.6, 16_000);
        let out = prepare_for_asr(&s);
        assert_eq!(&out[PAD..PAD + s.len()], &s[..]);
    }

    #[test]
    fn a_single_click_limits_the_gain() {
        let mut s = tone(0.03, 16_000);
        s[8_000] = 30_000;
        let out = prepare_for_asr(&s);
        assert!(peak(&out) <= (PEAK_CEILING * 32767.0) as i32 + 1);
    }

    #[test]
    fn dc_offset_is_removed() {
        let s: Vec<i16> = tone(0.4, 16_000).into_iter().map(|v| v + 3000).collect();
        let out = prepare_for_asr(&s);
        let body = &out[PAD..PAD + s.len()];
        let mean = body.iter().map(|&v| v as f64).sum::<f64>() / body.len() as f64;
        assert!(mean.abs() < 50.0, "mean {mean}");
    }

    #[test]
    fn empty_and_silent_input() {
        assert_eq!(prepare_for_asr(&[]).len(), 2 * PAD);
        let out = prepare_for_asr(&[0; 1600]);
        assert!(out.iter().all(|&v| v == 0));
    }
}
