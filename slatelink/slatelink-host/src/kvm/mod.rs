//! Share one machine's mouse and keyboard with other SlateLink machines (software KVM).
//! See `daemon` for the overview.

pub mod capture;
pub mod cliplink;
pub mod config;
pub mod crypto;
pub mod daemon;
pub mod inject;
pub mod layout;
pub mod monitors;
pub mod touchpad;
pub mod wire;
