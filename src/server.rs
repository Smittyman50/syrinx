//! Puts the parts together and runs them until the server is told to stop.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::serve::ListenerExt;
use futures_util::FutureExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::adapters;
use crate::api::{self, App};
use crate::config::Config;
use crate::dashboard::Gpus;
use crate::editor::{self, ConfigFile};
use crate::engine::{Engine, Memory};
use crate::keys::KeyStore;
use crate::logs::Logs;
use crate::process::Processor;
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
    let default = &config.server.default_engine;
    ensure!(
        engines.iter().any(|e| e.id == *default && e.adapter.can_speak()),
        "default_engine is {default:?}, but that one only listens; it has to be a model that speaks"
    );
    engines.sort_by_key(|e| e.id != *default);
    memory.share_between(&engines);
    Ok(engines)
}

/// What outlasts a restart from the dashboard.
pub struct Host {
    pub file: ConfigFile,
    pub stats: Arc<Stats>,
    pub logs: Arc<Logs>,
    pub gpus: Gpus,
    pub processor: Processor,
    /// Held while the config file is changed.
    pub saving: Mutex<()>,
}

impl Host {
    pub fn new(config: &Path, logs: Arc<Logs>) -> Result<Arc<Host>> {
        Ok(Arc::new(Host {
            file: ConfigFile::new(config)?,
            stats: Arc::default(),
            logs,
            gpus: Gpus::default(),
            processor: Processor::default(),
            saving: Mutex::default(),
        }))
    }
}

/// Run the server with this config file until it is told to stop.
pub async fn serve(host: Arc<Host>, stop: CancellationToken) -> Result<()> {
    let text = host.file.read()?;
    let begun = begin(&host, &text, None).await?;
    serve_on(host, text, begun, stop).await
}

/// The same from the point where it listens.
pub async fn serve_on(host: Arc<Host>, text: String, begun: Begun, stop: CancellationToken) -> Result<()> {
    let file = Config::parse(&text, &host.file.base)?.stats_file();
    // Not worth refusing to speak over.
    if let Err(e) = host.stats.open(&file) {
        tracing::warn!("the stats are only kept until the program stops: {e:#}");
    }
    let saving = tokio::spawn(host.stats.clone().keep_saving());
    let result = run_again_and_again(&host, text, begun, stop).await;
    saving.abort();
    host.stats.save();
    result
}

async fn run_again_and_again(host: &Arc<Host>, mut text: String, begun: Begun, stop: CancellationToken) -> Result<()> {
    let Begun { mut listener, mut asked } = begun;
    loop {
        let at = listener.local_addr()?;
        if !run(host, &text, listener, &stop).await? {
            return Ok(());
        }
        host.stats.forget_sent();
        tracing::info!("starting again with the config file as it is now");
        let new = match host.file.read() {
            Ok(new) => begin(host, &new, Some((asked, at))).await.map(|begun| (new, begun)),
            Err(e) => Err(e),
        };
        let begun = match new {
            Ok((new, begun)) => {
                text = new;
                begun
            }
            Err(e) => {
                tracing::error!("that failed, so it goes on with the settings from before: {e:#}");
                begin(host, &text, Some((asked, at))).await?
            }
        };
        Begun { listener, asked } = begun;
    }
}

/// A server that listens, but doesn't answer yet.
pub struct Begun {
    pub listener: TcpListener,
    /// The address in the config file. Its port can be 0, for any that is free.
    pub asked: SocketAddr,
}

/// See whether this config can work, and listen. `before` is what the last run was asked to listen on,
/// and what that became.
pub async fn begin(host: &Host, text: &str, before: Option<(SocketAddr, SocketAddr)>) -> Result<Begun> {
    let file = || format!("in the config file {}", host.file.path.display());
    let config = Config::parse(text, &host.file.base).with_context(file)?;
    engines(&config, &host.file.base).with_context(file)?;
    let asked = config.server.listen;
    let at = before.filter(|(then, _)| *then == asked).map_or(asked, |(_, at)| at);
    let listener = TcpListener::bind(at).await.with_context(|| format!("can't listen on {at}"))?;
    Ok(Begun { listener, asked })
}

/// Returns true when it has to begin again, with the config file as it is then.
async fn run(host: &Arc<Host>, text: &str, listener: TcpListener, stop: &CancellationToken) -> Result<bool> {
    let base = &host.file.base;
    let config = Config::parse(text, base)?;
    let again = CancellationToken::new();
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
    tracing::info!("syrinx {} listens on {} with {} voices", crate::VERSION, listener.local_addr()?, voices.len());

    let (stopping, live) = (CancellationToken::new(), TaskTracker::new());
    let app = Arc::new(App {
        config: config.server,
        keys,
        library,
        engines,
        started: jiff::Timestamp::now(),
        host: host.clone(),
        config_revision: editor::revision(text),
        again: again.clone(),
        stopping: stopping.clone(),
        live: live.clone(),
    });
    // Small pieces of sound have to leave at once.
    let listener = listener.tap_io(|socket| {
        let _ = socket.set_nodelay(true);
    });
    let over = {
        let (stop, again, stopping) = (stop.clone(), again.clone(), stopping.clone());
        async move {
            tokio::select! { () = stop.cancelled() => {}, () = again.cancelled() => {} }
            stopping.cancel();
        }
        .shared()
    };
    let serving = axum::serve(listener, api::router(app.clone())).with_graceful_shutdown(over.clone());
    // It doesn't know of WebSockets that are open.
    live.close();
    let result = tokio::select! {
        result = async { let result = serving.into_future().await; live.wait().await; result } => result,
        () = async { over.await; tokio::time::sleep(FINISH).await } => Ok(()),
    };
    stop_engines.cancel();
    for engine in running {
        let _ = engine.await;
    }
    app.keys.flush();
    tracing::info!("stopped");
    result?;
    Ok(again.is_cancelled() && !stop.is_cancelled())
}
