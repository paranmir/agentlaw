use crate::*;
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

/// Guidance returned when a retained connection cannot finish restoring context.
pub const RESTORE_PREPARATION_INCOMPLETE_INSTRUCTION: &str = "Project association is retained, but semantic context restoration is incomplete. Read the returned diagnostics and any full-content artifact; do not claim complete restoration. Repeat this connect request with restore_context after the provider recovers.";

pub fn absolute_project_path(path: &str) -> Result<()> {
    let bytes = path.as_bytes();
    let absolute = path.starts_with('/')
        || path.starts_with("\\\\")
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\'));
    if !absolute || path.contains('\0') {
        return Err(DomainError::new(
            "project_location_required",
            "Provide a verified absolute project folder path; runtime cwd is not a substitute.",
        ));
    }
    Ok(())
}

pub trait ProjectWorktrees: Send + Sync {
    fn main_worktree(&self, root: &Path, request: &RequestControl) -> Result<Option<PathBuf>>;
}

pub const PROJECT_LOCATION_NEXT_ACTION: &str = "Restore access to the project folder, the Git installation, or the worktree registration, then repeat the original request.";
pub const PROJECT_ASSOCIATION_NEXT_ACTION: &str = "Choose an existing project ID for the folder named in the message and call connect_project_memory with that folder, intent=\"connect\", and the selected project_id.";

pub fn project_location_unavailable(path: &Path, reason: impl std::fmt::Display) -> DomainError {
    DomainError::new(
        "project_location_unavailable",
        format!(
            "Cannot resolve project folder {}: {reason}.",
            path.display()
        ),
    )
    .with_next_action(PROJECT_LOCATION_NEXT_ACTION)
}

/// The OS-resolved location of a project directory.
pub struct ProjectDirectory {
    path: PathBuf,
}

impl ProjectDirectory {
    pub fn open(path: &Path) -> Result<Option<Self>> {
        Self::inspect(path).map_err(|error| error.into_domain(path))
    }

    pub(crate) fn inspect(path: &Path) -> std::result::Result<Option<Self>, DirectoryError> {
        // A foreign absolute spelling can have an exact legacy row. Never resolve it
        // against this process's working directory.
        if !path.is_absolute() {
            return Ok(None);
        }
        let access_error = |error: io::Error| DirectoryError::Access(error);
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(access_error(error)),
        };
        if !metadata.is_dir() {
            return Err(DirectoryError::NotDirectory);
        }
        // Metadata alone can succeed when the OS denies access to the directory itself.
        fs::read_dir(path).map_err(access_error)?;
        Self::canonicalize(path).map(Some).map_err(access_error)
    }

    pub(crate) fn canonicalize(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: fs::canonicalize(path)?,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn same_directory(&self, other: &Self) -> bool {
        if self.path == other.path {
            return true;
        }
        paths_eq_ignore_case(&self.path, &other.path)
            && directory_identity(&self.path).ok().is_some_and(|id| {
                directory_identity(&other.path).is_ok_and(|other_id| id == other_id)
            })
    }

    pub(crate) fn key(&self) -> Result<String> {
        #[cfg(windows)]
        let path = windows_directory_key(self.path());
        #[cfg(not(windows))]
        let path = self.path().to_path_buf();
        path.into_os_string().into_string().map_err(|_| {
            project_location_unavailable(self.path(), "the resolved folder has no Unicode path")
        })
    }
}

pub(crate) enum DirectoryError {
    Access(io::Error),
    NotDirectory,
}

impl DirectoryError {
    pub(crate) fn into_domain(self, path: &Path) -> DomainError {
        match self {
            Self::Access(error) => project_location_unavailable(path, error),
            Self::NotDirectory => DomainError::new(
                "project_location_required",
                format!(
                    "Provide a project directory. {} is not a directory.",
                    path.display()
                ),
            ),
        }
    }
}

#[cfg(unix)]
fn paths_eq_ignore_case(left: &Path, right: &Path) -> bool {
    let (left, right) = (left.as_os_str(), right.as_os_str());
    left.eq_ignore_ascii_case(right)
        || left
            .to_str()
            .zip(right.to_str())
            .is_some_and(|(left, right)| {
                left.to_lowercase() == right.to_lowercase()
                    || left.to_uppercase() == right.to_uppercase()
            })
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn paths_eq_ignore_case(left: &Path, right: &Path) -> bool {
    windows_eq_ignore_case(left.as_os_str(), right.as_os_str())
}

#[cfg(windows)]
fn windows_eq_ignore_case(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            left: *const u16,
            left_len: i32,
            right: *const u16,
            right_len: i32,
            ignore_case: i32,
        ) -> i32;
    }

    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return false;
    };
    const CSTR_EQUAL: i32 = 2;
    // Both buffers are readable for the supplied UTF-16 lengths.
    unsafe {
        CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) == CSTR_EQUAL
    }
}

#[cfg(windows)]
pub(crate) fn same_windows_root(left: &Path, right: &Path) -> bool {
    use std::path::{Component, Prefix};

    fn prefix(path: &Path) -> Option<Prefix<'_>> {
        match path.components().next()? {
            Component::Prefix(prefix) if path.is_absolute() => Some(prefix.kind()),
            _ => None,
        }
    }

    match (prefix(left), prefix(right)) {
        (
            Some(Prefix::Disk(left) | Prefix::VerbatimDisk(left)),
            Some(Prefix::Disk(right) | Prefix::VerbatimDisk(right)),
        ) => left.eq_ignore_ascii_case(&right),
        (
            Some(Prefix::UNC(left_host, left_share) | Prefix::VerbatimUNC(left_host, left_share)),
            Some(
                Prefix::UNC(right_host, right_share) | Prefix::VerbatimUNC(right_host, right_share),
            ),
        ) => {
            windows_eq_ignore_case(left_host, right_host)
                && windows_eq_ignore_case(left_share, right_share)
        }
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[cfg(windows)]
fn directory_identity(path: &Path) -> io::Result<FileIdInfo> {
    use std::os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, RawHandle},
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            handle: RawHandle,
            class: i32,
            info: *mut FileIdInfo,
            size: u32,
        ) -> i32;
    }

    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ID_INFO_CLASS: i32 = 18;
    let directory = fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = std::mem::MaybeUninit::uninit();
    // The owned handle stays live and the buffer matches the FILE_ID_INFO layout.
    let success = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            info.as_mut_ptr(),
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

#[cfg(windows)]
#[repr(C)]
#[derive(PartialEq, Eq)]
struct FileIdInfo {
    volume_serial: u64,
    file_id: [u8; 16],
}

#[cfg(windows)]
fn windows_directory_key(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let ordinary = if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(disk) = text.strip_prefix(r"\\?\") {
        PathBuf::from(disk)
    } else {
        return path.to_path_buf();
    };
    if ordinary.is_absolute() && fs::canonicalize(&ordinary).is_ok_and(|resolved| resolved == path)
    {
        ordinary
    } else {
        path.to_path_buf()
    }
}
