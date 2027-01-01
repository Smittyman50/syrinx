//! The whole server over real HTTP, with a fake engine started as a real program.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::StreamExt;
use reqwest::multipart::{Form, Part};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{Value, json};
use syrinx::audio::Sound;
use syrinx::keys::{KeyStore, Permission};
use syrinx::server::{self, Host};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

#[path = "server/live.rs"]
mod live;

/// Cargo builds the examples along with the tests, in a folder next to the program's.
fn fake_engine() -> PathBuf {
    let name = format!("fake-tts-server{}", std::env::consts::EXE_SUFFIX);
    let path = program().with_file_name("examples").join(name);
    assert!(path.exists(), "{} isn't built: run cargo test without choosing targets", path.display());
    path
}

/// Where the tests are run on another machine than they were built on, SYRINX_PROGRAM says where it is.
fn program() -> PathBuf {
    std::env::var_os("SYRINX_PROGRAM").map_or_else(|| env!("CARGO_BIN_EXE_syrinx").into(), PathBuf::from)
}

struct Bench {
    dir: tempfile::TempDir,
    url: String,
    http: Client,
    all: String,
    speak: String,
    running: Option<(CancellationToken, JoinHandle<anyhow::Result<()>>)>,
}

impl Bench {
    /// A server with these lines in each engine's section, and this in the "model" file.
    async fn start(engines: &[(&str, &str)], control: Value) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let mut config = format!(
            "[server]\nlisten = '127.0.0.1:0'\nvoices_dir = 'data/voices'\ndefault_engine = '{}'\n",
            engines[0].0
        );
        for (id, more) in engines {
            // Off in most tests, which count what the engine is asked.
            let warm_up = if more.contains("warm_up") { "" } else { "warm_up = false" };
            let (adapter, codec) = match *id {
                id if id.starts_with("zonos") => ("zonos3", "codec = 'c'"),
                id if id.starts_with("parakeet-live") => ("parakeet-live", ""),
                id if id.starts_with("parakeet") => ("parakeet", ""),
                _ => ("qwentts", "codec = 'c'"),
            };
            config += &format!(
                "[engines.{id}]\nadapter = '{adapter}'\nprogram = '{}'\nmodel = '{id}.json'\n{codec}\n{more}\n{warm_up}\n",
                fake_engine().display()
            );
            std::fs::write(dir.path().join(format!("{id}.json")), control.to_string()).unwrap();
        }
        std::fs::write(dir.path().join("syrinx.toml"), config).unwrap();
        let keys = KeyStore::open(&dir.path().join("data/keys.json")).unwrap();
        let mut bench = Bench {
            all: keys.add("all", &[Permission::Speak, Permission::ManageVoices]).unwrap(),
            speak: keys.add("speak", &[Permission::Speak]).unwrap(),
            http: Client::builder().no_proxy().build().unwrap(),
            url: String::new(),
            running: None,
            dir,
        };
        bench.serve().await;
        bench
    }

    async fn serve(&mut self) {
        let host = Host::new(&self.path("syrinx.toml"), Arc::default()).unwrap();
        let text = host.file.read().unwrap();
        let begun = server::begin(&host, &text, None).await.unwrap();
        self.url = format!("http://{}", begun.listener.local_addr().unwrap());
        let stop = CancellationToken::new();
        let task = tokio::spawn(server::serve_on(host, text, begun, stop.clone()));
        self.running = Some((stop, task));
    }

    async fn stop(&mut self) {
        let (stop, task) = self.running.take().unwrap();
        stop.cancel();
        task.await.unwrap().unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn control(&self, value: Value) {
        std::fs::write(self.path("qwen.json"), value.to_string()).unwrap();
    }

    /// What the engine did, one line each.
    fn log(&self) -> Vec<String> {
        self.log_of("qwen")
    }

    fn log_of(&self, engine: &str) -> Vec<String> {
        let text = std::fs::read_to_string(self.path(&format!("{engine}.json.log"))).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn logged(&self, start: &str) -> usize {
        self.log().iter().filter(|l| l.starts_with(start)).count()
    }

    async fn until(&self, what: &str, done: impl Fn(&Bench) -> bool) {
        let begun = Instant::now();
        while !done(self) {
            assert!(begun.elapsed() < Duration::from_secs(20), "{what} never happened: {:?}", self.log());
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.http.get(format!("{}{path}", self.url)).bearer_auth(&self.all)
    }

    async fn json(&self, path: &str) -> Value {
        self.get(path).send().await.unwrap().json().await.unwrap()
    }

    async fn loaded(&self) {
        let begun = Instant::now();
        while self.json("/v1/models").await["data"][0]["loaded"] != true {
            assert!(begun.elapsed() < Duration::from_secs(20), "the engine never loaded: {:?}", self.log());
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn until_loaded(&self, engine: &str, loaded: bool) {
        let begun = Instant::now();
        loop {
            let models = self.json("/v1/models").await["data"].as_array().unwrap().clone();
            if models.iter().any(|m| m["id"] == engine && m["loaded"] == loaded) {
                return;
            }
            assert!(begun.elapsed() < Duration::from_secs(20), "{engine} never became loaded = {loaded}");
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn add(&self, body: Value) -> Response {
        self.http.post(format!("{}/v1/audio/voices", self.url)).bearer_auth(&self.all).json(&body).send().await.unwrap()
    }

    async fn add_duke(&self) {
        let added = self.add(json!({"name": "Duke", "ref_text": "It is time.", "wav_b64": recording(4.0)})).await;
        assert_eq!(added.status(), 200, "{}", added.text().await.unwrap());
    }

    fn say(&self, body: Value) -> RequestBuilder {
        self.http.post(format!("{}/v1/audio/speech", self.url)).bearer_auth(&self.speak).json(&body)
    }

    /// Ask for the text of a recording, as Agent HQ does.
    fn hear(&self, file: Vec<u8>, name: &str, more: &[(&'static str, &'static str)]) -> RequestBuilder {
        let file = Part::bytes(file).file_name(name.to_owned());
        let form = more.iter().fold(Form::new(), |f, (k, v)| f.text(*k, *v)).part("file", file);
        self.http.post(format!("{}/v1/audio/transcriptions", self.url)).bearer_auth(&self.speak).multipart(form)
    }

    async fn say_as_duke(&self) -> Response {
        self.say(json!({"model": "qwen", "voice": "duke", "input": "Hello.", "response_format": "pcm"}))
            .send()
            .await
            .unwrap()
    }
}

fn recording(seconds: f64) -> String {
    let samples = (0..(seconds * 24_000.0) as i32).map(|i| (i % 200) as i16 * 50).collect();
    base64::engine::general_purpose::STANDARD.encode(Sound { rate: 24_000, samples }.to_wav())
}

async fn problem(response: Response, status: u16) -> String {
    assert_eq!(response.status(), status);
    let body: Value = response.json().await.unwrap();
    body["error"]["message"].as_str().unwrap().to_owned()
}

fn is_running(id: u32) -> bool {
    if cfg!(windows) {
        let out = Command::new("tasklist").args(["/nh", "/fi", &format!("pid eq {id}")]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&id.to_string())
    } else {
        // One that ended but wasn't collected yet still has a folder.
        std::fs::read_to_string(format!("/proc/{id}/stat")).is_ok_and(|s| !s.contains(") Z "))
    }
}

fn engine_process(log: &[String]) -> u32 {
    let line = log.iter().rfind(|l| l.starts_with("start ")).unwrap();
    line.rsplit(' ').next().unwrap().parse().unwrap()
}

#[tokio::test]
async fn speaks_as_agent_hq_asks() {
    let b = Bench::start(&[("qwen", "device = 'cpu'")], json!({"gap_ms": 150})).await;
    b.loaded().await;
    b.add_duke().await;

    let list = b.json("/v1/audio/voices").await;
    assert_eq!(list["saved"], true);
    assert_eq!(
        list["voices"],
        json!([{"name": "duke", "kind": "registered", "models": ["qwen"], "default_model": "qwen"}])
    );

    let begun = Instant::now();
    let answer = b.say_as_duke().await;
    assert_eq!((answer.status().as_u16(), &answer.headers()["content-type"]), (200, &"audio/pcm".parse().unwrap()));
    let mut sound = answer.bytes_stream();
    let mut size = sound.next().await.unwrap().unwrap().len();
    let first = begun.elapsed();
    while let Some(piece) = sound.next().await {
        size += piece.unwrap().len();
    }
    assert_eq!(size, 10_000);
    assert!(begun.elapsed() - first > Duration::from_millis(400), "it's sent as it's made");

    let said = b.log().into_iter().rfind(|l| l.starts_with("speak ")).unwrap();
    let said: Value = serde_json::from_str(&said[6..]).unwrap();
    assert_eq!(said, json!({"input": "Hello.", "voice": "duke", "response_format": "pcm"}));

    let wav = b.say(json!({"voice": "DUKE", "input": "Hi", "response_format": "wav", "language": "English", "x": 1}));
    let wav = wav.send().await.unwrap();
    assert_eq!(wav.headers()["content-type"], "audio/wav");
    let sound = syrinx::audio::read_wav(&wav.bytes().await.unwrap()).unwrap();
    assert_eq!((sound.rate, sound.samples.len()), (24_000, 5_000));
    assert!(b.log().iter().any(|l| l.contains(r#""language":"English""#) && !l.contains(r#""x""#)));
    assert_eq!(b.logged("voice duke"), 1, "the engine is given the voice once");
}

#[tokio::test]
async fn keys_are_needed_and_limited() {
    let b = Bench::start(&[("qwen", "")], json!({})).await;
    let url = |path: &str| format!("{}{path}", b.url);
    assert_eq!(b.http.get(url("/health")).send().await.unwrap().status(), 200);

    let requests = |key: Option<&str>| {
        [
            b.http.get(url("/v1/models")),
            b.http.get(url("/v1/audio/voices")),
            b.http.post(url("/v1/audio/speech")).body("{}"),
            b.http.post(url("/v1/audio/transcriptions")).body("x"),
            b.http.post(url("/v1/audio/voices")).body("{}"),
            b.http.delete(url("/v1/audio/voices/x")),
        ]
        .map(|r| if let Some(k) = key { r.bearer_auth(k) } else { r })
    };
    for request in requests(None).into_iter().chain(requests(Some("syr_wrong"))) {
        assert!(problem(request.send().await.unwrap(), 401).await.contains("API key"));
    }
    for (request, status) in requests(Some(&b.speak)).into_iter().zip([200, 200, 400, 400, 403, 403]) {
        assert_eq!(request.send().await.unwrap().status(), status);
    }

    KeyStore::open(&b.path("data/keys.json")).unwrap().revoke("speak").unwrap();
    let after = b.http.get(url("/v1/models")).bearer_auth(&b.speak).send().await.unwrap();
    assert_eq!(after.status(), 401, "a revoked key stops working at once");
}

#[tokio::test]
async fn voices_survive_a_restart() {
    let mut b = Bench::start(&[("qwen", "")], json!({})).await;
    b.loaded().await;
    b.add_duke().await;
    let old = engine_process(&b.log());
    b.stop().await;
    assert!(!is_running(old), "the engine stops with the server");

    b.serve().await;
    b.until("the voice is given again", |b| b.logged("voice duke") == 2).await;
    assert_eq!(b.say_as_duke().await.bytes().await.unwrap().len(), 10_000);

    let deleted = b.http.delete(format!("{}/v1/audio/voices/Duke", b.url)).bearer_auth(&b.all);
    assert_eq!(deleted.try_clone().unwrap().send().await.unwrap().status(), 200);
    assert_eq!(deleted.send().await.unwrap().status(), 404);
    assert_eq!(b.logged("forget duke"), 1);
    assert!(!b.path("data/voices/duke").exists());
    assert!(problem(b.say_as_duke().await, 404).await.contains("duke"));
}

#[tokio::test]
async fn failures_before_sound_are_errors() {
    let b = Bench::start(&[("qwen", "stall_timeout_seconds = 2")], json!({})).await;
    b.loaded().await;
    b.add_duke().await;

    b.control(json!({"speech": "refuse"}));
    assert!(problem(b.say_as_duke().await, 502).await.contains("synthesis failed"));
    b.control(json!({"speech": "silent"}));
    assert!(problem(b.say_as_duke().await, 502).await.contains("no sound"));

    b.control(json!({"speech": "cut"}));
    let cut = b.say_as_duke().await;
    assert_eq!(cut.status(), 200);
    assert!(cut.bytes().await.is_err(), "speech that broke off mustn't look finished");

    // An engine that dies, or hangs, is started again and gets its voices back.
    for (n, mode) in ["die", "hang"].into_iter().enumerate() {
        b.control(json!({"speech": mode}));
        problem(b.say_as_duke().await, 502).await;
        b.control(json!({}));
        b.until("a new start", |b| b.logged("start") == n + 2).await;
        assert_eq!(b.say_as_duke().await.bytes().await.unwrap().len(), 10_000, "after {mode}");
    }
}

#[tokio::test]
async fn requests_that_make_no_sense_are_refused() {
    let b = Bench::start(&[("qwen", "")], json!({})).await;
    b.loaded().await;
    b.add_duke().await;
    let ask = async |body: Value, status| problem(b.say(body).send().await.unwrap(), status).await;
    ask(json!({"voice": "duke", "input": " "}), 400).await;
    ask(json!({"voice": "duke"}), 400).await;
    ask(json!({"voice": "duke", "input": "x".repeat(10_001)}), 400).await;
    ask(json!({"voice": "duke", "input": "x", "response_format": "mp3"}), 400).await;
    ask(json!({"voice": "duke", "input": "x", "speed": 2}), 400).await;
    ask(json!({"voice": "../duke", "input": "x"}), 404).await;
    assert!(ask(json!({"voice": "duke", "input": "x", "model": "zonos"}), 404).await.contains("there is: qwen"));
    let quoted = ask(json!({"voice": "duke", "input": ["my secret"]}), 400).await;
    assert!(!quoted.contains("secret"));

    let add = async |body: Value| problem(b.add(body).await, 400).await;
    let (good, long) = (recording(4.0), recording(31.0));
    assert!(add(json!({"name": "a", "wav_b64": good})).await.contains("ref_text"));
    assert!(add(json!({"name": "a", "ref_text": "x", "wav_b64": long})).await.contains("at most 30"));
    assert!(add(json!({"name": "a", "ref_text": "x", "wav_b64": "SUQz"})).await.contains("WAV"));
    assert!(add(json!({"name": "a", "ref_text": "x", "wav_b64": "?"})).await.contains("base64"));
    assert!(add(json!({"name": "../a", "ref_text": "x", "wav_b64": good})).await.contains("name"));
    b.control(json!({"refuse_voices": true}));
    assert!(add(json!({"name": "a", "ref_text": "x", "wav_b64": good})).await.contains("cannot decode"));
    assert_eq!(b.json("/v1/audio/voices").await["voices"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn hanging_up_stops_the_engine_and_frees_the_turn() {
    let b = Bench::start(&[("qwen", "queue_limit = 1")], json!({"pieces": 1000, "gap_ms": 20})).await;
    b.loaded().await;
    b.add_duke().await;

    let mut sound = b.say_as_duke().await.bytes_stream();
    sound.next().await.unwrap().unwrap();

    // The second waits for its turn. A third is one too many.
    let request = json!({"voice": "duke", "input": "Second."});
    let second = tokio::spawn(b.say(request.clone()).send());
    sleep(Duration::from_millis(300)).await;
    assert_eq!(b.logged("speak"), 1);
    let refused = b.say(request.clone()).send().await.unwrap();
    assert!(refused.headers().contains_key("retry-after"));
    assert!(problem(refused, 503).await.contains("waiting"));

    // One that gives up while it waits leaves the queue.
    second.abort();
    let _ = second.await;
    sleep(Duration::from_millis(300)).await;
    let second = tokio::spawn(b.say(request).send());

    drop(sound);
    b.until("the engine stops", |b| b.logged("stopped") == 1).await;
    assert_eq!(second.await.unwrap().unwrap().status(), 200);
    assert_eq!(b.logged("speak"), 2);
}

#[tokio::test]
async fn hanging_up_during_a_wav_stops_the_engine() {
    let b = Bench::start(&[("qwen", "")], json!({"pieces": 1000, "gap_ms": 20})).await;
    b.loaded().await;
    b.add_duke().await;
    let request = tokio::spawn(b.say(json!({"voice": "duke", "input": "x", "response_format": "wav"})).send());
    b.until("it speaks", |b| b.logged("speak") == 1).await;
    request.abort();
    b.until("the engine stops", |b| b.logged("stopped") == 1).await;
}

#[tokio::test]
async fn loading_and_devices() {
    let b = Bench::start(&[("qwen", "device = 'gpu'")], json!({"no_gpu": true, "load_ms": 1500})).await;
    let models = b.json("/v1/models").await;
    assert_eq!((&models["data"][0]["loaded"], &models["data"][0]["can_clone"]), (&json!(false), &json!(true)));
    // Added while the engine is loading, and spoken as soon as it's there.
    b.add_duke().await;
    assert_eq!(b.say_as_duke().await.status(), 200);
    let starts: Vec<_> = b.log().into_iter().filter(|l| l.starts_with("start")).collect();
    assert!(
        starts.len() == 2 && starts[0].starts_with("start CUDA0") && starts[1].starts_with("start CPU"),
        "{starts:?}"
    );
}

#[tokio::test]
async fn voices_are_warmed_up_at_each_start() {
    let mut b = Bench::start(&[("qwen", "warm_up = true")], json!({})).await;
    b.loaded().await;
    b.add_duke().await;
    assert_eq!(b.logged("speak"), 0);
    b.stop().await;
    b.serve().await;
    b.until("the voice is warmed up", |b| b.logged("finished") == 1).await;
    assert!(b.log().iter().any(|l| l.starts_with("speak") && l.contains("Ready.")));
    b.stop().await;

    // An engine that dies of it is spared the next time, or it would never get to work.
    b.control(json!({"speech": "die"}));
    b.serve().await;
    b.until("a start without it", |b| b.logged("start") == 4 && b.logged("voice duke") == 4).await;
    b.control(json!({}));
    assert_eq!(b.say_as_duke().await.bytes().await.unwrap().len(), 10_000);
    assert_eq!(b.logged("start"), 4);
}

#[tokio::test]
async fn the_model_is_chosen() {
    let engines = [("qwen", "aliases = ['tts-1']"), ("another", ""), ("short", "max_reference_seconds = 3.0")];
    let b = Bench::start(&engines, json!({})).await;
    b.loaded().await;
    let models = b.json("/v1/models").await;
    let ids: Vec<_> = models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["qwen", "another", "short"], "the default one first");

    b.add_duke().await;
    let own = json!({"name": "mary", "ref_text": "x", "wav_b64": recording(4.0), "default_model": "Another"});
    assert_eq!(b.add(own).await.status(), 200);
    let list = b.json("/v1/audio/voices").await;
    assert_eq!(list["voices"][0]["models"], json!(["qwen", "another"]));
    assert_eq!(list["voices"][1]["default_model"], "another");

    let ask = async |body: Value| b.say(body).send().await.unwrap();
    assert_eq!(ask(json!({"voice": "duke", "input": "x", "model": "TTS-1"})).await.status(), 200);
    assert_eq!(ask(json!({"voice": "duke", "input": "x"})).await.status(), 200);
    assert_eq!(b.logged("speak"), 2);
    assert_eq!(ask(json!({"voice": "mary", "input": "x"})).await.status(), 200);
    assert_eq!(b.logged("speak"), 2, "the voice's own model speaks it");
    let why = problem(ask(json!({"voice": "duke", "input": "x", "model": "short"})).await, 400).await;
    assert!(why.contains("it works with: qwen, another"), "{why}");
}

#[tokio::test]
async fn the_dashboard() {
    let engines = [("qwen", "queue_limit = 1"), ("zonos", "idle_stop_seconds = 1")];
    let b = Bench::start(&engines, json!({})).await;
    b.loaded().await;
    b.add_duke().await;

    // The page needs no key. What it shows needs one that is meant for it.
    for (path, kind) in
        [("/", "text/html"), ("/dashboard/style.css", "text/css"), ("/dashboard/app.js", "text/javascript")]
    {
        let page = b.http.get(format!("{}{path}", b.url)).send().await.unwrap();
        assert_eq!(page.status(), 200);
        assert!(page.headers()["content-type"].to_str().unwrap().starts_with(kind));
        assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
    }
    let look =
        |key: &str, after: u64| b.http.get(format!("{}/dashboard/data?after={after}", b.url)).bearer_auth(key).send();
    let bare = b.http.get(format!("{}/dashboard/data", b.url)).send().await.unwrap();
    problem(bare, 401).await;
    assert!(problem(look(&b.all, 0).await.unwrap(), 403).await.contains("view-dashboard"));
    let key = KeyStore::open(&b.path("data/keys.json")).unwrap().add("me", &[Permission::ViewDashboard]).unwrap();
    assert_eq!(b.http.get(format!("{}/v1/models", b.url)).bearer_auth(&key).send().await.unwrap().status(), 403);
    let data = async |after: u64| look(&key, after).await.unwrap().json::<Value>().await.unwrap();

    let before = data(0).await;
    assert_eq!(before["version"], syrinx::VERSION);
    assert_eq!(before["requests"]["recent"], json!([]));
    let (qwen, zonos) = (&before["engines"][0], &before["engines"][1]);
    assert_eq!((&qwen["status"]["state"], &qwen["status"]["voices"]), (&json!("ready"), &json!(1)));
    assert!(qwen["memory"].as_u64().unwrap() > 100_000, "{qwen}");
    assert!(before["memory"]["total"].as_u64() > before["memory"]["free"].as_u64());
    assert_eq!((&zonos["status"]["state"], &zonos["memory"]), (&json!("stopped"), &Value::Null));
    sleep(Duration::from_millis(300)).await;
    assert!(b.log_of("zonos").is_empty(), "looking doesn't load a model");

    // One that ends well, one that is refused, one that fails and one that is hung up on.
    let secret = "Confidential words.";
    assert_eq!(
        b.say(json!({"voice": "duke", "input": secret})).send().await.unwrap().bytes().await.unwrap().len(),
        10_000
    );
    problem(b.say(json!({"voice": "nobody", "input": secret})).send().await.unwrap(), 404).await;
    b.control(json!({"speech": "cut"}));
    assert!(b.say_as_duke().await.bytes().await.is_err());
    b.control(json!({"pieces": 1000, "gap_ms": 20}));
    let mut sound = b.say_as_duke().await.bytes_stream();
    sound.next().await.unwrap().unwrap();
    let during = data(0).await;
    let active = &during["requests"]["active"];
    assert_eq!(
        (active.as_array().unwrap().len(), &active[0]["voice"], &active[0]["end"]),
        (1, &json!("duke"), &Value::Null)
    );
    assert!(active[0]["first_sound_ms"].is_u64());
    // A wav is only sent when it's finished, so hanging up on it is noticed in another place.
    drop(sound);
    b.until("the engine stops", |b| b.logged("stopped") == 1).await;
    let wav = tokio::spawn(b.say(json!({"voice": "duke", "input": "x", "response_format": "wav"})).send());
    b.until("it speaks", |b| b.logged("speak") == 4).await;
    wav.abort();
    b.until("the engine stops", |b| b.logged("stopped") == 2).await;

    let begun = Instant::now();
    let after = loop {
        let now = data(0).await;
        if now["requests"]["recent"].as_array().unwrap().len() == 5 {
            break now;
        }
        assert!(begun.elapsed() < Duration::from_secs(20), "{now}");
        sleep(Duration::from_millis(20)).await;
    };
    let recent = after["requests"]["recent"].as_array().unwrap();
    let ends: Vec<_> = recent.iter().map(|r| r["end"].as_str().unwrap()).collect();
    assert_eq!(ends, ["done", "refused", "failed", "left", "left"]);
    let first = &recent[0];
    assert_eq!((&first["key"], &first["model"], &first["chars"]), (&json!("speak"), &json!("qwen"), &json!(19)));
    assert!((first["sound_seconds"].as_f64().unwrap() - 10_000.0 / 48_000.0).abs() < 1e-9);
    assert!(first["speaking_ms"].is_u64() && first["waited_ms"].is_u64() && first["problem"].is_null());
    assert!(recent[1]["problem"].as_str().unwrap().contains("nobody") && recent[1]["status"] == 404);
    assert!(recent[2]["problem"].as_str().unwrap().contains("cut off"));
    assert_eq!(after["requests"]["totals"]["requests"], 5);
    assert!(!after.to_string().contains("Confidential"));
    assert_eq!(data(3).await["requests"]["recent"].as_array().unwrap().len(), 2, "only what is new");

    // A model that breaks says so.
    b.control(json!({"speech": "die"}));
    problem(b.say_as_duke().await, 502).await;
    b.control(json!({}));
    b.until("a new start", |b| b.logged("start") == 2).await;
    b.loaded().await;
    let broken = data(0).await["engines"][0]["status"].clone();
    assert_eq!(broken["broke"], 1);
    assert!(broken["fault"]["what"].as_str().unwrap().contains("it stopped"));
}

#[tokio::test]
async fn models_are_loaded_and_unloaded_by_hand() {
    let engines = [("qwen", ""), ("zonos", "idle_stop_seconds = 600")];
    let b = Bench::start(&engines, json!({"load_ms": 300})).await;
    b.loaded().await;
    b.add_duke().await;
    let keys = KeyStore::open(&b.path("data/keys.json")).unwrap();
    let admin = keys.add("me", &[Permission::Admin]).unwrap();
    let viewer = keys.add("viewer", &[Permission::ViewDashboard]).unwrap();
    let press = |key: &str, id: &str, what: &str| {
        b.http.post(format!("{}/dashboard/models/{id}/{what}", b.url)).bearer_auth(key).send()
    };
    for key in [&b.all, &viewer] {
        problem(press(key, "qwen", "unload").await.unwrap(), 403).await;
    }
    problem(press(&admin, "nothing", "load").await.unwrap(), 404).await;

    // One that is kept loaded stays away until somebody wants it.
    let old = engine_process(&b.log());
    let gone = press(&admin, "qwen", "unload").await.unwrap();
    assert_eq!((gone.status().as_u16(), gone.json::<Value>().await.unwrap()), (200, json!({"state": "stopped"})));
    assert!(!is_running(old));
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(b.logged("start"), 1);
    assert_eq!(press(&admin, "qwen", "unload").await.unwrap().status(), 200, "it already is");
    assert_eq!(b.say_as_duke().await.bytes().await.unwrap().len(), 10_000);
    assert_eq!(b.logged("start"), 2);
    // Then it's kept loaded as before, and started again when it breaks.
    b.control(json!({"speech": "die"}));
    problem(b.say_as_duke().await, 502).await;
    b.control(json!({}));
    b.until("a new start", |b| b.logged("start") == 3).await;
    b.until_loaded("qwen", true).await;

    // It's busy for a moment after a start, with a word in each voice.
    let begun = Instant::now();
    loop {
        let status = press(&admin, "qwen", "unload").await.unwrap().status().as_u16();
        if status == 200 {
            break;
        }
        assert!(status == 409 && begun.elapsed() < Duration::from_secs(10), "{status}");
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(press(&admin, "qwen", "load").await.unwrap().status(), 200);
    b.until_loaded("qwen", true).await;
    assert_eq!(press(&admin, "zonos", "load").await.unwrap().json::<Value>().await.unwrap()["state"], "starting");
    b.until_loaded("zonos", true).await;
    assert_eq!(press(&admin, "zonos", "unload").await.unwrap().status(), 200);
    b.until_loaded("zonos", false).await;

    // Speech in progress isn't cut off.
    b.control(json!({"pieces": 20, "gap_ms": 50}));
    let speech = b.say_as_duke().await;
    assert!(problem(press(&admin, "qwen", "unload").await.unwrap(), 409).await.contains("busy"));
    assert_eq!(speech.bytes().await.unwrap().len(), 40_000);
}

#[tokio::test]
async fn keys_are_made_on_the_dashboard() {
    let mut b = Bench::start(&[("qwen", "")], json!({})).await;
    let store = KeyStore::open(&b.path("data/keys.json")).unwrap();
    let admin = store.add("me", &[Permission::Admin]).unwrap();
    let viewer = store.add("viewer", &[Permission::ViewDashboard]).unwrap();
    let url = format!("{}/dashboard/keys", b.url);
    let make = async |key: &str, body: Value| b.http.post(&url).bearer_auth(key).json(&body).send().await.unwrap();
    let list = async |key: &str| b.http.get(&url).bearer_auth(key).send().await.unwrap();

    let wanted = json!({"name": " Phone ", "permissions": ["speak"]});
    for key in [&b.all, &viewer] {
        problem(make(key, wanted.clone()).await, 403).await;
        problem(list(key).await, 403).await;
    }
    let made = make(&admin, wanted.clone()).await;
    assert_eq!((made.status().as_u16(), &made.headers()["cache-control"]), (200, &"no-store".parse().unwrap()));
    let made: Value = made.json().await.unwrap();
    assert_eq!(made["name"], "Phone");
    let phone = made["key"].as_str().unwrap();
    let models = async |key: &str| {
        b.http.get(format!("{}/v1/models", b.url)).bearer_auth(key).send().await.unwrap().status().as_u16()
    };
    assert_eq!((models(phone).await, models(&admin).await, models(&viewer).await), (200, 200, 403));

    assert!(problem(make(&admin, wanted).await, 409).await.contains("already"));
    for (name, permissions) in [("", json!(["speak"])), ("x", json!([])), ("x", json!(["fly"]))] {
        problem(make(&admin, json!({"name": name, "permissions": permissions})).await, 400).await;
    }

    let listed = list(&admin).await.text().await.unwrap();
    assert!(!listed.contains("hash") && !listed.contains("syr_"), "{listed}");
    let listed: Value = serde_json::from_str(&listed).unwrap();
    let of = |name: &str| listed["keys"].as_array().unwrap().iter().find(|k| k["name"] == name).unwrap().clone();
    assert_eq!((&of("me")["own"], &of("Phone")["permissions"]), (&json!(true), &json!(["speak"])));
    assert!(of("Phone")["used"].is_string() && of("speak")["used"].is_null());

    let revoke = async |id: &Value| {
        b.http.delete(format!("{url}/{}", id.as_str().unwrap())).bearer_auth(&admin).send().await.unwrap()
    };
    assert_eq!(revoke(&of("Phone")["id"]).await.status(), 200);
    assert_eq!(models(phone).await, 401);
    problem(revoke(&of("Phone")["id"]).await, 404).await;
    problem(revoke(&of("me")["id"]).await, 409).await;

    // Where no keys are needed, a stranger still can't make one or stop a model.
    b.stop().await;
    let config = b.path("syrinx.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("[server]", "[server]\nrequire_keys = false")).unwrap();
    b.serve().await;
    let look = b.http.get(format!("{}/dashboard/data", b.url)).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(look["admin"], false);
    problem(b.http.post(format!("{}/dashboard/keys", b.url)).body("{}").send().await.unwrap(), 401).await;
    problem(b.http.post(format!("{}/dashboard/models/qwen/unload", b.url)).send().await.unwrap(), 401).await;
}

fn count(log: &[String], start: &str) -> usize {
    log.iter().filter(|l| l.starts_with(start)).count()
}

#[tokio::test]
async fn zonos_speaks_on_demand() {
    let zonos = "device = 'cpu'\nidle_stop_seconds = 1";
    let b = Bench::start(&[("qwen", ""), ("zonos", zonos)], json!({"load_ms": 300})).await;
    b.loaded().await;
    b.add_duke().await;
    let models = b.json("/v1/models").await["data"].clone();
    assert_eq!(
        (&models[0]["id"], &models[1]["id"], &models[1]["loaded"]),
        (&json!("qwen"), &json!("zonos"), &json!(false))
    );
    assert!(b.log_of("zonos").is_empty(), "it isn't started before somebody wants it");

    // It needs no transcript, so this voice is only for it.
    assert_eq!(b.add(json!({"name": "mary", "wav_b64": recording(40.0)})).await.status(), 200);
    let voices = b.json("/v1/audio/voices").await["voices"].clone();
    assert_eq!(voices[0]["models"], json!(["qwen", "zonos"]));
    assert_eq!((&voices[1]["models"], &voices[1]["default_model"]), (&json!(["zonos"]), &json!("zonos")));

    let ask = async |more: Value| {
        let mut body = json!({"voice": "duke", "model": "zonos", "input": "Hello.", "response_format": "wav"});
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        b.say(body).send().await.unwrap()
    };
    let sound = ask(json!({"language": "English", "top_k": 5, "instructions": "x"})).await;
    assert_eq!(sound.status(), 200);
    let sound = syrinx::audio::read_wav(&sound.bytes().await.unwrap()).unwrap();
    assert_eq!((sound.rate, sound.samples.len()), (24_000, 12_000));
    // The tone it made at 44.1 kHz is still 1 kHz: 24 samples to a wave.
    let up = sound.samples.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    assert!((499..=501).contains(&up), "{up}");
    let said = b.log_of("zonos").into_iter().rfind(|l| l.starts_with("speak ")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&said[6..]).unwrap(),
        json!({"text": "Hello.", "language": "en_us", "topk": 5, "speaker_embedding_id": "spk_0", "speaker_mode": "embedding", "stream": true})
    );

    // Long text is spoken in parts, and heard as one.
    let long = ask(json!({"input": "This is said in full. ".repeat(100)})).await;
    let long = syrinx::audio::read_wav(&long.bytes().await.unwrap()).unwrap();
    assert_eq!((long.samples.len(), count(&b.log_of("zonos"), "speak")), (36_000, 4));
    assert!(problem(ask(json!({"seed": "x"})).await, 400).await.contains("seed: must be an integer"));
    assert_eq!(count(&b.log_of("zonos"), "voice"), 1);

    // Nobody wants it any more: it stops, and comes back for the next one.
    let first = engine_process(&b.log_of("zonos"));
    b.until("it stops", |_| !is_running(first)).await;
    b.until_loaded("zonos", false).await;
    assert_eq!(ask(json!({"voice": "mary"})).await.status(), 200);
    assert_eq!(count(&b.log_of("zonos"), "start CPU"), 2);
    assert_eq!(b.logged("start"), 1, "the other engine isn't touched");
}

#[tokio::test]
async fn models_say_what_recordings_they_take() {
    // Neither is started for this: qwen takes too long to load, and zonos waits to be wanted.
    let b = Bench::start(&[("qwen", ""), ("zonos", "idle_stop_seconds = 60")], json!({"load_ms": 60_000})).await;
    let models = b.json("/v1/models").await["data"].clone();
    let shown = |i: usize| {
        let m = &models[i];
        json!([m["id"], m["default"], m["loaded"], m["can_clone"], m["max_reference_seconds"], m["needs_transcript"]])
    };
    assert_eq!(shown(0), json!(["qwen", true, false, true, 30.0, true]));
    assert_eq!(shown(1), json!(["zonos", false, false, true, 60.0, false]));
    sleep(Duration::from_millis(300)).await;
    assert!(b.log_of("zonos").is_empty(), "asking doesn't load a model");

    let set = [("qwen", "max_reference_seconds = 12.5"), ("zonos", "max_reference_seconds = 45")];
    let b = Bench::start(&set, json!({})).await;
    b.loaded().await;
    let models = b.json("/v1/models").await["data"].clone();
    assert_eq!(models[0]["loaded"], true);
    assert_eq!(models[0]["max_reference_seconds"], 12.5);
    assert_eq!(models[1]["max_reference_seconds"], 45.0);
}

#[tokio::test]
async fn a_voice_can_be_for_zonos() {
    let b = Bench::start(&[("qwen", ""), ("zonos", "")], json!({})).await;
    b.loaded().await;
    let voice = |name: &str, seconds: f64, model: &str| {
        b.add(json!({"name": name, "ref_text": "x", "wav_b64": recording(seconds), "default_model": model}))
    };

    // It fits both, and the choice decides who speaks.
    assert_eq!(voice("mary", 4.0, "zonos").await.status(), 200);
    let mary = json!([{"name": "mary", "kind": "registered", "models": ["qwen", "zonos"], "default_model": "zonos"}]);
    assert_eq!(b.json("/v1/audio/voices").await["voices"], mary);
    let saved = std::fs::read_to_string(b.path("data/voices/mary/voice.json")).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&saved).unwrap()["default_model"], "zonos");
    let spoken = b.say(json!({"voice": "mary", "input": "Hello."})).send().await.unwrap();
    assert_eq!(spoken.status(), 200);
    spoken.bytes().await.unwrap();
    assert_eq!((b.logged("speak"), count(&b.log_of("zonos"), "speak")), (0, 1));

    // A choice that can't work is refused, also when another model could use the recording.
    let why = problem(voice("john", 45.0, "qwen").await, 400).await;
    assert!(why.contains("qwen") && why.contains("45 seconds long") && why.contains("at most 30"), "{why}");
    let silent = json!({"name": "john", "wav_b64": recording(4.0), "default_model": "qwen"});
    assert!(problem(b.add(silent).await, 400).await.contains("ref_text"));
    assert!(problem(voice("john", 4.0, "nobody").await, 404).await.contains("there is: qwen, zonos"));
    // Nor does it touch the voice that has the name already.
    problem(voice("mary", 45.0, "qwen").await, 400).await;
    assert_eq!(b.json("/v1/audio/voices").await["voices"], mary);
    assert_eq!(std::fs::read_to_string(b.path("data/voices/mary/voice.json")).unwrap(), saved);
    assert!(!b.path("data/voices/john").exists());
}

#[tokio::test]
async fn speech_isnt_stopped_for_being_long() {
    let b = Bench::start(&[("zonos", "idle_stop_seconds = 1")], json!({"gap_ms": 200})).await;
    b.add_duke().await;
    let begun = Instant::now();
    assert_eq!(
        b.say(json!({"voice": "duke", "input": "x"})).send().await.unwrap().bytes().await.unwrap().len(),
        24_000
    );
    assert!(begun.elapsed() > Duration::from_secs(2));
    assert_eq!(count(&b.log_of("zonos"), "start GPU"), 1);
}

#[tokio::test]
async fn memory_is_shared() {
    let zonos = "keep_loaded = false\nmemory_gb = 0.001";
    let engines = [("qwen", ""), ("zonos", zonos), ("zonos-big", "keep_loaded = false\nmemory_gb = 1000000.0")];
    let b = Bench::start(&engines, json!({})).await;
    b.loaded().await;
    b.add_duke().await;
    let ask = |model: &str| b.say(json!({"voice": "duke", "model": model, "input": "x"})).send();
    assert_eq!(ask("zonos").await.unwrap().bytes().await.unwrap().len(), 24_000);

    // Too big even without the other one, which is stopped to try. The one that is kept loaded stays.
    let refused = ask("zonos-big").await.unwrap();
    assert!(refused.headers().contains_key("retry-after"));
    assert!(problem(refused, 503).await.contains("it needs 1000000.0 GB of memory"));
    assert!(!is_running(engine_process(&b.log_of("zonos"))));
    assert!(is_running(engine_process(&b.log())));
    assert!(b.log_of("zonos-big").is_empty());
    assert_eq!(ask("zonos").await.unwrap().status(), 200);

    // One that is speaking isn't stopped.
    std::fs::write(b.path("zonos.json"), json!({"gap_ms": 300}).to_string()).unwrap();
    let mut sound = ask("zonos").await.unwrap().bytes_stream();
    let mut size = sound.next().await.unwrap().unwrap().len();
    sleep(Duration::from_secs(1)).await;
    let (refused, rest) = tokio::join!(ask("zonos-big"), async {
        while let Some(piece) = sound.next().await {
            size += piece.unwrap().len();
        }
        size
    });
    assert_eq!((refused.unwrap().status().as_u16(), rest), (503, 24_000));
}

/// The program itself: keys, import and serving, and what it logs.
#[tokio::test]
async fn from_the_command_line() {
    let mut b = Bench::start(&[("qwen", "")], json!({})).await;
    b.stop().await;
    let config = b.path("syrinx.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(&config, text.replace("127.0.0.1:0", &format!("127.0.0.1:{port}"))).unwrap();
    b.url = format!("http://127.0.0.1:{port}");

    let syrinx = || {
        let mut c = Command::new(program());
        c.arg("--config").arg(&config).env("RUST_LOG", "debug").env("NO_COLOR", "1");
        c
    };
    let run = |args: &[&str]| {
        let out = syrinx().args(args).output().unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    let old = b.path("old");
    std::fs::create_dir(&old).unwrap();
    let wav = base64::engine::general_purpose::STANDARD.decode(recording(3.0)).unwrap();
    std::fs::write(old.join("Duke.wav"), &wav).unwrap();
    std::fs::write(old.join("Duke.txt"), "It is time.").unwrap();
    std::fs::write(old.join("mary.wav"), &wav).unwrap();
    let (ok, said) = run(&["voice", "import", old.to_str().unwrap()]);
    assert!(!ok && said.contains("Duke: imported") && said.contains("mary: NOT IMPORTED"), "{said}");
    assert!(run(&["voice", "set", "duke", "--person", "Duke Example", "--agreed-on", "2026-12-24"]).0);
    assert!(run(&["voice", "list"]).1.contains("Duke Example, agreed on 2026-12-24"));
    b.speak = run(&["key", "add", "Agent HQ"]).1.trim().to_owned();

    let log = b.path("server.log");
    let mut server = syrinx().arg("serve").stdout(std::fs::File::create(&log).unwrap()).spawn().unwrap();
    let begun = Instant::now();
    while b.http.get(format!("{}/health", b.url)).send().await.is_err() {
        assert!(begun.elapsed() < Duration::from_secs(20));
        sleep(Duration::from_millis(50)).await;
    }
    let spoken = b.say(json!({"voice": "duke", "input": "Confidential words."})).send().await.unwrap();
    assert_eq!(spoken.bytes().await.unwrap().len(), 10_000);
    assert!(run(&["key", "list"]).1.lines().any(|l| l.contains("Agent HQ") && !l.contains("never")));
    assert!(run(&["key", "revoke", "agent hq"]).0);
    problem(b.say_as_duke().await, 401).await;

    // Killed, not asked to stop: the engine must not stay behind.
    let engine = engine_process(&b.log());
    assert!(is_running(engine));
    let saved = |b: &Bench| std::fs::read_to_string(b.path("data/stats.json")).unwrap_or_default();
    b.until("the stats are saved", |b| saved(b).contains(r#""key":"Agent HQ""#)).await;
    assert!(!saved(&b).contains("Confidential"));
    server.kill().unwrap();
    server.wait().unwrap();
    b.until("the engine is gone", |_| !is_running(engine)).await;

    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("speaking"), "{log}");
    for secret in ["Confidential", "It is time", b.speak.as_str(), "RIFF"] {
        assert!(!log.contains(secret), "{secret:?} is in the log");
    }
    assert!(b.path("data/voices/duke/recordings/01.wav").exists());
}

#[tokio::test]
async fn the_stats_outlast_the_program() {
    let mut b = Bench::start(&[("qwen", ""), LISTENER], json!({"text": "Meet me at noon."})).await;
    let admin = KeyStore::open(&b.path("data/keys.json")).unwrap().add("admin", &[Permission::Admin]).unwrap();
    b.until_loaded("parakeet", true).await;
    b.add_duke().await;
    b.say_as_duke().await.bytes().await.unwrap();
    let wav = sound_file("a.wav", 2.0, true);
    assert_eq!(b.hear(wav, "a.wav", &AS_AGENT_HQ).send().await.unwrap().status(), 200);
    let (_, before) = call(&b, "GET", "data", &admin, json!({})).await;
    assert_eq!(before["requests"]["totals"]["requests"], 2);

    b.stop().await;
    let file = std::fs::read_to_string(b.path("data/stats.json")).unwrap();
    assert!(!file.contains("Hello") && !file.contains("noon") && !file.contains("Snake"), "{file}");
    b.serve().await;
    let (_, after) = call(&b, "GET", "data", &admin, json!({})).await;
    assert_ne!(after["started"], before["started"]);
    assert_eq!(after["counting_since"], before["counting_since"]);
    for what in ["totals", "recent", "oldest"] {
        assert_eq!(after["requests"][what], before["requests"][what]);
    }
    assert_eq!(call(&b, "GET", "requests/1", &admin, json!({})).await.0, 404);

    b.say_as_duke().await.bytes().await.unwrap();
    let (_, more) = call(&b, "GET", "data?after=2", &admin, json!({})).await;
    assert_eq!((&more["requests"]["recent"][0]["id"], &more["requests"]["totals"]["requests"]), (&json!(3), &json!(3)));
}

/// The dashboard's calls that change something or show what is private, with their status and answer.
async fn call(b: &Bench, method: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
    let url = format!("{}/dashboard/{path}", b.url);
    let request = b.http.request(method.parse().unwrap(), url).bearer_auth(key);
    let answer = request.json(&body).send().await.unwrap();
    (answer.status().as_u16(), answer.json().await.unwrap_or_default())
}

#[tokio::test]
async fn only_an_admin_sees_what_was_said() {
    let b = Bench::start(&[("qwen", "")], json!({})).await;
    let keys = KeyStore::open(&b.path("data/keys.json")).unwrap();
    let admin = keys.add("admin", &[Permission::Admin]).unwrap();
    let look = keys.add("look", &[Permission::ViewDashboard]).unwrap();
    b.add_duke().await;
    let said = json!({"voice": "duke", "input": "Meet me at noon.", "instructions": "whisper it", "seed": 7});
    b.say(said).send().await.unwrap().bytes().await.unwrap();

    let (_, data) = call(&b, "GET", "data", &admin, json!({})).await;
    let request = &data["requests"]["recent"][0];
    assert_eq!((&request["settings"]["seed"], &request["format"]), (&json!(7), &json!("pcm")));
    let path = format!("requests/{}", request["id"]);
    let (status, sent) = call(&b, "GET", &path, &admin, json!({})).await;
    assert_eq!((status, &sent["text"]), (200, &json!("Meet me at noon.")));
    assert_eq!(sent["settings"]["instructions"], "whisper it");
    for key in [&look, &b.all, &b.speak] {
        assert_eq!(call(&b, "GET", &path, key, json!({})).await.0, 403);
        assert_eq!(call(&b, "DELETE", "requests", key, json!({})).await.0, 403);
    }
    // It's nowhere else.
    for path in ["data", "logs"] {
        for key in [&look, &admin] {
            let (status, all) = call(&b, "GET", path, key, json!({})).await;
            let all = all.to_string();
            assert!(status == 200 && !all.contains("noon") && !all.contains("whisper"), "{path}: {all}");
        }
    }
    assert_eq!(call(&b, "DELETE", "requests", &admin, json!({})).await.0, 200);
    assert_eq!(call(&b, "GET", &path, &admin, json!({})).await.0, 404);
    let (_, data) = call(&b, "GET", "data", &admin, json!({})).await;
    assert_eq!((&data["requests"]["oldest"], &data["requests"]["totals"]["requests"]), (&json!(2), &json!(1)));
}

#[tokio::test]
async fn the_config_is_changed_on_the_dashboard() {
    let mut b = Bench::start(&[("qwen", "")], json!({})).await;
    let keys = KeyStore::open(&b.path("data/keys.json")).unwrap();
    let admin = keys.add("admin", &[Permission::Admin]).unwrap();
    let look = keys.add("look", &[Permission::ViewDashboard]).unwrap();
    for (method, path) in [("GET", "config"), ("PUT", "config"), ("POST", "config/check"), ("POST", "restart")] {
        assert_eq!(call(&b, method, path, &look, json!({"text": ""})).await.0, 403, "{path}");
        assert_eq!(call(&b, method, path, "wrong", json!({"text": ""})).await.0, 401, "{path}");
    }
    b.add_duke().await;
    b.say_as_duke().await.bytes().await.unwrap();

    let (_, shown) = call(&b, "GET", "config", &admin, json!({})).await;
    let (old, revision) = (shown["text"].as_str().unwrap(), &shown["revision"]);
    assert_eq!(shown["locked"], Value::Null);
    let new = format!("{old}aliases = ['tts-1']\nslots = 3\n");
    // `codec` is a file that isn't there, as only what changes is looked at.
    let program = old.lines().find(|l| l.starts_with("program")).unwrap();
    let evil = old.replace(program, &format!("program = '{}'", self::program().display()));
    let (_, wrong) = call(&b, "POST", "config/check", &admin, json!({"text": evil})).await;
    assert!(wrong["problem"].as_str().unwrap().contains("on the server itself"), "{wrong}");
    let (status, _) = call(&b, "PUT", "config", &admin, json!({"text": evil, "revision": revision})).await;
    assert_eq!((status, std::fs::read_to_string(b.path("syrinx.toml")).unwrap().as_str()), (400, old));
    let (_, right) = call(&b, "POST", "config/check", &admin, json!({"text": new})).await;
    assert_eq!(right["problem"], Value::Null);

    let save = |text: String| json!({"text": text, "revision": revision});
    assert_eq!(call(&b, "PUT", "config", &admin, save(new.clone())).await.0, 200);
    assert_eq!(call(&b, "PUT", "config", &admin, save(new)).await.0, 409);
    let (_, before) = call(&b, "GET", "data", &admin, json!({})).await;
    assert_eq!((&before["config_changed"], &before["engines"][0]["slots"]), (&json!(true), &json!(1)));

    assert_eq!(call(&b, "POST", "restart", &admin, json!({})).await.0, 202);
    let after = again(&b, &admin, &before).await;
    assert_eq!((&after["config_changed"], &after["engines"][0]["slots"]), (&json!(false), &json!(3)));
    // The numbers outlast it, but the text doesn't.
    assert_eq!(after["requests"]["recent"].as_array().unwrap().len(), 1);
    assert_eq!(call(&b, "GET", "requests/1", &admin, json!({})).await.0, 404);
    let speech = b.say(json!({"model": "tts-1", "voice": "duke", "input": "Hello."})).send().await.unwrap();
    assert_eq!(speech.status(), 200);

    // A file that can't work isn't tried, and one that turns out not to work is left for the old one.
    let good = std::fs::read_to_string(b.path("syrinx.toml")).unwrap();
    std::fs::write(b.path("syrinx.toml"), "nonsense").unwrap();
    assert_eq!(call(&b, "POST", "restart", &admin, json!({})).await.0, 409);
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = good.replace("127.0.0.1:0", &taken.local_addr().map(|a| (a, taken)).unwrap().0.to_string());
    let blocker = taken.lines().find_map(|l| l.strip_prefix("listen = '")?.strip_suffix('\'')).unwrap().to_owned();
    let _taken = std::net::TcpListener::bind(blocker).unwrap();
    std::fs::write(b.path("syrinx.toml"), taken).unwrap();
    assert_eq!(call(&b, "POST", "restart", &admin, json!({})).await.0, 202);
    let still = again(&b, &admin, &after).await;
    assert_eq!((&still["config_changed"], &still["engines"][0]["slots"]), (&json!(true), &json!(3)));
    b.stop().await;
}

/// Wait until the server has started again.
async fn again(b: &Bench, key: &str, before: &Value) -> Value {
    let begun = Instant::now();
    loop {
        assert!(begun.elapsed() < Duration::from_secs(20), "it never started again");
        sleep(Duration::from_millis(50)).await;
        let url = format!("{}/dashboard/data", b.url);
        let Ok(answer) = b.http.get(url).bearer_auth(key).send().await else { continue };
        let Ok(data) = answer.json::<Value>().await else { continue };
        if data["started"] != before["started"] {
            return data;
        }
    }
}

// --------------------------------------------------------------------- listening

const LISTENER: (&str, &str) = ("parakeet", "device = 'cpu'\nthreads = 3\naliases = ['whisper-1']");
const AS_AGENT_HQ: [(&str, &str); 3] =
    [("model", "parakeet"), ("response_format", "json"), ("prompt", "Duke, Scarlett, Snake Eyes.")];

/// A tone, or silence, in the format that belongs to this kind of file. Made by ffmpeg, which has to be
/// installed: Syrinx needs it for this too.
fn sound_file(name: &str, seconds: f64, loud: bool) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    let source = if loud { "sine=frequency=440:sample_rate=48000" } else { "anullsrc=r=48000:cl=stereo" };
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args(["-v", "error", "-f", "lavfi", "-i", source, "-t", &seconds.to_string(), "-ac", "2"]);
    match name.rsplit_once('.').unwrap().1 {
        "webm" | "ogg" => ffmpeg.args(["-c:a", "libopus"]),
        "mp4" => ffmpeg.args(["-c:a", "aac"]),
        _ => &mut ffmpeg,
    };
    let out = ffmpeg.arg(&path).output().expect("these tests need ffmpeg");
    assert!(out.status.success(), "{name}: {}", String::from_utf8_lossy(&out.stderr));
    std::fs::read(path).unwrap()
}

fn listened(b: &Bench, start: &str) -> usize {
    count(&b.log_of("parakeet"), start)
}

#[tokio::test]
async fn listens_as_agent_hq_asks() {
    let b = Bench::start(&[("qwen", ""), LISTENER], json!({})).await;
    b.loaded().await;
    b.until_loaded("parakeet", true).await;
    assert!(b.log_of("parakeet")[0].starts_with("start cpu 3 "));
    let models = b.json("/v1/models").await["data"].clone();
    let shown =
        |i: usize| json!([models[i]["id"], models[i]["default"], models[i]["can_transcribe"], models[i]["can_clone"]]);
    assert_eq!(shown(0), json!(["qwen", true, false, true]));
    assert_eq!(shown(1), json!(["parakeet", false, true, false]));
    assert_eq!(models[1]["max_reference_seconds"], Value::Null);

    // Whatever it is recorded as, the engine gets the same. Its length can differ a little: codecs add some.
    for name in ["a.wav", "a.webm", "a.ogg", "a.mp4"] {
        let answer = b.hear(sound_file(name, 2.0, true), name, &AS_AGENT_HQ).send().await.unwrap();
        assert_eq!(answer.status(), 200, "{name}");
        assert_eq!(answer.json::<Value>().await.unwrap(), json!({"text": "Are my servers up?"}), "{name}");
        let got = b.log_of("parakeet").into_iter().rfind(|l| l.starts_with("listen ")).unwrap();
        let bytes: i32 =
            got.strip_prefix("listen 16000 Hz 16 bit 1 channel ").unwrap().split(' ').next().unwrap().parse().unwrap();
        assert!((bytes - 64_000).abs() < 4_000, "{name}: {got}");
    }
    // Nobody spoke. A recording with nothing in it at all isn't even passed on.
    let silent = b.hear(sound_file("a.webm", 1.0, false), "a.webm", &AS_AGENT_HQ).send().await.unwrap();
    assert_eq!((silent.status().as_u16(), silent.json::<Value>().await.unwrap()), (200, json!({"text": ""})));
    let before = listened(&b, "listen ");
    let nothing = Sound { rate: 16_000, samples: vec![] }.to_wav();
    let nothing = b.hear(nothing, "a.wav", &AS_AGENT_HQ).send().await.unwrap();
    assert_eq!((nothing.status().as_u16(), nothing.json::<Value>().await.unwrap()), (200, json!({"text": ""})));
    assert_eq!(listened(&b, "listen "), before);

    // A long one goes to the engine in pieces, and comes back as one text.
    let long = b.hear(sound_file("a.ogg", 65.0, true), "a.ogg", &AS_AGENT_HQ).send().await.unwrap();
    assert_eq!(long.json::<Value>().await.unwrap(), json!({"text": (["Are my servers up?"; 3].join(" "))}));
    assert_eq!(listened(&b, "listen "), before + 3);

    // As other clients ask: with an alias or no model, for plain text, with fields it has no use for.
    let wav = sound_file("a.wav", 1.0, true);
    let plain = [("model", "WHISPER-1"), ("response_format", "text"), ("temperature", "0"), ("language", "en")];
    let plain = b.hear(wav.clone(), "a.wav", &plain).send().await.unwrap();
    assert!(plain.headers()["content-type"].to_str().unwrap().starts_with("text/plain"));
    assert_eq!(plain.text().await.unwrap(), "Are my servers up?\n");
    assert_eq!(b.hear(wav, "a.wav", &[]).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn obsidian_may_listen_and_other_pages_may_not() {
    let b = Bench::start(&[("qwen", ""), LISTENER], json!({})).await;
    b.until_loaded("parakeet", true).await;
    let before = |path: &str, page: &str| {
        let ask = b.http.request(Method::OPTIONS, format!("{}{path}", b.url)).header("origin", page);
        ask.header("access-control-request-method", "POST").header("access-control-request-headers", "authorization")
    };
    let allowed = |r: &Response| r.headers().get("access-control-allow-origin").map(|v| v.to_str().unwrap().to_owned());
    let listening = "/v1/audio/transcriptions";
    let wav = sound_file("a.webm", 1.0, true);

    for page in ["app://obsidian.md", "capacitor://localhost", "http://localhost"] {
        // Without a key, because that is how it's asked.
        let may = before(listening, page).send().await.unwrap();
        assert_eq!((may.status().as_u16(), allowed(&may).as_deref()), (204, Some(page)));
        assert!(may.headers()["access-control-allow-headers"].to_str().unwrap().contains("authorization"));
        let heard =
            b.hear(wav.clone(), "a.webm", &[("model", "parakeet")]).header("origin", page).send().await.unwrap();
        assert_eq!((heard.status().as_u16(), allowed(&heard).as_deref()), (200, Some(page)));
        assert_eq!(heard.json::<Value>().await.unwrap(), json!({"text": "Are my servers up?"}));
    }
    // It can read what went wrong too.
    let page = "app://obsidian.md";
    let wrong = b.hear(wav.clone(), "a.webm", &[("model", "nobody")]).header("origin", page).send().await.unwrap();
    assert_eq!((wrong.status().as_u16(), allowed(&wrong).as_deref()), (404, Some(page)));
    let no_key = b.http.post(format!("{}{listening}", b.url)).header("origin", page).send().await.unwrap();
    assert_eq!((no_key.status().as_u16(), allowed(&no_key).as_deref()), (401, Some(page)));

    // Not another page, and nothing else on this server.
    for page in ["https://example.com", "http://localhost:3000", "app://obsidian.md.example.com", "null"] {
        let may = before(listening, page).send().await.unwrap();
        assert_eq!((may.status().as_u16(), allowed(&may)), (405, None), "{page}");
        let heard = b.hear(wav.clone(), "a.webm", &AS_AGENT_HQ).header("origin", page).send().await.unwrap();
        assert_eq!(allowed(&heard), None, "{page}");
    }
    for path in ["/v1/audio/speech", "/v1/audio/voices", "/v1/models", "/dashboard/data", "/dashboard/keys"] {
        let may = before(path, page).send().await.unwrap();
        assert_eq!((may.status().as_u16(), allowed(&may)), (405, None), "{path}");
        assert_eq!(allowed(&b.get(path).header("origin", page).send().await.unwrap()), None, "{path}");
    }
    // Agent HQ isn't a page: its answers are as they were.
    let heard = b.hear(wav, "a.webm", &AS_AGENT_HQ).send().await.unwrap();
    assert_eq!((allowed(&heard), heard.headers().get("vary")), (None, None));
}

#[tokio::test]
async fn a_model_that_listens_never_speaks() {
    let b = Bench::start(&[("qwen", ""), LISTENER, ("zonos", "idle_stop_seconds = 60")], json!({})).await;
    b.loaded().await;
    b.until_loaded("parakeet", true).await;
    b.add_duke().await;
    assert_eq!(b.json("/v1/audio/voices").await["voices"][0]["models"], json!(["qwen", "zonos"]));
    for model in ["parakeet", "whisper-1"] {
        let asked = b.say(json!({"voice": "duke", "input": "x", "model": model})).send().await.unwrap();
        let why = problem(asked, 400).await;
        assert!(why.contains("listens and doesn't speak") && why.contains("it works with: qwen, zonos"), "{why}");
    }
    let own = json!({"name": "mary", "ref_text": "x", "wav_b64": recording(4.0), "default_model": "parakeet"});
    assert!(problem(b.add(own).await, 400).await.contains("can't be this voice's default model"));
    // One that no model can use doesn't blame the one that listens.
    let long = problem(b.add(json!({"name": "mary", "ref_text": "x", "wav_b64": recording(70.0)})).await, 400).await;
    assert!(long.contains("zonos") && !long.contains("parakeet"), "{long}");
    assert_eq!(b.log_of("parakeet").len(), 2, "it was only started: {:?}", b.log_of("parakeet"));

    let wav = sound_file("a.wav", 1.0, true);
    let why = problem(b.hear(wav.clone(), "a.wav", &[("model", "qwen")]).send().await.unwrap(), 400).await;
    assert!(why.contains("can't turn speech into text") && why.contains("use: parakeet"), "{why}");
    problem(b.hear(wav.clone(), "a.wav", &[("model", "nobody")]).send().await.unwrap(), 404).await;

    // It can't be the default, and a server without one says so.
    let config = std::fs::read_to_string(b.path("syrinx.toml")).unwrap();
    std::fs::write(b.path("wrong.toml"), config.replace("default_engine = 'qwen'", "default_engine = 'parakeet'"))
        .unwrap();
    let check = Command::new(program()).arg("--config").arg(b.path("wrong.toml")).arg("check").output().unwrap();
    assert!(
        !check.status.success() && String::from_utf8_lossy(&check.stderr).contains("has to be a model that speaks")
    );
    let check = Command::new(program()).arg("--config").arg(b.path("syrinx.toml")).arg("check").output().unwrap();
    let said = String::from_utf8_lossy(&check.stdout).into_owned();
    assert!(check.status.success() && said.contains("parakeet: ffmpeg works"), "{said}");
    let deaf = Bench::start(&[("qwen", "")], json!({})).await;
    problem(deaf.hear(wav, "a.wav", &[]).send().await.unwrap(), 404).await;
}

#[tokio::test]
async fn recordings_that_make_no_sense_are_refused() {
    let b = Bench::start(&[("qwen", ""), LISTENER], json!({})).await;
    b.until_loaded("parakeet", true).await;
    let wav = sound_file("a.wav", 1.0, true);
    let refused = async |file: &[u8], more: &[(&'static str, &'static str)], status| {
        problem(b.hear(file.to_vec(), "a.webm", more).send().await.unwrap(), status).await
    };
    for not_sound in [&b"This isn't sound."[..], b"", &wav[..20]] {
        assert!(refused(not_sound, &AS_AGENT_HQ, 400).await.contains("isn't sound"));
    }
    // ffmpeg would follow these to other files on the server.
    let there = b.path("there.wav");
    std::fs::write(&there, &wav).unwrap();
    let there = there.display().to_string().replace('\\', "/");
    let playlist = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nfile:{there}\n#EXT-X-ENDLIST\n");
    let list = format!("ffconcat version 1.0\nfile 'file:{there}'\n");
    for sly in [playlist, list] {
        refused(sly.as_bytes(), &AS_AGENT_HQ, 400).await;
    }
    assert_eq!(listened(&b, "listen "), 0);

    assert!(refused(&wav, &[("response_format", "srt")], 400).await.contains("json or text"));
    let bare = b.http.post(format!("{}/v1/audio/transcriptions", b.url)).bearer_auth(&b.speak);
    let form = Form::new().text("model", "parakeet");
    let missing = bare.try_clone().unwrap().multipart(form).send().await.unwrap();
    assert!(problem(missing, 400).await.contains("'file'"));
    assert!(problem(bare.json(&json!({"model": "parakeet"})).send().await.unwrap(), 400).await.contains("form-data"));
    // Longer than it listens to: said, and not cut short in silence.
    let long = Sound { rate: 8_000, samples: vec![0; 8_000 * 601] }.to_wav();
    assert!(refused(&long, &AS_AGENT_HQ, 413).await.contains("10 minutes"));
    let just = Sound { rate: 8_000, samples: vec![0; 8_000 * 600] }.to_wav();
    assert_eq!(b.hear(just, "a.wav", &AS_AGENT_HQ).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn a_recording_can_be_too_large() {
    let mut b = Bench::start(&[("qwen", ""), LISTENER], json!({})).await;
    b.stop().await;
    let config = std::fs::read_to_string(b.path("syrinx.toml")).unwrap();
    std::fs::write(b.path("syrinx.toml"), config.replace("[server]", "[server]\nmax_upload_mb = 1")).unwrap();
    b.serve().await;
    let large = Sound { rate: 16_000, samples: vec![0; 510_000] }.to_wav();
    assert!(problem(b.hear(large, "a.wav", &AS_AGENT_HQ).send().await.unwrap(), 413).await.contains("larger than"));
}

#[tokio::test]
async fn failures_to_listen_have_the_status_agent_hq_expects() {
    let engine = ("parakeet", "queue_limit = 1\nstall_timeout_seconds = 2");
    let b = Bench::start(&[("qwen", ""), engine], json!({"load_ms": 500})).await;
    let wav = sound_file("a.wav", 1.0, true);
    let hear = || b.hear(wav.clone(), "a.wav", &AS_AGENT_HQ).send();
    let control = |v: Value| std::fs::write(b.path("parakeet.json"), v.to_string()).unwrap();
    // One that is loading is waited for.
    assert_eq!(hear().await.unwrap().status(), 200);

    // The engine's 400 is no fault of the client: with that, Agent HQ would send nothing but WAV from then on.
    for mode in ["refuse", "break"] {
        control(json!({"listening": mode}));
        assert!(problem(hear().await.unwrap(), 502).await.contains("parakeet couldn't do it"), "{mode}");
    }
    for (n, mode) in ["die", "hang"].into_iter().enumerate() {
        control(json!({"listening": mode}));
        problem(hear().await.unwrap(), 502).await;
        control(json!({}));
        b.until("a new start", |b| listened(b, "start") == n + 2).await;
        assert_eq!(hear().await.unwrap().status(), 200, "after {mode}");
    }

    // One at a time, one more waits, and a third is told to come back.
    control(json!({"listen_ms": 1500}));
    let before = listened(&b, "listen ");
    let first = tokio::spawn(hear());
    b.until("it listens", |b| listened(b, "listen ") == before + 1).await;
    let second = tokio::spawn(hear());
    sleep(Duration::from_millis(300)).await;
    let third = hear().await.unwrap();
    assert!(third.headers()["retry-after"].to_str().unwrap().parse::<u32>().is_ok());
    assert!(problem(third, 503).await.contains("waiting"));
    // Whoever hangs up gives the turn to the next.
    first.abort();
    assert_eq!(second.await.unwrap().unwrap().status(), 200);
}

#[tokio::test]
async fn a_listener_that_wont_load_says_when_to_come_back() {
    let b = Bench::start(&[("qwen", ""), ("parakeet", "keep_loaded = false\nmemory_gb = 1000000.0")], json!({})).await;
    let refused = b.hear(sound_file("a.wav", 1.0, true), "a.wav", &AS_AGENT_HQ).send().await.unwrap();
    assert!(refused.headers().contains_key("retry-after"));
    assert!(problem(refused, 503).await.contains("GB of memory"));
    assert!(b.log_of("parakeet").is_empty());
}

#[tokio::test]
async fn speaks_and_listens_at_the_same_time() {
    let b = Bench::start(&[("qwen", ""), LISTENER], json!({"gap_ms": 200, "listen_ms": 400})).await;
    b.loaded().await;
    b.until_loaded("parakeet", true).await;
    b.add_duke().await;
    let wav = sound_file("a.wav", 1.0, true);
    let begun = Instant::now();
    let (said, heard) = tokio::join!(async { b.say_as_duke().await.bytes().await.unwrap().len() }, async {
        b.hear(wav, "a.wav", &AS_AGENT_HQ).send().await.unwrap().json::<Value>().await.unwrap()
    });
    assert_eq!((said, &heard["text"]), (10_000, &json!("Are my servers up?")));
    assert!(begun.elapsed() < Duration::from_millis(1_190), "they don't wait for each other: {:?}", begun.elapsed());
}

#[tokio::test]
async fn the_dashboard_shows_listening_as_its_own_kind() {
    let b = Bench::start(&[("qwen", ""), LISTENER], json!({"text": "Meet me at noon."})).await;
    let keys = KeyStore::open(&b.path("data/keys.json")).unwrap();
    let admin = keys.add("admin", &[Permission::Admin]).unwrap();
    let look = keys.add("look", &[Permission::ViewDashboard]).unwrap();
    b.until_loaded("parakeet", true).await;
    let wav = sound_file("a.wav", 2.0, true);
    assert_eq!(b.hear(wav, "a.wav", &AS_AGENT_HQ).send().await.unwrap().status(), 200);
    b.hear(b"x".to_vec(), "a.wav", &AS_AGENT_HQ).send().await.unwrap();

    let (_, data) = call(&b, "GET", "data", &look, json!({})).await;
    assert_eq!(data["engines"][1]["status"]["voices"], Value::Null);
    assert_eq!((&data["engines"][0]["listens"], &data["engines"][1]["listens"]), (&json!(false), &json!(true)));
    let (heard, refused) = (&data["requests"]["recent"][0], &data["requests"]["recent"][1]);
    assert_eq!((&heard["kind"], &heard["end"], &heard["status"]), (&json!("listen"), &json!("done"), &json!(200)));
    assert_eq!((&heard["heard_seconds"], &heard["sound_seconds"]), (&json!(2.0), &json!(0.0)));
    assert!(heard["listening_ms"].is_u64() && heard["waited_ms"].is_u64() && heard["first_sound_ms"].is_null());
    assert_eq!(heard["settings"]["prompt"], "27 characters, not kept");
    assert_eq!((&refused["end"], &refused["status"]), (&json!("refused"), &json!(400)));
    let totals = &data["requests"]["totals"];
    assert_eq!((&totals["heard_seconds"], &totals["sound_seconds"]), (&json!(2.0), &json!(0.0)));

    let path = format!("requests/{}", heard["id"]);
    let (status, sent) = call(&b, "GET", &path, &admin, json!({})).await;
    assert_eq!(
        (status, &sent["text"], &sent["settings"]["prompt"]),
        (200, &json!("Meet me at noon."), &json!("Duke, Scarlett, Snake Eyes."))
    );
    assert_eq!(call(&b, "GET", &path, &look, json!({})).await.0, 403);
    for path in ["data", "logs"] {
        let (_, all) = call(&b, "GET", path, &admin, json!({})).await;
        assert!(!all.to_string().contains("noon") && !all.to_string().contains("Snake"), "{path}: {all}");
    }
}

/// The program itself, with its own folder for temporary files: what it leaves there, and what it logs.
#[tokio::test]
async fn nothing_of_a_recording_stays_behind() {
    let mut b = Bench::start(&[("qwen", ""), LISTENER], json!({"text": "Confidential words."})).await;
    b.stop().await;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = std::fs::read_to_string(b.path("syrinx.toml")).unwrap();
    std::fs::write(b.path("syrinx.toml"), config.replace("127.0.0.1:0", &format!("127.0.0.1:{port}"))).unwrap();
    b.url = format!("http://127.0.0.1:{port}");
    let (temporary, log) = (b.path("temporary"), b.path("server.log"));
    std::fs::create_dir(&temporary).unwrap();
    let mut server = Command::new(program());
    server.arg("--config").arg(b.path("syrinx.toml")).arg("serve").env("RUST_LOG", "debug").env("NO_COLOR", "1");
    for name in ["TMPDIR", "TEMP", "TMP"] {
        server.env(name, &temporary);
    }
    let mut server = server.stdout(std::fs::File::create(&log).unwrap()).spawn().unwrap();
    let begun = Instant::now();
    while b.http.get(format!("{}/health", b.url)).send().await.is_err() {
        assert!(begun.elapsed() < Duration::from_secs(20));
        sleep(Duration::from_millis(50)).await;
    }
    b.until_loaded("parakeet", true).await;
    let files = || std::fs::read_dir(&temporary).unwrap().count();
    let webm = sound_file("a.webm", 2.0, true);
    let hear = |file: Vec<u8>| b.hear(file, "my secret name.webm", &AS_AGENT_HQ).send();

    let heard = hear(webm.clone()).await.unwrap();
    assert_eq!((heard.json::<Value>().await.unwrap(), files()), (json!({"text": "Confidential words."}), 0));
    problem(hear(b"private".repeat(1000)).await.unwrap(), 400).await;
    assert_eq!(files(), 0, "after a failure");

    // One hangs up while it's listened to, one while it waits, and one while it is still sending.
    std::fs::write(b.path("parakeet.json"), json!({"listen_ms": 60_000}).to_string()).unwrap();
    let before = listened(&b, "listen ");
    let first = tokio::spawn(hear(webm.clone()));
    b.until("it listens", |b| listened(b, "listen ") == before + 1).await;
    let second = tokio::spawn(hear(webm.clone()));
    b.until("the next one waits", |_| files() == 1).await;
    let (piece, slow) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(1);
    let slow = futures_util::stream::unfold(slow, |mut s| async move { Some((s.recv().await?, s)) });
    let body = reqwest::Body::wrap_stream(slow);
    let half = b.http.post(format!("{}/v1/audio/transcriptions", b.url)).bearer_auth(&b.speak).body(body);
    let third = tokio::spawn(half.header("content-type", "multipart/form-data; boundary=x").send());
    let start = "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n";
    piece.send(Ok(start.as_bytes().to_vec())).await.unwrap();
    piece.send(Ok(vec![7; 100_000])).await.unwrap();
    b.until("half a file", |_| files() == 2).await;
    for request in [third, second, first] {
        request.abort();
    }
    b.until("the files are gone", |_| files() == 0).await;

    server.kill().unwrap();
    server.wait().unwrap();
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("listened to 2.0 s of sound"), "{log}");
    for secret in ["Confidential", "Snake Eyes", "secret name", "private", "RIFF"] {
        assert!(!log.contains(secret), "{secret:?} is in the log");
    }
}
