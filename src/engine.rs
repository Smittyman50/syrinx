//! One engine: started, watched and restarted here, with a queue in front of it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::adapters::{Adapter, Endpoint, EngineError, Placement};
use crate::config::{Device, EngineConfig};
use crate::fsutil::random_hex;
use crate::process::{self, Tie};
use crate::voices::{Library, Prepared, Voice};

/// How long a request waits for an engine that is loading. Clients such as Agent HQ give up on the
/// first sound after 30 seconds, and are better served by an error just before that.
const WAIT_FOR_START: Duration = Duration::from_secs(25);
const CHECK_EVERY: Duration = Duration::from_secs(15);
const MAX_PAUSE: Duration = Duration::from_secs(60);

pub struct Engine {
    pub id: String,
    pub config: EngineConfig,
    pub adapter: Box<dyn Adapter>,
    state: watch::Sender<State>,
    slots: Arc<Semaphore>,
    waiting: AtomicUsize,
}

#[derive(Clone)]
enum State {
    Starting,
    Ready(Arc<Instance>),
    Failed(String),
}

/// One run of the engine's program.
pub struct Instance {
    pub endpoint: Endpoint,
    /// The voices it has been given, with their revisions.
    loaded: tokio::sync::Mutex<HashMap<String, String>>,
    stuck: Notify,
}

impl Instance {
    /// It makes no sound any more: have it killed and started again.
    pub fn is_stuck(&self) {
        self.stuck.notify_one();
    }
}

/// The right to use the engine for one request. Dropping it lets the next one in.
pub struct Lease {
    pub instance: Arc<Instance>,
    _slot: OwnedSemaphorePermit,
}

#[derive(Debug, thiserror::Error)]
pub enum Unavailable {
    #[error("too many requests are waiting for it")]
    Busy,
    #[error("it is still loading")]
    Loading,
    #[error("it isn't running: {0}")]
    Failed(String),
}

struct Running {
    child: Child,
    _tie: Tie,
    instance: Arc<Instance>,
}

impl Engine {
    pub fn new(id: &str, config: EngineConfig, adapter: Box<dyn Adapter>) -> Engine {
        Engine {
            id: id.to_owned(),
            adapter,
            state: watch::Sender::new(State::Starting),
            slots: Arc::new(Semaphore::new(config.slots)),
            waiting: AtomicUsize::new(0),
            config,
        }
    }

    pub fn is_loaded(&self) -> bool {
        matches!(*self.state.borrow(), State::Ready(_))
    }

    pub fn is_called(&self, name: &str) -> bool {
        self.id.eq_ignore_ascii_case(name) || self.config.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
    }

    // ----------------------------------------------------------------- using it

    /// Wait for a turn.
    pub async fn lease(&self) -> Result<Lease, Unavailable> {
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let before = self.waiting.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(&self.waiting);
        if before >= self.config.queue_limit + self.slots.available_permits() {
            return Err(Unavailable::Busy);
        }
        self.ready().await?;
        let slot = self.slots.clone().acquire_owned().await.expect("never closed");
        // It may have been restarted during the wait.
        Ok(Lease { instance: self.ready().await?, _slot: slot })
    }

    async fn ready(&self) -> Result<Arc<Instance>, Unavailable> {
        let mut state = self.state.subscribe();
        let settled = timeout(WAIT_FOR_START, state.wait_for(|s| !matches!(s, State::Starting))).await;
        match settled {
            Ok(Ok(state)) => match &*state {
                State::Ready(instance) => Ok(instance.clone()),
                State::Failed(why) => Err(Unavailable::Failed(why.clone())),
                State::Starting => unreachable!("waited for something else"),
            },
            _ => Err(Unavailable::Loading),
        }
    }

    /// Give the voice to the engine, unless it already has it.
    pub async fn load_voice(&self, instance: &Instance, name: &str, voice: &Prepared) -> Result<(), EngineError> {
        let mut loaded = instance.loaded.lock().await;
        if loaded.get(name) == Some(&voice.revision) {
            return Ok(());
        }
        loaded.remove(name);
        self.adapter.load_voice(&instance.endpoint, name, voice).await?;
        loaded.insert(name.to_owned(), voice.revision.clone());
        Ok(())
    }

    /// Take a deleted voice out of the engine's memory.
    pub async fn forget_voice(&self, name: &str) {
        let State::Ready(instance) = self.state.borrow().clone() else { return };
        if instance.loaded.lock().await.remove(name).is_some()
            && let Err(e) = self.adapter.unload_voice(&instance.endpoint, name).await
        {
            tracing::warn!(engine = self.id, "it still has the deleted voice {name} in memory: {e}");
        }
    }

    // ----------------------------------------------------------------- running it

    /// Keep the engine running until `stop`.
    pub async fn run(self: Arc<Self>, library: Arc<Library>, stop: CancellationToken) {
        let mut pause = Duration::from_secs(1);
        loop {
            let started = tokio::select! {
                started = self.start() => started,
                () = stop.cancelled() => return,
            };
            match started {
                Ok(mut running) => {
                    let since = Instant::now();
                    self.state.send_replace(State::Ready(running.instance.clone()));
                    let warm_up = tokio::spawn(self.clone().give_voices(library.clone()));
                    let why = tokio::select! {
                        why = self.watch(&mut running) => why,
                        () = stop.cancelled() => String::new(),
                    };
                    warm_up.abort();
                    self.state.send_replace(State::Starting);
                    let _ = running.child.kill().await;
                    if stop.is_cancelled() {
                        return;
                    }
                    tracing::error!(engine = self.id, "{why}; starting it again");
                    if since.elapsed() > MAX_PAUSE {
                        pause = Duration::from_secs(1);
                    }
                }
                Err(e) => {
                    tracing::error!(engine = self.id, "it didn't start: {e:#}; trying again in {} s", pause.as_secs());
                    self.state.send_replace(State::Failed(e.to_string()));
                }
            }
            tokio::select! {
                () = sleep(pause) => {}
                () = stop.cancelled() => return,
            }
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }

    async fn start(&self) -> Result<Running> {
        let places: &[Placement] = match self.config.device {
            Device::Cpu => &[Placement::Cpu],
            Device::Gpu => &[Placement::Gpu, Placement::Cpu],
            Device::Auto => &[Placement::Best, Placement::Cpu],
        };
        let mut result = self.start_at(places[0]).await;
        for &place in &places[1..] {
            if let Err(e) = &result {
                tracing::warn!(engine = self.id, "it didn't start on the GPU, so it starts on the CPU: {e:#}");
                result = self.start_at(place).await;
            }
        }
        result
    }

    async fn start_at(&self, placement: Placement) -> Result<Running> {
        // The engine can't tell which port it took, so a free one is found for it.
        let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
        let name = format!("syrinx-{}-{}", self.id, random_hex(8));
        let mut command = Command::new(&self.config.program);
        command.args(self.adapter.arguments(port, placement, &name));
        let begun = Instant::now();
        tracing::info!(engine = self.id, "starting {} ({placement:?})", self.config.program.display());
        let (mut child, tie) = process::spawn(command)
            .map_err(|e| anyhow!(e).context(format!("can't run {}", self.config.program.display())))?;
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        self.log(child.stdout.take(), &tail);
        self.log(child.stderr.take(), &tail);

        let http = reqwest::Client::builder()
            .no_proxy() // it's on this machine
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let endpoint = Endpoint { http, url: format!("http://127.0.0.1:{port}"), instance: name };
        let limit = Duration::from_secs(self.config.start_timeout_seconds);
        loop {
            if let Some(status) = child.try_wait()? {
                sleep(Duration::from_millis(100)).await; // its last words may still be on the way
                let said: Vec<String> = tail.lock().unwrap().drain(..).collect();
                return Err(anyhow!("{}", said.join(" | ")).context(format!("it stopped while loading ({status})")));
            }
            if self.adapter.is_ready(&endpoint).await {
                tracing::info!(engine = self.id, "ready after {:.1} s", begun.elapsed().as_secs_f64());
                let instance = Arc::new(Instance { endpoint, loaded: Default::default(), stuck: Notify::new() });
                return Ok(Running { child, _tie: tie, instance });
            }
            if begun.elapsed() > limit {
                let _ = child.kill().await;
                bail!("it didn't finish loading within {} seconds", limit.as_secs());
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    /// Returns why the engine has to be started again.
    async fn watch(&self, running: &mut Running) -> String {
        let mut missed = 0;
        loop {
            tokio::select! {
                status = running.child.wait() => {
                    return status.map_or("it stopped".into(), |s| format!("it stopped ({s})"));
                }
                () = running.instance.stuck.notified() => return "it is stuck".into(),
                () = sleep(CHECK_EVERY) => {
                    missed = if self.adapter.is_alive(&running.instance.endpoint).await { 0 } else { missed + 1 };
                    if missed == 3 {
                        return "it no longer answers".into();
                    }
                }
            }
        }
    }

    /// Hand every voice to a fresh engine, so the first request doesn't have to wait for that. One at
    /// a time, and each in turn with the requests that are waiting.
    async fn give_voices(self: Arc<Self>, library: Arc<Library>) {
        let listing = library.clone();
        let Ok(Ok((voices, _))) = tokio::task::spawn_blocking(move || listing.list()).await else { return };
        let mut given = 0;
        for voice in voices {
            if voice.unusable_by(&*self.adapter).is_some() {
                continue;
            }
            let name = voice.meta.name;
            let Ok(lease) = self.lease().await else { return };
            // It may have been changed or deleted while others had their turn.
            let Ok(Some(voice)) = library.get(&name) else { continue };
            match self.clone().prepared(library.clone(), voice).await {
                Ok(prepared) => match self.load_voice(&lease.instance, &name, &prepared).await {
                    Ok(()) => given += 1,
                    Err(e) => tracing::warn!(engine = self.id, "it didn't take the voice {name}: {e}"),
                },
                Err(e) => tracing::warn!(engine = self.id, "can't prepare the voice {name}: {e:#}"),
            }
        }
        tracing::info!(engine = self.id, "has {given} voices");
    }

    pub async fn prepared(self: Arc<Self>, library: Arc<Library>, voice: Voice) -> Result<Prepared> {
        tokio::task::spawn_blocking(move || library.prepared(&voice, &self.id, &*self.adapter)).await?
    }

    fn log(&self, output: Option<impl AsyncRead + Unpin + Send + 'static>, tail: &Arc<Mutex<VecDeque<String>>>) {
        let Some(output) = output else { return };
        let (id, tail) = (self.id.clone(), tail.clone());
        let filter = self.adapter.log_filter();
        tokio::spawn(async move {
            let mut lines = BufReader::new(output).split(b'\n');
            while let Ok(Some(line)) = lines.next_segment().await {
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end();
                if line.is_empty() || !filter(line) {
                    continue;
                }
                tracing::debug!(engine = id, "| {line}");
                let mut tail = tail.lock().unwrap();
                tail.push_back(line.to_owned());
                if tail.len() > 6 {
                    tail.pop_front();
                }
            }
        });
    }
}
