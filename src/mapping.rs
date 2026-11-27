//! Exact base-image mapping rules (ADR-001): a project's `shert-images.toml`
//! first, then the built-in catalog.

// shortcut: main.rs does not call this module yet; drop once `build` wires it.
#![allow(dead_code)]

use crate::image;
use anyhow::{Context, Result, bail, ensure};
use oci_client::Reference;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const PROJECT_FILE: &str = "shert-images.toml";
const CATALOG: &str = include_str!("catalog.toml");
const MAX_PROJECT_FILE: u64 = 1024 * 1024;

/// A base-image substitution selected by an exact rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution {
    /// The reference as the build file spelled it, after argument expansion.
    pub requested: String,
    /// The normalized form the rule matched.
    pub canonical: String,
    /// The digest-pinned FreeBSD image to use instead.
    pub target: String,
    /// For example `freebsd/arm64`.
    pub platform: String,
    /// `catalog:<revision>` or `project:sha256:<hex of the raw file bytes>`.
    pub revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    version: u32,
    // The catalog's own revision; a project file is identified by its digest.
    revision: Option<String>,
    #[serde(default)]
    image: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    from: String,
    #[serde(default)]
    targets: Targets,
}

// Named fields with deny_unknown_fields limit architecture keys to these two.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Targets {
    amd64: Option<String>,
    arm64: Option<String>,
}

impl Targets {
    fn get(&self, arch: &str) -> Option<&str> {
        match arch {
            "amd64" => self.amd64.as_deref(),
            "arm64" => self.arm64.as_deref(),
            _ => None,
        }
    }
}

struct Rules {
    revision: String,
    rules: BTreeMap<String, Targets>,
}

fn canonical(reference: &str) -> Result<String> {
    let parsed: Reference = reference
        .parse()
        .with_context(|| format!("invalid image reference {reference:?}"))?;
    Ok(parsed.whole())
}

fn parse(text: &str, source: &str, revision: Option<String>) -> Result<Rules> {
    let file: RulesFile = toml::from_str(text).with_context(|| format!("parsing {source}"))?;
    ensure!(
        file.version == 1,
        "{source}: unsupported version {}, expected 1",
        file.version
    );
    let revision = match (revision, file.revision) {
        (Some(project), None) => project,
        (None, Some(catalog)) if !catalog.is_empty() => format!("catalog:{catalog}"),
        (Some(_), Some(_)) => bail!("{source}: `revision` is reserved for the built-in catalog"),
        (None, _) => bail!("{source}: the built-in catalog needs a revision"),
    };
    let mut rules = BTreeMap::new();
    for rule in file.image {
        let key = canonical(&rule.from).with_context(|| format!("{source}: rule `from`"))?;
        for (arch, target) in [
            ("amd64", &rule.targets.amd64),
            ("arm64", &rule.targets.arm64),
        ] {
            let Some(target) = target else { continue };
            let parsed: Reference = target
                .parse()
                .with_context(|| format!("{source}: invalid {arch} target {target:?} for {key}"))?;
            ensure!(
                parsed.digest().is_some(),
                "{source}: {arch} target {target:?} for {key} must be pinned with @sha256:<digest>"
            );
        }
        ensure!(
            rules.insert(key.clone(), rule.targets).is_none(),
            "{source}: duplicate rule for {key}"
        );
    }
    Ok(Rules { revision, rules })
}

fn layers(catalog: &str, project: Option<&[u8]>) -> Result<Vec<(Rules, &'static str)>> {
    let mut layers = Vec::with_capacity(2);
    if let Some(bytes) = project {
        let text = std::str::from_utf8(bytes).context("shert-images.toml is not UTF-8")?;
        let revision = format!("project:{}", image::sha256(bytes));
        layers.push((parse(text, PROJECT_FILE, Some(revision))?, PROJECT_FILE));
    }
    layers.push((
        parse(catalog, "the built-in image catalog", None)?,
        "the built-in image catalog",
    ));
    Ok(layers)
}

fn resolve_with(
    catalog: &str,
    project: Option<&[u8]>,
    arch: &str,
    reference: &str,
) -> Result<Option<Resolution>> {
    let key = canonical(reference)?;
    for (rules, source) in layers(catalog, project)? {
        let Some(targets) = rules.rules.get(&key) else {
            continue;
        };
        let target = targets.get(arch).with_context(|| {
            format!(
                "{reference} is mapped by {source}, but the rule has no freebsd/{arch} target; \
                 add `{arch} = \"<repository>@sha256:<digest>\"` to its targets in \
                 {PROJECT_FILE} at the build context root"
            )
        })?;
        return Ok(Some(Resolution {
            requested: reference.to_owned(),
            canonical: key,
            target: canonical(target)?,
            platform: format!("freebsd/{arch}"),
            revision: rules.revision,
        }));
    }
    Ok(None)
}

fn mapped_with(catalog: &str, project: Option<&[u8]>) -> Result<Vec<String>> {
    let mut keys: Vec<String> = layers(catalog, project)?
        .into_iter()
        .flat_map(|(rules, _)| rules.rules.into_keys())
        .collect();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

/// Reads `<context>/shert-images.toml` without following a final symlink.
fn read_project(context: &Path) -> Result<Option<Vec<u8>>> {
    let path = context.join(PROJECT_FILE);
    let file = match OpenOptions::new()
        .read(true)
        // O_NONBLOCK keeps a FIFO from blocking the open; it is rejected below.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("opening {}: it must be a regular file", path.display()));
        }
    };
    ensure!(
        file.metadata()?.is_file(),
        "{} must be a regular file",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(MAX_PROJECT_FILE + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_PROJECT_FILE,
        "{} exceeds 1 MiB",
        path.display()
    );
    Ok(Some(bytes))
}

/// Looks up an exact rule for `reference` for this host's architecture.
/// `None` means no rule exists and the reference names a native image.
///
/// # Errors
///
/// Fails on an invalid reference or rules file, or when a matching rule has
/// no target for this host's architecture.
pub fn resolve(context: &Path, reference: &str) -> Result<Option<Resolution>> {
    let project = read_project(context)?;
    resolve_with(
        CATALOG,
        project.as_deref(),
        image::architecture()?,
        reference,
    )
}

/// The canonical references that have a mapping rule, for error messages.
///
/// # Errors
///
/// Fails when the project rules file cannot be read or is invalid.
pub fn mapped_references(context: &Path) -> Result<Vec<String>> {
    mapped_with(CATALOG, read_project(context)?.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:dd01f49a7f6f967737caa8158ee0fe058f3d845382533e44ee1672fb07e72513";

    fn catalog(targets: &str) -> String {
        format!(
            "version = 1\nrevision = \"r1\"\n[[image]]\nfrom = \"alpine:3.24.4\"\ntargets = {targets}\n"
        )
    }

    fn target(repo: &str) -> String {
        format!("{repo}@{DIGEST}")
    }

    #[test]
    fn built_in_catalog_is_valid_and_has_no_targets_yet() -> Result<()> {
        assert_eq!(
            mapped_with(CATALOG, None)?,
            ["docker.io/library/alpine:3.24.4"]
        );
        let error = resolve_with(CATALOG, None, "arm64", "alpine:3.24.4")
            .err()
            .context("unpublished rule resolved")?;
        let message = format!("{error:#}");
        assert!(message.contains("alpine:3.24.4"), "{message}");
        assert!(message.contains("freebsd/arm64"), "{message}");
        assert!(message.contains(PROJECT_FILE), "{message}");
        Ok(())
    }

    #[test]
    fn both_alpine_spellings_match_the_catalog_rule() -> Result<()> {
        let text = catalog(&format!("{{ arm64 = \"{}\" }}", target("ghcr.io/x/alpine")));
        for spelling in ["alpine:3.24.4", "docker.io/library/alpine:3.24.4"] {
            let resolution =
                resolve_with(&text, None, "arm64", spelling)?.context("rule missed")?;
            assert_eq!(
                resolution,
                Resolution {
                    requested: spelling.into(),
                    canonical: "docker.io/library/alpine:3.24.4".into(),
                    target: target("ghcr.io/x/alpine"),
                    platform: "freebsd/arm64".into(),
                    revision: "catalog:r1".into(),
                }
            );
        }
        Ok(())
    }

    #[test]
    fn project_rule_beats_catalog_and_is_revisioned_by_digest() -> Result<()> {
        let text = catalog(&format!("{{ arm64 = \"{}\" }}", target("ghcr.io/x/alpine")));
        let project = format!(
            "version = 1\n[[image]]\nfrom = \"docker.io/library/alpine:3.24.4\"\n\
             targets = {{ amd64 = \"{0}\", arm64 = \"{0}\" }}\n",
            target("localhost:5000/compat")
        );
        let resolution = resolve_with(&text, Some(project.as_bytes()), "amd64", "alpine:3.24.4")?
            .context("rule missed")?;
        assert_eq!(resolution.target, target("localhost:5000/compat"));
        assert_eq!(resolution.platform, "freebsd/amd64");
        assert_eq!(
            resolution.revision,
            format!("project:{}", image::sha256(project.as_bytes()))
        );
        assert!(resolution.revision.starts_with("project:sha256:"));
        Ok(())
    }

    #[test]
    fn other_tags_registries_and_digests_do_not_match() -> Result<()> {
        let text = catalog(&format!("{{ arm64 = \"{}\" }}", target("ghcr.io/x/alpine")));
        for reference in [
            "alpine",
            "alpine:3.24",
            "quay.io/library/alpine:3.24.4",
            &format!("alpine@{DIGEST}"),
            &format!("alpine:3.24.4@{DIGEST}"),
        ] {
            assert_eq!(resolve_with(&text, None, "arm64", reference)?, None);
        }
        Ok(())
    }

    #[test]
    fn invalid_rules_files_are_rejected() {
        let project = |body: &str| format!("version = 1\n{body}");
        let cases = [
            project(
                "[[image]]\nfrom = \"alpine:3.24.4\"\n[[image]]\nfrom = \"docker.io/library/alpine:3.24.4\"\n",
            ),
            project("[[image]]\nfrom = \"a:1\"\ntargets = { arm64 = \"ghcr.io/x/a:1\" }\n"),
            project("[[image]]\nfrom = \"a:1\"\ntargets = { riscv64 = \"ghcr.io/x/a:1\" }\n"),
            project("[[image]]\nfrom = \"a:1\"\nto = \"b\"\n"),
            project("revision = \"mine\"\n"),
            "version = 2\n".into(),
        ];
        for case in cases {
            assert!(
                mapped_with(CATALOG, Some(case.as_bytes())).is_err(),
                "accepted {case}"
            );
        }
    }

    #[test]
    fn project_file_must_be_a_regular_file() -> Result<()> {
        let context = tempfile::tempdir()?;
        assert_eq!(read_project(context.path())?, None);
        let real = context.path().join("real.toml");
        std::fs::write(&real, "version = 1\n")?;
        std::os::unix::fs::symlink(&real, context.path().join(PROJECT_FILE))?;
        assert!(read_project(context.path()).is_err());
        std::fs::remove_file(context.path().join(PROJECT_FILE))?;
        std::fs::create_dir(context.path().join(PROJECT_FILE))?;
        assert!(read_project(context.path()).is_err());
        std::fs::remove_dir(context.path().join(PROJECT_FILE))?;
        std::fs::rename(&real, context.path().join(PROJECT_FILE))?;
        assert_eq!(
            read_project(context.path())?,
            Some(b"version = 1\n".to_vec())
        );
        Ok(())
    }
}
