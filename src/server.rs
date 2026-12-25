//! Puts the parts together and runs them until the server is told to stop.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::serve::ListenerExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::adapters;
use crate::api::{self, App};
use crate::config::Config;
use crate::dashboard::Gpus;
use crate::engine::{Engine, Memory};
use crate::keys::KeyStore;
use crate::stats::Stats;
use crate::voices::Library;

/// How long speech in progress may go on after the server is told to stop.
const FINISH: Duration = Duration::from_secs(10);

/// The engines in the config, the default one first.
pub fn engines(config: &Config, base: &Path) -> Result<Vec<Arc<Engine>>> {
    let memory = Arc::new(Memory::default());
    let mut engines = config
        .engines
        .iter()
        .map(|(id, c)| {
            let adapter = adapters::build(c, base).with_context(|| format!("in [engines.{id}]"))?;
            Ok(Arc::new(Engine::new(id, c.clone(), adapter, memory.clone())))
        })
        .collect::<Result<Vec<_>>>()?;
    engines.sort_by_key(|e| e.id != config.server.default_engine);
    memory.share_between(&engines);
    Ok(engines)
}

pub async fn serve(config: Config, base: &Path, stop: CancellationToken) -> Result<()> {
    let listener = TcpListener::bind(config.server.listen)
        .await
        .with_context(|| format!("can't listen on {}", config.server.listen))?;
    run(config, base, listener, stop).await
}

pub async fn run(config: Config, base: &Path, listener: TcpListener, stop: CancellationToken) -> Result<()> {
    let keys = KeyStore::open(config.keys_file())?;
    if !config.server.require_keys {
        tracing::warn!("require_keys is false: anyone who can reach this server can use it and change its voices");
    } else if keys.list()?.is_empty() {
        tracing::warn!("there are no API keys yet, so every request is refused; make one with: syrinx key add <name>");
    }
    let library = Arc::new(Library::open(&config.server.voices_dir)?);
    let (voices, problems) = library.list()?;
    for (name, why) in problems {
        tracing::warn!("the voice {name} can't be used: {why}");
    }
    let engines = engines(&config, base)?;

    // Engines outlast `stop` a little, so that speech in progress can finish.
    let stop_engines = CancellationToken::new();
    let running: Vec<_> =
        engines.iter().map(|e| tokio::spawn(e.clone().run(library.clone(), stop_engines.clone()))).collect();
    tracing::info!(
        "syrinx {} listens on {} with {} voices",
        env!("CARGO_PKG_VERSION"),
        listener.local_addr()?,
        voices.len()
    );

    let app = Arc::new(App {
        config: config.server,
        keys,
        library,
        engines,
        started: jiff::Timestamp::now(),
        stats: Arc::new(Stats::default()),
        gpus: Gpus::default(),
    });
    // Small pieces of sound have to leave at once.
    let listener = listener.tap_io(|socket| {
        let _ = socket.set_nodelay(true);
    });
    let serving =
        axum::serve(listener, api::router(app.clone())).with_graceful_shutdown(stop.clone().cancelled_owned());
    let result = tokio::select! {
        result = serving.into_future() => result,
        () = async { stop.cancelled().await; tokio::time::sleep(FINISH).await } => Ok(()),
    };
    stop_engines.cancel();
    for engine in running {
        let _ = engine.await;
    }
    app.keys.flush();
    tracing::info!("stopped");
    Ok(result?)
}
