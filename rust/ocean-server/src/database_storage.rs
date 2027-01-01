//! `server.getDatabaseStorage`: how large the database is and how much of it is
//! free. Only read: the repair that gives the space back is not in this server,
//! so no command is offered and the Storage page says it is not available.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

pub(crate) const STREAM: &str = "server.getDatabaseStorage";
pub(crate) const RECLAIM: &str = "server.reclaimDatabaseSpace";

/// Node publishes after each of its maintenance passes, five minutes apart.
const AGAIN: Duration = Duration::from_secs(5 * 60);

fn read(path: &Path) -> rusqlite::Result<Value> {
    let database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    database.busy_timeout(Duration::from_secs(5))?;
    database.query_row(
        "SELECT page_size, page_count, freelist_count, auto_vacuum
         FROM pragma_page_size, pragma_page_count, pragma_freelist_count, pragma_auto_vacuum",
        [],
        |row| {
            let size: i64 = row.get(0)?;
            let pages: i64 = row.get(1)?;
            let free: i64 = row.get(2)?;
            let auto_vacuum: i64 = row.get(3)?;
            Ok(json!({
                "databaseBytes": pages * size,
                "reclaimableBytes": free * size,
                "incrementalVacuumEnabled": auto_vacuum == 2,
                "compactCommand": "",
                "canReclaim": false,
            }))
        },
    )
}

pub(crate) fn refusal() -> Value {
    json!({
        "_tag": "DatabaseReclaimError",
        "reason": "Reclaiming database space is not available on this server yet.",
    })
}

/// The stream's states: the size now, then each change. `null` where the server
/// says nothing of it, as for a development home.
pub(crate) struct Watch {
    /// Only the installed app's `userdata`, as Node reports it.
    path: Option<PathBuf>,
    sent: Option<Value>,
}

impl Watch {
    pub(crate) fn new(db_path: Option<&Path>) -> Self {
        let installed = db_path.filter(|path| {
            path.parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "userdata")
        });
        Self {
            path: installed.map(Path::to_path_buf),
            sent: None,
        }
    }

    pub(crate) async fn next(&mut self) -> Result<Value, Value> {
        loop {
            if self.sent.is_some() {
                tokio::time::sleep(AGAIN).await;
            }
            let found = match self.path.clone() {
                Some(path) => tokio::task::spawn_blocking(move || read(&path))
                    .await
                    .ok()
                    .and_then(Result::ok),
                None => None,
            };
            let state = found.unwrap_or_default();
            if self.sent.as_ref() != Some(&state) {
                self.sent = Some(state.clone());
                return Ok(state);
            }
        }
    }
}
