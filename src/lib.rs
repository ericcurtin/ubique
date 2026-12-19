//! ubique: a cross-platform LAN content cache.

pub mod client;
pub mod config;
pub mod control;
pub mod daemon;
#[cfg(target_os = "linux")]
pub mod dbus;
pub mod diff;
pub mod discovery;
pub mod dns;
pub mod doctor;
pub mod http;
pub mod mdns;
pub mod metering;
pub mod mirror;
pub mod node;
pub mod peer;
pub mod peer_client;
pub mod registry;
pub mod service;
pub mod setup;
pub mod stats;
pub mod store;
pub mod tls;
pub mod util;
#[cfg(windows)]
pub mod winsvc;
