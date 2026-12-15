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
    sync::{Notify, oneshot},
    task::JoinHandle,
};

/// The most bridge stderr kept for one traced line; draining continues past
/// the cap so a noisy child stays capped instead of blocking on a full pipe.
pub(crate) const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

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

/// Registered reaps that have not finished yet. This includes reaps a
/// waiter claimed (removed from the registry) and is still awaiting, so
/// concurrent waiters can see them instead of an empty registry.
static REAPS_IN_PROGRESS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Signalled when the last in-progress reap finishes.
static REAPS_FINISHED: std::sync::LazyLock<Notify> = std::sync::LazyLock::new(Notify::new);

/// Child transports not yet dropped, plus bridge spawns still in flight
/// (see [`SpawnInFlight`]). A transport registers its reap task during
/// drop and decrements this count only afterwards, so observing zero here
/// means every registration that will ever happen is visible.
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

/// Counts one bridge spawn in `LIVE_TRANSPORTS` from spawn entry until the
/// owned startup task finishes handing its result off. JAR preparation and
/// the child spawn happen inside that task, before any transport exists to
/// count itself, so without this count a concurrent `wait_for_reaps` could
/// observe zero and return while the spawn later produces a live transport.
/// On success the transport carries its own count and this guard's count
/// ends at handoff, so the total never reaches zero in between; on error,
/// send failure, or panic the guard drops and decrements exactly once.
struct SpawnInFlight;

impl SpawnInFlight {
    fn new() -> Self {
        live_transport_started();
        Self
    }
}

impl Drop for SpawnInFlight {
    fn drop(&mut self) {
        live_transport_ended();
    }
}

/// Process-group ids of live bridge and probe children (on Unix the child
/// pid, because children are spawned with `process_group(0)`). The owner
/// holds the unwaited child handle for as long as an id is registered, so
/// the id cannot be reused by an unrelated process group while registered.
static LIVE_CHILD_GROUPS: std::sync::LazyLock<std::sync::Mutex<Vec<u32>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

fn register_child_group(pid: u32) {
    let mut groups = match LIVE_CHILD_GROUPS.lock() {
        Ok(groups) => groups,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !groups.contains(&pid) {
        groups.push(pid);
    }
}

fn unregister_child_group(pid: u32) {
    let mut groups = match LIVE_CHILD_GROUPS.lock() {
        Ok(groups) => groups,
        Err(poisoned) => poisoned.into_inner(),
    };
    groups.retain(|&registered| registered != pid);
}

/// Registration of one live child process group. Dropping the guard
/// unregisters the group; the guard must be held by whoever owns the child
/// handle (a transport, its reap task, or a running probe).
pub(crate) struct ChildGroupGuard(u32);

impl ChildGroupGuard {
    pub(crate) fn new(pid: u32) -> Self {
        register_child_group(pid);
        Self(pid)
    }
}

impl Drop for ChildGroupGuard {
    fn drop(&mut self) {
        unregister_child_group(self.0);
    }
}

/// Force-kills every registered child process group: the bridge JVM tree
/// and any running Java probe. On Unix each group is sent `SIGKILL` (a
/// syscall) without blocking. On Windows each tree is force-killed with
/// the bounded `taskkill /T` used by normal reaping: this call blocks the
/// calling thread for up to 2 s per group (`TASKKILL_TIMEOUT`), sequential
/// groups included, before the caller proceeds — so async callers should
/// run it via `spawn_blocking`, and the total interrupt time is that
/// taskkill time plus the usual reap bound that follows it.
/// Descendants that `setsid` leave the group and are not reached. The lock
/// releases before signaling; a PID recycled in that window is accepted.
pub fn terminate_child_groups() {
    let pids = {
        let groups = match LIVE_CHILD_GROUPS.lock() {
            Ok(groups) => groups,
            Err(poisoned) => poisoned.into_inner(),
        };
        groups.clone()
    };
    for pid in pids {
        #[cfg(unix)]
        {
            kill_process_group(pid);
        }
        #[cfg(windows)]
        {
            run_taskkill_blocking(pid);
        }
    }
}

fn reaps_in_progress() -> usize {
    REAPS_IN_PROGRESS.load(Ordering::SeqCst)
}

fn reap_task_finished() {
    if REAPS_IN_PROGRESS.fetch_sub(1, Ordering::SeqCst) == 1 {
        REAPS_FINISHED.notify_waiters();
    }
}

/// Holds the `REAPS_IN_PROGRESS` increment for one registered reap.
/// Created before the forwarder spawn and moved into it, so dropping
/// the forwarder (abort or shutdown discard, polled or not) decrements
/// exactly once.
struct ReapInFlight;

impl ReapInFlight {
    fn new() -> Self {
        REAPS_IN_PROGRESS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ReapInFlight {
    fn drop(&mut self) {
        reap_task_finished();
    }
}

fn register_reap(handle: JoinHandle<()>) {
    let in_flight = ReapInFlight::new();
    // Accounting lives in the forwarder, not the claiming waiter, so
    // dropping a waiter cannot strand the count.
    let handle = tokio::spawn(async move {
        let _in_flight = in_flight;
        let _ = handle.await;
    });
    if let Ok(mut tasks) = REAP_TASKS.lock() {
        tasks.push(handle);
    }
}

/// Awaits reaping until no live transport can still register and the
/// registry is empty: each child exits (or is killed) and its temporary
/// JAR directory is removed before this returns. Registrations arriving
/// during the wait are drained too, and a concurrent caller waits for
/// reaps another caller has claimed instead of returning on the empty
/// registry. The wait is bounded by twice [`CHILD_SHUTDOWN_TIMEOUT`]
/// (registration window plus one reap), after which it proceeds
/// regardless. Expiry also ends waits for claimed reaps and for a
/// concurrent waiter's completion signal; unfinished reaps keep running
/// detached and are not cancelled. Callers must not spawn new transports
/// concurrently with this wait; a bridge spawn already in flight when the
/// wait starts is counted (see [`SpawnInFlight`]), so this wait also covers
/// the transport that spawn produces.
pub async fn wait_for_reaps() {
    wait_for_reaps_within(CHILD_SHUTDOWN_TIMEOUT * 2).await;
}

async fn wait_for_reaps_within(wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if live_transports() == 0 {
            let tasks: Vec<JoinHandle<()>> = match REAP_TASKS.lock() {
                Ok(mut tasks) => std::mem::take(&mut tasks),
                Err(poisoned) => std::mem::take(&mut poisoned.into_inner()),
            };
            if tasks.is_empty() {
                if reaps_in_progress() == 0 {
                    break;
                }
                // Another waiter claimed the unfinished reaps and is
                // awaiting them. Register for the completion signal
                // before rechecking, so it cannot be missed between the
                // check and the await.
                let finished = REAPS_FINISHED.notified();
                tokio::pin!(finished);
                let _ = finished.as_mut().enable();
                if reaps_in_progress() == 0 {
                    continue;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero()
                    || tokio::time::timeout(remaining, finished.as_mut())
                        .await
                        .is_err()
                {
                    return;
                }
                continue;
            }
            for task in tasks {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() || tokio::time::timeout(remaining, task).await.is_err() {
                    // Deadline expiry only stops waiting: dropping the
                    // handles leaves the reap tasks running detached.
                    return;
                }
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
    let jar = crate::embedded_jar().ok_or(BridgeError::JarNotEmbedded)?;
    spawn_bridge_owned(java.to_path_buf(), data_dir.map(Path::to_path_buf), jar).await
}

async fn spawn_bridge_owned(
    java: PathBuf,
    data_dir: Option<PathBuf>,
    jar: &'static [u8],
) -> Result<BoxedTransport, BridgeError> {
    // The owned task keeps the JAR directory and child even if the caller
    // times out and drops this future; dropping the completed transport in
    // that case goes through normal reaping instead of leaking the directory.
    // The in-flight count is taken synchronously here, before the owned
    // task is spawned, so reaps awaited concurrently cannot return while
    // this spawn can still produce a transport.
    let in_flight = SpawnInFlight::new();
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let _in_flight = in_flight;
        let result = spawn_bridge_with_jar(&java, data_dir.as_deref(), jar).await;
        let _ = sender.send(result);
    });
    match receiver.await {
        Ok(result) => result,
        Err(_) => Err(BridgeError::Unavailable(
            "bridge start task ended before reporting".to_owned(),
        )),
    }
}

async fn spawn_bridge_with_jar(
    java: &Path,
    data_dir: Option<&Path>,
    jar: &'static [u8],
) -> Result<BoxedTransport, BridgeError> {
    let directory = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        wait_at_spawn_prep_gate();
        prepare_bridge_jar(jar)
    })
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
    // Own process group, so a wrapper that forks the real JVM can be
    // killed as a tree (see kill_tree). Descendants that setsid
    // themselves leave the group and are out of scope.
    #[cfg(unix)]
    command.process_group(0);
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

/// Sends `SIGKILL` to the process group led by `pid` (the child was
/// spawned with `process_group(0)`, so its pid is the group id).
/// Returns `false` when the group is already gone or cannot be signalled,
/// so callers fall back to killing the direct child.
#[cfg(unix)]
fn kill_process_group(pid: u32) -> bool {
    let Ok(pgrp) = i32::try_from(pid) else {
        return false;
    };
    nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pgrp),
        nix::sys::signal::Signal::SIGKILL,
    )
    .is_ok()
}

/// The `taskkill` arguments that force-kill `pid` and its whole tree.
#[cfg(windows)]
fn taskkill_args(pid: u32) -> [String; 4] {
    [
        "/PID".to_owned(),
        pid.to_string(),
        "/T".to_owned(),
        "/F".to_owned(),
    ]
}

/// How long a Windows tree kill may run before falling back to a direct kill.
#[cfg(windows)]
const TASKKILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Signals the tree led by `pid` (see [`kill_tree`]). The pid may name
/// a leader that has already exited: on Unix the process group keeps
/// its id while members remain, so signalling it still reaches them;
/// on Windows `taskkill` against an exited pid fails. Returns
/// `false` when no tree could be signalled.
pub(crate) async fn kill_tree_by_pid(pid: u32) -> bool {
    #[cfg(unix)]
    let signalled = kill_process_group(pid);
    #[cfg(windows)]
    let signalled = {
        let ran = tokio::time::timeout(
            TASKKILL_TIMEOUT,
            tokio::process::Command::new("taskkill")
                .args(taskkill_args(pid))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        matches!(ran, Ok(Ok(status)) if status.success())
    };
    #[cfg(not(any(unix, windows)))]
    let signalled = {
        let _ = pid;
        false
    };
    signalled
}

/// Kills `child` together with its descendants where the platform allows.
///
/// Unix: the child was spawned in its own process group, so the group is
/// signalled and a wrapper cannot orphan the real process. Descendants
/// that setsid themselves leave the group and are out of scope, as is a
/// tree that survives this process being killed before cleanup runs.
/// Windows: `taskkill /T` enumerates the tree; it is best-effort, and any
/// failure (including its 2 s bound) falls back to killing the direct
/// child. Every path falls back to `start_kill` when the tree kill fails.
pub(crate) async fn kill_tree(child: &mut Child) {
    if let Some(pid) = child.id()
        && kill_tree_by_pid(pid).await
    {
        return;
    }
    let _ = child.start_kill();
}

/// Blocking `kill_tree` for the non-runtime reap fallback thread.
pub(crate) fn kill_tree_blocking(child: &mut Child) {
    if let Some(pid) = child.id()
        && kill_tree_by_pid_blocking(pid)
    {
        return;
    }
    let _ = child.start_kill();
}

/// Blocking [`kill_tree_by_pid`] for the non-runtime reap fallback thread.
fn kill_tree_by_pid_blocking(pid: u32) -> bool {
    #[cfg(unix)]
    let signalled = kill_process_group(pid);
    #[cfg(windows)]
    let signalled = run_taskkill_blocking(pid);
    #[cfg(not(any(unix, windows)))]
    let signalled = {
        let _ = pid;
        false
    };
    signalled
}

/// Runs `taskkill` for `pid`'s tree, bounded by [`TASKKILL_TIMEOUT`].
#[cfg(windows)]
fn run_taskkill_blocking(pid: u32) -> bool {
    let spawned = std::process::Command::new("taskkill")
        .args(taskkill_args(pid))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut task) = spawned else {
        return false;
    };
    let deadline = std::time::Instant::now() + TASKKILL_TIMEOUT;
    loop {
        match task.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = task.kill();
                    let _ = task.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
}

/// Waits for `child` to exit, returning `true` only when the exit is
/// confirmed by a completed wait. The whole wait runs against one
/// deadline `2 * grace` from entry: the child first gets up to `grace`
/// to exit on its own, then the kill is sent and re-sent after every
/// failed wait until the deadline.
/// A wait error yields before retrying, so a persistently failing wait
/// cannot spin a runtime worker. Returns `false` when the deadline
/// expires without a confirmed exit; callers must then treat the child
/// as still running. At the production grace the bound is 10s,
/// matching [`CHILD_SHUTDOWN_TIMEOUT`]. On a confirmed exit, also signal
/// the leader pid's tree. Unix groups retain the leader pid while members
/// remain (see [`kill_tree_by_pid`]). On Windows the after-exit `taskkill`
/// attempt can extend the wait past `2 * grace` by up to
/// `TASKKILL_TIMEOUT`; the outer reap wait bound still applies.
async fn wait_for_child_exit(child: &mut Child, grace: Duration) -> bool {
    // Capture before waiting; `Child::id()` is `None` after a completed wait.
    let leader_pid = child.id();
    let deadline = tokio::time::Instant::now() + grace * 2;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining.min(grace), child.wait()).await {
            Ok(Ok(_)) => {
                if let Some(pid) = leader_pid {
                    kill_tree_by_pid(pid).await;
                }
                return true;
            }
            Ok(Err(_)) => {
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                kill_tree(child).await;
                tokio::task::yield_now().await;
            }
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                kill_tree(child).await;
            }
        }
    }
}

/// Waits for `child` to exit (see [`wait_for_child_exit`] for the bound)
/// and removes the JAR directory only when the exit is confirmed. When
/// the bound expires unconfirmed, the directory is kept and a warning
/// logged, rather than removed under a child that may still recreate
/// it. Runs as its own task so shutdown does not wait on it directly.
async fn reap_and_remove(
    mut child: Child,
    jar_dir: PathBuf,
    grace: Duration,
    child_group: Option<ChildGroupGuard>,
) {
    if wait_for_child_exit(&mut child, grace).await {
        drop(child_group);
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

/// Test-only latch inside JAR preparation, so a test can hold bridge
/// startup in flight deterministically. Disarmed (the default) it does
/// nothing; arming resets it and releasing wakes any waiter.
#[cfg(test)]
struct SpawnPrepGate {
    /// `(armed, entered, released)`.
    state: std::sync::Mutex<(bool, bool, bool)>,
    released: std::sync::Condvar,
}

#[cfg(test)]
static SPAWN_PREP_GATE: std::sync::LazyLock<SpawnPrepGate> =
    std::sync::LazyLock::new(|| SpawnPrepGate {
        state: std::sync::Mutex::new((false, false, false)),
        released: std::sync::Condvar::new(),
    });

#[cfg(test)]
fn arm_spawn_prep_gate() {
    let mut state = SPAWN_PREP_GATE
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *state = (true, false, false);
}

#[cfg(test)]
fn spawn_prep_gate_entered() -> bool {
    SPAWN_PREP_GATE
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .1
}

#[cfg(test)]
fn release_spawn_prep_gate() {
    let mut state = SPAWN_PREP_GATE
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.2 = true;
    SPAWN_PREP_GATE.released.notify_all();
}

#[cfg(test)]
fn wait_at_spawn_prep_gate() {
    let mut state = SPAWN_PREP_GATE
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !state.0 {
        return;
    }
    state.1 = true;
    while !state.2 {
        state = SPAWN_PREP_GATE
            .released
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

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
    _child_group: Option<ChildGroupGuard>,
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
        let child_group = child.id().map(ChildGroupGuard::new);
        Self {
            child: Some(child),
            _child_group: child_group,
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
        let child_group = self._child_group.take();
        let jar_dir = self.jar_dir.take();
        if let Some(dir) = &jar_dir {
            tracing::debug!(dir = %dir.display(), "discarding temporary bridge JAR");
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let grace = self.grace;
                let task = handle.spawn(async move {
                    match jar_dir {
                        Some(dir) => reap_and_remove(child, dir, grace, child_group).await,
                        None => {
                            let _child_group = child_group;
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
                // Capture before spawning the poll thread (see `wait_for_child_exit`).
                let leader_pid = child.id();
                let spawned = std::thread::Builder::new()
                    .name("zxcp-bridge-reap".to_owned())
                    .spawn(move || {
                        let child_group = child_group;
                        // Poll against one deadline, re-sending the kill
                        // after every non-exit poll; remove only on a
                        // confirmed exit, otherwise keep the directory.
                        let deadline = std::time::Instant::now() + grace * 2;
                        let confirmed = loop {
                            match child.try_wait() {
                                Ok(Some(_)) => {
                                    if let Some(pid) = leader_pid {
                                        kill_tree_by_pid_blocking(pid);
                                    }
                                    break true;
                                }
                                Ok(None) | Err(_) => {
                                    if std::time::Instant::now() >= deadline {
                                        break false;
                                    }
                                    kill_tree_blocking(&mut child);
                                    std::thread::yield_now();
                                }
                            }
                        };
                        if confirmed {
                            drop(child_group);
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

    #[cfg(unix)]
    fn child_group_registered(pid: u32) -> bool {
        LIVE_CHILD_GROUPS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&pid)
    }

    // The state field follows the parenthesised comm, which may itself
    // contain spaces or parens, so split after the last close paren.
    #[cfg(unix)]
    fn proc_stat_is_dead(stat: &str) -> bool {
        stat.rsplit(')')
            .next()
            .and_then(|rest| rest.split_whitespace().next())
            .is_some_and(|state| matches!(state, "Z" | "X" | "x"))
    }

    // A zombie still answers `kill -0`, so check the /proc state where present.
    // Keep in sync with the copy in tests/java.rs.
    #[cfg(unix)]
    async fn grandchild_is_dead(pid: u32) -> bool {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && proc_stat_is_dead(&stat)
        {
            return true;
        }
        match tokio::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(status) => !status.success(),
            Err(error) => panic!("could not probe grandchild pid {pid}: {error}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn proc_stat_dead_states_are_exited() {
        assert!(proc_stat_is_dead("123 (sleep) Z 1 123 123 0 -1 4194304"));
        assert!(proc_stat_is_dead("123 (sleep) X 1 123 123 0 -1 4194304"));
        assert!(!proc_stat_is_dead("123 (sleep) S 1 123 123 0 -1 4194304"));
        assert!(!proc_stat_is_dead("123 (a) comm) R 1 123 123 0 -1 4194304"));
        assert!(!proc_stat_is_dead("malformed"));
    }

    #[cfg(windows)]
    #[test]
    fn taskkill_args_target_the_child_tree() {
        assert_eq!(taskkill_args(4242).join(" "), "/PID 4242 /T /F");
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
        pid_path: &std::path::Path,
    ) -> ChildTransport {
        // Spawn the looping shell directly with `sh -c`, never through a
        // script file: the waited child, the pid recorded below, and the
        // process running the loop are one and the same process by
        // construction. Spawn it in its own process group, as production
        // spawn does, so the tree kill signals
        // the loop together with the external command it is currently running
        // (for example `mkdir`): a direct-child kill alone would orphan
        // that command, which could recreate the directory after the reap
        // removed it.
        let mut command = Command::new("sh");
        command.process_group(0);
        let mut child = command
            .arg("-c")
            .arg("while true; do mkdir -p \"$1\"; : > \"$1/alive\"; sleep 0.05; done")
            .arg("looping-child")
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
        // that has not started yet.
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
            let transport = looping_child_transport(&transport_dir, &transport_pid).await;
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
    fn terminating_child_groups_kills_a_looping_child_in_its_own_group() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("child.pid");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let transport_dir = dir_path.clone();
        let transport_pid = pid_path.clone();
        let child_pid = runtime.block_on(async move {
            let mut transport = looping_child_transport(&transport_dir, &transport_pid).await;
            let child_pid = transport
                .child
                .as_ref()
                .and_then(tokio::process::Child::id)
                .expect("looping child pid while the transport holds it");
            assert!(
                child_group_registered(child_pid),
                "looping child group was not registered before the interrupt signal"
            );
            // The interrupt path the CLI runs on Ctrl+C, signalled directly
            // at the seam instead of sending SIGINT to the test process.
            terminate_child_groups();
            // The child must be confirmed dead while the transport is still
            // held: the normal drop/reap path would also kill it after its
            // grace, so only a pre-drop confirmation proves the interrupt
            // path reached the child's own process group.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let exited = transport
                    .child
                    .as_mut()
                    .expect("child held by transport")
                    .try_wait()
                    .expect("poll looping child");
                if exited.is_some() {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("looping child survived terminate_child_groups within the bound");
                }
                tokio::task::yield_now().await;
            }
            drop(transport);
            child_pid
        });
        runtime.block_on(wait_for_reaps());
        assert!(
            !child_group_registered(child_pid),
            "looping child group stayed registered after its reap finished"
        );
        assert!(!dir_path.exists(), "jar directory survived awaited reaps");
        runtime.block_on(wait_for_looping_child_exit(&pid_path));
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            !dir_path.exists(),
            "jar directory survived interrupt plus reaps"
        );
    }

    #[cfg(unix)]
    #[test]
    fn terminate_child_groups_reaches_a_grandchild_of_a_registered_child() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("grandchild.pid");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let transport_dir = dir_path.clone();
        let leader_pid = runtime.block_on(async move {
            let mut command = Command::new("sh");
            command.process_group(0);
            let mut child = command
                .arg("-c")
                .arg("sleep 30 & printf '%s' \"$!\" > \"$1\"; wait")
                .arg("group-leader")
                .arg(&pid_path)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn group leader");
            let leader_pid = child.id().expect("group leader pid");
            let grandchild_pid = wait_for_grandchild_pid(&pid_path).await;
            let stdin = child.stdin.take().expect("child stdin");
            let stdout = child.stdout.take().expect("child stdout");
            let stderr = child.stderr.take().expect("child stderr");
            let transport = ChildTransport::new(
                child,
                stdin,
                stdout,
                drain_stderr(stderr),
                transport_dir,
                Duration::from_millis(200),
            );
            assert!(
                child_group_registered(leader_pid),
                "group leader was not registered before the interrupt signal"
            );
            terminate_child_groups();
            if !wait_for_grandchild_death(grandchild_pid).await {
                kill_grandchild(grandchild_pid).await;
                panic!("grandchild survived terminate_child_groups");
            }
            drop(transport);
            leader_pid
        });
        runtime.block_on(wait_for_reaps());
        assert!(
            !child_group_registered(leader_pid),
            "group stayed registered after its reap finished"
        );
        assert!(!dir_path.exists(), "jar directory survived awaited reaps");
        runtime.shutdown_timeout(Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn spawn_in_flight_during_jar_prep_is_reaped_after_termination() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = reap_test_guard();
        arm_spawn_prep_gate();
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("child.pid");
        let jar_path_file = pid_parent.path().join("jar.path");
        let wrapper = pid_parent.path().join("java");
        // Both output files sit beside the wrapper and are derived from
        // $0, so no temporary path is interpolated into the script text;
        // the JAR path itself arrives as the $2 argument value.
        std::fs::write(
            &wrapper,
            "#!/bin/sh\ndir=$(dirname \"$0\")\nprintf '%s' \"$$\" > \"$dir/child.pid\"\nprintf '%s' \"$2\" > \"$dir/jar.path\"\nexec sleep 30\n",
        )
        .expect("write fake java");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
            .expect("make fake java executable");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let wrapper_path = wrapper.clone();
        let (returned_early, reaps_completed) = runtime.block_on(async move {
            let spawn_task = tokio::spawn(spawn_bridge_owned(wrapper_path, None, b"jar bytes"));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !spawn_prep_gate_entered() {
                if tokio::time::Instant::now() >= deadline {
                    release_spawn_prep_gate();
                    spawn_task.abort();
                    panic!("bridge spawn did not reach the preparation gate");
                }
                tokio::task::yield_now().await;
            }
            // The interrupt path: terminate the registered groups, then
            // drop the caller side of the spawn by aborting its task.
            terminate_child_groups();
            spawn_task.abort();
            let mut reaps_task = tokio::spawn(wait_for_reaps());
            // While preparation is still gated, the reap wait must not
            // return: the in-flight spawn can still produce a transport.
            let window = tokio::time::Instant::now() + Duration::from_secs(2);
            let mut returned_early = false;
            while tokio::time::Instant::now() < window {
                if reaps_task.is_finished() {
                    returned_early = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            release_spawn_prep_gate();
            let reaps_completed = tokio::time::timeout(Duration::from_secs(30), &mut reaps_task)
                .await
                .is_ok();
            (returned_early, reaps_completed)
        });
        // Bounded cleanup for every outcome: a second wait drains any reap
        // that registered after the first wait returned.
        runtime.block_on(wait_for_reaps());
        runtime.block_on(wait_for_looping_child_exit(&pid_path));
        let jar_dir = std::fs::read_to_string(&jar_path_file)
            .ok()
            .and_then(|text| {
                std::path::PathBuf::from(text.trim())
                    .parent()
                    .map(Path::to_path_buf)
            })
            .expect("wrapper recorded the JAR path");
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            !returned_early,
            "wait_for_reaps returned while a bridge spawn was still in flight"
        );
        assert!(
            reaps_completed,
            "reap wait did not finish within the bound after the gated spawn completed"
        );
        assert!(
            !jar_dir.exists(),
            "temporary JAR directory survived the reaped spawn"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_in_flight_error_returns_the_live_count_to_baseline() {
        let _guard = reap_test_guard();
        arm_spawn_prep_gate();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (result_is_unavailable, counted_during_gate, count_back_to_baseline, reaps_prompt) =
            runtime.block_on(async {
                let baseline = live_transports();
                let mut spawn_task = tokio::spawn(spawn_bridge_owned(
                    std::path::PathBuf::from("/nonexistent/zxcp-no-such-java"),
                    None,
                    b"jar bytes",
                ));
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while !spawn_prep_gate_entered() {
                    if tokio::time::Instant::now() >= deadline {
                        release_spawn_prep_gate();
                        spawn_task.abort();
                        panic!("bridge spawn did not reach the preparation gate");
                    }
                    tokio::task::yield_now().await;
                }
                let counted_during_gate = live_transports() == baseline + 1;
                release_spawn_prep_gate();
                let result_is_unavailable = matches!(
                    tokio::time::timeout(Duration::from_secs(10), &mut spawn_task).await,
                    Ok(Ok(Err(BridgeError::Unavailable(_))))
                );
                // Poll with a bound: the guard can drop after the error is
                // observed, so baseline + 1 may be transient.
                let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let mut count_back_to_baseline = live_transports() == baseline;
                while !count_back_to_baseline && tokio::time::Instant::now() < settle_deadline {
                    tokio::task::yield_now().await;
                    count_back_to_baseline = live_transports() == baseline;
                }
                let reaps_prompt = tokio::time::timeout(Duration::from_secs(5), wait_for_reaps())
                    .await
                    .is_ok();
                (
                    result_is_unavailable,
                    counted_during_gate,
                    count_back_to_baseline,
                    reaps_prompt,
                )
            });
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            result_is_unavailable,
            "spawn of a nonexistent java did not fail as unavailable"
        );
        assert!(
            counted_during_gate,
            "in-flight spawn was not counted in live transports while gated"
        );
        assert!(
            count_back_to_baseline,
            "live transport count did not return to baseline after the spawn error"
        );
        assert!(
            reaps_prompt,
            "wait_for_reaps did not return promptly after the spawn error"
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
            let transport = looping_child_transport(&transport_dir, &transport_pid).await;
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
    #[test]
    fn dropping_a_transport_kills_the_wrapper_grandchild() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("grandchild.pid");
        // A wrapper that forks the sleeper and waits, never exec-ing:
        // killing the wrapper alone orphans the grandchild.
        std::fs::write(
            pid_parent.path().join("java"),
            "#!/bin/sh\ndir=$(dirname \"$0\")\nsleep 30 &\nprintf '%s' \"$!\" > \"$dir/grandchild.pid\"\nwait\n",
        )
        .expect("write fake java wrapper");
        std::fs::set_permissions(
            pid_parent.path().join("java"),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("make fake java wrapper executable");
        let wrapper = pid_parent.path().join("java");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let transport_dir = dir_path.clone();
        let transport_wrapper = wrapper.clone();
        let grandchild_pid = runtime.block_on(async move {
            let (child, stdin, stdout, stderr_task) =
                spawn_child(&transport_wrapper, &transport_dir.join("bridge.jar"), None)
                    .expect("spawn wrapper bridge");
            let transport = ChildTransport::new(
                child,
                stdin,
                stdout,
                stderr_task,
                transport_dir,
                Duration::from_millis(200),
            );
            // Wait for startup evidence before dropping the transport:
            // otherwise the group kill can land before the wrapper has
            // forked the sleeper, and no live grandchild is exercised.
            let startup_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let grandchild_pid = loop {
                let pid = std::fs::read_to_string(&pid_path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if let Some(pid) = pid {
                    break pid;
                }
                if tokio::time::Instant::now() >= startup_deadline {
                    panic!("wrapper grandchild never published its pid before transport drop");
                }
                tokio::task::yield_now().await;
            };
            drop(transport);
            grandchild_pid
        });
        runtime.block_on(wait_for_reaps());
        assert!(!dir_path.exists(), "jar directory survived awaited reaps");
        // Bounded poll: the grandchild must be dead, not merely orphaned
        // when its wrapper was killed. On failure, kill it before
        // panicking so the test does not leak it.
        runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                if grandchild_is_dead(grandchild_pid).await {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    let _ = tokio::process::Command::new("kill")
                        .arg("-KILL")
                        .arg(grandchild_pid.to_string())
                        .status()
                        .await;
                    panic!("wrapper grandchild survived transport drop and reaps");
                }
                tokio::task::yield_now().await;
            }
        });
        runtime.shutdown_timeout(Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_wait_for_reaps_waits_for_a_reap_claimed_by_another_waiter() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            // A reap task blocked on a latch stands in for a child exit
            // that is still being awaited; it removes the directory when
            // released, as a finished reap does.
            let (release_sender, release_receiver) = oneshot::channel::<()>();
            let reap_dir = dir_path.clone();
            register_reap(tokio::spawn(async move {
                let _ = release_receiver.await;
                let _ = std::fs::remove_dir_all(&reap_dir);
            }));
            let first_waiter = tokio::spawn(wait_for_reaps());
            // Bounded wait until the first waiter has claimed the reap:
            // the registry is empty while it awaits the claimed task.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !REAP_TASKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
            {
                if tokio::time::Instant::now() >= deadline {
                    panic!("first waiter did not claim the registered reap");
                }
                tokio::task::yield_now().await;
            }
            let mut second_waiter = tokio::spawn(wait_for_reaps());
            let returned_early =
                tokio::time::timeout(Duration::from_millis(250), &mut second_waiter)
                    .await
                    .is_ok();
            let _ = release_sender.send(());
            assert!(
                !returned_early,
                "second wait_for_reaps returned while a claimed reap was still running"
            );
            tokio::time::timeout(Duration::from_secs(10), first_waiter)
                .await
                .expect("first waiter timed out")
                .expect("first waiter panicked");
            tokio::time::timeout(Duration::from_secs(10), second_waiter)
                .await
                .expect("second waiter timed out")
                .expect("second waiter panicked");
            assert!(!dir_path.exists(), "jar directory survived completed reaps");
        });
        runtime.shutdown_timeout(Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_reaps_within_returns_at_its_deadline_while_a_claimed_reap_is_blocked() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            // A reap task blocked on a latch stands in for a reap that
            // never finishes; it removes the directory when released, as
            // a finished reap does.
            let (release_sender, release_receiver) = oneshot::channel::<()>();
            let reap_dir = dir_path.clone();
            register_reap(tokio::spawn(async move {
                let _ = release_receiver.await;
                let _ = std::fs::remove_dir_all(&reap_dir);
            }));
            let first_waiter = tokio::spawn(wait_for_reaps_within(Duration::from_millis(500)));
            // Bounded wait until the first waiter has claimed the reap:
            // the registry is empty while it awaits the claimed task.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !REAP_TASKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
            {
                if tokio::time::Instant::now() >= deadline {
                    panic!("first waiter did not claim the registered reap");
                }
                tokio::task::yield_now().await;
            }
            let second_waiter = tokio::spawn(wait_for_reaps_within(Duration::from_millis(500)));
            let started = std::time::Instant::now();
            let returned_before_release =
                tokio::time::timeout(Duration::from_secs(5), async move {
                    let _ = first_waiter.await;
                    let _ = second_waiter.await;
                })
                .await
                .is_ok();
            let elapsed = started.elapsed();
            let blocked_before_release = dir_path.exists() && reaps_in_progress() > 0;
            let _ = release_sender.send(());
            // Bounded cleanup: the released reap finishes detached.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while reaps_in_progress() > 0 {
                if tokio::time::Instant::now() >= deadline {
                    panic!("blocked reap did not finish after release");
                }
                tokio::task::yield_now().await;
            }
            assert!(!dir_path.exists(), "jar directory survived completed reaps");
            assert!(
                returned_before_release && blocked_before_release,
                "waiters did not return at their deadline while the reap was blocked: \
                 returned_before_release={returned_before_release} after {elapsed:?}, \
                 blocked_before_release={blocked_before_release}"
            );
        });
        runtime.shutdown_timeout(Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_reaps_within_waits_for_a_reap_that_completes_within_the_deadline() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let reap_dir = dir_path.clone();
            register_reap(tokio::spawn(async move {
                let _ = std::fs::remove_dir_all(&reap_dir);
            }));
            let started = std::time::Instant::now();
            tokio::time::timeout(
                Duration::from_secs(10),
                wait_for_reaps_within(Duration::from_secs(5)),
            )
            .await
            .expect("wait_for_reaps_within timed out");
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(5),
                "fast reap wait took {elapsed:?}"
            );
            assert!(!dir_path.exists(), "jar directory survived completed reaps");
        });
        runtime.shutdown_timeout(Duration::from_secs(10));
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

        reap_and_remove(child, dir_path.clone(), Duration::from_secs(5), None).await;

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
        reap_and_remove(child, dir_path.clone(), Duration::from_millis(100), None).await;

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

        reap_and_remove(child, dir_path.clone(), Duration::ZERO, None).await;

        assert!(
            dir_path.exists(),
            "unconfirmed exit removed the jar directory"
        );
        std::fs::remove_dir_all(dir_path).expect("clean up kept directory");
    }

    #[cfg(unix)]
    fn write_exiting_wrapper(parent: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let wrapper = parent.join("java");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nsleep 30 &\nprintf '%s' \"$!\" > \"$(dirname \"$0\")/grandchild.pid\"\nexit 0\n",
        )
        .expect("write exiting wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
            .expect("make exiting wrapper executable");
        wrapper
    }

    #[cfg(unix)]
    async fn wait_for_grandchild_pid(pid_path: &std::path::Path) -> u32 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(pid_path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            {
                return pid;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("wrapper grandchild never published its pid");
            }
            tokio::task::yield_now().await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_grandchild_death(pid: u32) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if grandchild_is_dead(pid).await {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::task::yield_now().await;
        }
    }

    #[cfg(unix)]
    async fn kill_grandchild(pid: u32) {
        let _ = tokio::process::Command::new("kill")
            .arg("-KILL")
            .arg(pid.to_string())
            .status()
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reaping_a_wrapper_that_exits_first_still_kills_its_grandchild() {
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let wrapper = write_exiting_wrapper(pid_parent.path());
        let pid_path = pid_parent.path().join("grandchild.pid");

        let mut command = Command::new(&wrapper);
        command.process_group(0);
        let child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn exiting wrapper");

        // The pid file is written after the fork, so reap starts after the fork.
        let grandchild_pid = wait_for_grandchild_pid(&pid_path).await;
        reap_and_remove(child, dir_path.clone(), Duration::from_secs(5), None).await;
        let grandchild_dead = wait_for_grandchild_death(grandchild_pid).await;
        if !grandchild_dead {
            kill_grandchild(grandchild_pid).await;
        }

        assert!(
            grandchild_dead,
            "grandchild survived reaping the wrapper that exited first"
        );
        assert!(!dir_path.exists(), "jar directory survived completed reaps");
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_transport_outside_a_runtime_kills_the_grandchild_of_an_exited_wrapper() {
        let _guard = reap_test_guard();
        let directory = tempfile::TempDir::new().expect("jar directory");
        let dir_path = directory.path().to_path_buf();
        std::fs::write(dir_path.join("bridge.jar"), b"jar").expect("write jar file");
        let pid_parent = tempfile::TempDir::new().expect("pid directory");
        let pid_path = pid_parent.path().join("grandchild.pid");
        let wrapper = write_exiting_wrapper(pid_parent.path());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let transport_dir = dir_path.clone();
        let transport_wrapper = wrapper.clone();
        let transport_pid_path = pid_path.clone();
        let (transport, grandchild_pid) = runtime.block_on(async move {
            let (child, stdin, stdout, stderr_task) =
                spawn_child(&transport_wrapper, &transport_dir.join("bridge.jar"), None)
                    .expect("spawn wrapper bridge");
            let transport = ChildTransport::new(
                child,
                stdin,
                stdout,
                stderr_task,
                transport_dir,
                Duration::from_millis(200),
            );
            let grandchild_pid = wait_for_grandchild_pid(&transport_pid_path).await;
            (transport, grandchild_pid)
        });
        // Where procfs is readable, wait for a dead wrapper state without
        // consuming the exit, so the fallback thread's first poll can take
        // the after-exit arm. A read error or missing id falls through
        // unconfirmed; the pid-file wait above is then the only gate.
        if let Some(wrapper_pid) = transport.child.as_ref().and_then(|child| child.id()) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match std::fs::read_to_string(format!("/proc/{wrapper_pid}/stat")) {
                    Ok(stat) if proc_stat_is_dead(&stat) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                if std::time::Instant::now() >= deadline {
                    panic!("wrapper did not exit before transport drop");
                }
                std::thread::yield_now();
            }
        }
        // Outside any runtime this takes the blocking fallback reap.
        drop(transport);
        let grandchild_dead = runtime.block_on(wait_for_grandchild_death(grandchild_pid));
        if !grandchild_dead {
            runtime.block_on(kill_grandchild(grandchild_pid));
        }
        let dir_deadline = std::time::Instant::now() + Duration::from_secs(10);
        while dir_path.exists() && std::time::Instant::now() < dir_deadline {
            std::thread::yield_now();
        }
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            grandchild_dead,
            "grandchild survived fallback reaping of the wrapper that exited first"
        );
        assert!(
            !dir_path.exists(),
            "jar directory survived fallback reaps of the exited wrapper"
        );
    }

    // Unix-gated with the sibling reap tests: this module's reap
    // serialization lock (`reap_test_guard`) is unix-only.
    #[cfg(unix)]
    #[test]
    fn aborting_a_reap_forwarder_does_not_strand_the_reap_count() {
        let _guard = reap_test_guard();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (
            entered_ok,
            counted,
            count_restored,
            waits_promptly,
            reap_pending_while_aborted,
            reap_finished,
        ) = runtime.block_on(async {
            let baseline = reaps_in_progress();
            let (entered_sender, entered_receiver) = oneshot::channel::<()>();
            let (release_sender, release_receiver) = oneshot::channel::<()>();
            // Track the reap itself: aborting the forwarder detaches it.
            let reap_completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reap_completed_flag = reap_completed.clone();
            register_reap(tokio::spawn(async move {
                let _ = entered_sender.send(());
                let _ = release_receiver.await;
                reap_completed_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
            let entered_ok = tokio::time::timeout(Duration::from_secs(10), entered_receiver)
                .await
                .is_ok();
            let counted = reaps_in_progress() == baseline + 1;
            // Runtime shutdown dropping the forwarder: abort and drop it
            // while the reap it forwards is still blocked.
            let forwarder = REAP_TASKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop()
                .expect("registered reap forwarder");
            forwarder.abort();
            drop(forwarder);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut count_restored = false;
            while tokio::time::Instant::now() < deadline {
                if reaps_in_progress() == baseline {
                    count_restored = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            let waits_promptly = tokio::time::timeout(
                Duration::from_secs(2),
                wait_for_reaps_within(Duration::from_secs(5)),
            )
            .await
            .is_ok();
            let reap_pending_while_aborted =
                !reap_completed.load(std::sync::atomic::Ordering::SeqCst);
            let _ = release_sender.send(());
            let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut reap_finished = reap_completed.load(std::sync::atomic::Ordering::SeqCst);
            while !reap_finished && tokio::time::Instant::now() < reap_deadline {
                tokio::task::yield_now().await;
                reap_finished = reap_completed.load(std::sync::atomic::Ordering::SeqCst);
            }
            (
                entered_ok,
                counted,
                count_restored,
                waits_promptly,
                reap_pending_while_aborted,
                reap_finished,
            )
        });
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(entered_ok, "blocked reap never started");
        assert!(counted, "registered reap was not counted in progress");
        assert!(
            count_restored,
            "in-progress reap count stayed stranded after its forwarder was dropped"
        );
        assert!(
            waits_promptly,
            "wait_for_reaps did not return promptly after its forwarder was dropped"
        );
        assert!(
            reap_pending_while_aborted,
            "detached reap finished before its latch was released"
        );
        assert!(
            reap_finished,
            "detached reap did not finish after its latch was released"
        );
    }

    // Unix-gated with the sibling reap tests: this module's reap
    // serialization lock (`reap_test_guard`) is unix-only.
    #[cfg(unix)]
    #[test]
    fn dropping_an_unpolled_reap_forwarder_does_not_strand_the_reap_count() {
        let _guard = reap_test_guard();
        // A current-thread runtime cannot poll the forwarder before the
        // abort below, because nothing yields between registration and
        // the abort.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (counted, count_restored, waits_promptly, reap_pending_while_aborted, reap_finished) =
            runtime.block_on(async {
                let baseline = reaps_in_progress();
                let (release_sender, release_receiver) = oneshot::channel::<()>();
                let reap_completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let reap_completed_flag = reap_completed.clone();
                register_reap(tokio::spawn(async move {
                    let _ = release_receiver.await;
                    reap_completed_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }));
                let counted = reaps_in_progress() == baseline + 1;
                let forwarder = REAP_TASKS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pop()
                    .expect("registered reap forwarder");
                forwarder.abort();
                drop(forwarder);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                let mut count_restored = false;
                while tokio::time::Instant::now() < deadline {
                    if reaps_in_progress() == baseline {
                        count_restored = true;
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                let waits_promptly = tokio::time::timeout(
                    Duration::from_secs(2),
                    wait_for_reaps_within(Duration::from_secs(5)),
                )
                .await
                .is_ok();
                let reap_pending_while_aborted =
                    !reap_completed.load(std::sync::atomic::Ordering::SeqCst);
                let _ = release_sender.send(());
                let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let mut reap_finished = reap_completed.load(std::sync::atomic::Ordering::SeqCst);
                while !reap_finished && tokio::time::Instant::now() < reap_deadline {
                    tokio::task::yield_now().await;
                    reap_finished = reap_completed.load(std::sync::atomic::Ordering::SeqCst);
                }
                (
                    counted,
                    count_restored,
                    waits_promptly,
                    reap_pending_while_aborted,
                    reap_finished,
                )
            });
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(counted, "registered reap was not counted in progress");
        assert!(
            count_restored,
            "in-progress reap count stayed stranded after its unpolled forwarder was dropped"
        );
        assert!(
            waits_promptly,
            "wait_for_reaps did not return promptly after its unpolled forwarder was dropped"
        );
        assert!(
            reap_pending_while_aborted,
            "detached reap finished before its latch was released"
        );
        assert!(
            reap_finished,
            "detached reap did not finish after its latch was released"
        );
    }

    // Unix-gated with the sibling reap tests: this module's reap
    // serialization lock (`reap_test_guard`) is unix-only.
    #[cfg(unix)]
    #[test]
    fn completing_a_reap_forwarder_returns_the_count_once() {
        let _guard = reap_test_guard();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (waits_promptly, count_back) = runtime.block_on(async {
            let baseline = reaps_in_progress();
            register_reap(tokio::spawn(async {}));
            let waits_promptly = tokio::time::timeout(
                Duration::from_secs(2),
                wait_for_reaps_within(Duration::from_secs(5)),
            )
            .await
            .is_ok();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut count_back = false;
            while tokio::time::Instant::now() < deadline {
                if reaps_in_progress() == baseline {
                    count_back = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            (waits_promptly, count_back)
        });
        runtime.shutdown_timeout(Duration::from_secs(10));

        assert!(
            waits_promptly,
            "wait_for_reaps did not return promptly after a completed reap"
        );
        assert!(
            count_back,
            "in-progress reap count did not return to baseline exactly once"
        );
    }
}
