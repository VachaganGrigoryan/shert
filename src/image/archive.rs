use super::*;
use std::collections::BTreeSet;

const LAYOUT_VERSION: &str = "1.0.0";
const REF_NAME: &str = "org.opencontainers.image.ref.name";
const METADATA_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Layout {
    image_layout_version: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveIndex {
    schema_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_type: Option<String>,
    manifests: Vec<ArchiveEntry>,
}

#[derive(Deserialize, Serialize)]
struct ArchiveEntry {
    #[serde(flatten)]
    descriptor: Descriptor,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

pub(crate) fn save_for_platform(
    root: &Path,
    reference: &str,
    output: impl Write,
    platform: ImagePlatform,
) -> Result<()> {
    let reference: oci_client::Reference = reference.parse()?;
    ensure!(reference.digest().is_none(), "save requires an image tag");
    let image = resolve_for_platform(root, &reference.whole(), platform)?;
    let mut archive = tar::Builder::new(output);
    append_metadata(
        &mut archive,
        "oci-layout",
        &Layout {
            image_layout_version: LAYOUT_VERSION.into(),
        },
    )?;
    append_metadata(
        &mut archive,
        "index.json",
        &ArchiveIndex {
            schema_version: 2,
            media_type: Some(remote::INDEX.into()),
            manifests: vec![ArchiveEntry {
                descriptor: image.descriptor.clone(),
                annotations: BTreeMap::from([(REF_NAME.into(), reference.whole())]),
            }],
        },
    )?;
    let mut seen = BTreeSet::new();
    for descriptor in [&image.descriptor, &image.manifest.config]
        .into_iter()
        .chain(&image.manifest.layers)
    {
        if seen.insert(&descriptor.digest) {
            let path = blob_path(root, &descriptor.digest)?;
            verify_file(&path, descriptor)?;
            let name = format!("blobs/sha256/{}", digest_hex(&descriptor.digest)?);
            append(&mut archive, &name, descriptor.size, File::open(path)?)?;
        }
    }
    archive.finish()?;
    Ok(())
}

fn append_metadata(
    archive: &mut tar::Builder<impl Write>,
    path: &str,
    value: &impl Serialize,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    append(archive, path, bytes.len() as u64, bytes.as_slice())
}

fn append(
    archive: &mut tar::Builder<impl Write>,
    path: &str,
    size: u64,
    data: impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_size(size);
    header.set_mode(0o644);
    archive.append_data(&mut header, path, data)?;
    Ok(())
}

pub(crate) fn load_for_platform(
    root: &Path,
    input: impl Read,
    platform: ImagePlatform,
) -> Result<String> {
    let cache = cache_dir(root)?;
    let staging = tempfile::tempdir_in(&cache)?;
    let mut layout: Option<Layout> = None;
    let mut index: Option<ArchiveIndex> = None;
    let mut archive = tar::Archive::new(input);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.components().collect::<PathBuf>();
        let name = path.to_str().context("archive path is not UTF-8")?;
        let name = name.strip_prefix("./").unwrap_or(name);
        if entry.header().entry_type().is_dir() && matches!(name, "." | "blobs" | "blobs/sha256") {
            continue;
        }
        ensure!(
            entry.header().entry_type().is_file(),
            "unsupported archive entry {name:?}"
        );
        match name {
            "oci-layout" if layout.is_none() => layout = Some(read_metadata(&mut entry)?),
            "index.json" if index.is_none() => index = Some(read_metadata(&mut entry)?),
            name if name.starts_with("blobs/sha256/") => {
                let hex = &name["blobs/sha256/".len()..];
                let digest = format!("sha256:{hex}");
                digest_hex(&digest)?;
                let path = blob_path(staging.path(), &digest)?;
                fs::create_dir_all(path.parent().context("staging blob has no parent")?)?;
                let mut target = File::options()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .with_context(|| format!("duplicate or invalid archive blob {digest}"))?;
                let actual_size = io::copy(&mut entry, &mut target)?;
                ensure!(
                    actual_size == entry.size(),
                    "truncated archive blob {digest}"
                );
                target.sync_all()?;
                ensure!(
                    digest_reader(File::open(&path)?)? == digest,
                    "bad archive blob digest {digest}"
                );
            }
            _ => bail!("unsupported or duplicate OCI archive entry {name:?}"),
        }
    }
    ensure!(
        layout.context("missing oci-layout")?.image_layout_version == LAYOUT_VERSION,
        "unsupported OCI layout version"
    );
    let index = index.context("missing index.json")?;
    ensure!(
        index.schema_version == 2
            && index
                .media_type
                .as_deref()
                .is_none_or(|kind| kind == remote::INDEX)
            && index.manifests.len() == 1,
        "expected an OCI layout with one tagged image"
    );
    let item = index
        .manifests
        .into_iter()
        .next()
        .context("missing image")?;
    let reference: oci_client::Reference = item
        .annotations
        .get(REF_NAME)
        .context("OCI archive has no image tag")?
        .parse()?;
    ensure!(
        reference.digest().is_none(),
        "archive reference must be a tag"
    );
    ensure!(
        [MANIFEST, DOCKER_MANIFEST].contains(&item.descriptor.media_type.as_str()),
        "unsupported archive manifest media type"
    );
    let scratch = staging.path();
    verify_file(
        &blob_path(scratch, &item.descriptor.digest)?,
        &item.descriptor,
    )?;
    let image = read_image(
        scratch,
        &item.descriptor.digest,
        &item.descriptor.media_type,
        &reference.whole(),
        platform,
        remote::is_official_manifest(&item.descriptor.digest),
    )?;
    ensure!(
        image.descriptor.media_type == item.descriptor.media_type,
        "archive manifest media type mismatch"
    );
    for (layer, diff_id) in image.manifest.layers.iter().zip(&image.rootfs.diff_ids) {
        let path = blob_path(scratch, &layer.digest)?;
        verify_file(&path, layer)?;
        verify_diff_id(&path, layer, diff_id)?;
    }
    for descriptor in [&image.descriptor, &image.manifest.config]
        .into_iter()
        .chain(&image.manifest.layers)
    {
        let source = blob_path(scratch, &descriptor.digest)?;
        let destination = blob_path(root, &descriptor.digest)?;
        match fs::hard_link(&source, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                verify_file(&destination, descriptor)?
            }
            Err(error) => return Err(error.into()),
        }
    }
    File::open(&cache)?.sync_all()?;
    publish_ref(root, &reference, &image.descriptor)?;
    Ok(reference.whole())
}

fn read_metadata<T: serde::de::DeserializeOwned>(
    entry: &mut tar::Entry<'_, impl Read>,
) -> Result<T> {
    ensure!(
        entry.size() <= METADATA_LIMIT,
        "archive metadata exceeds 16 MiB"
    );
    Ok(serde_json::from_reader(entry)?)
}
