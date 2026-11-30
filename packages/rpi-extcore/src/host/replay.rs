use super::BufferedEvent;
use serde_json::Value;
use std::collections::VecDeque;

const EVENT_LIMIT: usize = 512;
pub(super) const BYTE_BUDGET: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct ReplayHistory {
    events: VecDeque<RetainedEvent>,
    bytes: usize,
    latest: u64,
}

struct RetainedEvent {
    bytes: usize,
    event: BufferedEvent,
}

impl ReplayHistory {
    pub(super) fn push(&mut self, event: &BufferedEvent) {
        self.latest = event.seq;
        let mut remaining = BYTE_BUDGET - size_of::<RetainedEvent>();
        if charge_children(&event.value, &mut remaining).is_none() {
            // Keep a contiguous suffix. The oversized event is still sent to
            // live subscribers, but replay cannot cross its sequence.
            self.events.clear();
            self.bytes = 0;
            return;
        }
        let bytes = BYTE_BUDGET - remaining;
        while self.events.len() >= EVENT_LIMIT || self.bytes > BYTE_BUDGET - bytes {
            self.bytes -= self
                .events
                .pop_front()
                .expect("history needs eviction")
                .bytes;
        }
        self.events.push_back(RetainedEvent {
            bytes,
            event: event.clone(),
        });
        self.bytes += bytes;
    }

    pub(super) fn latest(&self) -> u64 {
        self.latest
    }

    pub(super) fn is_terminal(&self) -> bool {
        self.events
            .back()
            .is_some_and(|entry| entry.event.value["type"] == "host_closed")
    }

    pub(super) fn has_gap(&self, after: Option<u64>) -> bool {
        crate::service::replay_gap(
            after,
            self.events.front().map(|entry| entry.event.seq),
            self.latest,
        )
    }

    pub(super) fn after(&self, after: u64) -> impl Iterator<Item = &BufferedEvent> {
        let first = self
            .events
            .partition_point(|entry| entry.event.seq <= after);
        self.events.range(first..).map(|entry| &entry.event)
    }
}

// Charge cloned text and the storage for child values and keys. Allocator and
// container overhead can vary. Measuring this way avoids encoding or scanning
// the contents of cumulative strings on every projected update.
fn charge_children(value: &Value, remaining: &mut usize) -> Option<()> {
    match value {
        Value::String(text) => *remaining = remaining.checked_sub(text.len())?,
        Value::Array(items) => {
            *remaining = remaining.checked_sub(items.len().checked_mul(size_of::<Value>())?)?;
            for item in items {
                charge_children(item, remaining)?;
            }
        }
        Value::Object(fields) => {
            *remaining =
                remaining.checked_sub(fields.len().checked_mul(size_of::<(String, Value)>())?)?;
            for (key, item) in fields {
                *remaining = remaining.checked_sub(key.len())?;
                charge_children(item, remaining)?;
            }
        }
        _ => {}
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_budget_charges_nested_values_and_keeps_contiguous_suffix() {
        let mut history = ReplayHistory::default();
        let value =
            serde_json::json!({"message":{"content":[{"text":"x".repeat(BYTE_BUDGET / 2)}]}});
        history.push(&BufferedEvent {
            seq: 1,
            value: value.clone(),
        });
        history.push(&BufferedEvent { seq: 2, value });
        assert!(history.has_gap(Some(0)));
        assert!(!history.has_gap(Some(1)));
        assert_eq!(history.after(0).map(|e| e.seq).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn replay_budget_retains_the_existing_event_count_limit() {
        let mut history = ReplayHistory::default();
        for seq in 1..=EVENT_LIMIT as u64 + 1 {
            history.push(&BufferedEvent {
                seq,
                value: Value::Null,
            });
        }
        assert_eq!(history.latest(), 513);
        assert_eq!(history.after(0).count(), 512);
        assert!(history.has_gap(Some(0)));
        assert!(!history.has_gap(Some(1)));
    }
}
