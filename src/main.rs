mod backend;
mod cli;
mod config;
mod engine;
mod ipc;
mod state;

use backend::wait_for_backend;
use config::Config;
use engine::LayoutKeeperEngine;
use ipc::IpcServer;
use std::env;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

static RUNNING: AtomicBool = AtomicBool::new(true);

fn main() {
    let args: Vec<String> = env::args().collect();

    // Check if invoked as daemon
    let is_daemon_arg = args.get(1).map(|s| s == "daemon" || s == "--daemon").unwrap_or(false);
    let is_systemd = env::var("INVOCATION_ID").is_ok() || env::var("JOURNAL_STREAM").is_ok();

    if is_daemon_arg || (args.len() == 1 && is_systemd) {
        run_daemon();
    } else {
        cli::run_cli(&args);
    }
}

/// Send a lightweight systemd sd_notify message over `$NOTIFY_SOCKET` (no external crate needed).
fn sd_notify(msg: &str) {
    if let Ok(path) = env::var("NOTIFY_SOCKET") {
        if let Some(stripped) = path.strip_prefix('@') {
            // Abstract namespace socket (rare for user units); ignore safely.
            let _ = stripped;
            return;
        }
        if !path.is_empty() {
            if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
                let _ = sock.send_to(msg.as_bytes(), &path);
            }
        }
    }
}

fn acquire_instance_lock() -> Option<std::fs::File> {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    let lock_path = ipc::lock_path();
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
    }

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}

fn run_daemon() {
    // Atomic OS-level single-instance lock prevents boot race duplicates
    let _instance_lock = match acquire_instance_lock() {
        Some(lock) => lock,
        None => {
            eprintln!("[LayoutKeeper] Another instance holds the lock. Exiting duplicate.");
            return;
        }
    };

    // Secondary check in case an older version without lockfile is running
    if let Ok(resp) = ipc::send_request(&ipc::IpcRequest::Status) {
        if resp.success {
            eprintln!("[LayoutKeeper] Daemon is already running and active. Exiting duplicate instance.");
            return;
        }
    }

    let config = Config::load();
    if config.general.debug {
        eprintln!(
            "[LayoutKeeper] Starting daemon v{} (mode: {})",
            env!("CARGO_PKG_VERSION"),
            config.general.mode
        );
    }

    let mut backend = wait_for_backend(&config);
    let env_info = backend.environment_info();

    eprintln!(
        "[LayoutKeeper] Environment: {} ({}), layout backend: {}",
        env_info.display_server, env_info.compositor, env_info.layout_tool
    );

    let engine = Arc::new(Mutex::new(LayoutKeeperEngine::new(config.clone())));

    // Initial state capture
    if let Some(win) = backend.get_current_window() {
        if let Some(layout) = backend.get_current_layout() {
            if let Ok(mut eng) = engine.lock() {
                eng.active_window = Some(win.clone());
                eng.current_layout = Some(layout.clone());
                let key = if config.general.remember_per_window_id && !win.id.is_empty() {
                    format!("win:{}", win.id)
                } else {
                    format!("app:{}", win.app_id.to_lowercase())
                };
                eng.window_layouts.insert(key, layout.clone());
                eng.app_layouts.insert(format!("app:{}", win.app_id.to_lowercase()), layout);
            }
        }
    }

    // Channel for stopping threads
    let (stop_tx_ipc, stop_rx_ipc) = std::sync::mpsc::channel();
    let (stop_tx_backend, stop_rx_backend) = std::sync::mpsc::channel();

    // Start IPC Server thread
    let engine_ipc = Arc::clone(&engine);
    let ipc_handle = std::thread::spawn(move || {
        IpcServer::start(engine_ipc, stop_rx_ipc);
    });

    // Setup signal handling (SIGINT, SIGTERM) and periodic state persistence
    let stop_backend_clone = stop_tx_backend.clone();
    let stop_ipc_clone = stop_tx_ipc.clone();
    let engine_flush = Arc::clone(&engine);

    std::thread::spawn(move || {
        unsafe {
            libc_signal(libc_sigterm(), handle_sig);
            libc_signal(libc_sigint(), handle_sig);
        }

        let mut ticks: u32 = 0;
        while RUNNING.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(200));
            ticks = ticks.wrapping_add(1);
            // Send systemd watchdog heartbeat every ~10s (50 * 200ms)
            if ticks.is_multiple_of(50) {
                sd_notify("WATCHDOG=1");
            }
            // Flush dirty persisted state every ~30s (150 * 200ms)
            if ticks.is_multiple_of(150) {
                if let Ok(mut eng) = engine_flush.lock() {
                    eng.flush_state();
                }
            }
        }

        let _ = stop_backend_clone.send(());
        let _ = stop_ipc_clone.send(());
    });

    // Notify systemd that daemon is ready (no-op if NOTIFY_SOCKET is unset)
    sd_notify("READY=1");

    // Start backend event loop (runs in current thread)
    backend.start_event_loop(Arc::clone(&engine), stop_rx_backend);

    RUNNING.store(false, Ordering::Relaxed);
    if let Ok(mut eng) = engine.lock() {
        eng.flush_state();
    }
    let _ = stop_tx_ipc.send(());
    let _ = ipc_handle.join();

    eprintln!("[LayoutKeeper] Daemon shut down cleanly.");
}

extern "C" fn handle_sig(_: i32) {
    RUNNING.store(false, Ordering::Relaxed);
}

unsafe fn libc_sigterm() -> i32 {
    15
}

unsafe fn libc_sigint() -> i32 {
    2
}

unsafe fn libc_signal(sig: i32, handler: extern "C" fn(i32)) {
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    signal(sig, handler);
}
