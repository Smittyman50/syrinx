//! What the server needs to know about an engine. A new model needs a file like `qwentts.rs` that
//! implements [`Adapter`], and a line in [`build`].

mod parakeet;
mod parakeet_live;
mod qwentts;
mod zonos3;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::audio::Sound;
use crate::config::EngineConfig;
use crate::voices::{Prepared, Recording};

/// The adapter named in an engine's section. `base` is what relative paths start from.
pub fn build(config: &EngineConfig, base: &Path) -> Result<Box<dyn Adapter>> {
    match config.adapter.as_str() {
        "parakeet" => Ok(Box::new(parakeet::Parakeet::new(config, base)?)),
        "parakeet-live" => Ok(Box::new(parakeet_live::ParakeetLive::new(config, base)?)),
        "qwentts" => Ok(Box::new(qwentts::QwenTts::new(config, base)?)),
        "zonos3" => Ok(Box::new(zonos3::Zonos3::new(config, base)?)),
        other => bail!("there is no adapter called {other:?}; there are: parakeet, parakeet-live, qwentts, zonos3"),
    }
}

/// A voice's recordings one after the other. Engines convert the sample rate themselves.
fn one_sound(recordings: &[Recording]) -> Result<Sound> {
    let rate = recordings.first().context("the voice has no recordings")?.sound.rate;
    ensure!(recordings.iter().all(|r| r.sound.rate == rate), "the voice's recordings differ in sample rate");
    Ok(Sound { rate, samples: recordings.iter().flat_map(|r| r.sound.samples.iter().copied()).collect() })
}

/// What an engine can do with a recording.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub can_clone: bool,
    pub needs_transcript: bool,
    pub max_reference_seconds: f64,
}

/// Where an engine is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Cpu,
    /// The GPU the config names.
    Gpu,
    /// Whatever the engine picks: a GPU if it finds one.
    Best,
}

/// A running engine, as its adapter reaches it.
pub struct Endpoint {
    pub http: reqwest::Client,
    /// Like `http://127.0.0.1:49152`, without a slash at the end.
    pub url: String,
    /// Different at every start. An engine that reports it back is surely the one just started, and
    /// not another program on the same port.
    pub instance: String,
}

pub struct SpeechRequest<'a> {
    pub text: &'a str,
    pub voice: &'a str,
    /// For engines that take the reference with every request.
    pub prepared: &'a Prepared,
    /// The other fields of the client's request, such as `language` or `seed`.
    pub options: &'a Map<String, Value>,
}

/// None of these messages may contain the text to speak or what was heard: they are logged.
#[derive(Debug, Clone, Error)]
pub enum EngineError {
    /// The request is at fault, and would fail again.
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Failed(String),
}

impl From<reqwest::Error> for EngineError {
    fn from(e: reqwest::Error) -> Self {
        let what = if e.is_connect() { "it can't be reached" } else { "the connection to it broke" };
        EngineError::Failed(what.into())
    }
}

/// Sound as 24 kHz, 16-bit, mono, little-endian, in pieces of any size.
pub type PcmStream = BoxStream<'static, Result<Bytes, EngineError>>;

/// An engine speaks, or listens, or both. What it doesn't do is left as it is here.
#[async_trait]
pub trait Adapter: Send + Sync {
    /// Whether it turns text into speech.
    fn can_speak(&self) -> bool {
        true
    }

    /// Whether it turns speech into text.
    fn can_transcribe(&self) -> bool {
        false
    }

    /// Whether it turns speech into text while it is still being spoken. Then it has the four `_live` calls.
    fn can_transcribe_live(&self) -> bool {
        false
    }

    fn limits(&self) -> Limits {
        Limits { can_clone: false, needs_transcript: false, max_reference_seconds: 0.0 }
    }

    /// The arguments that make the engine listen on this port of 127.0.0.1.
    fn arguments(&self, port: u16, placement: Placement, instance: &str) -> Vec<OsString>;

    /// Environment variables for the engine, besides the server's own.
    fn environment(&self, _: Placement, _instance: &str) -> Vec<(OsString, OsString)> {
        Vec::new()
    }

    /// Whether the engine has loaded and can be used.
    async fn is_ready(&self, engine: &Endpoint) -> bool;

    /// Whether a loaded engine still answers. Must not disturb what it is doing.
    async fn is_alive(&self, engine: &Endpoint) -> bool;

    /// Changes when [`prepare`](Adapter::prepare) would make different files from the same recording.
    fn recipe(&self) -> &str {
        ""
    }

    /// Make this engine's files from a voice's recordings. The names must be valid voice names.
    fn prepare(&self, _recordings: &[Recording]) -> Result<BTreeMap<String, Vec<u8>>> {
        bail!("it doesn't speak")
    }

    /// Give a voice to an engine that keeps voices in memory. Called once for each start and change.
    async fn load_voice(&self, _: &Endpoint, _name: &str, _voice: &Prepared) -> Result<(), EngineError> {
        Err(EngineError::Rejected("it doesn't speak".into()))
    }

    async fn unload_voice(&self, _: &Endpoint, _name: &str) -> Result<(), EngineError> {
        Err(EngineError::Rejected("it doesn't speak".into()))
    }

    /// Speak. Dropping the stream has to make the engine stop.
    async fn speak(&self, _: &Endpoint, _: SpeechRequest<'_>) -> Result<PcmStream, EngineError> {
        Err(EngineError::Rejected("it doesn't speak".into()))
    }

    /// Where ffmpeg is, for an engine that listens. See [`crate::recording`].
    fn ffmpeg(&self) -> &Path {
        Path::new("ffmpeg")
    }

    /// Say what is said in this sound, which is 16 kHz and never empty. When nobody speaks in it, that is
    /// an empty text. `options` are the other fields of the client's request, such as `prompt`. It is only
    /// [`Rejected`](EngineError::Rejected) if the client's request is wrong; the sound is ours.
    async fn transcribe(
        &self,
        _: &Endpoint,
        _sound: Sound,
        _options: &Map<String, Value>,
    ) -> Result<String, EngineError> {
        Err(EngineError::Rejected("it doesn't turn speech into text".into()))
    }

    /// What it listens for when a live session names no language.
    fn live_language(&self) -> &str {
        ""
    }

    /// Begin to listen live, and return the engine's name for that. It is only
    /// [`Rejected`](EngineError::Rejected) if the language is wrong.
    async fn begin_live(&self, _: &Endpoint, _language: Option<&str>) -> Result<String, EngineError> {
        Err(EngineError::Rejected("it doesn't listen live".into()))
    }

    /// Listen to the next piece: 16 kHz, 16-bit, mono, little-endian. Returns the text that is new and won't
    /// change any more, often none, once it has dealt with the piece.
    async fn hear_live(&self, _: &Endpoint, _session: &str, _sound: Bytes) -> Result<String, EngineError> {
        Err(EngineError::Rejected("it doesn't listen live".into()))
    }

    /// The speaker stopped. Returns the rest of the text. What comes next begins afresh.
    async fn finish_live(&self, _: &Endpoint, _session: &str) -> Result<String, EngineError> {
        Err(EngineError::Rejected("it doesn't listen live".into()))
    }

    /// Have the engine forget it. After this it's free for the next.
    async fn end_live(&self, _: &Endpoint, _session: &str) -> Result<(), EngineError> {
        Err(EngineError::Rejected("it doesn't listen live".into()))
    }

    /// Tells which lines the engine prints may be logged: not those that could quote what is said.
    fn log_filter(&self) -> fn(&str) -> bool {
        |_| true
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// Prepares a voice as a file with its transcript. Never started.
    pub struct Plain;

    #[async_trait]
    impl Adapter for Plain {
        fn limits(&self) -> Limits {
            Limits { can_clone: true, needs_transcript: true, max_reference_seconds: 30.0 }
        }
        fn arguments(&self, _: u16, _: Placement, _: &str) -> Vec<OsString> {
            unreachable!()
        }
        async fn is_ready(&self, _: &Endpoint) -> bool {
            unreachable!()
        }
        async fn is_alive(&self, _: &Endpoint) -> bool {
            unreachable!()
        }
        fn recipe(&self) -> &str {
            "plain"
        }
        fn prepare(&self, recordings: &[Recording]) -> Result<BTreeMap<String, Vec<u8>>> {
            Ok([("plain".to_owned(), recordings[0].transcript.clone().into_bytes())].into())
        }
        async fn load_voice(&self, _: &Endpoint, _: &str, _: &Prepared) -> Result<(), EngineError> {
            unreachable!()
        }
        async fn unload_voice(&self, _: &Endpoint, _: &str) -> Result<(), EngineError> {
            unreachable!()
        }
        async fn speak(&self, _: &Endpoint, _: SpeechRequest<'_>) -> Result<PcmStream, EngineError> {
            unreachable!()
        }
    }
}
