//! Summaries asked for at about the same moment go out as one request
//! (`summaryResolver`), since each alone costs a point of the rate limit.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    thread,
    time::Duration,
};

use serde_json::Value;

use crate::pr_github::{Failure, Gh, Read, Reason, aliased};

/// Reads started by one page arrive within this of one another.
const WINDOW: Duration = Duration::from_millis(10);
/// Four parallel batches of 25 are quicker than one of 100.
const MOST: usize = 25;

#[derive(Default)]
struct Batch {
    wanted: Mutex<Vec<(String, u64)>>,
    answer: OnceLock<Read<Vec<Read<Value>>>>,
}

/// The batch still taking reads, by account and document.
static OPEN: LazyLock<Mutex<HashMap<String, Arc<Batch>>>> = LazyLock::new(Mutex::default);

fn open() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Batch>>> {
    OPEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answers the others even if the one sending is lost.
struct Sending(Arc<Batch>);

impl Drop for Sending {
    fn drop(&mut self) {
        let lost = Failure::new(Reason::Failed, "GitHub could not be asked.");
        let _ = self.0.answer.set(Err(lost));
    }
}

/// `repository` of one pull request, read with whatever else is wanted now.
pub(crate) fn read(gh: &Gh, document: (&str, &str), number: u64) -> Read<Value> {
    const OPERATION: &str = "getPullRequestSummary";
    let (account, _) = gh.identity_key()?;
    let key = format!("{account}\0{}", document.0);
    let (batch, at) = {
        let mut open = open();
        let batch = open.entry(key.clone()).or_default().clone();
        let mut wanted = batch.wanted.lock().unwrap_or_else(PoisonError::into_inner);
        wanted.push((gh.repository.to_string(), number));
        let at = wanted.len() - 1;
        if wanted.len() >= MOST {
            open.remove(&key);
        }
        drop(wanted);
        (batch, at)
    };
    // The first to ask sends for everyone.
    if at == 0 {
        let sending = Sending(batch.clone());
        thread::sleep(WINDOW);
        {
            let mut open = open();
            if open.get(&key).is_some_and(|now| Arc::ptr_eq(now, &batch)) {
                open.remove(&key);
            }
        }
        let wanted = batch
            .wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let items: Vec<(&str, u64)> = wanted
            .iter()
            .map(|(repository, number)| (repository.as_str(), *number))
            .collect();
        let answer = aliased(gh, document, &items, OPERATION);
        let _ = sending.0.answer.set(answer);
    }
    match batch.answer.wait() {
        Ok(items) => items
            .get(at)
            .cloned()
            .unwrap_or_else(|| Err(Failure::unreadable(OPERATION))),
        Err(failure) => Err(failure.clone()),
    }
}
