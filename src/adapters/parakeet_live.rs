//! `parakeet-live`, the program in `engines/parakeet-live`: it runs one of NVIDIA's streaming models with
//! parakeet.cpp, and turns speech into text while it is still being spoken. The protocol is at the top of its
//! `main.cpp`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::CONTENT_LENGTH;
use reqwest::{Method, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;

use super::{Adapter, Endpoint, EngineError, Placement, parakeet};
use crate::config::EngineConfig;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    /// A streaming model as parakeet.cpp converts them: nemotron-3.5-asr-streaming-0.6b-*.gguf.
    model: PathBuf,
    #[serde(default = "parakeet::threads")]
    threads: usize,
    /// The GPU for `device = "gpu"`, as ggml names it. Without it, the first one.
    gpu_device: Option<String>,
    /// When a session names none.
    #[serde(default = "english")]
    language: String,
    #[serde(default)]
    extra_args: Vec<String>,
}

fn english() -> String {
    "en".into()
}

/// It becomes part of an address.
fn is_language(text: &str) -> bool {
    (1..=20).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub struct ParakeetLive {
    options: Options,
    slots: usize,
}

impl ParakeetLive {
    pub fn new(config: &EngineConfig, base: &Path) -> Result<ParakeetLive> {
        let mut options: Options = config.options.clone().try_into()?;
        ensure!(options.threads >= 1, "threads must be at least 1");
        ensure!(is_language(&options.language), "language has to be a code such as en or en-US");
        options.model = base.join(&options.model);
        Ok(ParakeetLive { options, slots: config.slots })
    }
}

async fn ask(request: RequestBuilder) -> Result<Value, EngineError> {
    let response = request.send().await?;
    let status = response.status();
    if status == 400 {
        // Only a language it doesn't know: the rest of what it's sent is ours.
        return Err(EngineError::Rejected(parakeet::why(response).await.to_string()));
    }
    if !status.is_success() {
        return Err(parakeet::why(response).await);
    }
    Ok(response.json().await?)
}

fn text_in(answer: &Value) -> Result<String, EngineError> {
    let text = answer["text"].as_str().ok_or_else(|| EngineError::Failed("its answer has no text".into()))?;
    Ok(text.to_owned())
}

/// A question without a body has to say so, or the engine waits 5 seconds for one.
fn to(engine: &Endpoint, method: Method, path: &str) -> RequestBuilder {
    engine.http.request(method, format!("{}/sessions{path}", engine.url)).header(CONTENT_LENGTH, 0)
}

#[async_trait]
impl Adapter for ParakeetLive {
    fn can_speak(&self) -> bool {
        false
    }

    fn can_transcribe_live(&self) -> bool {
        true
    }

    fn arguments(&self, port: u16, _: Placement, instance: &str) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["--model".into(), self.options.model.clone().into()];
        let (port, threads, slots) = (port.to_string(), self.options.threads.to_string(), self.slots.to_string());
        let more = ["--host", "127.0.0.1", "--port", &port, "--threads", &threads, "--sessions", &slots];
        args.extend(more.map(OsString::from));
        args.extend(["--instance", instance].map(OsString::from));
        args.extend(self.options.extra_args.iter().map(OsString::from));
        args
    }

    fn environment(&self, placement: Placement, _: &str) -> Vec<(OsString, OsString)> {
        parakeet::device(placement, self.options.gpu_device.as_deref())
    }

    async fn is_ready(&self, engine: &Endpoint) -> bool {
        // It only listens once the model is loaded.
        let request = engine.http.get(format!("{}/health", engine.url)).timeout(Duration::from_secs(3));
        let Ok(response) = request.send().await else { return false };
        let body: Value = response.json().await.unwrap_or_default();
        if body["instance"] != engine.instance {
            return false;
        }
        // The first sound takes it longer, so that is silence and not somebody's.
        let first = async {
            let session = self.begin_live(engine, None).await?;
            let heard = self.hear_live(engine, &session, vec![0; 64_000].into()).await;
            self.end_live(engine, &session).await?;
            heard
        };
        match tokio::time::timeout(Duration::from_secs(60), first).await {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                tracing::warn!("parakeet-live can't listen yet: {e}");
                false
            }
            Err(_) => false,
        }
    }

    async fn is_alive(&self, engine: &Endpoint) -> bool {
        let request = engine.http.get(format!("{}/health", engine.url)).timeout(Duration::from_secs(10));
        request.send().await.is_ok_and(|r| r.status().is_success())
    }

    fn live_language(&self) -> &str {
        &self.options.language
    }

    async fn begin_live(&self, engine: &Endpoint, language: Option<&str>) -> Result<String, EngineError> {
        let language = language.unwrap_or(&self.options.language);
        if !is_language(language) {
            return Err(EngineError::Rejected("the language has to be a code such as en or en-US".into()));
        }
        let answer = ask(to(engine, Method::POST, &format!("?language={language}"))).await?;
        let id = answer["id"].as_str().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
        Ok(id.ok_or_else(|| EngineError::Failed("it began no session".into()))?.to_owned())
    }

    async fn hear_live(&self, engine: &Endpoint, session: &str, sound: Bytes) -> Result<String, EngineError> {
        let request = engine.http.post(format!("{}/sessions/{session}/sound", engine.url));
        text_in(&ask(request.body(sound)).await?)
    }

    async fn finish_live(&self, engine: &Endpoint, session: &str) -> Result<String, EngineError> {
        text_in(&ask(to(engine, Method::POST, &format!("/{session}/finish"))).await?)
    }

    async fn end_live(&self, engine: &Endpoint, session: &str) -> Result<(), EngineError> {
        ask(to(engine, Method::DELETE, &format!("/{session}"))).await.map(|_| ())
    }

    fn log_filter(&self) -> fn(&str) -> bool {
        // Only what it is known to print, as for recordings.
        |line| line.starts_with("parakeet-live: ") || parakeet::may_be_logged(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(more: &str) -> Result<ParakeetLive> {
        let text = format!("adapter = 'parakeet-live'\nprogram = 'x'\nmodel = 'm.gguf'\nslots = 2\n{more}");
        ParakeetLive::new(&toml::from_str(&text).unwrap(), Path::new("base"))
    }

    #[test]
    fn arguments() {
        let a = adapter("threads = 6\nextra_args = ['--x']").unwrap();
        let args = a.arguments(81, Placement::Cpu, "id");
        let shown = args.iter().map(|a| a.to_string_lossy().replace('\\', "/")).collect::<Vec<_>>().join(" ");
        let common = "--model base/m.gguf --host 127.0.0.1 --port 81 --threads 6 --sessions 2 --instance id --x";
        assert_eq!(shown, common);
        assert_eq!(a.environment(Placement::Cpu, "id"), [("PARAKEET_DEVICE".into(), "cpu".into())]);
    }

    #[test]
    fn mistakes_are_errors() {
        for wrong in ["thread = 8", "threads = 0", "language = 'en&x=1'", "language = ''"] {
            assert!(adapter(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn what_was_heard_isnt_logged() {
        let may = adapter("").unwrap().log_filter();
        assert!(may("parakeet-live: can't load the model: x") && may("ggml_init: x"));
        assert!(!may("Call the plumber.") && !may("heard: parakeet-live: x"));
    }
}
