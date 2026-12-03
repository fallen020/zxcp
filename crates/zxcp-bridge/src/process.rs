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
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
};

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

/// Spawns a task that drains bytes into tracing so the child never blocks on a full stderr pipe.
pub fn drain_stderr<R>(reader: R) -> JoinHandle<()>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer).await {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buffer);
                    tracing::debug!(target: "zxcp::bridge::stderr", line = %line.trim_end(), "bridge stderr");
                }
                Err(error) => {
                    tracing::warn!(target: "zxcp::bridge::stderr", %error, "bridge stderr stopped");
                    break;
                }
            }
        }
    })
}

/// Starts the embedded bridge JAR on `java`, wiring its stdio into a transport.
///
/// # Errors
///
/// Returns [`BridgeError::JarNotEmbedded`] when this build has no JAR, or
/// [`BridgeError::Unavailable`] when the Java process cannot be started.
pub async fn spawn_bridge(java: &Path) -> Result<BoxedTransport, BridgeError> {
    let jar = crate::embedded_jar().ok_or(BridgeError::JarNotEmbedded)?;
    let directory = tokio::task::spawn_blocking(move || prepare_bridge_jar(jar))
        .await
        .map_err(|error| BridgeError::Unavailable(format!("bridge JAR setup failed: {error}")))??;
    let jar_dir = TempJarDir(directory);
    let jar_path = jar_dir.0.join("bridge.jar");

    let mut child = Command::new(java)
        .arg("-jar")
        .arg(&jar_path)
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

    Ok(Box::new(ChildTransport {
        child,
        stdin,
        stdout,
        stderr_task,
        jar_dir,
    }))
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
    fs::create_dir(&directory).map_err(|error| {
        BridgeError::Unavailable(format!("cannot create {}: {error}", directory.display()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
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
    Ok(directory)
}

/// A temporary JAR directory that is removed when the transport goes away.
struct TempJarDir(PathBuf);

impl Drop for TempJarDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The stdio of a live JVM child, presented as one bidirectional transport.
struct ChildTransport {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr_task: JoinHandle<()>,
    jar_dir: TempJarDir,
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
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

impl Drop for ChildTransport {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        self.stderr_task.abort();
        tracing::debug!(dir = %self.jar_dir.0.display(), "discarding temporary bridge JAR");
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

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
}
