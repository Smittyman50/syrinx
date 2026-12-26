//! What the dashboard shows of the requests to speak and to listen: how long they took and how they ended.
//! Never the text itself, except to an `admin`. Only in memory: the text is gone after any restart, and the rest with the
//! program.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

/// How many finished requests are remembered.
const KEEP: usize = 500;
/// An engine's own words can be long.
const MAX_PROBLEM: usize = 300;

pub struct Stats {
    /// When counting began.
    pub since: Timestamp,
    inner: Mutex<Inner>,
}

impl Default for Stats {
    fn default() -> Stats {
        Stats { since: Timestamp::now(), inner: Mutex::default() }
    }
}

#[derive(Default)]
struct Inner {
    begun: u64,
    active: BTreeMap<u64, Request>,
    ended: u64,
    recent: VecDeque<Request>,
    totals: Totals,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Text into speech.
    Speak,
    /// Speech into text.
    Listen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
pub struct Request {
    /// Counts the requests in the order they came.
    pub id: u64,
    /// Counts the requests in the order they ended. 0 for one that hasn't.
    pub number: u64,
    pub kind: Kind,
    pub at: Timestamp,
    /// The name of the API key.
    pub key: String,
    pub voice: Option<String>,
    pub model: Option<String>,
    /// The model the request named, which can be an alias.
    pub asked_for: Option<String>,
    pub format: Option<&'static str>,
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
    /// From the start of its turn to the text.
    pub listening_ms: Option<u64>,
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
    pub fn begin(self: &Arc<Self>, kind: Kind, key: &str) -> Arc<Track> {
        let mut inner = self.inner.lock().unwrap();
        inner.begun += 1;
        let id = inner.begun;
        let request = Request {
            id,
            number: 0,
            kind,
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
    }

    /// Keep the numbers, but nothing that was sent.
    pub fn forget_sent(&self) {
        let mut inner = self.inner.lock().unwrap();
        let Inner { active, recent, .. } = &mut *inner;
        active.values_mut().chain(recent).for_each(|r| r.sent = None);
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
