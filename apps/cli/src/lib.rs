//! Prism CLI library surface: state machine, chat job wiring, events,
//! and rendering. The `prism` bin drives these over a terminal.
pub mod acp;
pub mod chat;
pub mod cmd;
pub mod events;
pub mod features;
pub mod runs;
pub mod serve;
pub mod sidecar;
pub mod tui_server;
pub mod state;
pub mod ui;
