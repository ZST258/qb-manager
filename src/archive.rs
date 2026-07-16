use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::code::resolve_folder_name_with_strip;
use crate::config::{Config, ConflictPolicy, OrganizerStrategy};
use crate::faststart::faststart_tree;
use crate::qb::{QbClient, Torrent, TorrentFile};
use crate::state::{ArchiveJobRecord, StateStore};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub files: Vec<TorrentFile>,
    pub total_bytes: u64,
}

pub async fn archive_torrent(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    torrent: &Torrent,
    codec_ok: bool,
) -> Result<PathBuf> {
    if cfg.is_observe() {
        bail!("archive_torrent cannot run in observe mode");
    }
    if !cfg.archive.enabled || !cfg.tags_are_managed(&torrent.tags) {
        bail!("torrent is outside the enabled archive scope");
    }
    if let Some(mut existing) = state.archive_job(&torrent.hash)? {
        if existing.state == "cancelled" {
            bail!("archive job was cancelled by an operator");
        }
        if existing.state == "completed" {
            let destination = PathBuf::from(&existing.destination);
            if destination.exists() {
                return Ok(destination);
            }
            bail!(
                "completed archive destination is missing: {}",
                destination.display()
            );
        }
        if existing.state == "planned" {
            if client.torrent_by_hash(&torrent.hash).await?.is_some() {
                client.delete_torrent(&torrent.hash, false, false).await?;
            }
            state.update_archive_state(&torrent.hash, "detached", None)?;
            existing.state = "detached".to_string();
        }
        if existing.state == "detached" {
            let source = PathBuf::from(&existing.source);
            let manifest: ArchiveManifest = serde_json::from_str(&existing.manifest_json)?;
            cleanup_manifest_files(cfg, &source, &manifest)?;
            if cfg.faststart.enabled && cfg.faststart.on_archive && existing.codec_ok {
                let summary = faststart_tree(cfg, &source, false)?;
                if summary.failed > 0 && cfg.faststart.fail_archive_on_error {
                    bail!("faststart failed for {} file(s)", summary.failed);
                }
            }
            state.update_archive_state(&torrent.hash, "optimized", None)?;
            existing.state = "optimized".to_string();
        }
        return reconcile_job(cfg, state, &existing);
    }

    let source = cfg.validate_download_path(Path::new(&torrent.content_path))?;
    fs::create_dir_all(&cfg.paths.dest_dir)
        .with_context(|| format!("create destination root {}", cfg.paths.dest_dir.display()))?;
    let destination_root = fs::canonicalize(&cfg.paths.dest_dir)
        .with_context(|| format!("canonicalize {}", cfg.paths.dest_dir.display()))?;
    let folder_name = destination_name(cfg, torrent, &source);
    let destination = choose_destination(cfg, &destination_root, &folder_name)?;
    let id = Uuid::new_v4().simple().to_string();
    let staging = destination_root.join(format!(".qb-manager.part.{id}"));

    let files = client
        .list_files(&torrent.hash)
        .await
        .context("capture qBittorrent file manifest before detach")?;
    let total_bytes = files
        .iter()
        .filter_map(|file| u64::try_from(file.size).ok())
        .sum();
    let manifest = ArchiveManifest { files, total_bytes };
    ensure_manifest_has_content(cfg, &manifest)?;
    let record = ArchiveJobRecord {
        id,
        hash: torrent.hash.clone(),
        state: "planned".to_string(),
        source: source.to_string_lossy().into_owned(),
        destination: destination.to_string_lossy().into_owned(),
        staging: staging.to_string_lossy().into_owned(),
        manifest_json: serde_json::to_string(&manifest)?,
        codec_ok,
        last_error: None,
    };
    state.create_archive_job(&record)?;

    client
        .delete_torrent(&torrent.hash, false, false)
        .await
        .context("detach torrent before archive filesystem changes")?;
    state.update_archive_state(&torrent.hash, "detached", None)?;

    cleanup_manifest_files(cfg, &source, &manifest)?;
    if cfg.faststart.enabled && cfg.faststart.on_archive && codec_ok && source.exists() {
        let summary = faststart_tree(cfg, &source, false)?;
        if summary.failed > 0 && cfg.faststart.fail_archive_on_error {
            bail!("faststart failed for {} file(s)", summary.failed);
        }
    }
    state.update_archive_state(&torrent.hash, "optimized", None)?;

    transfer(&source, &destination, &staging, manifest.total_bytes)?;
    state.update_archive_state(&torrent.hash, "committed", None)?;
    if source.exists() {
        remove_path(&source).with_context(|| format!("remove source {}", source.display()))?;
    }
    state.update_archive_state(&torrent.hash, "completed", None)?;
    info!(hash = %torrent.hash, destination = %destination.display(), "archive transaction completed");
    Ok(destination)
}

pub fn reconcile_pending(cfg: &Config, state: &StateStore) -> Result<usize> {
    let mut completed = 0;
    for mut job in state.pending_archive_jobs()? {
        if job.state == "planned" {
            // The torrent may still be attached to qB; only the async archive service may
            // perform that live check and detach it.
            continue;
        }
        if job.state == "detached" {
            let source = PathBuf::from(&job.source);
            let manifest: ArchiveManifest = serde_json::from_str(&job.manifest_json)?;
            cleanup_manifest_files(cfg, &source, &manifest)?;
            if cfg.faststart.enabled && cfg.faststart.on_archive && job.codec_ok {
                let summary = faststart_tree(cfg, &source, false)?;
                if summary.failed > 0 && cfg.faststart.fail_archive_on_error {
                    state.update_archive_state(
                        &job.hash,
                        "needs_attention",
                        Some("faststart failed during recovery"),
                    )?;
                    continue;
                }
            }
            state.update_archive_state(&job.hash, "optimized", None)?;
            job.state = "optimized".to_string();
        }
        match reconcile_job(cfg, state, &job) {
            Ok(_) => completed += 1,
            Err(error) => {
                state.update_archive_state(
                    &job.hash,
                    "needs_attention",
                    Some(&format!("{error:#}")),
                )?;
                warn!(hash = %job.hash, error = %format!("{error:#}"), "archive reconciliation needs attention");
            }
        }
    }
    Ok(completed)
}

fn reconcile_job(cfg: &Config, state: &StateStore, job: &ArchiveJobRecord) -> Result<PathBuf> {
    let source = PathBuf::from(&job.source);
    let destination = PathBuf::from(&job.destination);
    let staging = PathBuf::from(&job.staging);

    if destination.exists() && !source.exists() && !staging.exists() {
        state.update_archive_state(&job.hash, "completed", None)?;
        return Ok(destination);
    }
    if destination.exists() && source.exists() {
        let source_layout = tree_layout(&source)?;
        let destination_layout = tree_layout(&destination)?;
        if !source_layout.is_empty() && source_layout == destination_layout {
            sync_tree(&destination)?;
            remove_path(&source)?;
            state.update_archive_state(&job.hash, "completed", None)?;
            return Ok(destination);
        }
        bail!(
            "source and destination layouts differ; refusing to merge {} and {}",
            source.display(),
            destination.display()
        );
    }
    if staging.exists() && destination.exists() {
        bail!("both staging and destination exist");
    }
    if staging.exists() && !destination.exists() {
        if source.exists() {
            let source_layout = tree_layout(&source)?;
            let staging_layout = tree_layout(&staging)?;
            if source_layout.is_empty() || source_layout != staging_layout {
                bail!(
                    "staging is incomplete or differs from source; refusing to commit {}",
                    staging.display()
                );
            }
            sync_tree(&staging)?;
        }
        fs::rename(&staging, &destination).with_context(|| {
            format!(
                "commit recovered staging {} -> {}",
                staging.display(),
                destination.display()
            )
        })?;
        sync_parent(&destination)?;
        if source.exists() {
            remove_path(&source)?;
        }
        state.update_archive_state(&job.hash, "completed", None)?;
        return Ok(destination);
    }
    if source.exists() && !destination.exists() {
        let manifest: ArchiveManifest = serde_json::from_str(&job.manifest_json)?;
        transfer(&source, &destination, &staging, manifest.total_bytes)?;
        if source.exists() {
            remove_path(&source)?;
        }
        state.update_archive_state(&job.hash, "completed", None)?;
        return Ok(destination);
    }
    if !source.exists() && !destination.exists() && !staging.exists() {
        bail!("source, staging and destination are all missing");
    }
    let _ = cfg;
    bail!("archive job could not be reconciled")
}

fn destination_name(cfg: &Config, torrent: &Torrent, source: &Path) -> String {
    let raw = match cfg.organizer.strategy {
        OrganizerStrategy::MediaCode => {
            resolve_folder_name_with_strip(source, &torrent.name, &cfg.rules.code_strip_patterns)
        }
        OrganizerStrategy::OriginalName => Path::new(&torrent.name)
            .file_stem()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| torrent.name.clone()),
    };
    safe_component(&raw, &torrent.hash)
}

fn safe_component(value: &str, hash: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '\0' => '_',
            _ if ch.is_control() => '_',
            _ => ch,
        })
        .collect();
    let cleaned = cleaned.trim_matches([' ', '.', '_']);
    if cleaned.is_empty() || matches!(cleaned, "." | "..") {
        hash.chars().take(12).collect()
    } else {
        cleaned.chars().take(180).collect()
    }
}

fn choose_destination(cfg: &Config, root: &Path, name: &str) -> Result<PathBuf> {
    let base = root.join(name);
    if !base.exists() {
        return Ok(base);
    }
    match cfg.archive.conflict_policy {
        ConflictPolicy::Fail => bail!("archive destination already exists: {}", base.display()),
        ConflictPolicy::Suffix => {
            for suffix in 1..10_000 {
                let candidate = root.join(format!("{name}-{suffix}"));
                if !candidate.exists() {
                    return Ok(candidate);
                }
            }
            bail!("could not find a free destination for {name}")
        }
    }
}

fn ensure_manifest_has_content(cfg: &Config, manifest: &ArchiveManifest) -> Result<()> {
    let minimum = cfg.min_file_size_bytes() as i64;
    if manifest.files.is_empty() {
        bail!("qBittorrent returned an empty file manifest");
    }
    if !manifest
        .files
        .iter()
        .any(|file| file.size >= minimum && file.priority != 0)
    {
        bail!("nothing would remain after the configured small-file filter");
    }
    Ok(())
}

fn cleanup_manifest_files(cfg: &Config, source: &Path, manifest: &ArchiveManifest) -> Result<()> {
    let minimum = cfg.min_file_size_bytes();
    for file in &manifest.files {
        let Ok(size) = u64::try_from(file.size) else {
            continue;
        };
        if size >= minimum {
            continue;
        }
        let Some(path) = manifest_path(source, &file.name) else {
            warn!(name = %file.name, "skip unsafe manifest path");
            continue;
        };
        if !path.exists() {
            continue;
        }
        let resolved = fs::canonicalize(&path)?;
        let root = if source.is_dir() {
            fs::canonicalize(source)?
        } else {
            fs::canonicalize(source.parent().unwrap_or_else(|| Path::new(".")))?
        };
        if resolved != source && !resolved.starts_with(&root) {
            bail!(
                "manifest path escapes archive source: {}",
                resolved.display()
            );
        }
        if resolved.is_file() {
            fs::remove_file(&resolved)?;
        }
    }
    if source.is_dir() {
        remove_empty_dirs(source)?;
    }
    Ok(())
}

fn manifest_path(source: &Path, name: &str) -> Option<PathBuf> {
    if source.is_file() {
        return Some(source.to_path_buf());
    }
    let relative = Path::new(name);
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let mut components = relative.components();
    let first = components.next();
    let source_name = source.file_name();
    let relative = match (first, source_name) {
        (Some(Component::Normal(first)), Some(source_name)) if first == source_name => {
            components.as_path()
        }
        _ => relative,
    };
    Some(source.join(relative))
}

fn transfer(source: &Path, destination: &Path, staging: &Path, total_bytes: u64) -> Result<()> {
    if destination.exists() {
        bail!("destination already exists: {}", destination.display());
    }
    if staging.exists() {
        bail!("staging already exists: {}", staging.display());
    }
    let parent = destination
        .parent()
        .context("archive destination has no parent")?;
    fs::create_dir_all(parent)?;

    if same_filesystem(source, parent)? {
        stage_by_rename(source, staging)?;
    } else {
        let available = fs2::available_space(parent)?;
        let margin = total_bytes / 20 + 64 * 1024 * 1024;
        if available < total_bytes.saturating_add(margin) {
            bail!(
                "insufficient destination space: need {total_bytes} bytes plus margin, have {available}"
            );
        }
        copy_to_staging(source, staging)?;
        let source_layout = tree_layout(source)?;
        let staging_layout = tree_layout(staging)?;
        if source_layout.is_empty() || source_layout != staging_layout {
            bail!("cross-filesystem staging verification failed");
        }
    }
    fs::rename(staging, destination).with_context(|| {
        format!(
            "commit archive staging {} -> {}",
            staging.display(),
            destination.display()
        )
    })?;
    sync_parent(destination)?;
    Ok(())
}

fn stage_by_rename(source: &Path, staging: &Path) -> Result<()> {
    if source.is_dir() {
        fs::rename(source, staging)?;
        sync_parent(source)?;
        sync_parent(staging)?;
        return Ok(());
    }
    fs::create_dir_all(staging)?;
    let file_name = source.file_name().context("source file has no name")?;
    fs::rename(source, staging.join(file_name))?;
    sync_parent(source)?;
    sync_parent(&staging.join(file_name))?;
    Ok(())
}

fn copy_to_staging(source: &Path, staging: &Path) -> Result<()> {
    if source.is_file() {
        fs::create_dir_all(staging)?;
        let file_name = source.file_name().context("source file has no name")?;
        copy_file(source, &staging.join(file_name))?;
    } else {
        copy_tree(source, staging)?;
    }
    sync_tree(staging)?;
    Ok(())
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&from, &to)?;
        } else if entry.file_type()?.is_file() {
            copy_file(&from, &to)?;
        }
    }
    Ok(())
}

fn copy_file(source: &Path, destination: &Path) -> Result<()> {
    let mut input = File::open(source)?;
    let mut output = File::create(destination)?;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
    }
    output.sync_all()?;
    let source_len = input.metadata()?.len();
    let destination_len = output.metadata()?.len();
    if source_len != destination_len {
        bail!("copy length mismatch: {source_len} != {destination_len}");
    }
    Ok(())
}

fn sync_tree(path: &Path) -> Result<()> {
    if path.is_file() {
        File::open(path)?.sync_all()?;
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        if path.is_dir() {
            sync_tree(&path)?;
        } else if path.is_file() {
            File::open(&path)?.sync_all()?;
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

fn tree_layout(path: &Path) -> Result<Vec<(PathBuf, u64)>> {
    if path.is_file() {
        let name = path.file_name().context("archive file has no name")?;
        return Ok(vec![(PathBuf::from(name), fs::metadata(path)?.len())]);
    }
    let mut layout = Vec::new();
    let mut stack = vec![(path.to_path_buf(), PathBuf::new())];
    while let Some((directory, relative)) = stack.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let child_relative = relative.join(entry.file_name());
            if file_type.is_dir() {
                stack.push((entry.path(), child_relative));
            } else if file_type.is_file() {
                layout.push((child_relative, entry.metadata()?.len()));
            } else {
                bail!("archive tree contains an unsupported special file");
            }
        }
    }
    layout.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(layout)
}

fn sync_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_empty_dirs(root: &Path) -> Result<bool> {
    if !root.is_dir() {
        return Ok(false);
    }
    let mut empty = true;
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            if remove_empty_dirs(&path)? {
                fs::remove_dir(&path)?;
            } else {
                empty = false;
            }
        } else {
            empty = false;
        }
    }
    Ok(empty)
}

#[cfg(unix)]
fn same_filesystem(source: &Path, destination_parent: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(source)?.dev() == fs::metadata(destination_parent)?.dev())
}

#[cfg(not(unix))]
fn same_filesystem(_source: &Path, _destination_parent: &Path) -> Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_parent_components_in_manifest() {
        let root = Path::new("/tmp/root");
        assert!(manifest_path(root, "../escape.mkv").is_none());
        assert!(manifest_path(root, "/absolute.mkv").is_none());
        assert_eq!(
            manifest_path(root, "root/video.mkv").unwrap(),
            root.join("video.mkv")
        );
    }

    #[test]
    fn safe_component_never_returns_dot() {
        assert_eq!(safe_component("../", "abcdef"), "abcdef");
        assert_eq!(safe_component("A/B", "abcdef"), "A_B");
    }

    #[test]
    fn same_filesystem_transfer_commits_atomically() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("library").join("movie");
        let staging = root.path().join("library").join(".part");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();

        transfer(&source, &destination, &staging, 7).unwrap();

        assert!(!source.exists());
        assert!(!staging.exists());
        assert_eq!(
            std::fs::read(destination.join("video.mkv")).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn transfer_refuses_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        let staging = root.path().join("staging");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let error = transfer(&source, &destination, &staging, 0).unwrap_err();
        assert!(error.to_string().contains("destination already exists"));
        assert!(source.exists());
    }

    #[test]
    fn tree_layout_detects_equal_size_but_different_content_shape() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left");
        let right = root.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        std::fs::write(left.join("a.mkv"), b"1234").unwrap();
        std::fs::write(right.join("b.mkv"), b"1234").unwrap();
        let left_layout = tree_layout(&left).unwrap();
        let right_layout = tree_layout(&right).unwrap();
        assert_ne!(left_layout, right_layout);
        assert_eq!(
            left_layout.iter().map(|(_, size)| size).sum::<u64>(),
            right_layout.iter().map(|(_, size)| size).sum::<u64>()
        );
    }

    #[test]
    fn reconciliation_refuses_partial_cross_filesystem_staging() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let staging = root.path().join(".qb-manager.part.test");
        let destination = root.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        std::fs::write(staging.join("video.mkv"), b"partial").unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\n",
                root.path().display(),
                root.path().display()
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let state = StateStore::open(&root.path().join("state.db")).unwrap();
        let job = ArchiveJobRecord {
            id: "job".to_string(),
            hash: "a".repeat(40),
            state: "optimized".to_string(),
            source: source.display().to_string(),
            destination: destination.display().to_string(),
            staging: staging.display().to_string(),
            manifest_json: serde_json::to_string(&ArchiveManifest {
                files: Vec::new(),
                total_bytes: 8,
            })
            .unwrap(),
            codec_ok: false,
            last_error: None,
        };
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("staging is incomplete"));
        assert!(source.exists());
        assert!(staging.exists());
        assert!(!destination.exists());
    }
}
