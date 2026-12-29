//! `provider_probe measure <codex|claude> <host.json> <dir> <sessions>`: holds
//! that many live sessions, each after one turn against the fake program, so
//! this process's memory and processor time can be read from outside.
//! It says where it is on stdout and waits for a line on stdin.

use std::{
    collections::HashMap,
    error::Error,
    io::{BufRead, Write},
    path::Path,
    sync::Arc,
};

use ocean_providers::live::{Hooks, ProviderInstance, ProviderKind, SessionEvent};
use serde_json::Value;
use tokio::sync::watch;

use crate::live_driver::config;

fn pause(marker: &str) -> Result<(), Box<dyn Error>> {
    let mut out = std::io::stdout();
    writeln!(out, "{marker}")?;
    out.flush()?;
    std::io::stdin().lock().read_line(&mut String::new())?;
    Ok(())
}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let [kind, host, directory, count] = args else {
        return Err("measure <codex|claude> <host.json> <dir> <sessions>".into());
    };
    let kind = match kind.as_str() {
        "codex" => ProviderKind::Codex,
        _ => ProviderKind::Claude,
    };
    let host: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(host)?)?;
    let input = |method: &str| {
        host.iter()
            .find(|call| call["method"] == method)
            .map(|call| call["input"].clone())
            .ok_or_else(|| format!("the capture has no {method} call"))
    };
    let setup = input("liveSetup")?;
    let open = input("openSession")?;
    let thread = (kind == ProviderKind::Codex)
        .then(|| input("ensureThread"))
        .transpose()?;
    let turn = input("startTurn")?;
    let count: usize = count.parse()?;
    let directory = Path::new(directory);
    std::fs::create_dir_all(directory)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    pause("empty")?;
    let (finished, mut done) = watch::channel((0usize, 0u64));
    let finished = Arc::new(finished);
    let mut held = Vec::new();
    for index in 0..count {
        let log = directory.join(format!("{index}.log"));
        let state = directory.join(format!("{index}.state"));
        let _ = std::fs::remove_file(&state);
        let config = config(
            kind,
            &setup,
            &log.to_string_lossy(),
            &state.to_string_lossy(),
            HashMap::new(),
        );
        runtime.block_on(async {
            let instance = ProviderInstance::new(config, Hooks::default());
            let (session, mut events) = instance.open(&open).await?;
            let finished = Arc::clone(&finished);
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    if let SessionEvent::Provider(event) = event {
                        let terminal = u64::from(event["type"] == "turn.terminal");
                        finished.send_modify(|seen| {
                            seen.0 += terminal as usize;
                            seen.1 += 1;
                        });
                    }
                }
            });
            if let Some(thread) = &thread {
                session.ensure_thread(thread).await?;
            }
            session.start_turn(&turn).await?;
            held.push((instance, session));
            Ok::<_, Box<dyn Error>>(())
        })?;
    }
    pause("started")?;
    let events =
        runtime.block_on(async { done.wait_for(|seen| seen.0 >= count).await.map(|s| s.1) })?;
    pause(&format!("done {events}"))?;
    runtime.block_on(async {
        for (_, session) in &held {
            session.close().await?;
        }
        Ok::<_, Box<dyn Error>>(())
    })
}
