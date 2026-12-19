//! What the host is doing right now, for the tablet to show instead of a silent black screen.
//! One line "<state>\t<message>" in $XDG_RUNTIME_DIR/slatelink-host-state, replaced atomically;
//! the agent reads it when the tablet asks (PING). States: streaming | waiting | restarting.

use std::path::PathBuf;

fn path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("slatelink-host-state")
}

pub fn set(state: &str, message: &str) {
    let p = path();
    let tmp = p.with_extension("tmp");
    let line = format!("{state}\t{}\n", message.replace(['\n', '\t'], " "));
    if std::fs::write(&tmp, line).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

pub fn clear() {
    let _ = std::fs::remove_file(path());
}

/// A short, human reason from an error chain (D-Bus/GStreamer noise trimmed).
pub fn reason(err: &anyhow::Error) -> String {
    let text = format!("{err:#}");
    let lower = text.to_ascii_lowercase();
    if lower.contains("inhibited") {
        "the PC's screen is locked".into()
    } else if lower.contains("out of memory") || lower.contains("out_of_memory") || lower.contains("cuda") {
        "the graphics card is busy or out of memory".into()
    } else if lower.contains("monitors still changing") || lower.contains("plugged in or out") {
        "a monitor was plugged in or out".into()
    } else if lower.contains("remote peer disconnected") || lower.contains("serviceunknown") {
        "GNOME restarted".into()
    } else if lower.contains("timed out") {
        "GNOME is not responding (desktop graphics session may need a restart)".into()
    } else {
        text.chars().take(120).collect()
    }
}
