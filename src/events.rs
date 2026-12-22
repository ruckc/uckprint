//! In-process event bus with a replay ring buffer for SSE `Last-Event-ID` resumption.
use std::{collections::VecDeque, sync::Arc};

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub printer: Option<String>,
    pub data: Value,
}

struct Inner {
    ring: VecDeque<Arc<Event>>,
    next_id: u64,
}

pub struct EventBus {
    inner: std::sync::Mutex<Inner>,
    tx: broadcast::Sender<Arc<Event>>,
    cap: usize,
}

pub enum Replay {
    /// Events after the requested id (possibly empty).
    Events(Vec<Arc<Event>>),
    /// The requested id is no longer buffered; the client must re-read state.
    Resync,
}

impl EventBus {
    pub fn new(cap: usize) -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self { inner: std::sync::Mutex::new(Inner { ring: VecDeque::new(), next_id: 1 }), tx, cap: cap.max(1) }
    }

    /// Publish an event. `data` gets `at` (and `printer`, if given) added when missing.
    pub fn publish(&self, kind: &str, printer: Option<&str>, mut data: Value) -> u64 {
        if let Value::Object(m) = &mut data {
            m.entry("at").or_insert_with(|| Value::String(crate::now()));
            if let Some(p) = printer {
                m.entry("printer").or_insert_with(|| Value::String(p.to_string()));
            }
        }
        let mut g = self.inner.lock().unwrap();
        let ev = Arc::new(Event { id: g.next_id, kind: kind.to_string(), printer: printer.map(String::from), data });
        g.next_id += 1;
        g.ring.push_back(ev.clone());
        while g.ring.len() > self.cap {
            g.ring.pop_front();
        }
        let id = ev.id;
        let _ = self.tx.send(ev);
        id
    }

    /// Subscribe, atomically with computing the replay after `last_id`, so nothing is lost or duplicated.
    pub fn subscribe(&self, last_id: Option<u64>) -> (Replay, broadcast::Receiver<Arc<Event>>) {
        let g = self.inner.lock().unwrap();
        let rx = self.tx.subscribe();
        let replay = match last_id {
            None => Replay::Events(vec![]),
            Some(last) => {
                let oldest = g.ring.front().map(|e| e.id).unwrap_or(g.next_id);
                if last + 1 < oldest || last >= g.next_id {
                    Replay::Resync
                } else {
                    Replay::Events(g.ring.iter().filter(|e| e.id > last).cloned().collect())
                }
            }
        };
        (replay, rx)
    }

    pub fn last_id(&self) -> u64 {
        self.inner.lock().unwrap().next_id - 1
    }
}

/// Matches an event kind against a comma-separated filter with `prefix.*` wildcards.
pub fn kind_matches(filter: &[String], kind: &str) -> bool {
    filter.is_empty()
        || filter.iter().any(|f| match f.strip_suffix('*') {
            Some(prefix) => kind.starts_with(prefix),
            None => f == kind,
        })
}

#[allow(dead_code)]
pub fn ts() -> String {
    Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_and_resync() {
        let bus = EventBus::new(3);
        for i in 0..5 {
            bus.publish("job.state", Some("ender5"), json!({"n": i}));
        }
        // ring holds ids 3,4,5
        match bus.subscribe(Some(3)).0 {
            Replay::Events(v) => assert_eq!(v.iter().map(|e| e.id).collect::<Vec<_>>(), vec![4, 5]),
            Replay::Resync => panic!(),
        }
        match bus.subscribe(Some(2)).0 {
            Replay::Events(v) => assert_eq!(v.len(), 3),
            Replay::Resync => panic!(),
        }
        assert!(matches!(bus.subscribe(Some(1)).0, Replay::Resync));
        assert!(matches!(bus.subscribe(Some(99)).0, Replay::Resync));
        match bus.subscribe(Some(5)).0 {
            Replay::Events(v) => assert!(v.is_empty()),
            Replay::Resync => panic!(),
        }
    }

    #[test]
    fn filters() {
        let f = vec!["job.*".to_string(), "printer.state".to_string()];
        assert!(kind_matches(&f, "job.progress"));
        assert!(kind_matches(&f, "printer.state"));
        assert!(!kind_matches(&f, "printer.status"));
        assert!(kind_matches(&[], "anything"));
    }
}
