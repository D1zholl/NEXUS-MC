//! Local Minecraft server hosting: installation, process control, console,
//! statistics, a sandboxed file manager and server-aware Modrinth content.
//!
//! Servers are completely independent from client instances: they have their
//! own folder, Java runtime, libraries, worlds and configuration.

pub mod adoptium;
pub mod core;
pub mod files;
pub mod manager;
pub mod modrinth;
pub mod process;

pub use manager::{
    validate_server_name, Server, ServerConfig, ServerCore, ServerManager, ServerMarker,
};
