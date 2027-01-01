//! parakeet.cpp's `parakeet-server`, running NVIDIA's Parakeet, which turns speech into text. Checked
//! against its version of November 25, 2026 (commit 01abde8).
//!
//! It reads WAV only, and listens to all of it at once: five minutes take it 6 GB of memory. So a long
//! recording goes to it in pieces. That also lets it stop when the client hangs up, which it can't do
//! itself: it only finishes the piece it has.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{Adapter, Endpoint, EngineError, Placement};
use crate::audio::Sound;
use crate::config::EngineConfig;
use crate::recording::RATE;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    /// A Parakeet model as parakeet.cpp converts them: tdt-0.6b-v2-*.gguf.
    model: PathBuf,
    /// Processor threads for each request.
    #[serde(default = "threads")]
    threads: usize,
    /// The GPU for `device = "gpu"`, as ggml names it. Without it, the first one.
    gpu_device: Option<String>,
    /// Where ffmpeg is, if it isn't on the PATH.
    ffmpeg: Option<PathBuf>,
    #[serde(default)]
    extra_args: Vec<String>,
}

/// More than the machine has would make it many times slower.
pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().min(8))
}

/// The longest piece, and the part at its end in which to look for a pause.
const PIECE_SECONDS: usize = 30;
const PAUSE_WITHIN_SECONDS: usize = 10;

/// Cut a recording where it's quiet, and so hopefully between two words.
fn pieces(sound: &Sound) -> Vec<&[i16]> {
    let rate = sound.rate as usize;
    let step = (rate / 10).max(1);
    let mut rest = &sound.samples[..];
    let mut pieces = Vec::new();
    while rest.len() > PIECE_SECONDS * rate {
        let from = (PIECE_SECONDS - PAUSE_WITHIN_SECONDS) * rate;
        // Each stretch is two steps long, so the middle of the quietest one is a step after its start.
        let loudness = |at: &usize| rest[*at..at + 2 * step].iter().map(|s| u64::from(s.unsigned_abs())).sum::<u64>();
        let quietest = (from..=PIECE_SECONDS * rate - 2 * step).step_by(step).min_by_key(loudness);
        let (piece, more) = rest.split_at(quietest.unwrap_or(from) + step);
        pieces.push(piece);
        rest = more;
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

pub struct Parakeet {
    options: Options,
    slots: usize,
}

impl Parakeet {
    pub fn new(config: &EngineConfig, base: &Path) -> Result<Parakeet> {
        let mut options: Options = config.options.clone().try_into()?;
        ensure!(options.threads >= 1, "threads must be at least 1");
        options.model = base.join(&options.model);
        options.ffmpeg = options.ffmpeg.map(|f| base.join(f));
        Ok(Parakeet { options, slots: config.slots })
    }

    async fn listen(&self, engine: &Endpoint, piece: Sound) -> Result<String, EngineError> {
        let file = Part::bytes(piece.to_wav()).file_name("recording.wav");
        let form = Form::new().text("response_format", "json").part("file", file);
        let url = format!("{}/v1/audio/transcriptions", engine.url);
        let response = engine.http.post(url).multipart(form).send().await?;
        if !response.status().is_success() {
            return Err(why(response).await);
        }
        let body: Value = response.json().await?;
        let text = body["text"].as_str().ok_or_else(|| EngineError::Failed("its answer has no text".into()))?;
        Ok(text.trim().to_owned())
    }
}

/// The message in an error answer, which has the shape of OpenAI's. Never the client's fault: the request
/// is ours.
pub async fn why(response: reqwest::Response) -> EngineError {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    EngineError::Failed(match body["error"]["message"].as_str() {
        Some(m) => m.chars().take(300).collect(),
        None => format!("it answered {status}"),
    })
}

/// Tells parakeet.cpp where to run.
pub fn device(placement: Placement, gpu: Option<&str>) -> Vec<(OsString, OsString)> {
    let device = match placement {
        Placement::Cpu => Some("cpu"),
        Placement::Gpu => gpu,
        Placement::Best => None,
    };
    device.map(|d| ("PARAKEET_DEVICE".into(), d.into())).into_iter().collect()
}

/// What parakeet.cpp's programs are known to print. They don't print what they heard, and should they ever,
/// that won't get into the log.
pub fn may_be_logged(line: &str) -> bool {
    let known = ["parakeet-server: ", "[parakeet] ", "ggml", "usage:", "unknown arg:", "missing value for"];
    known.iter().any(|k| line.starts_with(k)) || line.contains("error while loading shared libraries")
}

#[async_trait]
impl Adapter for Parakeet {
    fn can_speak(&self) -> bool {
        false
    }

    fn can_transcribe(&self) -> bool {
        true
    }

    fn arguments(&self, port: u16, _: Placement, _: &str) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["--model".into(), self.options.model.clone().into()];
        let (port, threads, slots) = (port.to_string(), self.options.threads.to_string(), self.slots.to_string());
        let more = ["--host", "127.0.0.1", "--port", &port, "--threads", &threads, "--concurrency", &slots];
        args.extend(more.map(OsString::from));
        args.extend(self.options.extra_args.iter().map(OsString::from));
        args
    }

    async fn is_ready(&self, engine: &Endpoint) -> bool {
        // It only listens once the model is loaded. Another program on the port could have such a health
        // check too, but wouldn't ask for the file in these words.
        if !self.is_alive(engine).await {
            return false;
        }
        let empty = Form::new().text("response_format", "json");
        let request = engine.http.post(format!("{}/v1/audio/transcriptions", engine.url)).multipart(empty);
        let Ok(response) = request.timeout(Duration::from_secs(3)).send().await else { return false };
        let refused = response.status() == 400;
        let body: Value = response.json().await.unwrap_or_default();
        if !refused || body["error"]["message"] != "missing required field 'file'" {
            return false;
        }
        // The first recording can take it many seconds, so that is a second of silence and not somebody's.
        let silence = Sound { rate: RATE, samples: vec![0; RATE as usize] };
        let first = tokio::time::timeout(Duration::from_secs(60), self.listen(engine, silence)).await;
        match first {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                tracing::warn!("parakeet can't listen yet: {e}");
                false
            }
            Err(_) => false,
        }
    }

    async fn is_alive(&self, engine: &Endpoint) -> bool {
        let request = engine.http.get(format!("{}/health", engine.url)).timeout(Duration::from_secs(10));
        request.send().await.is_ok_and(|r| r.status().is_success())
    }

    fn environment(&self, placement: Placement, _: &str) -> Vec<(OsString, OsString)> {
        device(placement, self.options.gpu_device.as_deref())
    }

    fn ffmpeg(&self) -> &Path {
        self.options.ffmpeg.as_deref().unwrap_or(Path::new("ffmpeg"))
    }

    async fn transcribe(&self, engine: &Endpoint, sound: Sound, _: &Map<String, Value>) -> Result<String, EngineError> {
        // It has no use for the other fields: it ignores `prompt`, and knows the language itself.
        let mut heard = Vec::new();
        for piece in pieces(&sound) {
            let text = self.listen(engine, Sound { rate: sound.rate, samples: piece.to_vec() }).await?;
            if !text.is_empty() {
                heard.push(text);
            }
        }
        Ok(heard.join(" "))
    }

    fn log_filter(&self) -> fn(&str) -> bool {
        may_be_logged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(more: &str) -> Result<Parakeet> {
        let text = format!("adapter = 'parakeet'\nprogram = 'x'\nmodel = 'm.gguf'\nslots = 2\n{more}");
        Parakeet::new(&toml::from_str(&text).unwrap(), Path::new("base"))
    }

    #[test]
    fn arguments() {
        let a = adapter("threads = 6\nextra_args = ['--x']\ngpu_device = 'CUDA0'").unwrap();
        let args = a.arguments(81, Placement::Cpu, "id");
        let shown = args.iter().map(|a| a.to_string_lossy().replace('\\', "/")).collect::<Vec<_>>().join(" ");
        let common = "--model base/m.gguf --host 127.0.0.1 --port 81 --threads 6 --concurrency 2 --x";
        assert_eq!(shown, common);
        let device = |p| a.environment(p, "id").first().map(|(_, v)| v.to_string_lossy().into_owned());
        assert_eq!((device(Placement::Cpu), device(Placement::Gpu)), (Some("cpu".into()), Some("CUDA0".into())));
        assert_eq!(device(Placement::Best), None);
        assert!(adapter("").unwrap().options.threads >= 1);
    }

    #[test]
    fn long_recordings_are_cut_where_it_is_quiet() {
        let second = RATE as usize;
        let mut samples = vec![1000i16; 70 * second];
        samples[24 * second..][..second / 2].fill(3);
        samples[10 * second..][..second].fill(0); // quieter, but it would make a needlessly short piece
        let sound = Sound { rate: RATE, samples };
        let cut = pieces(&sound);
        assert!((24 * second..=24 * second + second / 2).contains(&cut[0].len()), "{}", cut[0].len());
        assert!(cut.len() == 3 && cut.iter().all(|p| p.len() <= PIECE_SECONDS * second));
        assert_eq!(cut.concat(), sound.samples);
        assert_eq!(pieces(&Sound { rate: RATE, samples: vec![1; 30 * second] }).len(), 1);
        assert!(pieces(&Sound { rate: RATE, samples: vec![] }).is_empty());
    }

    #[test]
    fn mistakes_are_errors() {
        assert!(adapter("thread = 8").err().unwrap().to_string().contains("thread"));
        assert!(adapter("threads = 0").is_err());
    }

    #[test]
    fn what_was_heard_isnt_logged() {
        let may = adapter("").unwrap().log_filter();
        assert!(may("parakeet-server: failed to bind 127.0.0.1:81") && may("[parakeet] gguf open failed: x"));
        assert!(!may("Are my servers up?") && !may("heard: parakeet-server: x"));
    }
}
