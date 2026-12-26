//! ZONOS3-Mini's ggml server, `zonos3-server`. Checked against its version of December 24, 2026
//! (commit 9d9dfaa).
//!
//! It copies a voice from the sound alone, without a transcript. It speaks 44.1 kHz float, which is
//! turned into 24 kHz, 16-bit here. It reads recordings with ffmpeg, which has to be installed.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Adapter, Endpoint, EngineError, Limits, PcmStream, Placement, SpeechRequest, one_sound};
use crate::audio::{RATE, Resampler};
use crate::config::EngineConfig;
use crate::voices::{Prepared, Recording};

const REFERENCE: &str = "reference.wav";
/// The rate of the sound it makes.
const ITS_RATE: u32 = 44_100;
/// It stops after 133 seconds of sound without saying so, so longer text is spoken in parts. Counted
/// in bytes: in scripts with several bytes to a letter, a letter also takes longer to say.
const PART: usize = 1000;
/// Voices are kept per session. All of ours are in one.
const SESSION: (&str, &str) = ("X-TTS-Session-ID", "syrinx");
/// The fields of a request it understands besides the text and the voice, with its names for them.
const OPTIONS: [(&str, &str); 9] = [
    ("seed", "seed"),
    ("temperature", "temperature"),
    ("top_k", "topk"),
    ("top_p", "top_p"),
    ("min_p", "min_p"),
    ("repetition_penalty", "repetition_penalty"),
    ("condition_values", "condition_values"),
    ("condition_buckets", "condition_buckets"),
    ("text_normalization", "text_normalization"),
];
/// The languages Qwen calls by name, so that a client can send either model the same request.
const LANGUAGES: [(&str, &str); 10] = [
    ("chinese", "cmn"),
    ("english", "en_us"),
    ("french", "fr_fr"),
    ("german", "de"),
    ("italian", "it"),
    ("japanese", "ja"),
    ("korean", "ko"),
    ("portuguese", "pt_br"),
    ("russian", "ru"),
    ("spanish", "es"),
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    /// backbone-ptq.gguf. The engine finds the other two beside it.
    model: PathBuf,
    /// The decoder: zac-keep2.gguf.
    codec: Option<PathBuf>,
    /// spk-encoder.gguf.
    speaker_encoder: Option<PathBuf>,
    /// Where ffmpeg is, if it isn't on the PATH.
    ffmpeg: Option<PathBuf>,
    /// The language when a request names none.
    #[serde(default = "english")]
    language: String,
    #[serde(default = "sixty")]
    max_reference_seconds: f64,
    #[serde(default)]
    extra_args: Vec<String>,
}

fn english() -> String {
    "en_us".into()
}

fn sixty() -> f64 {
    60.0
}

pub struct Zonos3 {
    options: Options,
    slots: usize,
    /// What the running engine calls each voice, and which run of it that is.
    voices: Mutex<(String, HashMap<String, String>)>,
}

impl Zonos3 {
    pub fn new(config: &EngineConfig, base: &Path) -> Result<Zonos3> {
        let mut options: Options = config.options.clone().try_into()?;
        options.model = base.join(&options.model);
        for path in [&mut options.codec, &mut options.speaker_encoder, &mut options.ffmpeg].into_iter().flatten() {
            *path = base.join(&*path);
        }
        Ok(Zonos3 { options, slots: config.slots, voices: Mutex::default() })
    }

    fn language(&self, asked: Option<&Value>) -> String {
        let asked = asked.and_then(Value::as_str).map(|l| l.trim().to_lowercase());
        let language = asked.filter(|l| !l.is_empty() && l != "auto").unwrap_or(self.options.language.to_lowercase());
        LANGUAGES.iter().find(|(name, _)| *name == language).map_or(language, |(_, code)| (*code).to_owned())
    }
}

/// The engine only answers requests that carry this run's name.
fn ours(request: RequestBuilder, engine: &Endpoint) -> RequestBuilder {
    request.bearer_auth(&engine.instance).header(SESSION.0, SESSION.1)
}

/// The message in an error answer: `{"detail": "..."}`, or a list of what is wrong with the fields.
async fn why(response: reqwest::Response) -> EngineError {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    let message = match &body["detail"] {
        Value::String(m) => m.chars().take(300).collect(),
        Value::Array(all) if !all.is_empty() => {
            let field = all[0]["loc"].as_array().and_then(|l| l.last()).and_then(Value::as_str).unwrap_or("a field");
            format!("{field}: {}", all[0]["msg"].as_str().unwrap_or("isn't right"))
        }
        _ => format!("it answered {status}"),
    };
    if status.is_client_error() { EngineError::Rejected(message) } else { EngineError::Failed(message) }
}

/// Cut text into parts of at most `limit` bytes: after a sentence if there is one, or else a word.
fn parts(text: &str, limit: usize) -> VecDeque<String> {
    let mut parts = VecDeque::new();
    let mut rest = text.trim();
    while rest.len() > limit {
        let window = &rest[..rest.floor_char_boundary(limit)];
        let (mut sentence, mut word) = (None, None);
        let mut before = ' ';
        for (at, c) in window.char_indices() {
            if "。！？".contains(c) || c == '\n' {
                sentence = Some(at + c.len_utf8());
            } else if c.is_whitespace() {
                word = Some(at);
                if ".!?…".contains(before) {
                    sentence = word;
                }
            }
            // A quotation mark or bracket after the end still belongs to the sentence.
            if !"\"')]”’»".contains(c) {
                before = c;
            }
        }
        // A very short part would sound clipped.
        let cut = sentence.filter(|&s| s >= limit / 4).or(word.filter(|&w| w > 0)).unwrap_or(window.len());
        let (part, after) = rest.split_at(cut);
        parts.push_back(part.trim().to_owned());
        rest = after.trim();
    }
    if !rest.is_empty() {
        parts.push_back(rest.to_owned());
    }
    parts.retain(|p| !p.is_empty());
    parts
}

/// Speech in progress, one part of the text after the other.
struct Speech {
    request: RequestBuilder,
    body: Map<String, Value>,
    parts: VecDeque<String>,
    now: Option<reqwest::Response>,
    /// The start of a number that the last piece ended in.
    cut: Vec<u8>,
    resampler: Resampler,
}

impl Speech {
    async fn ask(&mut self) -> Result<bool, EngineError> {
        let Some(part) = self.parts.pop_front() else { return Ok(false) };
        self.body.insert("text".into(), part.into());
        let request = self.request.try_clone().expect("it has no body yet");
        let response = request.json(&self.body).send().await?;
        if !response.status().is_success() {
            return Err(why(response).await);
        }
        self.cut.clear();
        self.now = Some(response);
        Ok(true)
    }

    /// The next piece as 24 kHz, 16-bit; `None` at the end.
    async fn next(&mut self) -> Result<Option<Bytes>, EngineError> {
        loop {
            let Some(now) = &mut self.now else { return Ok(None) };
            let Some(piece) = now.chunk().await? else {
                self.now = None;
                if self.ask().await? {
                    continue;
                }
                return Ok(Some(self.resampler.finish().into()));
            };
            self.cut.extend_from_slice(&piece);
            let whole = self.cut.len() / 4 * 4;
            let samples: Vec<f32> = self.cut.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            self.cut.drain(..whole);
            let sound = self.resampler.push(&samples);
            if !sound.is_empty() {
                return Ok(Some(sound.into()));
            }
        }
    }
}

#[async_trait]
impl Adapter for Zonos3 {
    fn limits(&self) -> Limits {
        Limits { can_clone: true, needs_transcript: false, max_reference_seconds: self.options.max_reference_seconds }
    }

    fn arguments(&self, port: u16, placement: Placement, _: &str) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![self.options.model.clone().into()];
        for (flag, path) in [("--zac", &self.options.codec), ("--spk-encoder", &self.options.speaker_encoder)] {
            if let Some(path) = path {
                args.extend([flag.into(), path.clone().into()]);
            }
        }
        let (port, slots) = (port.to_string(), self.slots.to_string());
        let more = ["--host", "127.0.0.1", "--port", &port, "--batch", &slots, "--zac-threads", &slots];
        args.extend(more.map(OsString::from));
        // With --gpu it uses the CPU when it finds no GPU. Without either it wouldn't look for one.
        args.push(if placement == Placement::Cpu { "--cpu" } else { "--gpu" }.into());
        args.extend(self.options.extra_args.iter().map(OsString::from));
        args
    }

    fn environment(&self, _: Placement, instance: &str) -> Vec<(OsString, OsString)> {
        let mut vars = vec![("ZONOS3_ACCESS_TOKEN".into(), instance.into())];
        if let Some(ffmpeg) = &self.options.ffmpeg {
            vars.push(("ZONOS3_FFMPEG".into(), ffmpeg.clone().into()));
        }
        vars
    }

    async fn is_ready(&self, engine: &Endpoint) -> bool {
        // It only listens once the model is loaded. Refusing a request without the token shows that
        // it's not another program on the port, which might say yes to anything.
        let url = format!("{}/v2/health", engine.url);
        let ask = || engine.http.get(&url).timeout(Duration::from_secs(3));
        ours(ask(), engine).send().await.is_ok_and(|r| r.status().is_success())
            && ask().send().await.is_ok_and(|r| r.status() == 403)
    }

    async fn is_alive(&self, engine: &Endpoint) -> bool {
        let request = engine.http.get(format!("{}/v2/health", engine.url)).timeout(Duration::from_secs(10));
        ours(request, engine).send().await.is_ok_and(|r| r.status().is_success())
    }

    fn recipe(&self) -> &str {
        "zonos3 1"
    }

    fn prepare(&self, recordings: &[Recording]) -> Result<BTreeMap<String, Vec<u8>>> {
        Ok([(REFERENCE.to_owned(), one_sound(recordings)?.to_wav())].into())
    }

    async fn load_voice(&self, engine: &Endpoint, name: &str, voice: &Prepared) -> Result<(), EngineError> {
        let file = voice.files.get(REFERENCE).map(Vec::as_slice).unwrap_or_default();
        let body = json!({"label": "voice", "speaker_audio_base64": STANDARD.encode(file)});
        let url = format!("{}/v2/speakers", engine.url);
        let response = ours(engine.http.post(&url), engine).json(&body).send().await?;
        if !response.status().is_success() {
            return Err(why(response).await);
        }
        let made: Value = response.json().await?;
        let id = made["id"].as_str().ok_or_else(|| EngineError::Failed("it gave the voice no id".into()))?;
        // It only studies the voice when that is needed. Asking for the result makes that now.
        let response = ours(engine.http.get(format!("{url}/{id}/embedding")), engine).send().await?;
        if !response.status().is_success() {
            return Err(why(response).await);
        }
        let mut voices = self.voices.lock().unwrap();
        if voices.0 != engine.instance {
            *voices = (engine.instance.clone(), HashMap::new());
        }
        voices.1.insert(name.to_owned(), id.to_owned());
        Ok(())
    }

    /// It has no way to forget one voice. Without its id it can't be used, and it's gone when the
    /// engine stops.
    async fn unload_voice(&self, _: &Endpoint, name: &str) -> Result<(), EngineError> {
        self.voices.lock().unwrap().1.remove(name);
        Ok(())
    }

    async fn speak(&self, engine: &Endpoint, request: SpeechRequest<'_>) -> Result<PcmStream, EngineError> {
        let id = {
            let voices = self.voices.lock().unwrap();
            voices.1.get(request.voice).filter(|_| voices.0 == engine.instance).cloned()
        };
        let id = id.ok_or_else(|| EngineError::Failed("it wasn't given the voice".into()))?;
        let mut body = Map::new();
        for (theirs, its) in OPTIONS {
            if let Some(value) = request.options.get(theirs).filter(|v| !v.is_null()) {
                body.insert(its.into(), value.clone());
            }
        }
        body.insert("language".into(), self.language(request.options.get("language")).into());
        body.insert("speaker_embedding_id".into(), id.into());
        body.insert("speaker_mode".into(), "embedding".into());
        body.insert("stream".into(), true.into());
        let mut speech = Speech {
            request: ours(engine.http.post(format!("{}/v2/generate", engine.url)), engine),
            body,
            parts: parts(request.text, PART),
            now: None,
            cut: Vec::new(),
            resampler: Resampler::new(ITS_RATE, RATE),
        };
        speech.ask().await?;
        Ok(stream::try_unfold(speech, |mut s| async move { Ok(s.next().await?.map(|piece| (piece, s))) }).boxed())
    }

    fn log_filter(&self) -> fn(&str) -> bool {
        // Only what it is known to print. Its text rules could quote the text when they fail.
        |line| {
            let known = ["zonos3", "zac:", "spk:", "audio:", "worker:", "error:", "failed to load"];
            known.iter().any(|k| line.starts_with(k)) || line.contains("error while loading shared libraries")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(more: &str) -> Zonos3 {
        let text = format!("adapter = 'zonos3'\nprogram = 'x'\nmodel = 'b.gguf'\n{more}");
        Zonos3::new(&toml::from_str(&text).unwrap(), Path::new("base")).unwrap()
    }

    #[test]
    fn arguments() {
        let show = |a: &Zonos3, p| {
            let args = a.arguments(81, p, "id");
            args.iter().map(|a| a.to_string_lossy().replace('\\', "/")).collect::<Vec<_>>().join(" ")
        };
        let common = "--host 127.0.0.1 --port 81 --batch 1 --zac-threads 1";
        assert_eq!(show(&adapter(""), Placement::Cpu), format!("base/b.gguf {common} --cpu"));
        assert_eq!(show(&adapter("codec = 'z'"), Placement::Best), format!("base/b.gguf --zac base/z {common} --gpu"));
    }

    #[test]
    fn languages() {
        let a = adapter("language = 'en_gb'");
        for (asked, is) in [(json!("English"), "en_us"), (json!("auto"), "en_gb"), (json!(null), "en_gb")] {
            assert_eq!(a.language(Some(&asked)), is);
        }
        assert_eq!(a.language(Some(&json!("NL"))), "nl");
        assert_eq!(a.language(None), "en_gb");
    }

    #[test]
    fn long_text_is_cut_between_sentences() {
        assert_eq!(parts(" Hello there. ", 40), ["Hello there."]);
        assert_eq!(
            parts("He said \"Go now.\" Then 3.5 more left us.", 25),
            ["He said \"Go now.\"", "Then 3.5 more left us."]
        );
        assert_eq!(parts("one two three four", 10), ["one two", "three four"]);
        assert_eq!(parts("aaaaaaaaaaaa", 5), ["aaaaa", "aaaaa", "aa"]);
        assert_eq!(parts("你好。再见。", 10), ["你好。", "再见。"]);
        let long = "Every word of this has to be said, once. ".repeat(100);
        let cut = parts(&long, PART);
        assert!(cut.iter().all(|p| p.len() <= PART && p.ends_with("once.")));
        assert_eq!(cut.into_iter().collect::<Vec<_>>().join(" "), long.trim());
    }
}
