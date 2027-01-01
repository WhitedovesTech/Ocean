//! A program started with its three pipes, inside what ends it and everything
//! it starts when this value is dropped or this process dies.

use std::{io, path::Path};

use tokio::io::{AsyncRead, AsyncWrite};

use super::env::Environment;

pub(super) type Input = Box<dyn AsyncWrite + Send + Sync + Unpin>;
pub(super) type Output = Box<dyn AsyncRead + Send + Sync + Unpin>;

pub(super) struct Started {
    pub child: Child,
    pub input: Input,
    pub output: Output,
    pub errors: Output,
}

#[cfg(windows)]
pub(super) use windows::{Child, start};

#[cfg(windows)]
mod windows {
    use std::sync::Arc;

    use super::{Environment, Path, Started, io};

    pub(crate) struct Child {
        process: Arc<ocean_windows::Process>,
        job: ocean_windows::Job,
    }

    /// Starts `program` with exactly `environment`, without a window. It is in
    /// its job from the moment it exists, so none is ever left behind.
    pub(crate) fn start(
        program: &Path,
        args: &[String],
        environment: &Environment,
        cwd: Option<&Path>,
    ) -> io::Result<Started> {
        let job = ocean_windows::Job::new()?;
        let all = ocean_windows::Streams {
            input: true,
            errors: true,
        };
        let piped = ocean_windows::spawn_in_job(&job, program, args, environment, cwd, all)?;
        let (Some(input), Some(errors)) = (piped.input, piped.errors) else {
            return Err(io::Error::other("its pipes are missing"));
        };
        let stream = |file| Box::new(tokio::fs::File::from_std(file));
        Ok(Started {
            child: Child {
                process: Arc::new(piped.process),
                job,
            },
            input: stream(input),
            output: stream(piped.output),
            errors: stream(errors),
        })
    }

    impl Child {
        pub(crate) fn id(&self) -> u32 {
            self.process.id()
        }

        /// Processes of the program and its children still running.
        pub(crate) fn running(&self) -> u32 {
            self.job.active_processes().unwrap_or(0)
        }

        pub(crate) fn exited(&self) -> bool {
            !matches!(self.process.try_wait(), Ok(None))
        }

        /// Waits for the program itself to exit and gives its exit code.
        pub(crate) async fn wait(&self) -> Option<i32> {
            if let Ok(Some(code)) = self.process.try_wait() {
                return Some(code);
            }
            let process = Arc::clone(&self.process);
            tokio::task::spawn_blocking(move || process.wait().ok())
                .await
                .ok()
                .flatten()
        }

        /// Ends the program and everything it started.
        pub(crate) fn kill(&self) {
            let _ = self.job.terminate();
            let _ = self.process.kill();
        }
    }
}

#[cfg(not(windows))]
pub(super) use other::{Child, start};

#[cfg(not(windows))]
mod other {
    use std::{process::Stdio, sync::Mutex};

    use super::{Environment, Path, Started, io};

    pub(crate) struct Child {
        id: u32,
        child: Mutex<tokio::process::Child>,
    }

    pub(crate) fn start(
        program: &Path,
        args: &[String],
        environment: &Environment,
        cwd: Option<&Path>,
    ) -> io::Result<Started> {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn()?;
        let missing = || io::Error::other("its pipes are missing");
        let id = child
            .id()
            .ok_or_else(|| io::Error::other("it exited at once"))?;
        let input = child.stdin.take().ok_or_else(missing)?;
        let output = child.stdout.take().ok_or_else(missing)?;
        let errors = child.stderr.take().ok_or_else(missing)?;
        Ok(Started {
            child: Child {
                id,
                child: Mutex::new(child),
            },
            input: Box::new(input),
            output: Box::new(output),
            errors: Box::new(errors),
        })
    }

    impl Child {
        pub(crate) fn id(&self) -> u32 {
            self.id
        }

        pub(crate) fn running(&self) -> u32 {
            0
        }

        fn status(&self) -> Option<std::process::ExitStatus> {
            self.child.lock().ok()?.try_wait().ok().flatten()
        }

        pub(crate) fn exited(&self) -> bool {
            self.status().is_some()
        }

        pub(crate) async fn wait(&self) -> Option<i32> {
            loop {
                if let Some(status) = self.status() {
                    return status.code();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        pub(crate) fn kill(&self) {
            if let Ok(mut child) = self.child.lock() {
                let _ = child.start_kill();
            }
        }
    }
}
