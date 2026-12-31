//! `spawn_in_job` against `std::process::Command`, which it has to behave as:
//! the arguments, environment and folder the program sees, also through a
//! `.cmd` file, where a wrongly escaped argument runs as a command.
//!
//! Runs without the test harness: this program is also the one started.
// A failed step should end the test where it happened.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    windows::main();
}

#[cfg(windows)]
mod windows {
    use std::{
        collections::BTreeMap,
        io::Read,
        path::{Path, PathBuf},
        process::Command,
    };

    use ocean_windows::{Job, Piped, Streams, spawn_command_in_job, spawn_in_job};

    const ALL: Streams = Streams {
        input: true,
        errors: true,
    };

    const CHILD: &str = "OCEAN_SPAWN_TEST_CHILD";

    pub fn main() {
        if std::env::var_os(CHILD).is_some() {
            return report();
        }
        let folder =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("spawn-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("a folder")).unwrap();
        let program = std::env::current_exe().unwrap();
        let shim = folder.join("a folder").join("shim & co.cmd");
        std::fs::write(&shim, "@echo off\r\n\"%SHIM_TARGET%\" %*\r\n").unwrap();

        let mut environment: BTreeMap<String, String> = [
            (CHILD, "1"),
            ("Mixed Case", "kept as written"),
            ("empty", ""),
            ("Path", "later name wins"),
            ("PATH", "earlier name"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        environment.insert(
            "SystemRoot".into(),
            std::env::var("SystemRoot").unwrap_or_default(),
        );
        environment.insert("SHIM_TARGET".into(), program.display().to_string());

        let mut args: Vec<String> = [
            "",
            "plain",
            "two words",
            "tab\tbetween",
            "quote\"inside",
            "back\\slash",
            "ends\\",
            "ends twice \\\\",
            "\\\"",
            "%PATH%",
            "100% %% done",
            "%cd%",
            "a&echo injected",
            "a|more",
            "<in>out",
            "^caret^",
            "(parens)",
            "!bang!",
            "semi;colon,comma=equals",
            "'single'",
            "*?#$+-./:@_",
            "ünïcode ✓",
        ]
        .map(String::from)
        .to_vec();

        let mut compared = 0;
        compared += same(&program, &args, &environment, &folder);
        compared += same(&shim, &args, &environment, &folder);
        args.push("two\nlines".into());
        compared += same(&program, &args, &environment, &folder);

        // Refused alike: a line break for a `.cmd` file, and a missing program.
        refused_alike(&shim, &args, &environment, &folder);
        refused_alike(&folder.join("absent.exe"), &[], &environment, &folder);

        // `.exe` is added to a path written without it.
        let without = program.with_extension("");
        compared += same(&without, &["x".into()], &environment, &folder);
        // A name alone is found on the program's PATH.
        let name = PathBuf::from(program.file_stem().unwrap());
        environment.insert(
            "Path".into(),
            program.parent().unwrap().display().to_string(),
        );
        environment.remove("PATH");
        compared += same(&name, &["y".into()], &environment, &folder);

        compared += same_command(&program, &folder);
        compared += same_command(&shim, &folder);
        discarded(&program, &environment);

        let _ = std::fs::remove_dir_all(&folder);
        println!("spawn: {compared} starts match std, 2 refusals match");
    }

    /// A `Command` that changes this process's environment, as the helpers'
    /// do, with no input.
    fn same_command(program: &Path, cwd: &Path) -> usize {
        let mut command = Command::new(program);
        command
            .args(["a b", "c\"d"])
            .env(CHILD, "1")
            .env("SHIM_TARGET", std::env::current_exe().unwrap())
            .env_remove("temp")
            .current_dir(cwd);
        let expected = command.output().unwrap();
        assert!(expected.status.success());
        let job = Job::new().unwrap();
        let none = Streams {
            input: false,
            errors: false,
        };
        let piped = spawn_command_in_job(&job, &command, none).unwrap();
        assert!(piped.input.is_none() && piped.errors.is_none());
        assert_eq!(read(piped), String::from_utf8(expected.stdout).unwrap());
        1
    }

    /// A program writing to a discarded stream must not fail for it.
    fn discarded(program: &Path, environment: &BTreeMap<String, String>) {
        let mut environment = environment.clone();
        environment.insert("OCEAN_SPAWN_TEST_NOISY".into(), "1".into());
        let job = Job::new().unwrap();
        let none = Streams {
            input: false,
            errors: false,
        };
        let piped = spawn_in_job(&job, program, &[] as &[&str], &environment, None, none).unwrap();
        assert_eq!(read(piped), "read 0 bytes, wrote a lot\n");
    }

    fn read(mut piped: Piped) -> String {
        drop(piped.input.take());
        let mut actual = String::new();
        piped.output.read_to_string(&mut actual).unwrap();
        assert_eq!(piped.process.wait().unwrap(), 0);
        actual
    }

    /// What the started program sees.
    fn report() {
        if std::env::var_os("OCEAN_SPAWN_TEST_NOISY").is_some() {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            for _ in 0..10_000 {
                eprintln!("a helper's library talks on");
            }
            println!("read {} bytes, wrote a lot", input.len());
            return;
        }
        for argument in std::env::args().skip(1) {
            println!("argument {argument:?}");
        }
        println!("folder {:?}", std::env::current_dir().unwrap());
        let mut environment: Vec<_> = std::env::vars()
            // `cmd.exe` adds these for itself, and names its drives' folders with `=`.
            .filter(|(name, _)| !["COMSPEC", "PATHEXT", "PROMPT"].contains(&name.as_str()))
            .filter(|(name, _)| !name.starts_with('='))
            .collect();
        environment.sort();
        for (name, value) in environment {
            println!("variable {name:?}={value:?}");
        }
    }

    fn same(
        program: &Path,
        args: &[String],
        environment: &BTreeMap<String, String>,
        cwd: &PathBuf,
    ) -> usize {
        let expected = Command::new(program)
            .args(args)
            .env_clear()
            .envs(environment)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            expected.status.success(),
            "std's start of {program:?} failed"
        );
        let expected = String::from_utf8(expected.stdout).unwrap();

        let job = Job::new().unwrap();
        let piped = spawn_in_job(&job, program, args, environment, Some(cwd), ALL).unwrap();
        assert!(
            job.active_processes().unwrap() >= 1 || piped.process.try_wait().unwrap().is_some(),
            "the program is not in its job"
        );
        let actual = read(piped);
        assert!(!expected.is_empty());
        assert_eq!(
            actual, expected,
            "{program:?} saw something else than with std"
        );
        1
    }

    fn refused_alike(
        program: &Path,
        args: &[String],
        environment: &BTreeMap<String, String>,
        cwd: &PathBuf,
    ) {
        let expected = Command::new(program)
            .args(args)
            .env_clear()
            .envs(environment)
            .current_dir(cwd)
            .spawn()
            .map(drop)
            .expect_err("std starts it");
        let job = Job::new().unwrap();
        let actual = spawn_in_job(&job, program, args, environment, Some(cwd), ALL)
            .map(drop)
            .expect_err("spawn_in_job starts it");
        assert_eq!(
            actual.kind(),
            expected.kind(),
            "{program:?}: {actual} / {expected}"
        );
    }
}
