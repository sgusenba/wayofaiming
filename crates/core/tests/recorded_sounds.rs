//! Real sounds sent in from a dry-fire session (16 Dec 2026), exported with
//! "Save last sounds (WAV)": file names say whether the app counted each as
//! a shot. The microphone limited every sound at about 70 %.
//!
//! There are two kinds of sound: a ringing click (about 1.2, 1.8 and
//! 2.8 kHz) and a dull thump (mostly below 150 Hz). The shooter marked
//! [`NOT_TRIGGER`] as not a trigger release (putting the gun down, cocking,
//! reloading); all others were real trigger releases, of both kinds. So the
//! sound alone can't tell a shot from handling: the session's shot rules
//! (on the target, time since the last shot) do that. These tests only
//! check that the fingerprint tells the two kinds of sound apart.

use std::path::PathBuf;

use wayofaiming_core::sound::{self, SoundModel, CLIP_PRE, PRE, WINDOW};

/// Recordings the shooter marked as not a trigger release.
const NOT_TRIGGER: [usize; 7] = [1, 2, 5, 8, 10, 13, 30];

fn number(name: &str) -> usize {
    name[..2].parse().unwrap()
}

/// (name, samples, rate) of every recording.
fn recordings() -> Vec<(String, Vec<f32>, f64)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/sounds-20261216");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let b = std::fs::read(&p).unwrap();
            // 16-bit mono PCM with a 44-byte header, as wav_bytes writes it.
            assert_eq!(&b[0..4], b"RIFF");
            let rate = f64::from(u32::from_le_bytes([b[24], b[25], b[26], b[27]]));
            let samples = b[44..].as_chunks::<2>().0.iter().map(|s| f32::from(i16::from_le_bytes(*s)) / 32767.0).collect();
            (p.file_stem().unwrap().to_string_lossy().into_owned(), samples, rate)
        })
        .collect()
}

fn fingerprint(clip: &[f32], rate: f64) -> Vec<f32> {
    let onset = (CLIP_PRE * rate).round() as usize;
    sound::features(&clip[onset - (PRE * rate) as usize..onset + (WINDOW * rate) as usize], rate)
}

#[test]
fn fingerprint_tells_clicks_from_thumps() {
    let rec = recordings();
    assert_eq!(rec.len(), 30);
    assert_eq!(NOT_TRIGGER.len(), 7);
    // The app's verdict sorts them by kind ("shot": click, "ignored": thump),
    // except no. 12, a short click with an echo that was ignored.
    let fps: Vec<(bool, Vec<f32>)> =
        rec.iter().filter(|(n, _, _)| number(n) != 12).map(|(n, c, r)| (n.contains("shot"), fingerprint(c, *r))).collect();
    let mut model = SoundModel::default();
    for (_, f) in fps.iter().filter(|(shot, _)| *shot).take(10) {
        model.add_click(f.clone());
    }
    let mut worst_shot = 100.0f32;
    let mut worst_thump = 0.0f32;
    for (shot, f) in &fps {
        let v = model.verdict(f, 50.0).unwrap();
        if *shot {
            worst_shot = worst_shot.min(v.trigger);
        } else {
            worst_thump = worst_thump.max(v.trigger);
        }
    }
    assert!(worst_thump < 20.0, "a thump scored {worst_thump:.0} %");
    assert!(worst_shot > 60.0, "a click scored {worst_shot:.0} %");

    // The band below 150 Hz widens the gap over the old fingerprint.
    let mut legacy = SoundModel::default();
    for (_, f) in fps.iter().filter(|(shot, _)| *shot).take(10) {
        legacy.clicks.push(sound::legacy(f));
    }
    let mean = |m: &SoundModel| {
        let t: Vec<f32> = fps.iter().filter(|(s, _)| !s).map(|(_, f)| m.verdict(f, 50.0).unwrap().trigger).collect();
        t.iter().sum::<f32>() / t.len() as f32
    };
    let (new_mean, old_mean) = (mean(&model), mean(&legacy));
    assert!(new_mean < old_mean / 2.0, "thumps: {new_mean:.0} % now, {old_mean:.0} % before");
}

#[test]
fn limited_microphone_is_spotted() {
    let rec = recordings();
    let rate = rec[0].2;
    let level = sound::overdrive(rec.iter().map(|(_, c, _)| c.as_slice()), rate).expect("limiter not spotted");
    assert!((0.6..0.8).contains(&level), "{level}");
    // Any ten in a row are enough.
    for start in 0..rec.len() - 10 {
        assert!(sound::overdrive(rec[start..start + 10].iter().map(|(_, c, _)| c.as_slice()), rate).is_some(), "from {start}");
    }
}
