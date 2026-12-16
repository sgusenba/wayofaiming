//! wayofaiming: webcam-based shooting trainer.
//!
//! Threads:
//! - camera thread: frames -> aiming-mark detection -> aim point
//! - audio callback: microphone -> shot detection -> shot time
//! - UI thread: merges both into a session, draws it, saves it
//!
//! All timestamps use [`clock::now`] so audio and video can be aligned.

// No console window for the Windows release build.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod audio;
mod camera;
mod clock;
mod graphics;
mod ui;
mod update;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use wayofaiming_core::detect::MarkDetection;
use wayofaiming_core::storage;
use wayofaiming_core::target::TargetSpec;

/// Messages from the capture threads to the UI.
pub enum Event {
    /// Detected mark in a frame of `size` pixels; the UI turns it into an
    /// aim point using the calibrated aim point in the image.
    Frame { t: f64, size: [usize; 2], mark: Option<MarkDetection> },
    Preview { width: usize, height: usize, gray: Vec<u8> },
    /// A shot. `checked`: from the microphone, so it counts only if it
    /// passes the shot rules (on the target, time since the last shot).
    Shot { t: f64, checked: bool },
    /// A sound loud enough for the shot detector, cut out of the signal.
    Sound(Box<audio::SoundReport>),
    AudioLevel(f32),
    Status(String),
    Update(update::UpdateState),
}

#[derive(Clone, Copy, ValueEnum)]
enum Target {
    Rifle,
    Pistol,
}

/// All options except the capture format are remembered between runs and
/// can also be changed in the window.
#[derive(Parser)]
#[command(version, about = "Webcam-based shooting trainer")]
struct Args {
    /// Camera index (see --list-cameras).
    #[arg(long)]
    camera: Option<u32>,
    /// Requested capture width (use with --height and --fps).
    #[arg(long, requires_all = ["height", "fps"])]
    width: Option<u32>,
    #[arg(long, requires_all = ["width", "fps"])]
    height: Option<u32>,
    #[arg(long, requires_all = ["width", "height"])]
    fps: Option<u32>,
    /// Target type.
    #[arg(long, value_enum)]
    target: Option<Target>,
    /// Microphone name (or part of it) instead of the system default.
    #[arg(long)]
    mic: Option<String>,
    /// Shot detection level, 0..1 of full scale.
    #[arg(long)]
    threshold: Option<f32>,
    /// Delay from frame exposure to arrival in ms (aligns video with audio).
    #[arg(long)]
    video_latency: Option<f64>,
    /// Run with a synthetic camera and shots (no hardware needed).
    #[arg(long)]
    demo: bool,
    /// Graphics backend: auto, directx, opengl or software (for old
    /// graphics drivers). Remembered when given.
    #[arg(long)]
    graphics: Option<String>,
    /// Where sessions and settings are stored.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// List cameras and exit.
    #[arg(long)]
    list_cameras: bool,
    /// List microphones and exit.
    #[arg(long)]
    list_mics: bool,
}

/// The release build has no console; reattach to the one we were started
/// from (if any) so --help and --list-* still print.
fn attach_console() {
    #[cfg(windows)]
    // SAFETY: plain Win32 call without pointers; failure just means no console.
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}

fn main() -> Result<()> {
    attach_console();
    clock::init();
    update::cleanup_old_exe();
    let args = Args::parse();
    if args.list_cameras || args.list_mics {
        if args.list_cameras {
            println!("Cameras:");
            for (i, name) in camera::available() {
                println!("  {i}: {name}");
            }
        }
        if args.list_mics {
            println!("Microphones:");
            for name in audio::available() {
                println!("  {name}");
            }
        }
        return Ok(());
    }

    let data_dir = args
        .data_dir
        .or_else(|| dirs::data_dir().map(|d| d.join("wayofaiming")))
        .unwrap_or_else(|| PathBuf::from("wayofaiming-data"));
    let mut settings = storage::load_settings(&data_dir.join("settings.json"));
    if let Some(c) = args.camera {
        settings.camera = c;
    }
    if let Some(t) = args.target {
        settings.target = match t {
            Target::Rifle => TargetSpec::AIR_RIFLE_10M.name,
            Target::Pistol => TargetSpec::AIR_PISTOL_10M.name,
        }
        .to_string();
    }
    if args.mic.is_some() {
        settings.mic = args.mic;
    }
    if let Some(t) = args.threshold {
        settings.shot_threshold = t;
    }
    if let Some(ms) = args.video_latency {
        settings.video_latency = ms / 1000.0;
    }
    if let Some(g) = args.graphics {
        if g != "auto" && graphics::Graphics::from_name(&g).is_none() {
            anyhow::bail!("--graphics must be auto, directx, opengl or software");
        }
        settings.renderer = g;
    }

    // Try the graphics backends in turn until one starts (old graphics
    // drivers often fail with DirectX 12 / Vulkan).
    let marker = graphics::StartMarker::new(&data_dir);
    let crashed = marker.crashed();
    let order = graphics::start_order(&settings.renderer, &crashed);
    let mut failures: Vec<String> = crashed.iter().map(|c| format!("{}: closed the program at an earlier start", c.label())).collect();
    for (attempt, g) in order.iter().copied().enumerate() {
        let options = ui::AppOptions {
            data_dir: data_dir.clone(),
            demo: args.demo,
            camera_format: args.width.zip(args.height).zip(args.fps).map(|((w, h), f)| (w, h, f)),
            graphics: g,
            graphics_fallback: (attempt > 0 || !crashed.is_empty()).then(|| failures.join("; ")),
        };
        let settings = settings.clone();
        let mut native = eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default().with_inner_size([1250.0, 820.0]).with_title("wayofaiming"),
            ..Default::default()
        };
        g.apply(&mut native);
        // Recorded as crashed until the window works (the app then deletes the file).
        let mut starting = crashed.clone();
        if !starting.contains(&g) {
            starting.push(g);
        }
        marker.set(&starting);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eframe::run_native("wayofaiming", native, Box::new(move |cc| Ok(Box::new(ui::App::new(cc.egui_ctx.clone(), options, settings)))))
        }));
        match result {
            Ok(Ok(())) => {
                marker.clear();
                return Ok(());
            }
            Ok(Err(e)) => {
                marker.set(&crashed);
                failures.push(format!("{}: {e}", g.label()));
            }
            // A panic after the window worked is a bug elsewhere, not graphics.
            Err(panic) if graphics::is_working() => std::panic::resume_unwind(panic),
            Err(_) => {
                failures.push(format!("{}: crashed", g.label()));
                // No second window is possible in this process after a panic:
                // start again; the new process tries this backend last.
                if order.iter().any(|o| !starting.contains(o)) && graphics::relaunch().is_ok() {
                    return Ok(());
                }
                break;
            }
        }
    }
    // Nothing worked: the next start tries everything again.
    marker.clear();
    let text = format!(
        "wayofaiming could not start any graphics backend.\n\n{}\n\nPlease report this message.",
        failures.join("\n")
    );
    graphics::show_error(&text);
    anyhow::bail!(text)
}
