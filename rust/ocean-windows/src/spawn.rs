//! Starting a program that is a member of its job from the moment it exists.
//!
//! `std` can only start a process and put it in a job afterwards. A host killed
//! between the two leaves a program outside every job: one started suspended
//! then stays suspended for good. Windows can name the job in the call that
//! creates the process, which `std` offers only as an unstable feature, so the
//! call is made here. The command line and environment follow `std`'s rules.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::File,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Mutex,
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0},
    System::{
        Pipes::CreatePipe,
        SystemInformation::GetSystemDirectoryW,
        Threading::{
            CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
    },
};

use crate::{CREATE_NO_WINDOW, Job};

/// A started program. Dropping it leaves the program running; its job ends it.
pub struct Process {
    handle: OwnedHandle,
    id: u32,
}

impl Process {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The exit code of a program that has ended.
    pub fn try_wait(&self) -> io::Result<Option<i32>> {
        self.wait_for(0)
    }

    /// Blocks until the program ends.
    pub fn wait(&self) -> io::Result<i32> {
        self.wait_for(INFINITE)?
            .ok_or_else(|| io::Error::other("the wait ended early"))
    }

    fn wait_for(&self, milliseconds: u32) -> io::Result<Option<i32>> {
        // SAFETY: the process handle is open for as long as this value.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), milliseconds) } {
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: the same open handle and a place for the code.
                if unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(code as i32))
            }
            windows_sys::Win32::Foundation::WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Ends this program alone; its job ends what it started.
    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: the process handle is open.
        if unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A program and the ends of its three standard streams.
pub struct Piped {
    pub process: Process,
    pub input: File,
    pub output: File,
    pub errors: File,
}

/// Starts `program` in `job`, without a window, with exactly `environment`.
/// `program` is a path; a name alone is not looked up.
pub fn spawn_in_job(
    job: &Job,
    program: &Path,
    args: &[String],
    environment: &BTreeMap<String, String>,
    cwd: Option<&Path>,
) -> io::Result<Piped> {
    let program = existing(program)?;
    let batch = program
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"));
    let (application, mut command_line) = if batch {
        (
            system_program("cmd.exe")?,
            batch_command_line(&program, args)?,
        )
    } else {
        let line = command_line(&program, args)?;
        (program, line)
    };
    command_line.push(0);
    let application = wide(application.as_os_str())?;
    let environment = environment_block(environment)?;
    let cwd = cwd.map(|cwd| wide(cwd.as_os_str())).transpose()?;

    // The child's ends are inheritable only while this lock is held, so two
    // programs started here never hold each other's pipes open.
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(|held| held.into_inner());
    let (child_input, input) = pipe(Inherit::Reader)?;
    let (output, child_output) = pipe(Inherit::Writer)?;
    let (errors, child_errors) = pipe(Inherit::Writer)?;

    let handles: [HANDLE; 3] = [
        child_input.as_raw_handle(),
        child_output.as_raw_handle(),
        child_errors.as_raw_handle(),
    ];
    let jobs: [HANDLE; 1] = [job.handle()];
    let mut attributes = Attributes::new(2)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST as usize, &jobs)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, &handles)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.list();
    let mut created = PROCESS_INFORMATION::default();
    // SAFETY: every string is nul-terminated and outlives the call, the command
    // line is writable as the call requires, and the attribute list names
    // handles and a job that stay open.
    let started = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |cwd| cwd.as_ptr()),
            std::ptr::from_ref(&startup).cast(),
            &mut created,
        )
    };
    if started == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returned two handles that this function now owns.
    let (handle, _thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(created.hProcess),
            OwnedHandle::from_raw_handle(created.hThread),
        )
    };
    Ok(Piped {
        process: Process {
            handle,
            id: created.dwProcessId,
        },
        input: File::from(input),
        output: File::from(output),
        errors: File::from(errors),
    })
}

/// The file to start: as named, or with `.exe` added as `std` does.
fn existing(program: &Path) -> io::Result<PathBuf> {
    let has_folder = program.components().count() > 1;
    if has_folder && program.is_file() {
        return Ok(program.to_path_buf());
    }
    if has_folder && program.extension().is_none() {
        let with = program.with_extension("exe");
        if with.is_file() {
            return Ok(with);
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "program not found"))
}

enum Inherit {
    Reader,
    Writer,
}

/// A pipe as (reading end, writing end), with the child's end inheritable.
fn pipe(child: Inherit) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut reader, mut writer) = (null_mut(), null_mut());
    // SAFETY: two places for the handles; null attributes make neither inheritable.
    if unsafe { CreatePipe(&mut reader, &mut writer, null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returned two handles that this function now owns.
    let ends = unsafe {
        (
            OwnedHandle::from_raw_handle(reader),
            OwnedHandle::from_raw_handle(writer),
        )
    };
    let theirs = match child {
        Inherit::Reader => ends.0.as_raw_handle(),
        Inherit::Writer => ends.1.as_raw_handle(),
    };
    // SAFETY: the handle is open.
    if unsafe { SetHandleInformation(theirs, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ends)
}

/// The list of extra things `CreateProcessW` is told.
struct Attributes(Vec<usize>);

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: a null list asks only for the size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        // Words, so the list is aligned.
        let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: the buffer is at least the size the call asked for.
        if unsafe {
            InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), count, 0, &mut size)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(list))
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    /// `value` must outlive the list: the list keeps a pointer to it.
    fn set(&mut self, attribute: usize, value: &[HANDLE]) -> io::Result<()> {
        // SAFETY: the list was initialised, and value holds size bytes.
        if unsafe {
            UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute,
                value.as_ptr().cast(),
                size_of_val(value),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list was initialised by `new`.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

fn no_nul(text: &OsStr) -> io::Result<()> {
    if text.encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "nul byte found in provided data",
        ));
    }
    Ok(())
}

fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    no_nul(text)?;
    Ok(text.encode_wide().chain([0]).collect())
}

const BACKSLASH: u16 = b'\\' as u16;
const QUOTE: u16 = b'"' as u16;

/// One argument as the C runtime reads it back.
fn push_argument(line: &mut Vec<u16>, argument: &str) -> io::Result<()> {
    no_nul(argument.as_ref())?;
    let quote = argument.is_empty() || argument.contains([' ', '\t']);
    if quote {
        line.push(QUOTE);
    }
    let mut backslashes = 0;
    for unit in argument.encode_utf16() {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if quote {
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
    Ok(())
}

fn command_line(program: &Path, args: &[String]) -> io::Result<Vec<u16>> {
    no_nul(program.as_os_str())?;
    let mut line = vec![QUOTE];
    line.extend(program.as_os_str().encode_wide());
    line.push(QUOTE);
    for argument in args {
        line.push(u16::from(b' '));
        push_argument(&mut line, argument)?;
    }
    Ok(line)
}

/// The command line that runs a batch file, escaped for `cmd.exe` so that no
/// argument is read as a command or a variable.
fn batch_command_line(script: &Path, args: &[String]) -> io::Result<Vec<u16>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch file arguments are invalid",
        )
    };
    let script: Vec<u16> = script.as_os_str().encode_wide().collect();
    if script.contains(&0) || script.contains(&QUOTE) || script.last() == Some(&BACKSLASH) {
        return Err(invalid());
    }
    let mut line: Vec<u16> = "cmd.exe /e:ON /v:OFF /d /c \"".encode_utf16().collect();
    line.push(QUOTE);
    for unit in script {
        if unit == u16::from(b'%') {
            line.extend("%%cd:~,".encode_utf16());
        }
        line.push(unit);
    }
    line.push(QUOTE);
    for argument in args {
        if argument.contains(['\0', '\r', '\n']) {
            return Err(invalid());
        }
        line.push(u16::from(b' '));
        let plain = |c: char| {
            !c.is_control()
                && (!c.is_ascii() || c.is_ascii_alphanumeric() || r"#$*+-./:?@\_".contains(c))
        };
        let quote = argument.is_empty() || argument.ends_with('\\') || !argument.chars().all(plain);
        if quote {
            line.push(QUOTE);
        }
        let mut backslashes = 0;
        for unit in argument.encode_utf16() {
            if unit == BACKSLASH {
                backslashes += 1;
            } else {
                if unit == QUOTE {
                    line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                    line.push(QUOTE);
                } else if unit == u16::from(b'%') {
                    // An empty substring of %cd% keeps the next `%` from naming a variable.
                    line.extend("%%cd:~,".encode_utf16());
                }
                backslashes = 0;
            }
            line.push(unit);
        }
        if quote {
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
            line.push(QUOTE);
        }
    }
    line.push(QUOTE);
    Ok(line)
}

/// `name=value` entries, one for each name whatever its case, in name order.
/// As `std` does, a name written twice keeps its first spelling and last value.
fn environment_block(environment: &BTreeMap<String, String>) -> io::Result<Vec<u16>> {
    let mut entries = BTreeMap::new();
    for (name, value) in environment {
        entries
            .entry(name.to_uppercase())
            .and_modify(|entry: &mut (&String, &String)| entry.1 = value)
            .or_insert((name, value));
    }
    let mut block = Vec::new();
    for (name, value) in entries.into_values() {
        no_nul(name.as_ref())?;
        no_nul(value.as_ref())?;
        block.extend(name.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(value.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn system_program(name: &str) -> io::Result<PathBuf> {
    let mut folder = [0u16; 260];
    // SAFETY: the buffer and its length.
    let length = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), folder.len() as u32) };
    if length == 0 || length as usize >= folder.len() {
        return Err(io::Error::last_os_error());
    }
    use std::os::windows::ffi::OsStringExt;
    let folder = std::ffi::OsString::from_wide(&folder[..length as usize]);
    Ok(PathBuf::from(folder).join(name))
}
