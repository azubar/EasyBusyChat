use parking_lot::{Condvar, Mutex};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Pull-queue bound while push mode is on: 1C gets events through ExternalEvent, so
/// GetLastEvent only needs the most recent ones and evictions are not losses.
const PUSH_MODE_PULL_CAPACITY: usize = 100;
/// Bounds the refresh tokens kept between two worker commands.
const MAX_CAPTURED_REFRESH_TOKENS: usize = 16;

/// Thread-safe event queue.
/// Populated by the Named Pipe reader thread.
/// Read from the main 1C thread via GetLastEvent().
pub struct EventQueue {
    queue: Mutex<VecDeque<String>>,
    max_size: usize,
    dropped: AtomicU64,
    command_results: Mutex<CommandResults>,
    push_queue: Mutex<VecDeque<PushEvent>>,
    push_ready: Condvar,
    push_enabled: AtomicBool,
    /// Tokens of the latest `token_refreshed` event, applied by the command worker to the
    /// stored configuration (so a later UI start uses them). Never logged.
    captured_tokens: Mutex<Option<CapturedTokens>>,
}

/// Credentials carried by a `token_refreshed` event. No Debug on purpose.
#[derive(Clone)]
pub struct CapturedTokens {
    pub access_token: String,
    /// Every refresh token issued since the last take, oldest first.
    pub refresh_tokens: Vec<String>,
}

/// A push-queue item with the fields the queue needs, parsed once in `push`.
struct PushEvent {
    json: String,
    /// `operationId` of an `operation` snapshot.
    operation_id: Option<String>,
    priority: bool,
}

/// Late `commandResult` payloads by operation id; the oldest is evicted first.
#[derive(Default)]
struct CommandResults {
    entries: HashMap<String, (u64, Value)>,
    /// Insertion order as (sequence, id); stale items (taken or re-inserted) are skipped.
    order: VecDeque<(u64, String)>,
    next_sequence: u64,
}

impl CommandResults {
    fn insert(&mut self, operation_id: &str, payload: Value, max_size: usize) {
        if !self.entries.contains_key(operation_id) {
            while self.entries.len() >= max_size {
                let Some((sequence, oldest)) = self.order.pop_front() else {
                    break;
                };
                if self.is_current(&oldest, sequence) {
                    self.entries.remove(&oldest);
                }
            }
        }
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.entries
            .insert(operation_id.to_string(), (sequence, payload));
        self.order.push_back((sequence, operation_id.to_string()));
        // Taken results leave stale order items; drop them before they pile up.
        if self.order.len() > max_size.saturating_mul(2) {
            let entries = &self.entries;
            self.order.retain(|(sequence, id)| {
                entries
                    .get(id)
                    .is_some_and(|(current, _)| current == sequence)
            });
        }
    }

    fn is_current(&self, operation_id: &str, sequence: u64) -> bool {
        self.entries
            .get(operation_id)
            .is_some_and(|(current, _)| *current == sequence)
    }

    fn take(&mut self, operation_id: &str) -> Option<Value> {
        self.entries
            .remove(operation_id)
            .map(|(_, payload)| payload)
    }
}

impl EventQueue {
    pub fn new() -> Self {
        Self::with_capacity(1000)
    }

    pub fn with_capacity(max_size: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            max_size: max_size.max(1),
            dropped: AtomicU64::new(0),
            command_results: Mutex::new(CommandResults::default()),
            push_queue: Mutex::new(VecDeque::new()),
            push_ready: Condvar::new(),
            push_enabled: AtomicBool::new(false),
            captured_tokens: Mutex::new(None),
        }
    }

    /// Add an event (from IPC reader thread)
    pub fn push(&self, event_json: String) {
        let event = serde_json::from_str::<Value>(&event_json).ok();
        self.push_parsed(event_json, event.as_ref());
    }

    /// `push` for a caller that has parsed the event already.
    pub fn push_parsed(&self, event_json: String, event: Option<&Value>) {
        if let Some(event) = event {
            self.capture(event);
        }
        let push_enabled = self.push_enabled.load(Ordering::Acquire);
        let pushed = push_enabled.then(|| PushEvent {
            json: event_json.clone(),
            operation_id: event.and_then(operation_id),
            priority: event.is_some_and(priority_event),
        });
        self.push_pull(event_json, push_enabled);
        if let Some(pushed) = pushed {
            self.push_to_push_queue(pushed);
        }
    }

    /// In push mode the pull queue keeps only recent events and its evictions are not
    /// counted: ExternalEvent delivers them, GetDroppedEventCount reports push losses.
    fn push_pull(&self, event_json: String, push_enabled: bool) {
        let capacity = if push_enabled {
            self.max_size.min(PUSH_MODE_PULL_CAPACITY)
        } else {
            self.max_size
        };
        let mut q = self.queue.lock();
        while q.len() >= capacity {
            q.pop_front();
            if !push_enabled {
                self.record_dropped();
            }
        }
        q.push_back(event_json);
    }

    fn push_to_push_queue(&self, event: PushEvent) {
        let mut push = self.push_queue.lock();
        if !self.push_enabled.load(Ordering::Acquire) {
            // Disabled since the caller checked; the queue has already been cleared.
            return;
        }
        // The latest operation snapshot supersedes queued/running snapshots of that operation.
        if let Some(id) = event.operation_id.as_deref() {
            if let Some(index) = push
                .iter()
                .position(|old| old.operation_id.as_deref() == Some(id))
            {
                push.remove(index);
            }
        }
        if push.len() >= self.max_size {
            if let Some(index) = push.iter().position(|old| !old.priority) {
                push.remove(index);
            } else if event.priority {
                push.pop_front();
            } else {
                self.record_dropped();
                return;
            }
            self.record_dropped();
        }
        push.push_back(event);
        self.push_ready.notify_one();
    }

    /// Get next event (from 1C thread)
    pub fn pop(&self) -> Option<String> {
        self.queue.lock().pop_front()
    }

    /// Check if there are events
    #[allow(dead_code)]
    pub fn has_events(&self) -> bool {
        !self.queue.lock().is_empty()
    }

    /// Clear queue
    #[allow(dead_code)]
    pub fn clear(&self) {
        self.queue.lock().clear();
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn set_push_enabled(&self, enabled: bool) {
        self.push_enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.push_queue.lock().clear();
        }
    }

    pub fn pop_push(&self) -> Option<String> {
        self.push_queue.lock().pop_front().map(|event| event.json)
    }

    /// Blocks until a push event is queued or `stop` is set (see `wake_push_waiter`).
    pub fn wait_push(&self, stop: &AtomicBool) {
        let mut push = self.push_queue.lock();
        while push.is_empty() && !stop.load(Ordering::Acquire) {
            self.push_ready.wait(&mut push);
        }
    }

    /// Makes `wait_push` look at its `stop` flag. Taking the lock closes the gap between the
    /// waiter's check of the flag and its wait.
    pub fn wake_push_waiter(&self) {
        let _push = self.push_queue.lock();
        self.push_ready.notify_all();
    }

    pub fn record_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn take_command_result(&self, operation_id: &str) -> Option<Value> {
        self.command_results.lock().take(operation_id)
    }

    /// The tokens of the latest `token_refreshed` event, once.
    pub fn take_captured_tokens(&self) -> Option<CapturedTokens> {
        self.captured_tokens.lock().take()
    }

    /// Init starts a new authentication context: earlier refreshed tokens no longer apply.
    pub fn discard_captured_tokens(&self) {
        self.captured_tokens.lock().take();
    }

    fn capture(&self, event: &Value) {
        match event.get("event").and_then(Value::as_str) {
            Some("commandResult") => self.capture_command_result(event),
            Some("token_refreshed") => self.capture_tokens(event),
            _ => {}
        }
    }

    fn capture_tokens(&self, event: &Value) {
        let payload = event.get("payload");
        let text = |key: &str| {
            payload
                .and_then(|payload| payload.get(key))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty() && !text.chars().any(char::is_control))
                .map(str::to_string)
        };
        let Some(access_token) = text("accessToken") else {
            return;
        };
        let mut captured = self.captured_tokens.lock();
        let captured = captured.get_or_insert_with(|| CapturedTokens {
            access_token: String::new(),
            refresh_tokens: Vec::new(),
        });
        captured.access_token = access_token;
        if let Some(refresh_token) = text("refreshToken") {
            if captured.refresh_tokens.len() >= MAX_CAPTURED_REFRESH_TOKENS {
                captured.refresh_tokens.remove(0);
            }
            captured.refresh_tokens.push(refresh_token);
        }
    }

    fn capture_command_result(&self, event: &Value) {
        let Some(payload) = event.get("payload") else {
            return;
        };
        let Some(operation_id) = payload.get("operationId").and_then(Value::as_str) else {
            return;
        };
        self.command_results
            .lock()
            .insert(operation_id, payload.clone(), self.max_size);
    }
}

fn operation_id(event: &Value) -> Option<String> {
    if event.get("event")?.as_str()? != "operation" {
        return None;
    }
    event
        .get("payload")?
        .get("operationId")?
        .as_str()
        .map(str::to_owned)
}

fn priority_event(event: &Value) -> bool {
    match event.get("event").and_then(Value::as_str) {
        Some("commandResult" | "error") => true,
        Some("operation") => matches!(
            event
                .get("payload")
                .and_then(|p| p.get("state"))
                .and_then(Value::as_str),
            Some("completed" | "failed" | "cancelled" | "timed_out")
        ),
        _ => false,
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_queue_push_pop() {
        let queue = EventQueue::new();
        assert!(!queue.has_events());
        assert_eq!(queue.pop(), None);

        queue.push("event1".to_string());
        assert!(queue.has_events());

        queue.push("event2".to_string());
        assert_eq!(queue.pop(), Some("event1".to_string()));
        assert_eq!(queue.pop(), Some("event2".to_string()));
        assert_eq!(queue.pop(), None);
        assert!(!queue.has_events());
    }

    #[test]
    fn test_event_queue_overflow() {
        let queue = EventQueue::new();
        // Since max_size is 1000, let's push 1005 items.
        for i in 0..1005 {
            queue.push(format!("event_{}", i));
        }
        // The first 5 should be dropped. So the first popped item should be "event_5".
        assert_eq!(queue.pop(), Some("event_5".to_string()));

        // Let's clear the queue and check.
        queue.clear();
        assert!(!queue.has_events());
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn command_result_is_correlated_without_consuming_public_event() {
        let queue = EventQueue::new();
        queue.push(
            serde_json::json!({
                "event": "commandResult",
                "payload": {
                    "operationId": "op-42",
                    "success": true,
                    "code": "contact_resolved",
                    "result": { "contact": { "id": "7" } }
                }
            })
            .to_string(),
        );

        let result = queue
            .take_command_result("op-42")
            .expect("correlated result");
        assert_eq!(result["result"]["contact"]["id"], "7");
        assert!(queue.pop().expect("public event").contains("commandResult"));
        assert!(queue.take_command_result("op-42").is_none());
    }

    #[test]
    fn unrelated_command_result_is_not_returned() {
        let queue = EventQueue::new();
        queue.push(
            r#"{"event":"commandResult","payload":{"operationId":"op-a","success":true}}"#
                .to_string(),
        );
        assert!(queue.take_command_result("op-b").is_none());
    }

    #[test]
    fn bounded_queue_reports_dropped_oldest_event() {
        let queue = EventQueue::with_capacity(2);
        queue.push("one".to_string());
        queue.push("two".to_string());
        queue.push("three".to_string());

        assert_eq!(queue.dropped_count(), 1);
        assert_eq!(queue.pop().as_deref(), Some("two"));
        assert_eq!(queue.pop().as_deref(), Some("three"));
    }
    #[test]
    fn operation_final_snapshot_is_available_in_both_pull_and_push() {
        let q = EventQueue::with_capacity(2);
        q.set_push_enabled(true);
        q.push(json_event(
            "operation",
            serde_json::json!({"operationId":"op-1","state":"running"}),
        ));
        q.push(json_event("operation",serde_json::json!({"operationId":"op-1","state":"failed","code":"api_validation_failed"})));
        let pushed: Value = serde_json::from_str(&q.pop_push().unwrap()).unwrap();
        assert_eq!(pushed["payload"]["state"], "failed");
        assert!(q.pop_push().is_none());
        assert!(q.pop().unwrap().contains("running"));
        assert!(q.pop().unwrap().contains("failed"));
    }
    fn json_event(event: &str, payload: Value) -> String {
        serde_json::json!({"event":event,"payload":payload}).to_string()
    }
    #[test]
    fn push_overflow_preserves_terminal_result_and_counts_notification_loss() {
        let q = EventQueue::with_capacity(2);
        q.set_push_enabled(true);
        q.push(json_event("notification", Value::Null));
        q.push(json_event("notification", Value::Null));
        q.push(json_event(
            "operation",
            serde_json::json!({"operationId":"op-1","state":"failed"}),
        ));
        // Only the push-queue loss counts; the pull queue is not read in push mode.
        assert_eq!(q.dropped_count(), 1);
        let a = q.pop_push().unwrap();
        let b = q.pop_push().unwrap();
        assert!(a.contains("notification"));
        assert!(b.contains("failed"));
        q.set_push_enabled(false);
        assert!(q.pop_push().is_none());
    }

    #[test]
    fn push_mode_bounds_pull_queue_without_counting_drops() {
        let q = EventQueue::with_capacity(1000);
        q.set_push_enabled(true);
        for i in 0..(PUSH_MODE_PULL_CAPACITY + 50) {
            q.push(json_event("notification", serde_json::json!({ "n": i })));
        }
        assert_eq!(q.dropped_count(), 0);
        assert_eq!(q.queue.lock().len(), PUSH_MODE_PULL_CAPACITY);
        assert!(q.pop().unwrap().contains(r#""n":50"#));
        assert_eq!(q.push_queue.lock().len(), PUSH_MODE_PULL_CAPACITY + 50);

        q.set_push_enabled(false);
        let q = EventQueue::with_capacity(3);
        for i in 0..5 {
            q.push(format!("event_{i}"));
        }
        assert_eq!(q.dropped_count(), 2);
        assert_eq!(q.pop().as_deref(), Some("event_2"));
    }

    #[test]
    fn push_queue_items_keep_precomputed_operation_and_priority() {
        let q = EventQueue::with_capacity(10);
        q.set_push_enabled(true);
        q.push("not json".to_string());
        q.push(json_event(
            "operation",
            serde_json::json!({"operationId":"op-1","state":"running"}),
        ));
        q.push(json_event("error", Value::Null));
        {
            let push = q.push_queue.lock();
            assert_eq!(push[0].operation_id, None);
            assert!(!push[0].priority);
            assert_eq!(push[1].operation_id.as_deref(), Some("op-1"));
            assert!(!push[1].priority);
            assert!(push[2].priority);
        }
        q.push(json_event(
            "operation",
            serde_json::json!({"operationId":"op-1","state":"completed"}),
        ));
        let push = q.push_queue.lock();
        assert_eq!(push.len(), 3);
        assert!(push[2].priority);
        assert!(push[2].json.contains("completed"));
    }

    #[test]
    fn an_event_racing_with_disabling_push_is_not_kept_for_the_next_enable() {
        let q = EventQueue::with_capacity(10);
        q.set_push_enabled(false);
        // `push` saw the push mode on, `set_push_enabled(false)` cleared the queue meanwhile.
        q.push_to_push_queue(PushEvent {
            json: "stale".to_string(),
            operation_id: None,
            priority: false,
        });
        q.set_push_enabled(true);
        assert!(q.pop_push().is_none());
    }

    #[test]
    fn command_results_evict_the_oldest_entry() {
        let q = EventQueue::with_capacity(3);
        let result = |id: &str| {
            json_event(
                "commandResult",
                serde_json::json!({"operationId": id, "success": true}),
            )
        };
        for id in ["op-1", "op-2", "op-3"] {
            q.push(result(id));
        }
        // Re-inserting op-1 makes it the newest; taking op-2 frees a slot.
        q.push(result("op-1"));
        assert!(q.take_command_result("op-2").is_some());
        q.push(result("op-4"));
        q.push(result("op-5"));
        assert!(q.take_command_result("op-3").is_none());
        for id in ["op-1", "op-4", "op-5"] {
            assert!(q.take_command_result(id).is_some(), "{id}");
        }

        // Stale order items from taken results stay bounded.
        for i in 0..100 {
            let id = format!("op-x{i}");
            q.push(result(&id));
            assert!(q.take_command_result(&id).is_some());
        }
        assert!(q.command_results.lock().order.len() <= 6);
    }
}
