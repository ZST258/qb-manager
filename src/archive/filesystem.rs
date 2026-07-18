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

fn cleanup_manifest_files(
    cfg: &Config,
    source: &Path,
    manifest: &ArchiveManifest,
) -> Result<usize> {
    cleanup_manifest_files_at(cfg, source, source, manifest, None)
}

fn cleanup_workspace_manifest_files(
    cfg: &Config,
    workspace_payload: &Path,
    logical_source: &Path,
    manifest: &ArchiveManifest,
    frozen_workspace: &SourceCleanupManifest,
) -> Result<usize> {
    cleanup_manifest_files_at(
        cfg,
        workspace_payload,
        logical_source,
        manifest,
        Some(frozen_workspace),
    )
}

fn cleanup_manifest_files_at(
    cfg: &Config,
    source: &Path,
    logical_source: &Path,
    manifest: &ArchiveManifest,
    frozen_workspace: Option<&SourceCleanupManifest>,
) -> Result<usize> {
    validate_archive_tree_root(source, "local archive source")?;
    let _ = tree_layout(source)?;
    if let Some(frozen) = frozen_workspace {
        validate_source_cleanup_manifest(frozen)?;
    }
    let minimum = cfg.min_file_size_bytes();
    let mut removed = 0usize;
    for file in &manifest.files {
        let Ok(size) = u64::try_from(file.size) else {
            continue;
        };
        if size >= minimum {
            continue;
        }
        let Some(path) = manifest_path_for(source, logical_source, &file.name) else {
            warn!(name = %file.name, "skip unsafe manifest path");
            continue;
        };
        if !path_entry_exists(&path)? {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            bail!(
                "manifest cleanup target is a symlink or special file: {}",
                path.display()
            );
        }
        let relative = if fs::symlink_metadata(source)?.is_file() {
            PathBuf::from(
                source
                    .file_name()
                    .context("manifest cleanup file has no name")?,
            )
        } else {
            path.strip_prefix(source)
                .context("manifest cleanup target escaped its workspace root")?
                .to_path_buf()
        };
        let frozen_identity = frozen_workspace.map(|frozen| {
            expected_path_identity(&frozen.file_identities, &relative).with_context(|| {
                format!(
                    "manifest cleanup target is absent from the frozen workspace identity: {}",
                    path.display()
                )
            })
        });
        let frozen_identity = frozen_identity.transpose()?;
        let expected_size = if let Some(frozen) = frozen_workspace {
            let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
            frozen
                .layout
                .files
                .binary_search_by(|entry| entry.relative_path_hex.as_str().cmp(&key))
                .ok()
                .and_then(|index| frozen.layout.files.get(index))
                .map(|entry| entry.size)
                .with_context(|| {
                    format!(
                        "manifest cleanup target is absent from the frozen workspace layout: {}",
                        path.display()
                    )
                })?
        } else {
            size
        };
        let frozen_identity_matches = match frozen_identity {
            Some(expected) => file_matches_identity(&path, &metadata, expected)?,
            None => true,
        };
        if frozen_workspace.is_none() && metadata.len() != expected_size {
            bail!(
                "manifest cleanup target changed size after qBittorrent detach; refusing to delete {} (expected {}, found {})",
                path.display(),
                expected_size,
                metadata.len()
            );
        }
        if metadata.len() != expected_size || !frozen_identity_matches {
            bail!(
                "manifest cleanup target changed after workspace verification; refusing to delete {} (expected size {}, found {})",
                path.display(),
                expected_size,
                metadata.len()
            );
        }
        let initial_identity = metadata_device_inode(&metadata);
        let resolved = fs::canonicalize(&path)?;
        let root = if fs::symlink_metadata(source)?.is_dir() {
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
        let rechecked = fs::symlink_metadata(&path)?;
        if rechecked.file_type().is_symlink()
            || !rechecked.is_file()
            || rechecked.len() != expected_size
            || metadata_device_inode(&rechecked) != initial_identity
            || frozen_identity
                .is_some_and(|expected| !metadata_matches_identity(&rechecked, expected))
        {
            bail!(
                "manifest cleanup target changed during verification; refusing to delete {}",
                path.display()
            );
        }
        fs::remove_file(&path)?;
        removed = removed.saturating_add(1);
    }
    if source.is_dir() {
        remove_empty_dirs(source)?;
    }
    Ok(removed)
}

#[cfg(test)]
fn manifest_path(source: &Path, name: &str) -> Option<PathBuf> {
    manifest_path_for(source, source, name)
}

fn manifest_path_for(container: &Path, logical_source: &Path, name: &str) -> Option<PathBuf> {
    if logical_source.is_file() {
        let file_name = logical_source.file_name()?;
        return Some(if container.is_file() {
            container.to_path_buf()
        } else {
            container.join(file_name)
        });
    }
    if container.is_file() {
        return Some(container.to_path_buf());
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
    let source_name = logical_source.file_name();
    let relative = match (first, source_name) {
        (Some(Component::Normal(first)), Some(source_name)) if first == source_name => {
            components.as_path()
        }
        _ => relative,
    };
    Some(container.join(relative))
}

fn apply_sanitized_payload_permissions(
    payload: &Path,
    logical_source: &Path,
    library_root: &Path,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    validate_source_cleanup_manifest(expected)?;
    validate_archive_directory_root(payload, "archive payload permission root")?;
    let (files, mut directories) = tree_layout_and_directories_filtered(payload, true)?;
    for (relative, _) in files {
        let identity =
            expected_path_identity(&expected.file_identities, &relative).with_context(|| {
                format!(
                    "archive payload has an unexpected file {}",
                    relative.display()
                )
            })?;
        let payload_path = payload.join(&relative);
        let source_path = if expected.root_identity.source_is_file {
            logical_source.to_path_buf()
        } else {
            logical_source.join(&relative)
        };
        apply_frozen_or_current_mode(&payload_path, &source_path, identity.unix_mode, false)?;
    }
    directories.sort_by(|left, right| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| right.cmp(left))
    });
    for relative in directories {
        let identity = expected_path_identity(&expected.directory_identities, &relative)
            .with_context(|| {
                format!(
                    "archive payload has an unexpected directory {}",
                    relative.display()
                )
            })?;
        apply_frozen_or_current_mode(
            &payload.join(&relative),
            &logical_source.join(&relative),
            identity.unix_mode,
            true,
        )?;
    }
    let (root_fallback, root_mode) = if expected.root_identity.source_is_file {
        (library_root, None)
    } else {
        (logical_source, expected.root_identity.unix_mode)
    };
    apply_frozen_or_current_mode(payload, root_fallback, root_mode, true)
}

#[cfg(unix)]
fn set_private_workspace_root_permissions(payload: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    validate_archive_directory_root(payload, "private hardlink workspace payload")?;
    fs::set_permissions(payload, fs::Permissions::from_mode(0o700))?;
    File::open(payload)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_workspace_root_permissions(payload: &Path) -> Result<()> {
    validate_archive_directory_root(payload, "private hardlink workspace payload")
}

#[cfg(unix)]
fn apply_frozen_or_current_mode(
    destination: &Path,
    source_fallback: &Path,
    frozen_mode: Option<u32>,
    directory: bool,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let source_mode = match frozen_mode {
        Some(mode) => mode,
        None => fs::symlink_metadata(source_fallback)
            .or_else(|_| fs::symlink_metadata(destination))?
            .mode(),
    };
    let mode = sanitized_publish_mode(source_mode, directory);
    let handle = File::open(destination)?;
    let current_mode = fs::symlink_metadata(destination)?.mode() & 0o7777;
    if current_mode != mode {
        fs::set_permissions(destination, fs::Permissions::from_mode(mode)).with_context(|| {
            format!(
                "apply final sanitized archive mode {:o} to {}",
                mode,
                destination.display()
            )
        })?;
    }
    handle.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn apply_frozen_or_current_mode(
    destination: &Path,
    source_fallback: &Path,
    _frozen_mode: Option<u32>,
    _directory: bool,
) -> Result<()> {
    let permissions = fs::symlink_metadata(source_fallback)
        .or_else(|_| fs::symlink_metadata(destination))?
        .permissions();
    fs::set_permissions(destination, permissions)?;
    File::open(destination)?.sync_all()?;
    Ok(())
}

fn copy_tree_contents(source: &Path, destination: &Path) -> Result<()> {
    copy_tree_contents_with_progress(source, destination, &mut |_, _| {})
}

fn copy_tree_contents_with_progress<F>(
    source: &Path,
    destination: &Path,
    progress: &mut F,
) -> Result<()>
where
    F: FnMut(&Path, u64),
{
    validate_archive_directory_root(source, "local archive source directory")?;
    validate_archive_directory_root(destination, "local archive staging directory")?;
    let source_metadata = fs::symlink_metadata(source)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            fs::create_dir(&to)?;
            copy_tree_contents_with_progress(&from, &to, progress)?;
        } else if file_type.is_file() {
            copy_file(&from, &to)?;
            progress(&from, entry.metadata()?.len());
        } else {
            bail!("local archive source contains a symlink or unsupported special file");
        }
    }
    apply_temporary_directory_permissions(destination, &source_metadata)?;
    Ok(())
}

fn copy_file(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "copy source is a symlink or special file: {}",
            source.display()
        );
    }
    let mut input = File::open(source)?;
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(destination)?;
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
    apply_sanitized_permissions(destination, &metadata, false)?;
    output.sync_all()?;
    Ok(())
}

fn apply_temporary_directory_permissions(
    destination: &Path,
    source_metadata: &fs::Metadata,
) -> Result<()> {
    apply_sanitized_permissions(destination, source_metadata, true)
}

#[cfg(unix)]
fn apply_sanitized_permissions(
    destination: &Path,
    source_metadata: &fs::Metadata,
    temporary_owner_access: bool,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mut mode = sanitized_publish_mode(source_metadata.mode(), source_metadata.is_dir());
    if temporary_owner_access {
        mode |= 0o700;
    }
    let current_mode = fs::symlink_metadata(destination)?.mode() & 0o7777;
    if current_mode == mode {
        return Ok(());
    }
    fs::set_permissions(destination, fs::Permissions::from_mode(mode)).with_context(|| {
        format!(
            "apply sanitized archive permissions {:o} to {}",
            mode,
            destination.display()
        )
    })
}

#[cfg(not(unix))]
fn apply_sanitized_permissions(
    destination: &Path,
    source_metadata: &fs::Metadata,
    _temporary_owner_access: bool,
) -> Result<()> {
    fs::set_permissions(destination, source_metadata.permissions())
        .with_context(|| format!("copy archive permissions to {}", destination.display()))
}

fn sync_tree(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!(
            "cannot sync a symlink or special archive path: {}",
            path.display()
        );
    }
    if metadata.is_file() {
        File::open(path)?.sync_all()?;
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            sync_tree(&path)?;
        } else if file_type.is_file() {
            File::open(&path)?.sync_all()?;
        } else {
            bail!("archive tree contains a symlink or unsupported special file");
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

fn sync_directory_tree(path: &Path) -> Result<()> {
    validate_archive_directory_root(path, "archive workspace directory sync root")?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            sync_directory_tree(&child)?;
        } else if !file_type.is_file() {
            bail!("archive tree contains a symlink or unsupported special file");
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

fn tree_layout(path: &Path) -> Result<FileLayout> {
    tree_layout_filtered(path, false)
}

fn tree_layout_filtered(path: &Path, ignore_root_marker: bool) -> Result<FileLayout> {
    Ok(tree_layout_and_directories_filtered(path, ignore_root_marker)?.0)
}

fn tree_layout_and_directories_filtered(
    path: &Path,
    ignore_root_marker: bool,
) -> Result<(FileLayout, DirectoryLayout)> {
    let root_metadata = fs::symlink_metadata(path)?;
    if root_metadata.file_type().is_symlink()
        || (!root_metadata.is_file() && !root_metadata.is_dir())
    {
        bail!("archive root is a symlink or unsupported special file");
    }
    if root_metadata.is_file() {
        let name = path.file_name().context("archive file has no name")?;
        return Ok((vec![(PathBuf::from(name), root_metadata.len())], Vec::new()));
    }
    #[cfg(unix)]
    let root_device = {
        use std::os::unix::fs::MetadataExt;
        root_metadata.dev()
    };
    let mut layout = Vec::new();
    let mut directories = Vec::new();
    let mut stack = vec![(path.to_path_buf(), PathBuf::new())];
    while let Some((directory, relative)) = stack.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if entry.metadata()?.dev() != root_device {
                    bail!(
                        "archive source contains a nested mount or cross-device entry: {}",
                        entry.path().display()
                    );
                }
            }
            let child_relative = relative.join(entry.file_name());
            if ignore_root_marker
                && relative.as_os_str().is_empty()
                && entry.file_name() == LOCAL_MARKER_NAME
            {
                if !file_type.is_file() {
                    bail!("local archive marker is a symlink or special file");
                }
                continue;
            }
            if file_type.is_dir() {
                directories.push(child_relative.clone());
                stack.push((entry.path(), child_relative));
            } else if file_type.is_file() {
                layout.push((child_relative, entry.metadata()?.len()));
            } else {
                bail!("archive tree contains an unsupported special file");
            }
        }
    }
    layout.sort_by(|left, right| left.0.cmp(&right.0));
    directories.sort();
    Ok((layout, directories))
}

fn sync_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!("refusing to remove a symlink or special archive path");
    }
    if metadata.is_dir() {
        let _ = tree_layout(path)?;
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn cleanup_workspace_job(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
    cleanup: &SourceCleanupManifest,
    paths: &LocalJobPaths,
) -> Result<()> {
    if !path_entry_exists(&paths.workspace_job)? {
        return Ok(());
    }
    validate_direct_child(
        &paths.workspace_root,
        &paths.workspace_job,
        "archive workspace job cleanup",
    )?;
    validate_archive_directory_root(&paths.workspace_job, "archive workspace job cleanup")?;
    if path_entry_exists(&paths.staging)? || path_entry_exists(&paths.claim)? {
        bail!("archive workspace still contains an active payload or claim");
    }
    remove_matching_cow_marker(job, snapshot, cleanup, &paths.workspace_job)?;
    if fs::read_dir(&paths.workspace_job)?.next().is_some() {
        bail!("archive workspace job contains an unexpected entry; refusing cleanup");
    }
    fs::remove_dir(&paths.workspace_job)?;
    sync_parent(&paths.workspace_job)
}

#[cfg(target_os = "linux")]
fn rename_no_replace(source: &Path, destination: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_os_str().as_bytes())
        .context("local archive staging path contains a NUL byte")?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .context("local archive destination path contains a NUL byte")?;
    // SAFETY: both pointers come from live CStrings and remain valid for the duration of the
    // syscall. AT_FDCWD makes both paths absolute/process-relative exactly as supplied. Calling
    // the kernel directly keeps release binaries compatible with glibc versions that predate the
    // renameat2 wrapper while preserving the same RENAME_NOREPLACE semantics.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()).context(
            "atomic no-replace publish failed; destination is preserved and workspace retained",
        )
    }
}

#[cfg(not(target_os = "linux"))]
fn rename_no_replace(_source: &Path, _destination: &Path) -> Result<()> {
    bail!("layout-v2 local archive publish requires Linux renameat2(RENAME_NOREPLACE)")
}

fn remove_empty_dirs(root: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!("archive cleanup tree contains a symlink or special file");
    }
    if !metadata.is_dir() {
        return Ok(false);
    }
    let mut empty = true;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if remove_empty_dirs(&path)? {
                fs::remove_dir(&path)?;
            } else {
                empty = false;
            }
        } else if file_type.is_file() {
            empty = false;
        } else {
            bail!("archive cleanup tree contains a symlink or special file");
        }
    }
    File::open(root)?.sync_all()?;
    Ok(empty)
}

#[cfg(unix)]
fn same_filesystem(source: &Path, destination_parent: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::symlink_metadata(source)?.dev() == fs::symlink_metadata(destination_parent)?.dev())
}

#[cfg(not(unix))]
fn same_filesystem(_source: &Path, _destination_parent: &Path) -> Result<bool> {
    Ok(false)
}
