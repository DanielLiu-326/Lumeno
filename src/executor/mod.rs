//! Shared remote-executor protocol and runner plumbing.
//!
//! The server owns the canonical queue and trust state. Runners only pull work
//! over outbound HTTP, so a runner can live behind NAT on another machine.

pub mod hub;
pub mod models;
pub mod protocol;
pub mod runner;
pub mod tasks;
