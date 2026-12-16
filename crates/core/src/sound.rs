//! Telling the trigger click apart from other sounds (cable knocks,
//! putting the gun down, ...) by a learned "fingerprint".
//!
//! Every sound loud enough for the shot detector is cut out of the
//! microphone signal. Its fingerprint is the spectral shape (share of the
//! energy in a few frequency bands, independent of loudness), how fast it
//! decays, and its peak level. The lowest band (below 150 Hz) catches the
//! dull thumps of handling the gun, which a trigger click hardly has. The shooter teaches a few trigger clicks
//! and, optionally, the noises that caused false shots; a new sound counts
//! as a shot only if it is close enough to the trigger clicks and closer to
//! them than to the noises.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Audio before the onset used for the fingerprint (s).
pub const PRE: f64 = 0.002;
/// Audio after the onset used for the fingerprint (s).
pub const WINDOW: f64 = 0.030;
/// Audio kept around each sound for recordings (s before / after the onset).
pub const CLIP_PRE: f64 = 0.02;
pub const CLIP_POST: f64 = 0.08;

/// Band edges (Hz) of the spectral fingerprint.
const BAND_EDGES: [f64; 11] = [20.0, 150.0, 400.0, 800.0, 1500.0, 2500.0, 4000.0, 6000.0, 9000.0, 13000.0, 20000.0];
const BANDS: usize = BAND_EDGES.len() - 1;
/// Fingerprint length: band shares, decay, level.
pub const FEATURES: usize = BANDS + 2;
/// Smallest spread assumed per feature, so a few very similar examples
/// don't make the comparison absurdly strict.
/// Bands and decay: 0.35; level (last feature): 0.8.
fn min_std(i: usize, len: usize) -> f32 {
    if i + 1 == len { 0.8 } else { 0.35 }
}
/// Fingerprint length of older versions, which had no band below 150 Hz.
/// Examples learned with them still work: they are compared without that band.
pub const LEGACY_FEATURES: usize = FEATURES - 1;

/// The fingerprint as older versions computed it (without the band below
/// 150 Hz; the other band shares rescaled to sum to 1).
pub fn legacy(f: &[f32]) -> Vec<f32> {
    if f.len() != FEATURES {
        return f.to_vec();
    }
    let shares: Vec<f64> = f[..BANDS].iter().map(|v| (f64::from(*v).exp() - 0.01).max(0.0)).collect();
    let rest: f64 = shares[1..].iter().sum::<f64>() + 1e-12;
    let mut out: Vec<f32> = shares[1..].iter().map(|s| (s / rest + 0.01).ln() as f32).collect();
    out.extend_from_slice(&f[BANDS..]);
    out
}
/// Trigger clicks needed before the learned sound can be used.
pub const MIN_CLICKS: usize = 3;
/// Examples kept per kind (oldest dropped).
pub const MAX_EXAMPLES: usize = 30;

/// Fingerprint of a sound. `window` starts [`PRE`] before the onset and
/// should be [`PRE`] + [`WINDOW`] long (shorter works, with less detail).
pub fn features(window: &[f32], rate: f64) -> Vec<f32> {
    let n = window.len();
    let mut out = vec![0.0f32; FEATURES];
    if n < 16 {
        return out;
    }
    // Hann-windowed power spectrum, summed per band (plain DFT: sounds are
    // rare and the window is short).
    let hann: Vec<f64> = (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()).collect();
    let x: Vec<f64> = window.iter().zip(&hann).map(|(s, w)| f64::from(*s) * w).collect();
    let mut band = [0.0f64; BANDS];
    let hz_per_bin = rate / n as f64;
    let max_k = ((BAND_EDGES[BANDS] / hz_per_bin) as usize).min(n / 2);
    let min_k = ((BAND_EDGES[0] / hz_per_bin).ceil() as usize).max(1);
    for k in min_k..=max_k {
        let f = k as f64 * hz_per_bin;
        let Some(b) = (0..BANDS).find(|&b| f >= BAND_EDGES[b] && f < BAND_EDGES[b + 1]) else { continue };
        let w = 2.0 * std::f64::consts::PI * k as f64 / n as f64;
        let (c, s) = (w.cos(), w.sin());
        // Rotate a phasor instead of calling sin/cos per sample.
        let (mut re, mut im, mut pr, mut pi) = (0.0, 0.0, 1.0f64, 0.0f64);
        for v in &x {
            re += v * pr;
            im -= v * pi;
            (pr, pi) = (pr * c - pi * s, pr * s + pi * c);
        }
        band[b] += re * re + im * im;
    }
    let total: f64 = band.iter().sum::<f64>() + 1e-12;
    for b in 0..BANDS {
        // Floor of 1 %: nearly empty bands are noise and must not matter.
        out[b] = (band[b] / total + 0.01).ln() as f32;
    }
    // Decay: energy 5..30 ms after the onset relative to the first 5 ms.
    let onset = ((PRE * rate) as usize).min(n);
    let split = (onset + (0.005 * rate) as usize).min(n);
    let energy = |s: &[f32]| s.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>();
    out[BANDS] = ((energy(&window[split..]) + 1e-9) / (energy(&window[onset..split]) + 1e-9)).ln() as f32;
    let peak = window.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    out[BANDS + 1] = (peak + 1e-6).ln();
    out
}

/// Mean and spread of a set of fingerprints.
#[derive(Debug, Clone)]
struct Stats {
    mean: Vec<f32>,
    std: Vec<f32>,
}

impl Stats {
    fn of(examples: &[Vec<f32>]) -> Option<Self> {
        let n = examples.len();
        if n == 0 {
            return None;
        }
        let n_f = examples[0].len();
        let mut mean = vec![0.0f32; n_f];
        for e in examples {
            for (m, v) in mean.iter_mut().zip(e) {
                *m += v / n as f32;
            }
        }
        let mut std = vec![0.0f32; n_f];
        if n > 1 {
            for e in examples {
                for ((s, v), m) in std.iter_mut().zip(e).zip(&mean) {
                    *s += (v - m) * (v - m) / (n - 1) as f32;
                }
            }
        }
        let std = std.iter().enumerate().map(|(i, v)| v.sqrt().max(min_std(i, n_f))).collect();
        Some(Self { mean, std })
    }

    /// Similarity 0..100 %: 100 for the mean, 50 % at two standard
    /// deviations on average.
    fn similarity(&self, f: &[f32]) -> f32 {
        let d: f32 = f.iter().zip(&self.mean).zip(&self.std).map(|((v, m), s)| ((v - m) / s).powi(2)).sum::<f32>() / self.mean.len() as f32;
        100.0 * 0.5f32.powf(d / 4.0)
    }
}

/// What the learned model says about a sound.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Verdict {
    /// Similarity to the trigger clicks (%).
    pub trigger: f32,
    /// Similarity to the taught noises (%), if any were taught.
    pub noise: Option<f32>,
    /// Whether the sound counts as a shot.
    pub accepted: bool,
}

/// Learned trigger sound: example fingerprints of trigger clicks and of
/// noises that must not count as shots.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundModel {
    pub clicks: Vec<Vec<f32>>,
    pub noises: Vec<Vec<f32>>,
}

impl SoundModel {
    pub fn is_trained(&self) -> bool {
        self.clicks.iter().filter(|c| usable(c)).count() >= MIN_CLICKS
    }

    /// Whether some examples were learned by an older version (without the
    /// band below 150 Hz). They still work; teaching again uses the band.
    pub fn is_legacy(&self) -> bool {
        self.clicks.iter().chain(&self.noises).any(|e| e.len() == LEGACY_FEATURES)
    }

    fn add(list: &mut Vec<Vec<f32>>, f: Vec<f32>) {
        if f.len() == FEATURES {
            list.push(f);
            if list.len() > MAX_EXAMPLES {
                list.remove(0);
            }
        }
    }

    pub fn add_click(&mut self, f: Vec<f32>) {
        Self::add(&mut self.clicks, f);
    }

    pub fn add_noise(&mut self, f: Vec<f32>) {
        Self::add(&mut self.noises, f);
    }

    /// `None` until enough trigger clicks were taught.
    pub fn verdict(&self, f: &[f32], min_match: f32) -> Option<Verdict> {
        if !self.is_trained() || f.len() != FEATURES {
            return None;
        }
        let trigger = compare(&self.clicks, f)?;
        let noise = compare(&self.noises, f);
        let accepted = trigger >= min_match && noise.is_none_or(|n| trigger > n);
        Some(Verdict { trigger, noise, accepted })
    }
}

fn usable(e: &[f32]) -> bool {
    e.len() == FEATURES || e.len() == LEGACY_FEATURES
}

/// Similarity of `f` (a current fingerprint) to `examples`. If any example
/// is from an older version, all are compared the old way.
fn compare(examples: &[Vec<f32>], f: &[f32]) -> Option<f32> {
    let examples: Vec<&Vec<f32>> = examples.iter().filter(|e| usable(e)).collect();
    if examples.iter().any(|e| e.len() == LEGACY_FEATURES) {
        let old: Vec<Vec<f32>> = examples.iter().map(|e| legacy(e)).collect();
        Stats::of(&old).map(|s| s.similarity(&legacy(f)))
    } else {
        let new: Vec<Vec<f32>> = examples.into_iter().cloned().collect();
        Stats::of(&new).map(|s| s.similarity(f))
    }
}

/// Recent sounds needed to judge whether the microphone limits the level.
pub const OVERDRIVE_SOUNDS: usize = 6;

/// Whether the microphone (or Windows' "audio enhancements" / automatic
/// gain) cuts loud sounds off. Returns the level (0..1 of full scale) the
/// sounds are cut at, from recent sound clips, newest last.
///
/// Hard clipping: a recent sound has several samples at full scale.
/// A limiter: different sounds all peak at nearly the same level and stay
/// there for milliseconds instead of decaying (a click peaks for well
/// under a millisecond).
pub fn overdrive<'a>(clips: impl IntoIterator<Item = &'a [f32]>, rate: f64) -> Option<f32> {
    let clips: Vec<&[f32]> = clips.into_iter().collect();
    let recent = &clips[clips.len().saturating_sub(10)..];
    let peak = |c: &[f32]| c.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if recent.iter().rev().take(5).any(|c| c.iter().filter(|v| v.abs() >= 0.99).count() >= 3) {
        return Some(1.0);
    }
    let loud: Vec<&[f32]> = recent.iter().copied().filter(|c| peak(c) >= 0.1).collect();
    if loud.len() < OVERDRIVE_SOUNDS {
        return None;
    }
    let peaks: Vec<f32> = loud.iter().map(|c| peak(c)).collect();
    let (lo, hi) = peaks.iter().fold((f32::MAX, 0.0f32), |(lo, hi), p| (lo.min(*p), hi.max(*p)));
    if hi > 1.25 * lo {
        return None;
    }
    // Milliseconds each sound stays within 10 % of its peak.
    let ms = ((rate / 1000.0) as usize).max(1);
    let mut held: Vec<usize> = loud
        .iter()
        .zip(&peaks)
        .map(|(c, p)| c.chunks(ms).filter(|w| w.iter().any(|v| v.abs() >= 0.9 * p)).count())
        .collect();
    held.sort_unstable();
    (held[held.len() / 2] >= 3).then(|| {
        let mut p = peaks;
        p.sort_by(f32::total_cmp);
        p[p.len() / 2]
    })
}

/// A sound cut out of the microphone signal.
#[derive(Debug, Clone)]
pub struct SoundEvent {
    /// Onset time (same clock as the detector's shot times).
    pub t: f64,
    pub features: Vec<f32>,
    /// Audio from [`CLIP_PRE`] before to [`CLIP_POST`] after the onset.
    pub clip: Vec<f32>,
}

/// Keeps the recent microphone signal and cuts out each detected sound once
/// enough audio after its onset has arrived.
#[derive(Debug, Clone)]
pub struct SoundCapture {
    rate: f64,
    buf: VecDeque<f32>,
    /// Absolute sample index of `buf[0]`.
    start: u64,
    /// Absolute sample index of the next sample pushed.
    next: u64,
    pending: Vec<(u64, f64)>,
}

impl SoundCapture {
    pub fn new(rate: f64) -> Self {
        Self { rate, buf: VecDeque::new(), start: 0, next: 0, pending: Vec::new() }
    }

    fn samples(&self, secs: f64) -> u64 {
        (secs * self.rate).round() as u64
    }

    /// Adds a block of raw samples; `onsets` are the detector's hits in this
    /// block as (index in the block, time). Returns the sounds now complete.
    pub fn push(&mut self, block: &[f32], onsets: &[(usize, f64)]) -> Vec<SoundEvent> {
        let block_start = self.next;
        self.buf.extend(block.iter().copied());
        self.next += block.len() as u64;
        self.pending.extend(onsets.iter().map(|&(i, t)| (block_start + i as u64, t)));

        let (pre, post) = (self.samples(CLIP_PRE), self.samples(CLIP_POST));
        let mut out = Vec::new();
        let rate = self.rate;
        let mut waiting = Vec::new();
        for (onset, t) in std::mem::take(&mut self.pending) {
            if onset + post > self.next {
                waiting.push((onset, t));
                continue;
            }
            let from = onset.saturating_sub(pre).max(self.start);
            let clip: Vec<f32> = self.buf.range((from - self.start) as usize..(onset + post - self.start) as usize).copied().collect();
            let lead = (onset - from) as usize;
            let fp_from = lead.saturating_sub((PRE * rate) as usize);
            let fp_to = (lead + (WINDOW * rate) as usize).min(clip.len());
            out.push(SoundEvent { t, features: features(&clip[fp_from..fp_to], rate), clip });
        }
        self.pending = waiting;

        // Keep enough history for the oldest pending sound and the clip lead-in.
        let keep_from = self.pending.iter().map(|p| p.0).min().unwrap_or(self.next).saturating_sub(pre);
        while self.start < keep_from && !self.buf.is_empty() {
            self.buf.pop_front();
            self.start += 1;
        }
        out
    }
}

/// 16-bit mono WAV file of `samples` (-1..1).
pub fn wav_bytes(samples: &[f32], rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    /// Deterministic pseudo-noise in [-1, 1].
    fn rng(seed: &mut u32) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        *seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    }

    /// A short sharp click: high tone (~7 kHz) with fast decay.
    fn click(amp: f32, seed: &mut u32) -> Vec<f32> {
        let n = ((PRE + WINDOW) * SR) as usize;
        let on = (PRE * SR) as usize;
        (0..n)
            .map(|i| {
                if i < on {
                    return 0.002 * rng(seed);
                }
                let k = (i - on) as f32;
                amp * (-k / 60.0).exp() * (2.0 * std::f32::consts::PI * 7000.0 * k / SR as f32).sin() + 0.002 * rng(seed)
            })
            .collect()
    }

    /// A dull knock: low tone (~600 Hz) that rings longer.
    fn knock(amp: f32, seed: &mut u32) -> Vec<f32> {
        let n = ((PRE + WINDOW) * SR) as usize;
        let on = (PRE * SR) as usize;
        (0..n)
            .map(|i| {
                if i < on {
                    return 0.002 * rng(seed);
                }
                let k = (i - on) as f32;
                amp * (-k / 500.0).exp() * (2.0 * std::f32::consts::PI * 600.0 * k / SR as f32).sin() + 0.002 * rng(seed)
            })
            .collect()
    }

    #[test]
    fn fingerprint_shows_pitch_and_decay() {
        let mut seed = 5;
        let c = features(&click(0.3, &mut seed), SR);
        let k = features(&knock(0.3, &mut seed), SR);
        assert_eq!(c.len(), FEATURES);
        // Click energy sits in the 6-9 kHz band, the knock's in 400-800 Hz.
        assert!(c[7] > k[7] + 2.0, "{c:?} {k:?}");
        assert!(k[2] > c[2] + 2.0, "{c:?} {k:?}");
        // The knock rings longer.
        assert!(k[BANDS] > c[BANDS] + 1.0);
    }

    #[test]
    fn learned_click_accepted_knock_rejected() {
        let mut seed = 11;
        let mut m = SoundModel::default();
        assert!(m.verdict(&features(&click(0.3, &mut seed), SR), 50.0).is_none());
        for amp in [0.2, 0.3, 0.25, 0.35, 0.3] {
            m.add_click(features(&click(amp, &mut seed), SR));
        }
        assert!(m.is_trained());
        let v = m.verdict(&features(&click(0.28, &mut seed), SR), 50.0).unwrap();
        assert!(v.accepted && v.trigger > 70.0, "{v:?}");
        let v = m.verdict(&features(&knock(0.3, &mut seed), SR), 50.0).unwrap();
        assert!(!v.accepted && v.trigger < 20.0, "{v:?}");
    }

    #[test]
    fn taught_noise_wins_when_closer() {
        let mut seed = 3;
        let mut m = SoundModel::default();
        for _ in 0..4 {
            m.add_click(features(&click(0.3, &mut seed), SR));
        }
        // Accept anything (min 0 %), so only the noise comparison decides.
        let knock_f = features(&knock(0.3, &mut seed), SR);
        assert!(m.verdict(&knock_f, 0.0).unwrap().accepted);
        m.add_noise(features(&knock(0.3, &mut seed), SR));
        let v = m.verdict(&knock_f, 0.0).unwrap();
        assert!(!v.accepted && v.noise.unwrap() > v.trigger, "{v:?}");
        assert!(m.verdict(&features(&click(0.3, &mut seed), SR), 0.0).unwrap().accepted);
    }

    /// A thump: low tone (~60 Hz), as from handling the gun.
    fn thump(amp: f32, seed: &mut u32) -> Vec<f32> {
        let n = ((PRE + WINDOW) * SR) as usize;
        let on = (PRE * SR) as usize;
        (0..n)
            .map(|i| {
                if i < on {
                    return 0.002 * rng(seed);
                }
                let k = (i - on) as f32;
                amp * (-k / 400.0).exp() * (2.0 * std::f32::consts::PI * 60.0 * k / SR as f32).sin() + 0.002 * rng(seed)
            })
            .collect()
    }

    #[test]
    fn low_band_catches_thumps() {
        let mut seed = 21;
        let t = features(&thump(0.3, &mut seed), SR);
        let c = features(&click(0.3, &mut seed), SR);
        assert!(t[0] > -1.0, "most energy below 150 Hz: {t:?}");
        assert!(c[0] < -4.0, "{c:?}");
    }

    #[test]
    fn legacy_matches_the_old_fingerprint() {
        let mut seed = 2;
        let f = features(&knock(0.3, &mut seed), SR);
        let old = legacy(&f);
        assert_eq!(old.len(), LEGACY_FEATURES);
        // Old band shares (150 Hz up) sum to 1 again.
        let sum: f64 = old[..BANDS - 1].iter().map(|v| f64::from(*v).exp() - 0.01).sum();
        assert!((sum - 1.0).abs() < 1e-3, "{sum}");
        assert_eq!(&old[BANDS - 1..], &f[BANDS..]);
    }

    #[test]
    fn model_learned_by_older_version_still_works() {
        let mut seed = 13;
        let mut m = SoundModel::default();
        for amp in [0.2, 0.3, 0.25, 0.35] {
            m.clicks.push(legacy(&features(&click(amp, &mut seed), SR)));
        }
        assert!(m.is_trained() && m.is_legacy());
        let v = m.verdict(&features(&click(0.28, &mut seed), SR), 50.0).unwrap();
        assert!(v.accepted && v.trigger > 70.0, "{v:?}");
        assert!(!m.verdict(&features(&knock(0.3, &mut seed), SR), 50.0).unwrap().accepted);
        // New noises next to old clicks.
        m.add_noise(features(&knock(0.3, &mut seed), SR));
        assert!(!m.verdict(&features(&knock(0.25, &mut seed), SR), 0.0).unwrap().accepted);
        // Teaching the clicks again drops the old ones.
        m.clicks.clear();
        m.noises.clear();
        for _ in 0..3 {
            m.add_click(features(&click(0.3, &mut seed), SR));
        }
        assert!(!m.is_legacy());
    }

    /// A ringing click squashed by a limiter at `limit`.
    fn limited(amp: f32, limit: f32, seed: &mut u32) -> Vec<f32> {
        let n = (0.1 * SR) as usize;
        (0..n)
            .map(|k| {
                let v = amp * (-(k as f32) / 2000.0).exp() * (2.0 * std::f32::consts::PI * 1200.0 * k as f32 / SR as f32).sin();
                (v.clamp(-limit, limit) + 0.002 * rng(seed)).clamp(-1.0, 1.0)
            })
            .collect()
    }

    #[test]
    fn overdrive_spots_limiter_and_clipping() {
        let mut seed = 17;
        let clips: Vec<Vec<f32>> = (0..8).map(|i| limited(1.0 + i as f32 * 0.5, 0.7, &mut seed)).collect();
        let got = overdrive(clips.iter().map(Vec::as_slice), SR).unwrap();
        assert!((got - 0.7).abs() < 0.02, "{got}");
        // Too few sounds to tell.
        assert!(overdrive(clips[..4].iter().map(Vec::as_slice), SR).is_none());
        // Plain clicks of different loudness: fine.
        let clicks: Vec<Vec<f32>> = (0..8).map(|i| click(0.2 + i as f32 * 0.05, &mut seed)).collect();
        assert!(overdrive(clicks.iter().map(Vec::as_slice), SR).is_none());
        // Same loudness, but they decay at once: fine.
        let even: Vec<Vec<f32>> = (0..8).map(|_| click(0.5, &mut seed)).collect();
        assert!(overdrive(even.iter().map(Vec::as_slice), SR).is_none());
        // One sound at full scale is enough.
        let mut hard = clicks.clone();
        hard.push(limited(3.0, 1.0, &mut seed));
        assert_eq!(overdrive(hard.iter().map(Vec::as_slice), SR), Some(1.0));
    }

    #[test]
    fn example_lists_are_capped() {
        let mut m = SoundModel::default();
        for i in 0..MAX_EXAMPLES + 5 {
            m.add_noise(vec![i as f32; FEATURES]);
        }
        assert_eq!(m.noises.len(), MAX_EXAMPLES);
        assert_eq!(m.noises[0][0], 5.0);
        m.add_click(vec![0.0; 3]); // wrong length is ignored
        assert!(m.clicks.is_empty());
    }

    #[test]
    fn capture_cuts_sound_after_enough_audio() {
        let mut seed = 9;
        let mut cap = SoundCapture::new(SR);
        let mut signal: Vec<f32> = (0..SR as usize).map(|_| 0.001 * rng(&mut seed)).collect();
        let at = 30_000;
        let c = click(0.3, &mut seed);
        let on = (PRE * SR) as usize;
        for (k, v) in c.iter().enumerate() {
            signal[at - on + k] += v;
        }
        let mut events = Vec::new();
        for (b, block) in signal.chunks(480).enumerate() {
            let onsets: Vec<(usize, f64)> = (b * 480..(b + 1) * 480).filter(|&i| i == at).map(|i| (i - b * 480, i as f64 / SR)).collect();
            let got = cap.push(block, &onsets);
            if !got.is_empty() {
                // Delivered as soon as CLIP_POST of audio after the onset is in.
                assert!((b + 1) * 480 >= at + (CLIP_POST * SR) as usize);
                assert!(b * 480 < at + (CLIP_POST * SR) as usize);
            }
            events.extend(got);
        }
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert!((e.t - at as f64 / SR).abs() < 1e-9);
        assert_eq!(e.clip.len(), ((CLIP_PRE + CLIP_POST) * SR) as usize);
        let direct = features(&c, SR);
        for (a, b) in e.features.iter().zip(&direct) {
            assert!((a - b).abs() < 0.5, "{:?} vs {direct:?}", e.features);
        }
        // History is trimmed.
        assert!(cap.buf.len() < (0.2 * SR) as usize);
    }

    #[test]
    fn wav_header_and_length() {
        let w = wav_bytes(&[0.0, 1.0, -1.0], 48_000);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(w.len(), 44 + 6);
        assert_eq!(i16::from_le_bytes([w[46], w[47]]), 32767);
    }
}
