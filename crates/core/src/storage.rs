//! Saving and loading sessions and settings as JSON files.
//!
//! Each session is one file `session-<unix seconds>.json` in a sessions
//! directory. It stores the uncalibrated shot traces plus the calibration
//! offset, so a saved session can be re-analysed and replayed exactly.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::session::{Session, SessionConfig, Shot, ShotRules, MAX_TRACE_SECONDS};
use crate::sound::SoundModel;
use crate::target::TargetSpec;

/// Bumped when the file layout changes incompatibly.
pub const FORMAT_VERSION: u32 = 1;

#[derive(Debug)]
pub enum StorageError {
    Io(io::Error),
    Json(serde_json::Error),
    UnknownTarget(String),
    UnsupportedVersion(u32),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Json(e) => write!(f, "invalid session file: {e}"),
            Self::UnknownTarget(t) => write!(f, "unknown target {t:?}"),
            Self::UnsupportedVersion(v) => write!(f, "session file version {v} is newer than this program supports"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<io::Error> for StorageError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

/// On-disk form of a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub format_version: u32,
    /// When the session started, seconds since the Unix epoch.
    pub started_unix: u64,
    /// [`TargetSpec::name`].
    pub target: String,
    /// Calibration offset (mm).
    pub offset: [f64; 2],
    /// Video latency used when recording (s).
    pub video_latency: f64,
    pub shots: Vec<Shot>,
    /// Name of the calibration profile used, if any.
    #[serde(default)]
    pub profile: Option<String>,
}

impl SessionRecord {
    pub fn from_session(session: &Session, started_unix: u64) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            started_unix,
            target: session.spec.name.to_string(),
            offset: session.offset,
            video_latency: session.config.video_latency,
            shots: session.shots().to_vec(),
            profile: None,
        }
    }

    pub fn into_session(self) -> Result<Session, StorageError> {
        let spec = TargetSpec::by_name(&self.target).ok_or(StorageError::UnknownTarget(self.target))?;
        let config = SessionConfig { video_latency: self.video_latency, ..Default::default() };
        Ok(Session::from_shots(spec, config, self.offset, self.shots))
    }

    pub fn file_name(&self) -> String {
        format!("session-{}.json", self.started_unix)
    }
}

/// Short description of a saved session for listing.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub path: PathBuf,
    pub started_unix: u64,
    pub target: String,
    pub shots: usize,
    /// Sum of decimal scores of shots with a position.
    pub total: f64,
    pub profile: Option<String>,
}

/// Writes the session into `dir` (created if needed) and returns the file path.
/// The file is written to a temporary name first, so a crash never leaves a
/// half-written session behind.
pub fn save_session(dir: &Path, record: &SessionRecord) -> Result<PathBuf, StorageError> {
    fs::create_dir_all(dir)?;
    let path = dir.join(record.file_name());
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(record)?)?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn load_session(path: &Path) -> Result<SessionRecord, StorageError> {
    let record: SessionRecord = serde_json::from_slice(&fs::read(path)?)?;
    if record.format_version > FORMAT_VERSION {
        return Err(StorageError::UnsupportedVersion(record.format_version));
    }
    Ok(record)
}

/// Saved sessions in `dir`, newest first. Unreadable files are skipped.
pub fn list_sessions(dir: &Path) -> Vec<SessionSummary> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<SessionSummary> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|path| {
            let record = load_session(&path).ok()?;
            let (started_unix, target, profile) = (record.started_unix, record.target.clone(), record.profile.clone());
            let session = record.into_session().ok()?;
            let total = session.shots().iter().filter_map(|s| session.metrics(s)).map(|m| m.score).sum();
            Some(SessionSummary { path, started_unix, target, shots: session.shots().len(), total, profile })
        })
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.started_unix));
    out
}

/// User settings kept between runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub target: String,
    pub camera: u32,
    /// Microphone name; `None` uses the system default.
    pub mic: Option<String>,
    pub shot_threshold: f32,
    /// Seconds.
    pub video_latency: f64,
    /// Calibration offset (mm).
    pub offset: [f64; 2],
    /// Where the mark centre appears in the camera image when the sights are
    /// on the target centre, as fractions of the image size (y down).
    pub aim_point: [f64; 2],
    /// Number of shots taken by aim point calibration.
    pub calibration_shots: usize,
    /// High-pass filter the microphone (quiet / electronic triggers).
    pub mic_highpass: bool,
    /// Keyboard key (egui key name) that registers a shot, e.g. from a foot
    /// switch or presenter remote. `None`: microphone only.
    pub shot_key: Option<String>,
    /// Check GitHub for a newer release at startup and install it.
    pub auto_update: bool,
    /// Replay every shot automatically after it was fired.
    pub auto_replay: bool,
    /// Seconds after the shot at which the automatic replay starts.
    pub auto_replay_delay: f64,
    /// Replay speed (1.0 = real time).
    pub replay_speed: f64,
    /// Shots per series. The target shows only the current series; 0 shows
    /// all shots.
    pub series_size: usize,
    /// Graphics: "auto", "directx", "opengl" or "software".
    pub renderer: String,
    /// Seconds of aim trace stored before each shot.
    pub trace_before: f64,
    /// Seconds of aim trace stored after each shot (follow-through).
    pub trace_after: f64,
    /// Seconds of live trace drawn while aiming.
    pub live_trace: f64,
    /// Saved calibrations, e.g. one per gun or shooting position.
    pub profiles: Vec<Profile>,
    /// Name of the profile in use; it is kept up to date with every
    /// calibration change. `None`: no profile.
    pub active_profile: Option<String>,
    /// Learned trigger sound and noises.
    pub trigger_sound: SoundModel,
    /// Count only sounds that match the learned trigger sound.
    pub trigger_filter: bool,
    /// Minimum similarity to the trigger sound (%) for a shot.
    pub trigger_min_match: f32,
    /// Size of the target's black in the camera image (radius / image
    /// width), 0 = not known yet. Used to ignore other dark spots.
    pub mark_size: f64,
    /// Count a microphone shot only while aiming at the target.
    pub only_on_target: bool,
    /// Seconds a microphone shot must come after the last shot (0: off).
    pub min_shot_interval: f64,
    /// Set once the learned-sound filter was switched off in these settings
    /// and their profiles (it used to switch on by itself after learning).
    /// Missing in older settings files, so there it reads as `false`.
    #[serde(default)]
    pub trigger_filter_reset: bool,
}

/// Allowed range of [`Settings::min_shot_interval`] (s).
pub const SHOT_INTERVAL_RANGE: std::ops::RangeInclusive<f64> = 0.0..=120.0;

/// A named calibration: everything that belongs to one gun with its
/// camera mount (target, aim point, zero, latency, trigger sound).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub target: String,
    pub aim_point: [f64; 2],
    pub offset: [f64; 2],
    pub video_latency: f64,
    pub shot_threshold: f32,
    pub mic_highpass: bool,
    pub trigger_sound: SoundModel,
    pub trigger_filter: bool,
    pub trigger_min_match: f32,
    pub mark_size: f64,
    /// When the aim point or zero last changed (Unix seconds), 0 = unknown.
    pub calibrated_unix: u64,
}

impl Default for Profile {
    fn default() -> Self {
        Settings::default().capture_profile("", 0)
    }
}

/// Allowed range of [`Settings::trace_after`] (s).
pub const TRACE_AFTER_RANGE: std::ops::RangeInclusive<f64> = 0.2..=3.0;
/// Shortest [`Settings::trace_before`] and [`Settings::live_trace`] (s).
pub const MIN_TRACE: f64 = 0.5;

impl Settings {
    /// Trace lengths limited to what is allowed: before + after at most
    /// [`MAX_TRACE_SECONDS`], live trace at most that too.
    pub fn clamp_traces(&mut self) {
        self.trace_after = self.trace_after.clamp(*TRACE_AFTER_RANGE.start(), *TRACE_AFTER_RANGE.end());
        self.trace_before = self.trace_before.clamp(MIN_TRACE, MAX_TRACE_SECONDS - self.trace_after);
        self.live_trace = self.live_trace.clamp(MIN_TRACE, MAX_TRACE_SECONDS);
    }

    /// Checks for microphone shots.
    pub fn shot_rules(&self) -> ShotRules {
        ShotRules { on_target: self.only_on_target, min_interval: self.min_shot_interval.clamp(*SHOT_INTERVAL_RANGE.start(), *SHOT_INTERVAL_RANGE.end()) }
    }

    /// Recording settings for the live session.
    pub fn session_config(&self) -> SessionConfig {
        SessionConfig {
            pre_shot: self.trace_before,
            follow_through: self.trace_after,
            video_latency: self.video_latency,
            // Enough raw frames for the longest live trace.
            history: self.live_trace.max(10.0),
            rules: self.shot_rules(),
            ..Default::default()
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target: TargetSpec::AIR_RIFLE_10M.name.to_string(),
            camera: 0,
            mic: None,
            shot_threshold: 0.25,
            video_latency: 0.05,
            offset: [0.0, 0.0],
            aim_point: [0.5, 0.5],
            calibration_shots: 3,
            mic_highpass: false,
            shot_key: None,
            auto_update: true,
            auto_replay: false,
            auto_replay_delay: 4.0,
            replay_speed: 0.5,
            series_size: 5,
            renderer: "auto".to_string(),
            trace_before: 1.5,
            trace_after: 0.4,
            live_trace: 1.0,
            profiles: Vec::new(),
            active_profile: None,
            trigger_sound: SoundModel::default(),
            trigger_filter: false,
            trigger_min_match: 50.0,
            mark_size: 0.0,
            only_on_target: true,
            min_shot_interval: 10.0,
            trigger_filter_reset: true,
        }
    }
}

impl Settings {
    /// The current calibration as a profile called `name`.
    pub fn capture_profile(&self, name: &str, calibrated_unix: u64) -> Profile {
        Profile {
            name: name.to_string(),
            target: self.target.clone(),
            aim_point: self.aim_point,
            offset: self.offset,
            video_latency: self.video_latency,
            shot_threshold: self.shot_threshold,
            mic_highpass: self.mic_highpass,
            trigger_sound: self.trigger_sound.clone(),
            trigger_filter: self.trigger_filter,
            trigger_min_match: self.trigger_min_match,
            mark_size: self.mark_size,
            calibrated_unix,
        }
    }

    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn active(&self) -> Option<&Profile> {
        self.active_profile.as_deref().and_then(|n| self.profile(n))
    }

    /// Makes profile `name` the current calibration. False if there is none.
    pub fn load_profile(&mut self, name: &str) -> bool {
        let Some(p) = self.profile(name).cloned() else { return false };
        self.target = p.target;
        self.aim_point = p.aim_point;
        self.offset = p.offset;
        self.video_latency = p.video_latency;
        self.shot_threshold = p.shot_threshold;
        self.mic_highpass = p.mic_highpass;
        self.trigger_sound = p.trigger_sound;
        self.trigger_filter = p.trigger_filter;
        self.trigger_min_match = p.trigger_min_match;
        self.mark_size = p.mark_size;
        self.active_profile = Some(p.name);
        true
    }

    /// Saves the current calibration as profile `name` (replacing one of
    /// that name) and makes it active.
    pub fn save_profile(&mut self, name: &str, now_unix: u64) {
        let p = self.capture_profile(name, now_unix);
        match self.profiles.iter_mut().find(|q| q.name == name) {
            Some(q) => *q = p,
            None => self.profiles.push(p),
        }
        self.active_profile = Some(name.to_string());
    }

    /// Writes the current calibration into the active profile; the
    /// calibration date moves on only if aim point or zero changed.
    pub fn sync_active_profile(&mut self, now_unix: u64) {
        let Some(name) = self.active_profile.clone() else { return };
        let mut p = self.capture_profile(&name, now_unix);
        match self.profiles.iter_mut().find(|q| q.name == name) {
            Some(q) => {
                if q.aim_point == p.aim_point && q.offset == p.offset {
                    p.calibrated_unix = q.calibrated_unix;
                }
                *q = p;
            }
            // The active profile was removed from the file: keep it.
            None => self.profiles.push(p),
        }
    }

    pub fn rename_profile(&mut self, old: &str, new: &str) {
        if let Some(p) = self.profiles.iter_mut().find(|p| p.name == old) {
            p.name = new.to_string();
        }
        if self.active_profile.as_deref() == Some(old) {
            self.active_profile = Some(new.to_string());
        }
    }

    /// Removes a profile; the current calibration stays as it is.
    pub fn delete_profile(&mut self, name: &str) {
        self.profiles.retain(|p| p.name != name);
        if self.active_profile.as_deref() == Some(name) {
            self.active_profile = None;
        }
    }
}

/// Loads settings; a missing or broken file gives the defaults.
pub fn load_settings(path: &Path) -> Settings {
    let mut s: Settings = fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    s.clamp_traces();
    s.reset_trigger_filter_once();
    s
}

impl Settings {
    /// The learned trigger sound used to switch itself on after learning,
    /// and it ignores real shots when the trigger doesn't always sound the
    /// same. It is off by default now: switch it off once in settings saved
    /// before, profiles included. Later choices are kept.
    fn reset_trigger_filter_once(&mut self) {
        if self.trigger_filter_reset {
            return;
        }
        self.trigger_filter = false;
        for p in &mut self.profiles {
            p.trigger_filter = false;
        }
        self.trigger_filter_reset = true;
    }
}

pub fn save_settings(path: &Path, settings: &Settings) -> Result<(), StorageError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, serde_json::to_vec_pretty(settings)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learned_sound_filter_is_switched_off_once() {
        let dir = temp_dir("filter-reset");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        // Settings saved by an older version: filter on, also in a profile.
        let mut old = serde_json::to_value(Settings::default()).unwrap();
        let obj = old.as_object_mut().unwrap();
        obj.remove("trigger_filter_reset");
        obj.insert("trigger_filter".into(), true.into());
        let mut profile = serde_json::to_value(Profile::default()).unwrap();
        profile["name"] = "gun".into();
        profile["trigger_filter"] = true.into();
        obj.insert("profiles".into(), vec![profile].into());
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        let mut s = load_settings(&path);
        assert!(!s.trigger_filter && !s.profiles[0].trigger_filter && s.trigger_filter_reset);
        // Switched on again by the user: stays on.
        s.trigger_filter = true;
        save_settings(&path, &s).unwrap();
        assert!(load_settings(&path).trigger_filter);
        // New settings: off.
        assert!(!load_settings(&dir.join("missing.json")).trigger_filter);
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wayofaiming-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn session_with_shot(x: f64) -> Session {
        let mut s = Session::new(TargetSpec::AIR_PISTOL_10M, SessionConfig { video_latency: 0.0, ..Default::default() });
        for i in 0..200 {
            s.push_frame(i as f64 * 0.01, Some([x, 1.0]));
        }
        s.push_shot(1.0);
        s.offset = [0.5, -0.5];
        assert_eq!(s.shots().len(), 1);
        s
    }

    #[test]
    fn session_round_trip_keeps_shots_and_metrics() {
        let dir = temp_dir("roundtrip");
        let session = session_with_shot(3.0);
        let path = save_session(&dir, &SessionRecord::from_session(&session, 1_700_000_000)).unwrap();
        assert!(path.ends_with("session-1700000000.json"));

        let loaded = load_session(&path).unwrap().into_session().unwrap();
        assert_eq!(loaded.spec, TargetSpec::AIR_PISTOL_10M);
        assert_eq!(loaded.offset, [0.5, -0.5]);
        assert_eq!(loaded.shots(), session.shots());
        assert_eq!(loaded.metrics(&loaded.shots()[0]), session.metrics(&session.shots()[0]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_is_newest_first_and_skips_junk() {
        let dir = temp_dir("list");
        save_session(&dir, &SessionRecord::from_session(&session_with_shot(0.0), 100)).unwrap();
        save_session(&dir, &SessionRecord::from_session(&session_with_shot(50.0), 200)).unwrap();
        fs::write(dir.join("broken.json"), b"{not json").unwrap();

        let list = list_sessions(&dir);
        assert_eq!(list.iter().map(|s| s.started_unix).collect::<Vec<_>>(), vec![200, 100]);
        assert_eq!(list[1].shots, 1);
        assert_eq!(list[1].total, 10.9);
        assert_eq!(list[0].total, 4.6); // 50.5 mm out on the pistol target
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_format_is_rejected() {
        let dir = temp_dir("version");
        let mut rec = SessionRecord::from_session(&session_with_shot(0.0), 1);
        rec.format_version = FORMAT_VERSION + 1;
        let path = save_session(&dir, &rec).unwrap();
        assert!(matches!(load_session(&path), Err(StorageError::UnsupportedVersion(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_keep_each_calibration() {
        let mut s = Settings { aim_point: [0.4, 0.6], offset: [1.0, -1.0], ..Default::default() };
        s.save_profile("LG", 100);
        s.target = TargetSpec::AIR_PISTOL_10M.name.to_string();
        s.aim_point = [0.5, 0.7];
        s.save_profile("LP", 200);
        assert_eq!(s.active_profile.as_deref(), Some("LP"));

        assert!(s.load_profile("LG"));
        assert_eq!((s.aim_point, s.offset), ([0.4, 0.6], [1.0, -1.0]));
        assert_eq!(s.target, TargetSpec::AIR_RIFLE_10M.name);
        assert!(!s.load_profile("missing"));

        // A threshold change keeps the calibration date, a new zero moves it.
        s.shot_threshold = 0.1;
        s.sync_active_profile(300);
        assert_eq!(s.profile("LG").map(|p| (p.shot_threshold, p.calibrated_unix)), Some((0.1, 100)));
        s.offset = [0.0, 0.0];
        s.sync_active_profile(400);
        assert_eq!(s.profile("LG").map(|p| (p.offset, p.calibrated_unix)), Some(([0.0, 0.0], 400)));
        assert_eq!(s.profile("LP").map(|p| p.aim_point), Some([0.5, 0.7]));

        s.rename_profile("LG", "LG Verein");
        assert_eq!(s.active_profile.as_deref(), Some("LG Verein"));
        s.delete_profile("LG Verein");
        assert_eq!(s.active_profile, None);
        assert_eq!(s.profiles.len(), 1);
    }

    #[test]
    fn old_session_files_without_profile_still_load() {
        let dir = temp_dir("noprofile");
        let mut v = serde_json::to_value(SessionRecord::from_session(&session_with_shot(0.0), 5)).unwrap();
        v.as_object_mut().unwrap().remove("profile");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session-5.json");
        fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(load_session(&path).unwrap().profile, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_lengths_limited_to_20_s_total() {
        let mut s = Settings { trace_before: 25.0, trace_after: 5.0, live_trace: 30.0, ..Default::default() };
        s.clamp_traces();
        assert_eq!((s.trace_before, s.trace_after, s.live_trace), (17.0, 3.0, 20.0));
        let mut s = Settings { trace_before: 0.0, trace_after: 0.0, live_trace: 0.0, ..Default::default() };
        s.clamp_traces();
        assert_eq!((s.trace_before, s.trace_after, s.live_trace), (0.5, 0.2, 0.5));
        let c = Settings { trace_before: 19.0, trace_after: 1.0, live_trace: 20.0, ..Default::default() }.session_config();
        assert_eq!((c.pre_shot, c.follow_through, c.history), (19.0, 1.0, 20.0));
    }

    #[test]
    fn settings_default_when_missing_and_round_trip() {
        let dir = temp_dir("settings");
        let path = dir.join("settings.json");
        assert_eq!(load_settings(&path), Settings::default());
        let s = Settings { camera: 2, shot_threshold: 0.4, offset: [1.0, 2.0], ..Default::default() };
        save_settings(&path, &s).unwrap();
        assert_eq!(load_settings(&path), s);
        // Unknown/missing fields fall back to defaults.
        fs::write(&path, br#"{"camera": 3}"#).unwrap();
        assert_eq!(load_settings(&path), Settings { camera: 3, ..Default::default() });
        let _ = fs::remove_dir_all(&dir);
    }
}
