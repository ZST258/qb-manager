use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub const CATALOG_VERSION: u32 = 1;
pub const DEFAULT_LOCAL_INDEX_INTERVAL_SECS: u64 = 30 * 60;
pub const DEFAULT_RCLONE_INDEX_INTERVAL_SECS: u64 = 60 * 60;
pub const DEFAULT_RCLONE_TRANSFERS: u32 = 1;
pub const DEFAULT_RCLONE_CHECKERS: u32 = 2;
pub const DEFAULT_RCLONE_MULTI_THREAD_STREAMS: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryCatalog {
    pub catalog_version: u32,
    pub revision: u64,
    pub assignment_epoch: u64,
    pub active_library: String,
    pub libraries: Vec<Library>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Library {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub archive_enabled: bool,
    pub index_interval_secs: u64,
    #[serde(flatten)]
    pub backend: LibraryBackend,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LibraryBackend {
    Local {
        root: PathBuf,
    },
    RcloneMount {
        mount_path: PathBuf,
        remote_root: String,
        rclone_config: PathBuf,
        rclone_binary: PathBuf,
        #[serde(default = "default_rclone_transfers")]
        transfers: u32,
        #[serde(default = "default_rclone_checkers")]
        checkers: u32,
        #[serde(default = "default_rclone_multi_thread_streams")]
        multi_thread_streams: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryKind {
    Local,
    RcloneMount,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawLibrary {
    Local(RawLocalLibrary),
    RcloneMount(RawRcloneLibrary),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocalLibrary {
    id: String,
    name: String,
    enabled: bool,
    archive_enabled: bool,
    #[serde(default = "default_local_index_interval")]
    index_interval_secs: u64,
    kind: LocalMarker,
    root: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRcloneLibrary {
    id: String,
    name: String,
    enabled: bool,
    archive_enabled: bool,
    #[serde(default = "default_rclone_index_interval")]
    index_interval_secs: u64,
    kind: RcloneMountMarker,
    mount_path: PathBuf,
    remote_root: String,
    rclone_config: PathBuf,
    rclone_binary: PathBuf,
    #[serde(default = "default_rclone_transfers")]
    transfers: u32,
    #[serde(default = "default_rclone_checkers")]
    checkers: u32,
    #[serde(default = "default_rclone_multi_thread_streams")]
    multi_thread_streams: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LocalMarker {
    Local,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RcloneMountMarker {
    RcloneMount,
}

impl<'de> Deserialize<'de> for Library {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match RawLibrary::deserialize(deserializer)? {
            RawLibrary::Local(raw) => {
                let _ = raw.kind;
                Ok(Self {
                    id: raw.id,
                    name: raw.name,
                    enabled: raw.enabled,
                    archive_enabled: raw.archive_enabled,
                    index_interval_secs: raw.index_interval_secs,
                    backend: LibraryBackend::Local { root: raw.root },
                })
            }
            RawLibrary::RcloneMount(raw) => {
                let _ = raw.kind;
                Ok(Self {
                    id: raw.id,
                    name: raw.name,
                    enabled: raw.enabled,
                    archive_enabled: raw.archive_enabled,
                    index_interval_secs: raw.index_interval_secs,
                    backend: LibraryBackend::RcloneMount {
                        mount_path: raw.mount_path,
                        remote_root: raw.remote_root,
                        rclone_config: raw.rclone_config,
                        rclone_binary: raw.rclone_binary,
                        transfers: raw.transfers,
                        checkers: raw.checkers,
                        multi_thread_streams: raw.multi_thread_streams,
                    },
                })
            }
        }
    }
}

impl LibraryCatalog {
    pub fn legacy_local(
        id: impl Into<String>,
        name: impl Into<String>,
        root: impl Into<PathBuf>,
    ) -> Self {
        let id = id.into();
        Self {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: id.clone(),
            libraries: vec![Library {
                id,
                name: name.into(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local { root: root.into() },
            }],
        }
    }

    pub fn find(&self, id: &str) -> Option<&Library> {
        self.libraries.iter().find(|library| library.id == id)
    }

    pub fn active(&self) -> Option<&Library> {
        self.find(&self.active_library)
    }

    pub fn validate(&self, download_dir: &Path) -> Result<()> {
        if self.catalog_version != CATALOG_VERSION {
            bail!(
                "unsupported catalog_version {}; expected {CATALOG_VERSION}",
                self.catalog_version
            );
        }

        let download_dir = checked_absolute_path(download_dir, "download_dir")?;
        let mut ids = HashSet::with_capacity(self.libraries.len());
        let mut roots = Vec::with_capacity(self.libraries.len());

        for library in &self.libraries {
            library.validate()?;
            if !ids.insert(library.id.as_str()) {
                bail!("duplicate library id {:?}", library.id);
            }

            let root =
                checked_absolute_path(library.root(), &format!("library {} root", library.id))?;
            if paths_overlap(&root, &download_dir) {
                bail!(
                    "library {} root {} overlaps download_dir {}",
                    library.id,
                    root.display(),
                    download_dir.display()
                );
            }
            roots.push((library.id.as_str(), root));
        }

        for (index, (left_id, left_root)) in roots.iter().enumerate() {
            for (right_id, right_root) in roots.iter().skip(index + 1) {
                if paths_overlap(left_root, right_root) {
                    bail!(
                        "library roots overlap: {} ({}) and {} ({})",
                        left_id,
                        left_root.display(),
                        right_id,
                        right_root.display()
                    );
                }
            }
        }

        let active = self.find(&self.active_library).with_context(|| {
            format!(
                "active_library {:?} does not reference a configured library",
                self.active_library
            )
        })?;
        if !active.enabled || !active.archive_enabled {
            bail!(
                "active_library {:?} must be enabled and archive-enabled",
                self.active_library
            );
        }
        Ok(())
    }
}

impl Library {
    pub fn kind(&self) -> LibraryKind {
        self.backend.kind()
    }

    pub fn root(&self) -> &Path {
        self.backend.root()
    }

    fn validate(&self) -> Result<()> {
        if !is_lowercase_slug(&self.id) {
            bail!(
                "library id {:?} must be a lowercase slug containing only a-z, 0-9 and single hyphens",
                self.id
            );
        }
        if self.name.trim().is_empty() {
            bail!("library {} name must not be empty", self.id);
        }
        if self.name.trim() != self.name {
            bail!(
                "library {} name must not have surrounding whitespace",
                self.id
            );
        }
        if self.index_interval_secs == 0 {
            bail!("library {} index_interval_secs must be >= 1", self.id);
        }

        match &self.backend {
            LibraryBackend::Local { root } => {
                checked_absolute_path(root, &format!("library {} root", self.id))?;
            }
            LibraryBackend::RcloneMount {
                mount_path,
                remote_root,
                rclone_config,
                rclone_binary,
                transfers,
                checkers,
                multi_thread_streams,
            } => {
                checked_absolute_path(mount_path, &format!("library {} mount_path", self.id))?;
                checked_absolute_path(
                    rclone_config,
                    &format!("library {} rclone_config", self.id),
                )?;
                checked_absolute_path(
                    rclone_binary,
                    &format!("library {} rclone_binary", self.id),
                )?;
                validate_remote_root(remote_root, &self.id)?;
                if *transfers == 0 || *checkers == 0 || *multi_thread_streams == 0 {
                    bail!(
                        "library {} rclone transfers, checkers and multi_thread_streams must be >= 1",
                        self.id
                    );
                }
            }
        }
        Ok(())
    }
}

impl LibraryBackend {
    pub fn kind(&self) -> LibraryKind {
        match self {
            Self::Local { .. } => LibraryKind::Local,
            Self::RcloneMount { .. } => LibraryKind::RcloneMount,
        }
    }

    pub fn root(&self) -> &Path {
        match self {
            Self::Local { root } => root,
            Self::RcloneMount { mount_path, .. } => mount_path,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CatalogStore {
    path: PathBuf,
    lock_path: PathBuf,
}

impl CatalogStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let lock_path = lock_path_for(&path);
        Self { path, lock_path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn load(&self, download_dir: &Path) -> Result<LibraryCatalog> {
        let lock = self.open_lock()?;
        FileExt::lock_shared(&lock)
            .with_context(|| format!("lock catalog {} for reading", self.lock_path.display()))?;
        let catalog = self.load_unlocked(download_dir);
        FileExt::unlock(&lock).with_context(|| {
            format!("unlock catalog {} after reading", self.lock_path.display())
        })?;
        catalog
    }

    /// Read the catalog without creating or changing any lock file or parent directory.
    ///
    /// Writers replace the complete catalog with an atomic rename, so a pure read-only command
    /// can safely observe either the old file or the new file without taking the advisory lock.
    /// This entry point is intentionally separate from [`Self::load`]: callers promising zero
    /// filesystem writes must not run `open_lock`, chmod, or ownership repair as a side effect.
    pub fn load_read_only(&self, download_dir: &Path) -> Result<LibraryCatalog> {
        self.load_unlocked(download_dir)
    }

    /// Run a read-side operation while the catalog remains stable. This is used to couple a
    /// catalog route decision with a separate durable-state transaction: writers cannot switch
    /// the active library between validation and the SQLite compare-and-swap.
    pub fn with_locked_catalog<T, F>(&self, download_dir: &Path, read: F) -> Result<T>
    where
        F: FnOnce(&LibraryCatalog) -> Result<T>,
    {
        let lock = self.open_lock()?;
        FileExt::lock_shared(&lock)
            .with_context(|| format!("lock catalog {} for reading", self.lock_path.display()))?;
        let result = self
            .load_unlocked(download_dir)
            .and_then(|catalog| read(&catalog));
        FileExt::unlock(&lock).with_context(|| {
            format!(
                "unlock catalog {} after locked read",
                self.lock_path.display()
            )
        })?;
        result
    }

    pub fn create(&self, catalog: &LibraryCatalog, download_dir: &Path) -> Result<LibraryCatalog> {
        let lock = self.open_lock()?;
        FileExt::lock_exclusive(&lock).with_context(|| {
            format!(
                "lock catalog {} for initial creation",
                self.lock_path.display()
            )
        })?;

        let result = (|| {
            if self.path.exists() {
                bail!(
                    "library catalog {} already exists; refusing to overwrite",
                    self.path.display()
                );
            }
            catalog.validate(download_dir)?;
            self.write_atomic(catalog)?;
            Ok(catalog.clone())
        })();

        FileExt::unlock(&lock).with_context(|| {
            format!(
                "unlock catalog {} after initial creation",
                self.lock_path.display()
            )
        })?;
        result
    }

    pub fn update<F>(&self, download_dir: &Path, update: F) -> Result<LibraryCatalog>
    where
        F: FnOnce(&mut LibraryCatalog) -> Result<()>,
    {
        let lock = self.open_lock()?;
        FileExt::lock_exclusive(&lock)
            .with_context(|| format!("lock catalog {} for update", self.lock_path.display()))?;

        let result = (|| {
            let mut catalog = self.load_unlocked(download_dir)?;
            let next_revision = catalog
                .revision
                .checked_add(1)
                .context("library catalog revision overflow")?;
            update(&mut catalog)?;
            catalog.revision = next_revision;
            catalog.validate(download_dir)?;
            self.write_atomic(&catalog)?;
            Ok(catalog)
        })();

        FileExt::unlock(&lock)
            .with_context(|| format!("unlock catalog {} after update", self.lock_path.display()))?;
        result
    }

    fn load_unlocked(&self, download_dir: &Path) -> Result<LibraryCatalog> {
        let raw = fs::read_to_string(&self.path)
            .with_context(|| format!("read library catalog {}", self.path.display()))?;
        let catalog: LibraryCatalog = serde_yaml::from_str(&raw)
            .with_context(|| format!("parse library catalog {}", self.path.display()))?;
        catalog.validate(download_dir)?;
        Ok(catalog)
    }

    fn open_lock(&self) -> Result<File> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("create catalog directory {}", parent.display()))?;

        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(&self.lock_path)
            .with_context(|| format!("open catalog lock {}", self.lock_path.display()))?;
        set_private_permissions(&self.lock_path, None)?;
        let parent_metadata = fs::metadata(parent).ok();
        preserve_ownership(&self.lock_path, parent_metadata.as_ref())?;
        Ok(lock)
    }

    fn write_atomic(&self, catalog: &LibraryCatalog) -> Result<()> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("libraries.yaml");
        let temp_path = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4().simple()));
        let prior_metadata = fs::metadata(&self.path).ok();
        let parent_metadata = fs::metadata(parent).ok();
        let bytes = serde_yaml::to_string(catalog).context("serialize library catalog")?;

        let result = (|| -> Result<()> {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(private_mode(prior_metadata.as_ref()));
            }
            let mut file = options
                .open(&temp_path)
                .with_context(|| format!("create temporary catalog {}", temp_path.display()))?;
            set_private_permissions(&temp_path, prior_metadata.as_ref())?;
            preserve_ownership(
                &temp_path,
                prior_metadata.as_ref().or(parent_metadata.as_ref()),
            )?;
            file.write_all(bytes.as_bytes())
                .with_context(|| format!("write temporary catalog {}", temp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("sync temporary catalog {}", temp_path.display()))?;
            fs::rename(&temp_path, &self.path).with_context(|| {
                format!(
                    "replace library catalog {} with {}",
                    self.path.display(),
                    temp_path.display()
                )
            })?;
            File::open(parent)
                .with_context(|| format!("open catalog directory {}", parent.display()))?
                .sync_all()
                .with_context(|| format!("sync catalog directory {}", parent.display()))?;
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }
}

fn is_lowercase_slug(value: &str) -> bool {
    !value.is_empty()
        && value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn checked_absolute_path(path: &Path, field: &str) -> Result<PathBuf> {
    if !path.is_absolute() || path == Path::new("/") {
        bail!("{field} must be an absolute, non-root path");
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => bail!("{field} must not contain '..'"),
        }
    }
    if normalized == Path::new("/") {
        bail!("{field} must be an absolute, non-root path");
    }
    Ok(normalized)
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

fn validate_remote_root(remote_root: &str, id: &str) -> Result<()> {
    if remote_root.trim() != remote_root || remote_root.is_empty() {
        bail!("library {id} remote_root is required and must not have surrounding whitespace");
    }
    let Some((remote, path)) = remote_root.split_once(':') else {
        bail!("library {id} remote_root must use rclone remote:path syntax");
    };
    let mut bytes = remote.bytes();
    if !bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!(
            "library {id} remote_root must start with an ASCII letter or digit and use only letters, digits, '_', '-' or '.' in the remote name"
        );
    }
    if remote_root.chars().any(char::is_control) {
        bail!("library {id} remote_root must not contain control characters");
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|component| matches!(component, "." | ".."))
    {
        bail!(
            "library {id} remote_root path must be relative and must not contain traversal components"
        );
    }
    Ok(())
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

const fn default_local_index_interval() -> u64 {
    DEFAULT_LOCAL_INDEX_INTERVAL_SECS
}

const fn default_rclone_index_interval() -> u64 {
    DEFAULT_RCLONE_INDEX_INTERVAL_SECS
}

const fn default_rclone_transfers() -> u32 {
    DEFAULT_RCLONE_TRANSFERS
}

const fn default_rclone_checkers() -> u32 {
    DEFAULT_RCLONE_CHECKERS
}

const fn default_rclone_multi_thread_streams() -> u32 {
    DEFAULT_RCLONE_MULTI_THREAD_STREAMS
}

#[cfg(unix)]
fn private_mode(metadata: Option<&fs::Metadata>) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata
        .map(|metadata| (metadata.permissions().mode() & 0o100) | 0o600)
        .unwrap_or(0o600)
}

#[cfg(not(unix))]
fn private_mode(_metadata: Option<&fs::Metadata>) -> u32 {
    0
}

#[cfg(unix)]
fn set_private_permissions(path: &Path, metadata: Option<&fs::Metadata>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let desired = private_mode(metadata);
    if fs::metadata(path)?.permissions().mode() & 0o777 != desired {
        fs::set_permissions(path, fs::Permissions::from_mode(desired))
            .with_context(|| format!("set private permissions on {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path, _metadata: Option<&fs::Metadata>) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn preserve_ownership(path: &Path, metadata: Option<&fs::Metadata>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Some(metadata) = metadata else {
        return Ok(());
    };
    let current = fs::symlink_metadata(path)
        .with_context(|| format!("inspect ownership of {}", path.display()))?;
    if current.uid() == metadata.uid() && current.gid() == metadata.gid() {
        return Ok(());
    }
    match std::os::unix::fs::chown(path, Some(metadata.uid()), Some(metadata.gid())) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("preserve ownership of {}", path.display()))
        }
    }
}

#[cfg(not(unix))]
fn preserve_ownership(_path: &Path, _metadata: Option<&fs::Metadata>) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
catalog_version: 1
revision: 7
assignment_epoch: 2
active_library: local-main
libraries:
  - id: local-main
    name: Main Library
    enabled: true
    archive_enabled: true
    kind: local
    root: /media/local
  - id: cloud-backup
    name: Cloud Backup
    enabled: true
    archive_enabled: true
    kind: rclone_mount
    mount_path: /media/cloud
    remote_root: "google:media"
    rclone_config: /etc/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
"#;

    fn valid_catalog() -> LibraryCatalog {
        serde_yaml::from_str(VALID).unwrap()
    }

    #[test]
    fn parses_strict_catalog_and_backend_defaults() {
        let catalog = valid_catalog();
        catalog.validate(Path::new("/downloads")).unwrap();
        assert_eq!(catalog.active().unwrap().id, "local-main");
        assert_eq!(catalog.find("missing"), None);
        assert_eq!(
            catalog.find("local-main").unwrap().index_interval_secs,
            DEFAULT_LOCAL_INDEX_INTERVAL_SECS
        );
        let cloud = catalog.find("cloud-backup").unwrap();
        assert_eq!(cloud.kind(), LibraryKind::RcloneMount);
        assert_eq!(cloud.root(), Path::new("/media/cloud"));
        assert_eq!(
            cloud.index_interval_secs,
            DEFAULT_RCLONE_INDEX_INTERVAL_SECS
        );
        let LibraryBackend::RcloneMount {
            transfers,
            checkers,
            multi_thread_streams,
            ..
        } = &cloud.backend
        else {
            panic!("expected rclone backend");
        };
        assert_eq!((*transfers, *checkers, *multi_thread_streams), (1, 2, 1));
    }

    #[test]
    fn rejects_unknown_fields_and_versions() {
        let unknown = VALID.replace("revision: 7", "revision: 7\nunknown: true");
        assert!(serde_yaml::from_str::<LibraryCatalog>(&unknown).is_err());
        let unknown_entry = VALID.replace(
            "    root: /media/local",
            "    root: /media/local\n    typo: true",
        );
        assert!(serde_yaml::from_str::<LibraryCatalog>(&unknown_entry).is_err());

        let mut catalog = valid_catalog();
        catalog.catalog_version = 2;
        assert!(catalog.validate(Path::new("/downloads")).is_err());
    }

    #[test]
    fn validates_ids_active_library_and_overlaps() {
        let mut catalog = valid_catalog();
        catalog.libraries[0].id = "Not_A_Slug".to_string();
        assert!(catalog.validate(Path::new("/downloads")).is_err());

        let mut catalog = valid_catalog();
        catalog.active_library = "cloud-backup".to_string();
        catalog.libraries[1].enabled = false;
        assert!(catalog.validate(Path::new("/downloads")).is_err());

        let mut catalog = valid_catalog();
        catalog.libraries[1].backend = LibraryBackend::Local {
            root: PathBuf::from("/media/local/nested"),
        };
        assert!(catalog.validate(Path::new("/downloads")).is_err());

        let catalog = valid_catalog();
        assert!(catalog
            .validate(Path::new("/media/local/incoming"))
            .is_err());
    }

    #[test]
    fn validates_rclone_fields_and_limits() {
        let mut catalog = valid_catalog();
        let LibraryBackend::RcloneMount { remote_root, .. } = &mut catalog.libraries[1].backend
        else {
            panic!("expected rclone backend");
        };
        *remote_root = String::new();
        assert!(catalog.validate(Path::new("/downloads")).is_err());

        for unsafe_root in ["-config:media", ".hidden:media", "google:me\ndia"] {
            let mut catalog = valid_catalog();
            let LibraryBackend::RcloneMount { remote_root, .. } = &mut catalog.libraries[1].backend
            else {
                panic!("expected rclone backend");
            };
            *remote_root = unsafe_root.to_string();
            assert!(catalog.validate(Path::new("/downloads")).is_err());
        }

        let mut catalog = valid_catalog();
        let LibraryBackend::RcloneMount { transfers, .. } = &mut catalog.libraries[1].backend
        else {
            panic!("expected rclone backend");
        };
        *transfers = 0;
        assert!(catalog.validate(Path::new("/downloads")).is_err());
    }

    #[test]
    fn atomic_update_increments_revision_and_preserves_invalid_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libraries.yaml");
        fs::write(&path, VALID).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let store = CatalogStore::new(&path);

        let updated = store
            .update(Path::new("/downloads"), |catalog| {
                catalog.active_library = "cloud-backup".to_string();
                Ok(())
            })
            .unwrap();
        assert_eq!(updated.revision, 8);
        assert_eq!(store.load(Path::new("/downloads")).unwrap(), updated);
        assert_eq!(
            store.lock_path(),
            Path::new(&format!("{}.lock", path.display()))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(store.lock_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let before = fs::read(&path).unwrap();
        assert!(store
            .update(Path::new("/downloads"), |catalog| {
                catalog.active_library = "missing".to_string();
                Ok(())
            })
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), before);

        assert!(store
            .update(Path::new("/downloads"), |_catalog| bail!("cancelled"))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn read_only_load_does_not_create_or_repair_a_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libraries.yaml");
        fs::write(&path, VALID).unwrap();
        let before = fs::read(&path).unwrap();
        let store = CatalogStore::new(&path);
        assert!(!store.lock_path().exists());

        let catalog = store.load_read_only(Path::new("/downloads")).unwrap();

        assert_eq!(catalog.revision, 7);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!store.lock_path().exists());
    }

    #[test]
    fn creates_legacy_catalog_once_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libraries.yaml");
        let store = CatalogStore::new(&path);
        let catalog =
            LibraryCatalog::legacy_local("legacy-local", "Legacy Library", "/media/legacy");

        let created = store.create(&catalog, Path::new("/downloads")).unwrap();
        assert_eq!(created.revision, 1);
        assert_eq!(created.assignment_epoch, 0);
        assert_eq!(created.active().unwrap().root(), Path::new("/media/legacy"));
        assert_eq!(store.load(Path::new("/downloads")).unwrap(), catalog);
        assert!(store.create(&catalog, Path::new("/downloads")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
