use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::config::Config;

pub const STALE_CODEC_HISTORY_TTL_SECS: u64 = 90 * 24 * 60 * 60;
pub const STALE_CODEC_HISTORY_LIMIT: usize = 2_048;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoProbe {
    pub path: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub ok: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub hash: String,
    pub name: String,
    pub content_path: String,
    pub videos: Vec<VideoProbe>,
    pub bad: Vec<VideoProbe>,
    #[serde(default)]
    pub video_count: usize,
    #[serde(default)]
    pub bad_count: usize,
    pub status: CheckStatus,
}

const MAX_RETAINED_PROBE_DIAGNOSTICS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Incompatible,
    NoMedia,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CodecState {
    /// hash -> status (alerted / ignored / deleted)
    pub entries: HashMap<String, CodecStateEntry>,
    #[serde(skip)]
    dirty: Cell<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodecStateEntry {
    pub status: String,
    pub name: String,
    pub content_path: String,
    pub bad_summary: String,
    pub updated_at: u64,
    #[serde(default)]
    pub check_key: String,
}

impl CodecState {
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::jobs::write_atomic(path, self)
            .with_context(|| format!("write state {}", path.display()))?;
        self.dirty.set(false);
        Ok(())
    }

    pub fn save_if_dirty(&self, path: &Path) -> Result<bool> {
        if !self.dirty.get() {
            return Ok(false);
        }
        self.save(path)?;
        Ok(true)
    }

    pub fn get(&self, hash: &str) -> Option<&CodecStateEntry> {
        self.entries.get(hash)
    }

    pub fn set(
        &mut self,
        hash: &str,
        status: &str,
        name: &str,
        content_path: &str,
        bad_summary: &str,
    ) {
        self.entries.insert(
            hash.to_string(),
            CodecStateEntry {
                status: status.to_string(),
                name: name.to_string(),
                content_path: content_path.to_string(),
                bad_summary: bad_summary.to_string(),
                updated_at: now_unix(),
                check_key: String::new(),
            },
        );
        self.dirty.set(true);
    }

    pub fn set_checked(
        &mut self,
        hash: &str,
        status: &str,
        name: &str,
        content_path: &str,
        summary: &str,
        check_key: String,
    ) {
        self.set(hash, status, name, content_path, summary);
        if let Some(entry) = self.entries.get_mut(hash) {
            entry.check_key = check_key;
        }
    }

    pub fn remove(&mut self, hash: &str) {
        if self.entries.remove(hash).is_some() {
            self.dirty.set(true);
        }
    }

    /// Keep every live torrent entry plus the most recent bounded history for callbacks/auditing.
    /// Returns the number of stale entries removed.
    pub fn prune_stale<F>(
        &mut self,
        is_live: F,
        now: u64,
        history_ttl_secs: u64,
        history_limit: usize,
    ) -> usize
    where
        F: Fn(&str) -> bool,
    {
        let cutoff = now.saturating_sub(history_ttl_secs);
        let before = self.entries.len();
        self.entries.retain(|hash, entry| {
            is_live(hash)
                || (matches!(entry.status.as_str(), "alerted" | "ignored" | "deleted")
                    && entry.updated_at >= cutoff)
        });

        let stale_count = self.entries.keys().filter(|hash| !is_live(hash)).count();
        if stale_count <= history_limit {
            let removed = before.saturating_sub(self.entries.len());
            if removed > 0 {
                self.dirty.set(true);
            }
            return removed;
        }

        let mut stale = self
            .entries
            .iter()
            .filter(|(hash, _)| !is_live(hash))
            .map(|(hash, entry)| (hash.clone(), entry.updated_at))
            .collect::<Vec<_>>();
        stale.sort_unstable_by(|left, right| {
            right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0))
        });
        for (hash, _) in stale.into_iter().skip(history_limit) {
            self.entries.remove(&hash);
        }
        let removed = before.saturating_sub(self.entries.len());
        if removed > 0 {
            self.dirty.set(true);
        }
        removed
    }
}

pub fn torrent_check_key(cfg: &Config, torrent: &crate::qb::Torrent) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        torrent.hash,
        torrent.total_size,
        torrent.completion_on,
        cfg.codec_check.require_audio,
        cfg.codec_check.allowed_video_codecs.join(","),
        cfg.codec_check.allowed_audio_codecs.join(","),
        cfg.codec_check.allowed_containers.join(",")
    )
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

pub fn find_hash_by_short(state: &CodecState, short: &str) -> Option<String> {
    if short.is_empty() {
        return None;
    }
    // exact full hash first
    if state.entries.contains_key(short) {
        return Some(short.to_string());
    }
    let mut matches: Vec<String> = state
        .entries
        .keys()
        .filter(|h| h.starts_with(short))
        .cloned()
        .collect();
    if matches.len() == 1 {
        return matches.pop();
    }
    None
}

pub fn is_video_ext(path: &Path, exts: &[String]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = format!(".{}", e.to_ascii_lowercase());
            exts.iter().any(|x| x == &e)
        })
        .unwrap_or(false)
}

pub fn collect_videos(root: &Path, cfg: &Config) -> Result<Vec<PathBuf>> {
    let min_size = cfg.min_file_size_bytes();
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    if root.is_file() {
        if is_video_ext(root, &cfg.rules.video_exts) {
            if let Ok(meta) = fs::metadata(root) {
                if meta.len() >= min_size {
                    out.push(root.to_path_buf());
                }
            }
        }
        return Ok(out);
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, path = %dir.display(), "read_dir failed");
                continue;
            }
        };
        for ent in read.flatten() {
            let path = ent.path();
            let ft = match ent.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() && is_video_ext(&path, &cfg.rules.video_exts) {
                if let Ok(meta) = fs::metadata(&path) {
                    if meta.len() >= min_size {
                        out.push(path);
                    }
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

fn visit_videos(root: &Path, cfg: &Config, mut visit: impl FnMut(PathBuf)) -> Result<usize> {
    let min_size = cfg.min_file_size_bytes();
    if !root.exists() {
        return Ok(0);
    }
    if root.is_file() {
        let eligible = is_video_ext(root, &cfg.rules.video_exts)
            && fs::metadata(root).is_ok_and(|metadata| metadata.len() >= min_size);
        if eligible {
            visit(root.to_path_buf());
            return Ok(1);
        }
        return Ok(0);
    }

    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                warn!(%error, path = %directory.display(), "read_dir failed");
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(_) => continue,
            };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && is_video_ext(&path, &cfg.rules.video_exts)
                && fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= min_size)
            {
                count = count.saturating_add(1);
                visit(path);
            }
        }
    }
    Ok(count)
}

pub fn probe_file(cfg: &Config, path: &Path) -> VideoProbe {
    let path_s = path.to_string_lossy().into_owned();
    match probe_file_inner(cfg, path) {
        Ok(mut p) => {
            p.path = path_s;
            p
        }
        Err(e) => VideoProbe {
            path: path_s,
            video_codec: None,
            audio_codec: None,
            container: None,
            width: None,
            height: None,
            ok: false,
            reason: format!("probe failed: {e:#}"),
        },
    }
}

/// Normalize codec names so ffprobe variants match allowlists.
fn normalize_codec_name(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    match n.as_str() {
        "avc" | "avc1" | "h264" => "h264".into(),
        "hev1" | "hvc1" | "hevc" | "h265" => "hevc".into(),
        "ac-3" | "ac3" => "ac3".into(),
        "ec-3" | "eac3" => "eac3".into(),
        "mp3" | "mp3float" => "mp3".into(),
        other => other.to_string(),
    }
}

fn normalize_allowlist(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| normalize_codec_name(s))
        .filter(|s| !s.is_empty())
        .collect()
}

/// True if ffprobe format_name (comma-separated) matches any allowed container token.
fn container_allowed(format_name: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let parts: Vec<String> = format_name
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return false;
    }
    for a in allowed {
        let a = a.trim().to_ascii_lowercase();
        if a.is_empty() {
            continue;
        }
        // exact token or common aliases (mov,mp4,m4a... contains mp4)
        if parts
            .iter()
            .any(|p| p == &a || p.contains(&a) || a.contains(p.as_str()))
        {
            return true;
        }
        // matroska/webm family
        if a == "mkv" && parts.iter().any(|p| p == "matroska" || p == "mkv") {
            return true;
        }
    }
    false
}

fn primary_container_label(format_name: &str) -> String {
    let parts: Vec<&str> = format_name
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return "?".into();
    }
    // prefer friendly labels
    for p in &parts {
        let l = p.to_ascii_lowercase();
        if l == "mp4" || l == "m4v" || l == "mov" {
            return l;
        }
        if l == "matroska" || l == "mkv" {
            return "mkv".into();
        }
    }
    parts[0].to_ascii_lowercase()
}

fn probe_file_inner(cfg: &Config, path: &Path) -> Result<VideoProbe> {
    let ffprobe = cfg.codec_check.ffprobe_path.trim();
    if ffprobe.is_empty() {
        bail!("ffprobe_path is empty");
    }
    let mut command = Command::new(ffprobe);
    command.args([
        "-v",
        "error",
        "-show_entries",
        "stream=index,codec_type,codec_name,width,height:format=format_name",
        "-of",
        "json",
        path.to_str().context("path utf8")?,
    ]);
    let output = crate::command::output_with_timeout(
        &mut command,
        Duration::from_secs(cfg.codec_check.timeout_secs),
    )
    .with_context(|| format!("run {ffprobe}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = crate::security::redact_diagnostic(stderr.trim(), &[]);
        bail!("ffprobe exit {}: {}", output.status, stderr);
    }
    let v: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("parse ffprobe json")?;
    let streams = v
        .get("streams")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();

    let format_name = v
        .get("format")
        .and_then(|f| f.get("format_name"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let container = if format_name.is_empty() {
        None
    } else {
        Some(primary_container_label(&format_name))
    };

    let mut video_codec = None;
    let mut audio_codec = None;
    let mut width = None;
    let mut height = None;
    for s in streams {
        let ctype = s
            .get("codec_type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let cname = s
            .get("codec_name")
            .and_then(|x| x.as_str())
            .map(normalize_codec_name);
        if ctype == "video" && video_codec.is_none() {
            // skip cover/attachment-like if no dimensions when another stream may exist
            let w = s.get("width").and_then(|x| x.as_u64()).map(|x| x as u32);
            let h = s.get("height").and_then(|x| x.as_u64()).map(|x| x as u32);
            if w.unwrap_or(0) == 0 && h.unwrap_or(0) == 0 {
                continue;
            }
            video_codec = cname;
            width = w;
            height = h;
        } else if ctype == "audio" && audio_codec.is_none() {
            audio_codec = cname;
        }
    }

    let allowed_v = normalize_allowlist(&cfg.codec_check.allowed_video_codecs);
    let allowed_a = normalize_allowlist(&cfg.codec_check.allowed_audio_codecs);
    let allowed_c: Vec<String> = cfg
        .codec_check
        .allowed_containers
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut reasons = Vec::new();
    let v_ok = match &video_codec {
        Some(v) if allowed_v.iter().any(|a| a == v) => true,
        Some(v) => {
            reasons.push(format!("video={v} not allowed"));
            false
        }
        None => {
            reasons.push("no video stream".into());
            false
        }
    };
    let a_ok = match &audio_codec {
        Some(a) if allowed_a.iter().any(|x| x == a) => true,
        Some(a) => {
            reasons.push(format!("audio={a} not allowed"));
            false
        }
        None => {
            if cfg.codec_check.require_audio {
                reasons.push("no audio stream".into());
                false
            } else {
                true
            }
        }
    };
    let c_ok = if allowed_c.is_empty() {
        true
    } else if format_name.is_empty() {
        reasons.push("container unknown".into());
        false
    } else if container_allowed(&format_name, &allowed_c) {
        true
    } else {
        reasons.push(format!(
            "container={} not allowed",
            container.as_deref().unwrap_or(&format_name)
        ));
        false
    };
    let ok = v_ok && a_ok && c_ok;
    let reason = if ok { "ok".into() } else { reasons.join("; ") };

    Ok(VideoProbe {
        path: String::new(),
        video_codec,
        audio_codec,
        container,
        width,
        height,
        ok,
        reason,
    })
}

pub fn check_path(
    cfg: &Config,
    content_path: &Path,
    hash: &str,
    name: &str,
) -> Result<CheckReport> {
    let mut videos = Vec::new();
    let mut bad = Vec::new();
    let mut bad_count = 0usize;
    let video_count = visit_videos(content_path, cfg, |path| {
        let probe = probe_file(cfg, &path);
        debug!(
            path = %probe.path,
            ok = probe.ok,
            video = ?probe.video_codec,
            audio = ?probe.audio_codec,
            reason = %probe.reason,
            "probed video"
        );
        if !probe.ok {
            bad_count = bad_count.saturating_add(1);
            if bad.len() < MAX_RETAINED_PROBE_DIAGNOSTICS {
                bad.push(probe.clone());
            }
        }
        if videos.len() < MAX_RETAINED_PROBE_DIAGNOSTICS {
            videos.push(probe);
        }
    })?;
    if video_count == 0 {
        return Ok(CheckReport {
            hash: hash.to_string(),
            name: name.to_string(),
            content_path: content_path.to_string_lossy().into_owned(),
            videos: vec![],
            bad: vec![],
            video_count: 0,
            bad_count: 0,
            status: CheckStatus::NoMedia,
        });
    }
    let status = if bad_count == 0 {
        CheckStatus::Ok
    } else {
        CheckStatus::Incompatible
    };
    Ok(CheckReport {
        hash: hash.to_string(),
        name: name.to_string(),
        content_path: content_path.to_string_lossy().into_owned(),
        videos,
        bad,
        video_count,
        bad_count,
        status,
    })
}

pub fn format_report(report: &CheckReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!("name={}", report.name));
    lines.push(format!("hash={}", report.hash));
    lines.push(format!("path={}", report.content_path));
    lines.push(format!("status={:?}", report.status));
    lines.push(format!(
        "videos={} bad={}",
        report.video_count, report.bad_count
    ));
    for (i, v) in report.bad.iter().enumerate() {
        let res = match (v.width, v.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            _ => "?".into(),
        };
        lines.push(format!(
            "{}. [{}+{}|{}] {} | {} | {}",
            i + 1,
            v.video_codec.as_deref().unwrap_or("?"),
            v.audio_codec.as_deref().unwrap_or("?"),
            v.container.as_deref().unwrap_or("?"),
            res,
            v.reason,
            v.path
        ));
    }
    lines.join("\n")
}

pub fn bad_summary(report: &CheckReport) -> String {
    report
        .bad
        .iter()
        .map(|v| {
            format!(
                "{}+{}|{}:{}",
                v.video_codec.as_deref().unwrap_or("?"),
                v.audio_codec.as_deref().unwrap_or("?"),
                v.container.as_deref().unwrap_or("?"),
                Path::new(&v.path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&v.path)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn format_telegram_alert(report: &CheckReport) -> String {
    let mut msg = format!(
        "[qb-manager] 不可 Direct Play (Edge)\nname={}\nhash={}\npath={}\n",
        truncate(&report.name, 120),
        report.hash,
        truncate(&report.content_path, 160)
    );
    msg.push_str("files:\n");
    for (i, v) in report.bad.iter().enumerate().take(12) {
        let res = match (v.width, v.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            _ => "?".into(),
        };
        let file = Path::new(&v.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&v.path);
        msg.push_str(&format!(
            "{}. {}  {}+{}|{}  {}\n",
            i + 1,
            truncate(file, 60),
            v.video_codec.as_deref().unwrap_or("?"),
            v.audio_codec.as_deref().unwrap_or("?"),
            v.container.as_deref().unwrap_or("?"),
            res
        ));
    }
    if report.bad_count > 12 {
        msg.push_str(&format!("… and {} more\n", report.bad_count - 12));
    }
    msg.push_str("点下方按钮选择处理方式");
    msg
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

pub fn log_report(report: &CheckReport) {
    info!(
        hash = %report.hash,
        name = %report.name,
        status = ?report.status,
        videos = report.video_count,
        bad = report.bad_count,
        "codec check"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_codec_aliases() {
        assert_eq!(normalize_codec_name("AVC1"), "h264");
        assert_eq!(normalize_codec_name("h265"), "hevc");
        assert_eq!(normalize_codec_name("hev1"), "hevc");
        assert_eq!(normalize_codec_name("ac-3"), "ac3");
        assert_eq!(normalize_codec_name("ec-3"), "eac3");
        assert_eq!(normalize_codec_name("aac"), "aac");
    }

    #[test]
    fn container_mp4_family() {
        let allowed = vec!["mp4".into(), "m4v".into(), "mov".into(), "mkv".into()];
        assert!(container_allowed("mov,mp4,m4a,3gp,3g2,mj2", &allowed));
        assert!(container_allowed("matroska,webm", &allowed));
        assert!(!container_allowed("avi", &allowed));
        assert!(!container_allowed("asf,wmv", &allowed));
    }

    #[test]
    fn stale_codec_history_has_ttl_and_cap_but_live_entries_are_preserved() {
        let mut state = CodecState::default();
        for (hash, status, updated_at) in [
            ("live-ok", "ok", 1),
            ("stale-ok", "ok", 99),
            ("recent-alert", "alerted", 95),
            ("recent-ignore", "ignored", 94),
            ("old-alert", "alerted", 10),
        ] {
            state.entries.insert(
                hash.to_string(),
                CodecStateEntry {
                    status: status.to_string(),
                    name: String::new(),
                    content_path: String::new(),
                    bad_summary: String::new(),
                    updated_at,
                    check_key: String::new(),
                },
            );
        }

        let removed = state.prune_stale(|hash| hash == "live-ok", 100, 20, 1);

        assert_eq!(removed, 3);
        assert!(state.entries.contains_key("live-ok"));
        assert!(state.entries.contains_key("recent-alert"));
        assert!(!state.entries.contains_key("recent-ignore"));
        assert!(!state.entries.contains_key("old-alert"));
        assert!(!state.entries.contains_key("stale-ok"));
    }
}
