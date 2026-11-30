use super::git_ops::{command, wait_cancellable};
use agentlaw_contracts::{RequestControl, Result};
use agentlaw_flows::context::{project_location_unavailable, ProjectDirectory, ProjectWorktrees};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
};

pub(crate) struct GitWorktrees;

impl ProjectWorktrees for GitWorktrees {
    fn main_worktree(&self, root: &Path, request: &RequestControl) -> Result<Option<PathBuf>> {
        request.check()?;
        match fs::symlink_metadata(root.join(".git")) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(project_location_unavailable(root, error)),
        }

        if !supports_worktree_lookup(root, request)? {
            return Ok(None);
        }

        let common_path = common_directory_path(root, request)?;
        let registration = worktree_list(root, request)?;
        let main = &registration[0];
        if main.bare || !has_linked_root(&registration, root, request)? {
            return Ok(None);
        }
        let main_directory = open_directory(&main.root)?;
        let main_common_path = common_directory_path(main_directory.path(), request)?;
        let common = open_directory(&common_path)?;
        let main_common = open_directory(&main_common_path)?;
        let main_registration = worktree_list(main_directory.path(), request)?;
        let registered_main = &main_registration[0];
        if !common.same_directory(&main_common)
            || registered_main.bare
            || !same_directory(&main_directory, &registered_main.root)
            || !has_linked_root(&main_registration, root, request)?
        {
            return Err(project_location_unavailable(
                root,
                "Git registrations disagree between the requested worktree and the main worktree",
            ));
        }
        request.check()?;
        Ok(Some(main.root.clone()))
    }
}

fn open_directory(path: &Path) -> Result<ProjectDirectory> {
    ProjectDirectory::open(path)
        .map_err(|error| project_location_unavailable(path, error.message))?
        .ok_or_else(|| project_location_unavailable(path, "the Git directory is missing"))
}

fn same_directory(directory: &ProjectDirectory, path: &Path) -> bool {
    directory.path() == path
        || ProjectDirectory::open(path)
            .is_ok_and(|other| other.is_some_and(|other| directory.same_directory(&other)))
}

fn has_linked_root(
    registration: &[RegisteredWorktree],
    root: &Path,
    request: &RequestControl,
) -> Result<bool> {
    let directory = open_directory(root)?;
    for linked in &registration[1..] {
        request.check()?;
        if same_directory(&directory, &linked.root) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn supports_worktree_lookup(root: &Path, request: &RequestControl) -> Result<bool> {
    let output = git_output(root, &["--version"], request)?;
    let version = std::str::from_utf8(&output)
        .ok()
        .and_then(|text| text.strip_prefix("git version "))
        .and_then(|text| {
            let mut components = text.trim_end().split('.');
            Some((
                components.next()?.parse::<u32>().ok()?,
                components.next()?.parse::<u32>().ok()?,
            ))
        })
        .ok_or_else(|| project_location_unavailable(root, "Git returned an invalid version"))?;
    // NUL-delimited worktree lists require 2.36, which also provides --path-format.
    Ok(version >= (2, 36))
}

fn common_directory_path(root: &Path, request: &RequestControl) -> Result<PathBuf> {
    let output = git_output(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        request,
    )?;
    output
        .strip_suffix(b"\n")
        .and_then(absolute_git_path)
        .ok_or_else(|| {
            project_location_unavailable(root, "Git returned an invalid common directory")
        })
}

struct RegisteredWorktree {
    root: PathBuf,
    bare: bool,
}

fn worktree_list(root: &Path, request: &RequestControl) -> Result<Vec<RegisteredWorktree>> {
    let output = git_output(root, &["worktree", "list", "--porcelain", "-z"], request)?;
    parse_worktree_list(&output)
        .ok_or_else(|| project_location_unavailable(root, "Git returned an invalid worktree list"))
}

fn parse_worktree_list(output: &[u8]) -> Option<Vec<RegisteredWorktree>> {
    let mut worktrees = Vec::new();
    let mut record: Option<RegisteredWorktree> = None;
    // An empty field terminates each record. Git may include newlines in paths.
    for field in output.strip_suffix(b"\0")?.split(|byte| *byte == 0) {
        match record.as_mut() {
            Some(_) if field.is_empty() => worktrees.push(record.take()?),
            Some(worktree) if field == b"bare" => worktree.bare = true,
            Some(_) => {}
            None => {
                record = Some(RegisteredWorktree {
                    root: absolute_git_path(field.strip_prefix(b"worktree ")?)?,
                    bare: false,
                });
            }
        }
    }
    (record.is_none() && !worktrees.is_empty()).then_some(worktrees)
}

fn absolute_git_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(bytes))
    };
    #[cfg(windows)]
    let path = Path::new(std::str::from_utf8(bytes).ok()?);
    (path.is_absolute() && !bytes.contains(&0)).then(|| path.to_path_buf())
}

fn git_output(root: &Path, args: &[&str], request: &RequestControl) -> Result<Vec<u8>> {
    let mut git = command(root);
    for name in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_PREFIX",
        "GIT_CONFIG",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        git.env_remove(name);
    }
    git.env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .args(args);
    let output = wait_cancellable(git, request).map_err(|error| match error.code.as_str() {
        "git_io" => project_location_unavailable(root, error.message),
        _ => error,
    })?;
    request.check()?;
    if !output.status.success() {
        return Err(project_location_unavailable(
            root,
            format!("Git {} failed (exit {})", args[0], output.status),
        ));
    }
    Ok(output.stdout)
}
