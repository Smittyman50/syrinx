//! The page that shows how the server is doing. The page itself holds nothing secret and needs no key;
//! what it shows comes from [`data`], which does. Looking never loads an engine. Its buttons need a key
//! that is an `admin`, even on a server that otherwise needs no keys.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};

use crate::api::{ApiError, App, blocking, read_json};
use crate::editor::{self, Saved};
use crate::engine::Engine;
use crate::keys::Permission;
use crate::process;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(|| file("text/html; charset=utf-8", include_str!("dashboard/index.html"))))
        .route("/dashboard/style.css", get(|| file("text/css; charset=utf-8", include_str!("dashboard/style.css"))))
        .route("/dashboard/app.js", get(|| file("text/javascript; charset=utf-8", include_str!("dashboard/app.js"))))
        .route("/dashboard/data", get(data))
        .route("/dashboard/logs", get(logs))
        .route("/dashboard/requests", delete(clear_requests))
        .route("/dashboard/requests/{id}", get(sent))
        .route("/dashboard/config", get(config).put(save_config))
        .route("/dashboard/config/check", post(check_config))
        .route("/dashboard/restart", post(restart))
        .route("/dashboard/models/{id}/load", post(load))
        .route("/dashboard/models/{id}/unload", post(unload))
        .route("/dashboard/keys", get(keys).post(make_key))
        .route("/dashboard/keys/{id}", delete(revoke_key))
}

async fn file(kind: &'static str, text: &'static str) -> Response {
    // Nothing from elsewhere, and nobody else's page around it.
    const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                          img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "no-cache"),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (HeaderName::from_static("referrer-policy"), "no-referrer"),
    ];
    (headers, text).into_response()
}

#[derive(Deserialize)]
struct Since {
    /// The number of the last finished request the page already has.
    #[serde(default)]
    after: u64,
}

async fn data(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    since: Result<Query<Since>, QueryRejection>,
) -> Result<Response, ApiError> {
    app.allow(&headers, Permission::ViewDashboard)?;
    let admin = app.key(&headers, Permission::Admin).is_ok();
    let host = &app.host;
    let cards = host.gpus.look().await;
    let engines: Vec<Value> = app
        .engines
        .iter()
        .enumerate()
        .map(|(i, engine)| {
            let status = engine.status();
            let memory = status.process.and_then(process::memory_of);
            let gpu_memory = status.process.and_then(|p| cards.used_by(p));
            json!({
                "id": engine.id,
                "adapter": engine.config.adapter,
                "default": i == 0,
                "on_demand": engine.config.on_demand(),
                "slots": engine.config.slots,
                "listens": engine.adapter.can_transcribe() || engine.adapter.can_transcribe_live(),
                "status": status,
                "memory": memory,
                "gpu_memory": gpu_memory,
            })
        })
        .collect();
    let requests = host.stats.since(since.map_or(0, |Query(s)| s.after));
    let body = json!({
        "admin": admin,
        "version": crate::VERSION,
        "started": app.started,
        "now": jiff::Timestamp::now(),
        "counting_since": host.stats.counting_since(),
        "memory": process::memory(),
        "processor": {
            "busy": host.processor.busy(),
            "name": process::processor_name(),
            "cores": std::thread::available_parallelism().ok(),
        },
        "gpus": cards.cards,
        "engines": engines,
        "requests": requests,
        "log": host.logs.summary(),
        // The file has something that this run didn't start with.
        "config_changed": host.file.read().is_ok_and(|text| editor::revision(&text) != app.config_revision),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response())
}

// --------------------------------------------------------------------- buttons

fn engine<'a>(app: &'a App, id: &str) -> Result<&'a Arc<Engine>, ApiError> {
    let found = app.engines.iter().find(|e| e.id == id);
    found.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "there is no model with this name"))
}

async fn load(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?.name;
    let engine = engine(&app, &id)?;
    tracing::info!(key, engine = engine.id, "asked to load it");
    engine.load();
    Ok(axum::Json(json!({"state": engine.status().state})).into_response())
}

async fn unload(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?.name;
    let engine = engine(&app, &id)?;
    tracing::info!(key, engine = engine.id, "asked to unload it");
    if !engine.unload("unloaded on the dashboard").await {
        return Err(ApiError::new(StatusCode::CONFLICT, format!("{} is busy; try again when it's done", engine.id)));
    }
    Ok(axum::Json(json!({"state": engine.status().state})).into_response())
}

async fn keys(State(app): State<Arc<App>>, headers: HeaderMap) -> Result<Response, ApiError> {
    let own = app.key(&headers, Permission::Admin)?.id;
    let shared = app.clone();
    let keys = blocking("the API keys can't be read", move || shared.keys.list()).await?;
    let used = app.keys.used();
    let keys: Vec<Value> = keys
        .iter()
        .map(|k| {
            json!({
                "id": k.id,
                "name": k.name,
                "permissions": k.permissions,
                "created": k.created,
                "used": used.get(&k.id),
                "own": k.id == own,
            })
        })
        .collect();
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(json!({"keys": keys}))).into_response())
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    permissions: Vec<Permission>,
}

async fn make_key(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?.name;
    let NewKey { name, mut permissions } = read_json(body, 10_000).await?;
    let name = name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(ApiError::bad("a key needs a name of at most 64 characters"));
    }
    permissions.dedup();
    if permissions.is_empty() {
        return Err(ApiError::bad("a key needs at least one permission"));
    }
    let shared = app.clone();
    let (wanted, may) = (name.clone(), permissions.clone());
    let made = blocking("the API key can't be saved", move || {
        if shared.keys.list()?.iter().any(|k| k.name.eq_ignore_ascii_case(&wanted)) {
            return Ok(None);
        }
        shared.keys.add(&wanted, &may).map(Some)
    });
    let Some(secret) = made.await? else {
        return Err(ApiError::new(StatusCode::CONFLICT, format!("there is already a key called {name}")));
    };
    let may: Vec<_> = permissions.iter().map(ToString::to_string).collect();
    tracing::info!(key, "made the key {name:?}, which may {}", may.join(", "));
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(json!({"name": name, "key": secret}))).into_response())
}

async fn revoke_key(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?;
    if key.id == id {
        return Err(ApiError::new(StatusCode::CONFLICT, "this is the key you are using"));
    }
    let shared = app.clone();
    let revoked = blocking("the API key can't be revoked", move || {
        if !shared.keys.list()?.iter().any(|k| k.id == id) {
            return Ok(None);
        }
        shared.keys.revoke(&id).map(Some)
    });
    let Some(revoked) = revoked.await? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "there is no such key"));
    };
    tracing::info!(key = key.name, "revoked the key {:?}", revoked.name);
    Ok(axum::Json(json!({"name": revoked.name, "status": "revoked"})).into_response())
}

async fn logs(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    since: Result<Query<Since>, QueryRejection>,
) -> Result<Response, ApiError> {
    app.allow(&headers, Permission::ViewDashboard)?;
    let mut lines = app.host.logs.since(since.map_or(0, |Query(s)| s.after));
    // What an engine prints isn't ours, so it can't be promised to be free of anything private.
    if app.key(&headers, Permission::Admin).is_err() {
        lines.retain(|l| l.level != "engine");
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(json!({"lines": lines}))).into_response())
}

/// The text of a request and its settings, which only an `admin` gets to see.
async fn sent(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>) -> Result<Response, ApiError> {
    app.key(&headers, Permission::Admin)?;
    let Some(sent) = app.host.stats.sent(id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "what this request sent isn't kept"));
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(&*sent)).into_response())
}

async fn clear_requests(State(app): State<Arc<App>>, headers: HeaderMap) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?.name;
    app.host.stats.clear();
    tracing::info!(key, "cleared the list of requests");
    Ok(axum::Json(json!({"status": "cleared"})).into_response())
}

// --------------------------------------------------------------------- the config file

const MAX_CONFIG: usize = 200_000;

async fn config(State(app): State<Arc<App>>, headers: HeaderMap) -> Result<Response, ApiError> {
    app.key(&headers, Permission::Admin)?;
    let host = app.host.clone();
    let shown = blocking("the config file can't be read", move || host.file.show()).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(shown)).into_response())
}

#[derive(Deserialize)]
struct NewConfig {
    text: String,
    #[serde(default)]
    revision: String,
}

/// Says what is wrong with a text, before it is saved.
async fn check_config(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Result<Response, ApiError> {
    app.key(&headers, Permission::Admin)?;
    let new: NewConfig = read_json(body, MAX_CONFIG).await?;
    let host = app.host.clone();
    let wrong = blocking("the config file can't be read", move || {
        let old = host.file.read()?;
        Ok(host.file.check_change(&old, &new.text).err().map(|e| format!("{e:#}")))
    });
    Ok(axum::Json(json!({"problem": wrong.await?})).into_response())
}

async fn save_config(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?.name;
    let new: NewConfig = read_json(body, MAX_CONFIG).await?;
    let revision = editor::revision(&new.text);
    let shared = app.clone();
    let saved = blocking("the config file can't be saved", move || {
        let _one_at_a_time = shared.host.saving.lock().unwrap();
        shared.host.file.save(&new.text, &new.revision)
    });
    match saved.await? {
        Saved::Done => {}
        Saved::Wrong(why) => return Err(ApiError::bad(why)),
        Saved::Outdated => {
            return Err(ApiError::new(StatusCode::CONFLICT, "the file was changed by somebody else in the meantime"));
        }
    }
    tracing::info!(key, "changed the config file; it counts after a restart");
    Ok(axum::Json(json!({"revision": revision})).into_response())
}

/// Begin again with the config file as it is now. Speech in progress gets a little time to finish.
async fn restart(State(app): State<Arc<App>>, headers: HeaderMap) -> Result<Response, ApiError> {
    let key = app.key(&headers, Permission::Admin)?.name;
    let host = app.host.clone();
    let found = blocking("the config file can't be read", move || {
        let text = host.file.read()?;
        Ok(host.file.check(&text).map_err(|e| format!("{e:#}")))
    });
    let config = found.await?.map_err(|why| {
        ApiError::new(StatusCode::CONFLICT, format!("Syrinx wouldn't start with this config file: {why}"))
    })?;
    // The page has to be opened at another port then.
    let port = Some(config.server.listen).filter(|l| *l != app.config.listen).map(|l| l.port());
    tracing::info!(key, "asked to start again");
    app.again.cancel();
    Ok((StatusCode::ACCEPTED, axum::Json(json!({"status": "restarting", "port": port}))).into_response())
}

// --------------------------------------------------------------------- NVIDIA cards

const LOOK_EVERY: Duration = Duration::from_secs(5);
/// On a machine without a card, or with a driver that doesn't answer.
const LOOK_AGAIN: Duration = Duration::from_secs(300);
const MB: u64 = 1 << 20;
/// The name is last, because it could have a comma in it.
const CARD: &str = "--query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,\
                    clocks.sm,clocks.mem,driver_version,name";

/// What nvidia-smi says, asked only while somebody is looking.
#[derive(Default)]
pub struct Gpus(Mutex<Option<(Instant, Arc<Cards>)>>);

#[derive(Default, Debug, PartialEq)]
struct Cards {
    cards: Vec<Card>,
    /// Bytes for each process.
    used: Vec<(u32, u64)>,
}

#[derive(Serialize, Debug, PartialEq)]
struct Card {
    name: String,
    busy_percent: Option<u64>,
    used: Option<u64>,
    total: Option<u64>,
    /// Degrees Celsius.
    temperature: Option<f64>,
    /// Watts, and how many it may take.
    power: Option<f64>,
    power_limit: Option<f64>,
    /// MHz.
    clock: Option<f64>,
    memory_clock: Option<f64>,
    driver: Option<String>,
}

impl Gpus {
    async fn look(&self) -> Arc<Cards> {
        let mut last = self.0.lock().await;
        if let Some((at, cards)) = &*last
            && at.elapsed() < if cards.cards.is_empty() { LOOK_AGAIN } else { LOOK_EVERY }
        {
            return cards.clone();
        }
        let mut found = Cards::default();
        if let Some(text) = ask(CARD).await {
            found.cards = read_cards(&text);
        }
        if !found.cards.is_empty()
            && let Some(text) = ask("--query-compute-apps=pid,used_memory").await
        {
            found.used = read_used(&text);
        }
        let found = Arc::new(found);
        *last = Some((Instant::now(), found.clone()));
        found
    }
}

impl Cards {
    fn used_by(&self, process: u32) -> Option<u64> {
        // A process on two cards has a line for each.
        let used = self.used.iter().filter(|(p, _)| *p == process).map(|(_, bytes)| bytes);
        used.copied().reduce(|a, b| a + b)
    }
}

async fn ask(query: &str) -> Option<String> {
    let mut command = Command::new("nvidia-smi");
    command.args([query, "--format=csv,noheader,nounits"]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let out = timeout(Duration::from_secs(3), command.output()).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Lines like `12, 1024, 24564, 41, 25.31, 450.00, 210, 405, 620.70, NVIDIA GeForce RTX 4090`. What a card doesn't tell is `[N/A]`.
fn read_cards(text: &str) -> Vec<Card> {
    let card = |line: &str| {
        let mut parts = line.splitn(10, ',').map(str::trim);
        let mut number = || parts.next()?.parse::<f64>().ok();
        let (busy, used, total) = (number(), number(), number());
        let (temperature, power, power_limit) = (number(), number(), number());
        let (clock, memory_clock) = (number(), number());
        let driver = parts.next().filter(|d| !d.starts_with('[')).map(str::to_owned);
        let name = parts.next()?.to_owned();
        let bytes = |megabytes: f64| megabytes as u64 * MB;
        Some(Card {
            name,
            busy_percent: busy.map(|b| b as u64),
            used: used.map(bytes),
            total: total.map(bytes),
            temperature,
            power,
            power_limit,
            clock,
            memory_clock,
            driver,
        })
    };
    text.lines().filter_map(card).collect()
}

fn read_used(text: &str) -> Vec<(u32, u64)> {
    let used = |line: &str| {
        let (process, used) = line.split_once(',')?;
        Some((process.trim().parse().ok()?, used.trim().parse::<u64>().ok()? * MB))
    };
    text.lines().filter_map(used).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_smi_is_read() {
        let cards = read_cards(
            "12, 1024, 6138, 41, 25.5, 70.00, 210, 405, 620.70, NVIDIA RTX A2000\n\
[N/A], 5, 10, 30, [N/A], [N/A], [N/A], [N/A], [N/A], Odd, one\n\n",
        );
        assert_eq!(
            cards,
            [
                Card {
                    name: "NVIDIA RTX A2000".into(),
                    busy_percent: Some(12),
                    used: Some(1024 * MB),
                    total: Some(6138 * MB),
                    temperature: Some(41.0),
                    power: Some(25.5),
                    power_limit: Some(70.0),
                    clock: Some(210.0),
                    memory_clock: Some(405.0),
                    driver: Some("620.70".into()),
                },
                Card {
                    name: "Odd, one".into(),
                    busy_percent: None,
                    used: Some(5 * MB),
                    total: Some(10 * MB),
                    temperature: Some(30.0),
                    power: None,
                    power_limit: None,
                    clock: None,
                    memory_clock: None,
                    driver: None,
                },
            ]
        );
        let used = read_used("12, 100\n13, [N/A]\n12, 50\n");
        let cards = Cards { cards, used };
        assert_eq!((cards.used_by(12), cards.used_by(13)), (Some(150 * MB), None));
    }
}
