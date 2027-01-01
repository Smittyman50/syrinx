//! Stands in for the engines in the tests: the same flags and answers, no model. It is qwentts.cpp's
//! tts-server, or ZONOS3-Mini's zonos3-server when the first argument is a file, as that one wants it, or
//! parakeet.cpp's parakeet-server when it's told a number of threads, or parakeet-live when it's told a number
//! of sessions.
//!
//! The "model" is a JSON file that says how to behave; it's read again for every request. What
//! happens is written to a file next to it, `<model>.log`.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router, body::Body};
use base64::Engine as _;
use futures_util::stream;
use serde_json::{Value, json};

struct Fake {
    model: String,
    alias: String,
    voices: Mutex<BTreeMap<String, Value>>,
}

impl Fake {
    fn control(&self, key: &str) -> Value {
        let text = std::fs::read_to_string(&self.model).unwrap_or_default();
        serde_json::from_str::<Value>(&text).unwrap_or_default()[key].clone()
    }

    fn log(&self, line: &str) {
        let path = format!("{}.log", self.model);
        let mut file = std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }
}

fn error(status: u16, message: &str) -> Response {
    let body = json!({"error": {"message": message, "type": "server_error"}});
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).is_some_and(|a| !a.starts_with("--")) {
        return zonos::main().await;
    }
    if std::env::args().any(|a| a == "--sessions") {
        return parakeet_live::main().await;
    }
    if std::env::args().any(|a| a == "--threads") {
        return parakeet::main().await;
    }
    let mut args = BTreeMap::new();
    let mut words = std::env::args().skip(1);
    while let Some(flag) = words.next() {
        let known = ["--model", "--codec", "--device", "--alias", "--host", "--port", "--lang", "--max-batch"];
        let value = words.next();
        if !known.contains(&flag.as_str()) || value.is_none() {
            eprintln!("Usage: tts-server --model <gguf> --codec <gguf> [options]");
            std::process::exit(1);
        }
        args.insert(flag, value.unwrap());
    }
    let fake =
        Arc::new(Fake { model: args["--model"].clone(), alias: args["--alias"].clone(), voices: Mutex::default() });
    let device = args.get("--device").map_or("best", String::as_str);
    fake.log(&format!("start {device} {}", std::process::id()));
    if fake.control("no_gpu") == true && device != "CPU" {
        eprintln!("[Load] FATAL: out of GPU memory");
        std::process::exit(1);
    }
    tokio::time::sleep(Duration::from_millis(fake.control("load_ms").as_u64().unwrap_or(0))).await;

    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/v1/models", get(|State(f): State<Arc<Fake>>| async move { Json(json!({"data": [{"id": f.alias}]})) }))
        .route("/v1/audio/voices", post(register))
        .route("/v1/audio/voices/{name}", delete(remove))
        .route("/v1/audio/speech", post(speak))
        .layer(axum::extract::DefaultBodyLimit::max(32 << 20))
        .with_state(fake);
    let address = format!("{}:{}", args["--host"], args["--port"]);
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn register(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> Response {
    let wav = base64::engine::general_purpose::STANDARD.decode(body["wav_b64"].as_str().unwrap()).unwrap();
    if fake.control("refuse_voices") == true || !wav.starts_with(b"RIFF") {
        return error(400, "cannot decode the WAV payload");
    }
    let name = body["name"].as_str().unwrap().to_owned();
    fake.log(&format!("voice {name} {} {}", wav.len(), body["ref_text"].as_str().unwrap()));
    fake.voices.lock().unwrap().insert(name, body);
    Json(json!({"status": "registered"})).into_response()
}

async fn remove(State(fake): State<Arc<Fake>>, Path(name): Path<String>) -> Response {
    if fake.voices.lock().unwrap().remove(&name).is_none() {
        return error(404, "no registered voice with this name");
    }
    fake.log(&format!("forget {name}"));
    Json(json!({"status": "deleted"})).into_response()
}

async fn speak(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> Response {
    let known = fake.voices.lock().unwrap().contains_key(body["voice"].as_str().unwrap());
    fake.log(&format!("speak {body}"));
    let mode = fake.control("speech").as_str().unwrap_or("ok").to_owned();
    match mode.as_str() {
        "refuse" => return error(502, "synthesis failed"),
        // How versions before December 2026 answered an unknown voice.
        "silent" => return Body::empty().into_response(),
        "die" => std::process::exit(3),
        "hang" => std::future::pending::<()>().await,
        _ if !known => return error(400, "unknown voice"),
        _ => {}
    }

    /// Notes when the client hangs up before the end.
    struct Progress(Arc<Fake>, u64, u64);
    impl Drop for Progress {
        fn drop(&mut self) {
            let how = if self.1 == self.2 { "finished" } else { "stopped" };
            self.0.log(&format!("{how} after {}", self.1));
        }
    }
    let pieces = fake.control("pieces").as_u64().unwrap_or(5);
    let first = Duration::from_millis(fake.control("first_ms").as_u64().unwrap_or(0));
    let gap = Duration::from_millis(fake.control("gap_ms").as_u64().unwrap_or(0));
    let sound = stream::unfold(Progress(fake, 0, pieces), move |mut p| {
        let cut = mode == "cut";
        async move {
            if p.1 == p.2 {
                return None;
            }
            tokio::time::sleep(if p.1 > 0 { gap } else { first }).await;
            if cut && p.1 == 2 {
                return Some((Err(std::io::Error::other("cut")), p));
            }
            p.1 += 1;
            // The first two are cut in the middle of a sample.
            let size = match p.1 {
                1 => 1999,
                2 => 2001,
                _ => 2000,
            };
            Some((Ok(vec![7u8; size]), p))
        }
    });
    Body::from_stream(sound).into_response()
}

mod zonos {
    use super::*;
    use axum::http::HeaderMap;

    /// The rate and the pitch of what it says: a tone, as 32-bit float.
    const RATE: f32 = 44_100.0;
    const HERTZ: f32 = 1_000.0;

    pub async fn main() {
        let mut words = std::env::args().skip(1);
        let model = words.next().unwrap();
        let (mut args, mut device) = (BTreeMap::new(), "none");
        while let Some(flag) = words.next() {
            match flag.as_str() {
                "--cpu" => device = "CPU",
                "--gpu" => device = "GPU",
                "--zac" | "--spk-encoder" | "--host" | "--port" | "--batch" | "--zac-threads" => {
                    args.insert(flag, words.next().unwrap());
                }
                _ => std::process::exit(1),
            }
        }
        let alias = std::env::var("ZONOS3_ACCESS_TOKEN").unwrap();
        let fake = Arc::new(Fake { model, alias, voices: Mutex::default() });
        fake.log(&format!("start {device} {}", std::process::id()));
        tokio::time::sleep(Duration::from_millis(fake.control("load_ms").as_u64().unwrap_or(0))).await;
        let app = Router::new()
            .route("/v2/health", get(|| async { Json(json!({"status": "ok"})) }))
            .route("/v2/speakers", post(add))
            .route("/v2/speakers/{id}/embedding", get(embedding))
            .route("/v2/generate", post(generate))
            .layer(axum::extract::DefaultBodyLimit::max(32 << 20))
            .layer(axum::middleware::from_fn_with_state(fake.clone(), guard))
            .with_state(fake);
        let address = format!("{}:{}", args["--host"], args["--port"]);
        axum::serve(tokio::net::TcpListener::bind(address).await.unwrap(), app).await.unwrap();
    }

    fn refuse(status: u16, detail: Value) -> Response {
        (StatusCode::from_u16(status).unwrap(), Json(json!({"detail": detail}))).into_response()
    }

    async fn guard(
        State(fake): State<Arc<Fake>>,
        headers: HeaderMap,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> Response {
        if headers.get("authorization").is_none_or(|v| *v != format!("Bearer {}", fake.alias)) {
            return (StatusCode::FORBIDDEN, "Access denied").into_response();
        }
        next.run(request).await
    }

    async fn add(State(fake): State<Arc<Fake>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
        if !headers.contains_key("x-tts-session-id") {
            return refuse(400, json!("Cached speaker operations require the X-TTS-Session-ID header."));
        }
        let wav = body["speaker_audio_base64"].as_str().unwrap();
        let wav = base64::engine::general_purpose::STANDARD.decode(wav).unwrap();
        let id = {
            let mut voices = fake.voices.lock().unwrap();
            let id = format!("spk_{}", voices.len());
            voices.insert(id.clone(), json!(wav.len()));
            id
        };
        fake.log(&format!("voice {id} {}", wav.len()));
        Json(json!({"id": id})).into_response()
    }

    async fn embedding(State(fake): State<Arc<Fake>>, Path(id): Path<String>) -> Response {
        if fake.control("refuse_voices") == true {
            return refuse(400, json!("could not decode the reference audio"));
        }
        Json(json!({"id": id, "embedding": [0.5]})).into_response()
    }

    async fn generate(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> Response {
        fake.log(&format!("speak {body}"));
        if body["seed"].is_string() {
            return refuse(422, json!([{"loc": ["body", "seed"], "msg": "must be an integer", "type": "value_error"}]));
        }
        if !fake.voices.lock().unwrap().contains_key(body["speaker_embedding_id"].as_str().unwrap()) {
            return refuse(400, json!("Unknown cached speaker id."));
        }
        // Half a second for each request, in pieces that end in the middle of a number.
        let sound: Vec<u8> = (0..22_050)
            .flat_map(|i| ((i as f32 * HERTZ / RATE * std::f32::consts::TAU).sin() * 0.5).to_le_bytes())
            .collect();
        let gap = Duration::from_millis(fake.control("gap_ms").as_u64().unwrap_or(0));
        let pieces: Vec<Vec<u8>> = sound.chunks(7001).map(<[u8]>::to_vec).collect();
        let pieces = stream::unfold(pieces.into_iter(), move |mut p| async move {
            tokio::time::sleep(gap).await;
            Some((Ok::<_, std::io::Error>(p.next()?), p))
        });
        Body::from_stream(pieces).into_response()
    }
}

mod parakeet {
    use super::*;
    use axum::extract::Multipart;

    pub async fn main() {
        let mut args = BTreeMap::new();
        let mut words = std::env::args().skip(1);
        while let Some(flag) = words.next() {
            let known = ["--model", "--host", "--port", "--threads", "--concurrency"];
            if !known.contains(&flag.as_str()) {
                eprintln!("unknown arg: {flag}");
                std::process::exit(2);
            }
            args.insert(flag, words.next().unwrap());
        }
        let fake = Arc::new(Fake { model: args["--model"].clone(), alias: String::new(), voices: Mutex::default() });
        let device = std::env::var("PARAKEET_DEVICE").unwrap_or("best".into());
        fake.log(&format!("start {device} {} {}", args["--threads"], std::process::id()));
        tokio::time::sleep(Duration::from_millis(fake.control("load_ms").as_u64().unwrap_or(0))).await;
        let app = Router::new()
            .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
            .route("/v1/audio/transcriptions", post(listen))
            .layer(axum::extract::DefaultBodyLimit::max(32 << 20))
            .with_state(fake);
        let address = format!("{}:{}", args["--host"], args["--port"]);
        axum::serve(tokio::net::TcpListener::bind(address).await.unwrap(), app).await.unwrap();
    }

    /// Hears "text" from the control file, unless the sound is silent.
    async fn listen(State(fake): State<Arc<Fake>>, mut form: Multipart) -> Response {
        let mut file = None;
        while let Some(field) = form.next_field().await.unwrap() {
            if field.name() == Some("file") {
                file = Some(field.bytes().await.unwrap());
            }
        }
        let Some(file) = file else { return error(400, "missing required field 'file'") };
        let Some(sound) = file.strip_prefix(b"RIFF").and_then(|_| file.get(44..)) else {
            return error(400, "could not decode audio; this example accepts WAV uploads only");
        };
        let number = |at: usize, long: usize| file[at..at + long].iter().rev().fold(0, |n, b| n << 8 | u32::from(*b));
        let loudest = sound.as_chunks().0.iter().map(|s| i16::from_le_bytes(*s).unsigned_abs()).max().unwrap_or(0);
        if sound.len() == 32_000 && loudest == 0 {
            fake.log("silence"); // as Syrinx sends first of all
            return Json(json!({"text": ""})).into_response();
        }
        fake.log(&format!(
            "listen {} Hz {} bit {} channel {} bytes",
            number(24, 4),
            number(34, 2),
            number(22, 2),
            sound.len()
        ));
        match fake.control("listening").as_str() {
            Some("refuse") => return error(400, "could not decode audio"),
            Some("break") => return error(500, "internal transcription error"),
            Some("die") => std::process::exit(3),
            Some("hang") => std::future::pending::<()>().await,
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(fake.control("listen_ms").as_u64().unwrap_or(0))).await;
        let text = fake.control("text").as_str().unwrap_or("Are my servers up?").to_owned();
        println!("heard: {text}"); // the real one doesn't say this, and it mustn't get into the log
        fake.log("listened");
        Json(json!({"text": if loudest < 50 { String::new() } else { format!(" {text}") }})).into_response()
    }
}

mod parakeet_live {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::Query;

    #[derive(Default)]
    struct Session {
        bytes: usize,
        loud: usize,
        given: usize,
    }

    struct Live {
        fake: Fake,
        instance: String,
        most: usize,
        sessions: Mutex<BTreeMap<u64, Session>>,
        next: Mutex<u64>,
    }

    pub async fn main() {
        let mut args = BTreeMap::new();
        let mut words = std::env::args().skip(1);
        while let Some(flag) = words.next() {
            let known = ["--model", "--host", "--port", "--threads", "--sessions", "--instance"];
            if !known.contains(&flag.as_str()) {
                eprintln!("unknown arg: {flag}");
                std::process::exit(2);
            }
            args.insert(flag, words.next().unwrap());
        }
        let fake = Fake { model: args["--model"].clone(), alias: String::new(), voices: Mutex::default() };
        let device = std::env::var("PARAKEET_DEVICE").unwrap_or("best".into());
        fake.log(&format!("start {device} {} {}", args["--threads"], std::process::id()));
        tokio::time::sleep(Duration::from_millis(fake.control("load_ms").as_u64().unwrap_or(0))).await;
        let live = Arc::new(Live {
            fake,
            instance: args["--instance"].clone(),
            most: args["--sessions"].parse().unwrap(),
            sessions: Mutex::default(),
            next: Mutex::new(1),
        });
        let health = |State(live): State<Arc<Live>>| async move { Json(json!({"instance": live.instance})) };
        let app = Router::new()
            .route("/health", get(health))
            .route("/sessions", post(begin))
            .route("/sessions/{id}", delete(end))
            .route("/sessions/{id}/sound", post(sound))
            .route("/sessions/{id}/finish", post(finish))
            .layer(axum::middleware::from_fn(says_how_long))
            .with_state(live);
        let address = format!("{}:{}", args["--host"], args["--port"]);
        axum::serve(tokio::net::TcpListener::bind(address).await.unwrap(), app).await.unwrap();
    }

    /// The real one waits for a body unless it's told that there is none.
    async fn says_how_long(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
        if request.method() != "GET" && !request.headers().contains_key("content-length") {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        next.run(request).await
    }

    async fn begin(State(live): State<Arc<Live>>, Query(query): Query<BTreeMap<String, String>>) -> Response {
        let language = &query["language"];
        if language == "xx" {
            return error(400, "the model doesn't know the language");
        }
        let mut sessions = live.sessions.lock().unwrap();
        if sessions.len() >= live.most {
            return error(503, "all sessions are in use");
        }
        let mut next = live.next.lock().unwrap();
        let id = *next;
        *next += 1;
        sessions.insert(id, Session::default());
        live.fake.log(&format!("begin {id} {language}"));
        Json(json!({"id": id.to_string()})).into_response()
    }

    async fn end(State(live): State<Arc<Live>>, Path(id): Path<u64>) -> Response {
        live.sessions.lock().unwrap().remove(&id);
        live.fake.log(&format!("end {id}"));
        Json(json!({})).into_response()
    }

    /// Hears a word of "text" from the control file in each 200 ms that isn't silent, and the rest at the end.
    fn words(live: &Live, id: u64, all: bool) -> Response {
        let mut sessions = live.sessions.lock().unwrap();
        let Some(session) = sessions.get_mut(&id) else { return error(404, "there is no such session") };
        let text = live.fake.control("text").as_str().unwrap_or("Are my servers up?").to_owned();
        let words: Vec<_> = text.split(' ').collect();
        let until = if all && session.loud > 0 { words.len() } else { (session.loud / 6400).min(words.len()) };
        let new: String = words[session.given..until].iter().map(|w| format!(" {w}")).collect();
        session.given = until;
        if !new.is_empty() {
            println!("heard: {new}"); // the real one doesn't say this, and it mustn't get into the log
        }
        if all {
            live.fake.log(&format!("finish {id} {}", session.bytes));
            *session = Session::default();
        }
        // The real one can end with a space too.
        Json(json!({"text": if all && !new.is_empty() { new + " " } else { new }})).into_response()
    }

    async fn sound(State(live): State<Arc<Live>>, Path(id): Path<u64>, sound: Bytes) -> Response {
        let loudest = sound.as_chunks().0.iter().map(|s| i16::from_le_bytes(*s).unsigned_abs()).max().unwrap_or(0);
        if loudest > 50 {
            live.fake.log("sound"); // silence is what Syrinx sends first of all
            match live.fake.control("live").as_str() {
                Some("break") => return error(500, "out of memory"),
                Some("die") => std::process::exit(3),
                Some("hang") => std::future::pending::<()>().await,
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(live.fake.control("live_ms").as_u64().unwrap_or(0))).await;
        }
        if let Some(session) = live.sessions.lock().unwrap().get_mut(&id) {
            session.bytes += sound.len();
            session.loud += if loudest > 50 { sound.len() } else { 0 };
        }
        words(&live, id, false)
    }

    async fn finish(State(live): State<Arc<Live>>, Path(id): Path<u64>) -> Response {
        words(&live, id, true)
    }
}
