use anyhow::{Context, Result, ensure};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub(crate) fn resolve() -> Result<PathBuf> {
    let executable = std::env::current_exe().context("find Shert executable")?;
    let directory = executable
        .parent()
        .context("find Shert executable directory")?;
    resolve_in(directory)
}

fn resolve_in(directory: &Path) -> Result<PathBuf> {
    let preferred = directory.join("shert-frontend");
    let helper = match fs::symlink_metadata(&preferred) {
        Ok(_) => preferred,
        Err(error) if error.kind() == io::ErrorKind::NotFound => directory.join("shert-dockerfile"),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", preferred.display()));
        }
    };
    let metadata = fs::metadata(&helper).with_context(|| {
        format!(
            "find paired shert-frontend or shert-dockerfile in {}",
            directory.display()
        )
    })?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "paired frontend {} is not an executable file",
        helper.display()
    );
    Ok(helper)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_legacy_only_when_preferred_is_absent() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let legacy = directory.path().join("shert-dockerfile");
        let preferred = directory.path().join("shert-frontend");
        assert!(resolve_in(directory.path()).is_err());
        fs::write(&legacy, b"legacy")?;
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755))?;
        assert_eq!(resolve_in(directory.path())?, legacy);
        fs::write(&preferred, b"preferred")?;
        fs::set_permissions(&preferred, fs::Permissions::from_mode(0o644))?;
        assert!(resolve_in(directory.path()).is_err());
        fs::set_permissions(&preferred, fs::Permissions::from_mode(0o755))?;
        assert_eq!(resolve_in(directory.path())?, preferred);
        fs::remove_file(&preferred)?;
        std::os::unix::fs::symlink("missing", &preferred)?;
        assert!(resolve_in(directory.path()).is_err());
        Ok(())
    }
}
