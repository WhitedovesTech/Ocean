//! Running a part of the Node server as a helper of this one, while that part is
//! not ported. It talks over its standard input and output, so it opens no port,
//! and it can never outlive this server: closing the input ends it, and on
//! Windows it also sits in a job object that ends with this process.

use std::{
    io,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
};

/// Where the Node server is, named by whoever starts this server. The same two
/// values serve every helper.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub node: String,
    /// The Node server's entry file.
    pub server: String,
}

impl Runtime {
    pub fn from_env() -> Option<Self> {
        let server = std::env::var("OCEAN_SPEECH_WORKER")
            .ok()
            .filter(|path| !path.is_empty())?;
        let node = std::env::var("OCEAN_SPEECH_NODE")
            .ok()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "node".to_string());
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
    pub stderr: Option<ChildStderr>,
    pub fence: Fence,
}

/// Starts `command` inside its own fence, with piped input and output.
pub fn start(mut command: Command, keep_stderr: bool) -> io::Result<Helper> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if keep_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    #[cfg(windows)]
    let job = ocean_windows::Job::new()?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Suspended until it is in the job, so nothing it starts can escape.
        command.creation_flags(ocean_windows::CREATE_SUSPENDED | ocean_windows::CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    #[cfg(windows)]
    if let Err(error) = job
        .assign(child.id())
        .and_then(|()| ocean_windows::resume_process(child.id()))
    {
        let _ = child.kill();
        return Err(error);
    }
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
        fence: Fence {
            #[cfg(windows)]
            job,
        },
    })
}
