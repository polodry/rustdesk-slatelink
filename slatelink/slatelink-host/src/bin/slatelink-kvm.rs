//! `slatelink-kvm`: share this PC's mouse and keyboard with other SlateLink PCs (and receive
//! theirs). Runs as a user service; the control center talks to it over a local socket.

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    slatelink_host::kvm::daemon::run().await
}
