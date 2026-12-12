//! Choice of graphics backend, with fallbacks for old graphics drivers.
//!
//! - DirectX 12 / Vulkan (wgpu): fastest, needs a reasonably recent driver.
//! - OpenGL (glow): works with most older Intel/AMD/NVIDIA drivers.
//! - Software (wgpu on Microsoft's WARP rasterizer): needs no graphics
//!   driver at all, slower but fine for this program.
//!
//! "auto" tries them in this order. A backend that fails to start returns
//! an error and the next one is tried in the same process. A backend that
//! panics or crashes the process leaves its name in a marker file; the
//! program then starts again (winit allows only one event loop per process
//! after a panic) and the new process tries that backend last.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use eframe::egui_wgpu::{self, WgpuSetup, WgpuSetupCreateNew};
use eframe::wgpu;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Graphics {
    DirectX,
    OpenGl,
    Software,
}

impl Graphics {
    pub const ALL: [Graphics; 3] = [Self::DirectX, Self::OpenGl, Self::Software];

    /// Name stored in the settings.
    pub fn name(self) -> &'static str {
        match self {
            Self::DirectX => "directx",
            Self::OpenGl => "opengl",
            Self::Software => "software",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DirectX => "DirectX 12 / Vulkan",
            Self::OpenGl => "OpenGL (older graphics)",
            Self::Software => "Software (no graphics driver)",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.name() == name)
    }

    /// Sets up `options` to use this backend.
    pub fn apply(self, options: &mut eframe::NativeOptions) {
        match self {
            Self::OpenGl => options.renderer = eframe::Renderer::Glow,
            Self::DirectX => {
                options.renderer = eframe::Renderer::Wgpu;
                options.wgpu_options.wgpu_setup = wgpu_setup(wgpu::Backends::PRIMARY, false);
            }
            Self::Software => {
                options.renderer = eframe::Renderer::Wgpu;
                options.wgpu_options.wgpu_setup = wgpu_setup(wgpu::Backends::DX12 | wgpu::Backends::VULKAN, true);
            }
        }
    }
}

fn wgpu_setup(backends: wgpu::Backends, software: bool) -> WgpuSetup {
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends = backends;
    if software {
        // WARP ("Microsoft Basic Render Driver") on Windows, llvmpipe/lavapipe elsewhere.
        let select: egui_wgpu::NativeAdapterSelectorMethod = Arc::new(|adapters, _surface| {
            adapters
                .iter()
                .find(|a| a.get_info().device_type == wgpu::DeviceType::Cpu)
                .cloned()
                .ok_or_else(|| "no software graphics adapter found".to_string())
        });
        setup.native_adapter_selector = Some(select);
    }
    WgpuSetup::CreateNew(setup)
}

/// Backends to try, in order, for a setting ("auto" or a backend name).
/// A chosen backend comes first and the others stay as fallbacks.
pub fn order(setting: &str) -> Vec<Graphics> {
    let mut order = Graphics::ALL.to_vec();
    if let Some(g) = Graphics::from_name(setting) {
        order.retain(|o| *o != g);
        order.insert(0, g);
    }
    order
}

static WORKING: AtomicBool = AtomicBool::new(false);

/// Called once the window has drawn a few frames: graphics work, and a
/// later panic is not a graphics problem.
pub fn mark_working() {
    WORKING.store(true, Ordering::Relaxed);
}

pub fn is_working() -> bool {
    WORKING.load(Ordering::Relaxed)
}

/// Lists the backends that crashed during starts that have not yet been
/// followed by a working one. Deleted once a backend works.
pub struct StartMarker {
    path: PathBuf,
}

impl StartMarker {
    pub fn new(data_dir: &Path) -> Self {
        Self { path: data_dir.join("graphics-starting.txt") }
    }

    /// Backends that crashed during earlier starts.
    pub fn crashed(&self) -> Vec<Graphics> {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let mut out: Vec<Graphics> = Vec::new();
        for g in text.lines().filter_map(|l| Graphics::from_name(l.trim())) {
            if !out.contains(&g) {
                out.push(g);
            }
        }
        out
    }

    pub fn set(&self, list: &[Graphics]) {
        if list.is_empty() {
            return self.clear();
        }
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text: Vec<&str> = list.iter().map(|g| g.name()).collect();
        let _ = std::fs::write(&self.path, text.join("\n"));
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The start order for this run: backends that crashed before go last.
pub fn start_order(setting: &str, crashed: &[Graphics]) -> Vec<Graphics> {
    let mut order = order(setting);
    order.retain(|g| !crashed.contains(g));
    order.extend_from_slice(crashed);
    order
}

/// Starts this program again with the same arguments.
pub fn relaunch() -> std::io::Result<()> {
    std::process::Command::new(std::env::current_exe()?).args(std::env::args_os().skip(1)).spawn().map(|_| ())
}

/// Shows a message box (the release build has no console).
pub fn show_error(text: &str) {
    eprintln!("{text}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (text, caption) = (wide(text), wide("wayofaiming"));
        // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the call.
        unsafe {
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_backend_first_others_as_fallback() {
        assert_eq!(order("auto"), Graphics::ALL.to_vec());
        assert_eq!(order("opengl"), vec![Graphics::OpenGl, Graphics::DirectX, Graphics::Software]);
        assert_eq!(order("nonsense"), Graphics::ALL.to_vec());
    }

    #[test]
    fn crashed_backend_goes_last() {
        assert_eq!(start_order("auto", &[Graphics::DirectX]), vec![Graphics::OpenGl, Graphics::Software, Graphics::DirectX]);
        assert_eq!(
            start_order("auto", &[Graphics::DirectX, Graphics::OpenGl]),
            vec![Graphics::Software, Graphics::DirectX, Graphics::OpenGl]
        );
        assert_eq!(start_order("software", &[])[0], Graphics::Software);
    }
}
