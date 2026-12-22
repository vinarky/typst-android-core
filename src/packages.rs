use std::fs;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use tar::Archive;
use typst::diag::{PackageError, PackageResult};
use typst::syntax::package::PackageSpec;

const PACKAGES_BASE_URL: &str = "https://packages.typst.org";

/// Resolves a Typst `@preview/<name>:<version>` package to a local cache directory.
/// When `offline_only` is true, only already-cached packages are returned.
pub fn resolve_package(
    cache_dir: &Path,
    spec: &PackageSpec,
    offline_only: bool,
) -> PackageResult<PathBuf> {
    if spec.namespace != "preview" {
        return Err(PackageError::NotFound(spec.clone()));
    }

    let pkg_dir = cache_dir
        .join("packages")
        .join(spec.namespace.as_str())
        .join(spec.name.as_str())
        .join(spec.version.to_string());

    if pkg_dir.join("typst.toml").exists() {
        return Ok(pkg_dir);
    }

    if offline_only {
        return Err(PackageError::NetworkFailed(Some(
            "Offline mode enabled and package is not cached locally".into(),
        )));
    }

    download_and_extract(spec, &pkg_dir)?;
    Ok(pkg_dir)
}

fn download_and_extract(spec: &PackageSpec, dest_dir: &Path) -> PackageResult<()> {
    let url = format!(
        "{}/{}/{}-{}.tar.gz",
        PACKAGES_BASE_URL, spec.namespace, spec.name, spec.version
    );

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(45))
        .build();

    let response = agent.get(&url).call().map_err(|e| match e {
        ureq::Error::Status(404, _) => PackageError::NotFound(spec.clone()),
        other => PackageError::NetworkFailed(Some(other.to_string().into())),
    })?;

    let mut raw_bytes = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut raw_bytes)
        .map_err(|e| PackageError::NetworkFailed(Some(e.to_string().into())))?;

    let parent = dest_dir
        .parent()
        .ok_or_else(|| PackageError::Other(Some("Invalid package cache path".into())))?;
    fs::create_dir_all(parent)
        .map_err(|e| PackageError::Other(Some(format!("Failed to create cache dir: {e}").into())))?;

    let tmp_dir = parent.join(format!(
        ".{}-{}.tmp",
        spec.version,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| PackageError::Other(Some(format!("Failed to create temp dir: {e}").into())))?;

    let gz = GzDecoder::new(Cursor::new(raw_bytes));
    let mut archive = Archive::new(gz);
    for entry_res in archive
        .entries()
        .map_err(|e| PackageError::MalformedArchive(Some(e.to_string().into())))?
    {
        let mut entry = entry_res
            .map_err(|e| PackageError::MalformedArchive(Some(e.to_string().into())))?;
        let entry_path = entry
            .path()
            .map_err(|e| PackageError::MalformedArchive(Some(e.to_string().into())))?
            .into_owned();

        // Guard against path traversal entries (e.g. "../")
        if entry_path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            continue;
        }

        let target = tmp_dir.join(&entry_path);
        if let Some(p) = target.parent() {
            let _ = fs::create_dir_all(p);
        }
        entry
            .unpack(&target)
            .map_err(|e| PackageError::MalformedArchive(Some(e.to_string().into())))?;
    }

    if dest_dir.exists() {
        let _ = fs::remove_dir_all(dest_dir);
    }
    if fs::rename(&tmp_dir, dest_dir).is_err() {
        // Fallback cleanup if rename raced with another call
        let _ = fs::remove_dir_all(&tmp_dir);
        if !dest_dir.join("typst.toml").exists() {
            return Err(PackageError::Other(Some(
                "Failed to finalize extracted package".into(),
            )));
        }
    }

    Ok(())
}

pub fn clear_package_cache(cache_dir: &Path) -> Result<(), String> {
    let packages_dir = cache_dir.join("packages");
    if packages_dir.exists() {
        fs::remove_dir_all(&packages_dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}
