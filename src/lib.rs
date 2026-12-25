//! Syrinx: a speech server that runs text-to-speech engines behind one OpenAI-style API.

pub mod adapters;
pub mod api;
pub mod audio;
pub mod config;
pub mod dashboard;
pub mod engine;
pub mod fsutil;
pub mod keys;
mod process;
pub mod server;
pub mod stats;
pub mod voices;
