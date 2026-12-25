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
use crate::engine::Engine;
use crate::keys::Permission;
use crate::process;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(|| file("text/html; charset=utf-8", include_str!("dashboard/index.html"))))
        .route("/dashboard/style.css", get(|| file("text/css; charset=utf-8", include_str!("dashboard/style.css"))))
        .route("/dashboard/app.js", get(|| file("text/javascript; charset=utf-8", include_str!("dashboard/app.js"))))
        .route("/dashboard/data", get(data))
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
    let cards = app.gpus.look().await;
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
                "status": status,
                "memory": memory,
                "gpu_memory": gpu_memory,
            })
        })
        .collect();
    let requests = app.stats.since(since.map_or(0, |Query(s)| s.after));
    let body = json!({
        "admin": admin,
        "version": env!("CARGO_PKG_VERSION"),
        "started": app.started,
        "now": jiff::Timestamp::now(),
        "memory": process::memory(),
        "gpus": cards.cards,
        "engines": engines,
        "requests": requests,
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

// --------------------------------------------------------------------- NVIDIA cards

const LOOK_EVERY: Duration = Duration::from_secs(5);
/// On a machine without a card, or with a driver that doesn't answer.
const LOOK_AGAIN: Duration = Duration::from_secs(300);
const MB: u64 = 1 << 20;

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
        if let Some(text) = ask("--query-gpu=name,utilization.gpu,memory.used,memory.total").await {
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

/// Lines like `NVIDIA GeForce RTX 4090, 12, 1024, 24564`. What a card doesn't tell is `[N/A]`.
fn read_cards(text: &str) -> Vec<Card> {
    let card = |line: &str| {
        let mut parts = line.rsplitn(4, ',').map(str::trim);
        let mut number = || parts.next()?.parse::<u64>().ok();
        let (total, used, busy_percent) = (number(), number(), number());
        let name = parts.next()?.to_owned();
        Some(Card { name, busy_percent, used: used.map(|m| m * MB), total: total.map(|m| m * MB) })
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
        let cards = read_cards("NVIDIA RTX A2000, 12, 1024, 6138\nOdd, one, [N/A], 5, 10\n\n");
        assert_eq!(
            cards,
            [
                Card {
                    name: "NVIDIA RTX A2000".into(),
                    busy_percent: Some(12),
                    used: Some(1024 * MB),
                    total: Some(6138 * MB)
                },
                Card { name: "Odd, one".into(), busy_percent: None, used: Some(5 * MB), total: Some(10 * MB) },
            ]
        );
        let used = read_used("12, 100\n13, [N/A]\n12, 50\n");
        let cards = Cards { cards, used };
        assert_eq!((cards.used_by(12), cards.used_by(13)), (Some(150 * MB), None));
    }
}
