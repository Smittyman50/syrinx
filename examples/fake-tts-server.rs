//! Stands in for qwentts.cpp's tts-server in the tests: the same flags and answers, no model.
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
    let gap = Duration::from_millis(fake.control("gap_ms").as_u64().unwrap_or(0));
    let sound = stream::unfold(Progress(fake, 0, pieces), move |mut p| {
        let cut = mode == "cut";
        async move {
            if p.1 == p.2 {
                return None;
            }
            if p.1 > 0 {
                tokio::time::sleep(gap).await;
            }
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
