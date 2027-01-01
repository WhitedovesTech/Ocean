//! The one folder this server writes to.
//!
//! Everything it creates (authentication database, environment id, keys,
//! replay markers and its own copy of the input database) lives in a private
//! root that is checked before the first write. The input folder is only ever
//! read as plain files: SQLite never opens anything in it, because even a
//! read-only connection creates write-ahead log files next to the database.

use std::{
    io,
    path::{Path, PathBuf},
};

pub const MARKER_NAME: &str = ".ocean-rust-copy-root";
const MARKER_TEMP_NAME: &str = ".ocean-rust-copy-root.tmp";
const MARKER_BODY: &[u8] = b"ocean-rust-copy-root-v1\n";
const AUTH_DATABASE_NAME: &str = "rust-auth.sqlite";
const DATABASE_NAME: &str = "statev2.sqlite";
const IMPORT_NAME: &str = "import.tmp.sqlite";
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
/// Copied beside the database so the copy behaves like the original. Secrets
/// are never copied: the private root gets its own keys.
const IMPORTED_FILES: [&str; 3] = ["settings.json", "keybindings.json", "environment-id"];
const MAX_IMPORTED_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Terminal history keeps eight megabytes; an appended file can reach twice that.
const MAX_IMPORTED_HISTORY_BYTES: u64 = 16 * 1024 * 1024;

fn refuse(message: &str) -> io::Error {
    io::Error::other(message.to_string())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(windows)]
mod platform {
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Read, Write},
        os::windows::fs::{MetadataExt, OpenOptionsExt},
        path::{Component, Path, PathBuf},
    };

    use super::*;
    use crate::{auth, ownership::OwnerLock, path_safety};

    const DIRECTORY: u32 = 0x0200_0000;
    const NO_FOLLOW: u32 = 0x0020_0000;
    const SHARE_READ: u32 = 0x0000_0001;
    const SHARE_READ_WRITE: u32 = 0x0000_0003;
    const SHARING_VIOLATION: i32 = 32;
    const REPARSE_POINT: u32 = 0x400;
    const DIRECTORY_ATTRIBUTE: u32 = 0x10;

    /// A checked private root. The open handles and the owner lock keep the
    /// folders from being renamed, replaced or shared while the server runs.
    pub struct PrivateRoot {
        path: PathBuf,
        _folder: File,
        _secrets: File,
        _auth_database: Option<File>,
        _owner: OwnerLock,
    }

    impl PrivateRoot {
        pub fn open(
            path: &Path,
            web_dir: &Path,
            input_database: Option<&Path>,
        ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            validate_location(path, web_dir, input_database)?;
            match ocean_windows::create_protected_directory(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            let folder = open_private_folder(path)?;
            let marker = path.join(MARKER_NAME);
            if !exists(&marker)? {
                refuse_unless_fresh(path)?;
            }
            let lock = path.join(crate::ownership::OWNER_LOCK_FILE_NAME);
            if exists(&lock)? {
                check_private_file(&lock)?;
            }
            // The first write. Everything after it happens under this lock.
            let owner = OwnerLock::acquire(path)?;
            remove_interrupted_writes(path)?;
            if exists(&marker)? {
                let mut file = check_private_file(&marker)?;
                let mut body = Vec::new();
                Read::by_ref(&mut file)
                    .take(MARKER_BODY.len() as u64 + 1)
                    .read_to_end(&mut body)?;
                if body != MARKER_BODY {
                    return Err(refuse("invalid private state marker").into());
                }
            } else {
                refuse_unless_fresh(path)?;
                publish(&path.join(MARKER_TEMP_NAME), &marker, MARKER_BODY)?;
            }
            let secrets_dir = path.join("secrets");
            match ocean_windows::create_protected_directory(&secrets_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            let secrets = open_private_folder(&secrets_dir)?;
            remove_interrupted_writes(&secrets_dir)?;
            for name in [AUTH_DATABASE_NAME, DATABASE_NAME] {
                let database = path.join(name);
                for file in SIDECARS
                    .iter()
                    .map(|suffix| with_suffix(&database, suffix))
                    .chain([database.clone()])
                {
                    if exists(&file)? {
                        check_private_file(&file)?;
                    }
                }
            }
            for name in IMPORTED_FILES {
                if exists(&path.join(name))? {
                    check_private_file(&path.join(name))?;
                }
            }
            Ok(Self {
                path: path.to_path_buf(),
                _folder: folder,
                _secrets: secrets,
                _auth_database: None,
                _owner: owner,
            })
        }

        /// Opens the data folder of a normal Ocean install: a new one, or one
        /// the Node server made and can go on using.
        ///
        /// Node leaves such a folder with whatever permissions Windows gave
        /// it. It is opened as it is when only this user, the system and
        /// administrators can reach it. When others can, their access is
        /// removed first, which is what Node's own owner-only mode means; the
        /// same checks must then pass. Nothing outside the folder is changed.
        pub fn open_ocean_folder(
            path: &Path,
            web_dir: Option<&Path>,
        ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            validate_ocean_location(path, web_dir)?;
            if !exists(path)? {
                match ocean_windows::create_protected_directory(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let linked = is_link(path)?;
            let folder = open_owned_folder(path)?;
            let lock = path.join(crate::ownership::OWNER_LOCK_FILE_NAME);
            if exists(&lock)? && (is_link(&lock)? || !lock.is_file()) {
                return Err(refuse("the ownership lock is not a plain file").into());
            }
            // Before the first change to anything, so a folder another server
            // uses is left alone.
            let owner = OwnerLock::acquire(path)?;
            if ocean_windows::validate_private_acl(&folder).is_err() {
                if linked {
                    return Err(refuse(
                        "other accounts can reach the data folder, and it is a link, so its \
                         permissions are not changed; give only your account access to it",
                    )
                    .into());
                }
                restrict_tree(path)?;
                ocean_windows::validate_private_acl(&folder)?;
                eprintln!(
                    "warning: other accounts could reach {}; only you, the system and \
                     administrators can now",
                    path.display()
                );
            }
            // Signing keys and stored secrets keep their own list, so a later
            // change to a parent folder does not open them.
            let secrets_dir = path.join("secrets");
            match ocean_windows::create_protected_directory(&secrets_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if is_link(&secrets_dir)? {
                        return Err(refuse("the secrets folder is a link").into());
                    }
                    restrict_tree(&secrets_dir)?;
                }
                Err(error) => return Err(error.into()),
            }
            let secrets = open_private_folder(&secrets_dir)?;
            for name in [
                DATABASE_NAME,
                "settings.json",
                "keybindings.json",
                "environment-id",
            ] {
                let file = path.join(name);
                for file in SIDECARS
                    .iter()
                    .map(|suffix| with_suffix(&file, suffix))
                    .chain([file.clone()])
                {
                    if exists(&file)? {
                        check_private_file(&file)?;
                    }
                }
            }
            Ok(Self {
                path: path.to_path_buf(),
                _folder: folder,
                _secrets: secrets,
                _auth_database: None,
                _owner: owner,
            })
        }

        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Creates the authentication database if needed and keeps it from
        /// being replaced while SQLite opens it by name.
        pub fn auth_database(&mut self) -> io::Result<PathBuf> {
            let database = self.path.join(AUTH_DATABASE_NAME);
            if !exists(&database)? {
                drop(ocean_windows::create_protected_file(&database)?);
            }
            self._auth_database = Some(check_private_file(&database)?);
            Ok(database)
        }

        /// The server's database, made as Node makes a new one if this root
        /// has none yet.
        pub fn database(&self) -> io::Result<PathBuf> {
            let database = self.path.join(DATABASE_NAME);
            if exists(&database)? {
                return Ok(database);
            }
            let temp = self.path.join(IMPORT_NAME);
            match fs::remove_file(&temp) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            drop(ocean_windows::create_protected_file(&temp)?);
            create_schema(&temp).map_err(io::Error::other)?;
            ocean_windows::rename_no_replace(&temp, &database)?;
            Ok(database)
        }

        /// The private copy of `input`, made on the first start of this root.
        pub fn import_input(&self, input: &Path) -> io::Result<PathBuf> {
            let database = self.path.join(DATABASE_NAME);
            if exists(&database)? {
                return Ok(database);
            }
            let source = input
                .parent()
                .ok_or_else(|| refuse("input database has no parent"))?;
            for name in IMPORTED_FILES {
                let original = source.join(name);
                if !exists(&original)? {
                    continue;
                }
                let mut file = open_unwritten(&original)?;
                if file.metadata()?.len() > MAX_IMPORTED_FILE_BYTES {
                    return Err(refuse("input settings file is too large"));
                }
                let temp = self.path.join(format!("{name}.tmp"));
                copy_private(&mut file, &temp)?;
                fs::rename(&temp, self.path.join(name))?;
            }
            self.import_terminal_history(source)?;
            let temp = self.path.join(IMPORT_NAME);
            // Held together while copying. Windows refuses these handles while
            // anything has the files open for writing, and lets nothing start
            // writing while they are held.
            let pieces = ["", "-wal", "-journal"]
                .map(|suffix| (with_suffix(input, suffix), with_suffix(&temp, suffix)));
            let mut originals = Vec::new();
            for (original, copy) in pieces {
                match open_unwritten(&original) {
                    Ok(file) => originals.push((file, copy)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            if originals.first().is_none_or(|(_, copy)| *copy != temp) {
                return Err(refuse("input database not found"));
            }
            for (original, copy) in &mut originals {
                copy_private(original, copy)?;
            }
            drop(originals);
            fold_write_ahead_log(&temp).map_err(io::Error::other)?;
            ocean_windows::rename_no_replace(&temp, &database)?;
            Ok(database)
        }
    }

    impl PrivateRoot {
        /// Copies what terminals printed, so a copied environment shows it.
        fn import_terminal_history(&self, source: &Path) -> io::Result<()> {
            let original = source.join("logs").join("terminals");
            let entries = match fs::read_dir(&original) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            let mut target = self.path.clone();
            for part in ["logs", "terminals"] {
                target.push(part);
                match ocean_windows::create_protected_directory(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                if !entry.file_type()?.is_file() || !name.to_string_lossy().ends_with(".log") {
                    continue;
                }
                let mut file = open_unwritten(&entry.path())?;
                if file.metadata()?.len() > MAX_IMPORTED_HISTORY_BYTES {
                    continue;
                }
                let copy = target.join(&name);
                // Left from an import that did not finish.
                match fs::remove_file(&copy) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                copy_private(&mut file, &copy)?;
            }
            Ok(())
        }
    }

    fn create_schema(database: &Path) -> rusqlite::Result<()> {
        let connection = rusqlite::Connection::open(database)?;
        // As Node does for a new database, so freed pages can be given back.
        // Only a database without tables takes the mode.
        connection.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
        connection.execute_batch(include_str!("schema.sql"))?;
        connection.close().map_err(|(_, error)| error)
    }

    fn fold_write_ahead_log(database: &Path) -> rusqlite::Result<()> {
        let connection = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        connection.query_row("SELECT COUNT(*) FROM sqlite_master", [], |_| Ok(()))?;
        connection.close().map_err(|(_, error)| error)
    }

    /// Opens an input file for reading only if nothing is writing to it.
    fn open_unwritten(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ)
            .open(path)
            .map_err(|error| {
                if error.raw_os_error() == Some(SHARING_VIOLATION) {
                    refuse("input is being written; stop its server or copy it first")
                } else {
                    error
                }
            })?;
        if !file.metadata()?.is_file() {
            return Err(refuse("input is not a regular file"));
        }
        Ok(file)
    }

    fn copy_private(source: &mut File, copy: &Path) -> io::Result<()> {
        let mut target = ocean_windows::create_protected_file(copy)?;
        io::copy(source, &mut target)?;
        target.sync_all()
    }

    /// Writes `body` under a temporary name, then gives it the final name in
    /// one step, so the final name never holds a partial file.
    fn publish(temp: &Path, target: &Path, body: &[u8]) -> io::Result<()> {
        let mut file = ocean_windows::create_protected_file(temp)?;
        file.write_all(body)?;
        file.sync_all()?;
        ocean_windows::rename_no_replace(temp, target)
    }

    fn exists(path: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn open_private_folder(path: &Path) -> io::Result<File> {
        let folder = OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY | NO_FOLLOW)
            .share_mode(SHARE_READ_WRITE)
            .open(path)?;
        let info = winapi_util::file::information(&folder)?;
        if !winapi_util::file::typ(&folder)?.is_disk()
            || info.file_attributes() & u64::from(REPARSE_POINT) != 0
            || info.file_attributes() & u64::from(DIRECTORY_ATTRIBUTE) == 0
            || info.file_index() == 0
            || !ocean_windows::is_ntfs(&folder)?
            || !ocean_windows::volume_supports_acls(&folder)?
        {
            return Err(refuse("invalid private state folder"));
        }
        ocean_windows::validate_acl(&folder, true)?;
        Ok(folder)
    }

    /// A regular, singly linked file that only this user, the system and local
    /// administrators can reach. Nothing about it is changed.
    fn check_private_file(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(NO_FOLLOW)
            .share_mode(SHARE_READ_WRITE)
            .open(path)?;
        let info = winapi_util::file::information(&file)?;
        if !winapi_util::file::typ(&file)?.is_disk()
            || info.file_attributes() & u64::from(REPARSE_POINT | DIRECTORY_ATTRIBUTE) != 0
            || info.number_of_links() != 1
            || info.file_index() == 0
        {
            return Err(refuse("invalid private state file"));
        }
        ocean_windows::validate_private_acl(&file)?;
        Ok(file)
    }

    fn is_link(path: &Path) -> io::Result<bool> {
        Ok(fs::symlink_metadata(path)?.file_attributes() & REPARSE_POINT != 0)
    }

    /// The data folder, following a link the user made to it, checked to be a
    /// folder of this user on a volume that keeps permissions.
    fn open_owned_folder(path: &Path) -> io::Result<File> {
        let folder = OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY)
            .share_mode(SHARE_READ_WRITE)
            .open(path)?;
        let info = winapi_util::file::information(&folder)?;
        if info.file_attributes() & u64::from(DIRECTORY_ATTRIBUTE) == 0
            || !ocean_windows::is_ntfs(&folder)?
            || !ocean_windows::volume_supports_acls(&folder)?
        {
            return Err(refuse("the data folder must be a folder on an NTFS volume"));
        }
        ocean_windows::validate_acl(&folder, false)?;
        Ok(folder)
    }

    /// Gives `root` and everything in it the owner-only list. Links are left as
    /// they are and never entered, and a file that also has a name elsewhere
    /// stops this before anything changes: its list is shared with that name.
    fn restrict_tree(root: &Path) -> io::Result<()> {
        let mut found = vec![root.to_path_buf()];
        let mut next = 0;
        while next < found.len() {
            let path = found[next].clone();
            next += 1;
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                for entry in fs::read_dir(&path)? {
                    let entry = entry?.path();
                    if !is_link(&entry)? {
                        found.push(entry);
                    }
                }
            } else {
                let file = OpenOptions::new()
                    .access_mode(0)
                    .custom_flags(NO_FOLLOW)
                    .open(&path)?;
                if winapi_util::file::information(&file)?.number_of_links() != 1 {
                    return Err(io::Error::other(format!(
                        "{} also has a name elsewhere, so no permissions were changed",
                        path.display()
                    )));
                }
            }
        }
        // A folder comes before what it holds, so nothing can be swapped under it.
        found
            .iter()
            .try_for_each(|path| ocean_windows::restrict_to_owner(path))
    }

    /// The data folder a normal start names. Links on the way to it are the
    /// user's own choice, as Node takes them; it may not overlap the web files.
    fn validate_ocean_location(path: &Path, web_dir: Option<&Path>) -> io::Result<()> {
        let raw = path.to_string_lossy();
        if !path.is_absolute()
            || raw.contains('\0')
            || path_safety::is_device_path(&raw)
            || path_safety::is_network_path(&raw)
        {
            return Err(refuse("invalid data folder path"));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let resolved = match fs::canonicalize(path) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = path
                    .parent()
                    .ok_or_else(|| refuse("the data folder has no parent"))?;
                let name = path
                    .file_name()
                    .ok_or_else(|| refuse("invalid data folder"))?;
                fs::canonicalize(parent)?.join(name)
            }
            Err(error) => return Err(error),
        };
        // `canonicalize` answers `\\?\C:\...`, or `\\?\UNC\...` for a share.
        let plain = resolved.to_string_lossy();
        let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain);
        let volume = Path::new(plain)
            .ancestors()
            .last()
            .ok_or_else(|| refuse("the data folder has no volume"))?;
        if plain.starts_with("UNC\\") || !ocean_windows::is_local_drive(volume) {
            return Err(refuse("the data folder must be on a local drive"));
        }
        let comparable = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
        let data = comparable(&resolved);
        if let Some(web_dir) = web_dir {
            let web = comparable(&fs::canonicalize(web_dir)?);
            if data.starts_with(&web) || web.starts_with(&data) {
                return Err(refuse(
                    "the data folder must be separate from the web files",
                ));
            }
        }
        Ok(())
    }

    /// A root without its marker may hold only what a first start leaves when
    /// it is interrupted before the marker is written.
    fn refuse_unless_fresh(path: &Path) -> io::Result<()> {
        for entry in fs::read_dir(path)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            if name != MARKER_TEMP_NAME
                && name != MARKER_NAME
                && !name.starts_with(crate::ownership::OWNER_LOCK_FILE_NAME)
            {
                return Err(refuse("state root is not fresh"));
            }
        }
        Ok(())
    }

    /// Only the lock holder writes here, so every temporary file left behind is
    /// from an interrupted run.
    fn remove_interrupted_writes(directory: &Path) -> io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.ends_with(".tmp") || name.starts_with(IMPORT_NAME))
                && !entry.file_type()?.is_dir()
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Refuses, before anything is written, a root that is ambiguous, linked,
    /// remote, or shares a tree with the web root or the input.
    fn validate_location(
        path: &Path,
        web_dir: &Path,
        input_database: Option<&Path>,
    ) -> io::Result<()> {
        let raw = path.to_string_lossy();
        if !path.is_absolute()
            || raw.contains('\0')
            || path_safety::is_device_path(&raw)
            || path_safety::is_network_path(&raw)
        {
            return Err(refuse("invalid state root path"));
        }
        let volume = path
            .ancestors()
            .last()
            .ok_or_else(|| refuse("state root has no volume"))?;
        if !ocean_windows::is_local_drive(volume) {
            return Err(refuse("state root must use a local drive"));
        }
        let mut current = PathBuf::new();
        for component in path.components() {
            if matches!(component, Component::ParentDir | Component::CurDir) {
                return Err(refuse("ambiguous state root path"));
            }
            current.push(component);
            if matches!(component, Component::Prefix(_)) {
                continue;
            }
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_attributes() & REPARSE_POINT != 0 => {
                    return Err(refuse("linked state root path"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound && current == path => {}
                Err(error) => return Err(error),
            }
        }
        let comparable = |path: PathBuf| PathBuf::from(path.to_string_lossy().to_lowercase());
        let candidate = comparable(match fs::canonicalize(path) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = path
                    .parent()
                    .ok_or_else(|| refuse("state root has no parent"))?;
                let name = path
                    .file_name()
                    .ok_or_else(|| refuse("invalid state root"))?;
                fs::canonicalize(parent)?.join(name)
            }
            Err(error) => return Err(error),
        });
        let web = comparable(fs::canonicalize(web_dir)?);
        if candidate.starts_with(&web) || web.starts_with(&candidate) {
            return Err(refuse("state root must be separate from web root"));
        }
        if let Some(database) = input_database {
            let database = fs::canonicalize(database)?;
            let input = comparable(
                database
                    .parent()
                    .ok_or_else(|| refuse("input database has no parent"))?
                    .to_path_buf(),
            );
            if candidate.starts_with(&input) || input.starts_with(&candidate) {
                return Err(refuse("state root must be separate from input"));
            }
        }
        Ok(())
    }

    /// Creates both signing keys now, so later reads never write.
    pub fn create_keys(root: &PrivateRoot) -> io::Result<()> {
        let secrets = root.path().join("secrets");
        auth::load_or_create_secret_key(&secrets, auth::SIGNING_SECRET_NAME)?;
        auth::load_or_create_secret_key(&secrets, crate::assets::ASSET_SIGNING_SECRET_NAME)?;
        Ok(())
    }
}

#[cfg(windows)]
pub use platform::{PrivateRoot, create_keys};

#[cfg(not(windows))]
mod platform {
    use super::*;

    /// Private state roots are only supported on Windows.
    pub struct PrivateRoot;

    impl PrivateRoot {
        pub fn open(
            _path: &Path,
            _web_dir: &Path,
            _input_database: Option<&Path>,
        ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            Err(refuse("private state roots are only supported on Windows").into())
        }

        pub fn path(&self) -> &Path {
            Path::new("")
        }

        pub fn auth_database(&mut self) -> io::Result<PathBuf> {
            Err(refuse("unsupported platform"))
        }

        pub fn open_ocean_folder(
            _path: &Path,
            _web_dir: Option<&Path>,
        ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            Err(refuse("private state roots are only supported on Windows").into())
        }

        pub fn database(&self) -> io::Result<PathBuf> {
            Err(refuse("unsupported platform"))
        }

        pub fn import_input(&self, _input: &Path) -> io::Result<PathBuf> {
            Err(refuse("unsupported platform"))
        }
    }

    pub fn create_keys(_root: &PrivateRoot) -> io::Result<()> {
        Err(refuse("unsupported platform"))
    }
}

#[cfg(not(windows))]
pub use platform::{PrivateRoot, create_keys};

#[cfg(all(test, windows))]
mod tests {
    use std::fs;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            let path = std::env::temp_dir().join(format!(
                "ocean-root-{label}-{}",
                crate::auth::random_uuid_v4()?
            ));
            fs::create_dir_all(path.join("web"))?;
            fs::create_dir_all(path.join("input"))?;
            Ok(Self(path))
        }

        fn web(&self) -> PathBuf {
            self.0.join("web")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn access_list(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
        let output = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
            .arg(path)
            .output()?;
        assert!(output.status.success(), "failed to read test ACL");
        Ok(output.stdout)
    }

    #[test]
    fn an_existing_shared_folder_is_refused_without_changing_it() -> TestResult {
        let scratch = Scratch::new("shared")?;
        let state = scratch.0.join("state");
        fs::create_dir(&state)?;
        let before = access_list(&state)?;
        assert!(PrivateRoot::open(&state, &scratch.web(), None).is_err());
        assert_eq!(access_list(&state)?, before);
        assert_eq!(fs::read_dir(&state)?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_private_folder_that_already_holds_data_is_refused_before_writing() -> TestResult {
        let scratch = Scratch::new("used")?;
        let state = scratch.0.join("state");
        ocean_windows::create_protected_directory(&state)?;
        fs::write(state.join("rust-auth.sqlite"), b"someone else's")?;
        assert!(PrivateRoot::open(&state, &scratch.web(), None).is_err());
        assert_eq!(fs::read_dir(&state)?.count(), 1);
        assert_eq!(fs::read(state.join("rust-auth.sqlite"))?, b"someone else's");
        Ok(())
    }

    #[test]
    fn a_linked_or_ambiguous_root_path_is_refused_before_writing() -> TestResult {
        let scratch = Scratch::new("linked")?;
        let target = scratch.0.join("input");
        let link = scratch.0.join("link");
        let junction = std::process::Command::new(r"C:\Windows\System32\cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()?;
        assert!(junction.status.success(), "could not create the junction");
        for state in [
            link.clone(),
            link.join("state"),
            scratch.0.join("input").join("..").join("state"),
            PathBuf::from("relative-state"),
            PathBuf::from(r"\\server\share\state"),
            PathBuf::from(format!("{}\0tail", scratch.0.join("state").display())),
        ] {
            assert!(
                PrivateRoot::open(&state, &scratch.web(), None).is_err(),
                "{state:?}"
            );
        }
        assert_eq!(fs::read_dir(&target)?.count(), 0);
        assert!(!scratch.0.join("state").exists());
        Ok(())
    }

    #[test]
    fn the_folders_cannot_be_renamed_while_the_server_holds_them() -> TestResult {
        let scratch = Scratch::new("pinned")?;
        let parent = scratch.0.join("parent");
        fs::create_dir(&parent)?;
        let state = parent.join("state");
        let root = PrivateRoot::open(&state, &scratch.web(), None)?;
        assert!(fs::rename(&state, parent.join("moved")).is_err());
        assert!(fs::rename(state.join("secrets"), state.join("moved")).is_err());
        assert!(fs::rename(&parent, scratch.0.join("moved")).is_err());
        drop(root);
        fs::rename(&state, parent.join("moved"))?;
        Ok(())
    }

    fn icacls(path: &Path, arguments: &[&str]) -> TestResult {
        let output = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
            .arg(path)
            .args(arguments)
            .output()?;
        assert!(output.status.success(), "could not set up the test ACL");
        Ok(())
    }

    #[test]
    fn a_changed_authentication_store_is_refused_on_restart_and_left_alone() -> TestResult {
        let scratch = Scratch::new("tampered")?;
        let input = scratch.0.join("input").join("statev2.sqlite");
        fs::write(&input, b"input database")?;
        for case in [
            "linked database",
            "linked log",
            "shared database",
            "shared keys",
        ] {
            let state = scratch.0.join(case);
            let mut root = PrivateRoot::open(&state, &scratch.web(), None)?;
            let database = root.auth_database()?;
            create_keys(&root)?;
            drop(root);
            let changed = match case {
                "linked database" => {
                    fs::remove_file(&database)?;
                    fs::hard_link(&input, &database)?;
                    database.clone()
                }
                "linked log" => {
                    fs::hard_link(&input, with_suffix(&database, "-wal"))?;
                    with_suffix(&database, "-wal")
                }
                "shared database" => {
                    icacls(&database, &["/grant", "*S-1-5-32-545:R"])?;
                    database.clone()
                }
                _ => {
                    let secrets = state.join("secrets");
                    icacls(&secrets, &["/grant", "*S-1-5-32-545:(OI)(CI)R"])?;
                    secrets
                }
            };
            let before = access_list(&changed)?;
            assert!(
                PrivateRoot::open(&state, &scratch.web(), None).is_err(),
                "{case}"
            );
            assert_eq!(access_list(&changed)?, before, "{case}");
            assert_eq!(fs::read(&input)?, b"input database", "{case}");
        }
        Ok(())
    }

    #[test]
    fn an_interrupted_first_start_is_completed_by_the_next() -> TestResult {
        let scratch = Scratch::new("interrupted")?;
        let state = scratch.0.join("state");
        // Stopped while writing the marker.
        ocean_windows::create_protected_directory(&state)?;
        drop(ocean_windows::create_protected_file(
            &state.join(MARKER_TEMP_NAME),
        )?);
        drop(PrivateRoot::open(&state, &scratch.web(), None)?);
        // Stopped while publishing a key and while copying the database.
        for leftover in [
            state.join("secrets").join("server-signing-key.bin.cut.tmp"),
            state.join(IMPORT_NAME),
            with_suffix(&state.join(IMPORT_NAME), "-wal"),
        ] {
            drop(ocean_windows::create_protected_file(&leftover)?);
        }
        let database = scratch.0.join("input").join("statev2.sqlite");
        rusqlite::Connection::open(&database)?
            .execute_batch("CREATE TABLE kept (value INTEGER); INSERT INTO kept VALUES (7);")?;
        let root = PrivateRoot::open(&state, &scratch.web(), Some(&database))?;
        let copy = root.import_input(&database)?;
        create_keys(&root)?;
        let value: i64 =
            rusqlite::Connection::open(copy)?
                .query_row("SELECT value FROM kept", [], |row| row.get(0))?;
        assert_eq!(value, 7);
        assert!(!state.join(IMPORT_NAME).exists());
        assert_eq!(fs::read_dir(state.join("secrets"))?.count(), 2);
        Ok(())
    }
}
