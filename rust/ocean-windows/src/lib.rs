#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(windows)]
mod windows {
    use std::{
        ffi::{OsStr, OsString, c_void},
        fs::File,
        io,
        mem::size_of,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Path, PathBuf},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            ACE_HEADER, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                ConvertStringSidToSidW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            CheckTokenMembership, DACL_SECURITY_INFORMATION, GetAce, GetAclInformation,
            GetSecurityDescriptorControl, GetTokenInformation, INHERITED_ACE,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
            SECURITY_ATTRIBUTES, SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FILE_STANDARD_INFO, FileBasicInfo, FileStandardInfo, GetDriveTypeW,
            GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
            MOVEFILE_WRITE_THROUGH, MoveFileExW,
        },
        System::{
            Console::SetConsoleCtrlHandler,
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    /// The bytes a file takes on its volume, and how many names it has.
    pub fn file_usage(file: &File) -> io::Result<(u64, u32)> {
        // SAFETY: a plain structure of integers, valid as all zeroes.
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open, and the buffer is exactly the structure
        // this information class writes.
        let read = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&raw mut info).cast::<c_void>(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((info.AllocationSize.max(0) as u64, info.NumberOfLinks))
    }

    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: This pointer was allocated by a Windows LocalAlloc-compatible API.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    /// A NUL-terminated copy. An embedded NUL would make Windows act on a
    /// shorter name than the caller checked, so it is refused.
    fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
        let mut units: Vec<u16> = s.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path or name contains a NUL",
            ));
        }
        units.push(0);
        Ok(units)
    }
    fn sid_string(sid: *mut c_void) -> io::Result<String> {
        let mut p = null_mut();
        // SAFETY: sid is supplied by Windows and p receives an allocated string.
        if unsafe { ConvertSidToStringSidW(sid, &mut p) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let owner = Local(p.cast());
        let mut len = 0;
        // SAFETY: Windows returns a NUL-terminated string that stays alive in owner.
        unsafe {
            while *p.add(len) != 0 {
                len += 1;
            }
        }
        // SAFETY: len was measured up to the terminator of the live allocation.
        let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
        drop(owner);
        Ok(value)
    }
    pub fn current_user_id() -> io::Result<String> {
        let mut token = null_mut();
        // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: token is an output pointer and the pseudo-handle is valid.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken returned a uniquely owned token handle.
        let token = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(token) };
        let mut size = 0;
        // SAFETY: The null buffer queries the necessary size, as documented.
        unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        }
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        if (size as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::other("short token user information"));
        }
        let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        // SAFETY: data is aligned and has at least size bytes for TOKEN_USER.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                data.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetTokenInformation initialized a TOKEN_USER at this aligned address.
        let sid = unsafe { (*(data.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        sid_string(sid)
    }
    fn descriptor() -> io::Result<Local> {
        let user = current_user_id()?;
        let sddl = wide(OsStr::new(&format!(
            "O:{user}D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        )))?;
        let mut value = null_mut();
        // SAFETY: sddl is NUL-terminated and value receives a Windows-allocated descriptor.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut value,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Local(value))
    }
    fn attributes(descriptor: &Local) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        }
    }
    pub fn create_protected_directory(path: &Path) -> io::Result<()> {
        let descriptor = descriptor()?;
        let attrs = attributes(&descriptor);
        let path = wide(path.as_os_str())?;
        // SAFETY: path and attrs remain valid for this call.
        if unsafe { CreateDirectoryW(path.as_ptr(), &attrs) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    /// Sets the same access list on something that exists: this user, the
    /// system and administrators, not inherited. Only `path` itself changes,
    /// not what is inside it.
    pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
        let descriptor = descriptor()?;
        let path = wide(path.as_os_str())?;
        // SAFETY: path and descriptor stay live for the call, and only the
        // access list is read from the descriptor.
        if unsafe {
            SetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor.0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn create_protected_file(path: &Path) -> io::Result<File> {
        let descriptor = descriptor()?;
        let attrs = attributes(&descriptor);
        let path = wide(path.as_os_str())?;
        // SAFETY: path and attrs remain valid; CREATE_NEW creates a distinct owned handle.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attrs,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a unique handle owned by the caller.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
    /// Renames in one step and never replaces an existing name, so the file is
    /// never reachable by two names at once.
    pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        let from = wide(from.as_os_str())?;
        let to = wide(to.as_os_str())?;
        // SAFETY: both names are NUL-terminated and live for the call.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    fn admin_member() -> io::Result<bool> {
        let mut sid = null_mut();
        let string = wide(OsStr::new("S-1-5-32-544"))?;
        // SAFETY: string is terminated and sid receives a LocalAlloc allocation.
        if unsafe { ConvertStringSidToSidW(string.as_ptr(), &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = Local(sid);
        let mut member = 0;
        // SAFETY: null selects the current effective token and sid remains live.
        if unsafe { CheckTokenMembership(null_mut(), sid.0, &mut member) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(member != 0)
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Required {
        /// Only the owner is checked.
        Owner,
        /// Every entry names this user, the system or the administrators.
        Trustees,
        /// As `Trustees`, with the list set on the object and not inherited.
        Protected,
    }

    /// Checks the owner and, with `require_protected`, a protected access list
    /// that names only this user, the system and local administrators.
    pub fn validate_acl(file: &File, require_protected: bool) -> io::Result<()> {
        check_acl(
            file,
            if require_protected {
                Required::Protected
            } else {
                Required::Owner
            },
        )
    }

    /// Like `validate_acl`, for files that inherit from a protected folder,
    /// such as the ones SQLite creates beside a database.
    pub fn validate_private_acl(file: &File) -> io::Result<()> {
        check_acl(file, Required::Trustees)
    }

    /// The bytes of one allow entry hold its header, mask and a whole SID.
    /// Returns the SID, so nothing outside the entry is ever read.
    fn allowed_ace_sid(ace: &[u8]) -> Option<&[u8]> {
        const HEADER_AND_MASK: usize = 8;
        const SID_PREFIX: usize = 8;
        const MAX_SUB_AUTHORITIES: usize = 15;
        let size = usize::from(u16::from_le_bytes([*ace.get(2)?, *ace.get(3)?]));
        if size != ace.len() {
            return None;
        }
        let sid = ace.get(HEADER_AND_MASK..)?;
        let count = usize::from(*sid.get(1)?);
        if count > MAX_SUB_AUTHORITIES {
            return None;
        }
        sid.get(..SID_PREFIX + 4 * count)
    }

    fn check_acl(file: &File, required: Required) -> io::Result<()> {
        let mut owner = null_mut();
        let mut dacl = null_mut();
        let mut desc = null_mut();
        // SAFETY: all output pointers are valid and file is an open file handle.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut desc,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor = Local(desc);
        if owner.is_null() {
            return Err(io::Error::other("missing owner"));
        }
        let user = current_user_id()?;
        let owner = sid_string(owner)?;
        if owner != user && !(owner == "S-1-5-32-544" && admin_member()?) {
            return Err(io::Error::other("invalid owner"));
        }
        if required == Required::Owner {
            return Ok(());
        }
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: descriptor remains live and output pointers are valid.
        if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if dacl.is_null() || (required == Required::Protected && control & SE_DACL_PROTECTED == 0) {
            return Err(io::Error::other("unprotected or null ACL"));
        }
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: dacl is owned by descriptor and info has the required size.
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if info.AceCount == 0 {
            return Err(io::Error::other("empty ACL"));
        }
        let acl_end = (dacl as usize).saturating_add(info.AclBytesInUse as usize);
        for index in 0..info.AceCount {
            let mut ace: *mut c_void = null_mut();
            // SAFETY: index is within the reported ACL size and ace is an output pointer.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let room = acl_end.saturating_sub(ace as usize);
            if ace.is_null() || (ace as usize) < dacl as usize || room < size_of::<ACE_HEADER>() {
                return Err(io::Error::other("invalid ACE"));
            }
            // SAFETY: the header lies inside the bytes the live ACL reports in use.
            let header = unsafe { std::ptr::read_unaligned(ace.cast::<ACE_HEADER>()) };
            let size = usize::from(header.AceSize);
            if size < size_of::<ACE_HEADER>() || size > room {
                return Err(io::Error::other("invalid ACE size"));
            }
            if header.AceType != 0
                || (required == Required::Protected
                    && u32::from(header.AceFlags) & INHERITED_ACE != 0)
            {
                return Err(io::Error::other("unsupported or inherited ACE"));
            }
            // SAFETY: size bytes from ace were just shown to lie inside the live ACL.
            let bytes = unsafe { std::slice::from_raw_parts(ace.cast::<u8>(), size) };
            let sid = allowed_ace_sid(bytes).ok_or_else(|| io::Error::other("invalid ACE size"))?;
            // A copy of the validated SID, aligned for the conversion call.
            let mut aligned = vec![0u32; sid.len().div_ceil(4)];
            for (word, chunk) in aligned.iter_mut().zip(sid.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*chunk);
            }
            let sid = sid_string(aligned.as_mut_ptr().cast())?;
            if sid != user && sid != "S-1-5-32-544" && sid != "S-1-5-18" {
                return Err(io::Error::other("untrusted ACL entry"));
            }
        }
        Ok(())
    }
    pub fn set_environment_variable(name: &str, value: &str) {
        // SAFETY: Windows reads and changes the process environment through
        // thread-safe system calls, so no reader can see a freed block.
        unsafe { std::env::set_var(name, value) }
    }
    /// Whether this process ignores Ctrl+C. Child processes inherit the choice,
    /// and a launcher that starts a new process group turns it on for everything
    /// below it, so shells would never be interrupted.
    pub fn set_ctrl_c_ignored(ignored: bool) -> io::Result<()> {
        // SAFETY: a null handler with a flag only changes this process's attribute.
        if unsafe { SetConsoleCtrlHandler(None, i32::from(ignored)) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    /// A child and every process it starts from now on, so they can be ended
    /// together. Dropping the group ends nothing.
    pub struct ProcessGroup(OwnedHandle);
    impl ProcessGroup {
        pub fn containing(child: &std::process::Child) -> io::Result<Self> {
            // SAFETY: both pointers are optional; a new unnamed job is returned.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the call returned a handle that this value now owns.
            let job = unsafe { OwnedHandle::from_raw_handle(job) };
            // SAFETY: both handles are open for the duration of the call.
            if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(job))
        }
        pub fn terminate(&self) -> io::Result<()> {
            // SAFETY: the job handle is open for as long as self lives.
            if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
    pub struct Process {
        pub id: u32,
        pub parent_id: u32,
        /// The executable's file name.
        pub name: String,
    }
    /// Every running process, as one snapshot.
    pub fn processes() -> io::Result<Vec<Process>> {
        // SAFETY: a process snapshot takes no pointers from the caller.
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call returned a handle that this function now owns.
        let handle = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = Vec::new();
        // SAFETY: the snapshot is open and entry carries its own size.
        let mut more = unsafe { Process32FirstW(handle.as_raw_handle(), &mut entry) };
        while more != 0 {
            let length = entry
                .szExeFile
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(entry.szExeFile.len());
            found.push(Process {
                id: entry.th32ProcessID,
                parent_id: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..length]),
            });
            // SAFETY: the same open snapshot and sized entry.
            more = unsafe { Process32NextW(handle.as_raw_handle(), &mut entry) };
        }
        Ok(found)
    }
    pub fn is_local_drive(root: &Path) -> bool {
        let Ok(root) = wide(root.as_os_str()) else {
            return false;
        };
        // SAFETY: root is NUL-terminated and remains live during the call.
        matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 6)
    }
    pub fn is_ntfs(file: &File) -> io::Result<bool> {
        let mut name = [0u16; 64];
        // SAFETY: file is open and name is a writable buffer; other outputs are optional.
        if unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let end = name
            .iter()
            .position(|value| *value == 0)
            .ok_or_else(|| io::Error::other("invalid filesystem name"))?;
        Ok(String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("NTFS"))
    }
    /// When the file's contents or metadata last changed, in Windows time units.
    /// The standard library does not give it, and Node's file revisions use it.
    /// This machine's name as Node's `os.hostname()` gives it.
    pub fn host_name() -> io::Result<String> {
        use windows_sys::Win32::System::SystemInformation::{
            ComputerNamePhysicalDnsHostname, GetComputerNameExW,
        };
        let mut name = [0u16; 256];
        let mut length = 256u32;
        // SAFETY: `length` is the buffer's size in characters, and the call writes
        // no more than that.
        let done = unsafe {
            GetComputerNameExW(
                ComputerNamePhysicalDnsHostname,
                name.as_mut_ptr(),
                &mut length,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = name.get(..length as usize).unwrap_or(&[]);
        Ok(String::from_utf16_lossy(written))
    }

    pub fn change_time(file: &File) -> io::Result<i64> {
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: file is open and info is a writable buffer of the size passed.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ChangeTime)
    }
    pub fn volume_supports_acls(file: &File) -> io::Result<bool> {
        let mut flags = 0;
        // SAFETY: file is open and flags points to writable storage; optional buffers are null.
        if unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(flags & 8 != 0)
    }
    pub fn final_path(file: &File) -> io::Result<PathBuf> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: file is open and buf supplies the specified writable capacity.
            let size = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    0,
                )
            } as usize;
            if size == 0 {
                return Err(io::Error::last_os_error());
            }
            if size < buf.len() {
                return Ok(PathBuf::from(OsString::from_wide(&buf[..size])));
            }
            buf.resize(size + 1, 0);
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{fs, os::windows::fs::OpenOptionsExt, ptr::null};
        use windows_sys::Win32::Security::{
            ACL, Authorization::SetSecurityInfo, GetSecurityDescriptorDacl,
            PROTECTED_DACL_SECURITY_INFORMATION,
        };

        fn restrict_acl(file: &File) -> io::Result<()> {
            let descriptor = descriptor()?;
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl: *mut ACL = null_mut();
            // SAFETY: descriptor is live and the output pointers are valid.
            if unsafe {
                GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if present == 0 || dacl.is_null() {
                return Err(io::Error::other("missing protective ACL"));
            }
            // SAFETY: the live descriptor owns dacl and the file handle remains open.
            let status = unsafe {
                SetSecurityInfo(
                    file.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    dacl,
                    null(),
                )
            };
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            Ok(())
        }

        #[test]
        fn a_name_with_an_embedded_nul_is_refused_before_anything_is_created() -> io::Result<()> {
            let dir = std::env::temp_dir().join(format!("ocean-nul-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            let mut name = dir.join("shorter").into_os_string();
            name.push("\0tail");
            let name = PathBuf::from(name);
            let refused = |result: io::Result<()>| matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidInput);
            assert!(refused(create_protected_file(&name).map(drop)));
            assert!(refused(create_protected_directory(&name)));
            fs::write(dir.join("source"), b"x")?;
            assert!(refused(rename_no_replace(&dir.join("source"), &name)));
            assert!(!is_local_drive(&name));
            assert_eq!(fs::read_dir(&dir)?.count(), 1);
            fs::remove_dir_all(dir)?;
            Ok(())
        }

        #[test]
        fn an_access_entry_is_read_only_within_its_own_size() {
            // Header, mask, then the SID S-1-5-18.
            let valid = [0, 0, 20, 0, 1, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
            assert_eq!(allowed_ace_sid(&valid), Some(&valid[8..]));
            let mut too_many = valid;
            too_many[9] = 2;
            assert_eq!(allowed_ace_sid(&too_many), None);
            let mut huge = valid;
            huge[9] = 200;
            assert_eq!(allowed_ace_sid(&huge), None);
            let mut wrong_size = valid;
            wrong_size[2] = 8;
            assert_eq!(allowed_ace_sid(&wrong_size), None);
            assert_eq!(allowed_ace_sid(&[0, 0, 8, 0, 1, 0, 0, 0]), None);
            assert_eq!(allowed_ace_sid(&[0, 0]), None);
        }

        #[test]
        fn rename_never_replaces_a_name_that_exists() -> io::Result<()> {
            let dir = std::env::temp_dir().join(format!("ocean-rename-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("first"), b"first")?;
            fs::write(dir.join("second"), b"second")?;
            let error = rename_no_replace(&dir.join("second"), &dir.join("first"));
            assert_eq!(
                error.map_err(|error| error.kind()),
                Err(io::ErrorKind::AlreadyExists)
            );
            assert_eq!(fs::read(dir.join("first"))?, b"first");
            rename_no_replace(&dir.join("second"), &dir.join("third"))?;
            assert_eq!(fs::read(dir.join("third"))?, b"second");
            fs::remove_dir_all(dir)?;
            Ok(())
        }

        #[test]
        fn rejects_null_inherited_and_other_user_acls() -> io::Result<()> {
            let dir = std::env::temp_dir().join(format!("ocean-acl-check-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            let path = dir.join("acl-test");
            let file = create_protected_file(&path)?;
            assert!(volume_supports_acls(&file)?);
            validate_acl(&file, true)?;
            drop(file);
            let file = fs::OpenOptions::new()
                .read(true)
                .access_mode(0x8000_0000 | 0x0004_0000)
                .open(&path)?;
            // SAFETY: file is open with WRITE_DAC; a null ACL deliberately creates the test condition.
            let status = unsafe {
                SetSecurityInfo(
                    file.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    null(),
                    null(),
                )
            };
            assert_eq!(status, 0);
            assert!(validate_acl(&file, true).is_err());
            restrict_acl(&file)?;
            drop(file);
            let output = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
                .arg(&path)
                .args(["/inheritance:e"])
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let inherited = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", "if (-not ((Get-Acl -LiteralPath $env:OCEAN_ACL_CHECK_PATH).Access | Where-Object IsInherited)) { exit 1 }"])
                .env_remove("PSModulePath")
                .env("OCEAN_ACL_CHECK_PATH", &path)
                .output()?;
            assert!(
                inherited.status.success(),
                "failed to create inherited ACE: {}",
                String::from_utf8_lossy(&inherited.stderr)
            );
            let file = File::open(&path)?;
            assert!(validate_acl(&file, true).is_err());
            drop(file);
            let file = fs::OpenOptions::new()
                .read(true)
                .access_mode(0x8000_0000 | 0x0004_0000)
                .open(&path)?;
            restrict_acl(&file)?;
            drop(file);
            let output = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
                .arg(&path)
                .args(["/grant", "*S-1-5-32-545:R"])
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(validate_acl(&File::open(&path)?, true).is_err());
            let file = fs::OpenOptions::new()
                .read(true)
                .access_mode(0x8000_0000 | 0x0004_0000)
                .open(&path)?;
            restrict_acl(&file)?;
            drop(file);
            let user = current_user_id()?;
            let (domain, _) = user
                .rsplit_once('-')
                .ok_or_else(|| io::Error::other("invalid user SID"))?;
            let guest = format!("*{domain}-501:R");
            let output = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
                .arg(&path)
                .args(["/grant", &guest])
                .output()?;
            assert!(
                output.status.success(),
                "failed to add Guest SID: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(validate_acl(&File::open(&path)?, true).is_err());
            fs::remove_dir_all(dir)?;
            Ok(())
        }
    }
}
#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
mod inherited;
#[cfg(windows)]
pub use inherited::inherited_file;
#[cfg(windows)]
mod junction;
#[cfg(windows)]
pub use junction::{create_junction, is_reparse_point};
#[cfg(windows)]
mod network;
#[cfg(windows)]
pub use network::{Adapter, adapters};
#[cfg(windows)]
mod host_resources;
#[cfg(windows)]
pub use host_resources::{
    HostDisk, HostMemory, HostTimes, fixed_drives, memory_status, system_times,
};
#[cfg(windows)]
mod tcp;
#[cfg(windows)]
pub use tcp::{Listener, local_listeners};
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod spawn;
#[cfg(windows)]
pub use process::{CREATE_NO_WINDOW, CREATE_SUSPENDED, Job, resume_process, terminate_if_started};
#[cfg(windows)]
pub use spawn::{Piped, Process, Streams, spawn_command_in_job, spawn_in_job};
