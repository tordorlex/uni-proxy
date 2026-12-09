//! Universal Proxy — a path-prefixed HTTP/HTTPS/SSE/WebSocket gateway.
//!
//! The same binary contains the gateway (`upx serve`) and the local management
//! CLI. Configuration is stored in a single TOML file; runtime management goes
//! through a Unix domain socket.

pub mod cli;
pub mod config;
pub mod error;
pub mod gateway;
pub mod management;
pub mod plugins;
pub mod security;
pub mod traffic;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
