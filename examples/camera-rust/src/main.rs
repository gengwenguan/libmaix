use anyhow::{Context, Result};
use camera_rust::app::AppState;
use camera_rust::http::HttpServers;
use camera_rust::websocket::WebSocketServers;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MIN_SYNCED_EPOCH_SECS: u64 = 1_704_067_200; // 2024-01-01T00:00:00Z
const STARTUP_MAX_WAIT: Duration = Duration::from_secs(8);
const STARTUP_POLL_STEP: Duration = Duration::from_millis(250);

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn stop_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::Release);
}

fn main() {
    if let Err(error) = run() {
        eprintln!("camera-rust fatal: {error:#}");
        std::process::exit(1);
    }
}

fn skip_startup_delay_from_env() -> bool {
    std::env::var("CAMERA_SKIP_STARTUP_DELAY")
        .map(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

fn clock_synced() -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|duration| duration.as_secs() >= MIN_SYNCED_EPOCH_SECS)
}

fn wait_for_startup_readiness<F, G>(
    skip: bool,
    max_wait: Duration,
    poll_step: Duration,
    is_running: F,
    is_ready: G,
) -> Duration
where
    F: Fn() -> bool,
    G: Fn() -> bool,
{
    if skip {
        return Duration::ZERO;
    }
    let started = Instant::now();
    while is_running() && !is_ready() {
        let elapsed = started.elapsed();
        if elapsed >= max_wait {
            break;
        }
        thread::sleep(poll_step.min(max_wait - elapsed));
    }
    started.elapsed()
}

fn run() -> Result<()> {
    eprintln!("[rust-stage] main entered");
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGINT, stop_signal as *const () as libc::sighandler_t);
        libc::signal(
            libc::SIGTERM,
            stop_signal as *const () as libc::sighandler_t,
        );
    }

    // Avoid a blind 8s outage on watchdog hot restarts or once wall-clock time is already valid.
    let skip = skip_startup_delay_from_env();
    let waited = wait_for_startup_readiness(
        skip,
        STARTUP_MAX_WAIT,
        STARTUP_POLL_STEP,
        || RUNNING.load(Ordering::Acquire),
        clock_synced,
    );
    if skip {
        eprintln!("[rust-stage] startup delay skipped (CAMERA_SKIP_STARTUP_DELAY)");
    } else {
        eprintln!("[rust-stage] startup readiness wait complete ({}ms)", waited.as_millis());
    }

    let runtime_dir = runtime_directory()?;
    let state = AppState::build(runtime_dir.clone())?;
    eprintln!("[rust-stage] application state ready");
    let http = HttpServers::start(state.clone())?;
    let websocket = WebSocketServers::start(state.clone())?;
    eprintln!("[rust-stage] network listeners ready");
    state.engine.start()?;
    eprintln!("[rust-stage] native media engine ready");

    eprintln!(
        "camera-rust started: HTTP=80 HTTPS=443 WS=8081/8082 WSS=8444/8445 runtime={}",
        runtime_dir.display()
    );
    while RUNNING.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(250));
    }

    // Stop external entry points before releasing media callbacks and devices.
    drop(http);
    drop(websocket);
    state.webrtc.close();
    state.engine.stop();
    eprintln!("camera-rust stopped");
    Ok(())
}

fn runtime_directory() -> Result<PathBuf> {
    let executable = std::env::current_exe().context("resolve /proc/self/exe")?;
    executable
        .parent()
        .map(PathBuf::from)
        .context("executable has no parent directory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn skip_returns_immediately() {
        let elapsed = wait_for_startup_readiness(
            true,
            Duration::from_secs(5),
            Duration::from_millis(50),
            || true,
            || false,
        );
        assert_eq!(elapsed, Duration::ZERO);
    }

    #[test]
    fn already_synced_clock_returns_immediately() {
        let elapsed = wait_for_startup_readiness(
            false,
            Duration::from_secs(5),
            Duration::from_millis(50),
            || true,
            || true,
        );
        assert!(elapsed < Duration::from_millis(50));
    }

    #[test]
    fn exits_early_when_readiness_becomes_true() {
        let checks = Cell::new(0u32);
        let elapsed = wait_for_startup_readiness(
            false,
            Duration::from_secs(2),
            Duration::from_millis(10),
            || true,
            || {
                let n = checks.get();
                checks.set(n + 1);
                n >= 2
            },
        );
        assert_eq!(checks.get(), 3);
        assert!(elapsed < Duration::from_millis(500));
    }

    #[test]
    fn caps_wait_when_clock_never_syncs() {
        let elapsed = wait_for_startup_readiness(
            false,
            Duration::from_millis(60),
            Duration::from_millis(15),
            || true,
            || false,
        );
        assert!(elapsed >= Duration::from_millis(50));
        assert!(elapsed < Duration::from_millis(500));
    }
}
