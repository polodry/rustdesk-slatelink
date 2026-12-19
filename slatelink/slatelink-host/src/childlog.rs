//! Output of child processes (gst-launch) goes to our own log, with repeats collapsed.
//! When the tablet is unreachable, udpsink warns once per packet (~27 KB/s); without this a
//! long session could fill the disk with the same two lines.

use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

/// Longest line kept; longer output is cut (the rest of the line is still read).
const MAX_LINE: usize = 4096;

/// Forward `stream` line by line to our stdout. A line whose first 60 characters were already
/// printed in the last 10 s is counted instead of printed again; the count is reported once the
/// burst ends (or every 10 s while it lasts).
pub fn forward<R: AsyncRead + Unpin + Send + 'static>(stream: R, tag: &'static str) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stream);
        let mut raw = Vec::with_capacity(256);
        let mut recent: Vec<(String, Instant, u64)> = Vec::new(); // key, first seen, suppressed
        loop {
            // Bytes, not `lines()`: one non-UTF-8 byte from the child must not end the reading
            // (it would then block, or die of SIGPIPE, on its next write).
            raw.clear();
            match reader.read_until(b'\n', &mut raw).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            while raw.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                raw.pop();
            }
            raw.truncate(MAX_LINE);
            let line = String::from_utf8_lossy(&raw).into_owned();
            let now = Instant::now();
            let key: String = line.chars().take(60).collect();
            recent.retain(|(k, t, n)| {
                let expired = now.duration_since(*t) > Duration::from_secs(10);
                if expired && *n > 0 {
                    println!("[{tag}] (previous line repeated {n} more times: {k}...)");
                }
                !expired
            });
            if let Some(entry) = recent.iter_mut().find(|(k, _, _)| *k == key) {
                entry.2 += 1;
                continue;
            }
            recent.push((key, now, 0));
            if recent.len() > 64 {
                recent.remove(0);
            }
            println!("{line}");
        }
    });
}
