pub mod generic;
pub mod gnome;
pub mod hyprland;
pub mod kde;
pub mod niri;
pub mod sway;
pub mod x11;

use crate::config::Config;
use crate::engine::LayoutKeeperEngine;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WindowInfo {
    pub id: String,
    pub app_id: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentInfo {
    pub display_server: String,
    pub compositor: String,
    pub layout_tool: String,
}

#[allow(dead_code)]
pub trait CompositorBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn environment_info(&self) -> EnvironmentInfo;
    fn get_current_window(&mut self) -> Option<WindowInfo>;
    fn get_current_layout(&mut self) -> Option<String>;
    fn set_layout(&mut self, layout: &str) -> bool;
    fn get_available_layouts(&mut self) -> Vec<String>;
    fn start_event_loop(
        &mut self,
        engine: Arc<Mutex<LayoutKeeperEngine>>,
        stop_rx: std::sync::mpsc::Receiver<()>,
    );
}

/// Verify a Unix socket exists and is actively accepting connections (not a stale leftover).
pub fn is_live_unix_socket(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn find_newest_live_socket<F>(dir: &std::path::Path, predicate: F) -> Option<std::path::PathBuf>
where
    F: Fn(&str) -> bool,
{
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !predicate(&name) {
            continue;
        }
        let path = entry.path();
        if !is_live_unix_socket(&path) {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

pub fn auto_discover_runtime_env() {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
        let uid = unsafe { libc_getuid() };
        format!("/run/user/{uid}")
    });

    let runtime_path = std::path::Path::new(&runtime_dir);
    if runtime_path.exists() {
        // 1. Validate or auto-discover WAYLAND_DISPLAY
        let wayland_valid = std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|name| is_live_unix_socket(&runtime_path.join(&name)))
            .unwrap_or(false);
        if !wayland_valid {
            if let Some(sock) = find_newest_live_socket(runtime_path, |name| {
                name.starts_with("wayland-") && !name.ends_with(".lock")
            }) {
                if let Some(name) = sock.file_name().and_then(|n| n.to_str()) {
                    std::env::set_var("WAYLAND_DISPLAY", name);
                }
            } else {
                std::env::remove_var("WAYLAND_DISPLAY");
            }
        }

        // 2. Validate or auto-discover NIRI_SOCKET (self-heals after Niri restarts)
        let niri_valid = std::env::var("NIRI_SOCKET")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|p| is_live_unix_socket(std::path::Path::new(&p)))
            .unwrap_or(false);
        if !niri_valid {
            if let Some(sock) = find_newest_live_socket(runtime_path, |name| {
                name.starts_with("niri.") && name.ends_with(".sock")
            }) {
                std::env::set_var("NIRI_SOCKET", sock.to_string_lossy().to_string());
            } else {
                std::env::remove_var("NIRI_SOCKET");
            }
        }

        // 3. Validate or auto-discover HYPRLAND_INSTANCE_SIGNATURE
        let hypr_dir = runtime_path.join("hypr");
        let hypr_valid = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|sig| is_live_unix_socket(&hypr_dir.join(sig).join(".socket2.sock")))
            .unwrap_or(false);
        if !hypr_valid {
            let mut found = None;
            if let Ok(entries) = std::fs::read_dir(&hypr_dir) {
                for entry in entries.flatten() {
                    if is_live_unix_socket(&entry.path().join(".socket2.sock")) {
                        found = Some(entry.file_name().to_string_lossy().to_string());
                        break;
                    }
                }
            }
            if let Some(sig) = found {
                std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", &sig);
            } else {
                std::env::remove_var("HYPRLAND_INSTANCE_SIGNATURE");
            }
        }

        // 4. Validate or auto-discover SWAYSOCK
        let sway_valid = std::env::var("SWAYSOCK")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|p| is_live_unix_socket(std::path::Path::new(&p)))
            .unwrap_or(false);
        if !sway_valid {
            if let Some(sock) = find_newest_live_socket(runtime_path, |name| {
                name.starts_with("sway-ipc.") && name.ends_with(".sock")
            }) {
                std::env::set_var("SWAYSOCK", sock.to_string_lossy().to_string());
            } else {
                std::env::remove_var("SWAYSOCK");
            }
        }
    }

    // 5. Auto-discover DISPLAY if not set
    if std::env::var("DISPLAY").map(|s| s.is_empty()).unwrap_or(true)
        && std::path::Path::new("/tmp/.X11-unix/X0").exists()
    {
        std::env::set_var("DISPLAY", ":0");
    }
}

unsafe fn libc_getuid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    getuid()
}

pub fn try_detect_backend(config: &Config) -> Option<Box<dyn CompositorBackend>> {
    auto_discover_runtime_env();

    let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();

    if !wayland.is_empty() || is_process_running("niri") || is_process_running("Hyprland") || is_process_running("sway") {
        if std::env::var("NIRI_SOCKET").is_ok() || is_command_available("niri") && is_process_running("niri") {
            if config.general.debug {
                eprintln!("[LayoutKeeper] Detected Wayland / Niri Compositor");
            }
            return Some(Box::new(niri::NiriBackend::new(config.clone())));
        }

        if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() || is_process_running("Hyprland") {
            if config.general.debug {
                eprintln!("[LayoutKeeper] Detected Wayland / Hyprland Compositor");
            }
            return Some(Box::new(hyprland::HyprlandBackend::new(config.clone())));
        }

        if std::env::var("SWAYSOCK").is_ok() || is_process_running("sway") {
            if config.general.debug {
                eprintln!("[LayoutKeeper] Detected Wayland / Sway Compositor");
            }
            return Some(Box::new(sway::SwayBackend::new(config.clone())));
        }

        if desktop.contains("gnome") {
            return Some(Box::new(gnome::GnomeBackend::new(config.clone())));
        }

        if desktop.contains("kde") {
            return Some(Box::new(kde::KdeBackend::new(config.clone())));
        }

        return Some(Box::new(generic::GenericBackend::new(config.clone(), "Wayland")));
    }

    if !display.is_empty() {
        if desktop.contains("gnome") {
            return Some(Box::new(gnome::GnomeBackend::new(config.clone())));
        }
        if desktop.contains("kde") {
            return Some(Box::new(kde::KdeBackend::new(config.clone())));
        }

        return Some(Box::new(x11::X11Backend::new(config.clone())));
    }

    None
}

pub fn detect_backend(config: &Config) -> Box<dyn CompositorBackend> {
    if let Some(b) = try_detect_backend(config) {
        b
    } else {
        Box::new(generic::GenericBackend::new(config.clone(), "Generic"))
    }
}

pub fn wait_for_backend(config: &Config) -> Box<dyn CompositorBackend> {
    let mut logged = false;
    loop {
        if let Some(backend) = try_detect_backend(config) {
            return backend;
        }

        if !logged {
            eprintln!("[LayoutKeeper] No active graphical session detected yet. Waiting for display server...");
            logged = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
}

pub fn is_process_running(proc_name: &str) -> bool {
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let path = entry.path().join("comm");
            if let Ok(comm) = std::fs::read_to_string(path) {
                if comm.trim().eq_ignore_ascii_case(proc_name) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_command_available(cmd: &str) -> bool {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let full = std::path::Path::new(dir).join(cmd);
            if full.is_file() && is_executable(&full) {
                return true;
            }
        }
    }
    false
}

fn is_executable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = path.metadata() {
            return meta.permissions().mode() & 0o111 != 0;
        }
    }
    false
}
