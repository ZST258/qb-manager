fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("QB_MANAGER_CONFIG") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let etc = PathBuf::from("/etc/qb-manager/config.yaml");
    if etc.is_file() {
        return etc;
    }
    PathBuf::from("config.yaml")
}

fn load_library_catalog(cfg: &Config) -> Result<LibraryCatalog> {
    let catalog = if cfg.uses_library_catalog() {
        CatalogStore::new(&cfg.libraries.catalog_file).load(&cfg.paths.download_dir)?
    } else {
        if cfg.paths.dest_dir.as_os_str().is_empty() {
            bail!("legacy configuration has no paths.dest_dir; run `qb lib migrate`");
        }
        LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 0,
            assignment_epoch: 0,
            active_library: "legacy-local".to_string(),
            libraries: vec![Library {
                id: "legacy-local".to_string(),
                name: "Legacy local library".to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local {
                    root: cfg.paths.dest_dir.clone(),
                    workspace_root: cfg
                        .paths
                        .dest_dir
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .join(".qb-manager-archive/legacy-local"),
                },
            }],
        }
    };
    catalog.validate(&cfg.paths.download_dir)?;
    let cache = CATALOG_CACHE.get_or_init(|| RwLock::new(std::collections::HashMap::new()));
    if let Ok(mut cache) = cache.write() {
        cache.insert(cfg.libraries.catalog_file.clone(), catalog.clone());
    }
    Ok(catalog)
}

/// Load routing for commands that promise zero filesystem writes. Catalog writers use atomic
/// rename, so reading the complete file without touching the advisory lock is coherent.
fn load_library_catalog_read_only(cfg: &Config) -> Result<LibraryCatalog> {
    let catalog = if cfg.uses_library_catalog() {
        CatalogStore::new(&cfg.libraries.catalog_file).load_read_only(&cfg.paths.download_dir)?
    } else {
        if cfg.paths.dest_dir.as_os_str().is_empty() {
            bail!("legacy configuration has no paths.dest_dir; run `qb lib migrate`");
        }
        LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 0,
            assignment_epoch: 0,
            active_library: "legacy-local".to_string(),
            libraries: vec![Library {
                id: "legacy-local".to_string(),
                name: "Legacy local library".to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local {
                    root: cfg.paths.dest_dir.clone(),
                    workspace_root: cfg
                        .paths
                        .dest_dir
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .join(".qb-manager-archive/legacy-local"),
                },
            }],
        }
    };
    catalog.validate(&cfg.paths.download_dir)?;
    Ok(catalog)
}

static CATALOG_CACHE: OnceLock<RwLock<std::collections::HashMap<PathBuf, LibraryCatalog>>> =
    OnceLock::new();
static CLI_COLOR_POLICY: OnceLock<ColorPolicy> = OnceLock::new();
static CLI_MACHINE_OUTPUT: OnceLock<bool> = OnceLock::new();

fn command_uses_machine_output(command: &Option<Commands>) -> bool {
    match command {
        Some(Commands::Status { json, .. } | Commands::Doctor { json }) => *json,
        Some(Commands::Uninstall { json, .. }) => *json,
        Some(Commands::Find { quiet, .. } | Commands::Grep { quiet, .. }) => *quiet,
        Some(Commands::Set { args, json }) => {
            *json && args.first().is_some_and(|command| command == "ls")
        }
        Some(Commands::Torrent { command }) => matches!(
            command,
            TorrentCliCommand::List { json: true, .. } | TorrentCliCommand::Show { json: true, .. }
        ),
        Some(Commands::Jobs { command }) => {
            matches!(command, JobsCommand::List { json: true })
        }
        Some(Commands::Lib { command }) => matches!(
            command,
            LibCommand::List { json: true }
                | LibCommand::Show { json: true, .. }
                | LibCommand::Assignments { json: true }
                | LibCommand::Check { json: true, .. }
        ),
        _ => false,
    }
}

fn cli_style(target: OutputTarget) -> TerminalStyle {
    TerminalStyle::detect(
        CLI_COLOR_POLICY.get().copied().unwrap_or(ColorPolicy::Auto),
        target,
    )
}

fn cli_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|width| width.clamp(48, 200))
        .unwrap_or(100)
}

fn print_cli_heading(title: &str) {
    println!(
        "{}",
        cli_style(OutputTarget::Stdout).heading(title, cli_width())
    );
}

fn print_cli_table(table: &Table) {
    let rendered = table.render(cli_style(OutputTarget::Stdout), cli_width());
    if !rendered.is_empty() {
        println!("{rendered}");
    }
}

fn print_cli_result(tone: Tone, label: &str, detail: impl std::fmt::Display) {
    let style = cli_style(OutputTarget::Stdout);
    let detail = cli_field(&detail.to_string());
    println!("{}  {detail}", style.badge(tone, label));
}

fn print_cli_key_value(label: &str, value: impl std::fmt::Display, value_tone: Tone) {
    println!(
        "{}",
        cli_style(OutputTarget::Stdout).key_value(label, value, 20, value_tone)
    );
}

fn print_cli_warning(detail: impl std::fmt::Display) {
    let style = cli_style(OutputTarget::Stderr);
    let detail = cli_field(&detail.to_string());
    eprintln!("{}  {detail}", style.badge(Tone::Warning, "warning"));
}

fn print_cli_error(detail: impl std::fmt::Display) {
    let style = cli_style(OutputTarget::Stderr);
    let detail = cli_field(&detail.to_string());
    eprintln!("{}  {detail}", style.badge(Tone::Error, "failed"));
}

fn tone_for_state(state: &str) -> Tone {
    let state = state.to_ascii_lowercase();
    if state.contains("error")
        || state.contains("fail")
        || state.contains("missing")
        || state.contains("dead_letter")
        || state.contains("blocked")
        || state.contains("offline")
        || state.contains("needs_attention")
    {
        Tone::Error
    } else if state.contains("retry")
        || state.contains("warn")
        || state.contains("stale")
        || state.contains("observe")
        || state.contains("waiting")
        || state.contains("paused")
    {
        Tone::Warning
    } else if state.contains("archive")
        || state.contains("copy")
        || state.contains("publish")
        || state.contains("faststart")
        || state.contains("optim")
    {
        Tone::Archive
    } else if state.contains("queue")
        || state.contains("check")
        || state.contains("announce")
        || state.contains("start")
    {
        Tone::Queue
    } else if state.contains("download") || state.contains("upload") || state.contains("transfer") {
        Tone::Transfer
    } else if state.contains("complete")
        || state.contains("healthy")
        || state.contains("success")
        || state.contains("active")
        || state.contains("seed")
        || state == "ok"
        || state == "pass"
    {
        Tone::Success
    } else {
        Tone::Plain
    }
}

fn run_uninstall_cli(
    config_path: &Path,
    dry_run: bool,
    json: bool,
    purge: bool,
    yes: bool,
) -> Result<i32> {
    use qb_manager::uninstall::{ActionStatus, UninstallOptions};

    let report = qb_manager::uninstall::uninstall(&UninstallOptions {
        dry_run,
        purge,
        yes,
        config_path: config_path.to_path_buf(),
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(report.exit_code());
    }

    print_cli_heading(if dry_run {
        "QB-MANAGER UNINSTALL PLAN"
    } else {
        "QB-MANAGER UNINSTALL"
    });
    let mut actions = Table::new(["STATUS", "ACTION", "TARGET", "DETAIL"]);
    for action in &report.actions {
        let (status, tone) = match action.status {
            ActionStatus::Planned => ("PLANNED", Tone::Queue),
            ActionStatus::Completed => ("DONE", Tone::Success),
            ActionStatus::Skipped => ("SKIP", Tone::Muted),
            ActionStatus::Failed => ("FAILED", Tone::Error),
        };
        actions.push_row([
            TableCell::new(status).tone(tone),
            TableCell::new(action.operation.clone()).tone(Tone::Primary),
            TableCell::new(
                action
                    .path
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "—".to_string()),
            )
            .tone(Tone::Muted),
            TableCell::new(action.detail.clone()),
        ]);
    }
    print_cli_table(&actions);

    println!();
    print_cli_heading("PRESERVED");
    let mut preserved = Table::new(["ITEM", "PATH", "WHY"]);
    for item in &report.preserved {
        preserved.push_row([
            TableCell::new(item.item.clone()).tone(Tone::Success),
            TableCell::new(
                item.path
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "—".to_string()),
            )
            .tone(Tone::Muted),
            TableCell::new(item.reason.clone()),
        ]);
    }
    print_cli_table(&preserved);
    println!();
    print_cli_result(
        Tone::Warning,
        "identity",
        "The qb-manager user/group were preserved. Only after confirming they own no remaining files and run no processes:",
    );
    print_cli_result(Tone::Muted, "manual", "sudo userdel qb-manager");
    print_cli_result(Tone::Muted, "manual", "sudo groupdel qb-manager");

    if !report.manual_cleanup.is_empty() {
        println!();
        print_cli_heading("MANUAL REVIEW REQUIRED");
        for command in &report.manual_cleanup {
            print_cli_result(Tone::Warning, "review", command);
        }
    }

    println!();
    print_cli_result(
        if report.ok {
            Tone::Success
        } else {
            Tone::Error
        },
        if report.ok { "complete" } else { "incomplete" },
        if report.ok {
            if dry_run {
                "Dry run completed; no system state was changed".to_string()
            } else {
                "Owned program files were removed; preserved data is listed above".to_string()
            }
        } else {
            format!(
                "{} item(s) require attention; preserved paths were not forced",
                report.failures
            )
        },
    );
    Ok(report.exit_code())
}

fn load_runtime_library_catalog(cfg: &Config) -> Result<LibraryCatalog> {
    match load_library_catalog(cfg) {
        Ok(catalog) => Ok(catalog),
        Err(error) => {
            let cached = CATALOG_CACHE
                .get()
                .and_then(|cache| cache.read().ok())
                .and_then(|cache| cache.get(&cfg.libraries.catalog_file).cloned());
            if let Some(catalog) = cached {
                warn!(
                    path = %cfg.libraries.catalog_file.display(),
                    error = %format!("{error:#}"),
                    revision = catalog.revision,
                    "invalid library catalog update; keeping last-known-good snapshot"
                );
                Ok(catalog)
            } else {
                Err(error)
            }
        }
    }
}

fn catalog_digest(catalog: &LibraryCatalog) -> Result<String> {
    let bytes = serde_yaml::to_string(catalog).context("serialize library catalog digest")?;
    Ok(format!("{:x}", Sha256::digest(bytes.as_bytes())))
}

fn library_kind_name(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Local => "local",
        LibraryKind::RcloneMount => "rclone_mount",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryHealthNotification {
    None,
    Waiting,
    Recovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryMutationGuard {
    None,
    NoUnfinishedJobs,
    Unreferenced,
}

fn library_health_notification(previous: Option<&str>, current: &str) -> LibraryHealthNotification {
    match (previous, current) {
        (Some("offline"), "healthy") => LibraryHealthNotification::Recovered,
        (Some("offline"), "offline") => LibraryHealthNotification::None,
        (_, "offline") => LibraryHealthNotification::Waiting,
        _ => LibraryHealthNotification::None,
    }
}

#[derive(Debug, Clone)]
struct ResolvedArchiveRoute {
    catalog: LibraryCatalog,
    library: Library,
    source: String,
    digest: String,
    ignored_tags: Vec<String>,
}

#[derive(Debug)]
struct ArchiveTagRouteError {
    kind: &'static str,
    tags: Vec<String>,
    ignored_tags: Vec<String>,
    message: String,
}

impl std::fmt::Display for ArchiveTagRouteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ArchiveTagRouteError {}

#[derive(Debug, Default)]
struct RouteAlertTracker {
    active: std::collections::HashSet<String>,
}

impl RouteAlertTracker {
    fn begin_poll(&mut self) -> std::collections::HashSet<String> {
        std::collections::HashSet::new()
    }

    fn should_notify(
        &self,
        current: &mut std::collections::HashSet<String>,
        hash: &str,
        kind: &str,
        tags: &[String],
    ) -> bool {
        let key = Self::key(hash, kind, tags);
        current.insert(key.clone()) && !self.active.contains(&key)
    }

    fn retry_after_failure(
        &self,
        current: &mut std::collections::HashSet<String>,
        hash: &str,
        kind: &str,
        tags: &[String],
    ) {
        current.remove(&Self::key(hash, kind, tags));
    }

    fn key(hash: &str, kind: &str, tags: &[String]) -> String {
        format!("{}\0{}\0{}", hash.to_ascii_lowercase(), kind, tags.join("\0"))
    }

    fn finish_poll(&mut self, current: std::collections::HashSet<String>) {
        self.active = current;
    }
}

fn qbm_tags_for_notice(tags: &str) -> Vec<String> {
    let mut values = tags
        .split(',')
        .map(str::trim)
        .filter(|tag| {
            tag.get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("qbm-"))
        })
        .map(str::to_string)
        .collect::<Vec<_>>();
    values.sort();
    values.dedup();
    values
}

fn select_archive_route(
    catalog: &LibraryCatalog,
    assignment: Option<&str>,
    tags: &str,
    default_source: &str,
) -> Result<(Library, String, Vec<String>)> {
    let tag_route = library_tag_route(tags, catalog);
    if tag_route.is_conflict() {
        let tagged = tag_route
            .matched_library_ids
            .iter()
            .map(|id| format!("qbm-{id}"))
            .collect::<Vec<_>>();
        let message = format!(
            "qB tags select multiple archive libraries ({}); torrent remains attached",
            tag_route.matched_library_ids.join(", ")
        );
        return Err(ArchiveTagRouteError {
            kind: "conflicting qbm tags",
            tags: tagged,
            ignored_tags: tag_route.ignored_tags,
            message,
        }
        .into());
    }
    if let Some(library_id) = tag_route.selected_library_id() {
        let library = catalog
            .find(library_id)
            .expect("library tag resolver returned an unknown catalog id");
        if !library.enabled || !library.archive_enabled {
            let message = format!(
                "qB tag selects library {} which is not enabled for archives; torrent remains attached",
                library.id
            );
            return Err(ArchiveTagRouteError {
                kind: "unavailable qbm library",
                tags: vec![format!("qbm-{}", library.id)],
                ignored_tags: tag_route.ignored_tags,
                message,
            }
            .into());
        }
        return Ok((
            library.clone(),
            "tag".to_string(),
            tag_route.ignored_tags,
        ));
    }
    if let Some(library_id) = assignment {
        let library = catalog.find(library_id).with_context(|| {
            format!("torrent is assigned to missing library {library_id}")
        })?;
        if !library.enabled || !library.archive_enabled {
            bail!("torrent is assigned to library {library_id} which is not enabled for archives");
        }
        return Ok((
            library.clone(),
            "assignment".to_string(),
            tag_route.ignored_tags,
        ));
    }
    let library = catalog
        .active()
        .context("library catalog has no default archive library")?
        .clone();
    Ok((
        library,
        default_source.to_string(),
        tag_route.ignored_tags,
    ))
}

fn resolve_archive_route(
    cfg: &Config,
    state: &qb_manager::state::StateStore,
    torrent_hash: &str,
    tags: &str,
) -> Result<ResolvedArchiveRoute> {
    let catalog = load_runtime_library_catalog(cfg)?;
    let digest = catalog_digest(&catalog)?;
    let assignment =
        state.torrent_library_assignment_at_epoch(torrent_hash, catalog.assignment_epoch)?
        .map(|assignment| assignment.library_id);
    let default_source = if cfg.uses_library_catalog() {
        "global"
    } else {
        "legacy"
    };
    let (library, source, ignored_tags) =
        select_archive_route(&catalog, assignment.as_deref(), tags, default_source)?;
    Ok(ResolvedArchiveRoute {
        catalog,
        library,
        source,
        digest,
        ignored_tags,
    })
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        if CLI_MACHINE_OUTPUT.get().copied().unwrap_or(false) {
            eprintln!("error: {e:#}");
        } else {
            print_cli_error(format!("{e:#}"));
        }
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let _ = CLI_COLOR_POLICY.set(cli.color);
    let machine_output = command_uses_machine_output(&cli.command);
    let _ = CLI_MACHINE_OUTPUT.set(machine_output);
    let is_daemon = matches!(
        &cli.command,
        Some(Commands::Run { once: false, .. } | Commands::Daemon)
    );
    let default_filter = if is_daemon { "info" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter)),
        )
        .with_ansi(
            !machine_output
                && TerminalStyle::detect(cli.color, OutputTarget::Stderr).color_enabled(),
        )
        .with_target(false)
        .init();

    let Some(command) = cli.command else {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };
    if let Commands::Uninstall {
        dry_run,
        json,
        purge,
        yes,
    } = &command
    {
        let code = run_uninstall_cli(&cli.config, *dry_run, *json, *purge, *yes)?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    if let Commands::Init {
        output,
        catalog_output,
        language,
    } = command
    {
        return run_init(
            output.as_deref().unwrap_or(&cli.config),
            catalog_output.as_deref(),
            language,
        );
    }
    if let Commands::Find {
        query,
        source,
        quiet,
    } = &command
    {
        // Find is a daemon-owned read operation. Avoid loading local configuration or credentials
        // in every short-lived CLI process; the private control socket supplies the authoritative
        // config, catalog, state index, and qB snapshot.
        let code = run_grep(
            query,
            matches!(source, SearchSource::Library),
            matches!(source, SearchSource::Qb),
            *quiet,
        )
        .await?;
        std::process::exit(code);
    }
    let base_cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;
    if let Commands::Set { args, json } = &command {
        return run_set(&cli.config, &base_cfg, args, *json);
    }
    let daemon_command = matches!(
        &command,
        Commands::Run { once: false, .. } | Commands::Daemon
    );
    let mut cfg = if daemon_command {
        base_cfg
    } else {
        qb_manager::runtime_settings::load_effective(&base_cfg)?.0
    };

    match command {
        Commands::Init { .. } => unreachable!("handled before config loading"),
        Commands::Run { once, dry_run } => {
            if once && (dry_run || cfg.is_strict_dry_run()) {
                return run_once_dry(&cfg).await;
            }
            if dry_run {
                cfg.runtime.dry_run = true;
            }
            if once {
                run_once(&cfg).await
            } else {
                if cfg.is_strict_dry_run() {
                    bail!(
                        "runtime.dry_run requires `run --once --dry-run`; refusing to start a daemon that would create durable runtime state"
                    );
                }
                run_daemon(cfg).await
            }
        }
        Commands::Status {
            json,
            once,
            interval,
        } => run_status(&cfg, json, once, interval, cli.color).await,
        Commands::Find { .. } => unreachable!("handled before config loading"),
        Commands::Check {
            target,
            only,
            notify,
        } => {
            let code = run_check_target(&cfg, &target, only, notify).await?;
            std::process::exit(code);
        }
        Commands::Optimize { path, dry_run } => {
            let code = run_faststart(&cfg, &path, dry_run)?;
            std::process::exit(code);
        }
        Commands::Doctor { json } => run_doctor(&cfg, json).await,
        Commands::Jobs { command } => run_jobs(&cfg, command).await,
        Commands::Lib { command } => run_lib(&cli.config, &cfg, command).await,
        Commands::Set { .. } => unreachable!("handled before effective config loading"),
        Commands::Torrent { command } => run_torrent_cli(&cfg, command).await,
        Commands::Uninstall { .. } => unreachable!("handled before config loading"),
        Commands::Daemon => {
            print_cli_warning("`daemon` is deprecated; use `run`");
            run_daemon(cfg).await
        }
        Commands::Grep {
            query,
            lib_only,
            qb_only,
            quiet,
        } => {
            if quiet {
                eprintln!("warning: `grep` is deprecated; use `find`");
            } else {
                print_cli_warning("`grep` is deprecated; use `find`");
            }
            let code = run_grep(&query, lib_only, qb_only, quiet).await?;
            std::process::exit(code);
        }
        Commands::Dup {
            query,
            force_notify,
        } => {
            print_cli_warning("`dup` is deprecated; use `check`");
            let code = run_check_dup(&cfg, None, Some(query), force_notify).await?;
            std::process::exit(code);
        }
        Commands::CheckFormat {
            hash,
            path,
            name,
            force_notify,
        } => {
            print_cli_warning("`check-format` is deprecated; use `check --only format`");
            let code = run_check_format(&cfg, hash, path, name, force_notify).await?;
            std::process::exit(code);
        }
        Commands::CheckDup {
            hash,
            name,
            force_notify,
        } => {
            print_cli_warning("`check-dup` is deprecated; use `check --only duplicate`");
            let code = run_check_dup(&cfg, hash, name, force_notify).await?;
            std::process::exit(code);
        }
        Commands::Faststart { path, dry_run } => {
            print_cli_warning("`faststart` is deprecated; use `optimize`");
            let code = run_faststart(&cfg, &path, dry_run)?;
            std::process::exit(code);
        }
    }
}

async fn daemon_torrents() -> Result<Vec<qb_manager::qb::Torrent>> {
    let response = qb_manager::control::request(
        Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
        &qb_manager::control::ControlRequest::Torrents,
    )
    .await
    .context("query qb-manager daemon torrent snapshot")?;
    response
        .torrents
        .map(Arc::unwrap_or_clone)
        .context("daemon torrent response omitted snapshot")
}

async fn run_torrent_cli(cfg: &Config, command: TorrentCliCommand) -> Result<()> {
    use qb_manager::torrent_control::{managed_torrents, resolve_managed};
    match command {
        TorrentCliCommand::List {
            state: wanted,
            query,
            json,
        } => {
            let mut torrents = managed_torrents(cfg, daemon_torrents().await?);
            if let Some(wanted) = wanted {
                torrents.retain(|torrent| torrent.state.eq_ignore_ascii_case(&wanted));
            }
            if let Some(query) = query {
                let query = query.to_ascii_lowercase();
                torrents.retain(|torrent| torrent.name.to_ascii_lowercase().contains(&query));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&torrents)?);
            } else {
                print_cli_heading("MANAGED TORRENTS");
                if torrents.is_empty() {
                    print_cli_result(Tone::Muted, "empty", "No torrents match the filters");
                } else {
                    let mut table = Table::new(["HASH", "PROGRESS", "STATE", "NAME"]);
                    for torrent in torrents {
                        table.push_row([
                            TableCell::new(qb_manager::qb::short_hash(&torrent.hash))
                                .tone(Tone::Muted),
                            TableCell::new(format!("{:.1}%", torrent.progress * 100.0))
                                .tone(Tone::Transfer)
                                .align(Alignment::Right),
                            TableCell::new(torrent.state.clone())
                                .tone(tone_for_state(&torrent.state)),
                            TableCell::new(torrent.name),
                        ]);
                    }
                    print_cli_table(&table);
                }
            }
        }
        TorrentCliCommand::Show { torrent, json } => {
            let listed = daemon_torrents().await?;
            let torrent = resolve_managed(cfg, &listed, &torrent)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&torrent)?);
            } else {
                print_cli_heading("TORRENT");
                print_cli_key_value("Name", &torrent.name, Tone::Primary);
                print_cli_key_value("Hash", &torrent.hash, Tone::Muted);
                print_cli_key_value("State", &torrent.state, tone_for_state(&torrent.state));
                print_cli_key_value(
                    "Progress",
                    format!("{:.2}%", torrent.progress * 100.0),
                    Tone::Transfer,
                );
                print_cli_key_value("Ratio", format!("{:.2}", torrent.ratio), Tone::Plain);
                print_cli_key_value("Tags", &torrent.tags, Tone::Queue);
            }
        }
        mutation => {
            cfg.require_mutation("CLI torrent mutation")?;
            let mut client = QbClient::new(cfg)?;
            let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)
                .context(
                    "torrent mutation refused while another qb-manager instance is running; stop only qb-manager before retrying",
                )?;
            let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
            run_torrent_mutation(cfg, &mut client, &state, mutation).await?;
        }
    }
    Ok(())
}

async fn run_torrent_mutation(
    cfg: &Config,
    client: &mut QbClient,
    state: &qb_manager::state::StateStore,
    command: TorrentCliCommand,
) -> Result<()> {
    use qb_manager::torrent_control::{execute, TorrentCommand};
    match command {
        TorrentCliCommand::Add { magnets, paused } => {
            if magnets.len() > 20 {
                bail!("at most 20 magnets may be added at once");
            }
            for magnet in magnets {
                client
                    .add_magnet(&magnet, &cfg.safety.required_tags, paused)
                    .await?;
                print_cli_result(
                    Tone::Queue,
                    "queued",
                    if paused {
                        "Magnet added with required tags (paused)"
                    } else {
                        "Magnet added with required tags"
                    },
                );
            }
        }
        TorrentCliCommand::Delete {
            torrent,
            delete_files,
            yes,
        } => {
            if !yes {
                bail!("deletion requires --yes; deleting data also requires --delete-files");
            }
            let result = execute(
                cfg,
                client,
                state,
                &torrent,
                TorrentCommand::Delete { delete_files },
            )
            .await?;
            print_cli_result(
                tone_for_state(&result.action),
                &result.action,
                format!(
                    "{}  {}",
                    qb_manager::qb::short_hash(&result.hash),
                    result.name
                ),
            );
        }
        other => {
            let (selectors, action) = match other {
                TorrentCliCommand::Start { torrents } => (torrents, TorrentCommand::Start),
                TorrentCliCommand::Stop { torrents } => (torrents, TorrentCommand::Stop),
                TorrentCliCommand::Recheck { torrents } => (torrents, TorrentCommand::Recheck),
                TorrentCliCommand::Reannounce { torrents } => {
                    (torrents, TorrentCommand::Reannounce)
                }
                TorrentCliCommand::ForceStart { torrent } => {
                    (vec![torrent], TorrentCommand::ForceStart(true))
                }
                TorrentCliCommand::ForceStop { torrent } => {
                    (vec![torrent], TorrentCommand::ForceStart(false))
                }
                TorrentCliCommand::Manage { hash } => (vec![hash], TorrentCommand::Manage),
                TorrentCliCommand::Unmanage { torrent } => {
                    (vec![torrent], TorrentCommand::Unmanage)
                }
                _ => unreachable!(),
            };
            if selectors.is_empty() {
                bail!("provide at least one torrent");
            }
            for selector in selectors {
                let result = execute(cfg, client, state, &selector, action.clone()).await?;
                print_cli_result(
                    tone_for_state(&result.action),
                    &result.action,
                    format!(
                        "{}  {}",
                        qb_manager::qb::short_hash(&result.hash),
                        result.name
                    ),
                );
            }
        }
    }
    Ok(())
}

fn run_set(config_path: &Path, base: &Config, args: &[String], json: bool) -> Result<()> {
    let path = qb_manager::runtime_settings::path_for(base);
    match args {
        [command] if command == "ls" => {
            let (effective, settings) = qb_manager::runtime_settings::load_effective(base)?;
            let rows =
                qb_manager::runtime_settings::rows(config_path, base, &effective, &settings)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "revision": settings.revision,
                        "path": path,
                        "settings": rows,
                    }))?
                );
            } else {
                print_cli_heading("RUNTIME SETTINGS");
                print_cli_key_value("Revision", settings.revision, Tone::Primary);
                print_cli_key_value("Overrides", path.display(), Tone::Muted);
                println!();
                let mut table = Table::new(["KEY", "VALUE", "SOURCE", "TYPE", "APPLY"]);
                for row in rows {
                    let source_tone = if row.source == "runtime" {
                        Tone::Queue
                    } else {
                        Tone::Muted
                    };
                    table.push_row([
                        TableCell::new(row.key).tone(Tone::Primary),
                        TableCell::new(row.value),
                        TableCell::new(row.source).tone(source_tone),
                        TableCell::new(row.value_type).tone(Tone::Muted),
                        TableCell::new(row.apply).tone(Tone::Archive),
                    ]);
                }
                print_cli_table(&table);
            }
            Ok(())
        }
        [command, key] if command == "reset" => {
            require_deployment_gate_setting(base, key, None)?;
            let settings = qb_manager::runtime_settings::update(base, key, None)?;
            let (effective, _) = qb_manager::runtime_settings::load_effective(base)?;
            print_cli_result(
                Tone::Success,
                "reset",
                format!(
                    "{}={}  ·  revision {}  ·  applies at the next safe boundary",
                    key,
                    effective.runtime_setting_value(key).unwrap_or_default(),
                    settings.revision
                ),
            );
            Ok(())
        }
        [key, value] => {
            require_deployment_gate_setting(base, key, Some(value))?;
            let settings = qb_manager::runtime_settings::update(base, key, Some(value))?;
            let (effective, _) = qb_manager::runtime_settings::load_effective(base)?;
            print_cli_result(
                Tone::Success,
                "updated",
                format!(
                    "{}={}  ·  revision {}  ·  applies at the next safe boundary",
                    key,
                    effective.runtime_setting_value(key).unwrap_or_default(),
                    settings.revision
                ),
            );
            if key == "skip_small_files.enabled" && value == "false" {
                print_cli_warning(
                    "Files previously assigned priority 0 are not automatically restored",
                );
            }
            Ok(())
        }
        _ => {
            bail!("usage: qb set ls [--json] | qb set <property> <value> | qb set reset <property>")
        }
    }
}

fn require_deployment_gate_setting(base: &Config, key: &str, value: Option<&str>) -> Result<()> {
    if key != "safety.mode" {
        return Ok(());
    }
    let proposed_observe = match value {
        Some("observe") => true,
        Some("active") => false,
        // Let the normal runtime-settings validator report unknown values.
        Some(_) => return Ok(()),
        None => base.is_observe(),
    };
    qb_manager::deployment_gate::DeploymentIngressGate::load(proposed_observe)?;
    Ok(())
}

/// Exit: 0 = all ok/skip, 2 = some failures, 1 = hard error (via Result)
fn run_faststart(cfg: &Config, path: &Path, dry_run: bool) -> Result<i32> {
    if !path.exists() {
        bail!("path does not exist: {}", path.display());
    }
    let dry = dry_run || cfg.is_observe();
    if dry {
        info!(path = %path.display(), "faststart dry_run");
    }
    let summary = faststart_tree(cfg, path, dry)?;
    print_cli_heading(if dry {
        "FASTSTART PLAN"
    } else {
        "FASTSTART RESULTS"
    });
    let mut table = Table::new(["RESULT", "FILE", "DETAIL"]);
    for r in &summary.results {
        let (tag, tone) = match r.action {
            FaststartAction::Skipped => ("SKIP", Tone::Muted),
            FaststartAction::Remuxed => {
                if dry {
                    ("WOULD REMUX", Tone::Archive)
                } else {
                    ("REMUXED", Tone::Success)
                }
            }
            FaststartAction::Failed => ("FAILED", Tone::Error),
        };
        table.push_row([
            TableCell::new(tag).tone(tone),
            TableCell::new(r.path.display().to_string()).tone(Tone::Muted),
            TableCell::new(cli_field(&r.detail)),
        ]);
    }
    print_cli_table(&table);
    println!();
    print_cli_result(
        if summary.failed == 0 {
            Tone::Success
        } else {
            Tone::Error
        },
        if dry { "planned" } else { "complete" },
        format!(
            "{} file(s)  ·  {} remuxed  ·  {} skipped  ·  {} failed",
            summary.total, summary.remuxed, summary.skipped, summary.failed
        ),
    );
    Ok(summary.exit_code())
}

async fn run_check_target(
    cfg: &Config,
    target: &str,
    only: Option<CheckKind>,
    notify: bool,
) -> Result<i32> {
    let path = PathBuf::from(target);
    if path.exists() {
        if matches!(only, Some(CheckKind::Duplicate)) {
            bail!("an existing path cannot be checked as a duplicate; pass a name/code instead");
        }
        return run_check_format(cfg, None, Some(path), None, notify).await;
    }

    let torrents = daemon_torrents().await?;
    let mut matching = torrents
        .iter()
        .filter(|t| t.hash.eq_ignore_ascii_case(target) || t.hash.starts_with(target));
    let first = matching.next();
    let hash = match (first, matching.next()) {
        (Some(t), None) => Some(t.hash.clone()),
        _ => None,
    };
    if let Some(hash) = hash {
        return match only {
            Some(CheckKind::Format) => run_check_format(cfg, Some(hash), None, None, notify).await,
            Some(CheckKind::Duplicate) => run_check_dup(cfg, Some(hash), None, notify).await,
            None => {
                let format = run_check_format(cfg, Some(hash.clone()), None, None, notify).await?;
                let duplicate = run_check_dup(cfg, Some(hash), None, notify).await?;
                Ok(combine_check_codes(format, duplicate))
            }
        };
    }
    if matches!(only, Some(CheckKind::Format)) {
        bail!("format check target is neither an existing path nor a unique torrent hash");
    }
    run_check_dup(cfg, None, Some(target.to_string()), notify).await
}

fn combine_check_codes(a: i32, b: i32) -> i32 {
    if a == 1 || b == 1 {
        1
    } else if a == 2 || b == 2 {
        2
    } else if a == 3 && b == 3 {
        3
    } else {
        0
    }
}

fn run_init(output: &Path, catalog_output: Option<&Path>, language: UiLanguage) -> Result<()> {
    use std::io::Write;

    let catalog_path = catalog_output.map(Path::to_path_buf).unwrap_or_else(|| {
        if output.starts_with("/etc/qb-manager") {
            PathBuf::from("/var/lib/qb-manager/libraries.yaml")
        } else {
            output
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("libraries.yaml")
        }
    });
    let catalog_path = if catalog_path.is_absolute() {
        catalog_path
    } else {
        std::env::current_dir()
            .context("resolve current directory for catalog path")?
            .join(catalog_path)
    };
    if output.exists() {
        bail!("{} already exists; refusing to overwrite", output.display());
    }
    if catalog_path.exists() {
        bail!(
            "{} already exists; refusing to overwrite",
            catalog_path.display()
        );
    }
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create configuration directory {}", parent.display()))?;
    let catalog =
        LibraryCatalog::legacy_local("local-main", "Local media library", "/srv/media/library");
    let store = CatalogStore::new(&catalog_path);
    store.create(&catalog, Path::new("/srv/qbittorrent/downloads"))?;

    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(output) {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_file(&catalog_path);
            let _ = std::fs::remove_file(store.lock_path());
            return Err(error)
                .with_context(|| format!("create {} (refusing to overwrite)", output.display()));
        }
    };
    let mut template = include_str!("../../config.example.yaml").to_string();
    template = template.replace(
        "/var/lib/qb-manager/libraries.yaml",
        &catalog_path.display().to_string(),
    );
    if matches!(language, UiLanguage::ZhCn) {
        template = template.replace(
            "language: \"en\" # en | zh-CN",
            "language: \"zh-CN\" # en | zh-CN",
        );
    }
    file.write_all(template.as_bytes())?;
    file.sync_all()?;
    print_cli_heading("QB-MANAGER INITIALIZED");
    print_cli_result(
        Tone::Success,
        "created",
        format!("Configuration  {}", output.display()),
    );
    print_cli_result(
        Tone::Success,
        "created",
        format!("Library catalog  {}", catalog_path.display()),
    );
    println!();
    print_cli_key_value(
        "Safety",
        "Observe mode; mutations are disabled",
        Tone::Warning,
    );
    print_cli_key_value(
        "Next",
        format!(
            "Edit paths and credentials, then run `qb-manager --config {} doctor`",
            output.display()
        ),
        Tone::Queue,
    );
    Ok(())
}

/// Build a plan without creating state, importing hooks, probing media, sending Telegram, or
/// calling a mutating qBittorrent endpoint.
async fn run_once_dry(cfg: &Config) -> Result<()> {
    let daemon_status = qb_manager::control::request(
        Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
        &qb_manager::control::ControlRequest::Status,
    )
    .await
    .ok()
    .and_then(|response| response.status);
    let (version, torrents) = if let Some(status) = daemon_status {
        (
            status.version.unwrap_or_else(|| "unknown".to_string()),
            daemon_torrents().await?,
        )
    } else {
        // Pre-installation dry runs have no broker. Once the daemon is online this branch is never
        // used, so an interactive CLI cannot add an independent qB read stream.
        let mut client = QbClient::new(cfg)?;
        (client.version().await?, client.list_torrents().await?)
    };
    let catalog = load_library_catalog_read_only(cfg)?;
    let read_only_state = if cfg.runtime.state_db.is_file() {
        Some(qb_manager::state::StateStore::open_read_only(
            &cfg.runtime.state_db,
        )?)
    } else {
        None
    };
    let mut managed = 0usize;
    let mut archive = 0usize;
    let mut dead = 0usize;
    let mut codec = 0usize;
    let mut duplicate = 0usize;
    let mut small_files = 0usize;
    let mut plan = Table::new(["ACTION", "HASH", "ROUTE / DETAIL", "NAME"]);

    for torrent in &torrents {
        if !cfg.tags_are_managed(&torrent.tags) {
            continue;
        }
        managed += 1;
        let short_hash = qb_manager::qb::short_hash(&torrent.hash);
        let name = cli_field(&torrent.name);
        let host = cfg.map_to_host(Path::new(&torrent.content_path));
        if cfg.archive.enabled && is_eligible(torrent, &cfg.paths.download_dir, &host) {
            archive += 1;
            let assignment = read_only_state
                .as_ref()
                .map(|state| {
                    state.torrent_library_assignment_at_epoch(
                        &torrent.hash,
                        catalog.assignment_epoch,
                    )
                })
                .transpose()?
                .flatten()
                .map(|assignment| assignment.library_id);
            let (library, route, ignored_tags) = select_archive_route(
                &catalog,
                assignment.as_deref(),
                &torrent.tags,
                if cfg.uses_library_catalog() {
                    "global"
                } else {
                    "legacy"
                },
            )?;
            let route_label = if route == "global" { "default" } else { &route };
            let warning = if ignored_tags.is_empty() {
                String::new()
            } else {
                format!(" · ignored {}", ignored_tags.join(","))
            };
            plan.push_row([
                TableCell::new("ARCHIVE").tone(Tone::Archive),
                TableCell::new(short_hash).tone(Tone::Muted),
                TableCell::new(format!(
                    "{} · {route_label}{warning}",
                    cli_field(&library.id)
                ))
                .tone(Tone::Queue),
                TableCell::new(name),
            ]);
            continue;
        }
        if let Some(signal) = classify_dead_signal(torrent, &cfg.dead_torrent) {
            dead += 1;
            plan.push_row([
                TableCell::new("OBSERVE DEAD").tone(Tone::Warning),
                TableCell::new(short_hash).tone(Tone::Muted),
                TableCell::new(signal.reason.as_str()).tone(Tone::Warning),
                TableCell::new(name.clone()),
            ]);
        }
        if cfg.codec_check.enabled
            && cfg.codec_check.scan_completed_in_daemon
            && torrent.progress >= 1.0
            && !torrent.content_path.is_empty()
        {
            codec += 1;
            plan.push_row([
                TableCell::new("CHECK CODEC").tone(Tone::Queue),
                TableCell::new(short_hash).tone(Tone::Muted),
                TableCell::new("Direct Play compatibility").tone(Tone::Muted),
                TableCell::new(name.clone()),
            ]);
        }
        if cfg.dup_check.enabled && cfg.dup_check.scan_new_in_daemon {
            duplicate += 1;
            plan.push_row([
                TableCell::new("CHECK DUPLICATE").tone(Tone::Queue),
                TableCell::new(short_hash).tone(Tone::Muted),
                TableCell::new("Library and qB index").tone(Tone::Muted),
                TableCell::new(name.clone()),
            ]);
        }
        if cfg.skip_small_files.enabled && torrent.progress < 1.0 {
            small_files += 1;
            plan.push_row([
                TableCell::new("INSPECT SMALL FILES").tone(Tone::Queue),
                TableCell::new(short_hash).tone(Tone::Muted),
                TableCell::new("Priority policy").tone(Tone::Muted),
                TableCell::new(name),
            ]);
        }
    }
    print_cli_heading("READ-ONLY RECONCILIATION PLAN");
    print_cli_key_value("qBittorrent", cli_field(&version), Tone::Success);
    print_cli_key_value("Mode", "Read-only", Tone::Warning);
    println!();
    if archive + dead + codec + duplicate + small_files == 0 {
        print_cli_result(
            Tone::Muted,
            "empty",
            "No managed work is currently eligible",
        );
    } else {
        print_cli_table(&plan);
    }
    println!();
    print_cli_key_value(
        "Summary",
        format!(
            "{} torrents · {managed} managed · {archive} archive · {dead} dead signals · {codec} codec · {duplicate} duplicate · {small_files} small files",
            torrents.len()
        ),
        Tone::Primary,
    );
    print_cli_result(Tone::Success, "safe", "Side effects: none");
    Ok(())
}
