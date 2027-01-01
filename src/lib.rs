//! Syrinx: a speech server that runs speech engines behind one OpenAI-style API.

pub mod adapters;
pub mod api;
pub mod audio;
pub mod config;
pub mod dashboard;
pub mod editor;
pub mod engine;
pub mod fsutil;
pub mod keys;
pub mod live;
pub mod logs;
mod process;
pub mod recording;
pub mod server;
pub mod stats;
pub mod voices;

/// The release this is, such as `0.1.0`. A build that isn't exactly that release also names its commit, as in
/// `0.1.0+2fb57bc`, with `.changed` after it if the code had changes that weren't committed.
pub const VERSION: &str = env!("SYRINX_VERSION");
