//! Live sessions: `GET /v1/realtime?intent=transcription` over a real WebSocket.

use base64::engine::general_purpose::STANDARD;
use futures_util::SinkExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::*;

const LIVE: (&str, &str) = ("parakeet-live", "");
const DELTA: &str = "conversation.item.input_audio_transcription.delta";
const COMPLETED: &str = "conversation.item.input_audio_transcription.completed";
const ADDRESS: &str = "/v1/realtime?intent=transcription";

struct Talk(WebSocketStream<MaybeTlsStream<TcpStream>>);

/// What came back for one item.
#[derive(Debug, PartialEq)]
struct Item {
    id: String,
    deltas: Vec<String>,
    transcript: String,
}

/// A tone: 16-bit, mono.
fn tone(rate: u32, seconds: f64) -> Vec<u8> {
    (0..(f64::from(rate) * seconds) as u32).flat_map(|i| ((i % 100) as i16 * 90 - 4500).to_le_bytes()).collect()
}

async fn connect(b: &Bench, path: &str, headers: &[(&str, &str)]) -> Result<(Talk, String), (u16, String)> {
    let mut request = format!("{}{path}", b.url.replace("http", "ws")).into_client_request().unwrap();
    for (name, value) in headers {
        let name: tungstenite::http::HeaderName = name.parse().unwrap();
        request.headers_mut().append(name, value.parse().unwrap());
    }
    match connect_async(request).await {
        Ok((socket, answer)) => {
            let protocol = answer.headers().get("sec-websocket-protocol").map(|p| p.to_str().unwrap().to_owned());
            Ok((Talk(socket), protocol.unwrap_or_default()))
        }
        Err(tungstenite::Error::Http(answer)) => {
            let body: Value = serde_json::from_slice(answer.body().as_deref().unwrap_or_default()).unwrap_or_default();
            Err((answer.status().as_u16(), body["error"]["message"].as_str().unwrap_or_default().to_owned()))
        }
        Err(e) => panic!("{e}"),
    }
}

impl Talk {
    async fn begin(b: &Bench) -> Talk {
        let mut talk = connect(b, ADDRESS, &[("authorization", &format!("Bearer {}", b.speak))]).await.unwrap().0;
        assert_eq!(talk.next().await["type"], "session.created");
        talk
    }

    async fn send(&mut self, event: Value) {
        self.0.send(Message::text(event.to_string())).await.unwrap();
    }

    async fn sound(&mut self, pcm: &[u8]) {
        self.send(json!({"type": "input_audio_buffer.append", "audio": STANDARD.encode(pcm)})).await;
    }

    async fn commit(&mut self) {
        self.send(json!({"type": "input_audio_buffer.commit"})).await;
    }

    async fn set(&mut self, input: Value) {
        let session = json!({"type": "transcription", "audio": {"input": input}});
        self.send(json!({"type": "session.update", "session": session})).await;
    }

    async fn message(&mut self) -> Option<Message> {
        let message = timeout(Duration::from_secs(20), self.0.next()).await.expect("nothing came");
        message.map(|m| m.unwrap())
    }

    async fn next(&mut self) -> Value {
        match self.message().await {
            Some(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    /// Everything of one item, in the order it has to come in.
    async fn item(&mut self) -> Item {
        let (mut id, mut deltas) = (None, Vec::new());
        loop {
            let event = self.next().await;
            let this = event["item_id"].as_str().unwrap_or_else(|| panic!("{event}")).to_owned();
            assert_eq!(*id.get_or_insert(this.clone()), this);
            match event["type"].as_str().unwrap() {
                DELTA => deltas.push(event["delta"].as_str().unwrap().to_owned()),
                COMPLETED => {
                    let transcript = event["transcript"].as_str().unwrap().to_owned();
                    assert_eq!(deltas.concat(), transcript);
                    assert_eq!(event["content_index"], 0);
                    return Item { id: this, deltas, transcript };
                }
                "input_audio_buffer.committed" => {}
                _ => panic!("{event}"),
            }
        }
    }

    /// The error that ends the session, and the code it is closed with.
    async fn error(&mut self) -> (String, u16) {
        let mut event = self.next().await;
        while event["type"] != "error" {
            event = self.next().await;
        }
        assert!(event["error"]["type"].is_string());
        let why = event["error"]["message"].as_str().unwrap().to_owned();
        match self.message().await {
            Some(Message::Close(Some(close))) => (why, close.code.into()),
            other => panic!("{other:?} after {why}"),
        }
    }
}

async fn bench(more: &str, control: Value) -> Bench {
    let b = Bench::start(&[("qwen", ""), (LIVE.0, more)], control).await;
    b.until_loaded(LIVE.0, true).await;
    b
}

fn did(b: &Bench, start: &str) -> usize {
    count(&b.log_of(LIVE.0), start)
}

/// Put this at the end of `[server]`.
async fn with_settings(more: &str, server: &str) -> Bench {
    let mut b = bench(more, json!({})).await;
    b.stop().await;
    let config = std::fs::read_to_string(b.path("syrinx.toml")).unwrap();
    std::fs::write(b.path("syrinx.toml"), config.replacen("[server]\n", &format!("[server]\n{server}\n"), 1)).unwrap();
    b.serve().await;
    b.until_loaded(LIVE.0, true).await;
    b
}

#[tokio::test]
async fn text_comes_while_somebody_speaks() {
    let b = bench("", json!({"text": "Call the plumber before noon."})).await;
    let mut talk = Talk::begin(&b).await;
    talk.sound(&tone(24_000, 0.5)).await;
    let first = talk.next().await;
    assert_eq!(
        (&first["type"], &first["item_id"], &first["content_index"]),
        (&json!(DELTA), &json!("item_1"), &json!(0))
    );
    assert_eq!(first["delta"], "Call the", "before any commit");
    talk.commit().await;
    assert_eq!(talk.next().await, json!({"type": "input_audio_buffer.committed", "item_id": "item_1"}));
    assert_eq!(talk.next().await["delta"], " plumber before noon.");
    assert_eq!(talk.next().await["transcript"], "Call the plumber before noon.");

    // The session goes on, and the next item begins from nothing. Silence in between is only sound.
    talk.sound(&vec![0; 48_000 * 3]).await;
    talk.sound(&tone(24_000, 0.5)).await;
    talk.commit().await;
    let second = talk.item().await;
    assert_eq!((second.id.as_str(), second.transcript.as_str()), ("item_2", "Call the plumber before noon."));
}

#[tokio::test]
async fn rates_and_sizes_make_no_difference() {
    let b = bench("slots = 4", json!({"text": "One two three four five six seven."})).await;
    for (rate, piece) in [(24_000, 4_800), (24_000, 9_601), (16_000, 3_200), (16_000, 501), (24_000, 60_000)] {
        let mut talk = Talk::begin(&b).await;
        talk.set(json!({"format": {"type": "audio/pcm", "rate": rate}})).await;
        assert_eq!(talk.next().await["session"]["audio"]["input"]["format"]["rate"], rate);
        for piece in tone(rate, 1.0).chunks(piece) {
            talk.sound(piece).await;
        }
        talk.commit().await;
        let item = talk.item().await;
        assert_eq!(item.transcript, "One two three four five six seven.", "{rate} Hz in pieces of {piece}");
        assert!(item.deltas.len() > 1, "{item:?}");
        drop(talk);
        // A second of sound, whatever it came in.
        let last = b.log_of(LIVE.0).into_iter().rfind(|l| l.starts_with("finish ")).unwrap();
        assert!(last.ends_with(" 32000"), "{rate} Hz in pieces of {piece}: {last}");
    }
}

#[tokio::test]
async fn nothing_said_is_no_mistake() {
    let b = bench("", json!({})).await;
    let mut talk = Talk::begin(&b).await;
    for (n, seconds) in [0, 0, 2].into_iter().enumerate() {
        if seconds > 0 {
            talk.sound(&vec![0; 48_000 * seconds]).await;
        }
        talk.commit().await;
        let expected = Item { id: format!("item_{}", n + 1), deltas: vec![], transcript: String::new() };
        assert_eq!(talk.item().await, expected);
    }
}

#[tokio::test]
async fn the_settings_are_told_and_checked() {
    let b = bench("aliases = ['whisper-live']", json!({})).await;
    let bearer = format!("Bearer {}", b.speak);
    let mut talk = connect(&b, ADDRESS, &[("authorization", &bearer)]).await.unwrap().0;
    let settings = |rate: u32, language: &str| {
        json!({"type": "transcription", "audio": {"input": {
            "format": {"type": "audio/pcm", "rate": rate},
            "transcription": {"model": "parakeet-live", "language": language},
            "turn_detection": null,
        }}})
    };
    assert_eq!(talk.next().await, json!({"type": "session.created", "session": settings(24_000, "en")}));
    talk.send(json!({"type": "session.update", "session": {}})).await;
    assert_eq!(talk.next().await, json!({"type": "session.updated", "session": settings(24_000, "en")}));
    let all = json!({
        "format": {"type": "audio/pcm", "rate": 16_000},
        "transcription": {"model": "Whisper-Live", "language": "nl"},
        "turn_detection": null,
    });
    talk.set(all).await;
    assert_eq!(talk.next().await, json!({"type": "session.updated", "session": settings(16_000, "nl")}));
    assert_eq!(b.log_of(LIVE.0).last().unwrap().rsplit(' ').next(), Some("nl"));
    // Each has its answer, also when one comes before the other was answered.
    for _ in 0..3 {
        talk.set(json!({})).await;
    }
    for _ in 0..3 {
        assert_eq!(talk.next().await["type"], "session.updated");
    }
    talk.sound(&tone(16_000, 0.1)).await;
    talk.set(json!({})).await;
    assert!(talk.error().await.0.contains("before the first sound"));

    for (wrong, why) in [
        (json!({"turn_detection": {"type": "server_vad"}}), "turn_detection"),
        (json!({"format": {"rate": 48_000}}), "24000 or 16000"),
        (json!({"format": {"type": "audio/pcmu"}}), "audio/pcm"),
        (json!({"transcription": {"model": "qwen"}}), "use: parakeet-live"),
        (json!({"transcription": {"model": "gpt-4o"}}), "use: parakeet-live"),
        (json!({"transcription": {"model": 7}}), "'model' isn't text"),
        (json!({"transcription": {"language": "xx"}}), "doesn't know the language"),
        (json!({"transcription": {"language": "en&a=b"}}), "language has to be a code"),
    ] {
        let mut talk = Talk::begin(&b).await;
        talk.set(wrong.clone()).await;
        let (said, code) = talk.error().await;
        assert!(said.contains(why) && code == 1008, "{wrong}: {code} {said}");
    }
}

#[tokio::test]
async fn events_that_make_no_sense_end_the_session() {
    let b = bench("", json!({})).await;
    let text = |t: &str| Message::text(t.to_owned());
    for (wrong, why) in [
        (text("{"), "valid JSON"),
        (text("[]"), "no 'type'"),
        (text(r#"{"type": "response.create"}"#), "response.create"),
        (text(r#"{"type": "session.update"}"#), "no 'session'"),
        (text(r#"{"type": "session.update", "session": {"type": "realtime"}}"#), "only be transcription"),
        (text(r#"{"type": "input_audio_buffer.append"}"#), "no 'audio'"),
        (text(r#"{"type": "input_audio_buffer.append", "audio": "a secret"}"#), "valid base64"),
        (Message::binary(vec![0; 100]), "JSON text"),
        (text(&"x".repeat(5 << 20)), "at most 4 MiB"),
    ] {
        let mut talk = Talk::begin(&b).await;
        // Too much at once can already be refused while it's being sent.
        let _ = talk.0.send(wrong).await;
        let (said, code) = talk.error().await;
        assert!(said.contains(why) && !said.contains("secret") && code == 1008, "{code} {said}");
    }
    let mut talk = Talk::begin(&b).await;
    talk.sound(&tone(24_000, 0.1)).await;
    talk.commit().await;
    talk.item().await;
}

#[tokio::test]
async fn keys_and_origins_are_checked_first() {
    let b = bench("slots = 9", json!({})).await;
    let bearer = format!("Bearer {}", b.speak);
    let offer = format!("realtime, openai-insecure-api-key.{}", b.speak);
    let key = ("authorization", bearer.as_str());
    let protocols = ("sec-websocket-protocol", offer.as_str());
    let obsidian = ("origin", "app://obsidian.md");

    for headers in [vec![protocols], vec![protocols, obsidian], vec![("origin", "capacitor://localhost"), protocols]] {
        let (mut talk, protocol) = connect(&b, ADDRESS, &headers).await.unwrap();
        assert_eq!(protocol, "realtime", "and never the key");
        assert_eq!(talk.next().await["type"], "session.created");
        talk.sound(&tone(24_000, 0.2)).await;
        talk.commit().await;
        assert_eq!(talk.item().await.transcript, "Are my servers up?");
    }
    assert_eq!(connect(&b, ADDRESS, &[key, obsidian]).await.unwrap().1, "");

    let looks = KeyStore::open(&b.path("data/keys.json")).unwrap().add("x", &[Permission::ViewDashboard]).unwrap();
    let looks = format!("realtime, openai-insecure-api-key.{looks}");
    let in_address = format!("{ADDRESS}&api_key={}", b.speak);
    for (path, headers, status) in [
        (ADDRESS, vec![key, ("origin", "https://example.com")], 403),
        (ADDRESS, vec![protocols, ("origin", "https://app.obsidian.md")], 403),
        (ADDRESS, vec![protocols, ("origin", "null")], 403),
        (ADDRESS, vec![("sec-websocket-protocol", "realtime, openai-insecure-api-key.syr_wrong")], 401),
        (ADDRESS, vec![("authorization", "Bearer syr_wrong"), protocols], 401),
        (ADDRESS, vec![], 401),
        (in_address.as_str(), vec![], 401),
        (ADDRESS, vec![("sec-websocket-protocol", looks.as_str())], 403),
        ("/v1/realtime", vec![key], 400),
        ("/v1/realtime?intent=conversation", vec![key], 400),
    ] {
        let refused = connect(&b, path, &headers).await.err().map(|(status, why)| (status, why.is_empty()));
        assert_eq!(refused, Some((status, false)), "{path}");
    }
    let plain = b.http.get(format!("{}{ADDRESS}", b.url)).bearer_auth(&b.speak).send().await.unwrap();
    problem(plain, 426).await;
}

#[tokio::test]
async fn one_at_a_time_and_hanging_up_makes_room() {
    let b = bench("", json!({"live_ms": 300})).await;
    let mut first = Talk::begin(&b).await;
    first.sound(&tone(24_000, 0.5)).await;
    assert_eq!(first.next().await["delta"], "Are my");

    let mut second = Talk::begin(&b).await;
    second.set(json!({})).await;
    let (why, code) = second.error().await;
    assert!(why.contains("parakeet-live") && why.contains("busy") && code == 1013, "{code} {why}");

    // The first doesn't notice, and is then cut off in the middle of a sentence.
    first.sound(&tone(24_000, 0.5)).await;
    assert_eq!(first.next().await["type"], DELTA);
    first.sound(&tone(24_000, 0.5)).await;
    let ended = did(&b, "end ");
    drop(first);
    let begun = Instant::now();
    b.until("the engine forgets it", |b| did(b, "end ") == ended + 1).await;
    assert!(begun.elapsed() < Duration::from_secs(2), "{:?}", begun.elapsed());

    let mut third = Talk::begin(&b).await;
    third.sound(&tone(24_000, 0.1)).await;
    third.commit().await;
    assert_eq!(third.item().await.transcript, "Are my servers up?", "nothing is left of the one before");
    assert_eq!(did(&b, "start "), 1);
}

#[tokio::test]
async fn an_engine_that_fails_is_an_error_and_comes_back() {
    let b = bench("stall_timeout_seconds = 1", json!({})).await;
    let control = |c: Value| std::fs::write(b.path("parakeet-live.json"), c.to_string()).unwrap();
    for (mode, why, starts) in
        [("break", "out of memory", 1), ("die", "couldn't do it", 2), ("hang", "after 1 second", 3)]
    {
        control(json!({"live": mode}));
        let mut talk = Talk::begin(&b).await;
        talk.sound(&tone(24_000, 0.5)).await;
        let (said, code) = talk.error().await;
        assert!(said.contains(why) && code == 1011, "{mode}: {code} {said}");
        control(json!({}));
        b.until("a new start", |b| did(b, "start ") == starts).await;
        b.until_loaded(LIVE.0, true).await;
        let mut talk = Talk::begin(&b).await;
        talk.sound(&tone(24_000, 0.5)).await;
        talk.commit().await;
        assert_eq!(talk.item().await.transcript, "Are my servers up?", "after {mode}");
    }

    // It is noticed also when nobody speaks.
    let mut talk = Talk::begin(&b).await;
    talk.set(json!({})).await;
    talk.next().await;
    let id = engine_process(&b.log_of(LIVE.0));
    let (shell, kill) = if cfg!(windows) { (["cmd", "/c"], "taskkill /f /pid") } else { (["sh", "-c"], "kill -KILL") };
    assert!(Command::new(shell[0]).args([shell[1], &format!("{kill} {id}")]).output().unwrap().status.success());
    assert!(talk.error().await.0.contains("it stopped"));
}

#[tokio::test]
async fn silence_keeps_a_session_open_and_nothing_at_all_ends_it() {
    let b = with_settings("stall_timeout_seconds = 1", "live_idle_seconds = 2").await;
    let mut talk = Talk::begin(&b).await;
    talk.sound(&tone(24_000, 0.3)).await;
    for _ in 0..40 {
        talk.sound(&[0; 4_800]).await;
        sleep(Duration::from_millis(100)).await;
    }
    let begun = Instant::now();
    let item = talk.item().await;
    assert_eq!(item.transcript, "Are my servers up?", "what was said isn't lost");
    assert!(begun.elapsed() > Duration::from_millis(1_500), "{:?}", begun.elapsed());
    let (why, code) = talk.error().await;
    assert!(why.contains("2 seconds") && code == 1000, "{code} {why}");
    assert_eq!(did(&b, "start "), 2, "once before the settings and once after: a pause isn't a fault");
}

#[tokio::test]
async fn sound_that_piles_up_is_an_error() {
    let b = bench("", json!({"live_ms": 10_000})).await;
    let mut talk = Talk::begin(&b).await;
    for _ in 0..62 {
        talk.sound(&tone(24_000, 1.0)).await;
    }
    let (why, code) = talk.error().await;
    assert!(why.contains("60 seconds of sound behind") && code == 1011, "{code} {why}");
}

#[tokio::test]
async fn stopping_finishes_the_text() {
    let mut b = bench("", json!({"text": "Nothing of this may be lost."})).await;
    let mut talk = Talk::begin(&b).await;
    talk.sound(&tone(24_000, 0.5)).await;
    talk.next().await;
    let quiet = Talk::begin(&b).await;
    let begun = Instant::now();
    let rest = tokio::spawn(async move {
        let mut text = String::new();
        loop {
            let event = talk.next().await;
            match event["type"].as_str().unwrap() {
                COMPLETED => text = event["transcript"].as_str().unwrap().to_owned(),
                "error" => return (text, event["error"]["message"].as_str().unwrap().to_owned(), talk.message().await),
                _ => {}
            }
        }
    });
    b.stop().await;
    let (text, why, close) = rest.await.unwrap();
    assert_eq!(text, "Nothing of this may be lost.");
    assert!(why.contains("stopping"), "{why}");
    assert!(matches!(close, Some(Message::Close(Some(c))) if u16::from(c.code) == 1001));
    assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
    drop(quiet);
}

#[tokio::test]
async fn a_server_without_such_a_model_says_so() {
    let b = Bench::start(&[("qwen", "")], json!({})).await;
    for first in [json!({"type": "session.update", "session": {}}), json!({"type": "input_audio_buffer.commit"})] {
        let mut talk = Talk::begin(&b).await;
        talk.send(first).await;
        assert!(talk.error().await.0.contains("no model that can listen live"));
    }
}

#[tokio::test]
async fn a_live_model_is_loaded_when_it_is_needed() {
    let more = "keep_loaded = false\nidle_stop_seconds = 1";
    let b = Bench::start(&[("qwen", ""), (LIVE.0, more)], json!({"load_ms": 500})).await;
    let mut talk = Talk::begin(&b).await;
    assert_eq!(did(&b, "start "), 0, "not for one that only connects");
    talk.sound(&tone(24_000, 0.5)).await;
    assert_eq!(talk.next().await["delta"], "Are my", "what was said meanwhile isn't lost");
    sleep(Duration::from_secs(3)).await;
    talk.commit().await;
    assert_eq!(talk.next().await["type"], "input_audio_buffer.committed");
    assert_eq!(talk.next().await["delta"], " servers up?", "it isn't unloaded during a session");
    drop(talk);
    b.until_loaded(LIVE.0, false).await;
}

#[tokio::test]
async fn a_live_model_is_shown_for_what_it_is() {
    let b = bench("", json!({"text": "Meet me at noon."})).await;
    let models = b.json("/v1/models").await["data"].clone();
    let can = |n: usize| (models[n]["can_transcribe"] == true, models[n]["can_transcribe_live"] == true);
    assert_eq!((can(0), can(1)), ((false, false), (false, true)));
    let wav = base64::engine::general_purpose::STANDARD.decode(recording(1.0)).unwrap();
    problem(b.hear(wav, "a.wav", &[("model", "parakeet-live")]).send().await.unwrap(), 400).await;
    b.add_duke().await;
    problem(b.say(json!({"model": "parakeet-live", "voice": "duke", "input": "Hi"})).send().await.unwrap(), 400).await;

    let admin = KeyStore::open(&b.path("data/keys.json")).unwrap().add("admin", &[Permission::Admin]).unwrap();
    let mut talk = Talk::begin(&b).await;
    talk.sound(&tone(24_000, 0.5)).await;
    talk.next().await;
    let (_, data) = call(&b, "GET", "data", &admin, json!({})).await;
    assert_eq!(data["engines"][1]["listens"], true);
    let now = &data["requests"]["active"][0];
    assert_eq!((&now["kind"], &now["live"], &now["model"]), (&json!("listen"), &json!(true), &json!("parakeet-live")));
    assert_eq!((&now["heard_seconds"], &now["status"]), (&json!(0.5), &json!(101)));
    assert!(now["first_text_ms"].is_u64() && now["listening_ms"].is_u64() && now["waited_ms"].is_u64(), "{now}");
    for _ in 0..2 {
        talk.commit().await;
        while talk.next().await["type"] != COMPLETED {}
        talk.sound(&tone(24_000, 0.5)).await;
    }
    drop(talk);
    let recent = loop {
        let (_, data) = call(&b, "GET", "data", &admin, json!({})).await;
        assert!(!data.to_string().contains("noon"));
        if data["requests"]["active"] == json!([]) {
            let recent = data["requests"]["recent"].as_array().unwrap();
            break recent.iter().find(|r| r["live"] == true).unwrap().clone();
        }
        sleep(Duration::from_millis(20)).await;
    };
    assert_eq!((&recent["end"], &recent["heard_seconds"]), (&json!("left"), &json!(1.5)));
    let (_, sent) = call(&b, "GET", &format!("requests/{}", recent["id"]), &admin, json!({})).await;
    assert!(sent["text"].as_str().unwrap().starts_with("Meet me at noon.\nMeet me at noon."), "{sent}");
}

/// The program itself at its most talkative: what it logs, and what it leaves in its folder for temporary files.
#[tokio::test]
async fn nothing_of_a_session_stays_behind() {
    let mut b = bench("", json!({"text": "Confidential words."})).await;
    b.stop().await;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = std::fs::read_to_string(b.path("syrinx.toml")).unwrap();
    std::fs::write(b.path("syrinx.toml"), config.replace("127.0.0.1:0", &format!("127.0.0.1:{port}"))).unwrap();
    b.url = format!("http://127.0.0.1:{port}");
    let (temporary, log) = (b.path("temporary"), b.path("server.log"));
    std::fs::create_dir(&temporary).unwrap();
    let mut server = Command::new(program());
    server.arg("--config").arg(b.path("syrinx.toml")).arg("serve").env("RUST_LOG", "trace").env("NO_COLOR", "1");
    for name in ["TMPDIR", "TEMP", "TMP"] {
        server.env(name, &temporary);
    }
    let mut server = server.stdout(std::fs::File::create(&log).unwrap()).spawn().unwrap();
    let begun = Instant::now();
    while b.http.get(format!("{}/health", b.url)).send().await.is_err() {
        assert!(begun.elapsed() < Duration::from_secs(20));
        sleep(Duration::from_millis(50)).await;
    }
    b.until_loaded(LIVE.0, true).await;
    let offer = format!("realtime, openai-insecure-api-key.{}", b.speak);
    let (mut talk, _) = connect(&b, ADDRESS, &[("sec-websocket-protocol", &offer)]).await.unwrap();
    talk.next().await;
    let pcm = tone(24_000, 0.5);
    talk.sound(&pcm).await;
    talk.commit().await;
    assert_eq!(talk.item().await.transcript, "Confidential words.");
    talk.send(json!({"type": "input_audio_buffer.append", "audio": "my secret"})).await;
    talk.error().await;
    b.until("it is logged", |_| std::fs::read_to_string(&log).unwrap().contains("listened live to 0.5 s")).await;
    assert_eq!(std::fs::read_dir(&temporary).unwrap().count(), 0);
    let stats = || std::fs::read_to_string(b.path("data/stats.json")).unwrap_or_default();
    b.until("the numbers are saved", |_| stats().contains(r#""live":true"#)).await;
    server.kill().unwrap();
    server.wait().unwrap();

    let log = std::fs::read_to_string(&log).unwrap();
    let sound = STANDARD.encode(&pcm);
    for secret in ["Confidential", "my secret", &b.speak, &sound[..40], &format!("{:?}", &pcm[..8])[1..20]] {
        assert!(!log.contains(secret), "{secret:?} is in the log");
        assert!(!stats().contains(secret), "{secret:?} is in the stats");
    }
}
