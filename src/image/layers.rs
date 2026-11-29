use super::*;
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, chownat, utimensat};
use rustix::process::{Gid, Uid};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Component;
use tar::{Archive, Builder, EntryType, Header};

pub(super) fn reader(path: &Path, layer: &Descriptor) -> Result<Box<dyn Read>> {
    let file = File::open(path)?;
    match layer.media_type.as_str() {
        LAYER => Ok(Box::new(file)),
        LAYER_GZIP | DOCKER_LAYER_GZIP => Ok(Box::new(MultiGzDecoder::new(file))),
        media_type => bail!("unsupported layer type {media_type}"),
    }
}

fn relative(path: &Path) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            _ => bail!("invalid root-relative OCI path {}", path.display()),
        }
    }
    Ok(relative)
}

fn stat(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn lookup(path: &Path, rootless: bool) -> Result<Option<fs::Metadata>> {
    let metadata = stat(path)?;
    if rootless && metadata.is_some() {
        let basename = path.file_name().context("empty OCI path")?;
        let parent = path.parent().context("OCI path has no parent")?;
        // Compare the stored spelling after lookup succeeds. This detects case
        // and Unicode aliases according to the filesystem hosting the root.
        for entry in fs::read_dir(parent)? {
            if entry?.file_name() == basename {
                return Ok(metadata);
            }
        }
        bail!("OCI path aliases an existing entry: {}", path.display());
    }
    Ok(metadata)
}

// Extraction owns a private root throughout both passes. Reject symbolic link
// ancestors so the checked path never names an object outside this root.
fn directory(root: &Path, path: &Path, create: bool, rootless: bool) -> Result<Option<PathBuf>> {
    let mut position = root.to_path_buf();
    for part in path {
        position.push(part);
        match lookup(&position, rootless)? {
            Some(meta) => ensure!(
                meta.is_dir(),
                "OCI directory is not a real directory: {}",
                path.display()
            ),
            None if create => fs::create_dir(&position)?,
            None => return Ok(None),
        }
    }
    Ok(Some(position))
}

fn remove(path: &Path, rootless: bool) -> Result<()> {
    if let Some(meta) = lookup(path, rootless)? {
        if meta.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn remove_lower_entries(
    path: &Path,
    layer: &Descriptor,
    root: &Path,
    rootless: bool,
) -> Result<()> {
    let mut archive = Archive::new(reader(path, layer)?);
    for entry in archive.entries()? {
        let entry = entry?;
        let name = relative(&entry.path()?)?;
        let Some(basename) = name.file_name() else {
            continue;
        };
        let Some(whiteout) = basename.as_bytes().strip_prefix(b".wh.") else {
            continue;
        };
        ensure!(
            entry.header().entry_type().is_file() && entry.size() == 0,
            "invalid OCI whiteout {}",
            name.display()
        );
        let Some(parent) = directory(
            root,
            name.parent().unwrap_or(Path::new("")),
            false,
            rootless,
        )?
        else {
            continue;
        };
        if whiteout == b".wh..opq" {
            for child in fs::read_dir(parent)? {
                remove(&child?.path(), false)?;
            }
        } else {
            ensure!(
                !matches!(whiteout, b"" | b"." | b".."),
                "invalid OCI whiteout {}",
                name.display()
            );
            remove(&parent.join(OsStr::from_bytes(whiteout)), rootless)?;
        }
    }
    Ok(())
}

fn check_link(target: &Path, rootless: bool) -> Result<()> {
    if rootless {
        // Every link in a chain must stay below its containing directory.
        relative(target).context("Darwin OCI symbolic links must stay within their directory")?;
    }
    Ok(())
}

pub(super) fn apply(path: &Path, layer: &Descriptor, root: &Path, rootless: bool) -> Result<()> {
    remove_lower_entries(path, layer, root, rootless)?;
    let mut archive = Archive::new(reader(path, layer)?);
    let mut directories = BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = relative(&entry.path()?)?;
        let Some(basename) = name.file_name() else {
            ensure!(
                entry.header().entry_type().is_dir(),
                "OCI root entry must be a directory"
            );
            directories.insert(name, Attributes::from_header(entry.header(), rootless)?);
            continue;
        };
        if basename.as_bytes().starts_with(b".wh.") {
            continue;
        }
        let kind = entry.header().entry_type();
        let attributes = Attributes::from_header(entry.header(), rootless)?;
        let parent = directory(root, name.parent().unwrap_or(Path::new("")), true, rootless)?
            .context("cannot create OCI parent directories")?;
        let destination = parent.join(basename);
        if kind.is_dir() {
            if !lookup(&destination, rootless)?.is_some_and(|meta| meta.is_dir()) {
                remove(&destination, rootless)?;
                fs::create_dir(&destination)?;
            }
            directories.insert(name, attributes);
            continue;
        }
        directories.remove(&name);
        remove(&destination, rootless)?;
        if kind.is_file() {
            let mut file = File::create_new(&destination)?;
            io::copy(&mut entry, &mut file)?;
        } else if kind.is_symlink() {
            let target = entry
                .link_name()?
                .context("OCI symbolic link has no target")?;
            check_link(target.as_ref(), rootless)?;
            symlink(target.as_ref(), &destination)?;
        } else if kind.is_hard_link() {
            let target = relative(&entry.link_name()?.context("OCI hard link has no target")?)?;
            let basename = target
                .file_name()
                .context("OCI hard link target is empty")?;
            let parent = directory(
                root,
                target.parent().unwrap_or(Path::new("")),
                false,
                rootless,
            )?
            .context("OCI hard link target parent does not exist")?;
            let source = parent.join(basename);
            ensure!(
                lookup(&source, rootless)?.is_some_and(|meta| meta.is_file()),
                "OCI hard link target is not an existing regular file: {}",
                target.display()
            );
            fs::hard_link(source, &destination)?;
            continue;
        } else {
            bail!("unsupported OCI tar entry {:?} at {}", kind, name.display());
        }
        attributes.apply(&destination, kind.is_symlink(), rootless)?;
    }
    for (name, attr) in directories.into_iter().rev() {
        if name.as_os_str().is_empty() {
            attr.apply(root, false, rootless)?;
            continue;
        }
        let parent = directory(
            root,
            name.parent().unwrap_or(Path::new("")),
            false,
            rootless,
        )?
        .context("OCI layer removed a parent directory")?;
        let path = parent.join(name.file_name().context("empty OCI directory name")?);
        ensure!(
            lookup(&path, rootless)?.is_some_and(|meta| meta.is_dir()),
            "OCI layer replaced a parent directory"
        );
        attr.apply(&path, false, rootless)?;
    }
    Ok(())
}

#[derive(Eq, PartialEq)]
struct Attributes {
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: i64,
}

impl Attributes {
    fn from_header(header: &Header, rootless: bool) -> Result<Self> {
        Ok(Self {
            mode: mode(header.mode()?, rootless)?,
            uid: u32::try_from(header.uid()?)?,
            gid: u32::try_from(header.gid()?)?,
            mtime: i64::try_from(header.mtime()?)?,
        })
    }

    fn from_metadata(meta: &fs::Metadata, rootless: bool) -> Result<Self> {
        let (uid, gid) = if rootless {
            (0, 0)
        } else {
            (meta.uid(), meta.gid())
        };
        Ok(Self {
            mode: mode(meta.mode(), rootless)?,
            uid,
            gid,
            mtime: meta.mtime(),
        })
    }

    fn apply(&self, path: &Path, link: bool, rootless: bool) -> Result<()> {
        if !rootless {
            let meta = fs::symlink_metadata(path)?;
            if (meta.uid(), meta.gid()) != (self.uid, self.gid) {
                ensure!(
                    self.uid != u32::MAX && self.gid != u32::MAX,
                    "invalid owner in OCI archive"
                );
                chownat(
                    CWD,
                    path,
                    Some(Uid::from_raw(self.uid)),
                    Some(Gid::from_raw(self.gid)),
                    AtFlags::SYMLINK_NOFOLLOW,
                )?;
            }
        }
        if !link {
            fs::set_permissions(path, fs::Permissions::from_mode(self.mode))?;
        }
        let times = Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: Timespec {
                tv_sec: self.mtime,
                tv_nsec: 0,
            },
        };
        utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(())
    }

    fn header(&self, kind: EntryType, size: u64) -> Result<Header> {
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(self.mode);
        header.set_uid(self.uid.into());
        header.set_gid(self.gid.into());
        header.set_mtime(
            u64::try_from(self.mtime).context("negative OCI layer timestamps are unsupported")?,
        );
        Ok(header)
    }
}

fn mode(mode: u32, rootless: bool) -> Result<u32> {
    ensure!(
        !rootless || mode & 0o6000 == 0,
        "set-ID mode in Darwin OCI layer"
    );
    Ok(mode & 0o7777)
}

#[derive(Eq, PartialEq)]
enum Data {
    Directory,
    File { digest: String, size: u64 },
    Symlink(PathBuf),
    HardLink(PathBuf),
}

#[derive(Eq, PartialEq)]
struct Node {
    attributes: Attributes,
    data: Data,
}

fn snapshot(root: &Path, rootless: bool) -> Result<BTreeMap<PathBuf, Node>> {
    let meta = fs::symlink_metadata(root)?;
    ensure!(meta.is_dir(), "invalid root for OCI snapshot");
    let mut nodes = BTreeMap::from([(
        PathBuf::new(),
        Node {
            attributes: Attributes::from_metadata(&meta, rootless)?,
            data: Data::Directory,
        },
    )]);
    walk(
        root,
        Path::new(""),
        meta.dev(),
        rootless,
        &mut nodes,
        &mut HashMap::new(),
    )?;
    Ok(nodes)
}

fn walk(
    root: &Path,
    directory: &Path,
    device: u64,
    rootless: bool,
    nodes: &mut BTreeMap<PathBuf, Node>,
    inodes: &mut HashMap<u64, PathBuf>,
) -> Result<()> {
    let mut paths = fs::read_dir(root.join(directory))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort_unstable();
    for name in paths {
        ensure!(
            !name.as_bytes().starts_with(b".wh."),
            "reserved OCI whiteout filename {name:?}"
        );
        let path = directory.join(name);
        let full = root.join(&path);
        let meta = fs::symlink_metadata(&full)?;
        ensure!(
            meta.dev() == device,
            "refusing to snapshot mounted filesystem at {}",
            path.display()
        );
        let data = if meta.is_dir() {
            walk(root, &path, device, rootless, nodes, inodes)?;
            Data::Directory
        } else if meta.is_symlink() {
            let target = fs::read_link(&full)?;
            check_link(&target, rootless)?;
            Data::Symlink(target)
        } else if meta.is_file() {
            if let Some(original) = inodes.get(&meta.ino()) {
                Data::HardLink(original.clone())
            } else {
                if meta.nlink() > 1 {
                    inodes.insert(meta.ino(), path.clone());
                }
                Data::File {
                    digest: digest_reader(File::open(full)?)?,
                    size: meta.len(),
                }
            }
        } else {
            bail!(
                "unsupported file type in OCI snapshot at {}",
                path.display()
            );
        };
        nodes.insert(
            path,
            Node {
                attributes: Attributes::from_metadata(&meta, rootless)?,
                data,
            },
        );
    }
    Ok(())
}

pub(super) struct Delta {
    pub(super) file: NamedTempFile,
    pub(super) descriptor: Descriptor,
    pub(super) diff_id: String,
}

pub(super) fn diff(
    before: &Path,
    after: &Path,
    scratch: &Path,
    rootless: bool,
) -> Result<Option<Delta>> {
    let old = snapshot(before, rootless)?;
    let new = snapshot(after, rootless)?;
    let deleted: BTreeSet<_> = old
        .iter()
        .filter_map(|(path, node)| match new.get(path) {
            Some(new_node)
                if std::mem::discriminant(&new_node.data) == std::mem::discriminant(&node.data) =>
            {
                None
            }
            Some(new_node)
                if matches!(
                    (&node.data, &new_node.data),
                    (
                        Data::File { .. } | Data::HardLink(_),
                        Data::File { .. } | Data::HardLink(_)
                    )
                ) =>
            {
                None
            }
            _ => Some(path.as_path()),
        })
        .collect();
    let mut changed: BTreeSet<_> = new
        .iter()
        .filter_map(|(path, node)| (old.get(path) != Some(node)).then_some(path.as_path()))
        .collect();
    for (path, node) in &new {
        if let Data::HardLink(target) = &node.data
            && changed.contains(target.as_path())
        {
            changed.insert(path);
        }
    }
    if deleted.is_empty() && changed.is_empty() {
        return Ok(None);
    }
    let mut tar = NamedTempFile::new_in(scratch)?;
    {
        let mut archive = Builder::new(tar.as_file_mut());
        for path in deleted.iter().filter(|path| {
            !path
                .ancestors()
                .skip(1)
                .any(|parent| deleted.contains(parent))
        }) {
            let mut name = b".wh.".to_vec();
            name.extend_from_slice(
                path.file_name()
                    .context("cannot delete root in OCI layer")?
                    .as_bytes(),
            );
            let whiteout = path.with_file_name(OsString::from_vec(name));
            let attributes = Attributes {
                mode: 0,
                uid: 0,
                gid: 0,
                mtime: 0,
            };
            archive.append_data(
                &mut attributes.header(EntryType::Regular, 0)?,
                whiteout,
                io::empty(),
            )?;
        }
        for path in changed {
            let node = &new[path];
            match &node.data {
                Data::Directory => archive.append_data(
                    &mut node.attributes.header(EntryType::Directory, 0)?,
                    if path.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        path
                    },
                    io::empty(),
                )?,
                Data::File { size, .. } => archive.append_data(
                    &mut node.attributes.header(EntryType::Regular, *size)?,
                    path,
                    File::open(after.join(path))?,
                )?,
                Data::Symlink(target) => archive.append_link(
                    &mut node.attributes.header(EntryType::Symlink, 0)?,
                    path,
                    target,
                )?,
                Data::HardLink(target) => archive.append_link(
                    &mut node.attributes.header(EntryType::Link, 0)?,
                    path,
                    target,
                )?,
            }
        }
        archive.finish()?;
    }
    tar.flush()?;
    let diff_id = digest_reader(tar.reopen()?)?;
    let mut compressed = NamedTempFile::new_in(scratch)?;
    let mut gzip = GzEncoder::new(compressed.as_file_mut(), Compression::default());
    io::copy(&mut tar.reopen()?, &mut gzip)?;
    gzip.finish()?;
    let descriptor = Descriptor {
        media_type: LAYER_GZIP.into(),
        digest: digest_reader(compressed.reopen()?)?,
        size: compressed.as_file().metadata()?.len(),
    };
    Ok(Some(Delta {
        file: compressed,
        descriptor,
        diff_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_layer() -> Descriptor {
        Descriptor {
            media_type: LAYER.into(),
            digest: String::new(),
            size: 0,
        }
    }

    #[test]
    fn diff_removes_subtrees_and_preserves_hard_link_changes() -> Result<()> {
        let before = tempfile::tempdir()?;
        let after = tempfile::tempdir()?;
        for root in [before.path(), after.path()] {
            fs::write(root.join("a"), b"old")?;
            fs::hard_link(root.join("a"), root.join("b"))?;
            fs::create_dir(root.join("obsolete"))?;
            fs::write(root.join("obsolete/child"), b"old")?;
        }
        fs::write(after.path().join("a"), b"new")?;
        fs::remove_dir_all(after.path().join("obsolete"))?;
        fs::set_permissions(after.path().join("a"), fs::Permissions::from_mode(0o751))?;
        symlink("/bin/sh", after.path().join("link"))?;
        let delta = diff(
            before.path(),
            after.path(),
            before.path().parent().unwrap(),
            false,
        )?
        .unwrap();
        verify_diff_id(delta.file.path(), &delta.descriptor, &delta.diff_id)?;
        apply(delta.file.path(), &delta.descriptor, before.path(), false)?;
        assert_eq!(fs::read(before.path().join("a"))?, b"new");
        assert_eq!(fs::read(before.path().join("b"))?, b"new");
        assert!(!before.path().join("obsolete").exists());
        assert_eq!(
            fs::read_link(before.path().join("link"))?,
            Path::new("/bin/sh")
        );
        let meta = fs::metadata(before.path().join("a"))?;
        assert_eq!(meta.permissions().mode() & 0o777, 0o751);
        assert_eq!(meta.ino(), fs::metadata(before.path().join("b"))?.ino());
        Ok(())
    }

    #[test]
    fn layer_cannot_write_through_image_symlink() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        symlink(outside.path(), root.path().join("link"))?;
        let mut file = NamedTempFile::new()?;
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(3);
        header.set_mode(0o644);
        let mut archive = Builder::new(&mut file);
        archive.append_data(&mut header, "link/file", &b"bad"[..])?;
        archive.finish()?;
        drop(archive);
        let descriptor = Descriptor {
            media_type: LAYER.into(),
            digest: String::new(),
            size: 0,
        };
        assert!(apply(file.path(), &descriptor, root.path(), false).is_err());
        assert!(!outside.path().join("file").exists());
        Ok(())
    }

    #[test]
    fn darwin_layer_keeps_local_ownership() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut file = NamedTempFile::new()?;
        let mut archive = Builder::new(&mut file);
        let attributes = Attributes {
            mode: 0o751,
            uid: 44000,
            gid: 44000,
            mtime: 1,
        };
        archive.append_data(
            &mut attributes.header(EntryType::Regular, 2)?,
            "tool",
            &b"ok"[..],
        )?;
        archive.append_link(
            &mut attributes.header(EntryType::Symlink, 0)?,
            "link",
            "tool",
        )?;
        archive.into_inner()?;
        apply(file.path(), &test_layer(), root.path(), true)?;
        let tool = root.path().join("tool");
        let metadata = fs::metadata(&tool)?;
        assert_eq!(metadata.uid(), rustix::process::geteuid().as_raw());
        assert_eq!(metadata.mode() & 0o7777, 0o751);
        assert_eq!(fs::read(root.path().join("link"))?, b"ok");
        Ok(())
    }

    #[test]
    fn darwin_layer_rejects_set_id_special_files_and_escaping_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let attributes = Attributes {
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 0,
        };
        for (kind, mode, target) in [
            (EntryType::Regular, 0o4755, None),
            (EntryType::Regular, 0o2755, None),
            (EntryType::Fifo, 0o755, None),
            (EntryType::Symlink, 0o755, Some("/bin/sh")),
            (EntryType::Symlink, 0o755, Some("../escape")),
        ] {
            let mut file = NamedTempFile::new()?;
            let mut header = attributes.header(kind, 0)?;
            header.set_mode(mode);
            let mut archive = Builder::new(&mut file);
            if let Some(target) = target {
                archive.append_link(&mut header, "item", target)?;
            } else {
                archive.append_data(&mut header, "item", io::empty())?;
            }
            archive.into_inner()?;
            assert!(apply(file.path(), &test_layer(), root.path(), true).is_err());
            assert!(stat(&root.path().join("item"))?.is_none());
        }
        Ok(())
    }

    #[test]
    fn darwin_layer_checks_aliases_using_the_destination_filesystem() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("Work"))?;
        fs::write(root.path().join("Work/file"), b"existing")?;
        let case_insensitive = root.path().join("work").is_dir();
        for entry in [".wh.work", "work/new"] {
            let mut file = NamedTempFile::new()?;
            let mut archive = Builder::new(&mut file);
            let attributes = Attributes {
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 0,
            };
            archive.append_data(
                &mut attributes.header(EntryType::Regular, 0)?,
                entry,
                io::empty(),
            )?;
            archive.into_inner()?;
            let result = apply(file.path(), &test_layer(), root.path(), true);
            if case_insensitive {
                assert!(result.unwrap_err().to_string().contains("aliases"));
            } else {
                result?;
            }
            assert_eq!(fs::read(root.path().join("Work/file"))?, b"existing");
        }
        Ok(())
    }
}
