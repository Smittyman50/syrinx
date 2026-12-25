//! What the dashboard shows of the requests to speak: how long they took and how they ended. Never the
//! text itself. Only in memory, so it starts empty with the server.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use serde::Serialize;

/// How many finished requests are remembered.
const KEEP: usize = 500;
/// An engine's own words can be long.
const MAX_PROBLEM: usize = 300;

#[derive(Default)]
pub struct Stats(Mutex<Inner>);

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

#[derive(Debug, Clone, Serialize)]
pub struct Request {
    /// Counts the requests in the order they ended. 0 for one that hasn't.
    pub number: u64,
    pub at: Timestamp,
    /// The name of the API key.
    pub key: String,
    pub voice: Option<String>,
    pub model: Option<String>,
    pub chars: usize,
    /// How long it waited for its turn, and for the model to load.
    pub waited_ms: Option<u64>,
    /// From when it was asked, so with the wait.
    pub first_sound_ms: Option<u64>,
    /// From the start of its turn to the last sound so far.
    pub speaking_ms: Option<u64>,
    pub sound_seconds: f64,
    pub end: Option<End>,
    pub status: Option<u16>,
    pub problem: Option<String>,
}

/// One request, from when it's allowed until this is dropped.
pub struct Track {
    stats: Arc<Stats>,
    id: u64,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub active: Vec<Request>,
    pub recent: Vec<Request>,
    pub totals: Totals,
}

impl Stats {
    pub fn begin(self: &Arc<Self>, key: &str) -> Arc<Track> {
        let mut inner = self.0.lock().unwrap();
        inner.begun += 1;
        let id = inner.begun;
        let request = Request {
            number: 0,
            at: Timestamp::now(),
            key: key.to_owned(),
            voice: None,
            model: None,
            chars: 0,
            waited_ms: None,
            first_sound_ms: None,
            speaking_ms: None,
            sound_seconds: 0.0,
            end: None,
            status: None,
            problem: None,
        };
        inner.active.insert(id, request);
        Arc::new(Track { stats: self.clone(), id })
    }

    /// Everything in progress, and what ended after the request with this number.
    pub fn since(&self, after: u64) -> Snapshot {
        let inner = self.0.lock().unwrap();
        Snapshot {
            active: inner.active.values().cloned().collect(),
            recent: inner.recent.iter().filter(|r| r.number > after).cloned().collect(),
            totals: inner.totals,
        }
    }
}

impl Track {
    pub fn note(&self, change: impl FnOnce(&mut Request)) {
        if let Some(request) = self.stats.0.lock().unwrap().active.get_mut(&self.id) {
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
        let mut inner = self.stats.0.lock().unwrap();
        let Some(mut request) = inner.active.remove(&self.id) else { return };
        let end = *request.end.get_or_insert(End::Left);
        inner.ended += 1;
        request.number = inner.ended;
        let totals = &mut inner.totals;
        totals.requests += 1;
        totals.failed += u64::from(end == End::Failed);
        totals.refused += u64::from(end == End::Refused);
        totals.chars += request.chars as u64;
        totals.sound_seconds += request.sound_seconds;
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
        let (a, b) = (stats.begin("a"), stats.begin("b"));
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
    fn old_requests_make_way() {
        let stats = Arc::new(Stats::default());
        for _ in 0..KEEP + 3 {
            stats.begin("a");
        }
        let now = stats.since(0);
        assert_eq!((now.recent.len(), now.recent[0].number), (KEEP, 4));
        assert_eq!(now.totals.requests as usize, KEEP + 3);
    }
}
