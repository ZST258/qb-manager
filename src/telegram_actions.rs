//! Authorized, persistent Telegram callback workflow.
//!
//! UI rendering lives in `notify`; this module owns callback state transitions and the final
//! live-state safety check before a destructive qBittorrent API call.

use tracing::{info, warn};

use crate::codec::{find_hash_by_short, CodecState};
use crate::config::Config;
use crate::dead::{
    append_audit, build_record, classify_dead_signal, max_observation_gap_secs, now_unix,
};
use crate::dup::{find_hash_by_short as find_dup_hash_by_short, DupState};
use crate::notify::{
    ActionResultKind, CallbackAction, CodecAction, DeadAction, DupAction, Notifier, TgAction,
};
use crate::qb::QbClient;
use crate::state::StateStore;

pub async fn handle(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    state: &StateStore,
    action: CallbackAction,
) {
    if !notifier.is_enabled() {
        return;
    }
    if crate::telegram_management::handle(cfg, client, notifier, state, &action).await {
        return;
    }
    let parsed = match Notifier::parse_tg_action(&action.data) {
        Some(parsed) => parsed,
        None => {
            answer(notifier, &action.id, "Unknown action", "未知操作").await;
            return;
        }
    };

    match parsed {
        TgAction::Codec(CodecAction::Ignore { hash_short }) => {
            let Some(hash) = find_hash_by_short(codec_state, &hash_short) else {
                answer(notifier, &action.id, "Unknown hash", "未知哈希").await;
                return;
            };
            if let Some(entry) = codec_state.get(&hash).cloned() {
                codec_state.set(
                    &hash,
                    "ignored",
                    &entry.name,
                    &entry.content_path,
                    &entry.bad_summary,
                );
            } else {
                codec_state.set(&hash, "ignored", "", "", "");
            }
            if let Err(error) = codec_state.save(&cfg.codec_check.state_file) {
                warn!(%error, %hash, "persist codec ignore state failed");
            }
            answer(notifier, &action.id, "Kept", "已保留").await;
            edit_result(
                notifier,
                action.message_id,
                ActionResultKind::Muted,
                Some(&hash),
                None,
            )
            .await;
        }
        TgAction::Dup(DupAction::Ignore { hash_short }) => {
            let Some(hash) = find_dup_hash_by_short(dup_state, &hash_short) else {
                answer(notifier, &action.id, "Unknown hash", "未知哈希").await;
                return;
            };
            if let Some(entry) = dup_state.get(&hash).cloned() {
                dup_state.set(
                    &hash,
                    "ignored",
                    &entry.code,
                    &entry.name,
                    &entry.match_summary,
                );
            } else {
                dup_state.set(&hash, "ignored", "", "", "");
            }
            if let Err(error) = dup_state.save(&cfg.dup_check.state_file) {
                warn!(%error, %hash, "persist duplicate ignore state failed");
            }
            answer(notifier, &action.id, "Kept", "已保留").await;
            edit_result(
                notifier,
                action.message_id,
                ActionResultKind::Muted,
                Some(&hash),
                None,
            )
            .await;
        }
        TgAction::Codec(CodecAction::RequestDelete { hash_short }) => {
            let hash = find_hash_by_short(codec_state, &hash_short).or(resolve_hash_from_live(
                client,
                &hash_short,
            )
            .await);
            let Some(hash) = hash else {
                answer(notifier, &action.id, "Unknown hash", "未知哈希").await;
                return;
            };
            let subject = codec_state
                .get(&hash)
                .map(|entry| entry.name.as_str())
                .unwrap_or("");
            request_confirmation(notifier, state, &action, "codec_delete", &hash, subject).await;
        }
        TgAction::Dup(DupAction::RequestDelete { hash_short }) => {
            let hash = find_dup_hash_by_short(dup_state, &hash_short).or(resolve_hash_from_live(
                client,
                &hash_short,
            )
            .await);
            let Some(hash) = hash else {
                answer(notifier, &action.id, "Unknown hash", "未知哈希").await;
                return;
            };
            let subject = dup_state
                .get(&hash)
                .map(|entry| entry.name.as_str())
                .unwrap_or("");
            request_confirmation(notifier, state, &action, "duplicate_delete", &hash, subject)
                .await;
        }
        TgAction::Dead(DeadAction::RequestDelete { hash_short }) => {
            let Some(hash) = resolve_hash_from_live(client, &hash_short).await else {
                answer(notifier, &action.id, "Unknown hash", "未知哈希").await;
                return;
            };
            let subject = client
                .torrent_by_hash(&hash)
                .await
                .ok()
                .flatten()
                .map(|torrent| torrent.name)
                .unwrap_or_default();
            request_confirmation(notifier, state, &action, "dead_delete", &hash, &subject).await;
        }
        TgAction::Dead(DeadAction::Keep { hash_short }) => {
            let hash = resolve_hash_from_live(client, &hash_short).await;
            if let Some(hash) = &hash {
                let _ = state.clear_observations(hash);
            }
            edit_result(
                notifier,
                action.message_id,
                ActionResultKind::Kept,
                hash.as_deref(),
                Some(notifier.text(
                    "The continuous dead-torrent timer was reset.",
                    "死种连续计时已重置。",
                )),
            )
            .await;
            answer(notifier, &action.id, "Kept", "已保留").await;
        }
        TgAction::Confirm { action_id } => {
            confirm(
                cfg,
                client,
                notifier,
                codec_state,
                dup_state,
                state,
                &action,
                &action_id,
            )
            .await;
        }
        TgAction::Cancel { action_id } => {
            cancel(notifier, state, &action, &action_id).await;
        }
    }
}

async fn request_confirmation(
    notifier: &Notifier,
    state: &StateStore,
    callback: &CallbackAction,
    kind: &str,
    hash: &str,
    subject: &str,
) {
    let Some(message_id) = callback.message_id else {
        answer(notifier, &callback.id, "Message unavailable", "消息不可用").await;
        return;
    };
    match state.create_action(kind, hash, callback.from_user_id, Some(message_id), 300) {
        Ok(action_id) => {
            if let Err(error) = notifier
                .edit_delete_confirmation(message_id, &action_id, subject)
                .await
            {
                warn!(%error, %hash, "render deletion confirmation failed");
            }
        }
        Err(error) => {
            warn!(%error, %hash, "create deletion confirmation failed");
            answer(
                notifier,
                &callback.id,
                "Could not create confirmation",
                "无法创建确认请求",
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn confirm(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    state: &StateStore,
    callback: &CallbackAction,
    action_id: &str,
) {
    let pending = match state.action(action_id) {
        Ok(Some(pending)) => pending,
        Ok(None) => {
            answer(notifier, &callback.id, "Unknown action", "未知操作").await;
            return;
        }
        Err(error) => {
            warn!(%error, "load Telegram action failed");
            return;
        }
    };
    if pending.allowed_user_id != callback.from_user_id {
        answer(notifier, &callback.id, "Unauthorized user", "用户未获授权").await;
        return;
    }
    if pending.expires_at <= now_unix() {
        let _ = state.transition_action(&pending.id, "pending_confirmation", "expired");
        answer(notifier, &callback.id, "Confirmation expired", "确认已过期").await;
        edit_result(
            notifier,
            pending.message_id.or(callback.message_id),
            ActionResultKind::Expired,
            Some(&pending.hash),
            None,
        )
        .await;
        return;
    }
    match state.transition_action(&pending.id, "pending_confirmation", "executing") {
        Ok(true) => {}
        Ok(false) => {
            answer(
                notifier,
                &callback.id,
                "Action already handled",
                "操作已处理",
            )
            .await;
            return;
        }
        Err(error) => {
            warn!(%error, "begin Telegram action failed");
            return;
        }
    }

    let result = delete_torrent_and_files(cfg, client, state, &pending.hash, &pending.kind).await;
    let (state_name, result_kind, detail) = match result {
        Ok(()) => ("completed", ActionResultKind::Deleted, None),
        Err(DeleteError::Recovered) => ("cancelled", ActionResultKind::Recovered, None),
        Err(DeleteError::Failed(error)) => ("failed", ActionResultKind::DeleteFailed, Some(error)),
    };
    if state_name == "completed" {
        mark_deleted(cfg, codec_state, dup_state, &pending.kind, &pending.hash);
    }
    let _ = state.transition_action(&pending.id, "executing", state_name);
    edit_result(
        notifier,
        pending.message_id.or(callback.message_id),
        result_kind,
        Some(&pending.hash),
        detail.as_deref(),
    )
    .await;
    let (en, zh) = match result_kind {
        ActionResultKind::Deleted => ("Deleted", "已删除"),
        ActionResultKind::Recovered => ("Torrent recovered", "任务已恢复"),
        _ => ("Deletion failed", "删除失败"),
    };
    answer(notifier, &callback.id, en, zh).await;
}

async fn cancel(
    notifier: &Notifier,
    state: &StateStore,
    callback: &CallbackAction,
    action_id: &str,
) {
    let pending = match state.action(action_id) {
        Ok(Some(pending)) => pending,
        _ => {
            answer(notifier, &callback.id, "Unknown action", "未知操作").await;
            return;
        }
    };
    if pending.allowed_user_id != callback.from_user_id {
        answer(notifier, &callback.id, "Unauthorized user", "用户未获授权").await;
        return;
    }
    if !state
        .transition_action(&pending.id, "pending_confirmation", "cancelled")
        .unwrap_or(false)
    {
        answer(
            notifier,
            &callback.id,
            "Action already handled",
            "操作已处理",
        )
        .await;
        return;
    }
    edit_result(
        notifier,
        pending.message_id.or(callback.message_id),
        ActionResultKind::Cancelled,
        Some(&pending.hash),
        None,
    )
    .await;
    answer(notifier, &callback.id, "Cancelled", "已取消").await;
}

fn mark_deleted(
    cfg: &Config,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    kind: &str,
    hash: &str,
) {
    match kind {
        "codec_delete" => {
            if let Some(entry) = codec_state.get(hash).cloned() {
                codec_state.set(
                    hash,
                    "deleted",
                    &entry.name,
                    &entry.content_path,
                    &entry.bad_summary,
                );
                let _ = codec_state.save(&cfg.codec_check.state_file);
            }
        }
        "duplicate_delete" => {
            if let Some(entry) = dup_state.get(hash).cloned() {
                dup_state.set(
                    hash,
                    "deleted",
                    &entry.code,
                    &entry.name,
                    &entry.match_summary,
                );
                let _ = dup_state.save(&cfg.dup_check.state_file);
            }
        }
        _ => {}
    }
}

enum DeleteError {
    Recovered,
    Failed(String),
}

async fn delete_torrent_and_files(
    cfg: &Config,
    client: &mut QbClient,
    state: &StateStore,
    hash: &str,
    kind: &str,
) -> Result<(), DeleteError> {
    if cfg.is_observe() {
        return Err(DeleteError::Failed(
            "safety.mode is observe; deletion is blocked".to_string(),
        ));
    }
    let live = match client.torrent_by_hash(hash).await {
        Ok(Some(torrent)) => torrent,
        Ok(None) => {
            info!(%hash, "delete callback cancelled: torrent is already gone");
            return Err(DeleteError::Recovered);
        }
        Err(error) => {
            return Err(DeleteError::Failed(format!(
                "refresh torrent before delete: {error:#}"
            )));
        }
    };
    if !cfg.tags_are_managed(&live.tags) {
        return Err(DeleteError::Failed(
            "torrent no longer has every required managed tag".to_string(),
        ));
    }
    let mut dead_record = None;
    let (requested_delete_files, allow_hash_only) = match kind {
        "dead_delete" => (cfg.dead_torrent.delete_files, true),
        "codec_delete" | "duplicate_delete" => (true, false),
        _ => {
            return Err(DeleteError::Failed(
                "unsupported destructive Telegram action kind".to_string(),
            ))
        }
    };
    let delete_files =
        authorize_delete_path(cfg, &live, requested_delete_files, allow_hash_only)
            .map_err(|error| DeleteError::Failed(format!("path safety check failed: {error:#}")))?;
    if kind == "dead_delete" {
        let Some(signal) = classify_dead_signal(&live, &cfg.dead_torrent) else {
            return Err(DeleteError::Recovered);
        };
        let started_at = state
            .observe_condition(
                &live.hash,
                signal.reason.as_str(),
                true,
                live.progress,
                live.amount_left,
                &live.state,
                now_unix(),
                signal.threshold_secs,
                max_observation_gap_secs(cfg),
            )
            .map_err(|error| {
                DeleteError::Failed(format!("read continuous dead observation: {error:#}"))
            })?;
        if started_at.is_none() {
            return Err(DeleteError::Recovered);
        }
        let record = build_record(
            &live,
            signal.reason,
            &signal.detail,
            delete_files,
            false,
            now_unix(),
        );
        append_audit(&cfg.dead_torrent.audit_log, &record).map_err(|error| {
            DeleteError::Failed(format!("audit failed; deletion blocked: {error:#}"))
        })?;
        dead_record = Some(record);
    }
    if let Err(error) = client.delete_torrent(&live.hash, delete_files, false).await {
        if let Some(record) = &mut dead_record {
            record.set_phase("delete_failed", now_unix());
            let _ = append_audit(&cfg.dead_torrent.audit_log, record);
        }
        return Err(DeleteError::Failed(format!(
            "qBittorrent delete failed: {error:#}"
        )));
    }
    if let Some(record) = &mut dead_record {
        record.set_phase("delete_completed", now_unix());
        if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, record) {
            warn!(%error, %hash, "append dead-torrent completion audit failed after qB deletion");
        }
        let _ = state.clear_observations(hash);
    }
    info!(%hash, delete_files, "deleted managed torrent via qBittorrent");
    Ok(())
}

fn authorize_delete_path(
    cfg: &Config,
    live: &crate::qb::Torrent,
    requested_delete_files: bool,
    allow_hash_only: bool,
) -> anyhow::Result<bool> {
    if live.content_path.is_empty() {
        if requested_delete_files && !allow_hash_only {
            anyhow::bail!("content path is empty; deleteFiles cannot be authorized");
        }
        // A metadata-less dead torrent can still be removed from qBittorrent, but without a
        // canonical path there is no authority to delete anything from the filesystem.
        return Ok(false);
    }
    cfg.validate_download_path(std::path::Path::new(&live.content_path))?;
    Ok(requested_delete_files)
}

async fn resolve_hash_from_live(client: &mut QbClient, short: &str) -> Option<String> {
    client.list_torrents().await.ok().and_then(|torrents| {
        let mut matches = torrents
            .into_iter()
            .map(|torrent| torrent.hash)
            .filter(|hash| hash.starts_with(short));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    })
}

async fn edit_result(
    notifier: &Notifier,
    message_id: Option<i64>,
    kind: ActionResultKind,
    hash: Option<&str>,
    detail: Option<&str>,
) {
    if let Some(message_id) = message_id {
        if let Err(error) = notifier
            .edit_action_result(message_id, kind, hash, detail)
            .await
        {
            warn!(%error, "edit Telegram action result failed");
        }
    }
}

async fn answer(notifier: &Notifier, id: &str, en: &str, zh: &str) {
    let _ = notifier
        .answer_callback(id, Some(notifier.text(en, zh)))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(root: &tempfile::TempDir) -> Config {
        let downloads = root.path().join("downloads");
        let library = root.path().join("library");
        std::fs::create_dir(&downloads).unwrap();
        std::fs::create_dir(&library).unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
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

    fn torrent(hash: &str) -> crate::qb::Torrent {
        serde_json::from_value(serde_json::json!({
            "hash": hash,
            "name": "candidate",
            "progress": 1.0,
            "ratio": 1.0,
            "state": "stoppedUP",
            "tags": "qb-manager"
        }))
        .unwrap()
    }

    #[test]
    fn telegram_file_deletion_requires_a_canonical_existing_content_path() {
        let root = tempfile::tempdir().unwrap();
        let config = test_config(&root);
        let mut live = torrent(&"a".repeat(40));

        assert!(authorize_delete_path(&config, &live, true, false).is_err());
        assert!(!authorize_delete_path(&config, &live, true, true).unwrap());

        let inside = config.paths.download_dir.join("video.mkv");
        std::fs::write(&inside, b"video").unwrap();
        live.content_path = inside.display().to_string();
        assert!(authorize_delete_path(&config, &live, true, false).unwrap());

        let outside = root.path().join("outside.mkv");
        std::fs::write(&outside, b"outside").unwrap();
        live.content_path = config
            .paths
            .download_dir
            .join("../outside.mkv")
            .display()
            .to_string();
        assert!(authorize_delete_path(&config, &live, true, false).is_err());
        assert_eq!(std::fs::read(outside).unwrap(), b"outside");
    }
}
