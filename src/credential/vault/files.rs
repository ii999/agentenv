//! A vault has its own stable lock. Configuration writers acquire the
//! configuration lock first, then this lock. Readers never take both.
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::VaultError;
use crate::error::AppError;
use crate::fs_atomic;

const NAME: &str = "credentials.aev";

fn directory() -> Result<PathBuf, AppError> {
    let variable = |name: &str| {
        env::var_os(name)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let base = variable("LOCALAPPDATA");
    #[cfg(not(windows))]
    let base = variable("XDG_DATA_HOME")
        .or_else(|| variable("HOME").map(|home| home.join(".local/share")));
    let root = base
        .filter(|path| path.is_absolute())
        .ok_or(VaultError::Location)?;
    Ok(root.join("agentenv").join("vault"))
}

fn io_error(operation: &str, cause: io::Error) -> AppError {
    AppError::Credential(format!("could not {operation}: {cause}"))
}

fn private(metadata: &fs::Metadata, directory: bool) -> Result<(), AppError> {
    let kind = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !kind || metadata.is_symlink() {
        return Err(VaultError::Permissions.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or ownership requirements.
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || (!directory && metadata.nlink() != 1)
        {
            return Err(VaultError::Permissions.into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(VaultError::Permissions.into());
        }
    }
    Ok(())
}

fn exists(path: &Path, directory: bool) -> Result<bool, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            private(&metadata, directory)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("inspect vault storage", error)),
    }
}

pub(super) fn location() -> Result<(PathBuf, bool), AppError> {
    let parent = directory()?;
    let file = parent.join(NAME);
    let present = exists(&parent, true)? && exists(&file, false)?;
    Ok((file, present))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Edit,
    Create,
}

pub(super) struct Storage {
    file: PathBuf,
    _lock: File,
    // File locks serialize agentenv writers. A restore or edit by an
    // external tool can still replace the file during a keychain prompt.
    current: Option<Vec<u8>>,
}

fn open_current(path: &Path) -> Result<Option<File>, AppError> {
    if !exists(path, false)? {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|e| io_error("open the encrypted vault", e))?;
    private(
        &file
            .metadata()
            .map_err(|e| io_error("inspect the encrypted vault", e))?,
        false,
    )?;
    Ok(Some(file))
}

pub(super) fn header() -> Result<Vec<u8>, AppError> {
    let (path, present) = location()?;
    if !present {
        return Err(VaultError::Uninitialized.into());
    }
    let file = open_current(&path)?.ok_or(VaultError::Uninitialized)?;
    let mut bytes = Vec::new();
    file.take(8)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error("read the vault format marker", e))?;
    Ok(bytes)
}

fn read_current(path: &Path) -> Result<Option<Vec<u8>>, AppError> {
    let Some(mut file) = open_current(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| io_error("read the encrypted vault", e))?;
    Ok(Some(bytes))
}

impl Storage {
    pub fn acquire(access: Access) -> Result<Self, AppError> {
        let parent = directory()?;
        if !exists(&parent, true)? {
            if access != Access::Create {
                return Err(VaultError::Uninitialized.into());
            }
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(&parent)
                .map_err(|e| io_error("create the vault directory", e))?;
            private(
                &fs::symlink_metadata(&parent)
                    .map_err(|e| io_error("inspect the vault directory", e))?,
                true,
            )?;
        }
        let path = parent.join(".lock");
        exists(&path, false)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options
            .open(path)
            .map_err(|e| io_error("open the vault lock", e))?;
        private(
            &lock
                .metadata()
                .map_err(|e| io_error("inspect the vault lock", e))?,
            false,
        )?;
        if access != Access::Read {
            lock.lock()
        } else {
            lock.lock_shared()
        }
        .map_err(|e| io_error("lock the vault", e))?;
        let file = parent.join(NAME);
        let current = read_current(&file)?;
        Ok(Self {
            file,
            _lock: lock,
            current,
        })
    }

    pub fn present(&self) -> bool {
        self.current.is_some()
    }

    pub fn contents(&self) -> Result<&[u8], AppError> {
        self.current
            .as_deref()
            .ok_or(VaultError::Uninitialized.into())
    }

    pub fn verify_current(&self) -> Result<(), AppError> {
        if read_current(&self.file)? != self.current {
            return Err(AppError::Credential(
                "the vault file changed during the operation. Verify the current vault before retrying".into()
            ));
        }
        Ok(())
    }

    pub fn publish(&mut self, ciphertext: Vec<u8>) -> Result<(), AppError> {
        self.verify_current()?;
        if self.present() {
            fs_atomic::replace(&self.file, &ciphertext, None)
                .map_err(|e| io_error("publish the encrypted vault", e.error))?;
        } else {
            write_copy(&self.file, &ciphertext)?;
        }
        self.current = Some(ciphertext);
        Ok(())
    }

    pub fn preserve(&self) -> Result<PathBuf, AppError> {
        let suffix = data_encoding::HEXLOWER.encode(&super::format::random::<12>()?);
        let path = self.file.with_file_name(format!("previous-{suffix}.aev"));
        write_copy(&path, self.contents()?)?;
        Ok(path)
    }

    pub fn previous(&self, requested: &Path) -> Result<Vec<u8>, AppError> {
        let name = requested
            .file_name()
            .and_then(|p| p.to_str())
            .and_then(|s| s.strip_prefix("previous-"))
            .and_then(|s| s.strip_suffix(".aev"));
        let valid = name.is_some_and(|s| s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        let path =
            std::path::absolute(requested).map_err(|e| io_error("resolve previous file", e))?;
        if !valid || path.parent() != self.file.parent() {
            return Err(AppError::Usage(
                "select the previous encrypted file reported by the vault operation".into(),
            ));
        }
        read_current(&path)?
            .ok_or_else(|| AppError::Usage("the previous encrypted file is missing".into()))
    }
}

pub(super) fn write_copy(path: &Path, ciphertext: &[u8]) -> Result<(), AppError> {
    let path = std::path::absolute(path).map_err(|e| io_error("resolve the backup path", e))?;
    let parent = path.parent().ok_or(VaultError::Location)?;
    let mut output = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| io_error("create a private file", e))?;
    output
        .write_all(ciphertext)
        .map_err(|e| io_error("write the encrypted file", e))?;
    output
        .as_file()
        .sync_all()
        .map_err(|e| io_error("sync the encrypted file", e))?;
    if let Err(refused) = output.persist_noclobber(&path) {
        let publish_error = |e| io_error("publish the encrypted file at an unused path", e);
        if !lacks_exclusive_rename(&refused.error) {
            return Err(publish_error(refused.error));
        }
        write_exclusive(&path, ciphertext).map_err(publish_error)?;
    }
    fs_atomic::sync_directory(parent);
    if fs::read(&path).map_err(|e| io_error("verify the encrypted file", e))? != ciphertext {
        return Err(VaultError::Integrity.into());
    }
    Ok(())
}

/// Removable drives formatted as FAT or exFAT, and some network volumes,
/// support neither an exclusive rename nor the hard link used in its place.
fn lacks_exclusive_rename(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error
            .raw_os_error()
            .is_some_and(|code| [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EPERM].contains(&code))
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// Write in place at a path that must be unused. An interrupted write can
/// leave a partial file, which fails authentication when it is opened.
fn write_exclusive(path: &Path, ciphertext: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let written = file.write_all(ciphertext).and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        // This call created the file, so no earlier contents can be lost.
        let _ = fs::remove_file(path);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writing_in_place_never_replaces_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("backup.aev");
        write_exclusive(&path, b"first").unwrap();
        assert_eq!(
            write_exclusive(&path, b"second").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"first");
    }

    /// exFAT rejects the exclusive rename that publishes files elsewhere.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "creates and mounts a temporary exFAT disk image"]
    fn an_exfat_volume_accepts_a_new_file_and_keeps_an_existing_one() {
        use std::process::Command;
        struct Mounted(PathBuf);
        impl Drop for Mounted {
            fn drop(&mut self) {
                let _ = Command::new("hdiutil")
                    .args(["detach", "-quiet", "-force"])
                    .arg(&self.0)
                    .status();
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("volume.dmg");
        let mount = directory.path().join("mount");
        fs::create_dir(&mount).unwrap();
        assert!(Command::new("hdiutil")
            .args(["create", "-quiet", "-size", "20m", "-fs", "ExFAT"])
            .args(["-volname", "AGENTENV"])
            .arg(&image)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("hdiutil")
            .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
            .args([&mount, &image])
            .status()
            .unwrap()
            .success());
        let mounted = Mounted(mount);
        let path = mounted.0.join("backup.aev");
        write_copy(&path, b"first").unwrap();
        assert!(write_copy(&path, b"second").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
    }
}
