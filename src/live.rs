//! Listening while somebody is still speaking: `GET /v1/realtime?intent=transcription`, a WebSocket with the
//! event names of OpenAI's realtime transcription. Sound goes in as it's recorded, and text comes back as soon
//! as the engine is sure of it. Text that was sent is never taken back.
//!
//! One task does everything for a session. It reads what the client sends at any time, and gives the engine one
//! thing to do at a time. An `error` always ends the session, so nothing is lost without a word.

use std::collections::VecDeque;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::BoxFuture;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep_until, timeout};

use crate::adapters::EngineError;
use crate::api::{ApiError, App, is_obsidian};
use crate::audio::{RATE, Resampler};
use crate::engine::{Engine, Instance, Lease, Unavailable};
use crate::keys::Permission;
use crate::recording;
use crate::stats::{End, Kind, Sent, Track};

/// The largest event: more than half a minute of sound.
const MAX_EVENT: usize = 4 << 20;
/// A larger one is still read up to here. Whoever is in the middle of sending can't take an error.
const MAX_READ: usize = 4 * MAX_EVENT;
/// Bytes for a second of the sound that engines take.
const SECOND: usize = recording::RATE as usize * 2;
/// How much sound may wait for the engine. Enough to talk on while a model loads.
const MAX_WAITING: usize = 60 * SECOND;
/// The most the engine gets at once, so that it never has to think for long.
const PIECE: usize = SECOND;
/// How long a new session waits for the one before it to be cleared away.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long the text may take to finish once Syrinx stops, and when it ends a session for another reason.
const FINISH_STOPPING: Duration = Duration::from_secs(8);
const FINISH: Duration = Duration::from_secs(30);
/// A client that takes nothing for this long is gone.
const MAX_SENDING: Duration = Duration::from_secs(10);

/// A web page can't send a header with a WebSocket, so the key may also come as one of its subprotocols.
const PROTOCOL: &str = "realtime";
const KEY_PROTOCOL: &str = "openai-insecure-api-key.";

fn key_in_protocols(headers: &HeaderMap) -> Option<&str> {
    let lines = headers.get_all(header::SEC_WEBSOCKET_PROTOCOL).iter().filter_map(|v| v.to_str().ok());
    lines.flat_map(|v| v.split(',')).find_map(|p| p.trim().strip_prefix(KEY_PROTOCOL))
}

/// What can be refused before the upgrade has a status. What goes wrong later is an `error` event.
pub async fn realtime(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    // CORS doesn't hold for a WebSocket: any page could open one, so the server has to look.
    if headers.contains_key(header::ORIGIN) && !is_obsidian(&headers) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "this web page may not use this server"));
    }
    let key = if headers.contains_key(header::AUTHORIZATION) || !app.config.require_keys {
        app.allow(&headers, Permission::Speak)?
    } else if let Some(secret) = key_in_protocols(&headers) {
        app.check_key(secret, Permission::Speak)?.name
    } else {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "this server needs an API key, sent as \"Authorization: Bearer <key>\" or as the WebSocket subprotocols \
             \"realtime, openai-insecure-api-key.<key>\"",
        ));
    };
    if !uri.query().unwrap_or_default().split('&').any(|q| q == "intent=transcription") {
        return Err(ApiError::bad("this address only turns speech into text: add ?intent=transcription"));
    }
    let upgrade = upgrade.map_err(|_| ApiError::new(StatusCode::UPGRADE_REQUIRED, "this address takes a WebSocket"))?;
    // Counted from here, so that a stop waits for it.
    let counted = app.live.token();
    let upgrade = upgrade.max_message_size(MAX_READ).max_frame_size(MAX_READ).protocols([PROTOCOL]);
    Ok(upgrade.on_upgrade(move |socket| async move {
        Session::new(app, key, socket).run().await;
        drop(counted);
    }))
}

/// Why a session ends.
enum Over {
    /// The client hung up.
    Left,
    Error(Problem),
}

/// What is said in the `error`, and how the WebSocket is closed.
struct Problem {
    error: ApiError,
    code: u16,
    end: End,
}

impl Problem {
    /// The client did something wrong.
    fn wrong(message: impl Into<String>) -> Over {
        ApiError::bad(message).into()
    }

    fn new(status: StatusCode, message: impl Into<String>, code: u16, end: End) -> Problem {
        Problem { error: ApiError::new(status, message), code, end }
    }
}

impl From<ApiError> for Over {
    fn from(error: ApiError) -> Over {
        let refused = error.is_refusal();
        let code = if error.is_busy() {
            1013 // try again later
        } else if refused {
            1008 // against the rules
        } else {
            1011 // the server's fault
        };
        Over::Error(Problem { error, code, end: if refused { End::Refused } else { End::Failed } })
    }
}

enum Work {
    Sound(Vec<u8>),
    /// The speaker stopped.
    Commit,
}

/// The one thing that is being waited for.
enum Job {
    /// Its turn. Can be dropped at any time.
    Lease(BoxFuture<'static, Result<Lease, Unavailable>>),
    /// The engine. `Begin` has to end before the engine can be told to forget the session.
    Begin(BoxFuture<'static, Result<String, EngineError>>),
    Hear(BoxFuture<'static, Result<String, EngineError>>, Instant),
    Finish(BoxFuture<'static, Result<String, EngineError>>, Instant),
}

enum Done {
    Leased(Result<Lease, Unavailable>),
    Begun(Result<String, EngineError>),
    Heard(Result<String, EngineError>, Duration),
    Finished(Result<String, EngineError>, Duration),
}

impl Job {
    async fn done(job: &mut Option<Job>) -> Done {
        let done = match job {
            None => pending().await,
            Some(Job::Lease(f)) => Done::Leased(f.await),
            Some(Job::Begin(f)) => Done::Begun(f.await),
            Some(Job::Hear(f, at)) => Done::Heard(f.await, at.elapsed()),
            Some(Job::Finish(f, at)) => Done::Finished(f.await, at.elapsed()),
        };
        *job = None;
        done
    }
}

/// What the client sent, on its way to the engine.
struct Input {
    rate: u32,
    /// Half a sample: a piece may end anywhere.
    odd: Option<u8>,
    resampler: Option<Resampler>,
    /// Whether there was sound since the last commit.
    begun: bool,
    /// Counts the items, from 1.
    item: u64,
}

impl Input {
    fn take(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.begun |= !bytes.is_empty();
        let mut pcm = Vec::with_capacity(bytes.len() + 1);
        pcm.extend(self.odd.take());
        pcm.extend_from_slice(bytes);
        if pcm.len() % 2 == 1 {
            self.odd = pcm.pop();
        }
        if self.rate == recording::RATE {
            return pcm;
        }
        let samples: Vec<f32> =
            pcm.as_chunks().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0).collect();
        self.resampler.get_or_insert_with(|| Resampler::new(self.rate, recording::RATE)).push(&samples)
    }

    /// The end of an item: what the resampler still has.
    fn finish(&mut self) -> Vec<u8> {
        self.item += 1;
        (self.begun, self.odd) = (false, None);
        self.resampler.take().map(|mut r| r.finish()).unwrap_or_default()
    }
}

/// The text of an item so far. It neither begins nor ends with a space: one at the end waits for what follows.
#[derive(Default)]
struct Text {
    sent: String,
    spaces: String,
}

impl Text {
    /// What can be sent of this, if anything.
    fn add(&mut self, new: &str) -> Option<String> {
        let all = std::mem::take(&mut self.spaces) + new;
        let all = if self.sent.is_empty() { all.trim_start() } else { &all };
        let words = all.trim_end();
        self.spaces = all[words.len()..].to_owned();
        self.sent += words;
        (!words.is_empty()).then(|| words.to_owned())
    }
}

/// The engine, once it's this session's turn.
struct Turn {
    engine: Arc<Engine>,
    lease: Lease,
    /// The engine's name for the session, once it has begun.
    session: Option<String>,
}

struct Session {
    app: Arc<App>,
    key: String,
    track: Arc<Track>,
    sink: SplitSink<WebSocket, Message>,
    stream: SplitStream<WebSocket>,

    /// The settings. Without an engine, the first that can.
    engine: Option<Arc<Engine>>,
    language: Option<String>,
    /// How many updates still have to be answered, which happens once the engine is ready.
    updates: usize,

    turn: Option<Turn>,
    job: Option<Job>,
    input: Input,
    work: VecDeque<Work>,
    /// Bytes of sound that the engine hasn't dealt with.
    waiting: usize,
    /// Of those, the ones it has now.
    given: usize,

    /// Counts the items that are done, and what there is of the next one.
    items: u64,
    text: Text,
    /// Whether the engine got any sound of this item.
    engine_heard: bool,
    /// The items before it, for an admin on the dashboard.
    before: Vec<String>,

    opened: Instant,
    asked: Option<Instant>,
    first_sound: Option<Instant>,
    first_text: Option<Duration>,
    waited: Option<Duration>,
    /// How much it got, in seconds, and how long the engine worked on it.
    heard: f64,
    engine_time: Duration,
    /// When the client last sent something, or the engine last finished something.
    active: Instant,
    /// Set when no more sound is taken, with why, and until when the text can be finished.
    ending: Option<(Problem, Instant)>,
}

impl Session {
    fn new(app: Arc<App>, key: String, socket: WebSocket) -> Session {
        let track = app.host.stats.begin(Kind::Listen, &key);
        track.note(|r| (r.live, r.status) = (true, Some(StatusCode::SWITCHING_PROTOCOLS.as_u16())));
        let (sink, stream) = socket.split();
        let now = Instant::now();
        Session {
            engine: app.live_listener(None).ok().cloned(),
            app,
            key,
            track,
            sink,
            stream,
            language: None,
            updates: 0,
            turn: None,
            job: None,
            input: Input { rate: RATE, odd: None, resampler: None, begun: false, item: 1 },
            work: VecDeque::new(),
            waiting: 0,
            given: 0,
            items: 0,
            text: Text::default(),
            engine_heard: false,
            before: Vec::new(),
            opened: now,
            asked: None,
            first_sound: None,
            first_text: None,
            waited: None,
            heard: 0.0,
            engine_time: Duration::ZERO,
            active: now,
            ending: None,
        }
    }

    async fn run(mut self) {
        let over = match self.listen().await {
            Err(over) => over,
            Ok(never) => match never {},
        };
        // The next one gets its turn first. Saying goodbye can take a slow client a while.
        self.release().await;
        self.remember();
        let (end, why) = match &over {
            // It asked for nothing that it didn't get.
            Over::Left if self.is_idle() => (End::Done, None),
            Over::Left => (End::Left, None),
            Over::Error(p) => (p.end, Some(p.error.message().to_owned())),
        };
        self.track.end(end, why.as_deref());
        let model = self.engine.as_ref().map(|e| e.id.as_str());
        tracing::info!(
            engine = model,
            key = self.key,
            waited_ms = self.waited.map(|w| w.as_millis() as u64),
            first_text_ms = self.first_text.map(|t| t.as_millis() as u64),
            "listened live to {:.1} s of sound in {:.1} s{}",
            self.heard,
            self.opened.elapsed().as_secs_f64(),
            why.map_or(String::new(), |w| format!(", until: {w}"))
        );
        if let Over::Error(Problem { error, code, .. }) = over {
            let mut event = error.body();
            event["type"] = "error".into();
            if self.send(event).await.is_ok() {
                let close = CloseFrame { code, reason: error.kind().into() };
                let _ = timeout(MAX_SENDING, self.sink.send(Message::Close(Some(close)))).await;
            }
        }
        let _ = timeout(MAX_SENDING, self.sink.close()).await;
        // Read what is still on the way. Closing with that unread could cost the client the error.
        let rest = async { while let Some(Ok(_)) = self.stream.next().await {} };
        let _ = timeout(Duration::from_secs(1), rest).await;
    }

    /// Everything it was sent has been answered.
    fn is_idle(&self) -> bool {
        self.work.is_empty() && !self.input.begun && !self.engine_heard && self.job.is_none()
    }

    async fn listen(&mut self) -> Result<std::convert::Infallible, Over> {
        self.say_settings("session.created").await?;
        let config = &self.app.config;
        let too_idle = Duration::from_secs(config.live_idle_seconds);
        let too_long = self.opened + Duration::from_secs(config.live_max_minutes * 60);
        let stopping = self.app.stopping.clone();
        loop {
            self.next_job().await?;
            if self.is_idle()
                && let Some((problem, _)) = self.ending.take()
            {
                return Err(Over::Error(problem));
            }
            let until = self.ending.as_ref().map(|(_, until)| *until);
            let ending = until.is_some();
            let gone = {
                let turn = self.turn.as_ref().map(|t| (t.engine.clone(), t.lease.instance.clone()));
                async move {
                    match turn {
                        Some((engine, instance)) => engine.gone(&instance).await,
                        None => pending().await,
                    }
                }
            };
            tokio::select! {
                message = self.stream.next() => match message {
                    Some(Ok(Message::Text(text))) if !ending => {
                        self.active = Instant::now();
                        self.take(text.as_str()).await?;
                    }
                    Some(Ok(Message::Binary(_))) if !ending => {
                        return Err(Problem::wrong("send events as JSON text, with the sound as base64"));
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Over::Left),
                    Some(Ok(_)) => {}
                },
                done = Job::done(&mut self.job) => {
                    self.active = Instant::now();
                    self.take_done(done).await?;
                }
                () = gone => return Err(self.engine_failed(&EngineError::Failed("it stopped".into()))),
                () = sleep_until(self.active + too_idle), if !ending && self.job.is_none() => {
                    let why = format!("the session was closed because nothing was sent for {} seconds", too_idle.as_secs());
                    self.wind_down(Problem::new(StatusCode::REQUEST_TIMEOUT, why, 1000, End::Done), FINISH).await?;
                }
                () = sleep_until(too_long), if !ending => {
                    let why = format!("a session can be open for {} minutes; begin another", self.app.config.live_max_minutes);
                    self.wind_down(Problem::new(StatusCode::REQUEST_TIMEOUT, why, 1000, End::Done), FINISH).await?;
                }
                () = stopping.cancelled(), if !ending => {
                    let why = "the server is stopping or starting again";
                    let problem = Problem::new(StatusCode::SERVICE_UNAVAILABLE, why, 1001, End::Done);
                    self.wind_down(problem, FINISH_STOPPING).await?;
                }
                () = async { sleep_until(until.unwrap_or(too_long)).await }, if ending => {
                    let (problem, _) = self.ending.take().expect("it is ending");
                    return Err(Over::Error(problem));
                }
            }
        }
    }

    /// Take no more sound, and finish the text of what there is.
    async fn wind_down(&mut self, problem: Problem, within: Duration) -> Result<(), Over> {
        self.ending = Some((problem, Instant::now() + within));
        if self.input.begun { self.commit().await } else { Ok(()) }
    }

    // ----------------------------------------------------------------- what the client sends

    async fn take(&mut self, text: &str) -> Result<(), Over> {
        if text.len() > MAX_EVENT {
            let most = MAX_EVENT >> 20;
            return Err(Problem::wrong(format!("an event can have at most {most} MiB; send the sound in pieces")));
        }
        // What is wrong with it isn't quoted: it could be sound.
        let event: Value = serde_json::from_str(text).map_err(|_| Problem::wrong("the event isn't valid JSON"))?;
        match event["type"].as_str() {
            Some("session.update") => self.update(&event["session"]).await,
            Some("input_audio_buffer.append") => self.append(&event["audio"]),
            Some("input_audio_buffer.commit") => self.commit().await,
            Some(other) => {
                let shown: String = other.chars().take(64).collect();
                Err(Problem::wrong(format!("this server doesn't take the event {shown:?}")))
            }
            None => Err(Problem::wrong("the event has no 'type'")),
        }
    }

    async fn update(&mut self, settings: &Value) -> Result<(), Over> {
        if self.first_sound.is_some() {
            return Err(Problem::wrong("session.update has to come before the first sound"));
        }
        if !settings.is_object() {
            return Err(Problem::wrong("session.update has no 'session'"));
        }
        // A field that isn't there stays as it is.
        let given = |path: &str| settings.pointer(path).filter(|v| !v.is_null());
        if given("/type").is_some_and(|t| t != "transcription") {
            return Err(Problem::wrong("the session's 'type' can only be transcription"));
        }
        if given("/audio/input/turn_detection").is_some() {
            return Err(Problem::wrong(
                "'turn_detection' can only be null: say with a commit when the speaker stopped",
            ));
        }
        if given("/audio/input/format/type").is_some_and(|t| t != "audio/pcm") {
            return Err(Problem::wrong("the format's 'type' can only be audio/pcm"));
        }
        let rate = given("/audio/input/format/rate").map(|rate| {
            let rate =
                rate.as_u64().and_then(|r| u32::try_from(r).ok()).filter(|r| [RATE, recording::RATE].contains(r));
            rate.ok_or_else(|| Problem::wrong("the format's 'rate' can be 24000 or 16000"))
        });
        let word = |path: &str, name: &str| {
            let text = given(path).map(|v| v.as_str().ok_or_else(|| Problem::wrong(format!("'{name}' isn't text"))));
            text.transpose().map(|t| t.map(str::trim).filter(|t| !t.is_empty()))
        };
        let model = word("/audio/input/transcription/model", "model")?;
        let language = word("/audio/input/transcription/language", "language")?;
        if let Some(rate) = rate.transpose()? {
            self.input.rate = rate;
        }
        let mut other = false;
        if let Some(language) = language {
            other |= self.language.as_deref() != Some(language);
            self.language = Some(language.to_owned());
        }
        if let Some(model) = model {
            self.track.note(|r| r.asked_for = Some(model.chars().take(64).collect()));
            let engine = self.app.live_listener(Some(model))?.clone();
            other |= self.engine.as_ref().is_none_or(|e| e.id != engine.id);
            self.engine = Some(engine);
        }
        if other {
            self.release().await;
        }
        self.updates += 1;
        Ok(())
    }

    fn append(&mut self, audio: &Value) -> Result<(), Over> {
        let audio = audio.as_str().ok_or_else(|| Problem::wrong("the event has no 'audio'"))?;
        let bytes = STANDARD.decode(audio).map_err(|_| Problem::wrong("'audio' isn't valid base64"))?;
        if bytes.is_empty() {
            return Ok(());
        }
        self.first_sound.get_or_insert_with(Instant::now);
        self.heard += bytes.len() as f64 / f64::from(self.input.rate * 2);
        let heard = self.heard;
        self.track.note(|r| r.heard_seconds = Some(heard));
        let pcm = self.input.take(&bytes);
        self.queue(pcm)
    }

    fn queue(&mut self, pcm: Vec<u8>) -> Result<(), Over> {
        self.waiting += pcm.len();
        if self.waiting > MAX_WAITING {
            let why = format!("the model is more than {} seconds of sound behind", MAX_WAITING / SECOND);
            return Err(Over::Error(Problem::new(StatusCode::SERVICE_UNAVAILABLE, why, 1011, End::Failed)));
        }
        match self.work.back_mut() {
            _ if pcm.is_empty() => {}
            Some(Work::Sound(before)) => before.extend(pcm),
            _ => self.work.push_back(Work::Sound(pcm)),
        }
        Ok(())
    }

    async fn commit(&mut self) -> Result<(), Over> {
        let item = self.input.item;
        let rest = self.input.finish();
        self.queue(rest)?;
        self.work.push_back(Work::Commit);
        self.send(json!({"type": "input_audio_buffer.committed", "item_id": item_id(item)})).await
    }

    // ----------------------------------------------------------------- what the engine does

    /// Give the engine the next thing to do, if it has nothing.
    async fn next_job(&mut self) -> Result<(), Over> {
        while self.job.is_none() {
            let Some(turn) = &self.turn else {
                // Who only connects keeps nobody else waiting.
                if self.updates == 0 && self.work.is_empty() {
                    return Ok(());
                }
                // None at the start means none at all, and this says so.
                let engine = match &self.engine {
                    Some(engine) => engine.clone(),
                    None => self.app.live_listener(None)?.clone(),
                };
                self.track.note(|r| r.model = Some(engine.id.clone()));
                self.asked = Some(Instant::now());
                self.job = Some(Job::Lease(Box::pin(async move { engine.lease_soon(PATIENCE).await })));
                return Ok(());
            };
            let (engine, instance) = (turn.engine.clone(), turn.lease.instance.clone());
            let Some(session) = turn.session.clone() else {
                let language = self.language.clone();
                let begin = on_time(engine, instance, move |e, i| {
                    Box::pin(async move { e.adapter.begin_live(&i.endpoint, language.as_deref()).await })
                });
                self.job = Some(Job::Begin(begin));
                return Ok(());
            };
            for _ in 0..std::mem::take(&mut self.updates) {
                self.say_settings("session.updated").await?;
            }
            match self.work.front_mut() {
                None => return Ok(()),
                Some(Work::Sound(sound)) => {
                    let piece: Vec<u8> = sound.drain(..sound.len().min(PIECE)).collect();
                    if sound.is_empty() {
                        self.work.pop_front();
                    }
                    (self.given, self.engine_heard) = (piece.len(), true);
                    let hear = on_time(engine, instance, move |e, i| {
                        Box::pin(async move { e.adapter.hear_live(&i.endpoint, &session, piece.into()).await })
                    });
                    self.job = Some(Job::Hear(hear, Instant::now()));
                }
                Some(Work::Commit) => {
                    self.work.pop_front();
                    if !self.engine_heard {
                        self.complete().await?;
                        continue;
                    }
                    let finish = on_time(engine, instance, move |e, i| {
                        Box::pin(async move { e.adapter.finish_live(&i.endpoint, &session).await })
                    });
                    self.job = Some(Job::Finish(finish, Instant::now()));
                }
            }
        }
        Ok(())
    }

    async fn take_done(&mut self, done: Done) -> Result<(), Over> {
        match done {
            Done::Leased(lease) => {
                let engine = self.engine.clone().or_else(|| self.app.live_listener(None).ok().cloned());
                let engine = engine.expect("it was asked for a turn");
                let lease = lease.map_err(|e| ApiError::unavailable(&engine, &e))?;
                let waited = self.asked.map_or(Duration::ZERO, |a| a.elapsed());
                self.waited = Some(waited);
                self.track.note(|r| r.waited_ms = Some(waited.as_millis() as u64));
                self.turn = Some(Turn { engine, lease, session: None });
            }
            Done::Begun(session) => {
                let session = session.map_err(|e| self.engine_failed(&e))?;
                self.turn.as_mut().expect("it has its turn").session = Some(session);
            }
            Done::Heard(text, took) => {
                self.waiting -= std::mem::take(&mut self.given);
                self.worked(took);
                let text = text.map_err(|e| self.engine_failed(&e))?;
                self.add(&text).await?;
            }
            Done::Finished(text, took) => {
                self.worked(took);
                let text = text.map_err(|e| self.engine_failed(&e))?;
                self.add(&text).await?;
                self.complete().await?;
            }
        }
        Ok(())
    }

    fn worked(&mut self, took: Duration) {
        self.engine_time += took;
        let all = self.engine_time.as_millis() as u64;
        self.track.note(|r| r.listening_ms = Some(all));
    }

    fn engine_failed(&self, e: &EngineError) -> Over {
        match &self.engine {
            Some(engine) => {
                tracing::warn!(engine = engine.id, "couldn't go on listening: {e}");
                ApiError::engine(engine, e.clone()).into()
            }
            None => ApiError::new(StatusCode::BAD_GATEWAY, e.to_string()).into(),
        }
    }

    /// Send new text on.
    async fn add(&mut self, new: &str) -> Result<(), Over> {
        let Some(delta) = self.text.add(new) else { return Ok(()) };
        if self.first_text.is_none() {
            let first = self.first_sound.map_or(Duration::ZERO, |s| s.elapsed());
            self.first_text = Some(first);
            self.track.note(|r| r.first_text_ms = Some(first.as_millis() as u64));
        }
        self.send(json!({
            "type": "conversation.item.input_audio_transcription.delta",
            "item_id": item_id(self.items + 1),
            "content_index": 0,
            "delta": delta,
        }))
        .await
    }

    /// The text of this item is all there.
    async fn complete(&mut self) -> Result<(), Over> {
        self.items += 1;
        self.engine_heard = false;
        let text = std::mem::take(&mut self.text).sent;
        if !text.is_empty() {
            self.before.push(text.clone());
        }
        self.remember();
        self.send(json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "item_id": item_id(self.items),
            "content_index": 0,
            "transcript": text,
        }))
        .await
    }

    /// Keep the text so far for an admin, in memory only.
    fn remember(&self) {
        let mut all = self.before.clone();
        if !self.text.sent.is_empty() {
            all.push(self.text.sent.clone());
        }
        let sent = Arc::new(Sent { text: all.join("\n"), settings: Map::new() });
        self.track.note(|r| r.sent = Some(sent));
    }

    /// Give the turn to the next, once the engine has nothing of this session any more.
    async fn release(&mut self) {
        if let (Some(Job::Begin(begin)), Some(turn)) = (&mut self.job, &mut self.turn) {
            turn.session = begin.await.ok();
        }
        self.job = None;
        let Some(Turn { engine, lease, session }) = self.turn.take() else { return };
        let Some(session) = session else { return };
        let endpoint = &lease.instance.endpoint;
        let limit = Duration::from_secs(engine.config.stall_timeout_seconds.min(30));
        let ended = timeout(limit, engine.adapter.end_live(endpoint, &session)).await;
        // One that is gone took the session with it. Any other can't be given to the next like this.
        if !matches!(ended, Ok(Ok(()))) && engine.has(&lease.instance) {
            lease.instance.is_stuck();
        }
    }

    // ----------------------------------------------------------------- what the client gets

    async fn say_settings(&mut self, event: &str) -> Result<(), Over> {
        let language = self.language.as_deref().or(self.engine.as_ref().map(|e| e.adapter.live_language()));
        let event = json!({"type": event, "session": {
            "type": "transcription",
            "audio": {"input": {
                "format": {"type": "audio/pcm", "rate": self.input.rate},
                "transcription": {"model": self.engine.as_ref().map(|e| &e.id), "language": language},
                "turn_detection": null,
            }},
        }});
        self.send(event).await
    }

    async fn send(&mut self, event: Value) -> Result<(), Over> {
        match timeout(MAX_SENDING, self.sink.send(Message::text(event.to_string()))).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Over::Left),
        }
    }
}

fn item_id(number: u64) -> String {
    format!("item_{number}")
}

/// Ask the engine something, and have it restarted if it doesn't answer. It is only asked when there is something
/// to do, so a speaker who is thinking never makes it look stuck.
fn on_time<T: Send + 'static>(
    engine: Arc<Engine>,
    instance: Arc<Instance>,
    ask: impl FnOnce(Arc<Engine>, Arc<Instance>) -> BoxFuture<'static, Result<T, EngineError>> + Send + 'static,
) -> BoxFuture<'static, Result<T, EngineError>> {
    Box::pin(async move {
        let limit = Duration::from_secs(engine.config.stall_timeout_seconds);
        timeout(limit, ask(engine, instance.clone())).await.unwrap_or_else(|_| {
            instance.is_stuck();
            Err(EngineError::Failed(format!("it wasn't done after {} seconds", limit.as_secs())))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_only_added_to() {
        let mut text = Text::default();
        let sent: Vec<_> =
            [" ", " Call", " the ", "", "plum", "ber.", " "].into_iter().filter_map(|t| text.add(t)).collect();
        assert_eq!(sent, ["Call", " the", " plum", "ber."]);
        assert_eq!(text.sent, sent.concat());
    }

    #[test]
    fn the_size_of_the_pieces_makes_no_difference() {
        let sound: Vec<u8> = (0..24_000i32).flat_map(|i| ((i * 37 % 20_000 - 10_000) as i16).to_le_bytes()).collect();
        for (rate, expected) in [(24_000, 32_000), (16_000, 48_000)] {
            let hear = |piece: usize| {
                let mut input = Input { rate, odd: None, resampler: None, begun: false, item: 1 };
                let mut out: Vec<u8> = sound.chunks(piece).flat_map(|p| input.take(p)).collect();
                assert!(input.begun);
                out.extend(input.finish());
                assert_eq!((input.begun, input.item), (false, 2));
                out
            };
            let whole = hear(sound.len());
            assert_eq!(whole.len(), expected);
            for piece in [1, 7, 4801] {
                assert!(hear(piece) == whole, "{rate} Hz in pieces of {piece}");
            }
        }
    }

    #[test]
    fn the_key_is_found_among_the_subprotocols() {
        let mut headers = HeaderMap::new();
        assert_eq!(key_in_protocols(&headers), None);
        headers.append(header::SEC_WEBSOCKET_PROTOCOL, "realtime, openai-beta.realtime-v1".parse().unwrap());
        assert_eq!(key_in_protocols(&headers), None);
        headers.append(header::SEC_WEBSOCKET_PROTOCOL, "x,openai-insecure-api-key.syr_a-b_c".parse().unwrap());
        assert_eq!(key_in_protocols(&headers), Some("syr_a-b_c"));
    }
}
