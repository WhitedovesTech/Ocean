//! Running a part of the Node server as a helper of this one, while that part is
//! not ported. It talks over its standard input and output, so it opens no port,
//! and it can never outlive this server: closing the input ends it, and on
//! Windows it also sits in a job object that ends with this process.

#[cfg(not(windows))]
use std::process::Stdio;
use std::{
    io,
    process::{ChildStdin, ChildStdout, Command},
};

/// Where the Node server is, named by whoever starts this server. The same two
/// values serve every helper.
/// Said at start when [`installed`] finds nothing.
pub const NOT_FOUND: &str = "Speech on this computer and device tools are off: Ocean's Node server bundle was not found. Set OCEAN_SPEECH_WORKER to apps/server/dist/bin.mjs and OCEAN_SPEECH_NODE to node.";

/// The Node that runs the helpers, and the Node server's entry file: what the
/// desktop app names, else the bundle of the checkout this server was built in,
/// so a server started by hand finds them too.
pub fn installed() -> Option<(String, String)> {
    let named = |name: &str| std::env::var(name).ok().filter(|path| !path.is_empty());
    let server = named("OCEAN_SPEECH_WORKER").or_else(|| {
        let executable = std::env::current_exe().ok()?;
        executable
            .ancestors()
            .map(|folder| folder.join("apps/server/dist/bin.mjs"))
            .find(|bundle| bundle.is_file())
            .map(|bundle| bundle.to_string_lossy().into_owned())
    })?;
    let node = named("OCEAN_SPEECH_NODE").unwrap_or_else(|| "node".to_string());
    Some((node, server))
}

#[derive(Debug, Clone)]
pub struct Runtime {
    pub node: String,
    /// The Node server's entry file.
    pub server: String,
}

impl Runtime {
    pub fn from_env() -> Option<Self> {
        let (node, server) = installed()?;
        Some(Self { node, server })
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.node);
        // The desktop app's own executable acts as Node with this set.
        command.env("ELECTRON_RUN_AS_NODE", "1");
        command
    }
}

/// Keeps a helper and everything it starts together. Dropping it ends whatever
/// is still running in it.
pub struct Fence {
    #[cfg(windows)]
    job: ocean_windows::Job,
}

impl Fence {
    pub fn terminate(&self) {
        #[cfg(windows)]
        let _ = self.job.terminate();
    }

    /// Whether anything in it is still running; unknown elsewhere than Windows.
    pub fn busy(&self) -> bool {
        #[cfg(windows)]
        return self.job.active_processes().is_ok_and(|running| running > 0);
        #[cfg(not(windows))]
        false
    }
}

pub struct Helper {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: Option<Errors>,
    pub fence: Fence,
}

#[cfg(windows)]
pub type Child = ocean_windows::Process;
#[cfg(windows)]
pub type Errors = std::fs::File;
#[cfg(not(windows))]
pub type Child = std::process::Child;
#[cfg(not(windows))]
pub type Errors = std::process::ChildStderr;

/// Starts `command` inside its own fence, with piped input and output. The
/// pipes are for tokio's `from_std`: on Windows `std` cannot read them itself.
#[cfg(windows)]
pub fn start(command: Command, keep_stderr: bool) -> io::Result<Helper> {
    use std::os::windows::io::OwnedHandle;

    let job = ocean_windows::Job::new()?;
    let streams = ocean_windows::Streams {
        input: true,
        errors: keep_stderr,
    };
    let piped = ocean_windows::spawn_command_in_job(&job, &command, streams)?;
    let Some(input) = piped.input else {
        return Err(io::Error::other("the helper has no pipes"));
    };
    Ok(Helper {
        child: piped.process,
        stdin: ChildStdin::from(OwnedHandle::from(input)),
        stdout: ChildStdout::from(OwnedHandle::from(piped.output)),
        stderr: piped.errors,
        fence: Fence { job },
    })
}

#[cfg(not(windows))]
pub fn start(mut command: Command, keep_stderr: bool) -> io::Result<Helper> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if keep_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = command.spawn()?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return Err(io::Error::other("the helper has no pipes"));
    };
    let stderr = child.stderr.take();
    Ok(Helper {
        child,
        stdin,
        stdout,
        stderr,
        fence: Fence {},
    })
}
