use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use glob::{MatchOptions, Pattern};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Timespec, Timestamps, UTIME_OMIT, open, openat,
    readlinkat, statat, utimensat,
};
use sha2::{Digest, Sha256};

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn open_context(root: &Path) -> Result<OwnedFd> {
    open(root, directory_flags(), Mode::empty())
        .with_context(|| format!("open build context {}", root.display()))
}

fn source_dir(root: impl AsFd, relative: &Path) -> Result<OwnedFd> {
    let mut current = openat(root, ".", directory_flags(), Mode::empty())?;
    for component in relative.components() {
        let Component::Normal(part) = component else {
            bail!("invalid context-relative path {}", relative.display());
        };
        current = openat(&current, part, directory_flags(), Mode::empty())
            .with_context(|| format!("open context directory {}", relative.display()))?;
    }
    Ok(current)
}

pub fn recipe(context: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        ensure!(
            path.is_file(),
            "build file {} does not exist or is not a file",
            path.display()
        );
        return Ok(path.to_owned());
    }
    for name in ["Shertfile", "Dockerfile"] {
        let path = context.join(name);
        match path.symlink_metadata() {
            Ok(_) => {
                ensure!(
                    path.is_file(),
                    "{} is not a regular build file",
                    path.display()
                );
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    bail!("no Shertfile or Dockerfile in {}", context.display())
}

pub fn ignore_rules(context: &Path, recipe: &Path) -> Result<String> {
    let mut adjacent = recipe.as_os_str().to_owned();
    adjacent.push(".dockerignore");
    for path in [PathBuf::from(adjacent), context.join(".dockerignore")] {
        match fs::read_to_string(&path) {
            Ok(contents) => return Ok(contents),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
        }
    }
    Ok(String::new())
}

pub fn paths(root: &Path) -> Result<Vec<String>> {
    paths_excluding(root, None)
}

pub fn paths_excluding(root: &Path, excluded: Option<&Path>) -> Result<Vec<String>> {
    fn walk(
        dir: OwnedFd,
        relative: &Path,
        excluded: Option<&Path>,
        paths: &mut Vec<String>,
    ) -> Result<()> {
        let mut stream = Dir::new(dir)?;
        while let Some(entry) = stream.read() {
            let entry = entry?;
            let leaf = OsStr::from_bytes(entry.file_name().to_bytes());
            if leaf == "." || leaf == ".." {
                continue;
            }
            let relative = relative.join(leaf);
            if excluded.is_some_and(|path| path == relative) {
                continue;
            }
            let name = relative
                .to_str()
                .context("COPY context paths must be UTF-8")?;
            paths.push(name.to_owned());
            let dir = stream.fd()?;
            let metadata = statat(dir, leaf, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(metadata.st_mode) == FileType::Directory {
                let child = openat(dir, leaf, directory_flags(), Mode::empty())
                    .with_context(|| format!("open context directory {}", relative.display()))?;
                walk(child, &relative, excluded, paths)?;
            }
        }
        Ok(())
    }
    let mut entries = Vec::new();
    walk(open_context(root)?, Path::new(""), excluded, &mut entries)?;
    entries.sort_unstable();
    Ok(entries)
}

fn checked_relative(path: &Path, allow_parent: bool) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => result.push(part),
            Component::ParentDir if allow_parent => {
                result.pop();
            }
            _ => bail!("path leaves its root: {}", path.display()),
        }
    }
    Ok(result)
}

fn checked_dir(root: &Path, relative: &Path, create: bool) -> Result<PathBuf> {
    let mut current = root.to_owned();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            bail!("invalid root-relative path {}", relative.display());
        };
        current.push(part);
        match current.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_dir(), "{} is not a directory", current.display()),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)?,
            Err(e) => {
                return Err(e).with_context(|| format!("open directory {}", current.display()));
            }
        }
    }
    Ok(current)
}

pub fn workdir(rootfs: &Path, path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/'),
        "WORKDIR must resolve to an absolute path"
    );
    checked_dir(rootfs, &checked_relative(Path::new(path), true)?, true)?;
    Ok(())
}

pub fn copy(
    context: &Path,
    rootfs: &Path,
    paths: &[String],
    workdir: &str,
    args: &[String],
) -> Result<()> {
    let (dest, sources) = args
        .split_last()
        .context("COPY requires sources and destination")?;
    ensure!(!sources.is_empty(), "COPY requires a source");
    let dest_path = Path::new(dest);
    let dest_relative = checked_relative(&Path::new(workdir).join(dest_path), true)?;
    let roots = copy_roots(paths, sources)?;
    let force_directory = dest.ends_with('/');
    ensure!(
        roots.len() == 1 || force_directory,
        "COPY with multiple sources requires a directory destination ending in /"
    );
    let context = open_context(context)?;
    for relative in roots {
        let directory = if let Some(name) = relative.file_name() {
            let parent = source_dir(&context, relative.parent().unwrap_or(Path::new("")))?;
            let metadata = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            FileType::from_raw_mode(metadata.st_mode) == FileType::Directory
        } else {
            true
        };
        if directory {
            checked_dir(rootfs, &dest_relative, true)?;
            for name in paths {
                let path = Path::new(name);
                if let Ok(suffix) = path.strip_prefix(&relative)
                    && !suffix.as_os_str().is_empty()
                {
                    let suffix = checked_relative(suffix, false)?;
                    copy_entry(&context, path, rootfs, &dest_relative.join(suffix))?;
                }
            }
        } else {
            let dest_is_directory = rootfs
                .join(&dest_relative)
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir());
            let target = if force_directory || dest_is_directory {
                dest_relative.join(relative.file_name().context("COPY source basename")?)
            } else {
                dest_relative.clone()
            };
            copy_entry(&context, &relative, rootfs, &target)?;
        }
    }
    Ok(())
}

fn copy_roots(paths: &[String], sources: &[String]) -> Result<BTreeSet<PathBuf>> {
    let mut roots = BTreeSet::new();
    for src in sources {
        let relative = checked_relative(Path::new(src), false)?;
        if relative.as_os_str().is_empty() {
            roots.insert(PathBuf::new());
            continue;
        }
        let pattern = Pattern::new(relative.to_str().context("COPY source must be UTF-8")?)?;
        let options = MatchOptions {
            require_literal_separator: true,
            ..Default::default()
        };
        let mut matches = paths
            .iter()
            .map(Path::new)
            .filter(|path| pattern.matches_path_with(path, options))
            .peekable();
        if matches.peek().is_none() {
            // A literal directory can contain a re-included descendant.
            let has_children = paths
                .iter()
                .any(|path| Path::new(path).starts_with(&relative));
            ensure!(has_children, "COPY source {src:?} is absent or ignored");
            roots.insert(relative);
        } else {
            roots.extend(matches.map(Path::to_owned));
        }
    }
    Ok(roots)
}

/// Retain only tree entries that a stage can read out of a local context.
pub fn snapshot_paths(
    included: &[String],
    copies: &[&[String]],
    mounts: &[&str],
) -> Result<Vec<String>> {
    let mut roots = BTreeSet::new();
    for operands in copies {
        let (_, sources) = operands
            .split_last()
            .context("COPY requires source and destination")?;
        roots.extend(copy_roots(included, sources)?);
    }
    for source in mounts {
        let source = checked_relative(Path::new(source), false)?;
        ensure!(
            source.as_os_str().is_empty()
                || included
                    .iter()
                    .any(|path| Path::new(path).starts_with(&source)),
            "bind source {} is absent or ignored",
            source.display()
        );
        roots.insert(source);
    }
    Ok(included
        .iter()
        .filter(|path| {
            let path = Path::new(path);
            roots
                .iter()
                .any(|root| path.starts_with(root) || root.starts_with(path))
        })
        .cloned()
        .collect())
}

fn copy_entry(context: &OwnedFd, source: &Path, rootfs: &Path, target: &Path) -> Result<()> {
    let source_parent = source_dir(context, source.parent().unwrap_or(Path::new("")))?;
    let source_name = source.file_name().context("COPY source basename")?;
    let meta = statat(&source_parent, source_name, AtFlags::SYMLINK_NOFOLLOW)?;
    let file_type = FileType::from_raw_mode(meta.st_mode);
    let target_parent = checked_dir(rootfs, target.parent().unwrap_or(Path::new("")), true)?;
    let target = target_parent.join(target.file_name().context("COPY destination basename")?);
    if file_type == FileType::Directory {
        match fs::create_dir(&target) {
            Ok(()) => fs::set_permissions(
                &target,
                fs::Permissions::from_mode(u32::from(meta.st_mode) & 0o777),
            )?,
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && target.symlink_metadata()?.is_dir() => {}
            Err(e) => return Err(e).with_context(|| format!("create {}", target.display())),
        }
        return Ok(());
    }
    match target.symlink_metadata() {
        Ok(existing) => {
            ensure!(
                existing.is_file() || existing.is_symlink(),
                "cannot overwrite {}",
                target.display()
            );
            fs::remove_file(&target)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if file_type == FileType::Symlink {
        let link = readlinkat(&source_parent, source_name, Vec::new())?;
        symlink(OsStr::from_bytes(link.to_bytes()), target)?;
    } else {
        ensure!(
            file_type == FileType::RegularFile,
            "cannot COPY special file {}",
            source.display()
        );
        let mut input = File::from(openat(
            &source_parent,
            source_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let metadata = input.metadata()?;
        ensure!(
            metadata.is_file(),
            "COPY source changed: {}",
            source.display()
        );
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        io::copy(&mut input, &mut output)?;
        output.set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o777))?;
    }
    Ok(())
}

/// Resolve a source inside an already private snapshot without following any symlink.
pub fn mount_source(snapshot: &Path, source: &str) -> Result<PathBuf> {
    let relative = checked_relative(Path::new(source), false)?;
    if relative.as_os_str().is_empty() {
        return Ok(snapshot.to_owned());
    }
    let root = open_context(snapshot)?;
    let parent = source_dir(&root, relative.parent().unwrap_or(Path::new("")))?;
    let name = relative.file_name().context("missing bind source name")?;
    let metadata = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        matches!(
            FileType::from_raw_mode(metadata.st_mode),
            FileType::Directory | FileType::RegularFile
        ),
        "bind source must be a directory or regular file"
    );
    Ok(snapshot.join(relative))
}

/// Normalize copied context times and hash the exact private tree used by COPY and bind mounts.
pub fn snapshot_digest(root: &Path) -> Result<String> {
    fn stamp(path: &Path) -> Result<()> {
        let times = Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        };
        utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(())
    }

    fn bytes(hash: &mut Sha256, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }

    let mut hash = Sha256::new();
    stamp(root)?;
    let metadata = root.symlink_metadata()?;
    hash.update(metadata.mode().to_be_bytes());
    hash.update(metadata.uid().to_be_bytes());
    hash.update(metadata.gid().to_be_bytes());
    for name in paths(root)? {
        let path = root.join(&name);
        stamp(&path)?;
        let metadata = path.symlink_metadata()?;
        bytes(&mut hash, name.as_bytes());
        hash.update(metadata.mode().to_be_bytes());
        hash.update(metadata.uid().to_be_bytes());
        hash.update(metadata.gid().to_be_bytes());
        if metadata.is_file() {
            hash.update(metadata.len().to_be_bytes());
            let mut file = File::open(&path)?;
            io::copy(&mut file, &mut hash)?;
        } else if metadata.is_symlink() {
            bytes(&mut hash, fs::read_link(&path)?.as_os_str().as_bytes());
        } else {
            ensure!(
                metadata.is_dir(),
                "unsupported context snapshot entry {}",
                path.display()
            );
        }
    }
    Ok(format!("sha256:{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_uses_filtered_paths_without_following_symlinks() -> Result<()> {
        let context = tempfile::tempdir()?;
        fs::create_dir(context.path().join("src"))?;
        fs::write(context.path().join("src/keep"), b"build input")?;
        fs::write(context.path().join("src/skip"), b"ignored")?;
        symlink("/outside", context.path().join("escape"))?;
        let paths = vec!["escape".into(), "src/keep".into()];
        let selected = snapshot_paths(&paths, &[&["src/keep".into(), "/output".into()]], &[])?;
        assert_eq!(selected, ["src/keep"]);
        assert!(mount_source(context.path(), "escape").is_err());
        assert!(mount_source(context.path(), "../outside").is_err());

        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        for dest in [&a, &b] {
            copy(
                context.path(),
                dest.path(),
                &selected,
                "/",
                &[".".into(), "/".into()],
            )?;
        }
        assert_eq!(snapshot_digest(a.path())?, snapshot_digest(b.path())?);
        fs::write(b.path().join("src/keep"), b"changed")?;
        assert_ne!(snapshot_digest(a.path())?, snapshot_digest(b.path())?);
        Ok(())
    }

    #[test]
    fn directory_copy_includes_only_selected_children() -> Result<()> {
        let context = tempfile::tempdir()?;
        let rootfs = tempfile::tempdir()?;
        fs::create_dir(context.path().join("nested"))?;
        fs::write(context.path().join("nested/keep"), b"keep")?;
        fs::write(context.path().join("nested/skip"), b"skip")?;
        copy(
            context.path(),
            rootfs.path(),
            &["nested/keep".into()],
            "/",
            &[".".into(), "/app/".into()],
        )?;
        assert_eq!(fs::read(rootfs.path().join("app/nested/keep"))?, b"keep");
        assert!(!rootfs.path().join("app/nested/skip").exists());
        Ok(())
    }

    #[test]
    fn copy_rejects_destination_directory_symlink() -> Result<()> {
        let context = tempfile::tempdir()?;
        let rootfs = tempfile::tempdir()?;
        fs::write(context.path().join("input"), b"input")?;
        symlink(context.path(), rootfs.path().join("escape"))?;
        assert!(
            copy(
                context.path(),
                rootfs.path(),
                &["input".into()],
                "/",
                &["input".into(), "/escape/output".into()]
            )
            .is_err()
        );
        assert!(!context.path().join("output").exists());
        Ok(())
    }

    #[test]
    fn source_enumeration_and_copy_do_not_follow_symlink_ancestors() -> Result<()> {
        let context = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let rootfs = tempfile::tempdir()?;
        fs::create_dir(context.path().join("nested"))?;
        fs::write(context.path().join("nested/input"), b"original")?;
        fs::write(outside.path().join("input"), b"outside context")?;
        let listed = paths(context.path())?;
        fs::rename(
            context.path().join("nested"),
            context.path().join("original"),
        )?;
        symlink(outside.path(), context.path().join("nested"))?;

        let after = paths(context.path())?;
        assert!(after.iter().any(|name| name == "nested"));
        assert!(!after.iter().any(|name| name == "nested/input"));
        assert!(
            copy(
                context.path(),
                rootfs.path(),
                &listed,
                "/",
                &["nested/input".into(), "/output".into()],
            )
            .is_err()
        );
        assert!(!rootfs.path().join("output").exists());

        copy(
            context.path(),
            rootfs.path(),
            &after,
            "/",
            &["nested".into(), "/link".into()],
        )?;
        assert_eq!(fs::read_link(rootfs.path().join("link"))?, outside.path());
        Ok(())
    }
}
