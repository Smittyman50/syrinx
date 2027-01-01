//! One engine: started, watched and restarted here, with a queue in front of it.
//!
//! One that is loaded on demand is started by the first request, and stopped when nobody has used it
//! for a while or when another engine needs its memory. Any engine can also be unloaded by hand, and is
//! then started again by the next request.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Map;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::adapters::{Adapter, Endpoint, EngineError, Placement, SpeechRequest};
use crate::config::{Device, EngineConfig};
use crate::fsutil::random_hex;
use crate::process::{self, Tie};
use crate::voices::{Library, Prepared, Voice};

/// How long a request waits for an engine that is loading. Clients such as Agent HQ give up on the
/// first sound after 30 seconds, and are better served by an error just before that.
const WAIT_FOR_START: Duration = Duration::from_secs(25);
const CHECK_EVERY: Duration = Duration::from_secs(15);
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// How long requests are refused after there was too little memory, before it is tried again.
const MEMORY_PAUSE: Duration = Duration::from_secs(5);
const IDLE_STOP: u64 = 600;
const GB: f64 = 1e9;

/// What engines have to agree on: who gets the memory.
#[derive(Default)]
pub struct Memory {
    engines: OnceLock<Vec<Weak<Engine>>>,
    /// Promised to engines that are starting, and don't use all of it yet.
    promised: Mutex<u64>,
}

/// Memory for an engine that is starting. Dropped once it has loaded.
struct Promise<'a> {
    memory: &'a Memory,
    bytes: u64,
}

impl Drop for Promise<'_> {
    fn drop(&mut self) {
        *self.memory.promised.lock().unwrap() -= self.bytes;
    }
}

impl Memory {
    pub fn share_between(&self, engines: &[Arc<Engine>]) {
        let _ = self.engines.set(engines.iter().map(Arc::downgrade).collect());
    }

    /// Set memory aside, if there is enough. Otherwise say how much there is.
    fn promise(&self, bytes: u64, must_fit: bool) -> Result<Promise<'_>, u64> {
        let mut promised = self.promised.lock().unwrap();
        let free = process::free_memory().map_or(u64::MAX, |f| f.saturating_sub(*promised));
        if must_fit && free < bytes {
            return Err(free);
        }
        *promised += bytes;
        Ok(Promise { memory: self, bytes })
    }

    /// Set memory aside for an engine. If it `must_fit`, there has to be enough, and engines that are
    /// loaded on demand and that nobody is using are stopped for it, the longest unused first.
    async fn make_room(&self, engine: &Engine, must_fit: bool) -> Result<Promise<'_>> {
        let bytes = (engine.config.memory_gb.unwrap_or(0.0) * GB) as u64;
        let mut others: Vec<_> = self.engines.get().into_iter().flatten().filter_map(Weak::upgrade).collect();
        others.retain(|e| e.id != engine.id && e.config.on_demand());
        others.sort_by_key(|e| *e.used.lock().unwrap());
        let mut others = others.into_iter();
        loop {
            let free = match self.promise(bytes, must_fit) {
                Ok(promise) => return Ok(promise),
                Err(free) => free,
            };
            let Some(other) = others.next() else {
                bail!("it needs {:.1} GB of memory and {:.1} GB is free", bytes as f64 / GB, free as f64 / GB);
            };
            other.unload("its memory was needed").await;
        }
    }
}

pub struct Engine {
    pub id: String,
    pub config: EngineConfig,
    pub adapter: Box<dyn Adapter>,
    state: watch::Sender<State>,
    slots: Arc<Semaphore>,
    waiting: AtomicUsize,
    /// Set while a voice is warmed up. Still set at a start, it means the engine died of that.
    warming: AtomicBool,
    /// When a request last ended.
    used: Arc<Mutex<Instant>>,
    memory: Arc<Memory>,
    /// How often it broke while it ran, and what last went wrong.
    broke: AtomicUsize,
    fault: Mutex<Option<Fault>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Fault {
    pub at: Timestamp,
    pub what: String,
}

/// How an engine is doing, for the dashboard.
#[derive(Debug, Serialize)]
pub struct Status {
    /// stopped, starting, ready or failed
    pub state: &'static str,
    /// Why it failed.
    pub why: Option<String>,
    /// Where it runs: cpu, gpu, or auto when the engine chose for itself.
    pub place: Option<&'static str>,
    pub process: Option<u32>,
    pub ready_since: Option<Timestamp>,
    /// How many voices it has been given, if it speaks.
    pub voices: Option<usize>,
    pub waiting: usize,
    /// How often it had to be started again because it broke.
    pub broke: usize,
    pub fault: Option<Fault>,
}

#[derive(Clone)]
enum State {
    /// Not running until somebody wants it.
    Stopped,
    Starting,
    Ready(Arc<Instance>),
    Failed(String),
}

/// One run of the engine's program.
pub struct Instance {
    pub endpoint: Endpoint,
    process: Option<u32>,
    placement: Placement,
    since: Timestamp,
    /// The voices it has been given, with their revisions.
    loaded: tokio::sync::Mutex<HashMap<String, String>>,
    stuck: Notify,
    /// It has to go, and why. All the slots come along, so nobody is using it.
    given_up: Mutex<Option<(&'static str, OwnedSemaphorePermit)>>,
    give_up: Notify,
}

impl Instance {
    /// It no longer gets anywhere: have it killed and started again.
    pub fn is_stuck(&self) {
        self.stuck.notify_one();
    }
}

/// The right to use the engine for one request. Dropping it lets the next one in.
pub struct Lease {
    pub instance: Arc<Instance>,
    used: Arc<Mutex<Instant>>,
    _slot: OwnedSemaphorePermit,
}

impl Drop for Lease {
    fn drop(&mut self) {
        *self.used.lock().unwrap() = Instant::now(); // before the slot is free again
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Unavailable {
    #[error("too many requests are waiting for it")]
    Busy,
    #[error("it is busy with another session")]
    InUse,
    #[error("it is still loading")]
    Loading,
    #[error("it isn't running: {0}")]
    Failed(String),
}

/// Why a run of the engine's program ends.
enum End {
    Broken(String),
    /// Nobody needs it now. Holds all the slots, so that no request begins while it is stopped.
    Unused(&'static str, OwnedSemaphorePermit),
}

struct Running {
    child: Child,
    _tie: Tie,
    instance: Arc<Instance>,
}

impl Engine {
    pub fn new(id: &str, config: EngineConfig, adapter: Box<dyn Adapter>, memory: Arc<Memory>) -> Engine {
        Engine {
            id: id.to_owned(),
            adapter,
            state: watch::Sender::new(if config.on_demand() { State::Stopped } else { State::Starting }),
            slots: Arc::new(Semaphore::new(config.slots)),
            waiting: AtomicUsize::new(0),
            warming: AtomicBool::new(false),
            used: Arc::new(Mutex::new(Instant::now())),
            memory,
            broke: AtomicUsize::new(0),
            fault: Mutex::default(),
            config,
        }
    }

    pub fn is_loaded(&self) -> bool {
        matches!(*self.state.borrow(), State::Ready(_))
    }

    /// Only looks: an engine that is stopped stays so.
    pub fn status(&self) -> Status {
        let state = self.state.borrow().clone();
        let mut status = Status {
            state: "ready",
            why: None,
            place: None,
            process: None,
            ready_since: None,
            voices: None,
            waiting: self.waiting.load(Ordering::Relaxed),
            broke: self.broke.load(Ordering::Relaxed),
            fault: self.fault.lock().unwrap().clone(),
        };
        match state {
            State::Stopped => status.state = "stopped",
            State::Starting => status.state = "starting",
            State::Failed(why) => (status.state, status.why) = ("failed", Some(why)),
            State::Ready(instance) => {
                status.place = Some(match instance.placement {
                    Placement::Cpu => "cpu",
                    Placement::Gpu => "gpu",
                    Placement::Best => "auto",
                });
                status.process = instance.process;
                status.ready_since = Some(instance.since);
                // Held while a voice is handed over; then the page has to do without.
                let voices = || instance.loaded.try_lock().ok().map(|l| l.len());
                status.voices = self.adapter.can_speak().then(voices).flatten();
            }
        }
        status
    }

    fn went_wrong(&self, what: &str) {
        *self.fault.lock().unwrap() = Some(Fault { at: Timestamp::now(), what: what.to_owned() });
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
        Ok(Lease { instance: self.ready().await?, used: self.used.clone(), _slot: slot })
    }

    /// Wait for a turn, but hardly for others to finish: a live session can take an hour.
    pub async fn lease_soon(&self, patience: Duration) -> Result<Lease, Unavailable> {
        self.ready().await?;
        let slot = timeout(patience, self.slots.clone().acquire_owned()).await.map_err(|_| Unavailable::InUse)?;
        let slot = slot.expect("never closed");
        Ok(Lease { instance: self.ready().await?, used: self.used.clone(), _slot: slot })
    }

    /// Whether this run of its program is the one that is going on.
    pub fn has(&self, instance: &Arc<Instance>) -> bool {
        matches!(&*self.state.borrow(), State::Ready(now) if Arc::ptr_eq(now, instance))
    }

    /// Returns when this run of its program has ended.
    pub async fn gone(&self, instance: &Arc<Instance>) {
        let other = |s: &State| !matches!(s, State::Ready(now) if Arc::ptr_eq(now, instance));
        let _ = self.state.subscribe().wait_for(other).await;
    }

    async fn ready(&self) -> Result<Arc<Instance>, Unavailable> {
        let mut state = self.state.subscribe();
        let settled = timeout(WAIT_FOR_START, async {
            loop {
                let now = state.borrow_and_update().clone();
                match now {
                    State::Ready(instance) => return Ok(instance),
                    State::Failed(why) => return Err(Unavailable::Failed(why)),
                    State::Stopped => self.wake(),
                    State::Starting => {}
                }
                if state.changed().await.is_err() {
                    return Err(Unavailable::Loading);
                }
            }
        });
        settled.await.unwrap_or(Err(Unavailable::Loading))
    }

    /// Have it started, if it's waiting for that.
    fn wake(&self) {
        self.state.send_if_modified(|s| {
            let stopped = matches!(s, State::Stopped);
            if stopped {
                *s = State::Starting;
            }
            stopped
        });
    }

    /// Every slot, if none is in use.
    fn all_slots(&self) -> Option<OwnedSemaphorePermit> {
        self.slots.clone().try_acquire_many_owned(self.config.slots as u32).ok()
    }

    /// Start it, if it's stopped. Doesn't wait until it has loaded.
    pub fn load(&self) {
        self.wake();
    }

    /// Stop it until somebody wants it again. Returns false, and does nothing, when it's in use.
    pub async fn unload(&self, why: &'static str) -> bool {
        let mut state = self.state.subscribe();
        let State::Ready(instance) = state.borrow_and_update().clone() else {
            return !matches!(*state.borrow(), State::Starting);
        };
        let Some(slots) = self.all_slots() else { return false };
        *instance.given_up.lock().unwrap() = Some((why, slots));
        instance.give_up.notify_one();
        // A request can start it again at once, so any change will do after the first.
        let gone = state.wait_for(|s| match s {
            State::Ready(now) => !Arc::ptr_eq(now, &instance),
            State::Starting => false,
            State::Stopped | State::Failed(_) => true,
        });
        let _ = timeout(Duration::from_secs(10), gone).await;
        true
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
        // Whether it waits for somebody to want it, as one that is kept loaded does after an unload.
        let mut waits = self.config.on_demand();
        loop {
            if waits {
                self.state.send_replace(State::Stopped);
                let mut state = self.state.subscribe();
                tokio::select! {
                    _ = state.wait_for(|s| !matches!(s, State::Stopped)) => {}
                    () = stop.cancelled() => return,
                }
            }
            let room = tokio::select! {
                room = self.memory.make_room(&self, waits) => room,
                () = stop.cancelled() => return,
            };
            let room = match room {
                Ok(room) => room,
                Err(e) => {
                    tracing::warn!(engine = self.id, "not started: {e}");
                    self.went_wrong(&format!("not started: {e}"));
                    self.state.send_replace(State::Failed(e.to_string()));
                    tokio::select! {
                        () = sleep(MEMORY_PAUSE) => continue,
                        () = stop.cancelled() => return,
                    }
                }
            };
            let started = tokio::select! {
                started = self.start() => started,
                () = stop.cancelled() => return,
            };
            drop(room);
            match started {
                Ok(mut running) => {
                    let since = Instant::now();
                    *self.used.lock().unwrap() = since;
                    self.state.send_replace(State::Ready(running.instance.clone()));
                    // One that was started by a request gets that voice first, and others as they are
                    // asked for: warming them all up would only keep the request waiting.
                    let warm_up = (!self.config.on_demand()).then(|| {
                        let voices = self.clone().give_voices(library.clone());
                        tokio::spawn(async move {
                            if waits {
                                sleep(Duration::from_secs(1)).await; // the request that started it goes first
                            }
                            voices.await;
                        })
                    });
                    waits = self.config.on_demand();
                    let end = tokio::select! {
                        end = self.watch(&mut running) => Some(end),
                        () = stop.cancelled() => None,
                    };
                    if let Some(warm_up) = warm_up {
                        warm_up.abort();
                    }
                    self.state.send_replace(State::Starting);
                    let _ = running.child.kill().await;
                    let why = match end {
                        None => return,
                        Some(End::Broken(why)) => why,
                        Some(End::Unused(why, _slots)) => {
                            tracing::info!(engine = self.id, "stopped: {why}");
                            pause = Duration::from_secs(1);
                            waits = true;
                            continue;
                        }
                    };
                    tracing::error!(engine = self.id, "{why}; starting it again");
                    self.broke.fetch_add(1, Ordering::Relaxed);
                    self.went_wrong(&why);
                    if since.elapsed() > MAX_PAUSE {
                        pause = Duration::from_secs(1);
                    }
                }
                Err(e) => {
                    tracing::error!(engine = self.id, "it didn't start: {e:#}; trying again in {} s", pause.as_secs());
                    self.went_wrong(&format!("it didn't start: {e}"));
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
        command.args(self.adapter.arguments(port, placement, &name)).envs(self.adapter.environment(placement, &name));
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
                let instance = Arc::new(Instance {
                    endpoint,
                    process: child.id(),
                    placement,
                    since: Timestamp::now(),
                    loaded: Default::default(),
                    stuck: Notify::new(),
                    given_up: Mutex::default(),
                    give_up: Notify::new(),
                });
                return Ok(Running { child, _tie: tie, instance });
            }
            if begun.elapsed() > limit {
                let _ = child.kill().await;
                bail!("it didn't finish loading within {} seconds", limit.as_secs());
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    /// Returns why the engine can't go on, or needn't.
    async fn watch(&self, running: &mut Running) -> End {
        let mut missed = 0;
        let unused = self.unused();
        tokio::pin!(unused);
        loop {
            tokio::select! {
                status = running.child.wait() => {
                    return End::Broken(status.map_or("it stopped".into(), |s| format!("it stopped ({s})")));
                }
                () = running.instance.stuck.notified() => return End::Broken("it is stuck".into()),
                () = running.instance.give_up.notified() => {
                    if let Some((why, slots)) = running.instance.given_up.lock().unwrap().take() {
                        return End::Unused(why, slots);
                    }
                }
                slots = &mut unused => return End::Unused("nobody has used it for a while", slots),
                () = sleep(CHECK_EVERY) => {
                    missed = if self.adapter.is_alive(&running.instance.endpoint).await { 0 } else { missed + 1 };
                    if missed == 3 {
                        return End::Broken("it no longer answers".into());
                    }
                }
            }
        }
    }

    /// Returns when nobody has used the engine for long enough to stop it, with all its slots.
    async fn unused(&self) -> OwnedSemaphorePermit {
        if !self.config.on_demand() {
            return std::future::pending().await;
        }
        let limit = Duration::from_secs(self.config.idle_stop_seconds.unwrap_or(IDLE_STOP));
        loop {
            let used = *self.used.lock().unwrap();
            if used.elapsed() < limit {
                sleep(limit - used.elapsed().min(limit)).await;
                continue;
            }
            // A request in progress holds a slot, and counts from when it ends.
            if let Some(slots) = self.all_slots()
                && self.used.lock().unwrap().elapsed() >= limit
            {
                return slots;
            }
            sleep(Duration::from_secs(1)).await;
        }
    }

    /// Hand every voice to a fresh engine and have it say a word, so the first request doesn't have to
    /// wait for that. One at a time, and each in turn with the requests that are waiting.
    async fn give_voices(self: Arc<Self>, library: Arc<Library>) {
        if !self.adapter.can_speak() {
            return;
        }
        let listing = library.clone();
        let Ok(Ok((voices, _))) = tokio::task::spawn_blocking(move || listing.list()).await else { return };
        let died = self.warming.swap(false, Ordering::Relaxed);
        if died {
            tracing::warn!(engine = self.id, "it stopped while warming up, so it goes without this time");
        }
        let begun = Instant::now();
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
                    Ok(()) => {
                        given += 1;
                        if self.config.warm_up && !died {
                            self.warm_up(&lease.instance, &name, &prepared).await;
                        }
                    }
                    Err(e) => tracing::warn!(engine = self.id, "it didn't take the voice {name}: {e}"),
                },
                Err(e) => tracing::warn!(engine = self.id, "can't prepare the voice {name}: {e:#}"),
            }
        }
        tracing::info!(engine = self.id, "has {given} voices, after {:.1} s", begun.elapsed().as_secs_f64());
    }

    async fn warm_up(&self, instance: &Instance, name: &str, prepared: &Prepared) {
        self.warming.store(true, Ordering::Relaxed);
        let limit = Duration::from_secs(self.config.stall_timeout_seconds);
        let request = SpeechRequest { text: "Ready.", voice: name, prepared, options: &Map::new() };
        let spoken = timeout(limit, async {
            let mut sound = self.adapter.speak(&instance.endpoint, request).await?;
            while let Some(piece) = sound.next().await {
                piece?;
            }
            Ok::<_, EngineError>(())
        });
        match spoken.await {
            Ok(Ok(())) => self.warming.store(false, Ordering::Relaxed),
            Ok(Err(EngineError::Rejected(why))) => {
                self.warming.store(false, Ordering::Relaxed);
                tracing::warn!(engine = self.id, "couldn't warm up the voice {name}: {why}");
            }
            // Left as it is: if the engine is dying, the next start needs to know.
            Ok(Err(e)) => tracing::warn!(engine = self.id, "couldn't warm up the voice {name}: {e}"),
            Err(_) => instance.is_stuck(),
        }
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
