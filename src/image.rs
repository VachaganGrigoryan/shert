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

pub use remote::{pull, push};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
const LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const DOCKER_LAYER_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
const RELEASE: &str = "15.1-RELEASE";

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

#[derive(Clone, Debug, Deserialize, Serialize)]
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
    manifest: Manifest,
    rootfs: RootFs,
    history: Vec<serde_json::Value>,
    reference: String,
}

#[derive(Serialize, Deserialize)]
struct RefRecord {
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
    let architecture = architecture()?;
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
    if let Some(user) = config
        .config
        .extra
        .get("User")
        .and_then(|user| user.as_str())
    {
        ensure!(
            matches!(user, "" | "0" | "0:0" | "root"),
            "M1 supports only root in the jail, got image user {user}"
        );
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
    let mut file = NamedTempFile::new_in(parent)?;
    serde_json::to_writer(
        &mut file,
        &RefRecord {
            digest: descriptor.digest.clone(),
            manifest_type: descriptor.media_type.clone(),
        },
    )?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(&path)?;
    sync_parent(&path)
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
    let file = match File::open(ref_path(root, &reference)?) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(MissingImage(reference.whole()).into());
        }
        Err(error) => return Err(error.into()),
    };
    let record: RefRecord = serde_json::from_reader(file)?;
    let bytes = fs::read(blob_path(root, &record.digest)?)?;
    ensure!(
        sha256(&bytes) == record.digest,
        "manifest {} has wrong SHA-256",
        record.digest
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    manifest.validate()?;
    let config: ConfigFile = serde_json::from_slice(&read_small_blob(root, &manifest.config)?)?;
    validate_config(&config, &manifest, remote::is_official_base(&reference))?;
    Ok(Image {
        digest: record.digest,
        config: config.config,
        manifest,
        rootfs: config.rootfs,
        history: config.history,
        reference: reference.whole(),
    })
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

pub struct PreparedCommit {
    root: PathBuf,
    tag: oci_client::Reference,
    descriptor: Descriptor,
}

impl PreparedCommit {
    pub fn publish(self, root: &Path) -> Result<String> {
        ensure!(self.root == root, "prepared image belongs to another store");
        publish_ref(root, &self.tag, &self.descriptor)?;
        Ok(self.descriptor.digest)
    }
}

pub fn prepare_commit(
    root: &Path,
    tag: &str,
    base: &Image,
    before: &Path,
    after: &Path,
    config: Config,
    mut annotations: BTreeMap<String, String>,
) -> Result<PreparedCommit> {
    let tag: oci_client::Reference = tag.parse()?;
    ensure!(tag.digest().is_none(), "build output must be tagged");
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
    annotations.insert(
        "org.opencontainers.image.base.name".into(),
        base.reference.clone(),
    );
    annotations.insert(
        "org.opencontainers.image.base.digest".into(),
        base.digest.clone(),
    );
    let manifest = Manifest {
        schema_version: 2,
        media_type: Some(MANIFEST.into()),
        config: config_descriptor,
        layers: manifest_layers,
        annotations,
    };
    validate_config(&config_file, &manifest, false)?;
    let descriptor = store_bytes(root, &serde_json::to_vec(&manifest)?, MANIFEST)?;
    Ok(PreparedCommit {
        root: root.to_owned(),
        tag,
        descriptor,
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
        let prepared = prepare_commit(
            store.path(),
            "target",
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
        let digest = prepared.publish(store.path())?;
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

        let pending = prepare_commit(
            store.path(),
            "target",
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
            prepare_commit(
                store.path(),
                "target",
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
}
