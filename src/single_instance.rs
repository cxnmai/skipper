//! Single-instance guard and activation signaling for `skipper --bar`.
//!
//! Prevents accidental duplicate control bars while allowing non-bar CLI commands,
//! `--allow-multiple`, and invocations with distinct `--config` files to run
//! independently. When a second matching `--bar` process launches, it signals the
//! existing bar to show and focus its window and exits cleanly. `skipper mcp` sends
//! its requests through the same socket.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use sha2::{Digest, Sha256};
use tokio::{net::UnixStream, runtime::Handle};

use crate::config::{CONFIG_TOML_NAME, LEGACY_JSON_NAME, default_config_dir};
use crate::options::Options;

const ACTIVATE_CMD: &[u8] = b"show\n";
const ACTIVATE_ACK: &[u8] = b"ok\n";
const MAX_REQUEST_BYTES: u64 = 256 * 1024;

/// What another process asked the running bar to do.
pub enum Signal {
    Activate,
    /// A line of JSON, and the connection to answer it on.
    Request(String, UnixStream),
}
const DEFAULT_INSTANCE_KEY: &str = "bar";

/// Outcome of attempting to acquire the single-instance guard for `--bar`.
pub enum AcquireOutcome {
    /// This process owns the instance slot and should launch the control bar.
    Primary(InstanceGuard),
    /// Another matching `--bar` instance is already running. It was signaled to
    /// activate unless this launch is a background one.
    AlreadyRunning,
}

/// Computes the single-instance scope key for a `--bar` launch.
///
/// Default launches (no explicit `--config`, or an explicit `--config` pointing to
/// the default `config.toml` / `session.json`) share `"bar"`. Invocations using a
/// different `--config` path get a deterministic `"bar-<16hex>"` key so separate
/// profiles can run side by side while duplicate launches of the same profile still
/// activate each other.
pub fn bar_instance_key(opts: &Options) -> String {
    let default_dir = default_config_dir();
    let cwd = std::env::current_dir().ok();
    bar_instance_key_for(
        opts.session_config.as_deref(),
        default_dir.as_deref(),
        cwd.as_deref(),
    )
}

pub(crate) fn bar_instance_key_for(
    explicit_config: Option<&Path>,
    default_config_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> String {
    let Some(explicit) = explicit_config else {
        return DEFAULT_INSTANCE_KEY.to_owned();
    };
    let normalized = normalize_path(explicit, cwd);
    if let Some(dir) = default_config_dir {
        let app_dir = dir.join("skipper");
        for name in [CONFIG_TOML_NAME, LEGACY_JSON_NAME] {
            let candidate = normalize_path(&app_dir.join(name), cwd);
            if paths_equal(&normalized, &candidate) {
                return DEFAULT_INSTANCE_KEY.to_owned();
            }
        }
    }
    let key_material = canonical_key_bytes(&normalized);
    let digest = Sha256::digest(key_material);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("{DEFAULT_INSTANCE_KEY}-{hex}")
}

fn normalize_path(path: &Path, cwd: Option<&Path>) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(cwd) = cwd {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    if let Ok(canon) = std::fs::canonicalize(&absolute) {
        return canon;
    }

    // Collapse `.` and `..` before walking up for an existing ancestor so
    // `Path::file_name()` never skips `ParentDir` components.
    let collapsed = lexical_normalize(&absolute);
    if let Ok(canon) = std::fs::canonicalize(&collapsed) {
        return canon;
    }

    // Canonicalize the deepest existing ancestor so symlinks in parent directories
    // still collapse when the target config file does not exist yet.
    let mut suffix = Vec::new();
    let mut cur = collapsed.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut joined = canon_parent;
            for part in suffix.into_iter().rev() {
                joined.push(part);
            }
            return joined;
        }
        cur = parent;
    }

    collapsed
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_key_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    canonical_key_bytes(a) == canonical_key_bytes(b)
}

/// Resolve the Linux/Unix runtime directory for single-instance lock & socket files.
/// Prefers `$XDG_RUNTIME_DIR/skipper` when `XDG_RUNTIME_DIR` is set and absolute,
/// falling back to `<temp_dir>/skipper-<uid>`.

pub(crate) fn unix_runtime_dir_from(
    xdg_runtime_dir: Option<&OsStr>,
    temp_dir: &Path,
    uid: u32,
) -> PathBuf {
    if let Some(xdg) = xdg_runtime_dir
        && !xdg.is_empty()
    {
        let path = Path::new(xdg);
        if path.is_absolute() {
            return path.join("skipper");
        }
    }
    temp_dir.join(format!("skipper-{uid}"))
}

/// Acquire the single-instance guard for a `--bar` launch.
pub fn acquire_bar(opts: &Options) -> Result<AcquireOutcome> {
    unix_impl::acquire_in_dir(&runtime_dir(), &bar_instance_key(opts), !opts.background)
}

/// Connect to the bar that a `--bar` launch with these options would activate.
pub(crate) async fn connect(opts: &Options) -> Result<UnixStream> {
    let path = unix_impl::socket_path(&runtime_dir(), &bar_instance_key(opts))?;
    Ok(UnixStream::connect(path).await?)
}

fn runtime_dir() -> PathBuf {
    unix_runtime_dir_from(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        &std::env::temp_dir(),
        rustix::process::getuid().as_raw(),
    )
}

pub struct InstanceGuard {
    inner: unix_impl::UnixGuard,
}

impl InstanceGuard {
    /// Start serving signals from future secondary launches and `skipper mcp`.
    pub fn start_listener(
        &mut self,
        runtime: &Handle,
        on_signal: Arc<dyn Fn(Signal) + Send + Sync>,
    ) -> Result<()> {
        self.inner.start_listener(runtime, on_signal)
    }
}

mod unix_impl {
    use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
    use std::io::{ErrorKind, Read, Seek, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result, anyhow, bail};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener as TokioUnixListener;
    use tokio::runtime::Handle;
    use tokio::task::JoinHandle;

    use super::{
        ACTIVATE_ACK, ACTIVATE_CMD, AcquireOutcome, InstanceGuard, MAX_REQUEST_BYTES, Signal,
    };

    // Linux `sockaddr_un.sun_path` is 108 bytes including trailing NUL.
    const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

    pub(super) struct UnixGuard {
        // Declared before `_lock_file` so Drop aborts the listener and removes
        // the socket file *while still holding the exclusive flock*.
        listener_task: Option<JoinHandle<()>>,
        listener: Option<StdUnixListener>,
        sock_path: PathBuf,
        _lock_file: File,
    }

    impl Drop for UnixGuard {
        fn drop(&mut self) {
            if let Some(task) = self.listener_task.take() {
                task.abort();
            }
            self.listener.take();
            let _ = fs::remove_file(&self.sock_path);
        }
    }

    impl UnixGuard {
        pub(super) fn start_listener(
            &mut self,
            runtime: &Handle,
            on_signal: Arc<dyn Fn(Signal) + Send + Sync>,
        ) -> Result<()> {
            let Some(std_listener) = self.listener.take() else {
                return Ok(());
            };
            let _entered = runtime.enter();
            let listener = TokioUnixListener::from_std(std_listener)
                .context("Attaching single-instance Unix socket to Tokio runtime")?;
            let task = runtime.spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let on_signal = on_signal.clone();
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(stream).take(MAX_REQUEST_BYTES);
                        let mut line = String::new();
                        let _ = tokio::time::timeout(
                            Duration::from_secs(1),
                            reader.read_line(&mut line),
                        )
                        .await;
                        // A client sends one line, so nothing is left in the buffer.
                        let mut stream = reader.into_inner().into_inner();
                        if line.starts_with('{') {
                            on_signal(Signal::Request(line, stream));
                            return;
                        }
                        let _ = tokio::time::timeout(
                            Duration::from_secs(1),
                            stream.write_all(ACTIVATE_ACK),
                        )
                        .await;
                        let _ = stream.shutdown().await;
                        on_signal(Signal::Activate);
                    });
                }
            });
            self.listener_task = Some(task);
            Ok(())
        }
    }

    fn ensure_private_dir(dir: &Path) -> Result<()> {
        let uid = rustix::process::getuid().as_raw();
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if !meta.file_type().is_dir() {
                    bail!(
                        "Single-instance runtime path {} is not a directory",
                        dir.display()
                    );
                }
                if meta.uid() != uid {
                    bail!(
                        "Single-instance runtime directory {} is owned by uid {}, expected {uid}",
                        dir.display(),
                        meta.uid()
                    );
                }
                let _ = fs::set_permissions(dir, Permissions::from_mode(0o700));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(dir).with_context(|| {
                    format!(
                        "Creating single-instance runtime directory {}",
                        dir.display()
                    )
                })?;
                let _ = fs::set_permissions(dir, Permissions::from_mode(0o700));
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "Checking single-instance runtime directory {}",
                        dir.display()
                    )
                });
            }
        }
        Ok(())
    }

    fn resolve_socket_dir(preferred: &Path, key: &str) -> Result<PathBuf> {
        let candidate = preferred.join(format!("{key}.sock"));
        if candidate.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            ensure_private_dir(preferred)?;
            return Ok(preferred.to_path_buf());
        }
        let uid = rustix::process::getuid().as_raw();
        let fallback = std::env::temp_dir().join(format!("ff-{uid}"));
        ensure_private_dir(&fallback)?;
        Ok(fallback)
    }

    pub(super) fn socket_path(preferred: &Path, key: &str) -> Result<PathBuf> {
        Ok(resolve_socket_dir(preferred, key)?.join(format!("{key}.sock")))
    }

    fn bind_primary(mut lock_file: File, sock_path: PathBuf) -> Result<AcquireOutcome> {
        let _ = lock_file.set_len(0);
        let _ = lock_file.rewind();
        let _ = writeln!(lock_file, "{}", std::process::id());
        let _ = lock_file.flush();

        // Safe to unlink any stale socket file because we hold the exclusive flock.
        match fs::remove_file(&sock_path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Removing stale control socket {}", sock_path.display())
                });
            }
        }

        let listener = StdUnixListener::bind(&sock_path).with_context(|| {
            format!(
                "Binding single-instance control socket {}",
                sock_path.display()
            )
        })?;
        let _ = fs::set_permissions(&sock_path, Permissions::from_mode(0o600));
        listener
            .set_nonblocking(true)
            .context("Setting single-instance socket nonblocking")?;

        Ok(AcquireOutcome::Primary(InstanceGuard {
            inner: UnixGuard {
                listener_task: None,
                listener: Some(listener),
                sock_path,
                _lock_file: lock_file,
            },
        }))
    }

    fn signal_existing(sock_path: &Path) -> Result<()> {
        let mut last_err = None;
        for attempt in 0..20 {
            match StdUnixStream::connect(sock_path) {
                Ok(mut stream) => {
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    stream
                        .write_all(ACTIVATE_CMD)
                        .context("Sending activation command to existing bar")?;
                    let _ = stream.flush();
                    let mut ack = [0u8; 16];
                    let _ = stream.read(&mut ack);
                    return Ok(());
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < 20 {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        }
        Err(anyhow!(
            "Failed to connect to existing bar socket {}: {}",
            sock_path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".into())
        ))
    }

    pub(crate) fn acquire_in_dir(
        preferred_dir: &Path,
        key: &str,
        activate: bool,
    ) -> Result<AcquireOutcome> {
        let dir = resolve_socket_dir(preferred_dir, key)?;
        let lock_path = dir.join(format!("{key}.lock"));
        let sock_path = dir.join(format!("{key}.sock"));

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .with_context(|| format!("Opening single-instance lock {}", lock_path.display()))?;

        match lock_file.try_lock() {
            Ok(()) => bind_primary(lock_file, sock_path),
            Err(TryLockError::WouldBlock) => {
                if !activate || signal_existing(&sock_path).is_ok() {
                    return Ok(AcquireOutcome::AlreadyRunning);
                }
                // The prior primary may have been exiting while we retried; try once more.
                match lock_file.try_lock() {
                    Ok(()) => bind_primary(lock_file, sock_path),
                    Err(TryLockError::WouldBlock) => bail!(
                        "Another skipper --bar instance is already running, but its control socket {} did not respond",
                        sock_path.display()
                    ),
                    Err(TryLockError::Error(e)) => Err(e).with_context(|| {
                        format!("Locking single-instance file {}", lock_path.display())
                    }),
                }
            }
            Err(TryLockError::Error(e)) => Err(e)
                .with_context(|| format!("Locking single-instance file {}", lock_path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn bar_instance_key_defaults_and_scopes_by_config() {
        let tmp = tempfile::tempdir().unwrap();
        let default_cfg_dir = tmp.path().join("cfg");
        let default_toml = default_cfg_dir.join("skipper").join(CONFIG_TOML_NAME);
        let legacy_json = default_cfg_dir.join("skipper").join(LEGACY_JSON_NAME);

        // No explicit --config -> default key
        assert_eq!(
            bar_instance_key_for(None, Some(&default_cfg_dir), Some(tmp.path())),
            "bar"
        );
        // Explicit --config pointing to default config.toml or session.json -> default key
        assert_eq!(
            bar_instance_key_for(
                Some(&default_toml),
                Some(&default_cfg_dir),
                Some(tmp.path())
            ),
            "bar"
        );
        assert_eq!(
            bar_instance_key_for(Some(&legacy_json), Some(&default_cfg_dir), Some(tmp.path())),
            "bar"
        );

        // Distinct custom configs get distinct non-default keys
        let alt_a = tmp.path().join("profile-a.toml");
        let alt_b = tmp.path().join("profile-b.toml");
        let key_a = bar_instance_key_for(Some(&alt_a), Some(&default_cfg_dir), Some(tmp.path()));
        let key_b = bar_instance_key_for(Some(&alt_b), Some(&default_cfg_dir), Some(tmp.path()));
        assert_ne!(key_a, "bar");
        assert_ne!(key_b, "bar");
        assert_ne!(key_a, key_b);
        assert!(key_a.starts_with("bar-"));
        assert_eq!(key_a.len(), 4 + 16);

        // Relative / non-normalized path to the same file produces the same key
        let rel_a = Path::new("./subdir/../profile-a.toml");
        let key_a_rel = bar_instance_key_for(Some(rel_a), Some(&default_cfg_dir), Some(tmp.path()));
        assert_eq!(key_a, key_a_rel);
    }

    #[test]
    fn unix_runtime_dir_prefers_absolute_xdg_and_falls_back() {
        let tmp = Path::new("/tmp");
        assert_eq!(
            unix_runtime_dir_from(Some(OsStr::new("/run/user/1000")), tmp, 1000),
            PathBuf::from("/run/user/1000/skipper")
        );
        assert_eq!(
            unix_runtime_dir_from(None, tmp, 1000),
            PathBuf::from("/tmp/skipper-1000")
        );
        assert_eq!(
            unix_runtime_dir_from(Some(OsStr::new("")), tmp, 1000),
            PathBuf::from("/tmp/skipper-1000")
        );
        assert_eq!(
            unix_runtime_dir_from(Some(OsStr::new("relative/dir")), tmp, 1000),
            PathBuf::from("/tmp/skipper-1000")
        );
    }

    #[tokio::test]
    async fn unix_guard_blocks_duplicate_signals_primary_and_recovers_stale_socket() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("rt");
        let runtime = Handle::current();

        // Simulate a stale socket left behind after a crash (no lock held).
        std::fs::create_dir_all(&dir)?;
        let stale_sock = dir.join("bar.sock");
        let stale_listener = std::os::unix::net::UnixListener::bind(&stale_sock)?;
        drop(stale_listener);
        assert!(stale_sock.exists());

        // Primary recovers the stale socket cleanly.
        let mut guard = match unix_impl::acquire_in_dir(&dir, "bar", true)? {
            AcquireOutcome::Primary(g) => g,
            AcquireOutcome::AlreadyRunning => panic!("expected primary acquisition"),
        };
        let activations = Arc::new(AtomicUsize::new(0));
        let counter = activations.clone();
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        guard.start_listener(
            &runtime,
            Arc::new(move |signal| match signal {
                Signal::Activate => {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Signal::Request(line, stream) => {
                    let _ = requests.send((line, stream));
                }
            }),
        )?;

        // Neither a background launch nor a request brings the bar forward.
        let background = unix_impl::acquire_in_dir(&dir, "bar", false)?;
        assert!(matches!(background, AcquireOutcome::AlreadyRunning));
        let mut client = UnixStream::connect(unix_impl::socket_path(&dir, "bar")?).await?;
        tokio::io::AsyncWriteExt::write_all(&mut client, b"{\"task\":\"x\"}\n").await?;
        let (line, _stream) = received.recv().await.unwrap();
        assert_eq!(line, "{\"task\":\"x\"}\n");
        assert_eq!(activations.load(Ordering::SeqCst), 0);

        // Secondary launch activates the existing instance instead of starting a duplicate.
        let dir_for_second = dir.clone();
        let second = tokio::task::spawn_blocking(move || {
            unix_impl::acquire_in_dir(&dir_for_second, "bar", true)
        })
        .await??;
        assert!(matches!(second, AcquireOutcome::AlreadyRunning));

        // Wait briefly for the async listener to invoke the callback.
        for _ in 0..40 {
            if activations.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(activations.load(Ordering::SeqCst), 1);

        // A distinct config scope can acquire independently alongside the first.
        let other = unix_impl::acquire_in_dir(&dir, "bar-other", true)?;
        assert!(matches!(other, AcquireOutcome::Primary(_)));

        // Dropping the primary releases the lock and cleans up its socket.
        drop(guard);
        assert!(!dir.join("bar.sock").exists());

        let reacquired = unix_impl::acquire_in_dir(&dir, "bar", true)?;
        assert!(matches!(reacquired, AcquireOutcome::Primary(_)));
        Ok(())
    }
}
