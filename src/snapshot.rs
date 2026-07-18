use std::collections::HashMap;

use anyhow::{bail, Result};

use crate::qb::{validate_full_hash, QbClient, SyncDelta, Torrent, TorrentPatch};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotAuthority {
    #[default]
    Uninitialized,
    Authoritative,
}

#[derive(Debug, Default)]
pub struct TorrentSnapshot {
    rid: u64,
    by_hash: HashMap<String, Torrent>,
    authority: SnapshotAuthority,
}

impl TorrentSnapshot {
    pub fn from_torrents(torrents: Vec<Torrent>) -> Self {
        Self {
            rid: 0,
            by_hash: torrents
                .into_iter()
                .map(|torrent| (torrent.hash.to_ascii_lowercase(), torrent))
                .collect(),
            authority: SnapshotAuthority::Authoritative,
        }
    }

    pub async fn initialize(client: &mut QbClient) -> Result<Self> {
        match client.sync_maindata(0).await {
            Ok(delta) if delta.full_update => {
                let mut snapshot = Self::default();
                snapshot.apply(delta)?;
                Ok(snapshot)
            }
            Ok(_) | Err(_) => {
                let torrents = client.list_torrents().await?;
                Ok(Self {
                    rid: 0,
                    by_hash: torrents.into_iter().map(|t| (t.hash.clone(), t)).collect(),
                    authority: SnapshotAuthority::Authoritative,
                })
            }
        }
    }

    /// Initialize the daemon broker exclusively from qBittorrent's synchronization feed.
    /// Unlike one-shot compatibility paths, this never falls back to `torrents/info`.
    pub async fn initialize_incremental(client: &mut QbClient) -> Result<Self> {
        let delta = client.sync_maindata(0).await?;
        if !delta.full_update {
            bail!("sync/maindata with rid=0 did not return an authoritative full update");
        }
        let mut snapshot = Self::default();
        snapshot.apply(delta)?;
        Ok(snapshot)
    }

    pub async fn refresh(&mut self, client: &mut QbClient) -> Result<()> {
        if !self.is_authoritative() {
            *self = Self::initialize(client).await?;
            return Ok(());
        }
        match client.sync_maindata(self.rid).await {
            Ok(delta) => self.apply(delta),
            Err(_) => {
                let torrents = client.list_torrents().await?;
                self.by_hash = torrents.into_iter().map(|t| (t.hash.clone(), t)).collect();
                self.rid = 0;
                self.authority = SnapshotAuthority::Authoritative;
                Ok(())
            }
        }
    }

    /// Refresh from qB's incremental feed without falling back to a full torrent listing.
    /// Interactive/read-model callers use this to avoid turning one transient sync failure into
    /// an expensive full-list request storm. The snapshot is unchanged when the request fails.
    pub async fn refresh_incremental(&mut self, client: &mut QbClient) -> Result<()> {
        if !self.is_authoritative() {
            bail!("incremental qBittorrent sync requires an authoritative snapshot");
        }
        let delta = client.sync_maindata(self.rid).await?;
        self.apply(delta)
    }

    fn apply(&mut self, delta: SyncDelta) -> Result<()> {
        let SyncDelta {
            rid,
            full_update,
            torrents,
            torrents_removed,
        } = delta;

        if !full_update && !self.is_authoritative() {
            bail!("incremental qBittorrent sync cannot initialize an empty snapshot");
        }

        if full_update {
            let mut next = HashMap::with_capacity(torrents.len());
            for (hash, patch) in torrents {
                let torrent = merge_torrent(&hash, None, patch)?;
                next.insert(hash.to_ascii_lowercase(), torrent);
            }
            self.by_hash = next;
        } else {
            // Parse every changed torrent before mutating the live snapshot. This preserves the
            // old all-or-nothing behavior without cloning every unchanged torrent on each sync.
            let mut updates = Vec::with_capacity(torrents.len());
            for (hash, patch) in torrents {
                let key = hash.to_ascii_lowercase();
                let torrent = merge_torrent(&hash, self.by_hash.get(&key), patch)?;
                updates.push((key, torrent));
            }
            for hash in torrents_removed {
                self.by_hash.remove(&hash.to_ascii_lowercase());
            }
            for (hash, torrent) in updates {
                self.by_hash.insert(hash, torrent);
            }
        }
        self.rid = rid;
        self.authority = SnapshotAuthority::Authoritative;
        Ok(())
    }

    pub fn values(&self) -> impl Iterator<Item = &Torrent> {
        self.by_hash.values()
    }
    pub fn get(&self, hash: &str) -> Option<&Torrent> {
        self.by_hash.get(hash)
    }
    pub fn to_vec(&self) -> Vec<Torrent> {
        self.by_hash.values().cloned().collect()
    }

    pub fn authority(&self) -> SnapshotAuthority {
        self.authority
    }

    pub fn is_authoritative(&self) -> bool {
        self.authority == SnapshotAuthority::Authoritative
    }

    pub fn require_authoritative(&self) -> Result<()> {
        if !self.is_authoritative() {
            bail!("qBittorrent snapshot is uninitialized; refusing absence-dependent work");
        }
        Ok(())
    }
}

fn merge_torrent(hash: &str, current: Option<&Torrent>, patch: TorrentPatch) -> Result<Torrent> {
    validate_full_hash(hash)?;
    if current.is_none()
        && (patch.name.is_none()
            || patch.progress.is_none()
            || patch.ratio.is_none()
            || patch.state.is_none())
    {
        bail!("new torrent sync row is missing required fields");
    }
    if patch
        .hash
        .as_deref()
        .is_some_and(|returned| !returned.eq_ignore_ascii_case(hash))
    {
        bail!("torrent sync patch hash does not match map key");
    }
    let mut torrent = current.cloned().unwrap_or_default();
    macro_rules! apply {
        ($($field:ident),+ $(,)?) => {
            $(if let Some(value) = patch.$field { torrent.$field = value; })+
        };
    }
    apply!(
        hash,
        name,
        progress,
        ratio,
        state,
        content_path,
        save_path,
        added_on,
        magnet_uri,
        has_metadata,
        dlspeed,
        upspeed,
        eta,
        num_seeds,
        num_complete,
        amount_left,
        size,
        total_size,
        tracker,
        infohash_v1,
        infohash_v2,
        completion_on,
        last_activity,
        category,
        tags,
        force_start,
    );
    torrent.hash = hash.to_ascii_lowercase();
    Ok(torrent)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hash(character: char) -> String {
        character.to_string().repeat(40)
    }

    fn torrent_value(hash: &str, name: &str, progress: serde_json::Value) -> TorrentPatch {
        serde_json::from_value(serde_json::json!({
            "hash": hash,
            "name": name,
            "progress": progress,
            "ratio": 0.0,
            "state": "downloading"
        }))
        .unwrap()
    }

    #[test]
    fn failed_incremental_delta_does_not_partially_mutate_snapshot() {
        let mut snapshot = TorrentSnapshot::default();
        let a = hash('a');
        let b = hash('b');
        snapshot
            .apply(SyncDelta {
                rid: 1,
                full_update: true,
                torrents: [(
                    a.clone(),
                    torrent_value(&a, "original", serde_json::json!(0.5)),
                )]
                .into_iter()
                .collect(),
                torrents_removed: Vec::new(),
            })
            .unwrap();

        let error = snapshot
            .apply(SyncDelta {
                rid: 2,
                full_update: false,
                torrents: [(
                    b.clone(),
                    TorrentPatch {
                        hash: Some(hash('c')),
                        name: Some("invalid".to_string()),
                        progress: Some(0.5),
                        ratio: Some(0.0),
                        state: Some("downloading".to_string()),
                        ..TorrentPatch::default()
                    },
                )]
                .into_iter()
                .collect(),
                torrents_removed: vec![a.clone()],
            })
            .unwrap_err();

        assert!(error.to_string().contains("does not match map key"));
        assert_eq!(snapshot.rid, 1);
        assert_eq!(snapshot.get(&a).unwrap().name, "original");
        assert!(snapshot.get(&b).is_none());
    }

    #[test]
    fn incremental_delta_updates_only_changed_entries() {
        let mut snapshot = TorrentSnapshot::default();
        let a = hash('a');
        let b = hash('b');
        snapshot
            .apply(SyncDelta {
                rid: 1,
                full_update: true,
                torrents: [
                    (a.clone(), torrent_value(&a, "kept", serde_json::json!(0.5))),
                    (
                        b.clone(),
                        torrent_value(&b, "removed", serde_json::json!(0.5)),
                    ),
                ]
                .into_iter()
                .collect(),
                torrents_removed: Vec::new(),
            })
            .unwrap();
        snapshot
            .apply(SyncDelta {
                rid: 2,
                full_update: false,
                torrents: [(
                    a.clone(),
                    serde_json::from_value(serde_json::json!({"progress": 1.0})).unwrap(),
                )]
                .into_iter()
                .collect(),
                torrents_removed: vec![b.clone()],
            })
            .unwrap();

        assert_eq!(snapshot.rid, 2);
        assert_eq!(snapshot.get(&a).unwrap().name, "kept");
        assert_eq!(snapshot.get(&a).unwrap().progress, 1.0);
        assert!(snapshot.get(&b).is_none());
    }

    #[test]
    fn incremental_delta_cannot_authorize_an_uninitialized_snapshot() {
        let mut snapshot = TorrentSnapshot::default();
        let error = snapshot
            .apply(SyncDelta {
                rid: 1,
                full_update: false,
                torrents: HashMap::new(),
                torrents_removed: Vec::new(),
            })
            .unwrap_err();
        assert!(error.to_string().contains("cannot initialize"));
        assert_eq!(snapshot.authority(), SnapshotAuthority::Uninitialized);
    }
}
