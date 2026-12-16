//! egui front end: target with live and per-shot aim trace, shot list,
//! replay, saved sessions, device selection and settings.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, TextureHandle, TextureOptions, Vec2};
use wayofaiming_core::detect::{aim_point_radii_at, MarkDetection, MarkFilter};
use wayofaiming_core::series::{self, GroupStats};
use wayofaiming_core::sound::{self, Verdict, MIN_CLICKS};
use wayofaiming_core::session::{AimPointCalibration, AimSample, Session, SessionConfig, Shot, MAX_TRACE_SECONDS, ON_TARGET_HOLD};
use wayofaiming_core::storage::{self, SessionRecord, SessionSummary, Settings, MIN_TRACE, SHOT_INTERVAL_RANGE, TRACE_AFTER_RANGE};
use wayofaiming_core::target::TargetSpec;

use crate::audio::{self, SharedThreshold, SoundMode, SoundReport};
use crate::camera::{self, CameraHandle, Source};
use crate::clock;
use crate::graphics::{self, Graphics};
use crate::update::{self, UpdateState};
use crate::Event;

/// Shots used by "Centre group" calibration.
const CALIBRATION_SHOTS: usize = 5;
/// Frames drawn before the graphics backend counts as working.
const GRAPHICS_OK_FRAMES: u32 = 5;
/// Shot colours per series in the overview.
const SERIES_COLOURS: [Color32; 6] = [
    Color32::from_rgb(70, 110, 230),
    Color32::from_rgb(40, 160, 90),
    Color32::from_rgb(220, 140, 30),
    Color32::from_rgb(160, 70, 200),
    Color32::from_rgb(30, 170, 190),
    Color32::from_rgb(200, 80, 120),
];

/// Startup options that are not user settings.
pub struct AppOptions {
    pub data_dir: PathBuf,
    pub demo: bool,
    pub camera_format: Option<(u32, u32, u32)>,
    /// Graphics backend this window runs on.
    pub graphics: Graphics,
    /// Set when the preferred backend failed: why.
    pub graphics_fallback: Option<String>,
}

/// A saved session opened for review.
struct Review {
    session: Session,
    started_unix: u64,
    profile: Option<String>,
}

/// Trigger clicks taught in one go.
const TEACH_CLICKS: usize = 5;
/// Recent sounds kept for the WAV export.
const RECENT_SOUNDS: usize = 30;

/// Teaching the trigger sound (or noises).
struct Teach {
    noise: bool,
    got: usize,
    /// Model before teaching started, restored on cancel.
    before: wayofaiming_core::sound::SoundModel,
}

/// A recent sound and what became of it.
struct RecentSound {
    report: SoundReport,
    /// Shown verdict: from the audio thread, or computed for display.
    verdict: Option<Verdict>,
    label: &'static str,
}

/// Calibration check: shots aimed at the centre, scored with the current
/// calibration but not added to the session.
struct Check {
    session: Session,
    wanted: usize,
}

struct CheckResult {
    stats: GroupStats,
    tolerance: f64,
}

/// A calibration action waiting for confirmation (against misclicks).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    CalibrationShots,
    ResetZero,
    CentreGroup,
}

/// Calibration before the last change, for Undo.
struct CalibUndo {
    aim_point: [f64; 2],
    offset: [f64; 2],
    what: &'static str,
}

/// Profile name being typed, or a delete waiting for confirmation.
enum ProfileEdit {
    New(String),
    Rename { old: String, name: String },
    ConfirmDelete(String),
}

/// Animated playback of the selected shot's trace.
struct Replay {
    /// Clock time when playback started.
    started_at: f64,
    /// Trace time at which playback started.
    from: f64,
    speed: f64,
}

pub struct App {
    ctx: egui::Context,
    rx: Receiver<Event>,
    tx: Sender<Event>,
    settings: Settings,
    settings_path: PathBuf,
    sessions_dir: PathBuf,
    export_dir: PathBuf,
    demo: bool,
    camera_format: Option<(u32, u32, u32)>,

    camera: Option<CameraHandle>,
    mic: Option<cpal::Stream>,
    cameras: Vec<(u32, String)>,
    mics: Vec<String>,
    threshold: SharedThreshold,

    live: Session,
    live_started: u64,
    /// Profile the live session was recorded with.
    live_profile: Option<String>,
    review: Option<Review>,
    saved: Vec<SessionSummary>,
    selected: Option<usize>,
    replay: Option<Replay>,
    /// Automatic replay of shot index `.0` due at clock time `.1`.
    auto_replay_due: Option<(usize, f64)>,
    /// Show all shots and the session statistics instead of the current series.
    overview: bool,
    profile_edit: Option<ProfileEdit>,
    teach: Option<Teach>,
    sounds: VecDeque<RecentSound>,
    check: Option<Check>,
    check_result: Option<CheckResult>,
    mark_filter: MarkFilter,
    /// The last frame had a dark spot that was not the target.
    mark_rejected: bool,
    confirm: Option<Confirm>,
    calib_undo: Option<CalibUndo>,

    zoom: f32,
    show_preview: bool,
    preview: Option<TextureHandle>,
    preview_size: [usize; 2],
    last_mark: Option<MarkDetection>,
    /// Size in pixels of the last camera frame.
    frame_size: [usize; 2],
    /// Running aim point calibration; while set, shots go here instead of the session.
    calibration: Option<AimPointCalibration>,
    /// Aim point before the running calibration, restored on cancel.
    aim_before_calibration: [f64; 2],
    /// Waiting for the user to press the key to use as shot key.
    learning_key: bool,
    audio_level: f32,
    /// Level (0..1) at which the microphone cuts loud sounds off, if it does.
    overdrive: Option<f32>,
    status: Vec<String>,
    fps: FpsCounter,
    update: UpdateState,
    graphics: Graphics,
    /// Cleared once the graphics backend has drawn a few frames.
    graphics_marker: Option<graphics::StartMarker>,
    frames_drawn: u32,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn format_time(unix: u64) -> String {
    chrono::DateTime::from_timestamp(unix as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| unix.to_string())
}

impl App {
    pub fn new(ctx: egui::Context, options: AppOptions, settings: Settings) -> Self {
        let (tx, rx) = mpsc::channel();
        let spec = TargetSpec::by_name(&settings.target).unwrap_or_default();
        let mut live = Session::new(spec, settings.session_config());
        live.offset = settings.offset;
        let sessions_dir = options.data_dir.join("sessions");
        let mut app = Self {
            ctx,
            rx,
            tx,
            threshold: SharedThreshold::new(settings.shot_threshold, settings.mic_highpass),
            settings_path: options.data_dir.join("settings.json"),
            export_dir: dirs::document_dir().unwrap_or_else(|| options.data_dir.clone()),
            saved: storage::list_sessions(&sessions_dir),
            sessions_dir,
            settings,
            demo: options.demo,
            camera_format: options.camera_format,
            camera: None,
            mic: None,
            cameras: camera::available(),
            mics: audio::available(),
            live,
            live_started: unix_now(),
            live_profile: None,
            review: None,
            selected: None,
            replay: None,
            auto_replay_due: None,
            overview: false,
            profile_edit: None,
            teach: None,
            sounds: VecDeque::new(),
            check: None,
            check_result: None,
            mark_filter: MarkFilter::default(),
            mark_rejected: false,
            confirm: None,
            calib_undo: None,
            zoom: 2.0,
            show_preview: true,
            preview: None,
            preview_size: [0, 0],
            last_mark: None,
            frame_size: [0, 0],
            calibration: None,
            aim_before_calibration: [0.5, 0.5],
            learning_key: false,
            audio_level: 0.0,
            overdrive: None,
            status: Vec::new(),
            fps: FpsCounter::default(),
            update: UpdateState::Idle,
            graphics: options.graphics,
            graphics_marker: Some(graphics::StartMarker::new(&options.data_dir)),
            frames_drawn: 0,
        };
        if let Some(why) = options.graphics_fallback {
            // Remember the backend that works, so the next start uses it directly.
            app.settings.renderer = options.graphics.name().to_string();
            app.save_settings();
            app.log(format!("Graphics: using {} ({why})", options.graphics.label()));
        }
        app.live_profile = app.settings.active_profile.clone();
        app.mark_filter = MarkFilter::new(app.settings.mark_size);
        app.apply_sound();
        app.restart_camera();
        app.restart_mic();
        if app.settings.auto_update {
            app.check_update(true);
        }
        app
    }

    // ----- devices -------------------------------------------------------

    fn restart_camera(&mut self) {
        self.camera = None; // stops and joins the old thread, freeing the device
        self.last_mark = None;
        let source = if self.demo {
            Source::Demo
        } else {
            Source::Camera { index: self.settings.camera, format: self.camera_format }
        };
        let ctx = self.ctx.clone();
        self.camera = Some(camera::spawn(source, self.tx.clone(), move || ctx.request_repaint()));
    }

    fn restart_mic(&mut self) {
        self.mic = None;
        let ctx = self.ctx.clone();
        match audio::start(self.settings.mic.as_deref(), self.threshold.clone(), self.tx.clone(), move || ctx.request_repaint()) {
            Ok(s) => self.mic = Some(s),
            Err(e) => self.log(format!("Microphone error: {e:#}")),
        }
    }

    // ----- updates -------------------------------------------------------

    fn check_update(&mut self, install: bool) {
        let ctx = self.ctx.clone();
        update::spawn(install, self.tx.clone(), move || ctx.request_repaint());
    }

    /// Saves everything, starts the updated exe and closes this window.
    fn restart_for_update(&mut self) {
        self.save_live();
        self.save_settings();
        match update::restart() {
            Ok(()) => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(e) => self.log(format!("Restart failed: {e:#}")),
        }
    }

    /// Banner at the top of the side panel while an update needs attention.
    fn update_banner(&mut self, ui: &mut egui::Ui) {
        let highlight = Color32::from_rgb(90, 200, 120);
        match self.update.clone() {
            UpdateState::Available { version, url } => {
                ui.colored_label(highlight, format!("Version {version} is available"));
                ui.horizontal(|ui| {
                    if update::can_self_update() && ui.button("Install update").clicked() {
                        self.check_update(true);
                    }
                    ui.hyperlink_to("Release notes", url);
                });
            }
            UpdateState::Downloading { version } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Downloading version {version}…"));
                });
            }
            UpdateState::Installed { version } => {
                ui.colored_label(highlight, format!("Version {version} installed"));
                if ui.button("Restart now").clicked() {
                    self.restart_for_update();
                }
            }
            _ => {}
        }
    }

    fn updates_section(&mut self, ui: &mut egui::Ui) {
        ui.label(format!("Version {}", update::current_version()));
        if ui
            .checkbox(&mut self.settings.auto_update, "Install updates automatically")
            .on_hover_text("Checks GitHub for a new release at startup and installs it; it runs after a restart.")
            .changed()
        {
            self.save_settings();
        }
        ui.horizontal(|ui| {
            let busy = matches!(self.update, UpdateState::Checking | UpdateState::Downloading { .. });
            if ui.add_enabled(!busy, egui::Button::new("Check now")).clicked() {
                self.check_update(self.settings.auto_update);
            }
            match &self.update {
                UpdateState::Checking => {
                    ui.spinner();
                }
                UpdateState::UpToDate => {
                    ui.label("Up to date");
                }
                UpdateState::Failed(e) => {
                    ui.colored_label(Color32::from_rgb(230, 90, 70), "Update failed").on_hover_text(e);
                }
                _ => {}
            }
        });
    }

    // ----- state ---------------------------------------------------------

    fn log(&mut self, msg: impl Into<String>) {
        self.status.push(msg.into());
        if self.status.len() > 6 {
            self.status.remove(0);
        }
    }

    /// The session currently shown: a reviewed one, or the live one.
    fn view(&self) -> &Session {
        self.review.as_ref().map_or(&self.live, |r| &r.session)
    }

    fn save_settings(&mut self) {
        self.settings.shot_threshold = self.threshold.get();
        self.settings.mic_highpass = self.threshold.highpass();
        self.settings.video_latency = self.live.config.video_latency;
        self.settings.offset = self.live.offset;
        self.settings.target = self.live.spec.name.to_string();
        self.settings.sync_active_profile(unix_now());
        if let Err(e) = storage::save_settings(&self.settings_path, &self.settings) {
            self.log(format!("Saving settings failed: {e}"));
        }
    }

    /// Writes the live session to disk (after every shot, so nothing is lost).
    fn save_live(&mut self) {
        if self.live.shots().is_empty() {
            return;
        }
        let mut record = SessionRecord::from_session(&self.live, self.live_started);
        record.profile = self.live_profile.clone();
        match storage::save_session(&self.sessions_dir, &record) {
            Ok(_) => self.saved = storage::list_sessions(&self.sessions_dir),
            Err(e) => self.log(format!("Saving session failed: {e}")),
        }
    }

    fn new_session(&mut self) {
        self.save_live();
        self.live.clear();
        self.live_started = unix_now();
        self.live_profile = self.settings.active_profile.clone();
        self.review = None;
        self.selected = None;
        self.replay = None;
    }

    fn open_saved(&mut self, summary: &SessionSummary) {
        match storage::load_session(&summary.path).and_then(SessionRecord::into_session) {
            Ok(session) => {
                self.selected = session.shots().len().checked_sub(1);
                self.review = Some(Review { session, started_unix: summary.started_unix, profile: summary.profile.clone() });
                self.replay = None;
            }
            Err(e) => self.log(format!("Opening {} failed: {e}", summary.path.display())),
        }
    }

    fn back_to_live(&mut self) {
        self.review = None;
        self.replay = None;
        self.selected = self.live.shots().len().checked_sub(1);
    }

    fn drain_events(&mut self) {
        let shots_before = self.live.shots().len();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Frame { t, size, mark } => {
                    let [w, h] = size.map(|v| v as f64);
                    // Other dark spots (e.g. swinging off the target) are not the target.
                    let found = mark.is_some();
                    let mark = mark.filter(|m| self.mark_filter.accept(m.radius / w));
                    if !found {
                        self.mark_filter.none_found();
                    }
                    self.mark_rejected = found && mark.is_none();
                    self.settings.mark_size = self.mark_filter.size();
                    let aim_px = [self.settings.aim_point[0] * w, self.settings.aim_point[1] * h];
                    let r = self.live.spec.black_radius;
                    let aim = mark.map(|m| aim_point_radii_at(&m, aim_px)).map(|a| [a[0] * r, a[1] * r]);
                    self.live.push_frame(t, aim);
                    if let Some(c) = &mut self.check {
                        c.session.push_frame(t, aim);
                    }
                    if let Some(c) = &mut self.calibration {
                        c.push_frame(t, mark.map(|m| [m.center[0] / w, m.center[1] / h]));
                    }
                    self.last_mark = mark;
                    self.frame_size = size;
                    self.fps.tick(t);
                }
                Event::Shot { t, checked } => self.register_shot(t, checked),
                Event::Sound(report) => self.on_sound(*report),
                Event::AudioLevel(l) => self.audio_level = self.audio_level.max(l),
                Event::Preview { width, height, gray } => {
                    let img = egui::ColorImage::from_gray([width, height], &gray);
                    self.preview_size = [width, height];
                    match &mut self.preview {
                        Some(tex) => tex.set(img, TextureOptions::LINEAR),
                        None => self.preview = Some(self.ctx.load_texture("camera", img, TextureOptions::LINEAR)),
                    }
                }
                Event::Status(s) => self.log(s),
                Event::Update(u) => self.update = u,
            }
        }
        let mut rejected = self.live.take_rejected();
        if let Some(c) = &mut self.check {
            rejected.extend(c.session.take_rejected());
        }
        for (_, why) in rejected {
            self.log(format!("Sound not counted as a shot: {why}"));
        }
        self.update_calibration();
        self.update_check();
        if self.live.shots().len() > shots_before {
            self.save_live();
            if self.review.is_none() {
                let i = self.live.shots().len() - 1;
                self.selected = Some(i);
                self.replay = None;
                self.overview = false;
                if self.settings.auto_replay {
                    self.auto_replay_due = Some((i, self.live.shots()[i].t + self.settings.auto_replay_delay));
                }
            }
        }
    }

    /// A shot from the microphone (`checked`: must pass the shot rules) or
    /// the shot key.
    fn register_shot(&mut self, t: f64, checked: bool) {
        let push = |s: &mut Session| if checked { s.push_checked_shot(t) } else { s.push_shot(t) };
        if let Some(c) = &mut self.check {
            push(&mut c.session);
            return;
        }
        match &mut self.calibration {
            Some(c) => c.push_shot(t),
            None => push(&mut self.live),
        }
    }

    // ----- calibration check ---------------------------------------------

    fn start_check(&mut self) {
        let mut session = Session::new(self.live.spec.clone(), self.live.config.clone());
        session.offset = self.live.offset;
        self.check = Some(Check { session, wanted: self.settings.calibration_shots.max(1) });
        self.check_result = None;
        self.back_to_live();
    }

    /// Finishes the check once enough shots with a position are in.
    fn update_check(&mut self) {
        let Some(c) = &self.check else { return };
        let shots = c.session.shots();
        let scored = shots.iter().filter(|s| s.raw_pos.is_some()).count();
        if scored < c.wanted {
            if shots.iter().any(|s| s.raw_pos.is_none()) && self.status.last().is_none_or(|s| !s.starts_with("Check shot without")) {
                self.log("Check shot without target in view, ignored");
            }
            return;
        }
        let stats = series::group_stats(&c.session, 0..shots.len());
        let tolerance = series::zero_tolerance(&c.session.spec);
        if let Some(m) = stats.centre {
            let verdict = if m[0].hypot(m[1]) <= tolerance { "OK" } else { "off" };
            self.log(format!("Calibration check {verdict}: {}", series::describe_offset(m)));
        }
        self.check = None;
        self.check_result = Some(CheckResult { stats, tolerance });
    }

    fn check_section(&mut self, ui: &mut egui::Ui) {
        if let Some(c) = &self.check {
            let done = c.session.shots().iter().filter(|s| s.raw_pos.is_some()).count();
            ui.colored_label(
                Color32::from_rgb(240, 200, 40),
                format!("Check shot {} of {}: aim at the centre with your sights and release. Nothing is changed.", done + 1, c.wanted),
            );
            if ui.button("Cancel check").clicked() {
                self.check = None;
            }
            return;
        }
        let Some(r) = &self.check_result else { return };
        let Some(m) = r.stats.centre else { return };
        let dist = m[0].hypot(m[1]);
        let ok = dist <= r.tolerance;
        let (colour, text) = if ok {
            (Color32::from_rgb(90, 200, 120), "Calibration OK")
        } else {
            (Color32::from_rgb(240, 160, 40), "Calibration is off")
        };
        ui.colored_label(colour, format!("{text}: group centre {} ({dist:.1} mm, limit {:.2} mm)", series::describe_offset(m), r.tolerance));
        ui.small(format!("{} shots, group size {:.1} mm. A wide group makes the result less certain.", r.stats.scored, r.stats.extreme_spread));
        let mut close = false;
        ui.horizontal(|ui| {
            if !ok {
                if ui.button("Correct zero").on_hover_text("Moves the zero by the group centre, like Centre group").clicked() {
                    self.remember_calibration("correct zero");
                    self.live.offset = [self.live.offset[0] - m[0], self.live.offset[1] - m[1]];
                    self.save_settings();
                    self.save_live();
                    self.log(format!("Zero corrected by {}", series::describe_offset([-m[0], -m[1]])));
                    close = true;
                }
                if ui.button("Recalibrate").on_hover_text("Calibration shots: sets the aim point anew").clicked() {
                    self.start_calibration();
                    close = true;
                }
            }
            if ui.button("Close").clicked() {
                close = true;
            }
        });
        if close {
            self.check_result = None;
        }
    }

    // ----- shot rules ----------------------------------------------------

    /// When a sound from the microphone counts as a shot.
    fn shot_rules_section(&mut self, ui: &mut egui::Ui) {
        let mut changed = ui
            .checkbox(&mut self.settings.only_on_target, "Only count shots while aiming at the target")
            .on_hover_text(format!(
                "The aim must be on the target at the sound and for most of the {ON_TARGET_HOLD:.0} s before it. \
                 Clicks from cocking, reloading or putting the gun down don't count."
            ))
            .changed();
        ui.horizontal(|ui| {
            ui.label("Min. time between shots");
            changed |= ui
                .add(egui::DragValue::new(&mut self.settings.min_shot_interval).range(SHOT_INTERVAL_RANGE).speed(0.2).max_decimals(1).suffix(" s"))
                .on_hover_text("A sound sooner than this after the last shot doesn't count. 0: off. The shot key always counts.")
                .changed();
        });
        if changed {
            self.live.config.rules = self.settings.shot_rules();
            if let Some(c) = &mut self.check {
                c.session.config.rules = self.settings.shot_rules();
            }
            self.save_settings();
        }
    }

    // ----- trigger sound -------------------------------------------------

    /// Hands the learned sound and its settings to the audio thread.
    fn apply_sound(&self) {
        self.threshold.set_sound(&self.settings.trigger_sound, self.settings.trigger_filter, self.settings.trigger_min_match);
        self.threshold.set_mode(if self.teach.is_some() { SoundMode::Teach } else { SoundMode::Shoot });
    }

    fn on_sound(&mut self, report: SoundReport) {
        let label = match &mut self.teach {
            Some(t) => {
                t.got += 1;
                if t.noise {
                    self.settings.trigger_sound.add_noise(report.features.clone());
                    "noise"
                } else {
                    self.settings.trigger_sound.add_click(report.features.clone());
                    "trigger"
                }
            }
            None => match report.verdict {
                Some(v) if v.accepted => "shot",
                Some(_) => "ignored",
                None => "sound",
            },
        };
        let verdict = report.verdict.or_else(|| self.settings.trigger_sound.verdict(&report.features, self.settings.trigger_min_match));
        self.sounds.push_back(RecentSound { report, verdict, label });
        if self.sounds.len() > RECENT_SOUNDS {
            self.sounds.pop_front();
        }
        let rate = self.sounds.back().map_or(48_000.0, |s| f64::from(s.report.rate));
        let overdrive = sound::overdrive(self.sounds.iter().map(|s| s.report.clip.as_slice()), rate);
        if overdrive.is_some() && self.overdrive.is_none() {
            self.log("Microphone overdriven: loud sounds are cut off (see Level)");
        }
        self.overdrive = overdrive;
        if label == "ignored" {
            if let Some(v) = verdict {
                self.log(format!("Noise ignored (trigger match {:.0} %)", v.trigger));
            }
        }
        if let Some(t) = &self.teach {
            if !t.noise && t.got >= TEACH_CLICKS {
                self.teach = None;
                self.settings.trigger_filter = true;
                self.save_settings();
                self.apply_sound();
                self.log("Trigger sound learned; only matching sounds count as shots now");
            }
        }
    }

    fn start_teach(&mut self, noise: bool) {
        let before = self.settings.trigger_sound.clone();
        if !noise {
            self.settings.trigger_sound.clicks.clear();
        }
        self.teach = Some(Teach { noise, got: 0, before });
        self.apply_sound();
    }

    fn end_teach(&mut self, keep: bool) {
        if let Some(t) = self.teach.take() {
            if !keep || (!t.noise && !self.settings.trigger_sound.is_trained()) {
                self.settings.trigger_sound = t.before;
            }
        }
        self.save_settings();
        self.apply_sound();
    }

    fn trigger_sound_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Trigger sound");
        if let Some(t) = &self.teach {
            let text = if t.noise {
                format!(
                    "Make the noises that caused false shots (cable, putting the gun down, …), each a second apart. {} recorded.",
                    t.got
                )
            } else {
                format!("Release the trigger {TEACH_CLICKS} times, about a second apart ({} of {TEACH_CLICKS}).", t.got)
            };
            ui.colored_label(Color32::from_rgb(240, 200, 40), text);
            ui.small("Meanwhile the microphone counts no shots. Sounds must cross the shot threshold (white line).");
            let noise = t.noise;
            ui.horizontal(|ui| {
                if noise && ui.button("Done").clicked() {
                    self.end_teach(true);
                }
                if ui.button("Cancel").clicked() {
                    self.end_teach(false);
                }
            });
            return;
        }
        let m = &self.settings.trigger_sound;
        ui.small(if m.is_trained() {
            format!("Learned: {} trigger clicks, {} noises.", m.clicks.len(), m.noises.len())
        } else {
            "Not learned. Teach it to tell the trigger from cable knocks and other noises.".to_string()
        });
        if m.is_legacy() {
            ui.small("Learned with an older version. It still works; learn the trigger (and noises) again to also use the low tones (below 150 Hz), which tell handling thumps apart better.");
        }
        let trained = m.is_trained();
        let has_noises = !m.noises.is_empty();
        ui.horizontal_wrapped(|ui| {
            if ui.button("Learn trigger").on_hover_text(format!("Release the trigger {TEACH_CLICKS} times; replaces the learned clicks")).clicked() {
                self.start_teach(false);
            }
            if ui
                .add_enabled(trained, egui::Button::new("Learn noises"))
                .on_hover_text("Teach the sounds that caused false shots, so they are ignored")
                .clicked()
            {
                self.start_teach(true);
            }
            if has_noises && ui.small_button("Forget noises").clicked() {
                self.settings.trigger_sound.noises.clear();
                self.save_settings();
                self.apply_sound();
            }
            if trained && ui.small_button("Forget all").clicked() {
                self.settings.trigger_sound = Default::default();
                self.settings.trigger_filter = false;
                self.save_settings();
                self.apply_sound();
            }
        });
        let mut changed = false;
        ui.add_enabled_ui(trained, |ui| {
            changed |= ui
                .checkbox(&mut self.settings.trigger_filter, "Only count the learned trigger sound")
                .on_hover_text(format!("Needs at least {MIN_CLICKS} learned clicks"))
                .changed();
            changed |= ui
                .add(egui::Slider::new(&mut self.settings.trigger_min_match, 5.0..=95.0).max_decimals(0).suffix(" %").text("min. match"))
                .on_hover_text("How similar a sound must be to the learned trigger. Higher: fewer false shots, but a real shot may be missed.")
                .changed();
        });
        if changed {
            self.save_settings();
            self.apply_sound();
        }
        if let Some(s) = self.sounds.back() {
            let text = match (s.label, s.verdict) {
                ("shot", Some(v)) => format!("Last sound: trigger match {:.0} % → shot", v.trigger),
                ("ignored", Some(v)) => format!(
                    "Last sound: trigger match {:.0} %{} → ignored",
                    v.trigger,
                    v.noise.map_or_else(String::new, |n| format!(", noise {n:.0} %"))
                ),
                (_, Some(v)) => format!("Last sound: trigger match {:.0} %", v.trigger),
                _ => "Last sound: (no learned trigger sound)".to_string(),
            };
            ui.small(text);
        }
        if !self.sounds.is_empty() && ui.small_button(format!("Save last {} sounds (WAV)", self.sounds.len())).on_hover_text("For checking or for sending in to improve the detection").clicked() {
            self.export_sounds();
        }
    }

    /// Writes the recent sounds as WAV files into a new folder in Documents.
    fn export_sounds(&mut self) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let dir = self.export_dir.join(format!("wayofaiming-sounds-{stamp}"));
        let result = std::fs::create_dir_all(&dir).and_then(|()| {
            for (i, s) in self.sounds.iter().enumerate() {
                let pct = s.verdict.map_or_else(String::new, |v| format!("-{:.0}pct", v.trigger));
                let path = dir.join(format!("{:02}-{}{pct}.wav", i + 1, s.label));
                std::fs::write(path, sound::wav_bytes(&s.report.clip, s.report.rate))?;
            }
            Ok(())
        });
        let msg = match result {
            Ok(()) => format!("Saved {} sounds in {}", self.sounds.len(), dir.display()),
            Err(e) => format!("Saving sounds failed: {e}"),
        };
        self.log(msg);
    }

    // ----- aim point calibration ----------------------------------------

    /// Shows the question for a pending action of `which`, and runs it on Yes.
    fn confirm_row(&mut self, ui: &mut egui::Ui, which: &[Confirm]) {
        let Some(c) = self.confirm.filter(|c| which.contains(c)) else { return };
        let (question, yes) = match c {
            Confirm::CalibrationShots => ("Start calibration shots? The next shots set the aim point anew.", "Start"),
            Confirm::ResetZero => ("Reset the zero offset to 0?", "Reset"),
            Confirm::CentreGroup => ("Move the zero so the last 5 shots are centred?", "Centre"),
        };
        let mut answer = None;
        ui.colored_label(Color32::from_rgb(240, 200, 40), question);
        ui.horizontal(|ui| {
            if ui.button(yes).clicked() {
                answer = Some(true);
            }
            if ui.button("Cancel").clicked() {
                answer = Some(false);
            }
        });
        match answer {
            Some(true) => {
                self.confirm = None;
                match c {
                    Confirm::CalibrationShots => self.start_calibration(),
                    Confirm::ResetZero => {
                        self.remember_calibration("reset");
                        self.live.offset = [0.0, 0.0];
                        self.save_settings();
                        self.save_live();
                    }
                    Confirm::CentreGroup => {
                        self.remember_calibration("centre group");
                        if self.live.calibrate_to_group_centre(CALIBRATION_SHOTS) {
                            self.save_settings();
                            self.save_live();
                        } else {
                            self.calib_undo = None;
                            self.log("Calibration needs shots with a position");
                        }
                    }
                }
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }

    /// Keeps the current aim point and zero for Undo.
    fn remember_calibration(&mut self, what: &'static str) {
        self.calib_undo = Some(CalibUndo { aim_point: self.settings.aim_point, offset: self.live.offset, what });
    }

    fn undo_calibration(&mut self) {
        if let Some(u) = self.calib_undo.take() {
            self.settings.aim_point = u.aim_point;
            self.live.offset = u.offset;
            self.save_settings();
            self.save_live();
            self.log(format!("Undone: {}", u.what));
        }
    }

    fn start_calibration(&mut self) {
        let config = SessionConfig { video_latency: self.live.config.video_latency, ..Default::default() };
        self.calibration = Some(AimPointCalibration::new(config, self.settings.calibration_shots));
        self.aim_before_calibration = self.settings.aim_point;
        self.back_to_live();
    }

    /// Moves the aim point after each calibration shot and finishes when done.
    fn update_calibration(&mut self) {
        let Some(c) = &self.calibration else { return };
        if let Some(p) = c.result() {
            self.settings.aim_point = p;
        }
        let missed = c.points().filter(|p| p.is_none()).count();
        if c.is_complete() {
            let p = self.settings.aim_point;
            self.calibration = None;
            self.calib_undo = Some(CalibUndo { aim_point: self.aim_before_calibration, offset: self.live.offset, what: "calibration shots" });
            // The aim point now does the zeroing; an old offset would double it.
            self.live.offset = [0.0, 0.0];
            self.save_settings();
            self.log(format!("Aim point calibrated: {:.2} %, {:.2} %", p[0] * 100.0, p[1] * 100.0));
        } else if missed > 0 && self.status.last().is_none_or(|s| !s.starts_with("Calibration shot without")) {
            self.log("Calibration shot without target in view, ignored");
        }
    }

    // ----- replay --------------------------------------------------------

    fn selected_shot(&self) -> Option<&Shot> {
        self.selected.and_then(|i| self.view().shots().get(i))
    }

    fn start_replay(&mut self) {
        self.auto_replay_due = None;
        if let Some(from) = self.selected_shot().and_then(|s| s.trace.first()).map(|s| s.t) {
            self.replay = Some(Replay { started_at: clock::now(), from, speed: self.settings.replay_speed });
        }
    }

    /// Starts the automatic replay of the last shot when it is due. It is
    /// dropped if another shot is selected, a session is opened or the
    /// function is switched off in the meantime.
    fn poll_auto_replay(&mut self) {
        let Some((i, due)) = self.auto_replay_due else { return };
        if !self.settings.auto_replay || self.review.is_some() || self.selected != Some(i) {
            self.auto_replay_due = None;
            return;
        }
        let now = clock::now();
        if now >= due {
            self.start_replay();
        } else {
            self.ctx.request_repaint_after(Duration::from_secs_f64(due - now));
        }
    }

    /// Current replay time on the trace clock; ends the replay when done.
    fn replay_time(&mut self) -> Option<f64> {
        let r = self.replay.as_ref()?;
        let t = r.from + (clock::now() - r.started_at) * r.speed;
        let end = self.selected_shot().and_then(|s| s.trace.last()).map_or(t, |s| s.t);
        if t > end {
            self.replay = None;
            return None;
        }
        self.ctx.request_repaint();
        Some(t)
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if self.learning_key {
            let key = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key, pressed: true, repeat: false, .. } => Some(*key),
                    _ => None,
                })
            });
            if let Some(key) = key {
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
                self.learning_key = false;
                if key != egui::Key::Escape {
                    self.settings.shot_key = Some(key.name().to_string());
                    self.save_settings();
                }
            }
            return;
        }
        // Shot key first, and consumed, so it never also clicks a focused
        // button or starts a replay.
        if let Some(key) = self.settings.shot_key.as_deref().and_then(egui::Key::from_name) {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key)) {
                self.register_shot(clock::now(), false);
            }
        }
        let n = self.view().shots().len();
        // Consumed, so a focused button (e.g. one clicked earlier) is never
        // pressed by these keys.
        let (space, left, right) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::Space),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
            )
        });
        if n > 0 && (left || right) {
            let cur = self.selected.unwrap_or(n - 1);
            self.selected = Some(if left { cur.saturating_sub(1) } else { (cur + 1).min(n - 1) });
            self.replay = None;
        }
        if space {
            if self.replay.is_some() || self.auto_replay_due.is_some() {
                self.replay = None;
                self.auto_replay_due = None;
            } else {
                self.start_replay();
            }
        }
    }

    // ----- side panel ----------------------------------------------------

    fn side_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("wayofaiming");
        self.update_banner(ui);
        if let Some(r) = &self.review {
            let label = format!("Reviewing session from {}", format_time(r.started_unix));
            ui.horizontal(|ui| {
                ui.colored_label(Color32::from_rgb(240, 200, 40), label);
            });
            if ui.button("Back to live").clicked() {
                self.back_to_live();
            }
        }
        ui.separator();

        egui::CollapsingHeader::new("Camera & microphone").default_open(true).show(ui, |ui| self.devices_section(ui));
        egui::CollapsingHeader::new("Target & calibration").default_open(true).show(ui, |ui| self.target_section(ui));
        egui::CollapsingHeader::new("Shots").default_open(true).show(ui, |ui| self.shots_section(ui));
        egui::CollapsingHeader::new("Saved sessions").default_open(false).show(ui, |ui| self.saved_section(ui));
        egui::CollapsingHeader::new("Updates").default_open(false).show(ui, |ui| self.updates_section(ui));
        egui::CollapsingHeader::new("Graphics").default_open(false).show(ui, |ui| self.graphics_section(ui));

        ui.separator();
        for s in &self.status {
            ui.small(s);
        }
    }

    fn devices_section(&mut self, ui: &mut egui::Ui) {
        // Camera choice: a real camera index or the demo source.
        let cam_label = if self.demo {
            "Demo (no hardware)".to_string()
        } else {
            self.cameras
                .iter()
                .find(|(i, _)| *i == self.settings.camera)
                .map_or_else(|| format!("Camera {}", self.settings.camera), |(i, n)| format!("{i}: {n}"))
        };
        let (mut cam, mut demo) = (self.settings.camera, self.demo);
        ui.horizontal(|ui| {
            ui.label("Camera");
            egui::ComboBox::from_id_salt("camera").selected_text(cam_label).width(200.0).show_ui(ui, |ui| {
                for (i, name) in &self.cameras {
                    if ui.selectable_label(!demo && cam == *i, format!("{i}: {name}")).clicked() {
                        cam = *i;
                        demo = false;
                    }
                }
                if ui.selectable_label(demo, "Demo (no hardware)").clicked() {
                    demo = true;
                }
            });
        });
        if cam != self.settings.camera || demo != self.demo {
            self.settings.camera = cam;
            self.demo = demo;
            self.save_settings();
            self.restart_camera();
        }

        let mut mic = self.settings.mic.clone();
        ui.horizontal(|ui| {
            ui.label("Mic");
            let text = mic.clone().unwrap_or_else(|| "System default".into());
            egui::ComboBox::from_id_salt("mic").selected_text(text).width(200.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut mic, None, "System default");
                for name in &self.mics {
                    ui.selectable_value(&mut mic, Some(name.clone()), name);
                }
            });
        });
        if mic != self.settings.mic {
            self.settings.mic = mic;
            self.save_settings();
            self.restart_mic();
        }
        if ui.small_button("Rescan devices").clicked() {
            self.cameras = camera::available();
            self.mics = audio::available();
        }

        ui.label(format!(
            "{:.0} fps, {}",
            self.fps.fps,
            match &self.last_mark {
                Some(m) => format!("target found (r = {:.0} px)", m.radius),
                None if self.mark_rejected => "other dark spot ignored (not the target's size)".into(),
                None => "target NOT found".into(),
            }
        ));
        ui.horizontal(|ui| {
            ui.label("Level");
            let thr = self.threshold.get();
            let col = if self.audio_level > thr { Color32::from_rgb(200, 60, 60) } else { Color32::from_rgb(60, 140, 60) };
            // dB scale, so quiet clicks are visible too.
            let (resp, painter) = ui.allocate_painter(Vec2::new(180.0, 14.0), Sense::hover());
            let r = resp.rect;
            painter.rect_filled(r, 2.0, Color32::from_gray(50));
            let fill = Rect::from_min_size(r.min, Vec2::new(r.width() * level_fraction(self.audio_level), r.height()));
            painter.rect_filled(fill, 2.0, col);
            let x = r.left() + r.width() * level_fraction(thr);
            painter.line_segment([Pos2::new(x, r.top()), Pos2::new(x, r.bottom())], Stroke::new(2.0, Color32::WHITE));
            ui.small(format!("{:.0} dB", 20.0 * self.audio_level.max(1e-4).log10()));
        });
        // Peak-hold meter that decays each frame.
        self.audio_level *= 0.9;
        if let Some(level) = self.overdrive {
            let how = if level >= 0.99 {
                "Sounds hit full scale and are clipped.".to_string()
            } else {
                format!("Sounds are cut off at about {:.0} % (a limiter or automatic gain).", level * 100.0)
            };
            ui.colored_label(
                Color32::from_rgb(240, 120, 40),
                format!(
                    "Microphone overdriven. {how} The trigger sound can't be told apart well. \
                     Lower the microphone level, or switch off \"Audio enhancements\" / automatic gain \
                     in the Windows sound settings (Microphone → Properties)."
                ),
            );
        }

        let mut thr = self.threshold.get();
        let thr_changed = ui
            .add(egui::Slider::new(&mut thr, 0.002..=1.0).logarithmic(true).text("shot threshold"))
            .on_hover_text("White line in the meter. Set it just above the level you see while holding still.")
            .changed();
        let mut hp = self.threshold.highpass();
        let hp_changed = ui
            .checkbox(&mut hp, "Quiet trigger filter")
            .on_hover_text("High-pass filter: ignores hum, fans and voices so the faint click of an electronic trigger stands out. Then lower the threshold.")
            .changed();
        if hp_changed {
            self.threshold.set_highpass(hp);
            self.save_settings();
        }
        self.shot_rules_section(ui);
        ui.separator();
        self.trigger_sound_section(ui);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Shot key");
            let text = if self.learning_key {
                "press a key… (Esc: cancel)".to_string()
            } else {
                self.settings.shot_key.clone().unwrap_or_else(|| "none".into())
            };
            if ui
                .button(text)
                .on_hover_text("A key that registers a shot, e.g. a USB foot switch or presenter remote (they send a key). Click, then press the key.")
                .clicked()
            {
                self.learning_key = true;
            }
            if self.settings.shot_key.is_some() && ui.small_button("✖").on_hover_text("No shot key").clicked() {
                self.settings.shot_key = None;
                self.save_settings();
            }
        });
        let mut latency_ms = self.live.config.video_latency * 1000.0;
        let lat_changed = ui.add(egui::Slider::new(&mut latency_ms, 0.0..=300.0).text("video latency ms")).changed();
        if thr_changed || lat_changed {
            self.threshold.set(thr);
            self.live.config.video_latency = latency_ms / 1000.0;
            self.save_settings();
        }

        ui.checkbox(&mut self.show_preview, "Camera preview");
        if self.show_preview {
            self.preview(ui);
        }
    }

    // ----- profiles ------------------------------------------------------

    /// Loads profile `name` (or keeps the current calibration without a
    /// profile for `None`). A different profile starts a new session, so
    /// shots of two guns are never mixed.
    fn switch_profile(&mut self, name: Option<String>) {
        self.profile_edit = None;
        let Some(name) = name else {
            self.settings.active_profile = None;
            self.save_settings();
            return;
        };
        self.new_session();
        if !self.settings.load_profile(&name) {
            return;
        }
        self.live_profile = Some(name.clone());
        self.live.spec = TargetSpec::by_name(&self.settings.target).unwrap_or_default();
        self.live.offset = self.settings.offset;
        self.live.config.video_latency = self.settings.video_latency;
        self.threshold.set(self.settings.shot_threshold);
        self.threshold.set_highpass(self.settings.mic_highpass);
        self.mark_filter = MarkFilter::new(self.settings.mark_size);
        self.calib_undo = None;
        self.teach = None;
        self.apply_sound();
        self.save_settings();
        self.log(format!("Profile \"{name}\" loaded"));
    }

    fn profile_section(&mut self, ui: &mut egui::Ui) {
        let can_switch = self.review.is_none() && self.calibration.is_none();
        let current = self.settings.active_profile.clone();
        let mut pick = None;
        ui.horizontal(|ui| {
            ui.label("Profile");
            ui.add_enabled_ui(can_switch, |ui| {
                egui::ComboBox::from_id_salt("profile")
                    .selected_text(current.clone().unwrap_or_else(|| "none".into()))
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(current.is_none(), "none").clicked() {
                            pick = Some(None);
                        }
                        for p in &self.settings.profiles {
                            if ui.selectable_label(current.as_deref() == Some(p.name.as_str()), &p.name).clicked() {
                                pick = Some(Some(p.name.clone()));
                            }
                        }
                    })
                    .response
                    .on_hover_text("One calibration per gun or position: target, aim point, zero, video latency and shot detection. Switching starts a new session.");
            });
        });
        if let Some(p) = pick.filter(|p| *p != current) {
            self.switch_profile(p);
        }
        match self.settings.active() {
            Some(p) => {
                let when = if p.calibrated_unix == 0 { "unknown".to_string() } else { format_time(p.calibrated_unix) };
                ui.small(format!("{} · calibrated {when} · changes are saved in the profile", p.target));
            }
            None => {
                ui.small("No profile. Save the calibration as a profile to keep one per gun.");
            }
        }

        let mut action = None;
        let renaming = match &self.profile_edit {
            Some(ProfileEdit::Rename { old, .. }) => Some(old.clone()),
            _ => None,
        };
        match &mut self.profile_edit {
            Some(ProfileEdit::New(name) | ProfileEdit::Rename { name, .. }) => {
                ui.horizontal(|ui| {
                    let edit = ui.add(egui::TextEdit::singleline(name).id(profile_name_id()).hint_text("e.g. LG club").desired_width(160.0));
                    let ok = !name.trim().is_empty();
                    let enter = (edit.has_focus() || edit.lost_focus()) && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.add_enabled(ok, egui::Button::new("OK")).clicked() || (ok && enter) {
                        action = Some(true);
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        action = Some(false);
                    }
                });
                let trimmed = name.trim();
                if renaming.as_deref() != Some(trimmed) && self.settings.profile(trimmed).is_some() {
                    ui.colored_label(Color32::from_rgb(240, 200, 40), "A profile with this name exists and will be replaced.");
                }
            }
            Some(ProfileEdit::ConfirmDelete(name)) => {
                let name = name.clone();
                ui.horizontal(|ui| {
                    ui.label(format!("Delete profile \"{name}\"?"));
                    if ui.button("Delete").clicked() {
                        action = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        action = Some(false);
                    }
                });
            }
            None => {
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(can_switch, |ui| {
                        if ui.button("Save as new profile").on_hover_text("Saves the current calibration under a new name").clicked() {
                            self.profile_edit = Some(ProfileEdit::New(String::new()));
                            ui.memory_mut(|m| m.request_focus(profile_name_id()));
                        }
                    });
                    if let Some(name) = current.clone() {
                        if ui.button("Rename").clicked() {
                            self.profile_edit = Some(ProfileEdit::Rename { old: name.clone(), name: name.clone() });
                            ui.memory_mut(|m| m.request_focus(profile_name_id()));
                        }
                        if ui.button("Delete").on_hover_text("Removes the saved profile; the current calibration stays").clicked() {
                            self.profile_edit = Some(ProfileEdit::ConfirmDelete(name));
                        }
                    }
                });
            }
        }
        match (action, self.profile_edit.take()) {
            (Some(true), Some(ProfileEdit::New(name))) => {
                let name = name.trim().to_string();
                // Save the live values first so the profile gets them.
                self.save_settings();
                // Shots taken under another profile stay in their own session.
                if self.live_profile.is_some() && self.live_profile.as_deref() != Some(name.as_str()) && !self.live.shots().is_empty() {
                    self.new_session();
                }
                self.settings.save_profile(&name, unix_now());
                self.live_profile = Some(name.clone());
                self.save_settings();
                self.save_live();
                self.log(format!("Profile \"{name}\" saved"));
            }
            (Some(true), Some(ProfileEdit::Rename { old, name })) => {
                let name = name.trim().to_string();
                if name != old {
                    self.settings.delete_profile(&name);
                    self.settings.rename_profile(&old, &name);
                    if self.live_profile.as_deref() == Some(old.as_str()) {
                        self.live_profile = Some(name.clone());
                    }
                    self.settings.active_profile = Some(name);
                    self.save_settings();
                    self.save_live();
                }
            }
            (Some(true), Some(ProfileEdit::ConfirmDelete(name))) => {
                self.settings.delete_profile(&name);
                self.save_settings();
                self.save_live();
            }
            (Some(false), _) => {}
            (None, edit) => self.profile_edit = edit,
            (Some(true), None) => {}
        }
    }

    fn target_section(&mut self, ui: &mut egui::Ui) {
        self.profile_section(ui);
        ui.separator();
        let mut spec = self.live.spec.clone();
        ui.add_enabled_ui(self.review.is_none(), |ui| {
            egui::ComboBox::from_id_salt("target").selected_text(spec.name).show_ui(ui, |ui| {
                for s in TargetSpec::ALL {
                    let name = s.name;
                    ui.selectable_value(&mut spec, s, name);
                }
            });
        });
        if spec != self.live.spec {
            // Shots are stored in mm of the old target; keep them apart.
            self.new_session();
            self.live.spec = spec;
            self.save_settings();
        }
        ui.add(egui::Slider::new(&mut self.zoom, 1.0..=8.0).text("zoom"));

        let live = self.review.is_none();
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(live, |ui| {
                if ui.button("Centre group").on_hover_text("Calibrate: move the mean of the last 5 shots to the centre").clicked() {
                    self.confirm = Some(Confirm::CentreGroup);
                }
                if ui.button("Reset calibration").on_hover_text("Sets the zero offset to 0").clicked() {
                    self.confirm = Some(Confirm::ResetZero);
                }
            });
        });
        self.confirm_row(ui, &[Confirm::CentreGroup, Confirm::ResetZero]);
        let o = self.view().offset;
        ui.label(format!("Calibration offset: {:+.1}, {:+.1} mm", o[0], o[1]));
        if self.review.is_none() {
            if let Some(u) = &self.calib_undo {
                let what = u.what;
                if ui.button(format!("↶ Undo {what}")).on_hover_text("Restores the aim point and zero from before this change").clicked() {
                    self.undo_calibration();
                }
            }
        }

        ui.separator();
        self.aim_point_section(ui);
    }

    fn aim_point_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Aim point in the camera image");
        ui.small("Where the target centre appears in the camera image while your sights are on the centre (green cross in the preview).");
        if let Some(c) = &self.calibration {
            let done = c.usable();
            ui.colored_label(
                Color32::from_rgb(240, 200, 40),
                format!("Calibration shot {} of {}: aim at the centre with your sights and release.", done + 1, c.wanted),
            );
            if ui.button("Cancel calibration").clicked() {
                self.calibration = None;
                self.settings.aim_point = self.aim_before_calibration;
            }
        } else if self.check.is_none() {
            ui.horizontal(|ui| {
                ui.add_enabled_ui(self.review.is_none(), |ui| {
                    if ui
                        .button("Calibration shots")
                        .on_hover_text("Aim at the centre with your sights and release; the program puts the aim point where it sees the target at each shot. These shots are not scored.")
                        .clicked()
                    {
                        self.confirm = Some(Confirm::CalibrationShots);
                    }
                });
                ui.add(egui::DragValue::new(&mut self.settings.calibration_shots).range(1..=10).suffix(" shots"));
            });
            self.confirm_row(ui, &[Confirm::CalibrationShots]);
            ui.add_enabled_ui(self.review.is_none(), |ui| {
                if ui
                    .button("Check calibration")
                    .on_hover_text("Shoot a few shots aimed at the centre; shows whether the calibration still fits. Changes nothing unless you choose to correct.")
                    .clicked()
                {
                    self.start_check();
                }
            });
        }
        self.check_section(ui);

        let mut p = self.settings.aim_point.map(|v| v * 100.0);
        let [w, h] = self.frame_size.map(|v| v.max(1) as f64);
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("X");
            changed |= ui.add(egui::DragValue::new(&mut p[0]).range(0.0..=100.0).speed(0.05).max_decimals(2).suffix(" %")).changed();
            ui.label("Y");
            changed |= ui.add(egui::DragValue::new(&mut p[1]).range(0.0..=100.0).speed(0.05).max_decimals(2).suffix(" %")).changed();
        });
        ui.horizontal(|ui| {
            // One camera pixel per click.
            let (sx, sy) = (100.0 / w, 100.0 / h);
            for (label, d) in [("⬅", [-sx, 0.0]), ("➡", [sx, 0.0]), ("⬆", [0.0, -sy]), ("⬇", [0.0, sy])] {
                if ui.button(label).on_hover_text("Move by one camera pixel").clicked() {
                    p = [p[0] + d[0], p[1] + d[1]];
                    changed = true;
                }
            }
            if ui.button("Image centre").clicked() {
                p = [50.0, 50.0];
                changed = true;
            }
        });
        if changed {
            self.settings.aim_point = p.map(|v| v.clamp(0.0, 100.0) / 100.0);
            self.save_settings();
        }
        if self.frame_size[0] > 0 {
            let a = self.settings.aim_point;
            ui.small(format!("= pixel {:.1}, {:.1} of {}×{}. Click into the preview to place it.", a[0] * w, a[1] * h, w, h));
        }
    }

    fn shots_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let can_replay = self.selected_shot().is_some_and(|s| !s.trace.is_empty());
            let label = if self.replay.is_some() { "⏹ Stop" } else { "▶ Replay" };
            if ui.add_enabled(can_replay, egui::Button::new(label)).on_hover_text("Space").clicked() {
                if self.replay.is_some() {
                    self.replay = None;
                } else {
                    self.start_replay();
                }
            }
            let overview = if self.overview { "Close overview" } else { "Overview" };
            if ui.button(overview).on_hover_text("All shots of the session on the target, with series totals and group statistics").clicked() {
                self.overview = !self.overview;
            }
            if ui.button("Export CSV").clicked() {
                self.export_csv();
            }
            if self.review.is_none() && ui.button("New session").on_hover_text("Saves this session and starts an empty one").clicked() {
                self.new_session();
            }
        });
        let mut changed = false;
        changed |= ui
            .add(egui::Slider::new(&mut self.settings.replay_speed, 0.1..=2.0).logarithmic(true).max_decimals(2).suffix("×").text("replay speed"))
            .on_hover_text("1× = real time; 0.5× = half speed")
            .changed();
        ui.horizontal(|ui| {
            changed |= ui
                .checkbox(&mut self.settings.auto_replay, "Auto replay")
                .on_hover_text("Replays every shot automatically, so you can analyse it right after the shot. Space stops it.")
                .changed();
            ui.add_enabled_ui(self.settings.auto_replay, |ui| {
                ui.label("start");
                changed |= ui
                    .add(egui::DragValue::new(&mut self.settings.auto_replay_delay).range(0.0..=30.0).speed(0.1).max_decimals(1).suffix(" s"))
                    .changed();
                ui.label("after the shot");
            });
        });
        ui.horizontal(|ui| {
            ui.label("Clear the target after");
            changed |= ui
                .add(egui::DragValue::new(&mut self.settings.series_size).range(0..=60).suffix(" shots"))
                .on_hover_text("Shows only the current series on the target (it is cleared when the next series starts). 0: show all shots. Nothing is deleted; Overview shows everything.")
                .changed();
        });
        changed |= self.trace_settings(ui);
        if changed {
            self.save_settings();
        }
        ui.small("← → select shot, Space replay");
        self.shot_table(ui);
    }

    /// Trace lengths; returns whether one changed (already applied to the live session).
    fn trace_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        let st = &mut self.settings;
        ui.horizontal(|ui| {
            ui.label("Trace: before the shot");
            changed |= ui
                .add(egui::DragValue::new(&mut st.trace_before).range(MIN_TRACE..=MAX_TRACE_SECONDS - st.trace_after).speed(0.1).max_decimals(1).suffix(" s"))
                .on_hover_text("Aim trace stored with each shot, before the shot. Before + after: at most 20 s.")
                .changed();
            ui.label("after");
            changed |= ui
                .add(egui::DragValue::new(&mut st.trace_after).range(TRACE_AFTER_RANGE).speed(0.05).max_decimals(1).suffix(" s"))
                .on_hover_text("Follow-through stored after the shot (red in the trace).")
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("Live trace while aiming");
            changed |= ui
                .add(egui::DragValue::new(&mut st.live_trace).range(MIN_TRACE..=MAX_TRACE_SECONDS).speed(0.1).max_decimals(1).suffix(" s"))
                .changed();
        });
        if changed {
            st.clamp_traces();
            let c = st.session_config();
            self.live.config.pre_shot = c.pre_shot;
            self.live.config.follow_through = c.follow_through;
            self.live.config.history = c.history;
        }
        changed
    }

    fn shot_table(&mut self, ui: &mut egui::Ui) {
        let session = self.view();
        let shots = session.shots();
        if shots.is_empty() {
            ui.label("No shots yet.");
            return;
        }
        let rows: Vec<(usize, usize, Option<_>)> = shots.iter().enumerate().map(|(i, s)| (i, s.number, session.metrics(s))).collect();
        let size = self.settings.series_size;
        let all = series::group_stats(session, 0..shots.len());
        let per_series = if size > 0 { series::series_stats(session, size) } else { Vec::new() };
        ui.label(format!("{} shots, total {:.1} ({} rings)", rows.len(), all.total, all.ring_total));
        let mut clicked = None;
        egui::ScrollArea::vertical().id_salt("shot_table").max_height(240.0).show(ui, |ui| {
            egui::Grid::new("shots").striped(true).show(ui, |ui| {
                for h in ["#", "score", "in 10 (1 s)", "speed 1 s", "speed 250 ms"] {
                    ui.strong(h);
                }
                ui.end_row();
                for (i, number, m) in rows.iter().rev() {
                    // Series heading above the newest shot of each series.
                    if size > 0 && (i + 1 == rows.len() || (i + 1) % size == 0) {
                        let k = series::series_of(*i, size);
                        let g = &per_series[k];
                        ui.strong(format!("Series {}", k + 1));
                        ui.strong(format!("{:.1}", g.total));
                        ui.label(format!("{} rings", g.ring_total));
                        ui.label(if g.shots == 1 { "1 shot".to_string() } else { format!("{} shots", g.shots) });
                        ui.label("");
                        ui.end_row();
                    }
                    if ui.selectable_label(self.selected == Some(*i), number.to_string()).clicked() {
                        clicked = Some(*i);
                    }
                    match m {
                        Some(m) => {
                            ui.label(format!("{:.1}", m.score));
                            ui.label(format!("{:.0} %", m.in10_1s * 100.0));
                            ui.label(format!("{:.1} mm/s", m.speed_1s));
                            ui.label(format!("{:.1} mm/s", m.speed_250ms));
                        }
                        None => {
                            ui.label("no trace");
                            for _ in 0..3 {
                                ui.label("");
                            }
                        }
                    }
                    ui.end_row();
                }
            });
        });
        if clicked.is_some() {
            self.selected = clicked;
            self.replay = None;
        }
    }

    fn saved_section(&mut self, ui: &mut egui::Ui) {
        if ui.small_button("Refresh").clicked() {
            self.saved = storage::list_sessions(&self.sessions_dir);
        }
        if self.saved.is_empty() {
            ui.label("No saved sessions yet. Sessions are saved automatically after every shot.");
        }
        let mut open = None;
        egui::ScrollArea::vertical().id_salt("saved").max_height(220.0).show(ui, |ui| {
            egui::Grid::new("saved_grid").striped(true).show(ui, |ui| {
                for s in &self.saved {
                    let is_live = s.started_unix == self.live_started;
                    ui.label(format_time(s.started_unix));
                    ui.label(&s.target);
                    ui.label(s.profile.as_deref().unwrap_or(""));
                    ui.label(format!("{} shots", s.shots));
                    ui.label(format!("{:.1}", s.total));
                    if is_live {
                        ui.label("(live)");
                    } else if ui.small_button("Open").clicked() {
                        open = Some(s.clone());
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(s) = open {
            self.open_saved(&s);
        }
        ui.small(format!("Stored in {}", self.sessions_dir.display()));
    }

    fn graphics_section(&mut self, ui: &mut egui::Ui) {
        ui.label(format!("In use: {}", self.graphics.label()));
        let current = Graphics::from_name(&self.settings.renderer);
        let text = current.map_or("Automatic", Graphics::label);
        let mut choice = current;
        egui::ComboBox::from_id_salt("graphics").selected_text(text).width(220.0).show_ui(ui, |ui| {
            ui.selectable_value(&mut choice, None, "Automatic");
            for g in Graphics::ALL {
                ui.selectable_value(&mut choice, Some(g), g.label());
            }
        });
        if choice != current {
            self.settings.renderer = choice.map_or("auto", Graphics::name).to_string();
            self.save_settings();
        }
        ui.small(
            "Takes effect at the next start. Use OpenGL or Software if the window stays black, flickers or the program does \
             not start on an older laptop whose graphics driver cannot be updated. If a mode fails, the next one is used automatically.",
        );
    }

    /// Session statistics next to the target in overview mode.
    fn overview_panel(&self, ui: &mut egui::Ui) {
        let session = self.view();
        let n = session.shots().len();
        let started = self.review.as_ref().map_or(self.live_started, |r| r.started_unix);
        let profile = self.review.as_ref().map_or(self.live_profile.as_deref(), |r| r.profile.as_deref());
        ui.heading("Overview");
        let profile = profile.map_or_else(String::new, |p| format!(" · {p}"));
        ui.label(format!("{} · {}{profile}", format_time(started), session.spec.name));
        ui.separator();
        if n == 0 {
            ui.label("No shots yet.");
            return;
        }
        let all = series::group_stats(session, 0..n);
        egui::Grid::new("overview_totals").num_columns(2).show(ui, |ui| {
            let row = |ui: &mut egui::Ui, k: &str, v: String| {
                ui.label(k);
                ui.strong(v);
                ui.end_row();
            };
            row(ui, "Shots", format!("{} ({} scored)", all.shots, all.scored));
            row(ui, "Total", format!("{:.1}", all.total));
            row(ui, "Rings", all.ring_total.to_string());
            if let Some(a) = all.average() {
                row(ui, "Average", format!("{a:.2}"));
            }
            if let Some((num, sc)) = all.best {
                row(ui, "Best shot", format!("#{num}  {sc:.1}"));
            }
            if let Some((num, sc)) = all.worst {
                row(ui, "Worst shot", format!("#{num}  {sc:.1}"));
            }
            if let Some(c) = all.centre {
                row(ui, "Group centre", series::describe_offset(c));
            }
            row(ui, "Group size", format!("{:.1} mm (centre to centre)", all.extreme_spread));
            row(ui, "Mean radius", format!("{:.1} mm", all.mean_radius));
        });

        // Distribution of whole rings, 10 first.
        let mut counts = [0usize; 11];
        for m in session.shots().iter().filter_map(|s| session.metrics(s)) {
            counts[(m.score.floor() as usize).min(10)] += 1;
        }
        ui.separator();
        ui.strong("Rings");
        ui.horizontal_wrapped(|ui| {
            for ring in (0..=10).rev().filter(|r| counts[*r] > 0) {
                ui.label(format!("{ring}: {}×", counts[ring]));
            }
        });

        let size = self.settings.series_size;
        if size > 0 {
            ui.separator();
            ui.strong(format!("Series of {size}"));
            egui::Grid::new("overview_series").striped(true).show(ui, |ui| {
                for h in ["", "rings", "total", "avg", "group"] {
                    ui.strong(h);
                }
                ui.end_row();
                for (k, g) in series::series_stats(session, size).iter().enumerate() {
                    series_row(ui, k, g, size);
                }
            });
        }
    }

    fn export_csv(&mut self) {
        let started = self.review.as_ref().map_or(self.live_started, |r| r.started_unix);
        let stamp = chrono::DateTime::from_timestamp(started as i64, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y%m%d-%H%M").to_string())
            .unwrap_or_else(|| started.to_string());
        let path = self.export_dir.join(format!("wayofaiming-{stamp}.csv"));
        let msg = match std::fs::write(&path, self.view().shots_csv()) {
            Ok(()) => format!("Saved {}", path.display()),
            Err(e) => format!("Saving {} failed: {e}", path.display()),
        };
        self.log(msg);
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        let Some(tex) = &self.preview else {
            ui.label("No camera image yet.");
            return;
        };
        let [w, h] = self.preview_size;
        let width = ui.available_width().min(640.0);
        let size = Vec2::new(width, width * h as f32 / w.max(1) as f32);
        let (resp, painter) = ui.allocate_painter(size, Sense::click());
        let rect = resp.rect;
        painter.image(tex.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        let scale = rect.width() / w.max(1) as f32;
        let at = |f: [f64; 2]| rect.min + Vec2::new(f[0] as f32 * rect.width(), f[1] as f32 * rect.height());
        if let Some(m) = self.last_mark {
            let mc = rect.min + Vec2::new(m.center[0] as f32, m.center[1] as f32) * scale;
            painter.circle_stroke(mc, m.radius as f32 * scale, Stroke::new(2.0, Color32::from_rgb(255, 160, 0)));
            painter.circle_filled(mc, 2.5, Color32::from_rgb(255, 160, 0));
        }
        // Calibration shots so far.
        if let Some(c) = &self.calibration {
            for p in c.points().flatten() {
                painter.circle_stroke(at(p), 4.0, Stroke::new(1.5, Color32::from_rgb(240, 200, 40)));
            }
        }
        // Crosshair at the aim point (where the target centre should be).
        let c = at(self.settings.aim_point);
        let green = Stroke::new(1.5, Color32::from_rgb(40, 230, 90));
        let faint = Stroke::new(0.5, green.color.gamma_multiply(0.5));
        painter.line_segment([Pos2::new(rect.left(), c.y), Pos2::new(rect.right(), c.y)], faint);
        painter.line_segment([Pos2::new(c.x, rect.top()), Pos2::new(c.x, rect.bottom())], faint);
        painter.line_segment([c - Vec2::X * 12.0, c + Vec2::X * 12.0], green);
        painter.line_segment([c - Vec2::Y * 12.0, c + Vec2::Y * 12.0], green);
        if let Some(pos) = resp.clicked().then(|| resp.interact_pointer_pos()).flatten() {
            let f = (pos - rect.min) / rect.size();
            self.remember_calibration("aim point click");
            self.settings.aim_point = [f64::from(f.x.clamp(0.0, 1.0)), f64::from(f.y.clamp(0.0, 1.0))];
            self.save_settings();
        }
        resp.on_hover_text("Click to place the aim point (green cross). Orange: detected target.");
    }

    // ----- target view ---------------------------------------------------

    fn target_view(&self, ui: &mut egui::Ui, replay_t: Option<f64>) {
        let session = self.view();
        let side = ui.available_width().min(ui.available_height());
        let (resp, painter) = ui.allocate_painter(Vec2::splat(side), Sense::hover());
        let rect = resp.rect;
        let spec = &session.spec;
        let centre = rect.center();
        let px_per_mm = (side / 2.0) / (spec.ring_radius(1) as f32 * 1.05) * self.zoom;
        let to_screen = |p: [f64; 2]| Pos2::new(centre.x + p[0] as f32 * px_per_mm, centre.y - p[1] as f32 * px_per_mm);
        let painter = painter.with_clip_rect(rect);

        // Target face.
        painter.rect_filled(rect, 0.0, Color32::from_rgb(242, 238, 228));
        painter.circle_filled(centre, spec.black_radius as f32 * px_per_mm, Color32::from_gray(25));
        for n in 1..=10u8 {
            let r = spec.ring_radius(n) as f32 * px_per_mm;
            let col = if n >= spec.first_ring_in_black { Color32::from_gray(230) } else { Color32::from_gray(40) };
            if n == 10 && spec.ring10_radius < 0.5 {
                painter.circle_filled(centre, r.max(1.5), col);
            } else {
                painter.circle_stroke(centre, r, Stroke::new(1.0, col));
            }
        }

        // Shots on the target: the series of the selected (or last) shot, or
        // all of them in the overview. Nothing is deleted, only hidden.
        let n = session.shots().len();
        let size = self.settings.series_size;
        let visible = if self.overview || n == 0 {
            0..n
        } else {
            series::series_range(series::series_of(self.selected.unwrap_or(n - 1).min(n - 1), size), size, n)
        };

        // Shot holes. While replaying, the replayed shot appears at its moment.
        for (i, shot) in session.shots().iter().enumerate() {
            let selected = self.selected == Some(i);
            if !visible.contains(&i) || (selected && replay_t.is_some_and(|t| t < shot.t)) {
                continue;
            }
            let Some(m) = session.metrics(shot) else { continue };
            let p = to_screen(m.pos);
            let r = (spec.calibre as f32 / 2.0) * px_per_mm;
            let base = if self.overview && size > 0 {
                SERIES_COLOURS[series::series_of(i, size) % SERIES_COLOURS.len()]
            } else {
                Color32::from_rgb(80, 120, 220)
            };
            let fill = if selected { Color32::from_rgba_unmultiplied(220, 40, 40, 200) } else { base.gamma_multiply(0.7) };
            painter.circle_filled(p, r, fill);
            painter.circle_stroke(p, r, Stroke::new(1.0, Color32::WHITE));
            painter.text(p, egui::Align2::CENTER_CENTER, shot.number.to_string(), egui::FontId::proportional(r.clamp(8.0, 16.0)), Color32::WHITE);
        }

        // Selected shot trace on top (cut at the replay time while replaying).
        if let Some(shot) = self.selected_shot() {
            let until = replay_t.unwrap_or(f64::INFINITY);
            let trace: Vec<AimSample> = shot.trace.iter().filter(|s| s.t <= until).map(|s| session.calibrated(*s)).collect();
            let before = shot.t - shot.trace.first().map_or(shot.t, |s| s.t);
            draw_polyline(&painter, &trace, &to_screen, |t| shot_colour(t - shot.t).gamma_multiply(fade(shot.t - t, 1.0, before)));
            if replay_t.is_some() {
                if let Some(p) = trace.iter().rev().find_map(|s| s.pos) {
                    painter.circle_stroke(to_screen(p), 7.0, Stroke::new(2.5, Color32::WHITE));
                }
            }
        }

        // Live aim.
        if self.review.is_none() && replay_t.is_none() {
            let len = self.settings.live_trace;
            let live: Vec<AimSample> = self.live.live_trace(len).collect();
            let now = live.last().map_or(0.0, |s| s.t);
            // Older parts of a long live trace fade out.
            draw_polyline(&painter, &live, &to_screen, |t| Color32::from_rgb(40, 200, 90).gamma_multiply(fade(now - t, 1.0, len)));
            if let Some(p) = live.last().and_then(|s| s.pos) {
                painter.circle_stroke(to_screen(p), 6.0, Stroke::new(2.0, Color32::from_rgb(40, 200, 90)));
            }
        }

        if let Some(shot) = self.selected_shot() {
            let mut text = match session.metrics(shot) {
                Some(m) => format!(
                    "#{}  {:.1}   in 10: {:.0} %   speed 1 s: {:.1} mm/s   250 ms: {:.1} mm/s   spread: {:.2} mm",
                    shot.number, m.score, m.in10_1s * 100.0, m.speed_1s, m.speed_250ms, m.spread_1s
                ),
                None => format!("#{}  no aim trace at the shot", shot.number),
            };
            if let Some(t) = replay_t {
                text.push_str(&format!("\nreplay {:+.2} s", t - shot.t));
            } else if let Some((_, due)) = self.auto_replay_due {
                text.push_str(&format!("\nauto replay in {:.1} s", (due - clock::now()).max(0.0)));
            }
            let galley = painter.layout_no_wrap(text, egui::FontId::monospace(14.0), Color32::WHITE);
            let pos = rect.left_top() + Vec2::new(8.0, 8.0);
            painter.rect_filled(Rect::from_min_size(pos, galley.size()).expand(6.0), 4.0, Color32::from_black_alpha(200));
            painter.galley(pos, galley, Color32::WHITE);
        }

        // Which shots are shown, bottom left.
        if n > 0 {
            let g = series::group_stats(session, visible.clone());
            let what = if self.overview {
                "All shots".to_string()
            } else if size > 0 {
                format!("Series {}", series::series_of(visible.start, size) + 1)
            } else {
                "All shots".to_string()
            };
            let text = format!("{what}: shots {}–{}   {:.1} ({} rings)", visible.start + 1, visible.end, g.total, g.ring_total);
            let galley = painter.layout_no_wrap(text, egui::FontId::monospace(14.0), Color32::WHITE);
            let pos = rect.left_bottom() + Vec2::new(8.0, -8.0 - galley.size().y);
            painter.rect_filled(Rect::from_min_size(pos, galley.size()).expand(6.0), 4.0, Color32::from_black_alpha(200));
            painter.galley(pos, galley, Color32::WHITE);
        }
    }
}

fn series_row(ui: &mut egui::Ui, k: usize, g: &GroupStats, size: usize) {
    let colour = SERIES_COLOURS[k % SERIES_COLOURS.len()];
    ui.colored_label(colour, format!("● {}", k + 1));
    ui.label(g.ring_total.to_string());
    ui.strong(format!("{:.1}", g.total));
    ui.label(g.average().map_or_else(String::new, |a| format!("{a:.2}")));
    ui.label(format!("{:.1} mm", g.extreme_spread));
    if g.shots < size {
        ui.small(format!("({} of {size})", g.shots));
    }
    ui.end_row();
}

/// Id of the profile name field, so it can get the keyboard focus when it opens.
fn profile_name_id() -> egui::Id {
    egui::Id::unique("profile_name")
}

/// Meter position (0..1) of a level on a -60..0 dB scale.
fn level_fraction(level: f32) -> f32 {
    ((20.0 * level.max(1e-6).log10() + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Opacity of a trace segment `age` seconds old: full for the last `full`
/// seconds, then fading to 0.3 at `oldest`, so long traces stay readable.
fn fade(age: f64, full: f64, oldest: f64) -> f32 {
    if age <= full || oldest <= full {
        1.0
    } else {
        (1.0 - 0.7 * ((age - full) / (oldest - full)).min(1.0)) as f32
    }
}

/// Trace colour by time relative to the shot.
fn shot_colour(dt: f64) -> Color32 {
    if dt > 0.0 {
        Color32::from_rgb(220, 50, 50) // follow-through
    } else if dt > -0.2 {
        Color32::from_rgb(60, 120, 240) // last 0.2 s
    } else if dt > -1.0 {
        Color32::from_rgb(240, 200, 40) // last second
    } else {
        Color32::from_rgb(60, 170, 80) // earlier
    }
}

fn draw_polyline(painter: &egui::Painter, trace: &[AimSample], to_screen: &dyn Fn([f64; 2]) -> Pos2, colour: impl Fn(f64) -> Color32) {
    for w in trace.windows(2) {
        if let (Some(a), Some(b)) = (w[0].pos, w[1].pos) {
            painter.line_segment([to_screen(a), to_screen(b)], Stroke::new(2.0, colour(w[1].t)));
        }
    }
}

#[derive(Default)]
struct FpsCounter {
    window_start: f64,
    frames: u32,
    fps: f64,
}

impl FpsCounter {
    fn tick(&mut self, t: f64) {
        self.frames += 1;
        if t - self.window_start >= 1.0 {
            self.fps = f64::from(self.frames) / (t - self.window_start);
            self.window_start = t;
            self.frames = 0;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_events();
        self.handle_keys(&ctx);
        self.poll_auto_replay();
        let replay_t = self.replay_time();
        egui::Panel::left("side").default_size(380.0).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.side_panel(ui));
        });
        egui::CentralPanel::default().show(ui, |ui| {
            if self.overview {
                egui::Panel::right("overview").default_size(330.0).show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.overview_panel(ui));
                });
            }
            self.target_view(ui, replay_t);
        });

        // The graphics backend works once it has drawn a few frames.
        self.frames_drawn += 1;
        if self.frames_drawn >= GRAPHICS_OK_FRAMES {
            if let Some(m) = self.graphics_marker.take() {
                m.clear();
                graphics::mark_working();
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_live();
        self.save_settings();
    }
}
