mod archive;
mod layers;
mod remote;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub use archive::{load, save};
pub use remote::{login, logout, manifest_create, manifest_inspect, manifest_push, pull, push};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
const LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const DOCKER_LAYER_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
const RELEASE: &str = "15.1-RELEASE";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct HealthConfig {
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub test: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub interval: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub timeout: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub start_period: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub start_interval: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub retries: i64,
}

fn is_zero(number: &i64) -> bool {
    *number == 0
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    #[serde(
        rename = "Env",
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub env: Vec<String>,
    #[serde(
        rename = "WorkingDir",
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub workdir: String,
    #[serde(
        rename = "Cmd",
        alias = "cmd",
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub cmd: Vec<String>,
    #[serde(
        rename = "Entrypoint",
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub entrypoint: Vec<String>,
    #[serde(
        rename = "User",
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub user: String,
    #[serde(
        rename = "ExposedPorts",
        deserialize_with = "null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub exposed_ports: BTreeMap<String, serde_json::Value>,
    #[serde(
        rename = "Labels",
        deserialize_with = "null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(
        rename = "Shell",
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub shell: Vec<String>,
    #[serde(rename = "Healthcheck", skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthConfig>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u8,
    media_type: Option<String>,
    config: Descriptor,
    layers: Vec<Descriptor>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    annotations: BTreeMap<String, String>,
}

impl Manifest {
    fn validate(&self) -> Result<()> {
        ensure!(self.schema_version == 2, "unsupported manifest schema");
        if let Some(media_type) = &self.media_type {
            ensure!(
                matches!(media_type.as_str(), MANIFEST | DOCKER_MANIFEST),
                "unsupported manifest media type {media_type}"
            );
        }
        ensure!(
            matches!(self.config.media_type.as_str(), CONFIG | DOCKER_CONFIG),
            "unsupported OCI configuration media type {}",
            self.config.media_type
        );
        for layer in &self.layers {
            ensure!(
                matches!(
                    layer.media_type.as_str(),
                    LAYER | LAYER_GZIP | DOCKER_LAYER_GZIP
                ),
                "unsupported OCI layer media type {}",
                layer.media_type
            );
            digest_hex(&layer.digest)?;
        }
        digest_hex(&self.config.digest)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RootFs {
    #[serde(rename = "type")]
    kind: String,
    diff_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ConfigFile {
    os: String,
    architecture: String,
    #[serde(rename = "os.version", default)]
    release: String,
    #[serde(default, deserialize_with = "null_default")]
    config: Config,
    rootfs: RootFs,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<serde_json::Value>,
}

pub struct Image {
    pub digest: String,
    pub config: Config,
    descriptor: Descriptor,
    manifest: Manifest,
    rootfs: RootFs,
    history: Vec<serde_json::Value>,
    reference: String,
}

impl Image {
    pub fn config_digest(&self) -> &str {
        &self.manifest.config.digest
    }

    pub fn platform(&self) -> (&str, &str) {
        (
            "freebsd",
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "amd64"
            },
        )
    }

    pub fn diff_ids(&self) -> &[String] {
        &self.rootfs.diff_ids
    }
}

#[derive(Serialize, Deserialize)]
struct RefRecord {
    #[serde(default)]
    reference: String,
    digest: String,
    manifest_type: String,
}

pub(crate) fn architecture() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        arch => bail!("unsupported host architecture {arch}"),
    }
}

fn validate_config(config: &ConfigFile, manifest: &Manifest, official: bool) -> Result<()> {
    validate_platform(config, manifest, architecture()?, official)
}

fn validate_platform(
    config: &ConfigFile,
    manifest: &Manifest,
    architecture: &str,
    official: bool,
) -> Result<()> {
    ensure!(
        config.os == "freebsd" && config.architecture == architecture,
        "expected freebsd/{architecture}, got {}/{}",
        config.os,
        config.architecture
    );
    let patch_release = config.release.strip_prefix("15.1-RELEASE-p");
    ensure!(
        config.release == RELEASE
            || patch_release
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
            || (official && config.release.is_empty()),
        "expected FreeBSD 15.1 image userland, got OCI os.version {:?}",
        config.release
    );
    ensure!(
        config.rootfs.kind == "layers" && config.rootfs.diff_ids.len() == manifest.layers.len(),
        "the OCI config rootfs must identify each manifest layer"
    );
    for digest in &config.rootfs.diff_ids {
        digest_hex(digest)?;
    }
    if let Some(onbuild) = config.config.extra.get("OnBuild") {
        ensure!(
            onbuild.is_null() || onbuild.as_array().is_some_and(Vec::is_empty),
            "ONBUILD image triggers require a later milestone"
        );
    }
    Ok(())
}

fn digest_hex(digest: &str) -> Result<&str> {
    let hex = digest
        .strip_prefix("sha256:")
        .context("only sha256 digests are supported")?;
    ensure!(
        hex.len() == 64
            && hex
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "invalid OCI sha256 digest {digest:?}"
    );
    Ok(hex)
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn digest_reader(mut reader: impl Read) -> Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut reader, &mut sha)?;
    Ok(format!("sha256:{:x}", sha.finalize()))
}

fn blob_path(root: &Path, digest: &str) -> Result<PathBuf> {
    Ok(root.join("blobs").join("sha256").join(digest_hex(digest)?))
}

fn ref_path(root: &Path, reference: &oci_client::Reference) -> Result<PathBuf> {
    let key = sha256(reference.whole().as_bytes());
    Ok(root.join("refs").join(digest_hex(&key)?))
}

fn cache_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("blobs").join("sha256");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn sync_parent(path: &Path) -> Result<()> {
    File::open(path.parent().context("store path has no parent")?)?.sync_all()?;
    Ok(())
}

fn publish_blob(mut object: NamedTempFile, destination: &Path) -> Result<()> {
    object.flush()?;
    object.as_file().sync_all()?;
    match object.persist_noclobber(destination) {
        Ok(_) => sync_parent(destination),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn store_bytes(root: &Path, bytes: &[u8], media_type: &str) -> Result<Descriptor> {
    let digest = sha256(bytes);
    let mut file = NamedTempFile::new_in(cache_dir(root)?)?;
    file.write_all(bytes)?;
    publish_blob(file, &blob_path(root, &digest)?)?;
    Ok(Descriptor {
        media_type: media_type.into(),
        digest,
        size: bytes.len() as u64,
    })
}

fn publish_ref(
    root: &Path,
    reference: &oci_client::Reference,
    descriptor: &Descriptor,
) -> Result<()> {
    let path = ref_path(root, reference)?;
    let parent = path.parent().context("reference has no parent")?;
    fs::create_dir_all(parent)?;
    let lock = File::open(parent)?;
    lock.lock()?;
    write_ref_record(
        &path,
        &RefRecord {
            reference: reference.whole(),
            digest: descriptor.digest.clone(),
            manifest_type: descriptor.media_type.clone(),
        },
    )
}

fn write_ref_record(path: &Path, record: &RefRecord) -> Result<()> {
    let parent = path.parent().context("reference has no parent")?;
    let mut file = NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut file, record)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    sync_parent(path)
}

fn read_ref_record(root: &Path, reference: &oci_client::Reference) -> Result<RefRecord> {
    let path = ref_path(root, reference)?;
    let read = || -> Result<RefRecord> {
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(MissingImage(reference.whole()).into());
            }
            Err(error) => return Err(error.into()),
        };
        Ok(serde_json::from_reader(file)?)
    };
    let mut record = read()?;
    if record.reference.is_empty() {
        let parent = path.parent().context("reference has no parent")?;
        let lock = File::open(parent)?;
        lock.lock()?;
        record = read()?;
        if record.reference.is_empty() {
            record.reference = reference.whole();
            write_ref_record(&path, &record)?;
        }
    }
    ensure!(
        record.reference == reference.whole(),
        "image reference does not match record"
    );
    Ok(record)
}

pub fn list(root: &Path) -> Result<Vec<(String, String)>> {
    let dir = root.join("refs");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let lock = File::open(&dir)?;
    lock.lock_shared()?;
    let mut images = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| digest_hex(&format!("sha256:{name}")).is_ok())
        {
            continue;
        }
        let record: RefRecord = serde_json::from_reader(File::open(entry.path())?)?;
        if !record.reference.is_empty() {
            let reference: oci_client::Reference = record.reference.parse()?;
            ensure!(
                ref_path(root, &reference)? == entry.path(),
                "invalid image reference record"
            );
            digest_hex(&record.digest)?;
            if reference.digest().is_none() {
                images.push((record.reference, record.digest));
            }
        }
    }
    images.sort_unstable();
    Ok(images)
}

pub fn tag(root: &Path, source: &str, target: &str) -> Result<()> {
    let target: oci_client::Reference = target.parse()?;
    ensure!(target.digest().is_none(), "tag destination must be a tag");
    let image = resolve(root, source)?;
    publish_ref(root, &target, &image.descriptor)
}

pub fn remove(root: &Path, reference: &str) -> Result<()> {
    let reference: oci_client::Reference = reference.parse()?;
    ensure!(reference.digest().is_none(), "rmi expects an image tag");
    let path = ref_path(root, &reference)?;
    let result = (|| -> io::Result<()> {
        let lock = File::open(root.join("refs"))?;
        lock.lock()?;
        fs::remove_file(&path)
    })();
    match result {
        Ok(()) => sync_parent(&path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(MissingImage(reference.whole()).into())
        }
        Err(error) => Err(error.into()),
    }
}

fn verify_file(path: &Path, descriptor: &Descriptor) -> Result<()> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    ensure!(
        size == descriptor.size,
        "blob {} has size {size}, expected {}",
        descriptor.digest,
        descriptor.size
    );
    ensure!(
        digest_reader(file)? == descriptor.digest,
        "blob {} has wrong SHA-256",
        descriptor.digest
    );
    Ok(())
}

fn read_small_blob(root: &Path, descriptor: &Descriptor) -> Result<Vec<u8>> {
    ensure!(
        descriptor.size <= 16 * 1024 * 1024,
        "OCI config exceeds 16 MiB"
    );
    let bytes = fs::read(blob_path(root, &descriptor.digest)?)?;
    ensure!(
        bytes.len() as u64 == descriptor.size && sha256(&bytes) == descriptor.digest,
        "invalid config blob {}",
        descriptor.digest
    );
    Ok(bytes)
}

#[derive(Debug)]
pub struct MissingImage(String);

impl std::fmt::Display for MissingImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "image {} is absent from the local store", self.0)
    }
}

impl std::error::Error for MissingImage {}

/// A remote image index without a manifest for this host's FreeBSD platform.
#[derive(Debug)]
pub struct NotFreeBsd(String);

impl std::fmt::Display for NotFreeBsd {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for NotFreeBsd {}

pub fn resolve(root: &Path, reference: &str) -> Result<Image> {
    let reference: oci_client::Reference = reference.parse()?;
    let record = read_ref_record(root, &reference)?;
    read_image(
        root,
        &record.digest,
        &record.manifest_type,
        &reference.whole(),
        remote::is_official_base(&reference) || remote::is_official_manifest(&record.digest),
    )
}

pub fn resolve_digest(root: &Path, digest: &str) -> Result<Image> {
    read_image(root, digest, MANIFEST, "", false)
}

fn read_image(
    root: &Path,
    digest: &str,
    media_type: &str,
    reference: &str,
    official: bool,
) -> Result<Image> {
    let path = blob_path(root, digest)?;
    ensure!(
        fs::metadata(&path)?.len() <= 16 * 1024 * 1024,
        "manifest exceeds 16 MiB"
    );
    let bytes = fs::read(path)?;
    ensure!(
        sha256(&bytes) == digest,
        "manifest {} has wrong SHA-256",
        digest
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    manifest.validate()?;
    let config: ConfigFile = serde_json::from_slice(&read_small_blob(root, &manifest.config)?)?;
    validate_config(&config, &manifest, official)?;
    Ok(Image {
        digest: digest.into(),
        config: config.config,
        descriptor: Descriptor {
            media_type: manifest.media_type.as_deref().unwrap_or(media_type).into(),
            digest: digest.into(),
            size: bytes.len() as u64,
        },
        manifest,
        rootfs: config.rootfs,
        history: config.history,
        reference: reference.into(),
    })
}

pub fn scratch() -> Image {
    let empty = Descriptor {
        media_type: String::new(),
        digest: String::new(),
        size: 0,
    };
    Image {
        digest: String::new(),
        config: Config::default(),
        descriptor: empty.clone(),
        manifest: Manifest {
            schema_version: 2,
            media_type: Some(MANIFEST.into()),
            config: empty,
            layers: Vec::new(),
            annotations: BTreeMap::new(),
        },
        rootfs: RootFs {
            kind: "layers".into(),
            diff_ids: Vec::new(),
        },
        history: Vec::new(),
        reference: String::new(),
    }
}

pub fn unpack(root: &Path, image: &Image, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    ensure!(
        fs::symlink_metadata(dest)?.is_dir(),
        "image destination must be a real directory"
    );
    ensure!(
        fs::read_dir(dest)?.next().is_none(),
        "image destination must be empty"
    );
    for (layer, diff_id) in image.manifest.layers.iter().zip(&image.rootfs.diff_ids) {
        let path = blob_path(root, &layer.digest)?;
        verify_file(&path, layer)?;
        verify_diff_id(&path, layer, diff_id)?;
        layers::apply(&path, layer, dest)
            .with_context(|| format!("applying layer {}", layer.digest))?;
    }
    Ok(())
}

fn verify_diff_id(path: &Path, layer: &Descriptor, diff_id: &str) -> Result<()> {
    let actual = digest_reader(layers::reader(path, layer)?)?;
    ensure!(
        actual == diff_id,
        "layer {} has wrong uncompressed SHA-256",
        layer.digest
    );
    Ok(())
}

pub fn publish_stage(root: &Path, tag: &str, image: &Image) -> Result<String> {
    let tag: oci_client::Reference = tag.parse()?;
    ensure!(tag.digest().is_none(), "build output must be tagged");
    verify_file(
        &blob_path(root, &image.descriptor.digest)?,
        &image.descriptor,
    )?;
    publish_ref(root, &tag, &image.descriptor)?;
    Ok(image.digest.clone())
}

pub fn prepare_stage(
    root: &Path,
    base: &Image,
    before: &Path,
    after: &Path,
    config: Config,
    mut annotations: BTreeMap<String, String>,
) -> Result<Image> {
    let mut rootfs = base.rootfs.clone();
    let mut manifest_layers = base.manifest.layers.clone();
    for layer in &mut manifest_layers {
        if layer.media_type == DOCKER_LAYER_GZIP {
            layer.media_type = LAYER_GZIP.into();
        }
    }
    let mut history = base.history.clone();
    let delta = layers::diff(before, after, &cache_dir(root)?)?;
    let metadata_only = delta.is_none();
    if let Some(delta) = delta {
        rootfs.diff_ids.push(delta.diff_id);
        publish_blob(delta.file, &blob_path(root, &delta.descriptor.digest)?)?;
        manifest_layers.push(delta.descriptor);
    }
    if !history.is_empty() {
        history
            .push(serde_json::json!({"created_by": "shert build", "empty_layer": metadata_only}));
    }
    let config_file = ConfigFile {
        os: "freebsd".into(),
        architecture: architecture()?.into(),
        release: RELEASE.into(),
        config,
        rootfs,
        history,
    };
    let config_descriptor = store_bytes(root, &serde_json::to_vec(&config_file)?, CONFIG)?;
    // The OCI base annotations always name the actual FreeBSD parent.
    if !base.reference.is_empty() {
        annotations.insert(
            "org.opencontainers.image.base.name".into(),
            base.reference.clone(),
        );
        annotations.insert(
            "org.opencontainers.image.base.digest".into(),
            base.digest.clone(),
        );
    }
    let manifest = Manifest {
        schema_version: 2,
        media_type: Some(MANIFEST.into()),
        config: config_descriptor,
        layers: manifest_layers,
        annotations,
    };
    validate_config(&config_file, &manifest, false)?;
    let descriptor = store_bytes(root, &serde_json::to_vec(&manifest)?, MANIFEST)?;
    Ok(Image {
        digest: descriptor.digest.clone(),
        config: config_file.config,
        descriptor,
        manifest,
        rootfs: config_file.rootfs,
        history: config_file.history,
        reference: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_build_preserves_ref_and_success_reuses_base_for_metadata_only() -> Result<()> {
        let store = tempfile::tempdir()?;
        let before = tempfile::tempdir()?;
        let after = tempfile::tempdir()?;
        let base_ref: oci_client::Reference = "base:latest".parse()?;
        let mut config = ConfigFile {
            os: "freebsd".into(),
            architecture: architecture()?.into(),
            release: RELEASE.into(),
            config: Config::default(),
            rootfs: RootFs {
                kind: "layers".into(),
                diff_ids: vec![],
            },
            history: vec![],
        };
        let manifest = Manifest {
            schema_version: 2,
            media_type: Some(MANIFEST.into()),
            config: store_bytes(store.path(), &serde_json::to_vec(&config)?, CONFIG)?,
            layers: vec![],
            annotations: BTreeMap::new(),
        };
        let descriptor = store_bytes(store.path(), &serde_json::to_vec(&manifest)?, MANIFEST)?;
        publish_ref(store.path(), &base_ref, &descriptor)?;
        let base = resolve(store.path(), "base")?;

        config.config.cmd = vec!["/bin/echo".into(), "success".into()];
        let prepared = prepare_stage(
            store.path(),
            &base,
            before.path(),
            after.path(),
            config.config,
            BTreeMap::from([("dev.shert.mapping.requested".into(), "alpine:3.24.4".into())]),
        )?;
        let error = resolve(store.path(), "target")
            .err()
            .context("prepared image was published prematurely")?;
        assert!(error.is::<MissingImage>());
        let digest = publish_stage(store.path(), "target", &prepared)?;
        let committed = resolve(store.path(), "target")?;
        assert_eq!(committed.digest, digest);
        assert_eq!(committed.config.cmd, ["/bin/echo", "success"]);
        assert!(committed.manifest.layers.is_empty());
        assert_eq!(
            committed.manifest.annotations["dev.shert.mapping.requested"],
            "alpine:3.24.4"
        );
        assert_eq!(
            committed.manifest.annotations["org.opencontainers.image.base.digest"],
            base.digest
        );

        let pending = prepare_stage(
            store.path(),
            &base,
            before.path(),
            after.path(),
            Config::default(),
            BTreeMap::new(),
        )?;
        assert_eq!(resolve(store.path(), "target")?.digest, digest);
        drop(pending);

        fs::write(after.path().join(".wh.reserved"), b"bad")?;
        assert!(
            prepare_stage(
                store.path(),
                &base,
                before.path(),
                after.path(),
                Config::default(),
                BTreeMap::new(),
            )
            .is_err()
        );
        assert_eq!(resolve(store.path(), "target")?.digest, digest);
        let error = resolve(store.path(), "absent")
            .err()
            .context("unexpected local image")?;
        assert!(error.is::<MissingImage>());
        Ok(())
    }

    #[test]
    fn legacy_ref_is_listed_after_lookup_and_rmi_leaves_other_tags() -> Result<()> {
        let store = tempfile::tempdir()?;
        let empty = tempfile::tempdir()?;
        let image = prepare_stage(
            store.path(),
            &scratch(),
            empty.path(),
            empty.path(),
            Config::default(),
            BTreeMap::new(),
        )?;
        let base: oci_client::Reference = "old:latest".parse()?;
        let record_path = ref_path(store.path(), &base)?;
        fs::create_dir_all(record_path.parent().unwrap())?;
        fs::write(
            record_path,
            serde_json::to_vec(
                &serde_json::json!({"digest": image.digest, "manifest_type": MANIFEST}),
            )?,
        )?;
        assert!(list(store.path())?.is_empty());
        tag(store.path(), "old", "new")?;
        assert_eq!(list(store.path())?.len(), 2);
        remove(store.path(), "old")?;
        assert!(
            resolve(store.path(), "old")
                .err()
                .unwrap()
                .is::<MissingImage>()
        );
        assert_eq!(resolve(store.path(), "new")?.digest, image.digest);
        Ok(())
    }

    #[test]
    fn archive_round_trip_preserves_tag_metadata_and_files() -> Result<()> {
        let store = tempfile::tempdir()?;
        let target = tempfile::tempdir()?;
        let before = tempfile::tempdir()?;
        let after = tempfile::tempdir()?;
        fs::write(after.path().join("fixture"), b"payload")?;
        let image = prepare_stage(
            store.path(),
            &scratch(),
            before.path(),
            after.path(),
            Config {
                user: "42:43".into(),
                labels: BTreeMap::from([("fixture".into(), "metadata".into())]),
                shell: vec!["/bin/sh".into(), "-ec".into()],
                healthcheck: Some(HealthConfig {
                    test: vec!["CMD-SHELL".into(), "test -f /fixture".into()],
                    interval: 1_000_000_000,
                    ..HealthConfig::default()
                }),
                ..Config::default()
            },
            BTreeMap::new(),
        )?;
        assert!(image.manifest.annotations.is_empty());
        publish_stage(store.path(), "example:archive", &image)?;
        let mut bytes = Vec::new();
        save(store.path(), "example:archive", &mut bytes)?;
        assert!(load(target.path(), &bytes[..bytes.len() / 2]).is_err());
        assert!(list(target.path())?.is_empty());
        let reference = load(target.path(), bytes.as_slice())?;
        assert_eq!(reference, "docker.io/library/example:archive");
        let loaded = resolve(target.path(), &reference)?;
        assert_eq!(loaded.digest, image.digest);
        assert_eq!(loaded.config.user, "42:43");
        assert_eq!(loaded.config.labels["fixture"], "metadata");
        assert_eq!(loaded.config.shell, ["/bin/sh", "-ec"]);
        let health = loaded
            .config
            .healthcheck
            .as_ref()
            .context("missing archived health check")?;
        assert_eq!(health.test, ["CMD-SHELL", "test -f /fixture"]);
        assert_eq!(health.interval, 1_000_000_000);
        let extracted = tempfile::tempdir()?;
        unpack(target.path(), &loaded, extracted.path())?;
        assert_eq!(fs::read(extracted.path().join("fixture"))?, b"payload");
        Ok(())
    }
}
