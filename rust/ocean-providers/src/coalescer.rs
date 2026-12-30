use std::collections::BTreeMap;

/// Port of `apps/server/src/orchestration-v2/Adapters/ProviderTextDeltaCoalescer.ts`.
/// Buffers streaming text deltas per `(turn_id, item_id)` and flushes dirty buffers
/// on demand or at turn/item completion, preserving insertion order.
/// Which text a delayed flush is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextStream {
    Message,
    Reasoning,
    Plan,
}

impl TextStream {
    /// How long deltas are gathered before they are shown.
    pub(crate) fn interval_ms(self) -> u64 {
        match self {
            Self::Message | Self::Reasoning => 50,
            Self::Plan => 400,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTextDeltaUpdate {
    pub turn_id: String,
    pub item_id: String,
    pub text: String,
    pub completed: bool,
    pub discarded: bool,
}

#[derive(Debug, Clone)]
struct BufferedText {
    turn_id: String,
    item_id: String,
    text: String,
    dirty: bool,
}

#[derive(Debug, Clone)]
pub struct ProviderTextDeltaCoalescer {
    flush_interval_ms: u64,
    buffered: BTreeMap<String, BufferedText>,
    order: Vec<String>,
    flush_scheduled: bool,
}

impl ProviderTextDeltaCoalescer {
    pub fn new(flush_interval_ms: u64) -> Self {
        Self {
            flush_interval_ms: flush_interval_ms.max(1),
            buffered: BTreeMap::new(),
            order: Vec::new(),
            flush_scheduled: false,
        }
    }

    pub fn flush_interval_ms(&self) -> u64 {
        self.flush_interval_ms
    }

    pub fn flush_scheduled(&self) -> bool {
        self.flush_scheduled
    }

    /// Appends `delta` for `(turn_id, item_id)`. Returns `true` when the caller
    /// should schedule a dirty flush after `flush_interval_ms()`.
    pub fn append(&mut self, turn_id: &str, item_id: &str, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        let key = buffer_key(turn_id, item_id);
        if let Some(existing) = self.buffered.get_mut(&key) {
            existing.text.push_str(delta);
            existing.dirty = true;
        } else {
            self.order.push(key.clone());
            self.buffered.insert(
                key,
                BufferedText {
                    turn_id: turn_id.to_string(),
                    item_id: item_id.to_string(),
                    text: delta.to_string(),
                    dirty: true,
                },
            );
        }
        if self.flush_scheduled {
            false
        } else {
            self.flush_scheduled = true;
            true
        }
    }

    /// Flushes all dirty buffered items as non-completed updates and clears the schedule flag.
    pub fn flush_dirty(&mut self) -> Vec<ProviderTextDeltaUpdate> {
        let mut updates = Vec::new();
        for key in &self.order {
            if let Some(entry) = self.buffered.get_mut(key)
                && entry.dirty
            {
                updates.push(ProviderTextDeltaUpdate {
                    turn_id: entry.turn_id.clone(),
                    item_id: entry.item_id.clone(),
                    text: entry.text.clone(),
                    completed: false,
                    discarded: false,
                });
                entry.dirty = false;
            }
        }
        self.flush_scheduled = false;
        updates
    }

    /// Completes `(turn_id, item_id)` using `final_text` if provided, otherwise buffered text.
    pub fn complete(
        &mut self,
        turn_id: &str,
        item_id: &str,
        final_text: Option<&str>,
        emit_empty: bool,
    ) -> (String, Option<ProviderTextDeltaUpdate>) {
        let key = buffer_key(turn_id, item_id);
        let existing = self.buffered.remove(&key);
        self.order.retain(|k| k != &key);
        let text = match final_text {
            Some(f) => f.to_string(),
            None => existing.map(|e| e.text).unwrap_or_default(),
        };
        let update = if emit_empty || !text.is_empty() {
            Some(ProviderTextDeltaUpdate {
                turn_id: turn_id.to_string(),
                item_id: item_id.to_string(),
                text: text.clone(),
                completed: true,
                discarded: false,
            })
        } else {
            None
        };
        (text, update)
    }

    /// Flushes and removes all buffered entries belonging to `turn_id`.
    pub fn flush_turn(
        &mut self,
        turn_id: &str,
        mut discard_item: Option<&mut dyn FnMut(&str) -> bool>,
    ) -> Vec<ProviderTextDeltaUpdate> {
        let mut updates = Vec::new();
        let mut remaining = Vec::with_capacity(self.order.len());
        for key in std::mem::take(&mut self.order) {
            let matches_turn = self
                .buffered
                .get(&key)
                .is_some_and(|e| e.turn_id == turn_id);
            if matches_turn {
                if let Some(entry) = self.buffered.remove(&key) {
                    let discarded = discard_item
                        .as_mut()
                        .is_some_and(|pred| pred(&entry.item_id));
                    updates.push(ProviderTextDeltaUpdate {
                        turn_id: entry.turn_id,
                        item_id: entry.item_id,
                        text: if discarded { String::new() } else { entry.text },
                        completed: true,
                        discarded,
                    });
                }
            } else {
                remaining.push(key);
            }
        }
        self.order = remaining;
        updates
    }
}

fn buffer_key(turn_id: &str, item_id: &str) -> String {
    format!("{turn_id}\0{item_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_dirty_deltas_completes_and_discards_turn_items() {
        let mut c = ProviderTextDeltaCoalescer::new(0);
        assert_eq!(c.flush_interval_ms(), 1);
        assert!(!c.append("t1", "m1", ""));
        assert!(c.append("t1", "m1", "hel"));
        assert!(!c.append("t1", "m1", "lo"));
        assert!(!c.append("t1", "m2", "world"));

        let dirty = c.flush_dirty();
        assert_eq!(dirty.len(), 2);
        assert_eq!(dirty[0].text, "hello");
        assert!(!dirty[0].completed);
        assert_eq!(dirty[1].text, "world");
        assert!(c.flush_dirty().is_empty());

        let (text, upd) = c.complete("t1", "m1", Some("hello!"), true);
        assert_eq!(text, "hello!");
        assert!(upd.is_some_and(|u| u.completed && u.text == "hello!"));

        let flushed = c.flush_turn("t1", Some(&mut |id| id == "m2"));
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].discarded);
        assert_eq!(flushed[0].text, "");
    }
}
