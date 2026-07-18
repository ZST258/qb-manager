//! MP4/MOV container optimize for Edge Direct Play:
//! - moov atom at front (`+faststart`)
//! - map primary video+audio only
//! - conditional timestamp fix
//!
//! Copy remux only (no re-encode). Safe to run only after torrent is removed from qB.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaststartAction {
    Skipped,
    Remuxed,
    Failed,
}

/// A per-file lifecycle update emitted while a tree is processed.
///
/// Observers may be called concurrently when `runtime.remux_concurrency` is greater than one.
/// `completed` is the number of files whose `Finished` event has already been emitted, including
/// the current file for a `Finished` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaststartEventKind {
    Started,
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaststartEvent {
    pub kind: FaststartEventKind,
    pub completed: usize,
    pub total: usize,
    pub path: PathBuf,
    pub action: Option<FaststartAction>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FileResult {
    pub path: PathBuf,
    pub action: FaststartAction,
    pub detail: String,
}

#[derive(Debug, Default, Clone)]
pub struct FaststartSummary {
    pub total: usize,
    pub skipped: usize,
    pub remuxed: usize,
    pub failed: usize,
    pub results: Vec<FileResult>,
}

impl FaststartSummary {
    pub fn merge_file(&mut self, r: FileResult) {
        self.total += 1;
        match r.action {
            FaststartAction::Skipped => self.skipped += 1,
            FaststartAction::Remuxed => self.remuxed += 1,
            FaststartAction::Failed => self.failed += 1,
        }
        self.results.push(r);
    }

    pub fn exit_code(&self) -> i32 {
        if self.failed > 0 {
            2
        } else {
            0
        }
    }
}

#[derive(Debug, Clone)]
struct StreamInfo {
    need_faststart: bool,
    need_map: bool,
    need_ts_fix: bool,
    video_count: usize,
    audio_count: usize,
    start_time: Option<f64>,
}

fn is_target_ext(path: &Path, exts: &[String]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = format!(".{}", e.to_ascii_lowercase());
            exts.iter().any(|x| x == &e)
        })
        .unwrap_or(false)
}

/// True if `moov` appears in the first `probe_bytes` of the file.
pub fn moov_in_head(path: &Path, probe_bytes: usize) -> Result<bool> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = vec![0u8; probe_bytes.clamp(64, 8 * 1024 * 1024)];
    let n = f.read(&mut buf)?;
    Ok(find_fourcc(&buf[..n], b"moov"))
}

fn find_fourcc(data: &[u8], tag: &[u8; 4]) -> bool {
    if data.len() < 8 {
        return false;
    }
    data.windows(4).any(|w| w == tag)
}

fn probe_streams(cfg: &Config, path: &Path) -> Result<StreamInfo> {
    let ffprobe = if cfg.codec_check.ffprobe_path.trim().is_empty() {
        "ffprobe"
    } else {
        cfg.codec_check.ffprobe_path.trim()
    };
    let mut command = Command::new(ffprobe);
    command.args([
        "-v",
        "error",
        "-show_entries",
        "format=start_time:stream=index,codec_type,codec_name,disposition",
        "-of",
        "json",
        path.to_str().context("path utf8")?,
    ]);
    let output = crate::command::output_with_timeout(
        &mut command,
        Duration::from_secs(cfg.faststart.probe_timeout_secs),
    )
    .with_context(|| format!("run {ffprobe}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = crate::security::redact_diagnostic(stderr.trim(), &[]);
        bail!("ffprobe exit {}: {}", output.status, stderr);
    }
    let v: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("parse ffprobe json")?;

    let start_time = v
        .get("format")
        .and_then(|f| f.get("start_time"))
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse::<f64>().ok());

    let streams = v
        .get("streams")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();

    let mut video_main = 0usize;
    let mut audio = 0usize;
    let mut has_attached_pic = false;
    let mut extra_video = false;

    for s in &streams {
        let ctype = s
            .get("codec_type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let cname = s
            .get("codec_name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let attached = s
            .get("disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0)
            == 1;

        match ctype.as_str() {
            "video" => {
                if attached || cname == "mjpeg" || cname == "png" {
                    has_attached_pic = true;
                    extra_video = true;
                } else {
                    video_main += 1;
                }
            }
            "audio" => audio += 1,
            _ => {}
        }
    }

    let need_map = cfg.faststart.map_primary_av_only
        && (video_main != 1 || audio != 1 || has_attached_pic || extra_video);

    let need_ts_fix = if cfg.faststart.fix_timestamps_if_needed {
        match start_time {
            Some(t) if t.abs() > 0.05 => true,
            None => false,
            _ => false,
        }
    } else {
        false
    };

    let probe_bytes = cfg.faststart.probe_bytes.max(64) as usize;
    let need_faststart = if cfg.faststart.only_if_needed {
        !moov_in_head(path, probe_bytes)?
    } else {
        true
    };

    Ok(StreamInfo {
        need_faststart,
        need_map,
        need_ts_fix,
        video_count: video_main,
        audio_count: audio,
        start_time,
    })
}

fn collect_targets(root: &Path, exts: &[String]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    if root.is_file() {
        if is_target_ext(root, exts) {
            out.push(root.to_path_buf());
        }
        return Ok(out);
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, path = %dir.display(), "faststart: read_dir failed");
                continue;
            }
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let ft = match ent.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() && is_target_ext(&p, exts) {
                // skip our own temp remux outputs
                if p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.starts_with(".qb-manager-faststart."))
                    .unwrap_or(false)
                {
                    continue;
                }
                out.push(p);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn reserve_tmp_path(src: &Path) -> Result<PathBuf> {
    let name = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("video.mp4");
    for _ in 0..16 {
        let id = uuid::Uuid::new_v4().simple();
        let path = src.with_file_name(format!(".qb-manager-faststart.{id}.{name}"));
        match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(file) => {
                file.sync_all()?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reserve faststart output {}", path.display()))
            }
        }
    }
    bail!("could not reserve a unique faststart output after 16 attempts")
}

fn run_ffmpeg_remux(cfg: &Config, src: &Path, dst: &Path, fix_ts: bool) -> Result<()> {
    let ffmpeg = cfg.faststart.ffmpeg_path.trim();
    if ffmpeg.is_empty() {
        bail!("faststart.ffmpeg_path is empty");
    }

    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if fix_ts {
        args.push("-fflags".into());
        args.push("+genpts".into());
    }
    args.push("-i".into());
    args.push(src.to_string_lossy().into_owned());
    if cfg.faststart.map_primary_av_only {
        args.push("-map".into());
        args.push("0:v:0".into());
        args.push("-map".into());
        args.push("0:a:0?".into()); // optional audio if missing
    } else {
        args.push("-map".into());
        args.push("0".into());
    }
    args.push("-c".into());
    args.push("copy".into());
    args.push("-movflags".into());
    args.push("+faststart".into());
    if fix_ts {
        args.push("-avoid_negative_ts".into());
        args.push("make_zero".into());
    }
    args.push(dst.to_string_lossy().into_owned());

    let mut command = Command::new(ffmpeg);
    command.args(&args);
    let output = crate::command::output_with_timeout(
        &mut command,
        Duration::from_secs(cfg.faststart.remux_timeout_secs),
    )
    .with_context(|| format!("run {ffmpeg}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // retry without optional audio map syntax if needed
        if cfg.faststart.map_primary_av_only && stderr.contains("0:a:0") {
            return run_ffmpeg_remux_strict(cfg, src, dst, fix_ts);
        }
        let stderr = crate::security::redact_diagnostic(stderr.trim(), &[]);
        bail!("ffmpeg exit {}: {}", output.status, stderr);
    }
    Ok(())
}

fn run_ffmpeg_remux_strict(cfg: &Config, src: &Path, dst: &Path, fix_ts: bool) -> Result<()> {
    let ffmpeg = cfg.faststart.ffmpeg_path.trim();
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if fix_ts {
        args.push("-fflags".into());
        args.push("+genpts".into());
    }
    args.push("-i".into());
    args.push(src.to_string_lossy().into_owned());
    args.push("-map".into());
    args.push("0:v:0".into());
    args.push("-map".into());
    args.push("0:a:0".into());
    args.push("-c".into());
    args.push("copy".into());
    args.push("-movflags".into());
    args.push("+faststart".into());
    if fix_ts {
        args.push("-avoid_negative_ts".into());
        args.push("make_zero".into());
    }
    args.push(dst.to_string_lossy().into_owned());

    let mut command = Command::new(ffmpeg);
    command.args(&args);
    let output = crate::command::output_with_timeout(
        &mut command,
        Duration::from_secs(cfg.faststart.remux_timeout_secs),
    )
    .with_context(|| format!("run {ffmpeg}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = crate::security::redact_diagnostic(stderr.trim(), &[]);
        bail!("ffmpeg exit {}: {}", output.status, stderr);
    }
    Ok(())
}

fn validate_output(cfg: &Config, path: &Path, src_size: u64) -> Result<()> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.len() < 1024 {
        bail!("output too small: {} bytes", meta.len());
    }
    // allow some shrink (stripped tracks) but not tiny
    if src_size > 10 * 1024 * 1024 && meta.len() < src_size / 4 {
        bail!(
            "output suspiciously small: {} vs src {}",
            meta.len(),
            src_size
        );
    }
    let probe_bytes = cfg.faststart.probe_bytes.max(64) as usize;
    if !moov_in_head(path, probe_bytes)? {
        bail!("moov still not in head after remux");
    }
    Ok(())
}

/// Process a single media file. When dry_run, only reports intended action.
pub fn faststart_file(cfg: &Config, path: &Path, dry_run: bool) -> FileResult {
    let path_buf = path.to_path_buf();
    match faststart_file_inner(cfg, path, dry_run) {
        Ok(r) => r,
        Err(e) => FileResult {
            path: path_buf,
            action: FaststartAction::Failed,
            detail: format!("{e:#}"),
        },
    }
}

fn faststart_file_inner(cfg: &Config, path: &Path, dry_run: bool) -> Result<FileResult> {
    if !path.is_file() {
        bail!("not a file");
    }
    if !is_target_ext(path, &cfg.faststart.exts) {
        return Ok(FileResult {
            path: path.to_path_buf(),
            action: FaststartAction::Skipped,
            detail: "extension not in faststart.exts".into(),
        });
    }

    let info = probe_streams(cfg, path)?;
    if info.video_count == 0 {
        return Ok(FileResult {
            path: path.to_path_buf(),
            action: FaststartAction::Skipped,
            detail: "no main video stream".into(),
        });
    }

    let needs = info.need_faststart || info.need_map || info.need_ts_fix;
    if !needs {
        return Ok(FileResult {
            path: path.to_path_buf(),
            action: FaststartAction::Skipped,
            detail: format!(
                "already ok (moov_head v={} a={} start={:?})",
                info.video_count, info.audio_count, info.start_time
            ),
        });
    }

    let reasons: Vec<&str> = [
        info.need_faststart.then_some("moov"),
        info.need_map.then_some("map"),
        info.need_ts_fix.then_some("ts"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let reason = reasons.join("+");

    if dry_run {
        return Ok(FileResult {
            path: path.to_path_buf(),
            action: FaststartAction::Remuxed,
            detail: format!("dry_run would remux ({reason})"),
        });
    }

    let source_metadata = fs::symlink_metadata(path)?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        bail!("faststart source was replaced by a non-regular file");
    }
    let src_size = source_metadata.len();
    // ensure free-ish space: require parent has some room — best-effort via trying write
    // The UUID path is first claimed with create_new. Cleanup below therefore only ever removes
    // a file this invocation owns; a pre-existing lookalike is never touched.
    let tmp = reserve_tmp_path(path)?;

    if let Err(e) = run_ffmpeg_remux(cfg, path, &tmp, info.need_ts_fix) {
        let _ = fs::remove_file(&tmp);
        bail!("ffmpeg: {e:#}");
    }
    if let Err(e) = validate_output(cfg, &tmp, src_size) {
        let _ = fs::remove_file(&tmp);
        bail!("validate: {e:#}");
    }

    let output_metadata = fs::symlink_metadata(&tmp)?;
    if output_metadata.file_type().is_symlink() || !output_metadata.is_file() {
        bail!("reserved faststart output was replaced by a non-regular file");
    }
    apply_sanitized_source_permissions(&tmp, &source_metadata)?;
    File::open(&tmp)?.sync_all()?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_all()?;

    // atomic replace on same filesystem
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    File::open(parent)?.sync_all()?;

    Ok(FileResult {
        path: path.to_path_buf(),
        action: FaststartAction::Remuxed,
        detail: format!("remuxed ({reason})"),
    })
}

#[cfg(unix)]
fn apply_sanitized_source_permissions(path: &Path, source: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fs::set_permissions(
        path,
        fs::Permissions::from_mode((source.mode() & 0o777) | 0o400),
    )
    .with_context(|| format!("preserve sanitized faststart mode for {}", path.display()))
}

#[cfg(not(unix))]
fn apply_sanitized_source_permissions(path: &Path, source: &fs::Metadata) -> Result<()> {
    fs::set_permissions(path, source.permissions())
        .with_context(|| format!("preserve faststart permissions for {}", path.display()))
}

/// Process a file or directory tree.
pub fn faststart_tree(cfg: &Config, root: &Path, dry_run: bool) -> Result<FaststartSummary> {
    faststart_tree_with_observer(cfg, root, dry_run, &|_| {})
}

/// Process a file or directory tree while reporting per-file lifecycle updates.
///
/// Observer failures should be handled by the observer itself. The callback has no error return
/// so best-effort telemetry can never change the archive result.
pub fn faststart_tree_with_observer(
    cfg: &Config,
    root: &Path,
    dry_run: bool,
    observer: &(dyn Fn(&FaststartEvent) + Sync),
) -> Result<FaststartSummary> {
    faststart_tree_with_processor(cfg, root, dry_run, observer, &faststart_file)
}

fn faststart_tree_with_processor(
    cfg: &Config,
    root: &Path,
    dry_run: bool,
    observer: &(dyn Fn(&FaststartEvent) + Sync),
    processor: &(dyn Fn(&Config, &Path, bool) -> FileResult + Sync),
) -> Result<FaststartSummary> {
    if !cfg.faststart.enabled && !dry_run {
        // CLI may still want to run; enabled gate is for daemon. Caller decides.
    }
    let targets = collect_targets(root, &cfg.faststart.exts)?;
    let total = targets.len();
    let workers = cfg.runtime.remux_concurrency.min(targets.len()).max(1);
    let completed = AtomicUsize::new(0);
    let notifications = std::sync::Mutex::new(());
    let mut indexed_results = Vec::with_capacity(targets.len());
    if workers == 1 {
        for (index, path) in targets.iter().enumerate() {
            observer(&FaststartEvent {
                kind: FaststartEventKind::Started,
                completed: completed.load(Ordering::Relaxed),
                total,
                path: path.clone(),
                action: None,
                detail: None,
            });
            let result = processor(cfg, path, dry_run);
            let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
            observer(&FaststartEvent {
                kind: FaststartEventKind::Finished,
                completed: finished,
                total,
                path: result.path.clone(),
                action: Some(result.action),
                detail: Some(result.detail.clone()),
            });
            indexed_results.push((index, result));
        }
    } else {
        let results = std::sync::Mutex::new(Vec::with_capacity(targets.len()));
        std::thread::scope(|scope| {
            for worker in 0..workers {
                let results = &results;
                let targets = &targets;
                let completed = &completed;
                let notifications = &notifications;
                scope.spawn(move || {
                    for (index, path) in targets.iter().enumerate().skip(worker).step_by(workers) {
                        {
                            let _notification =
                                notifications.lock().expect("faststart notification lock");
                            observer(&FaststartEvent {
                                kind: FaststartEventKind::Started,
                                completed: completed.load(Ordering::Relaxed),
                                total,
                                path: path.clone(),
                                action: None,
                                detail: None,
                            });
                        }
                        let result = processor(cfg, path, dry_run);
                        {
                            let _notification =
                                notifications.lock().expect("faststart notification lock");
                            let finished = completed.fetch_add(1, Ordering::Relaxed) + 1;
                            observer(&FaststartEvent {
                                kind: FaststartEventKind::Finished,
                                completed: finished,
                                total,
                                path: result.path.clone(),
                                action: Some(result.action),
                                detail: Some(result.detail.clone()),
                            });
                        }
                        results
                            .lock()
                            .expect("faststart result lock")
                            .push((index, result));
                    }
                });
            }
        });
        indexed_results = results.into_inner().expect("faststart result lock");
        indexed_results.sort_by_key(|(index, _)| *index);
    }
    let mut summary = FaststartSummary::default();
    for (_, r) in indexed_results {
        match r.action {
            FaststartAction::Skipped => {
                info!(path = %r.path.display(), detail = %r.detail, "faststart skip");
            }
            FaststartAction::Remuxed => {
                info!(path = %r.path.display(), detail = %r.detail, "faststart ok");
            }
            FaststartAction::Failed => {
                warn!(path = %r.path.display(), detail = %r.detail, "faststart fail");
            }
        }
        summary.merge_file(r);
    }
    Ok(summary)
}

pub fn format_summary(summary: &FaststartSummary) -> String {
    format!(
        "faststart summary: total={} skipped={} remuxed={} failed={}",
        summary.total, summary.skipped, summary.remuxed, summary.failed
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(root: &tempfile::TempDir) -> Config {
        let downloads = root.path().join("downloads");
        let library = root.path().join("library");
        fs::create_dir(&downloads).unwrap();
        fs::create_dir(&library).unwrap();
        let config_path = root.path().join("config.yaml");
        fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\n",
                downloads.display(),
                library.display()
            ),
        )
        .unwrap();
        Config::load(&config_path).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn sanitized_faststart_output_keeps_readable_source_mode_without_special_bits() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.mp4");
        let output = root.path().join("output.mp4");
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(&output, b"output").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o6754)).unwrap();

        apply_sanitized_source_permissions(&output, &std::fs::metadata(&source).unwrap()).unwrap();

        assert_eq!(std::fs::metadata(&output).unwrap().mode() & 0o7777, 0o754);
    }

    #[test]
    fn find_moov_fourcc() {
        let mut buf = vec![0u8; 32];
        buf[4..8].copy_from_slice(b"ftyp");
        buf[20..24].copy_from_slice(b"moov");
        assert!(find_fourcc(&buf, b"moov"));
        assert!(!find_fourcc(&buf[..16], b"moov"));
    }

    #[test]
    fn target_ext() {
        let exts = vec![".mp4".into(), ".m4v".into(), ".mov".into()];
        assert!(is_target_ext(Path::new("/a/b.MP4"), &exts));
        assert!(is_target_ext(Path::new("/a/b.mov"), &exts));
        assert!(!is_target_ext(Path::new("/a/b.mkv"), &exts));
        assert!(!is_target_ext(Path::new("/a/b.nfo"), &exts));
    }

    #[test]
    fn temporary_outputs_are_unique_and_never_reuse_an_existing_name() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("movie.mp4");
        fs::write(&source, b"source").unwrap();
        let first = reserve_tmp_path(&source).unwrap();
        let second = reserve_tmp_path(&source).unwrap();
        assert_ne!(first, second);
        assert!(first.is_file());
        assert!(second.is_file());
    }

    #[test]
    fn concurrent_tree_observer_reports_each_file_and_keeps_summary_order() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = test_config(&root);
        cfg.runtime.remux_concurrency = 3;
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            fs::write(media.join(name), b"test").unwrap();
        }

        let events = std::sync::Mutex::new(Vec::new());
        let observer = |event: &FaststartEvent| events.lock().unwrap().push(event.clone());
        let processor = |_cfg: &Config, path: &Path, _dry_run: bool| {
            let name = path.file_name().unwrap().to_string_lossy();
            if name == "a.mp4" {
                std::thread::sleep(Duration::from_millis(15));
            }
            let action = match name.as_ref() {
                "a.mp4" => FaststartAction::Remuxed,
                "b.mp4" => FaststartAction::Skipped,
                _ => FaststartAction::Failed,
            };
            FileResult {
                path: path.to_path_buf(),
                action,
                detail: format!("processed {name}"),
            }
        };

        let summary =
            faststart_tree_with_processor(&cfg, &media, false, &observer, &processor).unwrap();
        assert_eq!(summary.total, 3);
        assert_eq!(summary.remuxed, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(
            summary
                .results
                .iter()
                .map(|result| result.path.file_name().unwrap().to_string_lossy())
                .collect::<Vec<_>>(),
            ["a.mp4", "b.mp4", "c.mp4"]
        );

        let events = events.into_inner().unwrap();
        assert_eq!(events.len(), 6);
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            let matching = events
                .iter()
                .filter(|event| event.path.file_name().unwrap() == name)
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 2);
            assert!(matching
                .iter()
                .any(|event| event.kind == FaststartEventKind::Started
                    && event.action.is_none()
                    && event.detail.is_none()));
            assert!(matching
                .iter()
                .any(|event| event.kind == FaststartEventKind::Finished
                    && event.action.is_some()
                    && event.detail.is_some()));
        }
        let mut completed = events
            .iter()
            .filter(|event| event.kind == FaststartEventKind::Finished)
            .map(|event| event.completed)
            .collect::<Vec<_>>();
        completed.sort_unstable();
        assert_eq!(completed, [1, 2, 3]);
        assert!(events.iter().all(|event| event.total == 3));
    }
}
