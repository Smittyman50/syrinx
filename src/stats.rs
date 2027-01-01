//! What the dashboard shows of the requests to speak and to listen: how long they took and how they ended.
//! Never the text itself, except to an `admin`. The numbers are also in a file, so that they outlast the program. The
//! text is only in memory, and gone after any restart.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::fsutil;

/// How many finished requests are remembered.
const KEEP: usize = 500;
/// An engine's own words can be long.
const MAX_PROBLEM: usize = 300;
/// The least time between two writes of the file.
const SAVE_EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Stats {
    inner: Mutex<Inner>,
    /// Held while the file is written. Without a file, everything is only in memory.
    file: Mutex<Option<StatsFile>>,
    changed: Notify,
}

struct StatsFile {
    path: PathBuf,
    /// The last write failed, and the log says so.
    failed: bool,
}

/// What is in the file.
#[derive(Serialize, Deserialize)]
struct Saved {
    since: Timestamp,
    begun: u64,
    ended: u64,
    totals: Totals,
    /// Read one by one, so that one this version can't read doesn't cost the others.
    recent: Vec<Value>,
}

struct Inner {
    /// When counting began.
    since: Timestamp,
    begun: u64,
    active: BTreeMap<u64, Request>,
    ended: u64,
    recent: VecDeque<Request>,
    totals: Totals,
}

impl Default for Inner {
    fn default() -> Inner {
        Inner {
            since: Timestamp::now(),
            begun: 0,
            active: BTreeMap::new(),
            ended: 0,
            recent: VecDeque::new(),
            totals: Totals::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Totals {
    pub requests: u64,
    pub failed: u64,
    pub refused: u64,
    pub chars: u64,
    pub sound_seconds: f64,
    /// Making that sound, without the waiting.
    pub speaking_ms: u64,
    /// The recordings that were turned into text, and how long that took without the waiting.
    pub heard_seconds: f64,
    pub listening_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Text into speech.
    Speak,
    /// Speech into text.
    Listen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum End {
    Done,
    /// The client hung up.
    Left,
    /// The request was at fault, or there were too many.
    Refused,
    Failed,
}

/// What a request sent, for an `admin` who opens it. Never logged, never written to a file.
#[derive(Clone, Serialize)]
pub struct Sent {
    /// The text to speak, or what was heard.
    pub text: String,
    pub settings: Map<String, Value>,
}

impl std::fmt::Debug for Sent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(what was sent)")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// Counts the requests in the order they came.
    pub id: u64,
    /// Counts the requests in the order they ended. 0 for one that hasn't.
    pub number: u64,
    pub kind: Kind,
    /// Whether it listens while somebody is still speaking.
    #[serde(default)]
    pub live: bool,
    pub at: Timestamp,
    /// The name of the API key.
    pub key: String,
    pub voice: Option<String>,
    pub model: Option<String>,
    /// The model the request named, which can be an alias.
    pub asked_for: Option<String>,
    pub format: Option<Cow<'static, str>>,
    /// The other settings it came with. See [`settings`].
    pub settings: Map<String, Value>,
    #[serde(skip)]
    pub sent: Option<Arc<Sent>>,
    pub chars: usize,
    /// How long it waited for its turn, and for the model to load.
    pub waited_ms: Option<u64>,
    /// From when it was asked, so with the wait.
    pub first_sound_ms: Option<u64>,
    /// From the start of its turn to the last sound so far.
    pub speaking_ms: Option<u64>,
    /// From when it was asked to when it ended.
    pub took_ms: Option<u64>,
    pub sound_seconds: f64,
    /// How long the recording is that it listens to.
    pub heard_seconds: Option<f64>,
    /// From the start of its turn to the text. For one that is live, only the time the engine worked on it.
    pub listening_ms: Option<u64>,
    /// For one that is live, from its first sound to its first text.
    pub first_text_ms: Option<u64>,
    pub end: Option<End>,
    pub status: Option<u16>,
    pub problem: Option<String>,
}

/// One request, from when it's allowed until this is dropped.
pub struct Track {
    stats: Arc<Stats>,
    id: u64,
    begun: Instant,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub active: Vec<Request>,
    pub recent: Vec<Request>,
    /// Those that ended before the one with this number aren't kept any more.
    pub oldest: u64,
    pub totals: Totals,
}

impl Stats {
    /// Go on from what is in this file, and write to it from now on. Before the first request.
    pub fn open(&self, path: &Path) -> Result<()> {
        let mut file = self.file.lock().unwrap();
        match std::fs::read(path) {
            Ok(data) => match serde_json::from_slice(&data) {
                Ok(saved) => self.inner.lock().unwrap().go_on_from(saved),
                Err(e) => {
                    let aside = path.with_extension("damaged.json");
                    std::fs::rename(path, &aside).with_context(|| format!("{} is damaged", path.display()))?;
                    tracing::warn!("the saved stats can't be read, so they begin again; {}: {e}", aside.display());
                }
            },
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("can't read {}", path.display())),
        }
        *file = Some(StatsFile { path: path.to_owned(), failed: false });
        Ok(())
    }

    /// Write the file soon after each change, until this is dropped.
    pub async fn keep_saving(self: Arc<Self>) {
        loop {
            self.changed.notified().await;
            let stats = self.clone();
            let _ = tokio::task::spawn_blocking(move || stats.save()).await;
            tokio::time::sleep(SAVE_EVERY).await;
        }
    }

    pub fn save(&self) {
        let mut file = self.file.lock().unwrap();
        let Some(StatsFile { path, failed }) = &mut *file else { return };
        let saved = self.inner.lock().unwrap().to_save();
        let data = serde_json::to_vec(&saved).expect("numbers and names");
        match fsutil::write_atomic(path, &data) {
            Ok(()) => *failed = false,
            Err(e) => {
                if !std::mem::replace(failed, true) {
                    tracing::warn!("can't write the stats to {}: {e}", path.display());
                }
            }
        }
    }

    /// When counting began.
    pub fn counting_since(&self) -> Timestamp {
        self.inner.lock().unwrap().since
    }

    pub fn begin(self: &Arc<Self>, kind: Kind, key: &str) -> Arc<Track> {
        let mut inner = self.inner.lock().unwrap();
        inner.begun += 1;
        let id = inner.begun;
        let request = Request {
            id,
            number: 0,
            kind,
            live: false,
            at: Timestamp::now(),
            key: key.to_owned(),
            voice: None,
            model: None,
            asked_for: None,
            format: None,
            settings: Map::new(),
            sent: None,
            chars: 0,
            waited_ms: None,
            first_sound_ms: None,
            speaking_ms: None,
            took_ms: None,
            sound_seconds: 0.0,
            heard_seconds: None,
            listening_ms: None,
            first_text_ms: None,
            end: None,
            status: None,
            problem: None,
        };
        inner.active.insert(id, request);
        Arc::new(Track { stats: self.clone(), id, begun: Instant::now() })
    }

    /// Everything in progress, and what ended after the request with this number.
    pub fn since(&self, after: u64) -> Snapshot {
        let inner = self.inner.lock().unwrap();
        Snapshot {
            active: inner.active.values().cloned().collect(),
            recent: inner.recent.iter().filter(|r| r.number > after).cloned().collect(),
            oldest: inner.recent.front().map_or(inner.ended + 1, |r| r.number),
            totals: inner.totals,
        }
    }

    pub fn sent(&self, id: u64) -> Option<Arc<Sent>> {
        let inner = self.inner.lock().unwrap();
        inner.active.get(&id).or_else(|| inner.recent.iter().find(|r| r.id == id))?.sent.clone()
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().recent.clear();
        self.changed.notify_one();
    }

    /// Keep the numbers, but nothing that was sent.
    pub fn forget_sent(&self) {
        let mut inner = self.inner.lock().unwrap();
        let Inner { active, recent, .. } = &mut *inner;
        active.values_mut().chain(recent).for_each(|r| r.sent = None);
    }
}

impl Inner {
    fn to_save(&self) -> Saved {
        let row = |r: &Request| {
            // An engine's own words could repeat the text. `sent` is never written anywhere.
            let row = Request { problem: None, sent: None, ..r.clone() };
            serde_json::to_value(row).expect("numbers and names")
        };
        Saved {
            since: self.since,
            begun: self.begun,
            ended: self.ended,
            totals: self.totals,
            recent: self.recent.iter().map(row).collect(),
        }
    }

    fn go_on_from(&mut self, saved: Saved) {
        self.since = saved.since;
        self.begun = saved.begun;
        self.ended = saved.ended;
        self.totals = saved.totals;
        self.recent = saved.recent.into_iter().filter_map(|r| serde_json::from_value(r).ok()).collect();
    }
}

/// The settings of a request that may be shown. Words can be as private as the text to speak, such as
/// instructions on how to say it, so only their length is kept. A language is no secret.
pub fn settings(options: &Map<String, Value>) -> Map<String, Value> {
    let shown = |(name, value): (&String, &Value)| {
        let value = match value {
            Value::Number(_) | Value::Bool(_) => value.clone(),
            Value::String(s) if name == "language" && s.chars().count() <= 20 => value.clone(),
            Value::String(s) => json!(format!("{} characters, not kept", s.chars().count())),
            Value::Null => return None,
            _ => json!("not kept"),
        };
        Some((name.chars().take(40).collect(), value))
    };
    options.iter().filter_map(shown).take(20).collect()
}

impl Track {
    pub fn note(&self, change: impl FnOnce(&mut Request)) {
        if let Some(request) = self.stats.inner.lock().unwrap().active.get_mut(&self.id) {
            change(request);
        }
    }

    /// Say how it ended. The first to know is right: what follows from it doesn't count.
    pub fn end(&self, end: End, problem: Option<&str>) {
        self.note(|r| {
            if r.end.is_none() {
                r.end = Some(end);
                r.problem = problem.map(|p| p.chars().take(MAX_PROBLEM).collect());
            }
        });
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        let mut inner = self.stats.inner.lock().unwrap();
        let Some(mut request) = inner.active.remove(&self.id) else { return };
        let end = *request.end.get_or_insert(End::Left);
        inner.ended += 1;
        request.number = inner.ended;
        request.took_ms = Some(self.begun.elapsed().as_millis() as u64);
        let totals = &mut inner.totals;
        totals.requests += 1;
        totals.failed += u64::from(end == End::Failed);
        totals.refused += u64::from(end == End::Refused);
        totals.chars += request.chars as u64;
        totals.sound_seconds += request.sound_seconds;
        totals.speaking_ms += request.speaking_ms.unwrap_or(0);
        if let Some(took) = request.listening_ms {
            totals.heard_seconds += request.heard_seconds.unwrap_or(0.0);
            totals.listening_ms += took;
        }
        inner.recent.push_back(request);
        if inner.recent.len() > KEEP {
            inner.recent.pop_front();
        }
        self.stats.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_kept_in_the_order_they_end() {
        let stats = Arc::new(Stats::default());
        let (a, b) = (stats.begin(Kind::Speak, "a"), stats.begin(Kind::Listen, "b"));
        b.end(End::Failed, Some(&"x".repeat(1000)));
        b.end(End::Done, None);
        assert_eq!(stats.since(0).active.len(), 2);
        drop(b);
        drop(a);
        let now = stats.since(0);
        assert!(now.active.is_empty());
        let seen: Vec<_> = now.recent.iter().map(|r| (r.number, r.key.as_str(), r.end.unwrap())).collect();
        assert_eq!(seen, [(1, "b", End::Failed), (2, "a", End::Left)]);
        assert_eq!(now.recent[0].problem.as_ref().unwrap().len(), MAX_PROBLEM);
        assert_eq!((now.totals.requests, now.totals.failed), (2, 1));
        assert_eq!(stats.since(1).recent.len(), 1);
    }

    #[test]
    fn words_in_settings_are_not_kept() {
        let sent = json!({"seed": 5, "language": "Dutch", "instructions": "whisper", "x": ["secret"], "y": null});
        let kept = Value::Object(settings(sent.as_object().unwrap()));
        let instructions = "7 characters, not kept";
        assert_eq!(kept, json!({"seed": 5, "language": "Dutch", "instructions": instructions, "x": "not kept"}));
    }

    #[test]
    fn what_was_sent_is_kept_apart() {
        let stats = Arc::new(Stats::default());
        let track = stats.begin(Kind::Speak, "a");
        let sent = Sent { text: "secret".into(), settings: Map::new() };
        track.note(|r| r.sent = Some(Arc::new(sent)));
        assert_eq!(stats.sent(1).unwrap().text, "secret");
        drop(track);
        assert_eq!(stats.sent(1).unwrap().text, "secret");
        let now = stats.since(0);
        assert!(!serde_json::to_string(&now).unwrap().contains("secret"));
        assert!(!format!("{:?}", now.recent).contains("secret"));
        stats.forget_sent();
        assert!(stats.sent(1).is_none());
        assert_eq!((stats.since(0).recent.len(), stats.since(0).oldest), (1, 1));
        stats.clear();
        assert_eq!((stats.since(0).recent.len(), stats.since(0).oldest), (0, 2));
        assert_eq!(stats.since(0).totals.requests, 1);
    }

    #[test]
    fn the_numbers_outlast_the_program_but_the_text_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stats.json");
        let open = || {
            let stats = Arc::new(Stats::default());
            stats.open(&path).unwrap();
            stats
        };
        let stats = open();
        let speak = stats.begin(Kind::Speak, "a");
        speak.note(|r| {
            r.sent = Some(Arc::new(Sent { text: "secret".into(), settings: Map::new() }));
            r.format = Some("pcm".into());
            (r.chars, r.sound_seconds, r.speaking_ms) = (6, 1.5, Some(500));
        });
        speak.end(End::Failed, Some("can't say secret"));
        drop(speak);
        let listen = stats.begin(Kind::Listen, "b");
        listen.note(|r| (r.heard_seconds, r.listening_ms) = (Some(2.25), Some(100)));
        listen.end(End::Done, None);
        drop(listen);
        let (since, before) = (stats.counting_since(), stats.since(0));
        stats.save();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("secret"));

        let stats = open();
        let after = stats.since(0);
        assert_eq!(stats.counting_since(), since);
        assert_eq!(json!(after.totals), json!(before.totals));
        assert_eq!((after.totals.sound_seconds, after.totals.heard_seconds), (1.5, 2.25));
        assert_eq!(json!(after.recent[1]), json!(before.recent[1]));
        let failed = &after.recent[0];
        assert_eq!((failed.end, failed.format.as_deref(), &failed.problem), (Some(End::Failed), Some("pcm"), &None));
        assert!(stats.sent(1).is_none());
        // The next one doesn't get a number that is taken.
        drop(stats.begin(Kind::Speak, "c"));
        let now = stats.since(2);
        assert_eq!((now.recent[0].id, now.recent[0].number, now.totals.requests), (3, 3, 3));

        stats.clear();
        stats.save();
        let after = open().since(0);
        assert_eq!((after.recent.len(), after.oldest, after.totals.requests), (0, 4, 3));
    }

    #[test]
    fn a_damaged_file_is_put_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stats.json");
        std::fs::write(&path, "{\"since").unwrap();
        let stats = Arc::new(Stats::default());
        stats.open(&path).unwrap();
        drop(stats.begin(Kind::Speak, "a"));
        stats.save();
        assert_eq!(std::fs::read_to_string(dir.path().join("stats.damaged.json")).unwrap(), "{\"since");

        // A request from another version is left out, and the rest stays.
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["recent"].as_array_mut().unwrap().push(json!({"kind": "sing"}));
        saved["totals"].as_object_mut().unwrap().remove("listening_ms");
        std::fs::write(&path, saved.to_string()).unwrap();
        let stats = Arc::new(Stats::default());
        stats.open(&path).unwrap();
        assert_eq!((stats.since(0).recent.len(), stats.since(0).totals.requests), (1, 1));
    }

    #[test]
    fn old_requests_make_way() {
        let stats = Arc::new(Stats::default());
        for _ in 0..KEEP + 3 {
            stats.begin(Kind::Speak, "a");
        }
        let now = stats.since(0);
        assert_eq!((now.recent.len(), now.recent[0].number), (KEEP, 4));
        assert_eq!(now.totals.requests as usize, KEEP + 3);
    }
}
