//! A turn's token usage, counted as Node's `CodexTurnTokenUsage.ts` does.

use serde_json::{Map, Value, json};

#[derive(Clone, Copy)]
struct Counters {
    input: i64,
    cached: i64,
    cache_write: Option<i64>,
    output: i64,
    reasoning: i64,
}

impl Counters {
    fn read(breakdown: &Value) -> Self {
        let number = |key: &str| breakdown.get(key).and_then(Value::as_i64).unwrap_or(0);
        Self {
            input: number("inputTokens"),
            cached: number("cachedInputTokens"),
            cache_write: breakdown
                .get("cacheWriteInputTokens")
                .and_then(Value::as_i64),
            output: number("outputTokens"),
            reasoning: number("reasoningOutputTokens"),
        }
    }

    fn regressed_from(&self, previous: &Self) -> bool {
        self.input < previous.input
            || self.cached < previous.cached
            || self.output < previous.output
            || self.reasoning < previous.reasoning
    }

    fn since(&self, previous: &Self) -> Self {
        Self {
            input: self.input - previous.input,
            cached: self.cached - previous.cached,
            cache_write: self
                .cache_write
                .zip(previous.cache_write)
                .and_then(|(now, before)| (now >= before).then(|| now - before)),
            output: self.output - previous.output,
            reasoning: self.reasoning - previous.reasoning,
        }
    }
}

struct Turn {
    id: String,
    observed: bool,
    sum: Counters,
}

/// One native thread. `total` in Codex's updates counts the whole thread.
#[derive(Default)]
pub(super) struct ThreadUsage {
    baseline: Option<Counters>,
    turn: Option<Turn>,
}

impl ThreadUsage {
    pub(super) fn begin(&mut self, turn_id: &str) {
        if self.turn.as_ref().is_some_and(|turn| turn.id == turn_id) {
            return;
        }
        self.turn = Some(Turn {
            id: turn_id.to_string(),
            observed: false,
            sum: Counters {
                input: 0,
                cached: 0,
                cache_write: Some(0),
                output: 0,
                reasoning: 0,
            },
        });
    }

    /// Takes one `thread/tokenUsage/updated`, whichever turn it names.
    pub(super) fn add(&mut self, turn_id: &str, usage: &Value) {
        let total = usage.get("total").unwrap_or(&Value::Null);
        let current = Counters::read(total);
        let Some(turn) = self.turn.as_mut().filter(|turn| turn.id == turn_id) else {
            // A resumed thread replays a finished turn's total; once this turn has usage, a
            // lower one is stale.
            let stale = self.turn.as_ref().is_some_and(|turn| turn.observed)
                && self
                    .baseline
                    .is_some_and(|baseline| current.regressed_from(&baseline));
            if !stale {
                self.baseline = Some(current);
            }
            return;
        };
        let delta = match self.baseline {
            Some(baseline) if !current.regressed_from(&baseline) => current.since(&baseline),
            _ => Counters::read(usage.get("last").unwrap_or(total)),
        };
        self.baseline = Some(current);
        turn.observed |=
            delta.input > 0 || delta.cached > 0 || delta.output > 0 || delta.reasoning > 0;
        turn.sum.input += delta.input;
        turn.sum.cached += delta.cached;
        turn.sum.output += delta.output;
        turn.sum.reasoning += delta.reasoning;
        turn.sum.cache_write = turn
            .sum
            .cache_write
            .zip(delta.cache_write)
            .map(|(sum, more)| sum + more);
    }

    /// The finished turn's `turnTokenUsage`, without its model.
    pub(super) fn complete(
        &mut self,
        turn_id: &str,
        completed: bool,
        has_subagents: bool,
    ) -> Map<String, Value> {
        let turn = self.turn.take_if(|turn| turn.id == turn_id);
        let mut out = Map::new();
        let Some(turn) = turn.filter(|turn| turn.observed) else {
            out.insert("usageStatus".into(), json!("unavailable"));
            out.insert("usageScope".into(), json!("main_agent"));
            out.insert("hasSubagents".into(), json!(has_subagents));
            return out;
        };
        let sum = turn.sum;
        let status = if completed { "complete" } else { "partial" };
        out.insert("usageStatus".into(), json!(status));
        out.insert("usageScope".into(), json!("main_agent"));
        // Codex counts cache reads and writes inside inputTokens.
        out.insert("inputTokens".into(), json!(sum.input));
        out.insert("cachedInputTokens".into(), json!(sum.input.min(sum.cached)));
        if let Some(written) = sum.cache_write {
            out.insert("cacheCreationTokens".into(), json!(sum.input.min(written)));
        }
        out.insert("outputTokens".into(), json!(sum.output));
        out.insert(
            "reasoningTokens".into(),
            json!(sum.output.min(sum.reasoning)),
        );
        out.insert("hasSubagents".into(), json!(has_subagents));
        out
    }
}
