//! Device farm broker.
//!
//! Accepts lease requests from agents, starts device jobs in Nomad from
//! predefined templates, tracks boot, deadlines and node state, and serves
//! the same operations as MCP tools over HTTP. It keeps no database: a
//! lease is a dispatched Nomad job plus a Nomad variable.

mod app;

pub use app::{Config, ConfigError, RunningBroker, StartError, start};
