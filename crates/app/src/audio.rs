//! Microphone input: runs the shot detector inside the audio callback and
//! sends shot times (on the shared clock) to the UI.
//!
//! Every detected sound is also cut out and fingerprinted. With a learned
//! trigger sound switched on, only sounds that match it become shots; in
//! teach mode no shots are sent, only the sounds for learning.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use wayofaiming_core::shot::{ShotDetector, ShotDetectorConfig};
use wayofaiming_core::sound::{SoundCapture, SoundModel, Verdict};

use crate::clock;
use crate::Event;

/// Cut-off of the optional high-pass filter (Hz).
pub const HIGHPASS_HZ: f64 = 2000.0;

/// What happens with detected sounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundMode {
    /// Sounds become shots (filtered by the learned sound if enabled).
    Shoot,
    /// Teaching: no shots, sounds are reported for learning.
    Teach,
}

/// A detected sound, reported to the UI.
#[derive(Clone, Debug)]
pub struct SoundReport {
    pub t: f64,
    pub features: Vec<f32>,
    pub clip: Vec<f32>,
    pub rate: u32,
    /// Set when the learned sound decided whether it was a shot.
    pub verdict: Option<Verdict>,
    pub teaching: bool,
}

/// Detector settings shared with the UI, so they can be tuned live.
#[derive(Clone)]
pub struct SharedThreshold {
    threshold: Arc<AtomicU32>,
    highpass: Arc<AtomicBool>,
    filter: Arc<AtomicBool>,
    min_match: Arc<AtomicU32>,
    mode: Arc<AtomicU8>,
    model: Arc<Mutex<Arc<SoundModel>>>,
}

impl SharedThreshold {
    pub fn new(v: f32, highpass: bool) -> Self {
        Self {
            threshold: Arc::new(AtomicU32::new(v.to_bits())),
            highpass: Arc::new(AtomicBool::new(highpass)),
            filter: Arc::new(AtomicBool::new(false)),
            min_match: Arc::new(AtomicU32::new(50f32.to_bits())),
            mode: Arc::new(AtomicU8::new(0)),
            model: Arc::new(Mutex::new(Arc::new(SoundModel::default()))),
        }
    }
    /// Learned trigger sound, its use and the minimum match (%).
    pub fn set_sound(&self, model: &SoundModel, filter: bool, min_match: f32) {
        if let Ok(mut m) = self.model.lock() {
            *m = Arc::new(model.clone());
        }
        self.filter.store(filter, Ordering::Relaxed);
        self.min_match.store(min_match.to_bits(), Ordering::Relaxed);
    }
    pub fn set_mode(&self, mode: SoundMode) {
        self.mode.store(u8::from(mode == SoundMode::Teach), Ordering::Relaxed);
    }
    fn mode(&self) -> SoundMode {
        if self.mode.load(Ordering::Relaxed) == 1 {
            SoundMode::Teach
        } else {
            SoundMode::Shoot
        }
    }
    /// The model, if the filter is on and it is trained. Never blocks the
    /// audio thread: while the UI swaps the model, the old one is skipped.
    fn active_model(&self) -> Option<(Arc<SoundModel>, f32)> {
        if !self.filter.load(Ordering::Relaxed) {
            return None;
        }
        let m = self.model.try_lock().ok()?.clone();
        m.is_trained().then(|| (m, f32::from_bits(self.min_match.load(Ordering::Relaxed))))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.threshold.load(Ordering::Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.threshold.store(v.to_bits(), Ordering::Relaxed);
    }
    pub fn highpass(&self) -> bool {
        self.highpass.load(Ordering::Relaxed)
    }
    pub fn set_highpass(&self, on: bool) {
        self.highpass.store(on, Ordering::Relaxed);
    }
}

/// Names of the available microphones.
pub fn available() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|devs| devs.filter_map(|d| d.description().ok().map(|n| n.name().to_string())).collect())
        .unwrap_or_default()
}

/// Starts capturing. Keep the returned stream alive for as long as audio is needed.
pub fn start(
    device_name: Option<&str>,
    threshold: SharedThreshold,
    tx: Sender<Event>,
    repaint: impl Fn() + Send + 'static,
) -> Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = match device_name {
        None => host.default_input_device().ok_or_else(|| anyhow!("no default microphone"))?,
        Some(want) => host
            .input_devices()?
            .find(|d| d.description().is_ok_and(|n| n.name().to_lowercase().contains(&want.to_lowercase())))
            .ok_or_else(|| anyhow!("no microphone matching {want:?}"))?,
    };
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_default();
    let supported = device.default_input_config().context("querying microphone format")?;
    let config = supported.config();
    let _ = tx.send(Event::Status(format!("Microphone: {name} ({} Hz, {} ch)", config.sample_rate, config.channels)));

    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, threshold, tx, repaint),
        SampleFormat::I16 => build::<i16>(&device, &config, threshold, tx, repaint),
        SampleFormat::I32 => build::<i32>(&device, &config, threshold, tx, repaint),
        SampleFormat::U16 => build::<u16>(&device, &config, threshold, tx, repaint),
        other => Err(anyhow!("unsupported sample format {other:?}")),
    }?;
    stream.play().context("starting microphone")?;
    Ok(stream)
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    threshold: SharedThreshold,
    tx: Sender<Event>,
    repaint: impl Fn() + Send + 'static,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let rate = f64::from(config.sample_rate);
    let mut detector = ShotDetector::new(
        ShotDetectorConfig { threshold: threshold.get(), ..Default::default() },
        rate,
    );
    let mut capture = SoundCapture::new(rate);
    let mut mono: Vec<f32> = Vec::new();
    let err_tx = tx.clone();
    let stream = device.build_input_stream(
        *config,
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            // How long ago the first sample of this block was captured.
            let ts = info.timestamp();
            let t0 = clock::before_now(ts.callback.duration_since(ts.capture));
            mono.clear();
            // First channel only: averaging channels can cancel a transient.
            mono.extend(data.chunks(channels).map(|f| <f32 as FromSample<T>>::from_sample_(f[0])));
            detector.config.threshold = threshold.get();
            detector.config.highpass_hz = threshold.highpass().then_some(HIGHPASS_HZ);
            let hits = detector.process_indexed(&mono, t0);
            let _ = tx.send(Event::AudioLevel(detector.last_peak));
            let mode = threshold.mode();
            let model = threshold.active_model();
            // Without a learned filter, shots go out at once (no wait for the
            // sound to be cut out).
            if mode == SoundMode::Shoot && model.is_none() {
                for &(_, t) in &hits {
                    let _ = tx.send(Event::Shot { t, checked: true });
                }
            }
            for ev in capture.push(&mono, &hits) {
                let mut verdict = None;
                if mode == SoundMode::Shoot {
                    if let Some((m, min)) = &model {
                        verdict = m.verdict(&ev.features, *min);
                        if verdict.is_none_or(|v| v.accepted) {
                            let _ = tx.send(Event::Shot { t: ev.t, checked: true });
                        } else {
                            // A noise: the real shot may follow right after it.
                            detector.allow_next_after(ev.t + 0.15);
                        }
                    }
                }
                let report = SoundReport {
                    t: ev.t,
                    features: ev.features,
                    clip: ev.clip,
                    rate: rate as u32,
                    verdict,
                    teaching: mode == SoundMode::Teach,
                };
                let _ = tx.send(Event::Sound(Box::new(report)));
            }
            repaint();
        },
        move |e| {
            let _ = err_tx.send(Event::Status(format!("Microphone error: {e}")));
        },
        None,
    )?;
    Ok(stream)
}
