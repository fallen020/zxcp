// SPDX-License-Identifier: GPL-3.0-or-later

//! Restart supervision around the bridge client.

use tokio::sync::mpsc;

use crate::{
    client::{BridgeClient, Handshake, Notification},
    error::BridgeError,
    process::SpawnTransport,
};

/// Owns bridge startup and the single restart allowed after a protocol failure.
pub struct BridgeSession {
    factory: SpawnTransport,
    sink: Option<mpsc::UnboundedSender<Notification>>,
    restarts: u8,
}

impl BridgeSession {
    /// Creates a session that starts bridges through `factory`.
    #[must_use]
    pub fn new(factory: SpawnTransport) -> Self {
        Self {
            factory,
            sink: None,
            restarts: 0,
        }
    }

    /// Forwards received notifications to `sink` in addition to tracing.
    pub fn set_notification_sink(&mut self, sink: mpsc::UnboundedSender<Notification>) {
        self.sink = Some(sink);
    }

    /// Number of restarts used so far.
    #[must_use]
    pub fn restarts(&self) -> u8 {
        self.restarts
    }

    /// Starts a bridge and completes `initialize`, retrying once after a restartable failure.
    ///
    /// # Errors
    ///
    /// Returns the startup or handshake error. A second restartable failure is returned as-is.
    pub async fn connect(&mut self) -> Result<(BridgeClient, Handshake), BridgeError> {
        self.connect_with(None).await
    }

    /// Starts a bridge and negotiates, checking `extension_lib` when one is declared.
    ///
    /// # Errors
    ///
    /// Returns the startup or handshake error. A second restartable failure is returned as-is.
    pub async fn connect_with(
        &mut self,
        extension_lib: Option<&str>,
    ) -> Result<(BridgeClient, Handshake), BridgeError> {
        loop {
            let transport = (self.factory)().await?;
            let mut client = BridgeClient::new(transport, self.sink.clone());
            match client.initialize_with(extension_lib).await {
                Ok(handshake) => return Ok((client, handshake)),
                Err(error) if error.is_restartable() && self.restarts == 0 => {
                    self.restarts += 1;
                    tracing::warn!(error = %error, "bridge failed during initialize; restarting once");
                }
                Err(error) => return Err(error),
            }
        }
    }
}
