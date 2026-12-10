//! NIRUREMOTE: remote desktop for the NIRUX suite over Tailscale and SSH.
//!
//! One library, two programs: `niruremote` (CLI, host agent, protocol v2
//! streamer) and `niruremote-viewer` (the native viewer window).
#![allow(clippy::new_without_default)]
// Style lints that newer toolchains enable once rust-version allows let
// chains, `is_multiple_of` and `as_chunks`; the code keeps the forms that
// read the same on every supported compiler.
#![allow(clippy::collapsible_if)]
#![allow(clippy::manual_is_multiple_of)]
#![allow(clippy::chunks_exact_to_as_chunks)]

pub mod adapt;
pub mod agent;
pub mod audio;
pub mod capture;
pub mod client;
pub mod clipboard;
pub mod codec;
pub mod compose;
pub mod connections;
pub mod convert;
pub mod desktop;
pub mod events;
pub mod files;
pub mod gate;
pub mod inject;
pub mod json;
pub mod link;
pub mod lossless;
pub mod proto;
pub mod remote;
pub mod secrets;
pub mod serve;
pub mod session;
pub mod ssh;
pub mod state;
pub mod tailscale;
pub mod targets;
pub mod tiles;
pub mod util;
pub mod viewer;
pub mod viewer_app;
pub mod wake;
pub mod x11vnc;

pub use viewer_app::main as viewer_main;
