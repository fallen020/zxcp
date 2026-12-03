// SPDX-License-Identifier: GPL-3.0-or-later

//! A child cannot block on a full stderr pipe while the drain task is running.

use std::time::Duration;

use tokio::io::{AsyncWriteExt, duplex};

#[tokio::test]
async fn stderr_is_drained_without_blocking_the_writer() {
    let (mut write, read) = duplex(1024);
    let drain = zxcp_bridge::drain_stderr(read);
    let mut payload = vec![b'x'; 512 * 1024];
    payload[10] = 0xff;
    payload[512 * 1024 - 10] = b'\n';

    tokio::time::timeout(Duration::from_secs(10), write.write_all(&payload))
        .await
        .expect("stderr drain kept the pipe moving")
        .expect("write succeeded");
    drop(write);

    tokio::time::timeout(Duration::from_secs(10), drain)
        .await
        .expect("drain task stopped after EOF")
        .expect("drain task did not panic");
}
