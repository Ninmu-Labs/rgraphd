//! `rgraphd`: lightweight, content-addressed, multi-worktree Rust code graph daemon.

pub mod daemon;
pub mod git;
pub mod parse;
pub mod query;
pub mod resolve;
pub mod scip;
pub mod store;
pub mod text;
pub mod types;
pub mod watch;

mod bare_cache;
mod bare_index;
pub mod serve_bare;
