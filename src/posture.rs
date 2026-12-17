//! Candidate disclosure findings, explicit coverage, and channel policy.
//!
//! Deterministic resident operations never load a model. Explicit semantic
//! operations require local-embed. `posture_scan` and `posture_git` accept
//! explicit authorized absolute host paths under the MCP server's
//! capability-not-authority boundary; filesystem sweeps and hook mutation
//! remain explicit Rust/CLI operations.

pub mod cli;
pub mod mcp;
mod operations;
pub mod presentation;

pub use operations::*;
