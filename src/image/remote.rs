use super::*;
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference, RegistryOperation};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::io::AsyncWrite;

mod auth;
use auth::authorized_client;
pub use auth::{login, logout};

pub(super) const INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const MANIFESTS: &[&str] = &[MANIFEST, DOCKER_MANIFEST];
const REMOTE_TYPES: &[&str] = &[INDEX, DOCKER_INDEX, MANIFEST, DOCKER_MANIFEST];

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    schema_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_type: Option<String>,
    manifests: Vec<IndexEntry>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct IndexEntry {
    #[serde(flatten)]
    descriptor: Descriptor,
    platform: Option<Platform>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Platform {
    os: String,
    architecture: String,
}

impl Index {
    fn select(self, reference: &Reference, platform: ImagePlatform) -> Result<Descriptor> {
        ensure!(self.schema_version == 2, "unsupported image index schema");
        let (os, arch) = platform.parts();
        let mut matches = self.manifests.into_iter().filter(|entry| {
            entry
                .platform
                .as_ref()
                .is_some_and(|p| p.os == os && p.architecture == arch)
                && MANIFESTS.contains(&entry.descriptor.media_type.as_str())
        });
        let selected = matches.next().ok_or_else(|| match platform {
            ImagePlatform::FreeBsdAmd64 | ImagePlatform::FreeBsdArm64 => NotFreeBsd(format!(
                "{reference} has no {platform} image; a Linux base image needs an exact \
                 mapping rule in shert-images.toml at the build context root"
            ))
            .into(),
            ImagePlatform::DarwinArm64 => anyhow::anyhow!("{reference} has no {platform} image"),
        })?;
        ensure!(
            matches.next().is_none(),
            "image index has multiple {platform} manifests"
        );
        Ok(selected.descriptor)
    }
}

fn is_loopback(registry: &str) -> bool {
    registry == "localhost"
        || registry
            .strip_prefix("localhost:")
            .is_some_and(|port| port.parse::<u16>().is_ok())
        || registry
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
        || registry
            .parse::<SocketAddr>()
            .is_ok_and(|address| address.ip().is_loopback())
}

fn client(reference: &Reference, authenticated: bool) -> Result<Client> {
    let loopback = !authenticated && is_loopback(reference.resolve_registry());
    let protocol = if loopback {
        ClientProtocol::Http
    } else {
        ClientProtocol::Https
    };
    Ok(Client::try_from(ClientConfig {
        protocol,
        use_monolithic_push: true,
        ..Default::default()
    })?)
}

pub(super) fn is_official_base(reference: &Reference) -> bool {
    if reference.registry() != "ghcr.io" || reference.repository() != "freebsd/freebsd-notoolchain"
    {
        return false;
    }
    if reference.digest().is_none() && reference.tag() == Some("15.1") {
        return true;
    }
    // The release's documented immutable index and child manifests can also
    // be pulled directly, including when their config omits os.version.
    reference.digest().is_some_and(|digest| {
        digest == "sha256:dd01f49a7f6f967737caa8158ee0fe058f3d845382533e44ee1672fb07e72513"
            || is_official_manifest(digest)
    })
}

pub(super) fn is_official_manifest(digest: &str) -> bool {
    matches!(
        digest,
        "sha256:6c5ee7edb2cfa905654b4e018174e85811747f80fa7fe76c1e4b81a911c334e6"
            | "sha256:d9ba397dfdc9ab57929154ce3576f0be251ea644e70924e02349105dc9ebb024"
    )
}

pub(crate) fn pull(root: &Path, reference: &str, platform: ImagePlatform) -> Result<String> {
    let reference: Reference = reference.parse()?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let client = authorized_client(root, &reference, RegistryOperation::Pull).await?;
        let (initial, digest) = client
            .pull_manifest_raw(&reference, &RegistryAuth::Anonymous, REMOTE_TYPES)
            .await?;
        verify_remote_manifest(&reference, &initial, &digest)?;
        let document: serde_json::Value = serde_json::from_slice(&initial)?;
        let (bytes, fallback_type) = if document.get("manifests").is_some() {
            let selected =
                serde_json::from_value::<Index>(document)?.select(&reference, platform)?;
            digest_hex(&selected.digest)?;
            let child_ref = reference.clone_with_digest(selected.digest.clone());
            let (bytes, reported) = client
                .pull_manifest_raw(&child_ref, &RegistryAuth::Anonymous, MANIFESTS)
                .await?;
            verify_remote_manifest(&child_ref, &bytes, &reported)?;
            ensure!(
                bytes.len() as u64 == selected.size,
                "invalid manifest blob {}",
                selected.digest
            );
            (bytes, selected.media_type)
        } else {
            (initial, MANIFEST.to_owned())
        };
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        manifest.validate()?;
        ensure!(
            manifest.config.size <= 16 * 1024 * 1024,
            "OCI config exceeds 16 MiB"
        );
        fetch_blob(root, &client, &reference, &manifest.config).await?;
        let config: ConfigFile = serde_json::from_slice(&read_small_blob(root, &manifest.config)?)?;
        validate_config(
            &config,
            &manifest,
            platform,
            is_official_base(&reference) || is_official_manifest(&sha256(&bytes)),
        )?;
        for (descriptor, diff_id) in manifest.layers.iter().zip(&config.rootfs.diff_ids) {
            let path = fetch_blob(root, &client, &reference, descriptor).await?;
            verify_diff_id(&path, descriptor, diff_id)?;
        }
        let manifest_type = manifest.media_type.as_deref().unwrap_or(&fallback_type);
        let descriptor = store_bytes(root, &bytes, manifest_type)?;
        publish_ref(root, &reference, &descriptor)?;
        Ok(descriptor.digest)
    })
}

pub(crate) fn push(root: &Path, reference: &str, platform: ImagePlatform) -> Result<String> {
    let destination: Reference = reference.parse()?;
    ensure!(
        destination.digest().is_none(),
        "push destination must be a tag"
    );
    let image = resolve_for_platform(root, reference, platform)?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let client = authorized_client(root, &destination, RegistryOperation::Push).await?;
        for descriptor in image.manifest.layers.iter().chain([&image.manifest.config]) {
            let path = blob_path(root, &descriptor.digest)?;
            if !client.blob_exists(&destination, &descriptor.digest).await? {
                let bytes = fs::read(path)?;
                ensure!(
                    bytes.len() as u64 == descriptor.size && sha256(&bytes) == descriptor.digest,
                    "invalid blob {}",
                    descriptor.digest
                );
                client
                    .push_blob(&destination, bytes, &descriptor.digest)
                    .await?;
            }
        }
        let data = fs::read(blob_path(root, &image.digest)?)?;
        ensure!(
            sha256(&data) == image.digest,
            "invalid manifest {}",
            image.digest
        );
        client
            .push_manifest_raw(&destination, data, image.descriptor.media_type.parse()?)
            .await?;
        Ok(image.digest)
    })
}

fn index_path(root: &Path, reference: &Reference) -> Result<PathBuf> {
    let hash = sha256(reference.whole().as_bytes());
    Ok(root.join("indexes").join(digest_hex(&hash)?))
}

fn read_index(root: &Path, reference: &Reference) -> Result<Vec<u8>> {
    let path = index_path(root, reference)?;
    ensure!(
        fs::metadata(&path)?.len() <= 16 * 1024 * 1024,
        "image index exceeds 16 MiB"
    );
    Ok(fs::read(path)?)
}

pub fn manifest_create(root: &Path, destination: &str, sources: &[String]) -> Result<String> {
    let destination: Reference = destination.parse()?;
    ensure!(
        destination.digest().is_none(),
        "manifest destination must be a tag"
    );
    ensure!(
        sources.len() == 2,
        "manifest create requires two source images"
    );
    let sources = sources
        .iter()
        .map(|source| source.parse::<Reference>())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for source in &sources {
        ensure!(
            source.resolve_registry() == destination.resolve_registry()
                && source.repository() == destination.repository(),
            "source {source} must already be pushed to the destination repository"
        );
        ensure!(
            source != &destination,
            "source and destination tags must differ"
        );
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let client = authorized_client(root, &destination, RegistryOperation::Pull).await?;
        let mut manifests = Vec::new();
        for source in &sources {
            manifests.push(native_index_entry(root, &client, source).await?);
        }
        manifests.sort_unstable_by(|left, right| {
            left.platform
                .as_ref()
                .map(|p| &p.architecture)
                .cmp(&right.platform.as_ref().map(|p| &p.architecture))
        });
        let index = Index {
            schema_version: 2,
            media_type: Some(INDEX.into()),
            manifests,
        };
        validate_publish_index(&index)?;
        let bytes = serde_json::to_vec(&index)?;
        let path = index_path(root, &destination)?;
        let dir = path.parent().context("index has no parent")?;
        fs::create_dir_all(dir)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&path)?;
        sync_parent(&path)?;
        Ok(sha256(&bytes))
    })
}

pub fn manifest_inspect(root: &Path, reference: &str) -> Result<String> {
    let reference: Reference = reference.parse()?;
    let bytes = match read_index(root, &reference) {
        Ok(bytes) => bytes,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            tokio::runtime::Runtime::new()?.block_on(async {
                let client = authorized_client(root, &reference, RegistryOperation::Pull).await?;
                let (bytes, digest) = client
                    .pull_manifest_raw(&reference, &RegistryAuth::Anonymous, &[INDEX, DOCKER_INDEX])
                    .await?;
                verify_remote_manifest(&reference, &bytes, &digest)?;
                Ok::<_, anyhow::Error>(bytes.to_vec())
            })?
        }
        Err(error) => return Err(error),
    };
    let index: serde_json::Value = serde_json::from_slice(&bytes)?;
    serde_json::from_value::<Index>(index.clone())?;
    Ok(serde_json::to_string_pretty(&index)?)
}

pub fn manifest_push(root: &Path, destination: &str) -> Result<String> {
    let destination: Reference = destination.parse()?;
    ensure!(
        destination.digest().is_none(),
        "manifest destination must be a tag"
    );
    let bytes = read_index(root, &destination).context("create the local image index first")?;
    let index: Index = serde_json::from_slice(&bytes)?;
    validate_publish_index(&index)?;
    let digest = sha256(&bytes);
    tokio::runtime::Runtime::new()?.block_on(async {
        let client = authorized_client(root, &destination, RegistryOperation::Push).await?;
        for expected in index.manifests {
            let source = destination.clone_with_digest(expected.descriptor.digest.clone());
            let verified = native_index_entry(root, &client, &source).await?;
            ensure!(
                verified == expected,
                "child manifest or platform changed for {source}"
            );
        }
        client
            .push_manifest_raw(&destination, bytes, INDEX.parse()?)
            .await?;
        let (published, reported) = client
            .pull_manifest_raw(&destination, &RegistryAuth::Anonymous, &[INDEX])
            .await?;
        ensure!(
            reported == digest && sha256(&published) == digest,
            "registry returned a different image index after push"
        );
        Ok(digest)
    })
}

fn validate_publish_index(index: &Index) -> Result<()> {
    ensure!(
        index.schema_version == 2 && index.media_type.as_deref() == Some(INDEX),
        "unsupported image index schema"
    );
    let mut platforms = std::collections::BTreeSet::new();
    for item in &index.manifests {
        let platform = item
            .platform
            .as_ref()
            .context("index entry has no platform")?;
        ensure!(
            platform.os == "freebsd",
            "index child must be a native FreeBSD image"
        );
        ensure!(
            platforms.insert(platform.architecture.as_str()),
            "duplicate index platform {}",
            platform.architecture
        );
        digest_hex(&item.descriptor.digest)?;
        ensure!(
            MANIFESTS.contains(&item.descriptor.media_type.as_str()),
            "unsupported index child media type"
        );
    }
    ensure!(
        platforms.into_iter().eq(["amd64", "arm64"]),
        "index needs freebsd/amd64 and freebsd/arm64 images"
    );
    Ok(())
}

async fn native_index_entry(
    root: &Path,
    client: &Client,
    source: &Reference,
) -> Result<IndexEntry> {
    let (bytes, digest) = client
        .pull_manifest_raw(source, &RegistryAuth::Anonymous, MANIFESTS)
        .await?;
    verify_remote_manifest(source, &bytes, &digest)?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    manifest.validate()?;
    ensure!(
        manifest.config.size <= 16 * 1024 * 1024,
        "OCI config exceeds 16 MiB"
    );
    ensure!(
        client.blob_exists(source, &manifest.config.digest).await?,
        "missing remote config {}",
        manifest.config.digest
    );
    fetch_blob(root, client, source, &manifest.config).await?;
    let cfg: ConfigFile = serde_json::from_slice(&read_small_blob(root, &manifest.config)?)?;
    let platform = ImagePlatform::from_oci("freebsd", &cfg.architecture)
        .with_context(|| format!("unsupported index child architecture {}", cfg.architecture))?;
    validate_config(&cfg, &manifest, platform, is_official_manifest(&digest))?;
    for layer in &manifest.layers {
        ensure!(
            client.blob_exists(source, &layer.digest).await?,
            "missing remote layer {}",
            layer.digest
        );
    }
    Ok(IndexEntry {
        descriptor: Descriptor {
            media_type: manifest.media_type.unwrap_or_else(|| {
                if manifest.config.media_type == DOCKER_CONFIG {
                    DOCKER_MANIFEST
                } else {
                    MANIFEST
                }
                .into()
            }),
            digest,
            size: bytes.len() as u64,
        },
        platform: Some(Platform {
            os: cfg.os,
            architecture: cfg.architecture,
        }),
    })
}

fn verify_remote_manifest(reference: &Reference, bytes: &[u8], reported: &str) -> Result<()> {
    ensure!(bytes.len() <= 16 * 1024 * 1024, "manifest exceeds 16 MiB");
    ensure!(
        sha256(bytes) == reported,
        "wrong SHA-256 for manifest {reference}"
    );
    ensure!(
        reference
            .digest()
            .is_none_or(|expected| expected == reported),
        "manifest digest {reported} does not match reference"
    );
    Ok(())
}

async fn fetch_blob(
    root: &Path,
    client: &Client,
    reference: &Reference,
    descriptor: &Descriptor,
) -> Result<PathBuf> {
    let path = blob_path(root, &descriptor.digest)?;
    match verify_file(&path, descriptor) {
        Ok(()) => return Ok(path),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
        Err(error) => return Err(error),
    }
    let mut file = NamedTempFile::new_in(cache_dir(root)?)?;
    client
        .pull_blob(
            reference,
            descriptor.digest.as_str(),
            SizedWriter {
                file: file.as_file_mut(),
                remaining: descriptor.size,
            },
        )
        .await?;
    verify_file(file.path(), descriptor)?;
    publish_blob(file, &path)?;
    Ok(path)
}

// The synchronous file writes run on the command's private runtime. The
// descriptor bounds each transfer before it can consume unbounded disk space.
struct SizedWriter<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl AsyncWrite for SizedWriter<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if bytes.len() as u64 > self.remaining {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "blob exceeds OCI descriptor size",
            )));
        }
        let count = self.file.write(bytes)?;
        self.remaining -= count as u64;
        Poll::Ready(Ok(count))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.file.flush())
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_exception_is_local() {
        assert!(is_loopback("127.0.0.1:5500"));
        assert!(is_loopback("localhost:5500"));
        assert!(is_loopback("[::1]:5500"));
        assert!(!is_loopback("localhost.example:5500"));
        assert!(!is_loopback("192.168.1.1:5500"));
    }

    #[test]
    fn index_platform_is_exact() {
        let freebsd = ImagePlatform::freebsd_host().unwrap();
        let arch = architecture().unwrap();
        let desc = |id: &str, os: &str, architecture: &str| {
            serde_json::json!({
                "mediaType": MANIFEST,
                "digest": id,
                "size": 1,
                "platform": {"os": os, "architecture": architecture}
            })
        };
        let doc = serde_json::json!({
            "schemaVersion": 2,
            "manifests": [desc("linux", "linux", arch), desc("wrong", "freebsd", "386"), desc("correct", "freebsd", arch), desc("darwin", "darwin", "arm64")]
        });
        let reference: Reference = "alpine:3.24.4".parse().unwrap();
        assert_eq!(
            serde_json::from_value::<Index>(doc.clone())
                .unwrap()
                .select(&reference, freebsd)
                .unwrap()
                .digest,
            "correct"
        );
        assert_eq!(
            serde_json::from_value::<Index>(doc)
                .unwrap()
                .select(&reference, ImagePlatform::DarwinArm64)
                .unwrap()
                .digest,
            "darwin"
        );
        let linux =
            serde_json::json!({"schemaVersion": 2, "manifests": [desc("linux", "linux", arch)]});
        let message = serde_json::from_value::<Index>(linux)
            .unwrap()
            .select(&reference, freebsd)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("docker.io/library/alpine:3.24.4"),
            "{message}"
        );
        assert!(message.contains("shert-images.toml"), "{message}");
    }

    #[test]
    fn publish_requires_two_distinct_native_platforms() -> Result<()> {
        let entry = |os: &str, architecture: &str| IndexEntry {
            descriptor: Descriptor {
                media_type: MANIFEST.into(),
                digest: sha256(architecture.as_bytes()),
                size: 1,
            },
            platform: Some(Platform {
                os: os.into(),
                architecture: architecture.into(),
            }),
        };
        let mut index = Index {
            schema_version: 2,
            media_type: Some(INDEX.into()),
            manifests: vec![entry("freebsd", "amd64"), entry("freebsd", "arm64")],
        };
        validate_publish_index(&index)?;
        index.manifests[1] = entry("linux", "arm64");
        assert!(validate_publish_index(&index).is_err());
        index.manifests[1] = entry("freebsd", "amd64");
        assert!(validate_publish_index(&index).is_err());
        Ok(())
    }
}
