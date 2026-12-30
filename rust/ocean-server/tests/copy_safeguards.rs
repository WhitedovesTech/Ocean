//! Starts the real server binary against a synthetic Node-shaped copy and
//! proves that the input folder is never changed.
#![cfg(windows)]
#![forbid(unsafe_code)]

use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread::JoinHandle,
    time::Duration,
};

use rusqlite::Connection;
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

const SERVER: &str = env!("CARGO_BIN_EXE_ocean-server");
const ICACLS: &str = r"C:\Windows\System32\icacls.exe";

struct Fixture {
    root: PathBuf,
    input: PathBuf,
    web: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(label: &str, pending_wal: bool) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let root = std::env::temp_dir().join(format!(
            "ocean-copy-{label}-{}",
            ocean_server::auth::random_uuid_v4()?
        ));
        let input = root.join("input");
        let web = root.join("web");
        fs::create_dir_all(input.join("secrets"))?;
        fs::create_dir_all(&web)?;
        fs::write(web.join("index.html"), "<!doctype html>")?;
        fs::write(
            input.join("secrets").join("server-signing-key.bin"),
            [7u8; 32],
        )?;
        fs::write(
            input.join("settings.json"),
            r#"{"sidebarAutoSettleAfterDays":null}"#,
        )?;
        fs::write(input.join("environment-id"), "env-from-input\n")?;
        fs::create_dir_all(input.join("logs").join("terminals"))?;
        fs::write(
            input.join("logs").join("terminals").join("terminal_dA.log"),
            "earlier output",
        )?;
        let source = root.join("source.sqlite");
        let connection = Connection::open(&source)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY);
             CREATE TABLE orchestration_v2_projection_threads (
               thread_id TEXT PRIMARY KEY, default_provider TEXT NOT NULL,
               provider_instance_id TEXT, payload_json TEXT NOT NULL, deleted_at TEXT);
             CREATE TABLE orchestration_v2_projection_provider_sessions (
               provider_instance_id TEXT, driver TEXT);
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO effect_sql_migrations VALUES (178);",
        )?;
        let database = input.join("statev2.sqlite");
        if pending_wal {
            // The last committed row exists only in the write-ahead log.
            fs::copy(&source, &database)?;
            fs::copy(
                root.join("source.sqlite-wal"),
                input.join("statev2.sqlite-wal"),
            )?;
            drop(connection);
        } else {
            drop(connection);
            fs::copy(&source, &database)?;
        }
        Ok(Self {
            state: root.join("state"),
            root,
            input,
            web,
        })
    }

    fn arguments(&self, state: &Path) -> Vec<String> {
        [
            ("--web-dir", self.web.clone()),
            ("--db", self.input.join("statev2.sqlite")),
            ("--state-dir", state.to_path_buf()),
        ]
        .into_iter()
        .flat_map(|(flag, path)| [flag.to_string(), path.to_string_lossy().into_owned()])
        .collect()
    }

    fn command(&self, state: &Path, extra: &[&str]) -> Command {
        let mut command = Command::new(SERVER);
        command
            .args(self.arguments(state))
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn remove(self) {
        let _ = fs::remove_dir_all(self.root);
    }
}

struct Server {
    child: Child,
    address: String,
    pairing: String,
    log: Option<JoinHandle<Vec<u8>>>,
}

impl Server {
    fn start(command: &mut Command) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let mut stderr = child.stderr.take().ok_or("missing stderr")?;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            if BufReader::new(stdout).read_line(&mut line).is_ok() {
                let _ = sender.send(line);
            }
        });
        let line = match receiver.recv_timeout(Duration::from_secs(20)) {
            Ok(line) if !line.is_empty() => line,
            _ => {
                let _ = child.kill();
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text);
                let _ = child.wait();
                return Err(format!("server did not start: {text}").into());
            }
        };
        let log = std::thread::spawn(move || {
            let mut log = Vec::new();
            let _ = stderr.read_to_end(&mut log);
            log
        });
        let url = line
            .trim()
            .strip_prefix("pairingUrl: http://")
            .ok_or("missing pairing URL")?;
        let (address, pairing) = url.split_once("/pair#token=").ok_or("bad pairing URL")?;
        Ok(Self {
            address: address.to_string(),
            pairing: pairing.to_string(),
            child,
            log: Some(log),
        })
    }

    fn http(&self, request: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
        let mut stream = TcpStream::connect(&self.address)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.write_all(request.as_bytes())?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    fn post(
        &self,
        path: &str,
        cookie: Option<&str>,
        body: &str,
    ) -> Result<String, Box<dyn Error + Send + Sync>> {
        let cookie = cookie.map_or_else(String::new, |value| format!("Cookie: {value}\r\n"));
        self.http(&format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\n{cookie}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.address,
            body.len()
        ))
    }

    fn sign_in(&self, credential: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
        let body = format!(r#"{{"credential":"{credential}"}}"#);
        let login = self.post("/api/auth/browser-session", None, &body)?;
        Ok(login
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: "))
            .and_then(|value| value.split(';').next())
            .ok_or_else(|| format!("sign-in failed: {login}"))?
            .to_string())
    }

    fn session(&self, cookie: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
        self.http(&format!(
            "GET /api/auth/session HTTP/1.1\r\nHost: {}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n",
            self.address
        ))
    }

    /// Signs in with the startup credential and reads the session back.
    fn sign_in_and_read(&self) -> Result<String, Box<dyn Error + Send + Sync>> {
        self.session(&self.sign_in(&self.pairing)?)
    }

    /// Stops the server and returns what it wrote to its log stream.
    fn stop(mut self) -> Result<String, Box<dyn Error + Send + Sync>> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let log = self.log.take().ok_or("log already taken")?;
        let log = log.join().map_err(|_| "log reader failed")?;
        Ok(String::from_utf8_lossy(&log).into_owned())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn walk(root: &Path, directory: &Path, out: &mut Vec<String>) -> TestResult {
    let mut entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let name = path.strip_prefix(root)?.display().to_string();
        if entry.file_type()?.is_dir() {
            out.push(format!("{name}/"));
            walk(root, &path, out)?;
        } else {
            let bytes = fs::read(&path)?;
            out.push(format!(
                "{name} {} {:?}",
                bytes.len(),
                Sha256::digest(&bytes).as_slice()
            ));
        }
    }
    Ok(())
}

/// Every name, content hash and access list under `directory`.
fn fingerprint(directory: &Path) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    let mut out = Vec::new();
    walk(directory, directory, &mut out)?;
    for target in [directory.to_path_buf(), directory.join("*")] {
        let output = Command::new(ICACLS).arg(target).arg("/T").output()?;
        assert!(output.status.success(), "could not read the ACLs");
        out.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Ok(out)
}

fn assert_refused(command: &mut Command) -> TestResult {
    let mut child = command.spawn()?;
    for _ in 0..200 {
        if let Some(status) = child.try_wait()? {
            assert!(!status.success(), "the server should have refused to start");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("the server started when it should have refused".into())
}

#[test]
fn start_restart_failures_and_cleanup_leave_the_input_unchanged() -> TestResult {
    for pending_wal in [false, true] {
        let fixture = Fixture::new("lifecycle", pending_wal)?;
        let before = fingerprint(&fixture.input)?;

        for attempt in ["first start", "restart"] {
            let server = Server::start(&mut fixture.command(&fixture.state, &[]))?;
            assert!(
                server
                    .sign_in_and_read()?
                    .contains("\"authenticated\":true")
            );
            drop(server);
            assert_eq!(fingerprint(&fixture.input)?, before, "{attempt}");
        }
        // The private copy holds everything the input did, and its own key.
        let copied: i64 = Connection::open(fixture.state.join("statev2.sqlite"))?.query_row(
            "SELECT MAX(migration_id) FROM effect_sql_migrations",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(copied, 178);
        assert_eq!(
            fs::read_to_string(
                fixture
                    .state
                    .join("logs")
                    .join("terminals")
                    .join("terminal_dA.log")
            )?,
            "earlier output"
        );
        assert_eq!(
            fs::read_to_string(fixture.state.join("environment-id"))?,
            "env-from-input\n"
        );
        assert_ne!(
            fs::read(fixture.state.join("secrets").join("server-signing-key.bin"))?,
            [7u8; 32]
        );

        assert_refused(&mut fixture.command(&fixture.input, &[]))?;
        assert_refused(&mut fixture.command(&fixture.input.join("nested"), &[]))?;
        assert_refused(&mut fixture.command(&fixture.root, &[]))?;
        assert_refused(&mut fixture.command(&fixture.web.join("state"), &[]))?;
        assert_eq!(fingerprint(&fixture.input)?, before, "rejected roots");

        let holder = TcpListener::bind("127.0.0.1:0")?;
        let port = holder.local_addr()?.port().to_string();
        assert_refused(&mut fixture.command(&fixture.state, &["--port", &port]))?;
        assert_eq!(fingerprint(&fixture.input)?, before, "port in use");

        let policy = fixture.root.join("policy.json");
        fs::write(&policy, "{}")?;
        let unused = fixture.root.join("state-denied-by-policy");
        assert_refused(
            fixture
                .command(&unused, &[])
                .env("OCEAN_DEV_MANAGED_POLICY_PATH", &policy),
        )?;
        assert!(!unused.exists(), "a denied start must not write anything");
        assert_eq!(fingerprint(&fixture.input)?, before, "denied policy");

        fs::remove_dir_all(&fixture.state)?;
        assert_eq!(fingerprint(&fixture.input)?, before, "cleanup");
        fixture.remove();
    }
    Ok(())
}

#[test]
fn an_input_that_is_being_written_is_refused() -> TestResult {
    let fixture = Fixture::new("live", false)?;
    let writer = Connection::open(fixture.input.join("statev2.sqlite"))?;
    writer.execute_batch("INSERT INTO effect_sql_migrations VALUES (179);")?;
    let before = fingerprint(&fixture.input)?;
    assert_refused(&mut fixture.command(&fixture.state, &[]))?;
    assert_eq!(fingerprint(&fixture.input)?, before);
    drop(writer);
    let server = Server::start(&mut fixture.command(&fixture.state, &[]))?;
    drop(server);
    fixture.remove();
    Ok(())
}

#[test]
fn a_second_launch_on_the_same_state_root_is_refused() -> TestResult {
    let fixture = Fixture::new("second", false)?;
    let before = fingerprint(&fixture.input)?;
    let first = Server::start(&mut fixture.command(&fixture.state, &[]))?;
    assert_refused(&mut fixture.command(&fixture.state, &[]))?;
    assert!(first.sign_in_and_read()?.contains("\"authenticated\":true"));
    drop(first);
    assert_eq!(fingerprint(&fixture.input)?, before);
    fixture.remove();
    Ok(())
}

#[test]
fn concurrent_first_starts_leave_exactly_one_server() -> TestResult {
    for _ in 0..4 {
        let fixture = Fixture::new("concurrent", false)?;
        let attempts = std::thread::scope(|scope| {
            let handles = [0, 1].map(|_| {
                let mut command = fixture.command(&fixture.state, &[]);
                scope.spawn(move || Server::start(&mut command).map_err(|error| error.to_string()))
            });
            handles.map(|handle| handle.join())
        });
        let mut servers = Vec::new();
        let mut refusals = Vec::new();
        for attempt in attempts {
            match attempt.map_err(|_| "start thread failed")? {
                Ok(server) => servers.push(server),
                Err(error) => refusals.push(error),
            }
        }
        assert_eq!(servers.len(), 1, "refusals: {refusals:?}");
        assert!(
            servers[0]
                .sign_in_and_read()?
                .contains("\"authenticated\":true")
        );
        servers.clear();
        fixture.remove();
    }
    Ok(())
}

/// The value of a string field in a JSON response body.
fn field(response: &str, name: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
    let marker = format!("\"{name}\":\"");
    let start = response
        .find(&marker)
        .ok_or_else(|| format!("missing {name}: {response}"))?
        + marker.len();
    let end = response[start..].find('"').ok_or("unterminated value")?;
    Ok(response[start..start + end].to_string())
}

#[test]
fn ordinary_and_restricted_credentials_over_http() -> TestResult {
    let fixture = Fixture::new("credentials", false)?;
    let before = fingerprint(&fixture.input)?;
    let server = Server::start(&mut fixture.command(&fixture.state, &[]))?;
    let owner = server.sign_in(&server.pairing)?;
    assert!(server.session(&owner)?.contains("\"access:write\""));

    // The startup credential works once.
    let again = server.post(
        "/api/auth/browser-session",
        None,
        &format!(r#"{{"credential":"{}"}}"#, server.pairing),
    )?;
    assert!(again.starts_with("HTTP/1.1 401"), "{again}");

    let minted = server.post(
        "/api/auth/pairing-token",
        Some(&owner),
        r#"{"scopes":["orchestration:read"],"label":"read only"}"#,
    )?;
    let restricted = server.sign_in(&field(&minted, "credential")?)?;
    let session = server.session(&restricted)?;
    assert!(session.contains("\"orchestration:read\""), "{session}");
    assert!(!session.contains("access:write"), "{session}");
    let denied = server.post(
        "/api/auth/pairing-token",
        Some(&restricted),
        r#"{"label":"not allowed"}"#,
    )?;
    assert!(denied.starts_with("HTTP/1.1 403"), "{denied}");

    // Restricted pairing forms this server does not enforce stay refused.
    for body in [
        r#"{"purpose":"peer"}"#,
        r#"{"access":{"level":"read-only"}}"#,
    ] {
        let refused = server.post("/api/auth/pairing-token", Some(&owner), body)?;
        assert!(refused.starts_with("HTTP/1.1 4"), "{refused}");
        assert!(!refused.contains("\"credential\""), "{refused}");
    }

    let credential = server.pairing.clone();
    let log = server.stop()?;
    assert!(log.contains("Listening on http://127.0.0.1"), "{log}");
    assert!(!log.contains(&credential), "{log}");
    assert_eq!(fingerprint(&fixture.input)?, before);
    fixture.remove();
    Ok(())
}

#[test]
fn the_input_keys_are_never_used_whatever_their_layout() -> TestResult {
    let fixture = Fixture::new("input-keys", false)?;
    let secrets = fixture.input.join("secrets");
    fs::write(secrets.join("server-signing-key.bin"), b"short")?;
    fs::hard_link(
        secrets.join("server-signing-key.bin"),
        secrets.join("asset-access-signing-key.bin"),
    )?;
    let before = fingerprint(&fixture.input)?;
    let server = Server::start(&mut fixture.command(&fixture.state, &[]))?;
    assert!(
        server
            .sign_in_and_read()?
            .contains("\"authenticated\":true")
    );
    drop(server);
    assert_eq!(fingerprint(&fixture.input)?, before);
    fixture.remove();
    Ok(())
}

#[test]
fn a_rejected_key_layout_in_the_state_root_stops_the_start_and_is_left_alone() -> TestResult {
    let fixture = Fixture::new("state-keys", false)?;
    let before = fingerprint(&fixture.input)?;
    for name in ["server-signing-key.bin", "asset-access-signing-key.bin"] {
        for case in ["second name", "shared", "short"] {
            let state = fixture.root.join(format!("{name}-{case}"));
            drop(Server::start(&mut fixture.command(&state, &[]))?);
            let key = state.join("secrets").join(name);
            match case {
                "second name" => fs::hard_link(&key, fixture.root.join(format!("{name}.other")))?,
                "shared" => {
                    let granted = Command::new(ICACLS)
                        .arg(&key)
                        .args(["/grant", "*S-1-5-32-545:R"])
                        .output()?;
                    assert!(granted.status.success(), "could not set up the test ACL");
                }
                // Keeps the permissions of the file and changes its length.
                _ => fs::OpenOptions::new().write(true).open(&key)?.set_len(5)?,
            }
            let stored = fingerprint(&state.join("secrets"))?;
            let database = fs::read(state.join("rust-auth.sqlite"))?;
            assert_refused(&mut fixture.command(&state, &[]))?;
            assert_eq!(
                fingerprint(&state.join("secrets"))?,
                stored,
                "{name} {case}"
            );
            assert_eq!(
                fs::read(state.join("rust-auth.sqlite"))?,
                database,
                "{name} {case}"
            );
        }
    }
    assert_eq!(fingerprint(&fixture.input)?, before);
    fixture.remove();
    Ok(())
}
