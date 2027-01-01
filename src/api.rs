//! The HTTP API. Speech, transcriptions and models follow OpenAI's; the voice calls follow qwentts.cpp's.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tempfile::TempPath;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::adapters::{EngineError, Limits, PcmStream, SpeechRequest};
use crate::audio;
use crate::config::ServerConfig;
use crate::dashboard;
use crate::engine::{Engine, Lease, Unavailable};
use crate::keys::{Key, KeyStore, Permission};
use crate::live;
use crate::recording::{self, Unreadable};
use crate::server::Host;
use crate::stats::{self, End, Kind, Sent, Track};
use crate::voices::{Library, NewVoice, Voice};

pub struct App {
    pub config: ServerConfig,
    pub keys: KeyStore,
    pub library: Arc<Library>,
    /// The default one first.
    pub engines: Vec<Arc<Engine>>,
    pub started: jiff::Timestamp,
    pub host: Arc<Host>,
    /// What the config file was when this began. See [`crate::editor::revision`].
    pub config_revision: String,
    /// Ends this run, to begin another with the config file as it is then.
    pub again: CancellationToken,
    /// Set when this run ends, and the live sessions that then have to end too.
    pub stopping: CancellationToken,
    pub live: TaskTracker,
}

type Shared = State<Arc<App>>;
type Answer = Result<Response, ApiError>;

pub fn router(app: Arc<App>) -> Router {
    let upload = DefaultBodyLimit::max(app.config.max_upload_mb * 1_000_000);
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/v1/audio/speech", post(speech))
        .route(
            "/v1/audio/transcriptions",
            post(transcriptions).options(preflight).layer(upload).layer(middleware::from_fn(let_obsidian_read)),
        )
        .route("/v1/realtime", get(live::realtime))
        .route("/v1/audio/voices", get(voices).post(add_voice))
        .route("/v1/audio/voices/{name}", delete(delete_voice))
        .merge(dashboard::routes())
        .method_not_allowed_fallback(|| async { wrong_method() })
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "there is nothing at this address") })
        .with_state(app)
}

// --------------------------------------------------------------------- Obsidian

/// Where Obsidian's own page comes from: on a computer, on an iPhone or iPad, and on Android. Its plugins
/// ask as a web page does, so it only lets them send a key and read the answer if the server names it.
const OBSIDIAN: [&str; 3] = ["app://obsidian.md", "capacitor://localhost", "http://localhost"];

fn obsidian(headers: &HeaderMap) -> Option<HeaderValue> {
    headers.get(header::ORIGIN).filter(|o| OBSIDIAN.iter().any(|page| *o == page)).cloned()
}

pub fn is_obsidian(headers: &HeaderMap) -> bool {
    obsidian(headers).is_some()
}

/// Every answer needs this, also an error, or a plugin can't tell what went wrong. Who isn't a web page
/// sends no `Origin`, and gets the answer as it is.
async fn let_obsidian_read(request: Request, next: Next) -> Response {
    let page = obsidian(request.headers());
    let mut response = next.run(request).await;
    if let Some(page) = page {
        response.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, page);
        response.headers_mut().insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

/// Obsidian asks this before it sends a recording. It comes without the key, so it gives nothing away.
async fn preflight(headers: HeaderMap) -> Answer {
    obsidian(&headers).ok_or_else(wrong_method)?;
    let allowed = [
        (header::ACCESS_CONTROL_ALLOW_METHODS, "POST"),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, "authorization, content-type"),
    ];
    Ok((StatusCode::NO_CONTENT, allowed).into_response())
}

fn wrong_method() -> ApiError {
    ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "this address doesn't take that method")
}

// --------------------------------------------------------------------- errors

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    /// The queue was full.
    busy: bool,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> ApiError {
        ApiError { status, message: message.into(), busy: false }
    }

    pub fn bad(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, message)
    }

    /// Something went wrong here. The log says what; the client gets no paths.
    fn internal(what: &str, e: &anyhow::Error) -> ApiError {
        tracing::error!("{what}: {e:#}");
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{what}; the server's log says why"))
    }

    pub fn engine(engine: &Engine, e: EngineError) -> ApiError {
        let status = match e {
            EngineError::Rejected(_) => StatusCode::BAD_REQUEST,
            EngineError::Failed(_) => StatusCode::BAD_GATEWAY,
        };
        ApiError::new(status, format!("{} couldn't do it: {e}", engine.id))
    }

    pub fn unavailable(engine: &Engine, e: &Unavailable) -> ApiError {
        if let Unavailable::Failed(_) = e {
            tracing::warn!(engine = engine.id, "refused a request: {e}");
        }
        let message = format!("the model {} can't be used now: {e}", engine.id);
        let busy = matches!(e, Unavailable::Busy | Unavailable::InUse);
        ApiError { busy, ..ApiError::new(StatusCode::SERVICE_UNAVAILABLE, message) }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// 503 is one too many, or a model that isn't there: only the last is a failure of the server.
    pub fn is_refusal(&self) -> bool {
        self.status.is_client_error() || self.busy
    }

    pub fn kind(&self) -> &'static str {
        match self.status {
            StatusCode::UNAUTHORIZED => "authentication_error",
            StatusCode::FORBIDDEN => "permission_error",
            StatusCode::NOT_FOUND => "not_found_error",
            s if s.is_client_error() => "invalid_request_error",
            _ => "server_error",
        }
    }

    pub fn body(&self) -> Value {
        json!({"error": {"message": self.message, "type": self.kind()}})
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, axum::Json(self.body())).into_response();
        let headers = response.headers_mut();
        if self.status == StatusCode::UNAUTHORIZED {
            headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        }
        response
    }
}

impl App {
    /// Called before anything of the request's body is read. Returns the key's name, for the log.
    pub fn allow(&self, headers: &HeaderMap, wanted: Permission) -> Result<String, ApiError> {
        if !self.config.require_keys {
            return Ok("-".into());
        }
        Ok(self.key(headers, wanted)?.name)
    }

    /// The key that was sent, if it's good for this.
    pub fn key(&self, headers: &HeaderMap, wanted: Permission) -> Result<Key, ApiError> {
        let sent = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.split_once(' '));
        let Some((_, secret)) = sent.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")) else {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "this server needs an API key, sent as \"Authorization: Bearer <key>\"",
            ));
        };
        self.check_key(secret.trim(), wanted)
    }

    pub fn check_key(&self, secret: &str, wanted: Permission) -> Result<Key, ApiError> {
        let key = self
            .keys
            .check(secret)
            .map_err(|e| ApiError::internal("the API keys can't be read", &e))?
            .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "this API key isn't valid"))?;
        if !key.may(wanted) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("the API key {:?} doesn't have the permission {wanted}", key.name),
            ));
        }
        Ok(key)
    }

    fn engine_called(&self, name: &str) -> Result<&Arc<Engine>, ApiError> {
        self.engines.iter().find(|e| e.is_called(name)).ok_or_else(|| {
            let have: Vec<_> = self.engines.iter().map(|e| e.id.as_str()).collect();
            ApiError::new(StatusCode::NOT_FOUND, format!("there is no model {name:?}; there is: {}", have.join(", ")))
        })
    }

    fn engines_for(&self, voice: &Voice) -> Vec<&Arc<Engine>> {
        self.engines.iter().filter(|e| voice.unusable_by(&*e.adapter).is_none()).collect()
    }

    /// The model asked for, or else the voice's own, or else the first that can speak it.
    fn choose(&self, voice: &Voice, model: Option<&str>) -> Result<&Arc<Engine>, ApiError> {
        let able = self.engines_for(voice);
        let name = &voice.meta.name;
        if let Some(model) = model {
            let engine = self.engine_called(model)?;
            return match voice.unusable_by(&*engine.adapter) {
                None => Ok(engine),
                Some(why) => {
                    let can: Vec<_> = able.iter().map(|e| e.id.as_str()).collect();
                    let can = if can.is_empty() {
                        "no model can".into()
                    } else {
                        format!("it works with: {}", can.join(", "))
                    };
                    Err(ApiError::bad(format!("{} can't speak the voice {name:?}: {why}; {can}", engine.id)))
                }
            };
        }
        let own = voice.meta.default_model.as_deref();
        able.iter()
            .find(|e| own.is_some_and(|m| e.is_called(m)))
            .or(able.first())
            .copied()
            .ok_or_else(|| ApiError::bad(format!("no model can speak the voice {name:?}")))
    }
}

pub async fn blocking<T: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let done = tokio::task::spawn_blocking(work).await.unwrap_or_else(|e| Err(e.into()));
    done.map_err(|e| ApiError::internal(what, &e))
}

pub async fn read_json<T: DeserializeOwned>(body: Body, limit: usize) -> Result<T, ApiError> {
    let data = to_bytes(body, limit).await.map_err(|_| {
        let size = format!("the request is larger than {:.1} MB, or was cut off", limit as f64 / 1e6);
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, size)
    })?;
    // Only where it went wrong: the full message can quote the text to speak.
    serde_json::from_slice(&data).map_err(|e| {
        use serde_json::error::Category;
        ApiError::bad(match e.classify() {
            Category::Data => {
                format!("a field is missing or has the wrong type (line {}, column {})", e.line(), e.column())
            }
            _ => "the request isn't valid JSON".into(),
        })
    })
}

async fn lease(engine: &Engine) -> Result<Lease, ApiError> {
    engine.lease().await.map_err(|e| ApiError::unavailable(engine, &e))
}

// --------------------------------------------------------------------- lists

async fn health() -> Response {
    axum::Json(json!({"status": "ok"})).into_response()
}

/// What a client needs to know before it makes a voice for a model.
fn cloning(limits: Limits) -> Value {
    if !limits.can_clone {
        return json!({"can_clone": false});
    }
    json!({
        "can_clone": true,
        "max_reference_seconds": limits.max_reference_seconds,
        "needs_transcript": limits.needs_transcript,
    })
}

async fn models(State(app): Shared, headers: HeaderMap) -> Answer {
    app.allow(&headers, Permission::Speak)?;
    let data: Vec<Value> = app
        .engines
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut model = json!({
                "id": e.id,
                "object": "model",
                "created": app.started.as_second(),
                "owned_by": "syrinx",
                "default": i == 0,
                "loaded": e.is_loaded(),
                // With `can_clone` off, this is how Agent HQ tells a model that only listens.
                "can_transcribe": e.adapter.can_transcribe(),
                "can_transcribe_live": e.adapter.can_transcribe_live(),
            });
            if let (Value::Object(model), Value::Object(more)) = (&mut model, cloning(e.adapter.limits())) {
                model.extend(more);
            }
            model
        })
        .collect();
    Ok(axum::Json(json!({"object": "list", "data": data})).into_response())
}

async fn voices(State(app): Shared, headers: HeaderMap) -> Answer {
    app.allow(&headers, Permission::Speak)?;
    let library = app.library.clone();
    let (voices, _) = blocking("the voices can't be read", move || library.list()).await?;
    let voices: Vec<Value> = voices
        .iter()
        .map(|v| {
            let models: Vec<_> = app.engines_for(v).iter().map(|e| e.id.clone()).collect();
            let default = app.choose(v, None).ok().map(|e| e.id.clone());
            json!({"name": v.meta.name, "kind": "registered", "models": models, "default_model": default})
        })
        .collect();
    Ok(axum::Json(json!({"voices": voices, "saved": true})).into_response())
}

// --------------------------------------------------------------------- speaking

#[derive(Deserialize)]
struct Speech {
    input: String,
    voice: String,
    model: Option<String>,
    response_format: Option<String>,
    speed: Option<f64>,
    #[serde(flatten)]
    options: Map<String, Value>,
}

async fn speech(State(app): Shared, headers: HeaderMap, body: Body) -> Answer {
    let key = app.allow(&headers, Permission::Speak)?;
    let track = app.host.stats.begin(Kind::Speak, &key);
    let answer = speak(&app, key, &track, body).await;
    note_status(&track, &answer);
    answer
}

/// Write down what the client is told, and why it isn't what it asked for.
fn note_status(track: &Track, answer: &Answer) {
    let status = answer.as_ref().map_or_else(|e| e.status, Response::status);
    track.note(|r| r.status = Some(status.as_u16()));
    if let Err(e) = answer {
        let end = if e.is_refusal() { End::Refused } else { End::Failed };
        track.end(end, Some(&e.message));
    }
}

async fn speak(app: &Arc<App>, key: String, track: &Arc<Track>, body: Body) -> Answer {
    let request: Speech = read_json(body, 1_000_000).await?;
    let text = request.input.trim();
    let chars = text.chars().count();
    let cut = |s: &String| s.chars().take(64).collect();
    track.note(|r| {
        r.chars = chars;
        r.asked_for = request.model.as_ref().map(cut);
        r.settings = stats::settings(&request.options);
    });
    if text.is_empty() {
        return Err(ApiError::bad("'input' has no text to speak"));
    }
    if chars > app.config.max_text_chars {
        return Err(ApiError::bad(format!(
            "'input' has {chars} characters, and this server takes {} at a time",
            app.config.max_text_chars
        )));
    }
    let as_wav = match request.response_format.as_deref() {
        None | Some("pcm") => false,
        Some("wav") => true,
        Some(_) => return Err(ApiError::bad("'response_format' can be pcm or wav")),
    };
    let sent = Arc::new(Sent { text: text.to_owned(), settings: request.options.clone() });
    track.note(|r| r.sent = Some(sent));
    track.note(|r| r.format = Some(if as_wav { "wav" } else { "pcm" }.into()));
    if request.speed.is_some_and(|s| s != 1.0) {
        return Err(ApiError::bad("'speed' can only be 1"));
    }

    let (library, name) = (app.library.clone(), request.voice.clone());
    let voice = blocking("the voice can't be read", move || library.get(&name)).await?.ok_or_else(|| {
        let shown: String = request.voice.chars().take(64).collect();
        ApiError::new(StatusCode::NOT_FOUND, format!("there is no voice called {shown:?}"))
    })?;
    let name = voice.meta.name.clone();
    let model = request.model.as_deref().filter(|m| !m.is_empty());
    track.note(|r| r.voice = Some(name.clone()));
    let engine = app.choose(&voice, model)?.clone();
    track.note(|r| r.model = Some(engine.id.clone()));

    // From here on, a client that hangs up drops this function where it is, and its turn with it.
    let asked = Instant::now();
    let lease = lease(&engine).await?;
    let turn = Instant::now();
    let waited = turn - asked;
    track.note(|r| r.waited_ms = Some(waited.as_millis() as u64));
    let failed = |e: EngineError| {
        tracing::warn!(engine = engine.id, voice = name, "couldn't speak: {e}");
        ApiError::engine(&engine, e)
    };
    let prepared = engine
        .clone()
        .prepared(app.library.clone(), voice)
        .await
        .map_err(|e| ApiError::internal("the voice can't be prepared", &e))?;
    let limit = Duration::from_secs(engine.config.stall_timeout_seconds);
    let first = timeout(limit, async {
        engine.load_voice(&lease.instance, &name, &prepared).await?;
        let request = SpeechRequest { text, voice: &name, prepared: &prepared, options: &request.options };
        let mut sound = engine.adapter.speak(&lease.instance.endpoint, request).await?;
        // The status goes out with the first sound, so a failure before it is still an error status.
        loop {
            match sound.next().await {
                Some(Ok(piece)) if piece.is_empty() => {}
                Some(Ok(piece)) => return Ok((piece, sound)),
                Some(Err(e)) => return Err(e),
                None => return Err(EngineError::Failed("it made no sound".into())),
            }
        }
    })
    .await;
    let (first, sound) = match first {
        Ok(done) => done.map_err(failed)?,
        Err(_) => {
            lease.instance.is_stuck();
            return Err(failed(EngineError::Failed(format!("it made no sound for {} seconds", limit.as_secs()))));
        }
    };
    let first_sound = asked.elapsed();
    track.note(|r| r.first_sound_ms = Some(first_sound.as_millis() as u64));
    tracing::info!(
        engine = engine.id,
        voice = name,
        key,
        chars,
        waited_ms = waited.as_millis() as u64,
        first_sound_ms = first_sound.as_millis() as u64,
        "speaking"
    );
    let speaking = Speaking {
        first: Some(first),
        sound,
        lease,
        engine,
        limit,
        asked,
        turn,
        bytes: 0,
        end: "the listener left",
        track: track.clone(),
    };

    if as_wav {
        let mut speaking = speaking;
        let mut pcm = Vec::new();
        while let Some(piece) = speaking.next().await {
            pcm.extend_from_slice(&piece.map_err(|e| ApiError::engine(&speaking.engine, e))?);
        }
        let headers = [(header::CONTENT_TYPE, "audio/wav")];
        return Ok((headers, audio::wav_file(&pcm, audio::RATE)).into_response());
    }
    let pieces = stream::unfold(speaking, |mut s| async move {
        let piece = s.next().await?;
        // An error here cuts the connection, so the client can tell it isn't the end.
        Some((piece, s))
    });
    let headers = [
        (header::CONTENT_TYPE, "audio/pcm"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    Ok((headers, Body::from_stream(pieces)).into_response())
}

/// Speech in progress. Dropped when it ends or when the client hangs up: that closes the connection
/// to the engine, which then stops, and gives the turn to the next request.
struct Speaking {
    first: Option<Bytes>,
    sound: PcmStream,
    lease: Lease,
    engine: Arc<Engine>,
    limit: Duration,
    asked: Instant,
    turn: Instant,
    bytes: usize,
    end: &'static str,
    track: Arc<Track>,
}

impl Speaking {
    /// How much sound there has been.
    fn seconds(&self) -> f64 {
        self.bytes as f64 / f64::from(audio::RATE * 2)
    }

    async fn next(&mut self) -> Option<Result<Bytes, EngineError>> {
        if self.end == "failed" {
            return None;
        }
        let piece = match self.first.take() {
            Some(first) => Some(Ok(first)),
            None => timeout(self.limit, self.sound.next()).await.unwrap_or_else(|_| {
                self.lease.instance.is_stuck();
                Some(Err(EngineError::Failed("it stopped making sound".into())))
            }),
        };
        match &piece {
            Some(Ok(p)) => {
                self.bytes += p.len();
                let (sound, took) = (self.seconds(), self.turn.elapsed());
                self.track.note(|r| (r.sound_seconds, r.speaking_ms) = (sound, Some(took.as_millis() as u64)));
            }
            Some(Err(e)) => {
                self.end = "failed";
                tracing::warn!(engine = self.engine.id, "speech was cut off: {e}");
                self.track.end(End::Failed, Some(&format!("speech was cut off: {e}")));
            }
            None => {
                self.end = "done";
                self.track.end(End::Done, None);
            }
        }
        piece
    }
}

impl Drop for Speaking {
    fn drop(&mut self) {
        let sound = self.seconds();
        let took = self.asked.elapsed().as_secs_f64();
        tracing::info!(engine = self.engine.id, "{}: {sound:.1} s of sound in {took:.1} s", self.end);
    }
}

// --------------------------------------------------------------------- listening

/// More than any field needs that isn't the recording.
const MAX_FIELD: usize = 20_000;
const MAX_FIELDS: usize = 40;

/// A request to turn a recording into text.
struct Listen {
    file: TempPath,
    model: Option<String>,
    response_format: Option<String>,
    /// The other fields, such as `prompt` or `language`.
    options: Map<String, Value>,
}

async fn transcriptions(State(app): Shared, headers: HeaderMap, request: Request) -> Answer {
    let key = app.allow(&headers, Permission::Speak)?;
    let track = app.host.stats.begin(Kind::Listen, &key);
    let answer = transcribe(&app, key, &track, request).await;
    note_status(&track, &answer);
    if answer.is_ok() {
        track.end(End::Done, None);
    }
    answer
}

fn upload_failed(e: &MultipartError) -> ApiError {
    match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "the recording is larger than this server takes")
        }
        _ => ApiError::bad("the request isn't valid multipart/form-data, or was cut off"),
    }
}

async fn text_of(mut field: Field<'_>, name: &str) -> Result<String, ApiError> {
    let mut data = Vec::new();
    while let Some(piece) = field.chunk().await.map_err(|e| upload_failed(&e))? {
        data.extend_from_slice(&piece);
        if data.len() > MAX_FIELD {
            return Err(ApiError::bad(format!("the field {name:?} is too long")));
        }
    }
    String::from_utf8(data).map_err(|_| ApiError::bad(format!("the field {name:?} isn't text")))
}

/// Read the form. The recording goes straight to a file, so that many who wait don't fill the memory.
async fn read_listen(request: Request) -> Result<Listen, ApiError> {
    let kept = |e: std::io::Error| ApiError::internal("the recording can't be kept while it's read", &e.into());
    let mut form = Multipart::from_request(request, &())
        .await
        .map_err(|_| ApiError::bad("send the recording as multipart/form-data, in the field 'file'"))?;
    let (mut file, mut fields, mut count) = (None, Map::new(), 0);
    while let Some(mut field) = form.next_field().await.map_err(|e| upload_failed(&e))? {
        count += 1;
        if count > MAX_FIELDS {
            return Err(ApiError::bad("the request has too many fields"));
        }
        let name: String = field.name().unwrap_or_default().chars().take(64).collect();
        if name != "file" {
            let text = text_of(field, &name).await?;
            fields.insert(name, text.into());
            continue;
        }
        let mut upload = recording::Upload::new().map_err(kept)?;
        while let Some(piece) = field.chunk().await.map_err(|e| upload_failed(&e))? {
            upload.write(&piece).await.map_err(kept)?;
        }
        file = Some(upload.finish().await.map_err(kept)?);
    }
    let file = file.ok_or_else(|| ApiError::bad("the recording is missing: send it in the field 'file'"))?;
    let mut word = |name: &str| {
        let text = fields.remove(name)?.as_str()?.trim().to_owned();
        Some(text).filter(|t| !t.is_empty())
    };
    let (model, response_format) = (word("model"), word("response_format"));
    // Every field of a form is text. A number is shown as one.
    for value in fields.values_mut() {
        if let Some(number) = value.as_str().and_then(|t| serde_json::from_str(t).ok()) {
            *value = Value::Number(number);
        }
    }
    Ok(Listen { file, model, response_format, options: fields })
}

impl App {
    /// The model asked for, or else the first that listens.
    fn listener(&self, model: Option<&str>) -> Result<&Arc<Engine>, ApiError> {
        let mut able = self.engines.iter().filter(|e| e.adapter.can_transcribe());
        let Some(model) = model else {
            let none = "this server has no model that turns speech into text";
            return able.next().ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, none));
        };
        let engine = self.engine_called(model)?;
        if engine.adapter.can_transcribe() {
            return Ok(engine);
        }
        let can: Vec<_> = able.map(|e| e.id.as_str()).collect();
        let can = if can.is_empty() { "no model here can".into() } else { format!("use: {}", can.join(", ")) };
        Err(ApiError::bad(format!("{} can't turn speech into text; {can}", engine.id)))
    }

    /// The model asked for, or else the first that listens live.
    pub fn live_listener(&self, model: Option<&str>) -> Result<&Arc<Engine>, ApiError> {
        let able: Vec<_> = self.engines.iter().filter(|e| e.adapter.can_transcribe_live()).collect();
        let Some(first) = able.first() else {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "this server has no model that can listen live"));
        };
        let Some(model) = model else { return Ok(first) };
        able.iter().find(|e| e.is_called(model)).copied().ok_or_else(|| {
            let shown: String = model.chars().take(64).collect();
            let can: Vec<_> = able.iter().map(|e| e.id.as_str()).collect();
            ApiError::bad(format!("the model {shown:?} can't listen live; use: {}", can.join(", ")))
        })
    }
}

async fn transcribe(app: &Arc<App>, key: String, track: &Arc<Track>, request: Request) -> Answer {
    let request = read_listen(request).await?;
    track.note(|r| {
        r.asked_for = request.model.as_ref().map(|m| m.chars().take(64).collect());
        r.settings = stats::settings(&request.options);
    });
    let engine = app.listener(request.model.as_deref())?.clone();
    track.note(|r| r.model = Some(engine.id.clone()));
    let as_text = match request.response_format.as_deref() {
        None | Some("json") => false,
        Some("text") => true,
        Some(_) => return Err(ApiError::bad("'response_format' can be json or text")),
    };
    track.note(|r| r.format = Some(if as_text { "text" } else { "json" }.into()));

    // From here on, a client that hangs up drops this function where it is, and its turn and the recording
    // with it. The recording is only converted once it's its turn: that keeps ffmpeg to one for each slot.
    let asked = Instant::now();
    let lease = lease(&engine).await?;
    let turn = Instant::now();
    let waited = turn - asked;
    track.note(|r| r.waited_ms = Some(waited.as_millis() as u64));
    let sound = recording::read(engine.adapter.ffmpeg(), request.file).await.map_err(|e| {
        let status = match e {
            Unreadable::NotSound => StatusCode::BAD_REQUEST,
            Unreadable::TooLong => StatusCode::PAYLOAD_TOO_LARGE,
            Unreadable::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError::new(status, e.to_string())
    })?;
    let seconds = sound.seconds();
    track.note(|r| r.heard_seconds = Some(seconds));

    let text = if sound.samples.is_empty() {
        String::new()
    } else {
        let limit = Duration::from_secs(engine.config.stall_timeout_seconds);
        let heard = timeout(limit, engine.adapter.transcribe(&lease.instance.endpoint, sound, &request.options));
        let heard = heard.await.unwrap_or_else(|_| {
            lease.instance.is_stuck();
            Err(EngineError::Failed(format!("it wasn't done after {} seconds", limit.as_secs())))
        });
        heard.map_err(|e| {
            tracing::warn!(engine = engine.id, "couldn't listen: {e}");
            ApiError::engine(&engine, e)
        })?
    };
    let took = turn.elapsed().as_millis() as u64;
    drop(lease);
    let sent = Arc::new(Sent { text: text.clone(), settings: request.options });
    track.note(|r| (r.listening_ms, r.sent) = (Some(took), Some(sent)));
    let waited_ms = waited.as_millis() as u64;
    tracing::info!(engine = engine.id, key, waited_ms, took_ms = took, "listened to {seconds:.1} s of sound");
    let cache = (header::CACHE_CONTROL, "no-store");
    if as_text {
        return Ok(([cache, (header::CONTENT_TYPE, "text/plain; charset=utf-8")], text + "\n").into_response());
    }
    Ok(([cache], axum::Json(json!({"text": text}))).into_response())
}

// --------------------------------------------------------------------- the voice library

#[derive(Deserialize)]
struct Upload {
    name: String,
    wav_b64: String,
    #[serde(default)]
    ref_text: String,
    default_model: Option<String>,
    person: Option<String>,
    agreed_on: Option<String>,
}

async fn add_voice(State(app): Shared, headers: HeaderMap, body: Body) -> Answer {
    let key = app.allow(&headers, Permission::ManageVoices)?;
    let upload: Upload = read_json(body, app.config.max_upload_mb * 1_000_000).await?;
    let default_model = match &upload.default_model {
        Some(m) => Some(app.engine_called(m)?.id.clone()),
        None => None,
    };
    let agreed_on = match &upload.agreed_on {
        Some(d) => Some(d.parse().map_err(|_| ApiError::bad("'agreed_on' has to be a date like 2026-12-24"))?),
        None => None,
    };
    let read = tokio::task::spawn_blocking(move || {
        let wav = STANDARD
            .decode(upload.wav_b64.split_ascii_whitespace().collect::<String>())
            .map_err(|_| anyhow::anyhow!("'wav_b64' isn't valid base64"))?;
        let mut new = NewVoice::new(&upload.name, wav, &upload.ref_text)?;
        new.default_model = default_model;
        new.person = upload.person.map(|p| crate::voices::tidy(&p)).filter(|p| !p.is_empty());
        new.agreed_on = agreed_on;
        anyhow::Ok(new)
    });
    let new = read.await.unwrap_or_else(|e| Err(e.into())).map_err(|e| ApiError::bad(format!("{e:#}")))?;

    let mut able = Vec::new();
    let mut reasons = Vec::new();
    let asked_for = |e: &Engine| new.default_model.as_ref() == Some(&e.id);
    for engine in app.engines.iter().filter(|e| e.adapter.can_speak() || asked_for(e)) {
        match new.unusable_by(&*engine.adapter) {
            None => able.push(engine),
            Some(why) if asked_for(engine) => {
                return Err(ApiError::bad(format!("{} can't be this voice's default model: {why}", engine.id)));
            }
            Some(why) => reasons.push(format!("{}: {why}", engine.id)),
        }
    }
    if able.is_empty() {
        return Err(ApiError::bad(format!("no model can use this recording ({})", reasons.join("; "))));
    }

    // An engine that is up gets it first, so one that can't use the recording says so now and not
    // when somebody is waiting to hear it. One that is away gets it when it's back.
    for engine in able.into_iter().filter(|e| e.is_loaded()) {
        let Ok(lease) = engine.lease().await else { continue };
        let prepared =
            new.prepare(&*engine.adapter).map_err(|e| ApiError::internal("the recording can't be prepared", &e))?;
        let limit = Duration::from_secs(engine.config.stall_timeout_seconds);
        match timeout(limit, engine.load_voice(&lease.instance, &new.name, &prepared)).await {
            Ok(Err(e @ EngineError::Rejected(_))) => return Err(ApiError::engine(engine, e)),
            Ok(Err(e)) => tracing::warn!(engine = engine.id, "will get the voice {} later: {e}", new.name),
            Err(_) => lease.instance.is_stuck(),
            Ok(Ok(())) => {}
        }
    }
    let (library, name) = (app.library.clone(), new.name.clone());
    blocking("the voice can't be saved", move || library.add(&new)).await?;
    tracing::info!(key, "saved the voice {name}");
    Ok(axum::Json(json!({"name": name, "status": "registered"})).into_response())
}

async fn delete_voice(State(app): Shared, headers: HeaderMap, Path(name): Path<String>) -> Answer {
    let key = app.allow(&headers, Permission::ManageVoices)?;
    let (library, wanted) = (app.library.clone(), name.clone());
    if !blocking("the voice can't be deleted", move || library.delete(&wanted)).await? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "there is no voice with this name"));
    }
    let name = name.trim().to_ascii_lowercase();
    for engine in &app.engines {
        engine.forget_voice(&name).await;
    }
    tracing::info!(key, "deleted the voice {name}");
    Ok(axum::Json(json!({"name": name, "status": "deleted"})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_that_cant_clone_has_no_limits() {
        let limits = Limits { can_clone: false, needs_transcript: true, max_reference_seconds: 30.0 };
        assert_eq!(cloning(limits), json!({"can_clone": false}));
        assert_eq!(
            cloning(Limits { can_clone: true, ..limits }),
            json!({"can_clone": true, "max_reference_seconds": 30.0, "needs_transcript": true})
        );
    }
}
