async fn run_jobs(cfg: &Config, command: JobsCommand) -> Result<()> {
    if !cfg.runtime.state_db.is_file() {
        bail!(
            "state database does not exist: {}",
            cfg.runtime.state_db.display()
        );
    }
    if !matches!(
        &command,
        JobsCommand::List { .. } | JobsCommand::RebuildPlanned { .. }
    ) {
        cfg.require_mutation("CLI durable job mutation")?;
    }
    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    match command {
        JobsCommand::List { json } => {
            let hooks = state.unresolved_hook_events(1_000)?;
            let archives = state.pending_archive_jobs()?;
            let notifications = state.unresolved_notifications(1_000)?;
            let legacy_needs_attention =
                qb_manager::jobs::count_legacy_archive_journals(&cfg.runtime.job_dir)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "hooks": hooks,
                        "archives": archives,
                        "notifications": notifications,
                        "legacy_needs_attention": legacy_needs_attention
                    }))?
                );
            } else if hooks.is_empty()
                && archives.is_empty()
                && notifications.is_empty()
                && legacy_needs_attention == 0
            {
                print_cli_heading("DURABLE JOBS");
                print_cli_result(Tone::Success, "clear", "No pending or failed jobs");
            } else {
                print_cli_heading("DURABLE JOBS");
                let mut table = Table::new(["TYPE", "ID / HASH", "STATE", "ATTEMPTS", "DETAIL"]);
                if legacy_needs_attention > 0 {
                    table.push_row([
                        TableCell::new("legacy archive").tone(Tone::Archive),
                        TableCell::new(format!("{legacy_needs_attention} journal(s)"))
                            .tone(Tone::Muted),
                        TableCell::new("needs_attention").tone(Tone::Error),
                        TableCell::new("—").tone(Tone::Muted),
                        TableCell::new(cfg.runtime.job_dir.display().to_string()).tone(Tone::Muted),
                    ]);
                }
                for event in hooks {
                    table.push_row([
                        TableCell::new("hook").tone(Tone::Queue),
                        TableCell::new(format!(
                            "{} · {}",
                            event.id,
                            qb_manager::qb::short_hash(&event.hash)
                        ))
                        .tone(Tone::Muted),
                        TableCell::new(event.state.clone()).tone(tone_for_state(&event.state)),
                        TableCell::new(event.attempts.to_string()).align(Alignment::Right),
                        TableCell::new(cli_field(event.last_error.as_deref().unwrap_or(""))),
                    ]);
                }
                for job in archives {
                    let detail = job.last_error.as_deref().unwrap_or(&job.destination);
                    table.push_row([
                        TableCell::new("archive").tone(Tone::Archive),
                        TableCell::new(qb_manager::qb::short_hash(&job.hash)).tone(Tone::Muted),
                        TableCell::new(job.state.clone()).tone(tone_for_state(&job.state)),
                        TableCell::new(job.attempts.to_string()).align(Alignment::Right),
                        TableCell::new(cli_field(detail)),
                    ]);
                }
                for item in notifications {
                    let detail = item.last_error.as_deref().unwrap_or(&item.kind);
                    table.push_row([
                        TableCell::new("notification").tone(Tone::Transfer),
                        TableCell::new(item.id).tone(Tone::Muted),
                        TableCell::new(item.state.clone()).tone(tone_for_state(&item.state)),
                        TableCell::new(item.attempts.to_string()).align(Alignment::Right),
                        TableCell::new(cli_field(detail)),
                    ]);
                }
                print_cli_table(&table);
            }
        }
        JobsCommand::Retry { id } => {
            if state.requeue_hook_event(&id)? {
                print_cli_result(Tone::Queue, "requeued", format!("Hook event {id}"));
            } else if state.requeue_notification(&id)? {
                print_cli_result(
                    Tone::Queue,
                    "requeued",
                    format!("Telegram notification {id}"),
                );
            } else {
                bail!("unresolved hook or notification not found: {id}");
            }
        }
        JobsCommand::Cancel { hash } => {
            let Some(job) = state.archive_job(&hash)? else {
                bail!("archive job not found: {hash}");
            };
            if !state.cancel_archive_job(&hash)? {
                bail!(
                    "archive job {hash} in state {} cannot be cancelled safely",
                    job.state
                );
            }
            print_cli_heading("ARCHIVE RECOVERY CANCELLED");
            print_cli_result(
                Tone::Warning,
                "cancelled",
                format!("Automatic recovery for {hash}"),
            );
            print_cli_key_value("Source", job.source, Tone::Muted);
            print_cli_key_value("Workspace", job.staging, Tone::Archive);
            print_cli_key_value("Destination", job.destination, Tone::Muted);
            print_cli_result(
                Tone::Success,
                "safe",
                "No qBittorrent or filesystem data was changed",
            );
        }
        JobsCommand::RebuildPlanned {
            hashes,
            fingerprint,
            yes,
        } => {
            if !yes {
                bail!("planned fingerprint rebuild requires --yes");
            }
            if fingerprint != "sampled_sha256_100x1m_v1" {
                bail!(
                    "unsupported replacement fingerprint {fingerprint:?}; expected sampled_sha256_100x1m_v1"
                );
            }
            if cfg.archive.enabled {
                bail!("planned fingerprint rebuild requires archive.enabled=false");
            }
            let mut client = QbClient::new(cfg)?;
            let rebuilt = qb_manager::archive::rebuild_cancelled_planned_fingerprints(
                cfg,
                &state,
                &mut client,
                &hashes,
            )
            .await?;
            print_cli_heading("ARCHIVE FINGERPRINT JOBS REBUILT");
            for item in rebuilt {
                print_cli_result(
                    Tone::Success,
                    "rebuilt",
                    format!(
                        "{} · {} -> {} · {} bytes planned",
                        qb_manager::qb::short_hash(&item.hash),
                        item.old_job_id,
                        item.new_job_id,
                        item.planned_fingerprint_bytes
                    ),
                );
            }
            print_cli_result(
                Tone::Warning,
                "sealed",
                "Keep archive.enabled=false until the rebuilt snapshots are audited",
            );
        }
    }
    Ok(())
}

async fn run_lib(config_path: &Path, cfg: &Config, command: LibCommand) -> Result<()> {
    if matches!(&command, LibCommand::Migrate { .. }) {
        let LibCommand::Migrate { dry_run } = command else {
            unreachable!();
        };
        return migrate_library_config(config_path, cfg, dry_run);
    }
    if let LibCommand::MigrateCatalog {
        dry_run,
        workspaces,
        remote_workspaces,
        disable_archive,
    } = &command
    {
        return migrate_library_catalog_v2(
            cfg,
            *dry_run,
            workspaces,
            remote_workspaces,
            disable_archive,
        );
    }
    if !cfg.uses_library_catalog() {
        bail!(
            "media-library changes require config_version 2; run `qb lib migrate --dry-run` first"
        );
    }

    let store = CatalogStore::new(&cfg.libraries.catalog_file);
    match command {
        LibCommand::List { json } => {
            let catalog = store.load(&cfg.paths.download_dir)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&catalog)?);
            } else {
                print_cli_heading("MEDIA LIBRARIES");
                print_cli_key_value(
                    "Default archive library",
                    &catalog.active_library,
                    Tone::Success,
                );
                print_cli_key_value("Catalog revision", catalog.revision, Tone::Muted);
                print_cli_key_value("Assignment epoch", catalog.assignment_epoch, Tone::Muted);
                println!();
                let mut table = Table::new(["DEFAULT", "ID", "KIND", "NAME", "FLAGS", "PATH"]);
                for library in &catalog.libraries {
                    let active = library.id == catalog.active_library;
                    let flags = match (library.enabled, library.archive_enabled) {
                        (true, true) => "enabled · archive",
                        (true, false) => "enabled · browse only",
                        (false, _) => "disabled",
                    };
                    table.push_row([
                        TableCell::new(if active { "DEFAULT" } else { "—" }).tone(if active {
                            Tone::Success
                        } else {
                            Tone::Muted
                        }),
                        TableCell::new(library.id.clone()).tone(Tone::Primary),
                        TableCell::new(library_kind_name(library.kind())).tone(Tone::Archive),
                        TableCell::new(library.name.clone()),
                        TableCell::new(flags).tone(if library.enabled {
                            if library.archive_enabled {
                                Tone::Success
                            } else {
                                Tone::Warning
                            }
                        } else {
                            Tone::Muted
                        }),
                        TableCell::new(library.root().display().to_string()).tone(Tone::Muted),
                    ]);
                }
                print_cli_table(&table);
            }
        }
        LibCommand::Show { id, json } => {
            let catalog = store.load(&cfg.paths.download_dir)?;
            let library = catalog
                .find(&id)
                .with_context(|| format!("library not found: {id}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(library)?);
            } else {
                print_cli_heading("MEDIA LIBRARY");
                print_cli_key_value("ID", &library.id, Tone::Primary);
                print_cli_key_value("Name", &library.name, Tone::Plain);
                print_cli_key_value("Kind", library_kind_name(library.kind()), Tone::Archive);
                print_cli_key_value("Media path", library.root().display(), Tone::Muted);
                if !library.workspace_root().as_os_str().is_empty() {
                    print_cli_key_value(
                        "Archive workspace",
                        library.workspace_root().display(),
                        Tone::Archive,
                    );
                }
                print_cli_key_value(
                    "Enabled",
                    library.enabled,
                    if library.enabled {
                        Tone::Success
                    } else {
                        Tone::Muted
                    },
                );
                print_cli_key_value(
                    "Archive writes",
                    library.archive_enabled,
                    if library.archive_enabled {
                        Tone::Success
                    } else {
                        Tone::Warning
                    },
                );
                print_cli_key_value(
                    "Default archive library",
                    library.id == catalog.active_library,
                    if library.id == catalog.active_library {
                        Tone::Success
                    } else {
                        Tone::Muted
                    },
                );
                print_cli_key_value(
                    "Index interval",
                    format!("{}s", library.index_interval_secs),
                    Tone::Muted,
                );
                if let LibraryBackend::RcloneMount {
                    remote_root,
                    remote_workspace_root,
                    rclone_config,
                    rclone_binary,
                    transfers,
                    checkers,
                    multi_thread_streams,
                    ..
                } = &library.backend
                {
                    print_cli_key_value("Remote", remote_root, Tone::Transfer);
                    if !remote_workspace_root.is_empty() {
                        print_cli_key_value(
                            "Remote workspace",
                            remote_workspace_root,
                            Tone::Archive,
                        );
                    }
                    print_cli_key_value("rclone config", rclone_config.display(), Tone::Muted);
                    print_cli_key_value("rclone binary", rclone_binary.display(), Tone::Muted);
                    print_cli_key_value("Transfers", transfers, Tone::Transfer);
                    print_cli_key_value("Checkers", checkers, Tone::Transfer);
                    print_cli_key_value("Parallel streams", multi_thread_streams, Tone::Transfer);
                }
            }
        }
        LibCommand::Add { command } => {
            let (library, use_now) = match command {
                LibAddCommand::Local {
                    id,
                    path,
                    workspace,
                    name,
                    use_now,
                } => (
                    Library {
                        name: name.unwrap_or_else(|| id.clone()),
                        id,
                        enabled: true,
                        archive_enabled: true,
                        index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                        backend: LibraryBackend::Local {
                            root: path,
                            workspace_root: workspace,
                        },
                    },
                    use_now,
                ),
                LibAddCommand::Rclone {
                    id,
                    mount,
                    remote,
                    workspace,
                    remote_workspace,
                    rclone_config,
                    binary,
                    name,
                    use_now,
                } => (
                    Library {
                        name: name.unwrap_or_else(|| id.clone()),
                        id,
                        enabled: true,
                        archive_enabled: true,
                        index_interval_secs: DEFAULT_RCLONE_INDEX_INTERVAL_SECS,
                        backend: LibraryBackend::RcloneMount {
                            mount_path: mount,
                            remote_root: remote,
                            workspace_root: workspace,
                            remote_workspace_root: remote_workspace.unwrap_or_default(),
                            rclone_config,
                            rclone_binary: binary,
                            transfers: DEFAULT_RCLONE_TRANSFERS,
                            checkers: DEFAULT_RCLONE_CHECKERS,
                            multi_thread_streams: DEFAULT_RCLONE_MULTI_THREAD_STREAMS,
                        },
                    },
                    use_now,
                ),
            };
            let id = library.id.clone();
            let catalog = if store.path().exists() {
                let update_id = id.clone();
                store.update(&cfg.paths.download_dir, move |catalog| {
                    if catalog.find(&update_id).is_some() {
                        bail!("library already exists: {update_id}");
                    }
                    catalog.libraries.push(library);
                    if use_now {
                        catalog.active_library = update_id.clone();
                    }
                    Ok(())
                })?
            } else {
                let catalog = LibraryCatalog {
                    catalog_version: CATALOG_VERSION,
                    revision: 1,
                    assignment_epoch: 0,
                    active_library: id.clone(),
                    libraries: vec![library],
                };
                store.create(&catalog, &cfg.paths.download_dir)?
            };
            print_cli_result(Tone::Success, "added", format!("Media library {id}"));
            print_cli_key_value(
                "Default archive library",
                catalog.active_library,
                Tone::Success,
            );
            print_cli_key_value("Revision", catalog.revision, Tone::Muted);
        }
        LibCommand::Edit {
            id,
            name,
            path,
            workspace,
            remote,
            remote_workspace,
            rclone_config,
            binary,
            transfers,
            checkers,
            multi_thread_streams,
            index_interval_secs,
            archive_enabled,
        } => {
            let guard = if path.is_some()
                || workspace.is_some()
                || remote.is_some()
                || remote_workspace.is_some()
                || rclone_config.is_some()
            {
                LibraryMutationGuard::NoUnfinishedJobs
            } else {
                LibraryMutationGuard::None
            };
            let catalog = guarded_library_update(cfg, &store, &id, guard, |catalog| {
                let library = catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == id)
                    .with_context(|| format!("library not found: {id}"))?;
                if let Some(name) = &name {
                    library.name = name.clone();
                }
                if let Some(interval) = index_interval_secs {
                    library.index_interval_secs = interval;
                }
                if let Some(value) = archive_enabled {
                    library.archive_enabled = value;
                }
                match &mut library.backend {
                    LibraryBackend::Local {
                        root,
                        workspace_root,
                    } => {
                        if remote.is_some()
                            || remote_workspace.is_some()
                            || rclone_config.is_some()
                            || binary.is_some()
                            || transfers.is_some()
                            || checkers.is_some()
                            || multi_thread_streams.is_some()
                        {
                            bail!("rclone options apply only to rclone libraries");
                        }
                        if let Some(path) = &path {
                            *root = path.clone();
                        }
                        if let Some(workspace) = &workspace {
                            *workspace_root = workspace.clone();
                        }
                    }
                    LibraryBackend::RcloneMount {
                        mount_path,
                        remote_root,
                        workspace_root,
                        remote_workspace_root,
                        rclone_config: config,
                        rclone_binary,
                        transfers: current_transfers,
                        checkers: current_checkers,
                        multi_thread_streams: current_streams,
                    } => {
                        if let Some(path) = &path {
                            *mount_path = path.clone();
                        }
                        if let Some(remote) = &remote {
                            *remote_root = remote.clone();
                        }
                        if let Some(workspace) = &workspace {
                            *workspace_root = workspace.clone();
                        }
                        if let Some(remote_workspace) = &remote_workspace {
                            *remote_workspace_root = remote_workspace.clone();
                        }
                        if let Some(value) = &rclone_config {
                            *config = value.clone();
                        }
                        if let Some(value) = &binary {
                            *rclone_binary = value.clone();
                        }
                        if let Some(value) = transfers {
                            *current_transfers = value;
                        }
                        if let Some(value) = checkers {
                            *current_checkers = value;
                        }
                        if let Some(value) = multi_thread_streams {
                            *current_streams = value;
                        }
                    }
                }
                Ok(())
            })?;
            print_cli_result(
                Tone::Success,
                "updated",
                format!("Media library {id}  ·  revision {}", catalog.revision),
            );
        }
        LibCommand::Enable { id } => {
            let catalog = store.update(&cfg.paths.download_dir, |catalog| {
                let library = catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == id)
                    .with_context(|| format!("library not found: {id}"))?;
                library.enabled = true;
                Ok(())
            })?;
            print_cli_result(
                Tone::Success,
                "enabled",
                format!("Media library {id}  ·  revision {}", catalog.revision),
            );
        }
        LibCommand::Disable { id } => {
            let catalog = guarded_library_update(
                cfg,
                &store,
                &id,
                LibraryMutationGuard::Unreferenced,
                |catalog| {
                    if catalog.active_library == id {
                        bail!(
                            "default archive library cannot be disabled; select another default first"
                        );
                    }
                    let library = catalog
                        .libraries
                        .iter_mut()
                        .find(|library| library.id == id)
                        .with_context(|| format!("library not found: {id}"))?;
                    library.enabled = false;
                    Ok(())
                },
            )?;
            print_cli_result(
                Tone::Warning,
                "disabled",
                format!("Media library {id}  ·  revision {}", catalog.revision),
            );
        }
        LibCommand::Delete { id } => {
            let catalog = guarded_library_update(
                cfg,
                &store,
                &id,
                LibraryMutationGuard::Unreferenced,
                |catalog| {
                    if catalog.active_library == id {
                        bail!(
                            "default archive library cannot be deleted; select another default first"
                        );
                    }
                    let old_len = catalog.libraries.len();
                    catalog.libraries.retain(|library| library.id != id);
                    if catalog.libraries.len() == old_len {
                        bail!("library not found: {id}");
                    }
                    Ok(())
                },
            )?;
            if let Some(state) = open_state_if_initialized(cfg)? {
                state.remove_library_cached_state(&id)?;
            }
            print_cli_result(
                Tone::Warning,
                "removed",
                format!("Catalog entry {id}  ·  revision {}", catalog.revision),
            );
            print_cli_result(Tone::Success, "safe", "Media files were not changed");
        }
        LibCommand::Use { id, all } => {
            let catalog = store.update(&cfg.paths.download_dir, |catalog| {
                let library = catalog
                    .find(&id)
                    .with_context(|| format!("library not found: {id}"))?;
                if !library.enabled || !library.archive_enabled {
                    bail!("library {id} is not enabled for archives");
                }
                catalog.active_library = id.clone();
                if all {
                    catalog.assignment_epoch = catalog
                        .assignment_epoch
                        .checked_add(1)
                        .context("assignment epoch overflow")?;
                }
                Ok(())
            })?;
            if all {
                if let Some(state) = open_state_if_initialized(cfg)? {
                    state.prune_torrent_library_assignments_before(catalog.assignment_epoch)?;
                }
            }
            print_cli_heading("DEFAULT ARCHIVE LIBRARY UPDATED");
            print_cli_key_value("Default archive library", &id, Tone::Success);
            print_cli_key_value("Revision", catalog.revision, Tone::Muted);
            print_cli_key_value("Assignment epoch", catalog.assignment_epoch, Tone::Muted);
            if all {
                print_cli_result(
                    Tone::Warning,
                    "reset",
                    "Existing per-torrent assignments were invalidated",
                );
            } else {
                print_cli_result(
                    Tone::Success,
                    "preserved",
                    "Existing per-torrent assignments were preserved",
                );
            }
            print_cli_result(
                Tone::Success,
                "safe",
                "Current download and seeding paths were not moved",
            );
        }
        LibCommand::Assign { id, torrents } => {
            assign_torrents(cfg, &store, &id, &torrents).await?;
        }
        LibCommand::Unassign { torrents } => {
            unassign_torrents(cfg, &torrents).await?;
        }
        LibCommand::Assignments { json } => list_assignments(cfg, json)?,
        LibCommand::Check {
            id,
            write_test,
            json,
        } => check_libraries(cfg, &store, id.as_deref(), write_test, json)?,
        LibCommand::Refresh { id } => refresh_library_indexes(cfg, &store, id.as_deref())?,
        LibCommand::Migrate { .. } | LibCommand::MigrateCatalog { .. } => {
            unreachable!("handled before catalog check")
        }
    }
    Ok(())
}

fn migrate_library_config(config_path: &Path, cfg: &Config, dry_run: bool) -> Result<()> {
    if cfg.config_version != 1 {
        bail!(
            "configuration is already version {}; migration expects version 1",
            cfg.config_version
        );
    }
    let catalog = LibraryCatalog::legacy_local(
        "local-main",
        "Local media library",
        cfg.paths.dest_dir.clone(),
    );
    catalog.validate(&cfg.paths.download_dir)?;
    let catalog_path = &cfg.libraries.catalog_file;

    let raw = std::fs::read_to_string(config_path)
        .with_context(|| format!("read config {}", config_path.display()))?;
    let mut value: serde_yaml::Value =
        serde_yaml::from_str(&raw).context("parse raw v1 configuration for migration")?;
    let root = value
        .as_mapping_mut()
        .context("configuration root must be a YAML mapping")?;
    root.insert(
        serde_yaml::Value::String("config_version".to_string()),
        serde_yaml::Value::Number(2_u64.into()),
    );
    let paths_key = serde_yaml::Value::String("paths".to_string());
    let paths = root
        .get_mut(&paths_key)
        .and_then(serde_yaml::Value::as_mapping_mut)
        .context("paths must be a YAML mapping")?;
    paths.remove(serde_yaml::Value::String("dest_dir".to_string()));
    let mut libraries = serde_yaml::Mapping::new();
    libraries.insert(
        serde_yaml::Value::String("catalog_file".to_string()),
        serde_yaml::Value::String(catalog_path.display().to_string()),
    );
    root.insert(
        serde_yaml::Value::String("libraries".to_string()),
        serde_yaml::Value::Mapping(libraries),
    );
    if dry_run {
        println!("config\t{}\tversion 1 -> 2", config_path.display());
        println!("catalog\t{}", catalog_path.display());
        println!("config_body\tomitted (may contain credentials)");
        println!("--- libraries.yaml");
        print!("{}", serde_yaml::to_string(&catalog)?);
        println!("side_effects\tnone");
        return Ok(());
    }

    let migrated = serde_yaml::to_string(&value).context("serialize v2 configuration")?;

    let store = CatalogStore::new(catalog_path);
    if catalog_path.exists() {
        let existing = store.load(&cfg.paths.download_dir)?;
        if existing != catalog {
            bail!(
                "library catalog {} already exists with different content",
                catalog_path.display()
            );
        }
    } else {
        store.create(&catalog, &cfg.paths.download_dir)?;
    }

    let mut backup_os = config_path.as_os_str().to_os_string();
    backup_os.push(".v1.bak");
    let backup = PathBuf::from(backup_os);
    if !backup.exists() {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&backup)
            .with_context(|| format!("create migration backup {}", backup.display()))?;
        std::io::Write::write_all(&mut file, raw.as_bytes())?;
        file.sync_all()?;
    }
    write_config_atomic(config_path, migrated.as_bytes())?;
    println!("created catalog\t{}", catalog_path.display());
    println!("backed up v1 config\t{}", backup.display());
    println!("migrated config\t{}", config_path.display());
    println!("default archive library\tlocal-main");
    Ok(())
}

fn migrate_library_catalog_v2(
    cfg: &Config,
    dry_run: bool,
    workspace_values: &[String],
    remote_workspace_values: &[String],
    disable_archive: &[String],
) -> Result<()> {
    use std::collections::HashSet;

    if !cfg.uses_library_catalog() {
        bail!("catalog migration requires config_version 2");
    }
    let workspaces = parse_library_mappings(workspace_values, "workspace")?;
    let remote_workspaces = parse_library_mappings(remote_workspace_values, "remote-workspace")?;
    let disabled = disable_archive.iter().cloned().collect::<HashSet<_>>();
    if disabled.len() != disable_archive.len() {
        bail!("duplicate --disable-archive library ID");
    }
    if dry_run {
        let raw = read_catalog_migration_source(&cfg.libraries.catalog_file)?;
        let catalog =
            build_migrated_catalog_v2(cfg, &raw, &workspaces, &remote_workspaces, &disabled)?;
        require_catalog_migration_quiescent(cfg)?;
        let encoded = serde_yaml::to_string(&catalog).context("serialize catalog v2")?;
        println!(
            "catalog\t{}\tversion 1 -> 2",
            cfg.libraries.catalog_file.display()
        );
        print!("{encoded}");
        println!("side_effects\tnone");
        return Ok(());
    }

    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let store = CatalogStore::new(&cfg.libraries.catalog_file);
    let backup = store.with_exclusive_lock(|catalog_path| {
        // Re-read only after both the daemon instance lock and catalog writer lock are held. This
        // prevents a concurrent `qb lib edit/use` from being overwritten by a stale v1 snapshot.
        let raw = read_catalog_migration_source(catalog_path)?;
        let catalog =
            build_migrated_catalog_v2(cfg, &raw, &workspaces, &remote_workspaces, &disabled)?;
        require_catalog_migration_quiescent(cfg)?;
        let encoded = serde_yaml::to_string(&catalog).context("serialize catalog v2")?;
        let mut backup_os = catalog_path.as_os_str().to_os_string();
        backup_os.push(".v1.bak");
        let backup = PathBuf::from(backup_os);
        if backup.exists() {
            bail!(
                "catalog migration backup already exists: {}",
                backup.display()
            );
        }
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut backup_file = options
            .open(&backup)
            .with_context(|| format!("create catalog backup {}", backup.display()))?;
        std::io::Write::write_all(&mut backup_file, raw.as_bytes())?;
        backup_file.sync_all()?;
        std::fs::File::open(catalog_path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()?;
        write_config_atomic(catalog_path, encoded.as_bytes())?;
        Ok(backup)
    })?;
    println!("backed up catalog\t{}", backup.display());
    println!("migrated catalog\t{}", cfg.libraries.catalog_file.display());
    Ok(())
}

fn read_catalog_migration_source(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .with_context(|| format!("read library catalog {}", path.display()))
}

fn build_migrated_catalog_v2(
    cfg: &Config,
    raw: &str,
    workspaces: &HashMap<String, String>,
    remote_workspaces: &HashMap<String, String>,
    disabled: &std::collections::HashSet<String>,
) -> Result<LibraryCatalog> {
    let mut catalog: LibraryCatalog =
        serde_yaml::from_str(raw).context("parse catalog v1 for migration")?;
    if catalog.catalog_version != 1 {
        bail!(
            "catalog is version {}; migration expects version 1",
            catalog.catalog_version
        );
    }
    for id in disabled {
        let library = catalog
            .libraries
            .iter_mut()
            .find(|library| &library.id == id)
            .with_context(|| format!("--disable-archive references unknown library {id}"))?;
        if catalog.active_library == *id {
            bail!("default archive library {id} cannot be archive-disabled during migration");
        }
        library.archive_enabled = false;
    }
    for library in &mut catalog.libraries {
        let workspace = workspaces
            .get(&library.id)
            .map(PathBuf::from)
            .unwrap_or_default();
        match &mut library.backend {
            LibraryBackend::Local { workspace_root, .. } => {
                if library.archive_enabled && workspace.as_os_str().is_empty() {
                    bail!(
                        "archive-enabled library {} requires --workspace",
                        library.id
                    );
                }
                *workspace_root = workspace;
            }
            LibraryBackend::RcloneMount {
                workspace_root,
                remote_workspace_root,
                ..
            } => {
                let remote = remote_workspaces
                    .get(&library.id)
                    .cloned()
                    .unwrap_or_default();
                if library.archive_enabled && workspace.as_os_str().is_empty() {
                    bail!(
                        "archive-enabled rclone library {} requires --workspace",
                        library.id
                    );
                }
                *workspace_root = workspace;
                *remote_workspace_root = remote;
            }
        }
    }
    for id in workspaces.keys().chain(remote_workspaces.keys()) {
        if catalog.find(id).is_none() {
            bail!("workspace mapping references unknown library {id}");
        }
    }
    catalog.catalog_version = CATALOG_VERSION;
    catalog.revision = catalog
        .revision
        .checked_add(1)
        .context("catalog revision overflow during migration")?;
    catalog.validate(&cfg.paths.download_dir)?;
    Ok(catalog)
}

fn require_catalog_migration_quiescent(cfg: &Config) -> Result<()> {
    if cfg.runtime.state_db.is_file() {
        let state = qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db)?;
        let (hooks, archives, _) = state.counts()?;
        let executing = state.executing_action_count()?;
        if hooks != 0 || archives != 0 || executing != 0 {
            bail!(
                "catalog migration requires quiescent state (hooks={hooks}, archives={archives}, executing={executing})"
            );
        }
    }
    if qb_manager::jobs::count_legacy_archive_journals(&cfg.runtime.job_dir)? != 0 {
        bail!("catalog migration requires all legacy archive journals to be reviewed first");
    }
    Ok(())
}

fn parse_library_mappings(
    values: &[String],
    label: &str,
) -> Result<std::collections::HashMap<String, String>> {
    let mut mappings = std::collections::HashMap::new();
    for value in values {
        let (id, path) = value
            .split_once('=')
            .with_context(|| format!("--{label} must use ID=VALUE syntax"))?;
        if id.is_empty() || path.is_empty() {
            bail!("--{label} must use non-empty ID=VALUE syntax");
        }
        if mappings.insert(id.to_string(), path.to_string()).is_some() {
            bail!("duplicate --{label} mapping for {id}");
        }
    }
    Ok(mappings)
}

fn write_config_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.yaml"),
        uuid::Uuid::new_v4().simple()
    ));
    let prior = std::fs::metadata(path).ok();
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = prior
                .as_ref()
                .map(|metadata| metadata.permissions().mode() & 0o777)
                .unwrap_or(0o600);
            options.mode(mode);
        }
        let mut file = options
            .open(&temp)
            .with_context(|| format!("create temporary config {}", temp.display()))?;
        #[cfg(unix)]
        if let Some(metadata) = &prior {
            use std::os::unix::fs::MetadataExt;
            match std::os::unix::fs::chown(&temp, Some(metadata.uid()), Some(metadata.gid())) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(error) => return Err(error).context("preserve config ownership"),
            }
        }
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
            .with_context(|| format!("atomically replace config {}", path.display()))?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn open_state_if_initialized(cfg: &Config) -> Result<Option<qb_manager::state::StateStore>> {
    if cfg.runtime.state_db.is_file() {
        Ok(Some(qb_manager::state::StateStore::open(
            &cfg.runtime.state_db,
        )?))
    } else {
        Ok(None)
    }
}

fn guarded_library_update<F>(
    cfg: &Config,
    store: &CatalogStore,
    library_id: &str,
    guard: LibraryMutationGuard,
    update: F,
) -> Result<LibraryCatalog>
where
    F: FnOnce(&mut LibraryCatalog) -> Result<()>,
{
    // Opening/migrating SQLite happens before the catalog lock. All operations that hold both
    // resources then follow the same order as assignment and detach: catalog -> SQLite.
    let state = if guard == LibraryMutationGuard::None {
        None
    } else {
        open_state_if_initialized(cfg)?
    };
    store.update(&cfg.paths.download_dir, |catalog| {
        match guard {
            LibraryMutationGuard::None => {}
            LibraryMutationGuard::NoUnfinishedJobs => {
                if library_has_unfinished_jobs(state.as_ref(), library_id)? {
                    bail!(
                        "library {library_id} has unfinished archive jobs; its target cannot be changed"
                    );
                }
            }
            LibraryMutationGuard::Unreferenced => {
                ensure_library_unreferenced(catalog, state.as_ref(), library_id)?;
            }
        }
        update(catalog)
    })
}

fn library_has_unfinished_jobs(
    state: Option<&qb_manager::state::StateStore>,
    library_id: &str,
) -> Result<bool> {
    let Some(state) = state else {
        return Ok(false);
    };
    Ok(state
        .pending_archive_jobs()?
        .iter()
        .any(|job| job.library_id == library_id))
}

fn ensure_library_unreferenced(
    catalog: &LibraryCatalog,
    state: Option<&qb_manager::state::StateStore>,
    library_id: &str,
) -> Result<()> {
    let Some(state) = state else {
        return Ok(());
    };
    if state
        .pending_archive_jobs()?
        .iter()
        .any(|job| job.library_id == library_id)
    {
        bail!("library {library_id} has unfinished archive jobs");
    }
    if state
        .list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)?
        .iter()
        .any(|assignment| assignment.library_id == library_id)
    {
        bail!("library {library_id} is referenced by per-torrent assignments");
    }
    Ok(())
}

fn resolve_live_torrent_selectors<'a>(
    torrents: &'a [qb_manager::qb::Torrent],
    selectors: &[String],
) -> Result<Vec<&'a qb_manager::qb::Torrent>> {
    let mut resolved = Vec::with_capacity(selectors.len());
    let mut seen = std::collections::HashSet::new();
    for selector in selectors {
        let selector = selector.trim().to_ascii_lowercase();
        if selector.is_empty() {
            bail!("torrent selector cannot be empty");
        }
        let mut matches = torrents.iter().filter(|torrent| {
            let hash = torrent.hash.to_ascii_lowercase();
            hash == selector || hash.starts_with(&selector)
        });
        let first = matches.next();
        let second = matches.next();
        let torrent = match (first, second) {
            (Some(torrent), None) => torrent,
            (None, _) => bail!("live torrent not found for selector {selector}"),
            (Some(_), Some(_)) => bail!("torrent selector is ambiguous: {selector}"),
        };
        if seen.insert(torrent.hash.to_ascii_lowercase()) {
            resolved.push(torrent);
        }
    }
    Ok(resolved)
}

async fn assign_torrents(
    cfg: &Config,
    store: &CatalogStore,
    library_id: &str,
    selectors: &[String],
) -> Result<()> {
    let torrents = daemon_torrents().await?;
    let selected = resolve_live_torrent_selectors(&torrents, selectors)?;
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    store.with_locked_catalog(&cfg.paths.download_dir, |catalog| {
        let library = catalog
            .find(library_id)
            .with_context(|| format!("library not found: {library_id}"))?;
        if !library.enabled || !library.archive_enabled {
            bail!("library {library_id} is not enabled for archives");
        }
        let assignments = selected
            .iter()
            .map(
                |torrent| qb_manager::state::TorrentLibraryAssignmentUpsert {
                    hash: torrent.hash.clone(),
                    library_id: library_id.to_string(),
                    assignment_epoch: catalog.assignment_epoch,
                    name_snapshot: Some(torrent.name.clone()),
                },
            )
            .collect::<Vec<_>>();
        state.set_torrent_library_assignments(&assignments)?;
        Ok(())
    })?;
    print_cli_heading("TORRENT ARCHIVE ROUTES");
    let mut table = Table::new(["RESULT", "HASH", "LIBRARY", "NAME"]);
    for torrent in selected {
        table.push_row([
            TableCell::new("ASSIGNED").tone(Tone::Success),
            TableCell::new(torrent.hash.clone()).tone(Tone::Muted),
            TableCell::new(library_id).tone(Tone::Archive),
            TableCell::new(cli_field(&torrent.name)),
        ]);
    }
    print_cli_table(&table);
    print_cli_result(
        Tone::Success,
        "safe",
        "Current download and seeding paths were not moved",
    );
    Ok(())
}

async fn unassign_torrents(cfg: &Config, selectors: &[String]) -> Result<()> {
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    let assignments = state.list_torrent_library_assignments()?;
    let live = daemon_torrents().await?;
    let mut candidate_hashes = live
        .iter()
        .map(|torrent| torrent.hash.to_ascii_lowercase())
        .collect::<Vec<_>>();
    candidate_hashes.extend(
        assignments
            .iter()
            .map(|assignment| assignment.hash.to_ascii_lowercase()),
    );
    candidate_hashes.sort();
    candidate_hashes.dedup();

    let mut resolved = Vec::new();
    for selector in selectors {
        let selector = selector.trim().to_ascii_lowercase();
        let matches = candidate_hashes
            .iter()
            .filter(|hash| **hash == selector || hash.starts_with(&selector))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [hash] => resolved.push((*hash).clone()),
            [] => bail!("torrent assignment not found for selector {selector}"),
            _ => bail!("torrent selector is ambiguous: {selector}"),
        }
    }
    resolved.sort();
    resolved.dedup();
    let removed = state.remove_torrent_library_assignments(&resolved)?;
    if removed != resolved.len() {
        bail!("one or more torrents have no assignment; no partial route change was committed");
    }
    print_cli_heading("TORRENT ARCHIVE ROUTES");
    let mut table = Table::new(["RESULT", "HASH", "ROUTE"]);
    for hash in resolved {
        table.push_row([
            TableCell::new("UNASSIGNED").tone(Tone::Warning),
            TableCell::new(hash).tone(Tone::Muted),
            TableCell::new("default library").tone(Tone::Success),
        ]);
    }
    print_cli_table(&table);
    print_cli_result(
        Tone::Success,
        "updated",
        "The current default archive library now applies",
    );
    Ok(())
}

fn list_assignments(cfg: &Config, json: bool) -> Result<()> {
    let catalog = load_library_catalog(cfg)?;
    let assignments = if let Some(state) = open_state_if_initialized(cfg)? {
        state.list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)?
    } else {
        Vec::new()
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&assignments)?);
    } else if assignments.is_empty() {
        print_cli_heading("TORRENT ARCHIVE ROUTES");
        print_cli_result(
            Tone::Success,
            "default",
            "No active per-torrent assignments",
        );
    } else {
        print_cli_heading("TORRENT ARCHIVE ROUTES");
        let mut table = Table::new(["HASH", "LIBRARY", "EPOCH", "NAME"]);
        for assignment in assignments {
            table.push_row([
                TableCell::new(assignment.hash).tone(Tone::Muted),
                TableCell::new(assignment.library_id).tone(Tone::Archive),
                TableCell::new(assignment.assignment_epoch.to_string()).align(Alignment::Right),
                TableCell::new(cli_field(assignment.name_snapshot.as_deref().unwrap_or(""))),
            ]);
        }
        print_cli_table(&table);
    }
    Ok(())
}

fn check_libraries(
    cfg: &Config,
    store: &CatalogStore,
    selected_id: Option<&str>,
    write_test: bool,
    json: bool,
) -> Result<()> {
    let catalog = store.load(&cfg.paths.download_dir)?;
    if let Some(id) = selected_id {
        catalog
            .find(id)
            .with_context(|| format!("library not found: {id}"))?;
    }
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    let mut rows = Vec::new();
    let mut failures = 0usize;
    for library in catalog
        .libraries
        .iter()
        .filter(|library| selected_id.is_none_or(|id| library.id == id))
    {
        let result = check_one_library(library, write_test);
        let (health, detail) = match &result {
            Ok(detail) => ("healthy", detail.clone()),
            Err(error) => {
                failures += 1;
                ("offline", format!("{error:#}"))
            }
        };
        state.set_library_health_status(&library.id, health, Some(&detail))?;
        rows.push(serde_json::json!({
            "id": library.id,
            "name": library.name,
            "kind": library_kind_name(library.kind()),
            "health": health,
            "detail": detail,
            "write_test": write_test
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": failures == 0,
                "libraries": rows
            }))?
        );
    } else {
        print_cli_heading("MEDIA LIBRARY HEALTH");
        let mut table = Table::new(["STATUS", "ID", "KIND", "DETAIL"]);
        for row in &rows {
            let healthy = row["health"] == "healthy";
            table.push_row([
                TableCell::new(if healthy { "PASS" } else { "FAIL" }).tone(if healthy {
                    Tone::Success
                } else {
                    Tone::Error
                }),
                TableCell::new(row["id"].as_str().unwrap_or("?")).tone(Tone::Primary),
                TableCell::new(row["kind"].as_str().unwrap_or("?")).tone(Tone::Archive),
                TableCell::new(cli_field(row["detail"].as_str().unwrap_or(""))),
            ]);
        }
        print_cli_table(&table);
        println!();
        print_cli_result(
            if failures == 0 {
                Tone::Success
            } else {
                Tone::Error
            },
            if failures == 0 {
                "healthy"
            } else {
                "attention"
            },
            format!("{} checked  ·  {failures} failed", rows.len()),
        );
    }
    if failures > 0 {
        bail!("{failures} media library check(s) failed");
    }
    Ok(())
}

fn check_one_library(library: &Library, write_test: bool) -> Result<String> {
    match &library.backend {
        LibraryBackend::Local {
            root,
            workspace_root,
        } => {
            let metadata = std::fs::symlink_metadata(root)
                .with_context(|| format!("inspect local library {}", root.display()))?;
            if metadata.file_type().is_symlink() {
                bail!(
                    "local library root must not be a symlink: {}",
                    root.display()
                );
            }
            if !metadata.is_dir() {
                bail!("{} is not a directory", root.display());
            }
            let canonical = std::fs::canonicalize(root)
                .with_context(|| format!("canonicalize local library {}", root.display()))?;
            if canonical != *root {
                bail!(
                    "local library root must already be canonical: configured {}, resolved {}",
                    root.display(),
                    canonical.display()
                );
            }
            std::fs::read_dir(root)
                .with_context(|| format!("read local library {}", root.display()))?;
            if library.archive_enabled {
                let workspace_metadata =
                    std::fs::symlink_metadata(workspace_root).with_context(|| {
                        format!("inspect archive workspace {}", workspace_root.display())
                    })?;
                if workspace_metadata.file_type().is_symlink() || !workspace_metadata.is_dir() {
                    bail!(
                        "archive workspace must be an existing real directory: {}",
                        workspace_root.display()
                    );
                }
                let canonical_workspace = std::fs::canonicalize(workspace_root)?;
                if canonical_workspace != *workspace_root {
                    bail!(
                        "archive workspace must already be canonical: {}",
                        workspace_root.display()
                    );
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if std::fs::metadata(root)?.dev() != workspace_metadata.dev() {
                        bail!(
                            "local archive workspace and media root must be on the same filesystem"
                        );
                    }
                }
            }
            if write_test && library.archive_enabled {
                write_probe_local(workspace_root)?;
            }
            Ok(format!(
                "local path {} is readable{}",
                root.display(),
                if write_test && library.archive_enabled {
                    "; external workspace is writable"
                } else {
                    ""
                }
            ))
        }
        LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            workspace_root,
            rclone_config,
            rclone_binary,
            ..
        } => {
            let verified = qb_manager::archive_backend::verify_live_rclone_mount(mount_path)?;
            if !rclone_config.is_file() {
                bail!(
                    "rclone config is not a regular file: {}",
                    rclone_config.display()
                );
            }
            if !rclone_binary.is_file() {
                bail!(
                    "rclone binary is not a regular file: {}",
                    rclone_binary.display()
                );
            }
            if library.archive_enabled {
                // Google Drive may refresh its OAuth token during even a read-side probe. Fail
                // with a precise ownership diagnosis before invoking rclone so the warning is
                // not buried in generic remote output.
                require_rclone_config_writable(rclone_config)?;
            }
            require_rclone_success(
                library,
                &["lsjson", remote_root, "--stat"],
                "probe rclone remote root",
            )?;
            if library.archive_enabled {
                let metadata = std::fs::symlink_metadata(workspace_root).with_context(|| {
                    format!("inspect archive workspace {}", workspace_root.display())
                })?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    bail!(
                        "archive workspace must be an existing real directory: {}",
                        workspace_root.display()
                    );
                }
            }
            if write_test && library.archive_enabled {
                let probe = remote_child(
                    remote_root,
                    &format!(".qb-manager-write-test-{}", uuid::Uuid::new_v4().simple()),
                );
                require_rclone_success(library, &["touch", &probe], "create rclone write probe")?;
                let cleanup = require_rclone_success(
                    library,
                    &["deletefile", &probe],
                    "remove rclone write probe",
                );
                cleanup?;
            }
            Ok(format!(
                "{} is mounted at {} and remote {} is reachable{}",
                verified.fs_type,
                verified.mount_point.display(),
                remote_root,
                if write_test && library.archive_enabled {
                    " and writable"
                } else {
                    ""
                }
            ))
        }
    }
}

fn write_probe_local(root: &Path) -> Result<()> {
    let path = root.join(format!(
        ".qb-manager-write-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        std::io::Write::write_all(&mut file, b"qb-manager write probe\n")?;
        file.sync_all()?;
        std::fs::remove_file(&path)?;
        std::fs::File::open(root)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    result.with_context(|| format!("write probe in {}", root.display()))
}

fn remote_child(parent: &str, child: &str) -> String {
    if parent.ends_with(':') || parent.ends_with('/') {
        format!("{parent}{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn rclone_output(library: &Library, args: &[&str]) -> Result<std::process::Output> {
    let LibraryBackend::RcloneMount {
        rclone_config,
        rclone_binary,
        ..
    } = &library.backend
    else {
        bail!("library {} is not an rclone library", library.id);
    };
    let mut command = std::process::Command::new(rclone_binary);
    command.args(args);
    command
        .arg("--config")
        .arg(rclone_config)
        .arg("--log-level")
        .arg("ERROR")
        .arg("--stats")
        .arg("0")
        .env_remove("RCLONE_CONFIG");
    qb_manager::command::output_with_timeout(&mut command, Duration::from_secs(120))
        .with_context(|| format!("run rclone for library {}", library.id))
}

fn require_rclone_success(library: &Library, args: &[&str], operation: &str) -> Result<Vec<u8>> {
    let output = rclone_output(library, args)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = qb_manager::security::redact_diagnostic(
        detail.trim(),
        &[rclone_config_value(library), library_remote_value(library)],
    );
    bail!(
        "{operation} failed for {} (exit {:?}): {}",
        library.id,
        output.status.code(),
        truncate(&detail, 1000)
    )
}

fn rclone_config_value(library: &Library) -> &str {
    match &library.backend {
        LibraryBackend::RcloneMount { rclone_config, .. } => {
            rclone_config.to_str().unwrap_or_default()
        }
        LibraryBackend::Local { .. } => "",
    }
}

fn library_remote_value(library: &Library) -> &str {
    match &library.backend {
        LibraryBackend::RcloneMount { remote_root, .. } => remote_root,
        LibraryBackend::Local { .. } => "",
    }
}

fn refresh_library_indexes(
    cfg: &Config,
    store: &CatalogStore,
    selected_id: Option<&str>,
) -> Result<()> {
    let catalog = store.load(&cfg.paths.download_dir)?;
    if let Some(id) = selected_id {
        catalog
            .find(id)
            .with_context(|| format!("library not found: {id}"))?;
    }
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    let mut failed = Vec::new();
    print_cli_heading("LIBRARY INDEX REFRESH");
    for library in catalog.libraries.iter().filter(|library| {
        library.enabled && selected_id.is_none_or(|selected| selected == library.id)
    }) {
        match scan_library_index(cfg, library) {
            Ok(entries) => {
                let status = state.replace_library_index(&library.id, &entries)?;
                state.set_library_health_status(&library.id, "healthy", None)?;
                print_cli_result(
                    Tone::Success,
                    "refreshed",
                    format!(
                        "{}  ·  {} entries  ·  revision {}",
                        library.id, status.entry_count, status.snapshot_revision
                    ),
                );
            }
            Err(error) => {
                let detail = format!("{error:#}");
                state.set_library_index_status(&library.id, "stale", Some(&detail))?;
                state.set_library_health_status(&library.id, "offline", Some(&detail))?;
                print_cli_error(format!("{}  ·  {}", library.id, cli_field(&detail)));
                failed.push(library.id.clone());
            }
        }
    }
    if !failed.is_empty() {
        bail!("library index refresh failed: {}", failed.join(", "));
    }
    Ok(())
}

async fn refresh_due_library_indexes(cfg: &Config) -> Result<()> {
    if !cfg.uses_library_catalog() {
        return Ok(());
    }
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        let catalog = load_runtime_library_catalog(&cfg)?;
        let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
        let statuses = state
            .list_library_snapshot_statuses()?
            .into_iter()
            .map(|status| (status.library_id.clone(), status))
            .collect::<std::collections::HashMap<_, _>>();
        let now = now_unix();
        for library in catalog.libraries.iter().filter(|library| library.enabled) {
            let due = statuses.get(&library.id).is_none_or(|status| {
                status.indexed_at.is_none_or(|indexed_at| {
                    now.saturating_sub(indexed_at)
                        >= i64::try_from(library.index_interval_secs).unwrap_or(i64::MAX)
                })
            });
            if !due {
                continue;
            }
            match scan_library_index(&cfg, library) {
                Ok(entries) => {
                    let status = state.replace_library_index(&library.id, &entries)?;
                    state.set_library_health_status(&library.id, "healthy", None)?;
                    info!(
                        library = %library.id,
                        entries = status.entry_count,
                        revision = status.snapshot_revision,
                        "library index refreshed"
                    );
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    state.set_library_index_status(&library.id, "stale", Some(&detail))?;
                    state.set_library_health_status(&library.id, "offline", Some(&detail))?;
                    warn!(library = %library.id, error = %detail, "library index refresh failed; keeping last snapshot");
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("library index worker panicked")??;
    Ok(())
}

fn scan_library_index(
    cfg: &Config,
    library: &Library,
) -> Result<Vec<qb_manager::state::LibraryIndexEntry>> {
    match &library.backend {
        LibraryBackend::Local { root, .. } => scan_local_library_index(cfg, &library.id, root),
        LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            ..
        } => {
            qb_manager::archive_backend::verify_live_rclone_mount(mount_path)?;
            let stdout = require_rclone_success(
                library,
                &["lsjson", remote_root, "--no-mimetype"],
                "list rclone library",
            )?;
            let values: Vec<serde_json::Value> =
                serde_json::from_slice(&stdout).context("parse rclone lsjson response")?;
            let mut entries = Vec::new();
            for value in values {
                let name = value
                    .get("Name")
                    .or_else(|| value.get("Path"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if name.is_empty()
                    || name.starts_with('.')
                    || name.contains('/')
                    || is_incomplete_archive_name(name)
                {
                    continue;
                }
                entries.push(make_library_index_entry(
                    cfg,
                    &library.id,
                    name,
                    name,
                    if value
                        .get("IsDir")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                    {
                        "directory"
                    } else {
                        "file"
                    },
                    value.get("Size").and_then(serde_json::Value::as_i64),
                ));
            }
            Ok(entries)
        }
    }
}

fn scan_local_library_index(
    cfg: &Config,
    library_id: &str,
    root: &Path,
) -> Result<Vec<qb_manager::state::LibraryIndexEntry>> {
    let mut entries = Vec::new();
    for entry in
        std::fs::read_dir(root).with_context(|| format!("read library root {}", root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || is_incomplete_archive_name(&name) {
            continue;
        }
        let file_type = entry.file_type()?;
        if !file_type.is_dir() && !file_type.is_file() {
            continue;
        }
        let metadata = entry.metadata()?;
        entries.push(make_library_index_entry(
            cfg,
            library_id,
            &name,
            &name,
            if file_type.is_dir() {
                "directory"
            } else {
                "file"
            },
            file_type
                .is_file()
                .then(|| i64::try_from(metadata.len()).unwrap_or(i64::MAX)),
        ));
    }
    Ok(entries)
}

fn make_library_index_entry(
    cfg: &Config,
    library_id: &str,
    name: &str,
    relative_path: &str,
    entry_kind: &str,
    size_bytes: Option<i64>,
) -> qb_manager::state::LibraryIndexEntry {
    qb_manager::state::LibraryIndexEntry {
        library_id: library_id.to_string(),
        normalized_code: qb_manager::code::extract_normalized_code_with_strip(
            name,
            &cfg.rules.code_strip_patterns,
        )
        .unwrap_or_default(),
        name: name.to_string(),
        relative_path: relative_path.to_string(),
        entry_kind: entry_kind.to_string(),
        size_bytes,
        modified_at: None,
        indexed_at: 0,
    }
}

fn cli_field(value: &str) -> String {
    qb_manager::cli_ui::sanitize_terminal_text(value)
}

/// Exit: 0 = hits, 1 = no match, 2 = error (via Result)
async fn run_grep(query: &str, lib_only: bool, qb_only: bool, quiet: bool) -> Result<i32> {
    if query.trim().is_empty() {
        bail!("empty query");
    }
    if lib_only && qb_only {
        bail!("--lib-only and --qb-only are mutually exclusive");
    }

    let source = if lib_only {
        "library"
    } else if qb_only {
        "qb"
    } else {
        "all"
    };
    let response = qb_manager::control::request(
        Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
        &qb_manager::control::ControlRequest::Find {
            query: query.to_string(),
            source: source.to_string(),
        },
    )
    .await
    .context("query qb-manager daemon search index")?;
    let hits = response.hits.unwrap_or_default();

    if hits.is_empty() {
        if !quiet {
            let style = cli_style(OutputTarget::Stderr);
            eprintln!(
                "{}  No matches for `{}`",
                style.badge(Tone::Warning, "empty"),
                cli_field(query)
            );
        }
        return Ok(1);
    }

    if quiet {
        for hit in &hits {
            let rendered = if hit.source == "library" {
                hit.path.clone().unwrap_or_else(|| hit.name.clone())
            } else {
                format!(
                    "{} {}",
                    hit.hash
                        .as_deref()
                        .map(qb_manager::qb::short_hash)
                        .unwrap_or("-"),
                    hit.name
                )
            };
            println!("{}", cli_field(&rendered));
        }
    } else {
        print_cli_heading("SEARCH RESULTS");
        let mut table = Table::new(["SOURCE", "CODE", "NAME", "LIBRARY", "LOCATION"]);
        for hit in &hits {
            let source_tone = if hit.source == "library" {
                Tone::Archive
            } else {
                Tone::Transfer
            };
            let library = hit.library_id.as_deref().map_or_else(
                || "—".to_string(),
                |id| {
                    format!(
                        "{}:{}{}",
                        id,
                        hit.library_kind.as_deref().unwrap_or("library"),
                        if hit.stale { ":stale" } else { "" }
                    )
                },
            );
            let location = if hit.source == "library" {
                hit.path.as_deref().unwrap_or("—").to_string()
            } else {
                hit.hash
                    .as_deref()
                    .map(|hash| qb_manager::qb::short_hash(hash).to_string())
                    .unwrap_or_else(|| "—".to_string())
            };
            table.push_row([
                TableCell::new(hit.source.to_ascii_uppercase()).tone(source_tone),
                TableCell::new(hit.code.as_deref().unwrap_or("—")).tone(Tone::Primary),
                TableCell::new(cli_field(&hit.name)),
                TableCell::new(library).tone(if hit.stale {
                    Tone::Warning
                } else {
                    Tone::Muted
                }),
                TableCell::new(cli_field(&location)).tone(Tone::Muted),
            ]);
        }
        print_cli_table(&table);
        let style = cli_style(OutputTarget::Stderr);
        eprintln!(
            "{}  {} match(es)",
            style.badge(Tone::Success, "found"),
            hits.len()
        );
    }
    let _ = Path::new("."); // silence unused if any
    Ok(0)
}
