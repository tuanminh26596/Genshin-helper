//! Linux runtime utilities: `flock`-backed single-instance mutex with HTTP `/shutdown`
//! takeover and high-resolution timer guard.
//!
//! Mirrors `gh-win32::runtime`.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;

pub const DESKTOP_SANDBOX_ENV: &str = "GH_DESKTOP_SANDBOX";

pub fn is_desktop_sandbox_env() -> bool {
    desktop_sandbox_flag(std::env::var(DESKTOP_SANDBOX_ENV).ok().as_deref())
}

pub fn desktop_sandbox_flag(raw: Option<&str>) -> bool {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|s| matches!(s.as_str(), "1" | "true" | "yes" | "on"))
}

pub fn resolve_mutex_name() -> String {
    let env_val = std::env::var("GH_SINGLE_INSTANCE_MUTEX").ok();
    resolve_mutex_name_from(env_val.as_deref())
}

pub fn resolve_mutex_name_from(env_override: Option<&str>) -> String {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    gh_core::SINGLE_INSTANCE_MUTEX.to_owned()
}

// ---------------------------------------------------------------------------
// High-resolution timer (Linux already has nanosecond precision; no-op guard)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct HighResTimer {
    active: bool,
}

impl HighResTimer {
    pub const fn new() -> Self {
        Self { active: false }
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }

    pub fn set(&mut self, on: bool) {
        // Linux CLOCK_MONOTONIC already has nanosecond resolution; no setup needed.
        self.active = on;
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        self.set(false);
    }
}

// ---------------------------------------------------------------------------
// Single-instance mutex via advisory `flock` + HTTP `/shutdown` takeover
// ---------------------------------------------------------------------------

fn lock_file_path(name: &str) -> PathBuf {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base_dir.join(format!("genshin-helper-{sanitized}.lock"))
}

/// Ensures only one instance of the app runs for a given mutex name by holding an
/// exclusive `flock(LOCK_EX | LOCK_NB)` on a runtime lock file.
pub struct SingleInstanceMutex {
    file: Option<File>,
    name: String,
}

impl std::fmt::Debug for SingleInstanceMutex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleInstanceMutex")
            .field("name", &self.name)
            .field("primary", &self.file.is_some())
            .finish()
    }
}

impl SingleInstanceMutex {
    /// Non-blocking single attempt to claim the named runtime lock.
    /// Returns `Ok(None)` when another process already holds the lock.
    pub fn try_acquire(name: &str) -> std::io::Result<Option<Self>> {
        if name.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "mutex name must not be empty",
            ));
        }

        let path = lock_file_path(name);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;

        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor; `flock` is safe.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN) {
                return Ok(None);
            }
            return Err(err);
        }

        Ok(Some(Self {
            file: Some(file),
            name: name.to_owned(),
        }))
    }

    /// Attempts to acquire the named lock up to 4 times (`retry_delay` apart) plus a final try,
    /// invoking `on_contended_first` once on initial contention.
    pub fn acquire_with_takeover<F>(
        name: &str,
        retry_delay: Duration,
        mut on_contended_first: F,
    ) -> std::io::Result<Option<Self>>
    where
        F: FnMut(),
    {
        for attempt in 0..4 {
            if let Some(guard) = Self::try_acquire(name)? {
                return Ok(Some(guard));
            }
            if attempt == 0 {
                on_contended_first();
            }
            if !retry_delay.is_zero() {
                std::thread::sleep(retry_delay);
            }
        }
        Self::try_acquire(name)
    }

    /// Resolves `GH_SINGLE_INSTANCE_MUTEX` (or default) and performs graceful `POST /shutdown`
    /// takeover on `127.0.0.1:{port}` before retrying lock acquisition.
    pub fn acquire_for_port(port: u16) -> std::io::Result<Option<Self>> {
        let name = resolve_mutex_name();
        Self::acquire_with_takeover(&name, Duration::from_millis(450), || {
            send_shutdown_post(port);
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub const fn is_primary(&self) -> bool {
        true
    }
}

impl Drop for SingleInstanceMutex {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            // SAFETY: `file.as_raw_fd()` is valid and exclusively owned here.
            unsafe {
                let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

fn send_shutdown_post(port: u16) {
    if port == 0 {
        return;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_millis(1500);
    if let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let _ = stream.set_write_timeout(Some(timeout));
        let req = format!(
            "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let _ = stream.write_all(req.as_bytes());
        let _ = stream.flush();
        let mut drain_buf = [0u8; 256];
        let _ = stream.read(&mut drain_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static MUTEX_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn unique_test_mutex(tag: &str) -> String {
        let seq = MUTEX_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("gh_linux_test_{tag}_{}_{seq}", std::process::id())
    }

    #[test]
    fn single_instance_lock_prevents_double_acquire_and_releases_on_drop() {
        let name = unique_test_mutex("basic");
        let first = SingleInstanceMutex::try_acquire(&name)
            .expect("first try_acquire")
            .expect("first should succeed");
        let second = SingleInstanceMutex::try_acquire(&name).expect("second try_acquire");
        assert!(second.is_none(), "second acquire should see contention");
        drop(first);
        let reacquired = SingleInstanceMutex::try_acquire(&name)
            .expect("reacquire")
            .expect("should reacquire after drop");
        drop(reacquired);
    }

    #[test]
    fn send_shutdown_post_hits_configured_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 512];
            let n = conn.read(&mut buf).unwrap_or(0);
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        send_shutdown_post(port);
        let req = handle.join().expect("join listener");
        assert!(req.starts_with("POST /shutdown HTTP/1.1\r\n"));
        assert!(req.contains(&format!("Host: 127.0.0.1:{port}")));
    }
}
