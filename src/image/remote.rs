use super::*;
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference, RegistryOperation};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::io::AsyncWrite;

const INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const MANIFESTS: &[&str] = &[MANIFEST, DOCKER_MANIFEST];
const REMOTE_TYPES: &[&str] = &[INDEX, DOCKER_INDEX, MANIFEST, DOCKER_MANIFEST];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    schema_version: u8,
    manifests: Vec<IndexEntry>,
}

#[derive(Deserialize)]
struct IndexEntry {
    #[serde(flatten)]
    descriptor: Descriptor,
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    architecture: String,
}

impl Index {
    fn select(self, reference: &Reference) -> Result<Descriptor> {
        ensure!(self.schema_version == 2, "unsupported image index schema");
        let arch = architecture()?;
        let mut matches = self.manifests.into_iter().filter(|entry| {
            entry
                .platform
                .as_ref()
                .is_some_and(|p| p.os == "freebsd" && p.architecture == arch)
                && MANIFESTS.contains(&entry.descriptor.media_type.as_str())
        });
        let selected = matches.next().ok_or_else(|| {
            NotFreeBsd(format!(
                "{reference} has no freebsd/{arch} image; a Linux base image needs an exact \
                     mapping rule in shert-images.toml at the build context root"
            ))
        })?;
        ensure!(
            matches.next().is_none(),
            "image index has multiple freebsd/{arch} manifests"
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

fn client(reference: &Reference) -> Result<Client> {
    let loopback = is_loopback(reference.resolve_registry());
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
    matches!(
        reference.digest(),
        Some(
            "sha256:dd01f49a7f6f967737caa8158ee0fe058f3d845382533e44ee1672fb07e72513"
                | "sha256:6c5ee7edb2cfa905654b4e018174e85811747f80fa7fe76c1e4b81a911c334e6"
                | "sha256:d9ba397dfdc9ab57929154ce3576f0be251ea644e70924e02349105dc9ebb024"
        )
    )
}

pub fn pull(root: &Path, reference: &str) -> Result<String> {
    let reference: Reference = reference.parse()?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let client = client(&reference)?;
        let (initial, digest) = client
            .pull_manifest_raw(&reference, &RegistryAuth::Anonymous, REMOTE_TYPES)
            .await?;
        ensure!(
            sha256(&initial) == digest,
            "wrong SHA-256 for manifest {reference}"
        );
        if let Some(expected) = reference.digest() {
            ensure!(
                digest == expected,
                "manifest digest {digest} does not match reference {expected}"
            );
        }
        let document: serde_json::Value = serde_json::from_slice(&initial)?;
        let (bytes, fallback_type) = if document.get("manifests").is_some() {
            let selected = serde_json::from_value::<Index>(document)?.select(&reference)?;
            digest_hex(&selected.digest)?;
            let child_ref = reference.clone_with_digest(selected.digest.clone());
            let (bytes, reported) = client
                .pull_manifest_raw(&child_ref, &RegistryAuth::Anonymous, MANIFESTS)
                .await?;
            ensure!(
                reported == selected.digest
                    && sha256(&bytes) == selected.digest
                    && bytes.len() as u64 == selected.size,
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
        validate_config(&config, &manifest, is_official_base(&reference))?;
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

pub fn push(root: &Path, reference: &str) -> Result<String> {
    let destination: Reference = reference.parse()?;
    ensure!(
        destination.digest().is_none(),
        "push destination must be a tag"
    );
    let image = resolve(root, reference)?;
    let record: RefRecord = serde_json::from_reader(File::open(ref_path(root, &destination)?)?)?;
    ensure!(
        record.digest == image.digest,
        "image tag changed during push, retry"
    );
    tokio::runtime::Runtime::new()?.block_on(async {
        let client = client(&destination)?;
        client
            .auth(
                &destination,
                &RegistryAuth::Anonymous,
                RegistryOperation::Push,
            )
            .await?;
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
            .push_manifest_raw(&destination, data, record.manifest_type.parse()?)
            .await?;
        Ok(image.digest)
    })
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
            "manifests": [desc("linux", "linux", arch), desc("wrong", "freebsd", "386"), desc("correct", "freebsd", arch)]
        });
        let reference: Reference = "alpine:3.24.4".parse().unwrap();
        assert_eq!(
            serde_json::from_value::<Index>(doc)
                .unwrap()
                .select(&reference)
                .unwrap()
                .digest,
            "correct"
        );
        let linux =
            serde_json::json!({"schemaVersion": 2, "manifests": [desc("linux", "linux", arch)]});
        let message = serde_json::from_value::<Index>(linux)
            .unwrap()
            .select(&reference)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("docker.io/library/alpine:3.24.4"),
            "{message}"
        );
        assert!(message.contains("shert-images.toml"), "{message}");
    }
}
