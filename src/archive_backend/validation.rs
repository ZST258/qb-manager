fn inferred_rclone_operation(description: &str) -> RcloneOperation {
    match description {
        "probe remote root"
        | "probe remote path"
        | "probe remote parent"
        | "create remote write probe"
        | "remove remote write probe" => RcloneOperation::Probe,
        "create remote directory" => RcloneOperation::IncompletePrepare,
        "upload payload" => RcloneOperation::IncompleteUpload,
        "verify uploaded payload" | "verify remote manifest summary" | "read archive marker" => {
            RcloneOperation::FinalVerify
        }
        _ => RcloneOperation::Command,
    }
}
fn needs_attention(detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(RcloneArchiveNeedsAttention::new(detail))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DirectoryMoveEvidence {
    native_success: bool,
    fallback: bool,
}

fn directory_move_evidence(output: &RcloneCommandOutput) -> DirectoryMoveEvidence {
    let mut evidence = DirectoryMoveEvidence::default();
    for bytes in [&output.stdout, &output.stderr] {
        for line in bytes.split(|byte| *byte == b'\n') {
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                continue;
            };
            let Some(message) = value.get("msg").and_then(serde_json::Value::as_str) else {
                continue;
            };
            evidence.native_success |= message == NATIVE_DIR_MOVE_SUCCESS;
            let normalized = message.to_ascii_lowercase();
            evidence.fallback |= normalized
                .contains(&DIR_MOVE_FALLBACK_FAILED.to_ascii_lowercase())
                || normalized.contains(&DIR_MOVE_FALLBACK_CANT.to_ascii_lowercase())
                || normalized.contains("fallback to file moves")
                || normalized.contains("falling back to file moves");
        }
    }
    evidence
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MarkerKind {
    Claim,
    Completion,
    Publish,
}

impl MarkerKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Claim => "archive claim marker",
            Self::Completion => "archive completion marker",
            Self::Publish => "archive native publish proof",
        }
    }

    const fn file_stem(self) -> &'static str {
        match self {
            Self::Claim => "claim-marker",
            Self::Completion => "completion-marker",
            Self::Publish => "publish-marker",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletionMarker {
    version: u8,
    kind: MarkerKind,
    job_id: String,
    manifest_digest_sha256: String,
    manifest_file_count: u64,
    manifest_total_bytes: u64,
    source_cleanup_sha256: String,
    final_relative_path: String,
}

impl CompletionMarker {
    fn new(
        kind: MarkerKind,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Self {
        Self {
            version: MARKER_VERSION,
            kind,
            job_id: request.job_id.clone(),
            manifest_digest_sha256: request.manifest.digest_sha256.to_ascii_lowercase(),
            manifest_file_count: request.manifest.file_count,
            manifest_total_bytes: request.manifest.total_bytes,
            source_cleanup_sha256: request.source_cleanup_sha256.to_ascii_lowercase(),
            final_relative_path: paths.final_relative.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RemoteSize {
    count: u64,
    bytes: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RemoteListEntry {
    name: String,
    is_dir: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RemoteObjectStat {
    size: i64,
    is_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransactionPathState {
    Absent,
    IncompleteOnly,
    FinalOnly,
    Conflicted,
}

struct RemoteTransactionPaths {
    final_relative: String,
    final_path: String,
    final_parent: String,
    final_leaf: String,
    final_claim: String,
    final_marker: String,
    final_publish: String,
    final_ignore: String,
    incomplete_path: String,
    incomplete_leaf: String,
    incomplete_claim: String,
    incomplete_marker: String,
    incomplete_ignore: String,
}

impl RemoteTransactionPaths {
    fn new(target: &RcloneTargetSnapshot, request: &RcloneArchiveRequest) -> Result<Self> {
        let final_relative = normalize_relative_remote_path(&request.final_relative_path)?;
        let final_path = remote_child(&target.remote_root, &final_relative);
        let final_parent_relative = relative_parent(&final_relative).unwrap_or_default();
        let final_parent = if final_parent_relative.is_empty() {
            target.remote_root.trim_end_matches('/').to_string()
        } else {
            remote_child(&target.remote_root, &final_parent_relative)
        };
        let final_leaf = final_relative
            .rsplit_once('/')
            .map_or(final_relative.as_str(), |(_, leaf)| leaf)
            .to_string();
        let incomplete_leaf = format!("{final_leaf}{INCOMPLETE_SUFFIX}");
        let incomplete_path = remote_child(&final_parent, &incomplete_leaf);
        let final_claim = remote_child(&final_path, CLAIM_MARKER);
        let final_marker = remote_child(&final_path, COMPLETION_MARKER);
        let final_publish = remote_child(&final_path, PUBLISH_MARKER);
        let final_ignore = remote_child(&final_path, IGNORE_MARKER);
        let incomplete_claim = remote_child(&incomplete_path, CLAIM_MARKER);
        let incomplete_marker = remote_child(&incomplete_path, COMPLETION_MARKER);
        let incomplete_ignore = remote_child(&incomplete_path, IGNORE_MARKER);
        Ok(Self {
            final_relative,
            final_path,
            final_parent,
            final_leaf,
            final_claim,
            final_marker,
            final_publish,
            final_ignore,
            incomplete_path,
            incomplete_leaf,
            incomplete_claim,
            incomplete_marker,
            incomplete_ignore,
        })
    }
}

enum SourceDescription {
    File {
        path: PathBuf,
        parent: PathBuf,
        basename: String,
    },
    Directory {
        path: PathBuf,
    },
}

impl SourceDescription {
    fn path(&self) -> &Path {
        match self {
            Self::File { path, .. } | Self::Directory { path } => path,
        }
    }
}

/// Validate source-root names that are reserved for rclone transaction markers. This is exposed
/// so the planner can reject an incompatible torrent before qBittorrent is detached.
pub fn validate_rclone_archive_source_names(source_path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source_path)
        .with_context(|| format!("inspect archive source {}", source_path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("archive source may not be a symbolic link");
    }
    if metadata.is_file() {
        let basename = source_path
            .file_name()
            .and_then(|value| value.to_str())
            .context("single-file archive source has no UTF-8 basename")?;
        if basename.chars().any(char::is_control) {
            bail!("single-file archive source basename contains a control character");
        }
        if is_reserved_marker_name(basename) {
            bail!("archive source filename conflicts with a reserved archive marker");
        }
        return Ok(());
    }
    if metadata.is_dir() {
        for marker in [
            IGNORE_MARKER,
            CLAIM_MARKER,
            COMPLETION_MARKER,
            PUBLISH_MARKER,
        ] {
            match fs::symlink_metadata(source_path.join(marker)) {
                Ok(_) => bail!("archive source contains a reserved archive marker at its root"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "inspect reserved archive marker in {}",
                            source_path.display()
                        )
                    })
                }
            }
        }
        return Ok(());
    }
    bail!("archive source must be a regular file or directory")
}

fn source_description(request: &RcloneArchiveRequest) -> Result<SourceDescription> {
    validate_rclone_archive_source_names(&request.source_path)?;
    let metadata = fs::symlink_metadata(&request.source_path)
        .with_context(|| format!("inspect archive source {}", request.source_path.display()))?;
    if metadata.is_file() {
        let basename = request
            .source_path
            .file_name()
            .and_then(|value| value.to_str())
            .context("single-file archive source has no UTF-8 basename")?
            .to_string();
        if request.manifest.file_count != 1 || request.manifest.total_bytes != metadata.len() {
            bail!("single-file source differs from its immutable manifest summary");
        }
        return Ok(SourceDescription::File {
            path: request.source_path.clone(),
            parent: request
                .source_path
                .parent()
                .context("single-file archive source has no parent")?
                .to_path_buf(),
            basename,
        });
    }
    if metadata.is_dir() {
        return Ok(SourceDescription::Directory {
            path: request.source_path.clone(),
        });
    }
    bail!("archive source must be a regular file or directory")
}

fn ensure_marker_matches(
    actual: &CompletionMarker,
    kind: MarkerKind,
    request: &RcloneArchiveRequest,
    paths: &RemoteTransactionPaths,
) -> Result<()> {
    let expected = CompletionMarker::new(kind, request, paths);
    if actual != &expected {
        bail!("remote archive marker belongs to a different archive transaction");
    }
    Ok(())
}

struct TemporaryInput {
    path: PathBuf,
}

impl TemporaryInput {
    fn create(kind: &str, contents: &[u8]) -> Result<Self> {
        let directory = std::env::temp_dir();
        for _ in 0..8 {
            let path = directory.join(format!(
                ".qb-manager-{kind}-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(contents).and_then(|_| file.sync_all()) {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(error).context("write temporary rclone input");
                    }
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("create temporary rclone input"),
            }
        }
        bail!("could not allocate a unique temporary rclone input")
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryInput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Verify the configured path against the current process mount namespace.
pub fn verify_live_rclone_mount(path: &Path) -> Result<VerifiedRcloneMount> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("inspect configured rclone mount {}", path.display()))?;
    if !metadata.is_dir() {
        bail!("configured rclone mount is not a directory");
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("canonicalize configured rclone mount {}", path.display()))?;
    let mountinfo = fs::read_to_string(MOUNTINFO_PATH).context("read /proc/self/mountinfo")?;
    verify_rclone_mount_from_mountinfo(&canonical, &mountinfo)
}

/// Pure mountinfo parser used by diagnostics and unit tests.
pub fn verify_rclone_mount_from_mountinfo(
    checked_path: &Path,
    mountinfo: &str,
) -> Result<VerifiedRcloneMount> {
    if !checked_path.is_absolute() {
        bail!("rclone mount check path must be absolute");
    }
    let mut best: Option<PathBuf> = None;
    for line in mountinfo.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let separator = fields
            .iter()
            .position(|field| *field == "-")
            .context("malformed /proc/self/mountinfo entry")?;
        if separator < 6 || fields.len() <= separator + 2 {
            bail!("malformed /proc/self/mountinfo entry");
        }
        if fields[separator + 1] != RCLONE_FS_TYPE {
            continue;
        }
        let mount_point = decode_mountinfo_path(fields[4])?;
        if checked_path.starts_with(&mount_point)
            && best.as_ref().is_none_or(|current| {
                mount_point.components().count() > current.components().count()
            })
        {
            best = Some(mount_point);
        }
    }
    let mount_point = best.with_context(|| {
        format!(
            "{} is not under a live fuse.rclone mount in this process namespace",
            checked_path.display()
        )
    })?;
    Ok(VerifiedRcloneMount {
        checked_path: checked_path.to_path_buf(),
        mount_point,
        fs_type: RCLONE_FS_TYPE.to_string(),
    })
}

fn decode_mountinfo_path(value: &str) -> Result<PathBuf> {
    let input = value.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'\\' {
            if index + 3 >= input.len()
                || !input[index + 1..=index + 3]
                    .iter()
                    .all(|byte| matches!(byte, b'0'..=b'7'))
            {
                bail!("invalid mountinfo path escape");
            }
            let byte = (input[index + 1] - b'0') * 64
                + (input[index + 2] - b'0') * 8
                + (input[index + 3] - b'0');
            decoded.push(byte);
            index += 4;
        } else {
            decoded.push(input[index]);
            index += 1;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let decoded = String::from_utf8(decoded).context("mountinfo path is not UTF-8")?;
        Ok(PathBuf::from(decoded))
    }
}

fn validate_target(target: &RcloneTargetSnapshot) -> Result<()> {
    if target.library_id.trim().is_empty() {
        bail!("rclone library id may not be empty");
    }
    if !target.mount_path.is_absolute() {
        bail!("rclone mount path must be absolute");
    }
    if target.rclone_binary.as_os_str().is_empty() {
        bail!("rclone binary may not be empty");
    }
    if target.rclone_config.as_os_str().is_empty() {
        bail!("rclone config path may not be empty");
    }
    validate_named_remote(&target.remote_root, "remote root")?;
    Ok(())
}

fn validate_named_remote<'a>(value: &'a str, label: &str) -> Result<(&'a str, &'a str)> {
    let (remote_name, path) = value
        .split_once(':')
        .with_context(|| format!("rclone {label} must be a named remote such as Google:media"))?;
    let mut remote_name_bytes = remote_name.bytes();
    if !remote_name_bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || !remote_name_bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!("rclone remote root must use a safe named remote");
    }
    if value.chars().any(char::is_control) {
        bail!("rclone {label} contains a control character");
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|component| matches!(component, "." | ".."))
    {
        bail!("rclone {label} contains an unsafe path");
    }
    Ok((remote_name, path))
}

fn named_remote_name(value: &str) -> Option<&str> {
    value.split_once(':').map(|(name, _)| name)
}

fn validate_options(options: &RcloneArchiveOptions) -> Result<()> {
    if options.transfers == 0
        || options.checkers == 0
        || options.multi_thread_streams == 0
        || options.command_timeout_secs == 0
    {
        bail!("rclone concurrency and timeout options must be greater than zero");
    }
    Ok(())
}

fn validate_request(request: &RcloneArchiveRequest) -> Result<()> {
    if request.job_id.is_empty()
        || request.job_id.len() > 128
        || !request
            .job_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!("archive job id contains unsupported characters");
    }
    if request.manifest.digest_sha256.len() != 64
        || !request
            .manifest
            .digest_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("manifest digest must be a 64-character SHA-256 hex digest");
    }
    if request.manifest.file_count == 0 {
        bail!("archive manifest may not be empty");
    }
    if request.source_cleanup_sha256.len() != 64
        || !request
            .source_cleanup_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("source cleanup digest must be a 64-character SHA-256 hex digest");
    }
    if !request.source_path.is_absolute() {
        bail!("archive source path must be absolute");
    }
    normalize_relative_remote_path(&request.final_relative_path)?;
    Ok(())
}

fn normalize_relative_remote_path(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        bail!("final remote path must be a non-empty relative path");
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => {
                let value = value.to_str().context("final remote path must be UTF-8")?;
                if value.chars().any(char::is_control) {
                    bail!("final remote path contains a control character");
                }
                parts.push(value);
            }
            _ => bail!("final remote path contains an unsafe component"),
        }
    }
    let leaf = parts
        .last()
        .context("final remote path must contain a normal component")?;
    if leaf.to_ascii_lowercase().ends_with(INCOMPLETE_SUFFIX) || is_reserved_marker_name(leaf) {
        bail!("final remote path conflicts with qb-manager's incomplete publish protocol");
    }
    Ok(parts.join("/"))
}

fn relative_parent(relative: &str) -> Option<String> {
    relative
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
}

fn remote_child(parent: &str, child: &str) -> String {
    if parent.ends_with(':') || parent.ends_with('/') {
        format!("{parent}{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn is_reserved_marker_name(value: &str) -> bool {
    [
        IGNORE_MARKER,
        CLAIM_MARKER,
        COMPLETION_MARKER,
        PUBLISH_MARKER,
    ]
    .into_iter()
    .any(|marker| value.eq_ignore_ascii_case(marker))
}

fn push_reserved_marker_excludes(
    args: &mut Vec<OsString>,
    publish_protocol: RclonePublishProtocol,
) {
    let markers: &[&str] = match publish_protocol {
        RclonePublishProtocol::CopyMarkerV1 => &[CLAIM_MARKER, COMPLETION_MARKER],
        RclonePublishProtocol::IncompleteRenameV2 => &[
            IGNORE_MARKER,
            CLAIM_MARKER,
            COMPLETION_MARKER,
            PUBLISH_MARKER,
        ],
    };
    for marker in markers {
        args.push(OsString::from("--exclude"));
        args.push(OsString::from(format!("/{marker}")));
    }
}

fn remote_parent(remote: &str) -> Option<String> {
    let colon = remote.find(':')?;
    let slash = remote.rfind('/')?;
    if slash <= colon {
        return Some(remote[..=colon].to_string());
    }
    Some(remote[..slash].to_string())
}

fn sanitize_diagnostic(value: &str, known_values: &[&str]) -> String {
    let mut sanitized = value.to_string();
    for secret in known_values
        .iter()
        .copied()
        .filter(|value| !value.is_empty())
    {
        sanitized = sanitized.replace(secret, "<redacted>");
    }
    let sensitive = sensitive_value_regex();
    sanitized = sensitive
        .replace_all(&sanitized, "$1$2<redacted>")
        .into_owned();
    sanitized = bearer_regex()
        .replace_all(&sanitized, "Bearer <redacted>")
        .into_owned();
    sanitized = url_userinfo_regex()
        .replace_all(&sanitized, "://<redacted>@")
        .into_owned();
    let mut bytes = sanitized.into_bytes();
    if bytes.len() > MAX_DIAGNOSTIC_BYTES {
        bytes.truncate(MAX_DIAGNOSTIC_BYTES);
        while std::str::from_utf8(&bytes).is_err() {
            bytes.pop();
        }
        bytes.extend_from_slice(b"...[truncated]");
    }
    String::from_utf8(bytes).unwrap_or_else(|_| "invalid diagnostic output".to_string())
}

fn sensitive_value_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)\b(token|password|passwd|secret|api[_-]?key|authorization|credential)\b(\s*[:=]\s*)([^\s,;]+)",
        )
        .expect("valid sensitive-value regex")
    })
}

fn bearer_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").expect("valid bearer regex")
    })
}

fn url_userinfo_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"://[^/@\s]+@").expect("valid URL userinfo regex"))
}
