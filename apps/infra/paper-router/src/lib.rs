//! Router for the Paper MCP stack.
//!
//! The client's MCP session is the primary's session. All traffic goes to the
//! primary unchanged, except heavy tool calls (and, in mode `all`, edits),
//! which may run on an extra Paper copy.
#![forbid(unsafe_code)]

pub mod config;
pub mod metrics;
pub mod proto;
pub mod queue;
pub mod router;
pub mod scale;
pub mod state;

pub use config::{Config, Mode};
pub use router::App;
