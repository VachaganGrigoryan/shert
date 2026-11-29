use super::*;
use std::{path::Component, process::Command};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MountSpec {
    source: Source,
    target: PathBuf,
    read_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Bind(PathBuf),
    Volume { name: String, copy: bool },
    Tmpfs { size: Option<u64> },
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Mounted {
    target: PathBuf,
    created: Vec<(PathBuf, bool)>,
    kind: String,
    source: Option<PathBuf>,
    fsid: Option<[i32; 2]>,
    parent_times: Option<ParentTimes>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParentTimes {
    path: PathBuf,
    atime: i64,
    atime_nsec: i64,
    mtime: i64,
    mtime_nsec: i64,
}

impl MountSpec {
    pub fn parse_mount(spec: &str) -> Result<Self> {
        let mut kind = None;
        let mut source = None;
        let mut target = None;
        let mut read_only = false;
        let mut copy = true;
        for item in spec.split(',') {
            match item.split_once('=') {
                Some(("type", value)) if kind.is_none() => kind = Some(value),
                Some(("src" | "source", value)) if source.is_none() => source = Some(value),
                Some(("dst" | "target" | "destination", value)) if target.is_none() => {
                    target = Some(PathBuf::from(value));
                }
                None if matches!(item, "ro" | "readonly") => read_only = true,
                None if item == "volume-nocopy" => copy = false,
                _ => bail!("unsupported --mount option {item:?}"),
            }
        }
        let target = target.context("--mount requires a target")?;
        let source = source.context("--mount requires a source")?;
        match kind {
            Some("bind") if copy => Self::bind(source.into(), target, read_only),
            None | Some("volume") => Self::named(source, target, read_only, copy),
            _ => bail!("unsupported --mount type or option"),
        }
    }

    pub fn parse_volume(spec: &str) -> Result<Self> {
        let mut fields = spec.split(':');
        let source = fields.next().context("-v requires a source")?;
        let target = fields.next().context("-v requires a target")?.into();
        let mut read_only = false;
        let mut copy = true;
        if let Some(options) = fields.next() {
            for option in options.split(',') {
                match option {
                    "ro" => read_only = true,
                    "rw" => read_only = false,
                    "nocopy" => copy = false,
                    _ => bail!("unsupported -v option {option:?}"),
                }
            }
        }
        ensure!(fields.next().is_none(), "invalid -v value");
        if source.starts_with('/') || source.starts_with('.') {
            ensure!(copy, "-v nocopy requires a named volume");
            Self::bind(source.into(), target, read_only)
        } else {
            Self::named(source, target, read_only, copy)
        }
    }

    pub fn named(name: &str, target: PathBuf, read_only: bool, copy: bool) -> Result<Self> {
        validate_name(name)?;
        Self::new(
            Source::Volume {
                name: name.into(),
                copy,
            },
            target,
            read_only,
        )
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn volume_name(&self) -> Option<&str> {
        match &self.source {
            Source::Volume { name, .. } => Some(name),
            _ => None,
        }
    }

    pub fn bind_source(&self) -> Option<&Path> {
        match &self.source {
            Source::Bind(path) => Some(path),
            _ => None,
        }
    }

    pub fn bind(source: PathBuf, target: PathBuf, read_only: bool) -> Result<Self> {
        let source = source.canonicalize().context("resolve bind mount source")?;
        let metadata = fs::symlink_metadata(&source)?;
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "bind source must be a file or directory"
        );
        Self::new(Source::Bind(source), target, read_only)
    }

    pub fn tmpfs(target: PathBuf) -> Result<Self> {
        Self::new(Source::Tmpfs { size: None }, target, false)
    }

    pub fn tmpfs_sized(target: PathBuf, size: u64) -> Result<Self> {
        ensure!(size > 0, "tmpfs size must be positive");
        Self::new(Source::Tmpfs { size: Some(size) }, target, false)
    }

    fn new(source: Source, target: PathBuf, read_only: bool) -> Result<Self> {
        let target = normalize_target(&target)?;
        Ok(Self {
            source,
            target,
            read_only,
        })
    }
}

fn normalize_target(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "mount target must be absolute");
    let mut target = PathBuf::from("/");
    for component in path.components().skip(1) {
        match component {
            Component::Normal(name) => target.push(name),
            _ => bail!("mount target contains an invalid component"),
        }
    }
    ensure!(
        target != Path::new("/")
            && !target.starts_with("/dev")
            && !Path::new("/etc/resolv.conf").starts_with(&target)
            && !target.starts_with("/etc/resolv.conf"),
        "mount target overlaps an engine-managed path"
    );
    Ok(target)
}

pub fn validate_mounts(specs: &[MountSpec]) -> Result<()> {
    for (index, spec) in specs.iter().enumerate() {
        ensure!(
            normalize_target(&spec.target)? == spec.target,
            "invalid mount target"
        );
        for prior in &specs[..index] {
            ensure!(
                !spec.target.starts_with(&prior.target) && !prior.target.starts_with(&spec.target),
                "overlapping mount targets"
            );
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 63
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')),
        "invalid volume name {name:?}"
    );
    Ok(())
}

fn volumes(root: &Path) -> Result<PathBuf> {
    let directory = root.join("volumes");
    match create_private(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    require_exact_entry(root, "volumes".as_ref())?;
    check_private(&directory)?;
    Ok(directory)
}

pub(super) fn lock(root: &Path) -> Result<File> {
    let volume_path = volumes(root)?;
    let lock = open_lock(&volume_path.join(".lock"), true)?;
    lock.lock()?;
    Ok(lock)
}

fn ensure_volume(root: &Path, name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    let directory = volumes(root)?;
    let volume = directory.join(name);
    match create_private(&volume) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    require_exact_entry(&directory, name.as_ref())?;
    check_private(&volume)?;
    let data = volume.join("data");
    match fs::create_dir(&data) {
        Ok(()) => {
            File::open(&volume)?.sync_all()?;
            File::open(&directory)?.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    ensure!(
        fs::symlink_metadata(&data)?.is_dir(),
        "invalid volume data path"
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    require_exact_entry(&volume, "data".as_ref())?;
    Ok(data)
}

pub fn volume_create(root: &Path, name: &str) -> Result<()> {
    let _lock = lock(root)?;
    ensure_volume(root, name)?;
    Ok(())
}

#[derive(Debug)]
pub struct VolumeInfo {
    pub name: String,
    pub mountpoint: PathBuf,
    pub metadata: ResourceMetadata,
}

pub fn volume_create_with(
    root: &Path,
    name: &str,
    metadata: ResourceMetadata,
) -> Result<VolumeInfo> {
    validate_name(name)?;
    let _lock = lock(root)?;
    let parent = volumes(root)?;
    let destination = parent.join(name);
    if fs::symlink_metadata(&destination).is_ok() {
        let info = info_unlocked(root, name)?;
        ensure!(
            info.metadata == metadata,
            "volume {name} exists with incompatible ownership or labels"
        );
        return Ok(info);
    }
    use std::os::unix::fs::PermissionsExt;
    let temporary = tempfile::Builder::new()
        .prefix(".creating-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&parent)?;
    check_private(temporary.path())?;
    fs::create_dir(temporary.path().join("data"))?;
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(temporary.path().join("metadata.json"))?;
    serde_json::to_writer(&file, &metadata)?;
    file.sync_all()?;
    File::open(temporary.path())?.sync_all()?;
    fs::rename(temporary.path(), &destination)?;
    File::open(&parent)?.sync_all()?;
    Ok(VolumeInfo {
        name: name.into(),
        mountpoint: destination.join("data"),
        metadata,
    })
}

pub fn volume_info(root: &Path, name: &str) -> Result<VolumeInfo> {
    let _lock = lock(root)?;
    info_unlocked(root, name)
}

fn info_unlocked(root: &Path, name: &str) -> Result<VolumeInfo> {
    let data = mountpoint(root, name)?;
    let path = volumes(root)?.join(name).join("metadata.json");
    let metadata = match File::open(path) {
        Ok(file) => serde_json::from_reader(file)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => ResourceMetadata::default(),
        Err(error) => return Err(error.into()),
    };
    Ok(VolumeInfo {
        name: name.into(),
        mountpoint: data,
        metadata,
    })
}

pub fn volume_infos(root: &Path) -> Result<Vec<VolumeInfo>> {
    let _lock = lock(root)?;
    let mut result = Vec::new();
    for entry in fs::read_dir(volumes(root)?)? {
        let entry = entry?;
        if let Some(name) = entry
            .file_name()
            .to_str()
            .filter(|name| !name.starts_with('.'))
        {
            result.push(info_unlocked(root, name)?);
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}

pub fn volume_inspect(root: &Path, name: &str) -> Result<serde_json::Value> {
    let _lock = lock(root)?;
    inspect_unlocked(root, name)
}

fn inspect_unlocked(root: &Path, name: &str) -> Result<serde_json::Value> {
    let data = mountpoint(root, name)?;
    Ok(serde_json::json!({"name": name, "mountpoint": data}))
}

fn mountpoint(root: &Path, name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    let directory = volumes(root)?;
    let volume = directory.join(name);
    check_private(&volume)?;
    let data = volume.join("data");
    ensure!(
        fs::symlink_metadata(&data)?.is_dir(),
        "invalid volume data path"
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        require_exact_entry(&directory, name.as_ref())?;
        require_exact_entry(&volume, "data".as_ref())?;
    }
    Ok(data)
}

pub fn volume_ls(root: &Path) -> Result<serde_json::Value> {
    let _lock = lock(root)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(volumes(root)?)? {
        if let Some(name) = entry?.file_name().to_str().filter(|n| !n.starts_with('.')) {
            entries.push(inspect_unlocked(root, name)?);
        }
    }
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(entries.into())
}

pub fn volume_rm(root: &Path, name: &str) -> Result<()> {
    remove_volume(root, name, None)
}

pub fn volume_rm_owned(root: &Path, name: &str, owner: &str) -> Result<()> {
    remove_volume(root, name, Some(owner))
}

fn remove_volume(root: &Path, name: &str, owner: Option<&str>) -> Result<()> {
    let _lock = lock(root)?;
    let volume_info = info_unlocked(root, name)?;
    ensure!(
        owner.is_none() || volume_info.metadata.owner.as_deref() == owner,
        "volume {name} belongs to another owner"
    );
    let instances = instances_directory(root)?;
    let _registration = registration_lock(&instances)?;
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename.to_str().filter(|n| valid_id(n)) else {
            continue;
        };
        let state = Record::read(&entry.path(), id)?;
        if let Some(launch) = state.launch {
            ensure!(
                !launch.mounts.iter().any(
                    |m| matches!(&m.source, Source::Volume { name: used, .. } if used == name)
                ),
                "volume {name} is in use by container {id}"
            );
        }
    }
    let directory = volumes(root)?;
    let volume = directory.join(name);
    ensure!(
        host::mounts_in(&volume)?.is_empty() && !mount_source_active(&volume.join("data"))?,
        "volume contains an active mount"
    );
    host::clear_flags(&volume)?;
    let tombstone = directory.join(format!(".removed-{}", random_id()?));
    fs::rename(volume, &tombstone)?;
    File::open(&directory)?.sync_all()?;
    fs::remove_dir_all(tombstone)?;
    Ok(())
}

pub(super) fn prepare_references(root: &Path, specs: &[MountSpec]) -> Result<()> {
    for spec in specs {
        if let Source::Volume { name, .. } = &spec.source {
            ensure_volume(root, name)?;
        }
    }
    Ok(())
}

#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), test))]
pub(super) fn validate_darwin_mounts(specs: &[MountSpec]) -> Result<()> {
    validate_mounts(specs)?;
    let mut modes = BTreeMap::new();
    for spec in specs {
        let name = spec
            .volume_name()
            .context("Darwin requires named volumes")?;
        validate_name(name)?;
        if let Some(previous) = modes.insert(name, spec.read_only) {
            ensure!(
                previous == spec.read_only,
                "Darwin cannot mount volume {name} with mixed read-only and writable access"
            );
        }
    }
    Ok(())
}

#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), test))]
pub(super) fn darwin_mounts(
    root: &Path,
    rootfs: &Path,
    specs: &[MountSpec],
) -> Result<Vec<(PathBuf, bool)>> {
    validate_darwin_mounts(specs)?;
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(
        root.canonicalize()? == root
            && rootfs.canonicalize()? == rootfs
            && fs::symlink_metadata(rootfs)?.is_dir()
            && rootfs != root
            && rootfs.starts_with(root),
        "invalid Darwin volume attachment root"
    );
    let _lock = lock(root)?;
    specs
        .iter()
        .map(|spec| {
            let name = spec
                .volume_name()
                .context("Darwin requires named volumes")?;
            let source = ensure_volume(root, name)?;
            ensure!(
                source.canonicalize()? == source
                    && !source.starts_with(rootfs)
                    && !rootfs.starts_with(&source),
                "unexpected Darwin volume source path"
            );
            attach_darwin_volume(rootfs, spec.target.strip_prefix("/")?, &source)?;
            Ok((source, spec.read_only))
        })
        .collect()
}

#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), test))]
fn require_exact_entry(parent: &Path, name: &std::ffi::OsStr) -> Result<()> {
    for entry in fs::read_dir(parent)? {
        if entry?.file_name() == name {
            return Ok(());
        }
    }
    bail!(
        "path aliases an existing entry: {}",
        parent.join(name).display()
    )
}

#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), test))]
fn attach_darwin_volume(rootfs: &Path, target: &Path, source: &Path) -> Result<()> {
    let mut parent = rootfs.to_owned();
    let mut components = target.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        let path = parent.join(name);
        let last = components.peek().is_none();
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                require_exact_entry(&parent, name)?;
                if last && metadata.is_symlink() {
                    ensure!(
                        fs::read_link(&path)? == source,
                        "Darwin volume target links to a different path: {}",
                        path.display()
                    );
                    return Ok(());
                }
                ensure!(
                    metadata.is_dir(),
                    "Darwin volume target is not a real directory: {}",
                    path.display()
                );
                if last {
                    // Removing a directory directly also checks emptiness before
                    // replacing it. Darwin preview volumes start with store data.
                    fs::remove_dir(&path).with_context(|| {
                        format!("Darwin volume target must be empty: {}", path.display())
                    })?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !last {
                    fs::create_dir(&path)?;
                }
            }
            Err(error) => return Err(error.into()),
        }
        if last {
            return Ok(std::os::unix::fs::symlink(source, path)?);
        }
        parent = path;
    }
    bail!("invalid Darwin volume target")
}

pub(super) fn apply(
    directory: &Path,
    rootfs: &Path,
    action: &File,
    state: &mut Record,
    specs: &[MountSpec],
) -> Result<()> {
    validate_mounts(specs)?;
    let root = directory
        .parent()
        .and_then(Path::parent)
        .context("invalid runtime directory")?;
    for spec in specs {
        let _volume_lock = if matches!(spec.source, Source::Volume { .. }) {
            Some(lock(root)?)
        } else {
            None
        };
        let target = rootfs.join(spec.target.strip_prefix("/")?);
        let (source, kind, size) = match &spec.source {
            Source::Bind(path) => {
                ensure!(path.canonicalize()? == *path, "bind source path changed");
                let metadata = fs::symlink_metadata(path)?;
                ensure!(
                    metadata.is_dir() || metadata.is_file(),
                    "bind source type changed"
                );
                ensure!(
                    !path.starts_with(rootfs) && !rootfs.starts_with(path),
                    "bind source overlaps the container rootfs"
                );
                (Some(path.clone()), "nullfs", None)
            }
            Source::Volume { name, .. } => (Some(ensure_volume(root, name)?), "nullfs", None),
            Source::Tmpfs { size } => (None, "tmpfs", *size),
        };
        let is_file = source.as_deref().is_some_and(Path::is_file);
        let created = mount_path(rootfs, &target, is_file)?;
        if let Source::Volume { name, copy } = &spec.source {
            seed_volume(
                root,
                name,
                source.as_deref().context("missing volume source")?,
                &target,
                *copy,
            )?;
        }
        let parent_times = if state.kind == Kind::Build {
            created
                .first()
                .map(|(path, _)| -> Result<_> {
                    let parent = path.parent().context("invalid mount target")?;
                    let meta = fs::symlink_metadata(parent)?;
                    Ok(ParentTimes {
                        path: parent.to_owned(),
                        atime: meta.atime(),
                        atime_nsec: meta.atime_nsec(),
                        mtime: meta.mtime(),
                        mtime_nsec: meta.mtime_nsec(),
                    })
                })
                .transpose()?
        } else {
            None
        };
        state.mounts.push(Mounted {
            target: target.clone(),
            created: if state.kind == Kind::Build {
                created.clone()
            } else {
                Vec::new()
            },
            kind: kind.into(),
            source: source.clone(),
            fsid: None,
            parent_times,
        });
        state.save(directory)?;
        for (path, is_file) in created {
            if is_file {
                OpenOptions::new().create_new(true).write(true).open(path)?;
            } else {
                fs::create_dir(path)?;
            }
        }
        host::mount_volume(source.as_deref(), &target, spec.read_only, size, action)?;
        let Some(mount) = host::mounts_in(rootfs)?
            .into_iter()
            .find(|entry| entry.path == target)
        else {
            bail!("could not verify mount at {}", target.display());
        };
        ensure!(
            mount.kind == kind && source.as_ref().is_none_or(|p| mount.source == *p),
            "unexpected mount identity"
        );
        state
            .mounts
            .last_mut()
            .context("mount journal unavailable")?
            .fsid = Some(mount.fsid);
        state.save(directory)?;
    }
    Ok(())
}

fn mount_path(root: &Path, target: &Path, is_file: bool) -> Result<Vec<(PathBuf, bool)>> {
    let mut prefix = root.to_owned();
    let mut created = Vec::new();
    for component in target.strip_prefix(root)?.components() {
        prefix.push(component);
        let file = prefix == target && is_file;
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if (file && meta.is_file()) || (!file && meta.is_dir()) => {}
            Ok(_) => bail!("mount path has an unexpected type: {}", prefix.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                created.push((prefix.clone(), file))
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(created)
}

fn seed_volume(root: &Path, name: &str, data: &Path, target: &Path, copy: bool) -> Result<()> {
    let volume = volumes(root)?.join(name);
    let marker = volume.join("initialized");
    if marker.try_exists()? {
        return Ok(());
    }
    if copy && data.read_dir()?.next().transpose()?.is_none() && target.is_dir() {
        let staging = tempfile::tempdir_in(&volume)?;
        let staged = staging.path().join("data");
        let status = Command::new("/bin/cp")
            .args(["-a"])
            .arg(target)
            .arg(&staged)
            .status()?;
        ensure!(status.success(), "could not seed volume {name}");
        fs::rename(&staged, data)?;
    }
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(marker)?;
    file.sync_all()?;
    File::open(volume)?.sync_all()?;
    Ok(())
}

pub(super) fn cleanup(
    directory: &Path,
    rootfs: &Path,
    action: &File,
    state: &mut Record,
) -> Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    if state.mounts.is_empty() {
        return Ok(());
    }
    host::ensure_no_jails(rootfs)?;
    while let Some(record) = state.mounts.last() {
        ensure!(
            record.target.starts_with(rootfs) && record.target != rootfs,
            "invalid mount journal target"
        );
        let mounts = host::mounts_in(rootfs)?;
        let mut matching = mounts.iter().filter(|mount| mount.path == record.target);
        if let Some(mount) = matching.next() {
            ensure!(
                matching.next().is_none()
                    && mount.kind == record.kind
                    && record.source.as_ref().is_none_or(|p| mount.source == *p)
                    && record.fsid.is_none_or(|id| mount.fsid == id),
                "mount at {} has different ownership",
                record.target.display()
            );
            let expected_file = fs::symlink_metadata(&record.target)?.is_file();
            ensure!(
                mount_path(rootfs, &record.target, expected_file)?.is_empty(),
                "mount target changed before unmount"
            );
            host::unmount_devfs(&record.target, action)?;
        }
        for (path, is_file) in record.created.iter().rev() {
            ensure!(
                record.target.starts_with(path) && path.starts_with(rootfs) && path != rootfs,
                "invalid mount cleanup path"
            );
            if !mount_path(rootfs, path, *is_file)?.is_empty() {
                continue;
            }
            let removed = if *is_file {
                fs::remove_file(path)
            } else {
                fs::remove_dir(path)
            };
            match removed {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(parent) = &record.parent_times
            && mount_path(rootfs, &parent.path, false)?.is_empty()
        {
            let times = Timestamps {
                last_access: Timespec {
                    tv_sec: parent.atime,
                    tv_nsec: parent.atime_nsec as _,
                },
                last_modification: Timespec {
                    tv_sec: parent.mtime,
                    tv_nsec: parent.mtime_nsec as _,
                },
            };
            utimensat(CWD, &parent.path, &times, AtFlags::SYMLINK_NOFOLLOW)?;
        }
        state.mounts.pop();
        state.save(directory)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn rejects_overlapping_and_reserved_paths() -> Result<()> {
        let outer = MountSpec::parse_volume("data:/data")?;
        let inner = MountSpec::parse_volume("nested:/data/nested")?;
        assert!(validate_mounts(&[outer, inner]).is_err());
        for path in ["/", "/dev/shm", "/etc", "/etc/resolv.conf", "/ok/../escape"] {
            assert!(MountSpec::tmpfs(path.into()).is_err(), "accepted {path}");
        }
        Ok(())
    }

    #[test]
    fn mount_destinations_must_not_follow_symlinks() -> Result<()> {
        let area = tempfile::tempdir()?;
        let root = area.path().join("root");
        let outside = area.path().join("outside");
        fs::create_dir(&root)?;
        fs::create_dir(&outside)?;
        symlink(&outside, root.join("alias"))?;
        assert!(mount_path(&root, &root.join("alias/escape"), false).is_err());
        assert_eq!(mount_path(&root, &root.join("new/target"), true)?.len(), 2);
        Ok(())
    }

    #[test]
    fn darwin_named_volume_survives_rootfs_recreation() -> Result<()> {
        let area = tempfile::tempdir()?;
        let root = area.path().canonicalize()?;
        let rootfs = root.join("rootfs");
        let target = rootfs.join("work/state");
        fs::create_dir_all(&target)?;
        let specs = [MountSpec::parse_volume("data:/work/state:ro")?];
        let sources = darwin_mounts(&root, &rootfs, &specs)?;
        assert_eq!(sources, [(root.join("volumes/data/data"), true)]);
        assert_eq!(fs::read_link(&target)?, sources[0].0);
        fs::write(sources[0].0.join("counter"), "1")?;
        assert_eq!(darwin_mounts(&root, &rootfs, &specs)?, sources);

        fs::remove_dir_all(&rootfs)?;
        fs::create_dir(&rootfs)?;
        assert_eq!(darwin_mounts(&root, &rootfs, &specs)?, sources);
        assert_eq!(fs::read_to_string(target.join("counter"))?, "1");
        Ok(())
    }

    #[test]
    fn darwin_rejects_unscoped_mounts_and_target_aliases() -> Result<()> {
        let area = tempfile::tempdir()?;
        let root = area.path().canonicalize()?;
        let rootfs = root.join("rootfs");
        let outside = root.join("outside");
        fs::create_dir(&rootfs)?;
        fs::create_dir(&outside)?;
        symlink(&outside, rootfs.join("alias"))?;
        fs::create_dir(rootfs.join("Data"))?;
        fs::write(rootfs.join("Data/keep"), "original")?;
        fs::create_dir(rootfs.join("Empty"))?;

        for spec in [
            MountSpec::bind(outside.clone(), "/data".into(), false)?,
            MountSpec::tmpfs("/tmp".into())?,
            MountSpec::parse_volume("data:/alias")?,
            MountSpec::parse_volume("data:/alias/state")?,
            MountSpec::parse_volume("data:/Data")?,
        ] {
            assert!(darwin_mounts(&root, &rootfs, &[spec]).is_err());
        }
        if rootfs.join("empty").is_dir() {
            let alias = MountSpec::parse_volume("data:/empty")?;
            assert!(darwin_mounts(&root, &rootfs, &[alias]).is_err());
            assert!(fs::symlink_metadata(rootfs.join("Empty"))?.is_dir());
        }
        assert!(
            validate_darwin_mounts(&[
                MountSpec::parse_volume("data:/state:ro")?,
                MountSpec::parse_volume("data:/other:rw")?,
            ])
            .is_err()
        );
        assert!(fs::read_dir(&outside)?.next().is_none());
        assert_eq!(fs::read_to_string(rootfs.join("Data/keep"))?, "original");
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn darwin_volume_management_rejects_casefold_aliases() -> Result<()> {
        let area = tempfile::tempdir()?;
        let root = area.path().canonicalize()?;
        volume_create(&root, "Data")?;
        if root.join("volumes/data").exists() {
            assert!(volume_create(&root, "data").is_err());
            assert!(volume_info(&root, "data").is_err());
            assert!(volume_rm(&root, "data").is_err());
            assert_eq!(volume_info(&root, "Data")?.name, "Data");
        }
        Ok(())
    }

    #[test]
    fn project_volume_creation_does_not_adopt_existing_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        volume_create(root.path(), "legacy")?;
        let metadata = ResourceMetadata {
            labels: BTreeMap::new(),
            owner: Some("project-a".into()),
        };
        assert!(volume_create_with(root.path(), "legacy", metadata.clone()).is_err());
        let volume = volume_create_with(root.path(), "project-data", metadata.clone())?;
        fs::write(volume.mountpoint.join("counter"), "1")?;
        assert_eq!(
            volume_create_with(root.path(), "project-data", metadata.clone())?.metadata,
            metadata
        );
        assert!(volume_rm_owned(root.path(), "project-data", "project-b").is_err());
        assert_eq!(fs::read_to_string(volume.mountpoint.join("counter"))?, "1");
        assert!(volume_info(root.path(), "legacy")?.metadata.owner.is_none());
        Ok(())
    }
}
