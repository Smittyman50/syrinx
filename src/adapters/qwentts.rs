//! qwentts.cpp's `tts-server`, running Qwen3-TTS. Checked against its version of December 14, 2026
//! (commit f7e9ad5).
//!
//! It keeps voices in memory only, so each one is sent again after a start. It already speaks 24 kHz,
//! 16-bit, mono.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Adapter, Endpoint, EngineError, Limits, PcmStream, Placement, SpeechRequest};
use crate::audio::Sound;
use crate::config::EngineConfig;
use crate::voices::{Prepared, Recording};

const REFERENCE: &str = "reference.wav";
const TRANSCRIPT: &str = "reference.txt";
/// The fields of a request that tts-server understands besides the text and the voice.
const OPTIONS: [&str; 11] = [
    "language",
    "instructions",
    "seed",
    "max_new_tokens",
    "temperature",
    "top_k",
    "top_p",
    "repetition_penalty",
    "subtalker_temperature",
    "subtalker_top_k",
    "subtalker_top_p",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    /// The talker: qwen-talker-*.gguf. Only a base model can clone voices.
    model: PathBuf,
    /// The tokenizer: qwen-tokenizer-*.gguf.
    codec: PathBuf,
    /// The GPU for `device = "gpu"`, as tts-server names it.
    #[serde(default = "cuda")]
    gpu_device: String,
    /// The language when a request names none.
    language: Option<String>,
    #[serde(default = "thirty")]
    max_reference_seconds: f64,
    #[serde(default)]
    extra_args: Vec<String>,
}

fn cuda() -> String {
    "CUDA0".into()
}

fn thirty() -> f64 {
    30.0
}

pub struct QwenTts {
    options: Options,
    slots: usize,
}

impl QwenTts {
    pub fn new(config: &EngineConfig, base: &Path) -> Result<QwenTts> {
        let mut options: Options = config.options.clone().try_into()?;
        options.model = base.join(&options.model);
        options.codec = base.join(&options.codec);
        Ok(QwenTts { options, slots: config.slots })
    }
}

/// The message in an error answer, which has the shape of OpenAI's.
async fn why(response: reqwest::Response) -> EngineError {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    let message = match body["error"]["message"].as_str() {
        Some(m) => m.chars().take(300).collect(),
        None => format!("it answered {status}"),
    };
    if status.is_client_error() { EngineError::Rejected(message) } else { EngineError::Failed(message) }
}

#[async_trait]
impl Adapter for QwenTts {
    fn limits(&self) -> Limits {
        Limits { can_clone: true, needs_transcript: true, max_reference_seconds: self.options.max_reference_seconds }
    }

    fn arguments(&self, port: u16, placement: Placement, instance: &str) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "--model".into(),
            self.options.model.clone().into(),
            "--codec".into(),
            self.options.codec.clone().into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port.to_string().into(),
            "--alias".into(),
            instance.into(),
            "--max-batch".into(),
            self.slots.to_string().into(),
        ];
        let device = match placement {
            Placement::Cpu => Some("CPU"),
            Placement::Gpu => Some(self.options.gpu_device.as_str()),
            Placement::Best => None,
        };
        for (flag, value) in [("--device", device), ("--lang", self.options.language.as_deref())] {
            if let Some(value) = value {
                args.extend([flag.into(), value.into()]);
            }
        }
        args.extend(self.options.extra_args.iter().map(OsString::from));
        args
    }

    async fn is_ready(&self, engine: &Endpoint) -> bool {
        // It only listens once the model is loaded.
        let request = engine.http.get(format!("{}/v1/models", engine.url)).timeout(Duration::from_secs(3));
        let Ok(response) = request.send().await else { return false };
        let body: Value = response.json().await.unwrap_or_default();
        body["data"][0]["id"] == engine.instance.as_str()
    }

    async fn is_alive(&self, engine: &Endpoint) -> bool {
        let request = engine.http.get(format!("{}/health", engine.url)).timeout(Duration::from_secs(10));
        request.send().await.is_ok_and(|r| r.status().is_success())
    }

    fn recipe(&self) -> &str {
        "qwentts 1"
    }

    fn prepare(&self, recordings: &[Recording]) -> Result<BTreeMap<String, Vec<u8>>> {
        let first = recordings.first().context("the voice has no recordings")?;
        let rate = first.sound.rate;
        ensure!(recordings.iter().all(|r| r.sound.rate == rate), "the voice's recordings differ in sample rate");
        // It converts the sample rate itself, with a better filter than a simple one here would be.
        let samples = recordings.iter().flat_map(|r| r.sound.samples.iter().copied()).collect();
        let text: Vec<&str> = recordings.iter().map(|r| r.transcript.as_str()).collect();
        Ok(BTreeMap::from([
            (REFERENCE.to_owned(), Sound { rate, samples }.to_wav()),
            (TRANSCRIPT.to_owned(), text.join(" ").into_bytes()),
        ]))
    }

    async fn load_voice(&self, engine: &Endpoint, name: &str, voice: &Prepared) -> Result<(), EngineError> {
        let file = |name| voice.files.get(name).map(Vec::as_slice).unwrap_or_default();
        let body = json!({
            "name": name,
            "ref_text": String::from_utf8_lossy(file(TRANSCRIPT)),
            "wav_b64": STANDARD.encode(file(REFERENCE)),
        });
        let response = engine.http.post(format!("{}/v1/audio/voices", engine.url)).json(&body).send().await?;
        if response.status().is_success() { Ok(()) } else { Err(why(response).await) }
    }

    async fn unload_voice(&self, engine: &Endpoint, name: &str) -> Result<(), EngineError> {
        let url = format!("{}/v1/audio/voices/{}", engine.url, name.replace(' ', "%20"));
        let response = engine.http.delete(url).send().await?;
        if response.status().is_success() || response.status() == 404 { Ok(()) } else { Err(why(response).await) }
    }

    async fn speak(&self, engine: &Endpoint, request: SpeechRequest<'_>) -> Result<PcmStream, EngineError> {
        let mut body: Map<String, Value> = OPTIONS
            .iter()
            .filter_map(|&key| Some((key.to_owned(), request.options.get(key).filter(|v| !v.is_null())?.clone())))
            .collect();
        body.insert("input".into(), request.text.into());
        body.insert("voice".into(), request.voice.into());
        // Always pcm: while it makes a wav, it doesn't notice that nobody is listening any more.
        body.insert("response_format".into(), "pcm".into());
        let response = engine.http.post(format!("{}/v1/audio/speech", engine.url)).json(&body).send().await?;
        if !response.status().is_success() {
            return Err(why(response).await);
        }
        Ok(response.bytes_stream().map_err(EngineError::from).boxed())
    }

    fn log_filter(&self) -> fn(&str) -> bool {
        // "[BPE] WARNING: unknown token '...'" quotes a piece of the text.
        |line| !line.contains("unknown token")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(more: &str) -> Result<QwenTts> {
        let text = format!("adapter = 'qwentts'\nprogram = 'x'\nmodel = 'm.gguf'\ncodec = 'c.gguf'\nslots = 2\n{more}");
        QwenTts::new(&toml::from_str(&text).unwrap(), Path::new("base"))
    }

    #[test]
    fn arguments() {
        let show = |a: &QwenTts, p| {
            let args = a.arguments(81, p, "id");
            args.iter().map(|a| a.to_string_lossy().replace('\\', "/")).collect::<Vec<_>>().join(" ")
        };
        let common = "--model base/m.gguf --codec base/c.gguf --host 127.0.0.1 --port 81 --alias id --max-batch 2";
        let a = adapter("").unwrap();
        assert_eq!(show(&a, Placement::Cpu), format!("{common} --device CPU"));
        assert_eq!(show(&a, Placement::Best), common);
        let a = adapter("gpu_device = 'Vulkan0'\nlanguage = 'English'\nextra_args = ['--no-fa']").unwrap();
        assert_eq!(show(&a, Placement::Gpu), format!("{common} --device Vulkan0 --lang English --no-fa"));
    }

    #[test]
    fn a_misspelled_setting_is_an_error() {
        assert!(adapter("modle = 'x'").err().unwrap().to_string().contains("modle"));
    }
}
