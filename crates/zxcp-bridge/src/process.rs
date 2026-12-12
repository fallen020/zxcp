// SPDX-License-Identifier: GPL-3.0-or-later

//! Child process plumbing and stderr draining.

use std::{
    fs::{self, OpenOptions},
    future::Future,
    io::{self, Write as _},
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::oneshot,
    task::JoinHandle,
};

/// The most bridge stderr kept for one traced line; draining continues past
/// the cap so a noisy child stays capped instead of blocking on a full pipe.
pub const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

/// How long process exit should wait for bridge reaping tasks to finish:
/// the shutdown grace, a kill wait of the same length, and directory removal.
pub const CHILD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

const CHILD_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const TRUNCATED_SUFFIX: &[u8] = b" [truncated]";

/// Reaping tasks started by transport drops. Process exit cannot rely on
/// detached tasks surviving runtime teardown, so owners await this registry
/// explicitly (see [`wait_for_reaps`]) instead of only dropping transports.
static REAP_TASKS: std::sync::LazyLock<std::sync::Mutex<Vec<JoinHandle<()>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// Child transports not yet dropped. A transport registers its reap task
/// during drop and decrements this count only afterwards, so observing
/// zero here means every registration that will ever happen is visible.
static LIVE_TRANSPORTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn live_transport_started() {
    LIVE_TRANSPORTS.fetch_add(1, Ordering::SeqCst);
}

fn live_transport_ended() {
    LIVE_TRANSPORTS.fetch_sub(1, Ordering::SeqCst);
}

fn live_transports() -> usize {
    LIVE_TRANSPORTS.load(Ordering::SeqCst)
}

fn register_reap(handle: JoinHandle<()>) {
    if let Ok(mut tasks) = REAP_TASKS.lock() {
        tasks.push(handle);
    }
}

/// Awaits reaping until no live transport can still register and the
/// registry is empty: each child exits (or is killed) and its temporary
/// JAR directory is removed before this returns. Registrations arriving
/// during the wait are drained too. The wait is bounded by twice
/// [`CHILD_SHUTDOWN_TIMEOUT`] (registration window plus one reap), after
/// which it proceeds regardless. Callers must not spawn new transports
/// concurrently with this wait.
pub async fn wait_for_reaps() {
    let deadline = tokio::time::Instant::now() + CHILD_SHUTDOWN_TIMEOUT * 2;
    loop {
        if live_transports() == 0 {
            let tasks: Vec<JoinHandle<()>> = match REAP_TASKS.lock() {
                Ok(mut tasks) => std::mem::take(&mut tasks),
                Err(poisoned) => std::mem::take(&mut poisoned.into_inner()),
            };
            if tasks.is_empty() {
                break;
            }
            for task in tasks {
                let _ = task.await;
            }
            continue;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::task::yield_now().await;
    }
}

use crate::error::BridgeError;

/// A byte transport that carries JSON-RPC frames to and from the bridge.
pub trait BridgeTransport: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T> BridgeTransport for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

/// A boxed transport returned by a bridge spawn function.
pub type BoxedTransport = Box<dyn BridgeTransport>;

/// The future returned by a bridge spawn function.
pub type TransportFuture =
    Pin<Box<dyn Future<Output = Result<BoxedTransport, BridgeError>> + Send>>;

/// Spawns a fresh bridge transport. In tests this starts a fake bridge.
pub type SpawnTransport = Box<dyn FnMut() -> TransportFuture + Send>;

/// Accumulates one stderr line, keeping at most [`MAX_STDERR_LINE_BYTES`].
struct StderrLine {
    buffer: Vec<u8>,
    truncated: bool,
}

impl StderrLine {
    fn new() -> Self {
        Self {
            buffer: Vec::new(),
            truncated: false,
        }
    }

    fn len(&self) -> usize {
        self.buffer.len()
    }

    fn push_slice(&mut self, bytes: &[u8]) {
        let room = MAX_STDERR_LINE_BYTES.saturating_sub(self.buffer.len());
        let take = room.min(bytes.len());
        self.buffer.extend_from_slice(&bytes[..take]);
        if take < bytes.len() {
            self.truncated = true;
        }
    }

    fn take_line(&mut self) -> Vec<u8> {
        let mut line = std::mem::take(&mut self.buffer);
        if self.truncated {
            line.extend_from_slice(TRUNCATED_SUFFIX);
            self.truncated = false;
        }
        line
    }
}

/// Spawns a task that drains bytes into tracing so the child never blocks on a full stderr pipe.
pub fn drain_stderr<R>(reader: R) -> JoinHandle<()>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line = StderrLine::new();
        loop {
            let mut chunk = Vec::new();
            match reader.fill_buf().await {
                Ok(available) => {
                    if available.is_empty() {
                        break;
                    }
                    chunk.extend_from_slice(available);
                }
                Err(error) => {
                    tracing::warn!(target: "zxcp::bridge::stderr", %error, "bridge stderr stopped");
                    break;
                }
            }
            let consumed = chunk.len();
            let mut start = 0;
            while let Some(offset) = chunk[start..].iter().position(|&byte| byte == b'\n') {
                let end = start + offset;
                line.push_slice(&chunk[start..end]);
                let finished = line.take_line();
                tracing::debug!(target: "zxcp::bridge::stderr", line = %String::from_utf8_lossy(&finished).trim_end(), "bridge stderr");
                start = end + 1;
            }
            if start < chunk.len() {
                line.push_slice(&chunk[start..]);
            }
            reader.consume(consumed);
        }
        if line.len() > 0 {
            let finished = line.take_line();
            tracing::debug!(target: "zxcp::bridge::stderr", line = %String::from_utf8_lossy(&finished).trim_end(), "bridge stderr");
        }
    })
}

/// Starts the embedded bridge JAR on `java`, wiring its stdio into a transport.
///
/// # Errors
///
/// Returns [`BridgeError::JarNotEmbedded`] when this build has no JAR, or
/// [`BridgeError::Unavailable`] when the Java process cannot be started.
pub async fn spawn_bridge(
    java: &Path,
    data_dir: Option<&Path>,
) -> Result<BoxedTransport, BridgeError> {
    // The owned task keeps the JAR directory and child even if the caller
    // times out and drops this future; dropping the completed transport in
    // that case goes through normal reaping instead of leaking the directory.
    let (sender, receiver) = oneshot::channel();
    let owned_java = java.to_path_buf();
    let owned_data_dir = data_dir.map(Path::to_path_buf);
    tokio::spawn(async move {
        let result = spawn_bridge_inner(&owned_java, owned_data_dir.as_deref()).await;
        let _ = sender.send(result);
    });
    match receiver.await {
        Ok(result) => result,
        Err(_) => Err(BridgeError::Unavailable(
            "bridge start task ended before reporting".to_owned(),
        )),
    }
}

async fn spawn_bridge_inner(
    java: &Path,
    data_dir: Option<&Path>,
) -> Result<BoxedTransport, BridgeError> {
    let jar = crate::embedded_jar().ok_or(BridgeError::JarNotEmbedded)?;
    let directory = tokio::task::spawn_blocking(move || prepare_bridge_jar(jar))
        .await
        .map_err(|error| BridgeError::Unavailable(format!("bridge JAR setup failed: {error}")))??;
    let jar_path = directory.join("bridge.jar");

    let spawned = spawn_child(java, &jar_path, data_dir);
    let (child, stdin, stdout, stderr_task) = match spawned {
        Ok(parts) => parts,
        Err(error) => {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_dir_all(&directory);
            })
            .await;
            return Err(error);
        }
    };

    Ok(Box::new(ChildTransport::new(
        child,
        stdin,
        stdout,
        stderr_task,
        directory,
        CHILD_SHUTDOWN_GRACE,
    )))
}

fn spawn_child(
    java: &Path,
    jar_path: &Path,
    data_dir: Option<&Path>,
) -> Result<(Child, ChildStdin, ChildStdout, JoinHandle<()>), BridgeError> {
    let mut command = Command::new(java);
    command.arg("-jar").arg(jar_path);
    if let Some(data_dir) = data_dir {
        command.env("ZXCP_DATA_DIR", data_dir);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            BridgeError::Unavailable(format!("cannot start {}: {error}", java.display()))
        })?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| BridgeError::Unavailable("bridge stdin missing".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| BridgeError::Unavailable("bridge stdout missing".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| BridgeError::Unavailable("bridge stderr missing".to_owned()))?;
    let stderr_task = drain_stderr(stderr);
    Ok((child, stdin, stdout, stderr_task))
}

/// Waits for `child` to exit, returning `true` only when the exit is
/// confirmed by a completed wait. The whole wait runs against one
/// deadline `2 * grace` from entry: the child first gets up to `grace`
/// to exit on its own, then the kill is sent and re-sent after every
/// failed wait until the deadline, and no single wait runs past it.
/// A wait error yields before retrying, so a persistently failing wait
/// cannot spin a runtime worker. Returns `false` when the deadline
/// expires without a confirmed exit; callers must then treat the child
/// as still running. At the production grace the bound is 10s,
/// matching [`CHILD_SHUTDOWN_TIMEOUT`].
async fn wait_for_child_exit(child: &mut Child, grace: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + grace * 2;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining.min(grace), child.wait()).await {
            Ok(Ok(_)) => return true,
            Ok(Err(_)) => {
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                let _ = child.start_kill();
                tokio::task::yield_now().await;
            }
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                let _ = child.start_kill();
            }
        }
    }
}

/// Waits for `child` to exit (see [`wait_for_child_exit`] for the bound)
/// and removes the JAR directory only when the exit is confirmed. When
/// the bound expires unconfirmed, the directory is kept and a warning
/// logged, rather than removed under a child that may still recreate
/// it. Runs as its own task so shutdown does not wait on it directly.
async fn reap_and_remove(mut child: Child, jar_dir: PathBuf, grace: Duration) {
    if wait_for_child_exit(&mut child, grace).await {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = fs::remove_dir_all(&jar_dir);
        })
        .await;
    } else {
        tracing::warn!(
            dir = %jar_dir.display(),
            "child exit unconfirmed; keeping temporary bridge JAR directory"
        );
    }
}

static SPAWNS: AtomicU64 = AtomicU64::new(0);

/// Creates a private temporary directory and writes the JAR without following existing paths.
fn prepare_bridge_jar(jar: &[u8]) -> Result<PathBuf, BridgeError> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!(
        "zxcp-bridge-{}-{}-{}",
        std::process::id(),
        nonce,
        SPAWNS.fetch_add(1, Ordering::Relaxed)
    );
    let directory = std::env::temp_dir().join(name);
    create_bridge_jar_dir(&directory, jar)?;
    Ok(directory)
}

/// Creates `directory`, secures it, and writes the JAR into it. Any failure
/// removes the directory again so retries cannot leak partial directories.
fn create_bridge_jar_dir(directory: &Path, jar: &[u8]) -> Result<(), BridgeError> {
    let existed_before = directory.symlink_metadata().is_ok();
    let created = write_jar_dir(directory, jar);
    if created.is_err() && !existed_before {
        let _ = fs::remove_dir_all(directory);
    }
    created
}

fn write_jar_dir(directory: &Path, jar: &[u8]) -> Result<(), BridgeError> {
    fs::create_dir(directory).map_err(|error| {
        BridgeError::Unavailable(format!("cannot create {}: {error}", directory.display()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
            BridgeError::Unavailable(format!("cannot secure {}: {error}", directory.display()))
        })?;
    }
    let jar_path = directory.join("bridge.jar");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&jar_path)
        .map_err(|error| {
            BridgeError::Unavailable(format!("cannot create {}: {error}", jar_path.display()))
        })?;
    file.write_all(jar).map_err(|error| {
        BridgeError::Unavailable(format!("cannot write {}: {error}", jar_path.display()))
    })?;
    Ok(())
}

/// The stdio of a live JVM child, presented as one bidirectional transport.
struct ChildTransport {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr_task: JoinHandle<()>,
    jar_dir: Option<PathBuf>,
    grace: Duration,
}

impl ChildTransport {
    fn new(
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr_task: JoinHandle<()>,
        jar_dir: PathBuf,
        grace: Duration,
    ) -> Self {
        live_transport_started();
        Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout,
            stderr_task,
            jar_dir: Some(jar_dir),
            grace,
        }
    }
}

impl AsyncRead for ChildTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildTransport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_write(cx, buf),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "bridge stdin is closed",
            ))),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_shutdown(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

impl Drop for ChildTransport {
    fn drop(&mut self) {
        self.stderr_task.abort();
        let Some(child) = self.child.take() else {
            live_transport_ended();
            return;
        };
        // Closing stdin lets a healthy JVM leave on its own. Drop starts the
        // reaping task and returns without waiting; the explicit close path
        // and wait_for_reaps are what await that task. The live count drops
        // only after registration below, so waiters cannot miss this reap.
        drop(self.stdin.take());
        let jar_dir = self.jar_dir.take();
        if let Some(dir) = &jar_dir {
            tracing::debug!(dir = %dir.display(), "discarding temporary bridge JAR");
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let grace = self.grace;
                let task = handle.spawn(async move {
                    match jar_dir {
                        Some(dir) => reap_and_remove(child, dir, grace).await,
                        None => {
                            let mut child = child;
                            let _ = wait_for_child_exit(&mut child, grace).await;
                        }
                    }
                });
                register_reap(task);
            }
            Err(_) => {
                let mut child = child;
                let fallback_dir = jar_dir.clone();
                let grace = self.grace;
                let spawned = std::thread::Builder::new()
                    .name("zxcp-bridge-reap".to_owned())
                    .spawn(move || {
                        // Poll against one deadline, re-sending the kill
                        // after every non-exit poll; remove only on a
                        // confirmed exit, otherwise keep the directory.
                        let deadline = std::time::Instant::now() + grace * 2;
                        let confirmed = loop {
                            match child.try_wait() {
                                Ok(Some(_)) => break true,
                                Ok(None) | Err(_) => {
                                    if std::time::Instant::now() >= deadline {
                                        break false;
                                    }
                                    let _ = child.start_kill();
                                    std::thread::yield_now();
                                }
                            }
                        };
                        if confirmed {
                            if let Some(dir) = jar_dir {
                                let _ = fs::remove_dir_all(dir);
                            }
                        } else if let Some(dir) = &jar_dir {
                            tracing::warn!(
                                dir = %dir.display(),
                                "child exit unconfirmed; keeping temporary bridge JAR directory"
                            );
                        }
                    });
                if spawned.is_err()
                    && let Some(dir) = &fallback_dir
                {
                    // The closure (and the child handle, via kill-on-drop)
                    // was dropped with the failed spawn, so the kill was
                    // sent but the exit is unconfirmed; keep the directory.
                    tracing::warn!(
                        dir = %dir.display(),
                        "reap thread did not start; keeping temporary bridge JAR directory"
                    );
                }
            }
        }
        live_transport_ended();
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use super::*;

    /// Serializes the reap tests: they share the process-wide reap
    /// registry, so a parallel test draining it could make this test's
    /// wait_for_reaps return before its own reap task removed the jar
    /// directory.
    #[cfg(unix)]
    static REAP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    fn reap_test_guard() -> std::sync::MutexGuard<'static, ()> {
        REAP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn writes_bridge_jar_into_a_private_directory() {
        let directory = prepare_bridge_jar(b"jar bytes").expect("prepare jar directory");

        assert_eq!(
            fs::read(directory.join("bridge.jar")).expect("read jar"),
            b"jar bytes".to_vec()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&directory)
                .expect("directory metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        fs::remove_dir_all(directory).expect("clean up test directory");
    }

    #[test]
    fn stderr_line_accumulator_caps_bytes_before_a_newline() {
        let mut accumulator = StderrLine::new();
        let chunk = vec![b'x'; MAX_STDERR_LINE_BYTES + 16];

        accumulator.push_slice(&chunk);
        accumulator.push_slice(b"more");

        assert_eq!(accumulator.len(), MAX_STDERR_LINE_BYTES);
        let line = accumulator.take_line();
        assert!(
            line.len() <= MAX_STDERR_LINE_BYTES + 16,
            "line: {}",
            line.len()
        );
        assert!(
            line.ends_with(b"[truncated]"),
            "line tail: {:?}",
            String::from_utf8_lossy(&line[line.len().saturating_sub(32)..])
        );
        assert_eq!(accumulator.len(), 0);
    }

    #[test]
    fn preparing_a_jar_preserves_a_preexisting_directory_on_failure() {
        let parent = tempfile::TempDir::new().expect("parent directory");
        let directory = parent.path().join("jar-dir");
        std::fs::create_dir_all(directory.join("bridge.jar")).expect("blocked jar path");

        let error = create_bridge_jar_dir(&directory, b"jar bytes")
            .expect_err("writing into a blocked jar path fails");

        assert!(
            matches!(error, BridgeError::Unavailable(_)),
            "error: {error}"
        );
        assert!(
            directory.exists(),
            "a directory this call did not create was removed"
        );
    }

    #[cfg(unix)]
    async fn looping_child_transport(
        dir_path: &std::path::Path,
        script: &std::path::Path,
        pid_path: &std::path::Path,
    ) -> ChildTransport {
        let mut child = Command::new(script)
            .arg(dir_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn looping child");
        // The parent records the pid synchronously at spawn, so the pid
        // file exists even if the child is killed before its first
        // statement runs on a loaded runner.
        let pid = child.id().expect("looping child pid");
        std::fs::write(pid_path, pid.to_string()).expect("write looping child pid");
        // Wait until the loop is actually running (its marker file
        // exists) so later removal races exercise a live child, not one
        // that has not opened its script yet.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !dir_path.join("alive").exists() {
            if tokio::time::Instant::now() >= deadline {
                panic!("looping child did not start");
            }
            tokio::task::yield_now().await;
        }
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        ChildTransport::new(
            child,
            stdin,
            stdout,
            drain_stderr(stderr),
            dir_path.to_path_buf(),
            Duration::from_millis(200),
        )
    }

    #[cfg(unix)]
    fn looping_child_script(dir_path: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir_path.join("child.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nwhile true; do mkdir -p \"$1\"; : > \"$1/alive\"; sleep 0.05; done\n",
        )
        .expect("write child script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("make child script executable");
        script
    }

    /// Bounded wait until the looping child named by the pid file is gone.
    /// The pid file lives outside the jar directory, so this observes reap
    /// completion directly instead of racing the child's recreation of
    /// the jar directory. Yields between polls; never sleeps.
    #[cfg(unix)]
    async fn wait_for_looping_child_exit(pid_path: &std::path::Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut kill_unavailable = false;
        loop {
            if let Ok(text) = std::fs::read_to_string(pid_path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                // A failed kill spawn proves nothing about the child;
                // only a successful probe with a failing exit status
                // shows the child is gone.
                match tokio::process::Command::new("kill")
                    .arg("-0")
                    .arg(pid.to_string())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await
                {
                    Ok(status) if !status.success() => return,
                    Ok(_) => kill_unavailable = false,
                    Err(_) => kill_unavailable = true,
                }
            }
            if tokio::time::Instant::now() >= deadline {
                if kill_unavailable {
                    panic!("could not spawn kill to check looping child exit");
                }
                panic!("looping child did not exit within the bounded wait");
            }
            tokio::task::yield_now().await;
        }
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_child_transport_reaps_and_removes_when_reaps_are_awaited() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let script = looping_child_script(&dir_path);
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("child.pid");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let transport_dir = dir_path.clone();
        let transport_pid = pid_path.clone();
        runtime.block_on(async move {
            let transport = looping_child_transport(&transport_dir, &script, &transport_pid).await;
            drop(transport);
        });
        runtime.block_on(wait_for_reaps());
        // wait_for_reaps returns only after every reap task finished,
        // which includes removing the jar directory, so the directory
        // must already be gone here; a detached reap that merely has not
        // finished yet does not satisfy this.
        assert!(!dir_path.exists(), "jar directory survived awaited reaps");
        runtime.block_on(wait_for_looping_child_exit(&pid_path));
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            !dir_path.exists(),
            "jar directory survived drop plus runtime shutdown"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_bridge_client_without_close_still_reaps_when_reaps_are_awaited() {
        // The command sequence: a split client drops implicitly at scope
        // end (reader abort not yet processed), then the process entry
        // awaits reaps and shuts the runtime down. Registration happens
        // only when a worker drops the read half, after the implicit drop.
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let script = looping_child_script(&dir_path);
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("child.pid");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let transport_dir = dir_path.clone();
        let transport_pid = pid_path.clone();
        runtime.block_on(async move {
            let transport = looping_child_transport(&transport_dir, &script, &transport_pid).await;
            let client =
                crate::client::BridgeClient::new(Box::new(transport) as BoxedTransport, None);
            drop(client);
        });
        runtime.block_on(wait_for_reaps());
        // wait_for_reaps returns only after every reap task finished,
        // which includes removing the jar directory, so the directory
        // must already be gone here; a detached reap that merely has not
        // finished yet does not satisfy this.
        assert!(!dir_path.exists(), "jar directory survived awaited reaps");
        runtime.block_on(wait_for_looping_child_exit(&pid_path));
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            !dir_path.exists(),
            "jar directory survived implicit client drop plus awaited reaps"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reaping_a_fast_child_removes_the_jar_directory_after_exit() {
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let child = Command::new("true")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn fast child");

        reap_and_remove(child, dir_path.clone(), Duration::from_secs(5)).await;

        assert!(!dir_path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reaping_a_hung_child_kills_it_and_then_removes_the_jar_directory() {
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn hung child");

        let started = std::time::Instant::now();
        reap_and_remove(child, dir_path.clone(), Duration::from_millis(100)).await;

        assert!(!dir_path.exists());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "reaping took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reaping_with_no_grace_keeps_the_jar_directory() {
        // Zero grace makes confirmation impossible for a running child
        // on every path (timeout or wait error hits the entry deadline),
        // so the directory must be kept rather than removed under it.
        // The child handle drops inside reap_and_remove, whose
        // kill-on-drop signals the child; this test removes the kept
        // directory itself.
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn hung child");

        reap_and_remove(child, dir_path.clone(), Duration::ZERO).await;

        assert!(
            dir_path.exists(),
            "unconfirmed exit removed the jar directory"
        );
        std::fs::remove_dir_all(dir_path).expect("clean up kept directory");
    }
}
