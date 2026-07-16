use std::collections::HashMap;

use anyhow::{Context, Result};

use crate::qb::{QbClient, SyncDelta, Torrent};

#[derive(Debug, Default)]
pub struct TorrentSnapshot {
    rid: u64,
    by_hash: HashMap<String, Torrent>,
}

impl TorrentSnapshot {
    pub async fn initialize(client: &mut QbClient) -> Result<Self> {
        match client.sync_maindata(0).await {
            Ok(delta) => {
                let mut snapshot = Self::default();
                snapshot.apply(delta)?;
                Ok(snapshot)
            }
            Err(_) => {
                let torrents = client.list_torrents().await?;
                Ok(Self {
                    rid: 0,
                    by_hash: torrents.into_iter().map(|t| (t.hash.clone(), t)).collect(),
                })
            }
        }
    }

    pub async fn refresh(&mut self, client: &mut QbClient) -> Result<()> {
        match client.sync_maindata(self.rid).await {
            Ok(delta) => self.apply(delta),
            Err(_) => {
                let torrents = client.list_torrents().await?;
                self.by_hash = torrents.into_iter().map(|t| (t.hash.clone(), t)).collect();
                self.rid = 0;
                Ok(())
            }
        }
    }

    fn apply(&mut self, delta: SyncDelta) -> Result<()> {
        let SyncDelta {
            rid,
            full_update,
            torrents,
            torrents_removed,
        } = delta;

        if full_update {
            let mut next = HashMap::with_capacity(torrents.len());
            for (hash, patch) in torrents {
                let torrent = merge_torrent(&hash, None, patch)?;
                next.insert(hash, torrent);
            }
            self.by_hash = next;
        } else {
            // Parse every changed torrent before mutating the live snapshot. This preserves the
            // old all-or-nothing behavior without cloning every unchanged torrent on each sync.
            let mut updates = Vec::with_capacity(torrents.len());
            for (hash, patch) in torrents {
                let torrent = merge_torrent(&hash, self.by_hash.get(&hash), patch)?;
                updates.push((hash, torrent));
            }
            for hash in torrents_removed {
                self.by_hash.remove(&hash);
            }
            for (hash, torrent) in updates {
                self.by_hash.insert(hash, torrent);
            }
        }
        self.rid = rid;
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
}

fn merge_torrent(
    hash: &str,
    current: Option<&Torrent>,
    patch: serde_json::Value,
) -> Result<Torrent> {
    let mut value = if let Some(current) = current {
        let mut base = serde_json::to_value(current).context("serialize torrent snapshot")?;
        merge_object(&mut base, patch);
        base
    } else {
        patch
    };
    if let Some(object) = value.as_object_mut() {
        object
            .entry("hash".to_string())
            .or_insert_with(|| serde_json::Value::String(hash.to_string()));
    }
    let mut torrent: Torrent = serde_json::from_value(value).context("merge torrent delta")?;
    if torrent.hash.is_empty() {
        torrent.hash = hash.to_string();
    }
    Ok(torrent)
}

fn merge_object(base: &mut serde_json::Value, patch: serde_json::Value) {
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn object_patch_preserves_old_fields() {
        let mut base = serde_json::json!({"hash":"a", "name":"old", "progress":0.5});
        merge_object(&mut base, serde_json::json!({"progress":1.0}));
        assert_eq!(base["name"], "old");
        assert_eq!(base["progress"], 1.0);
    }

    fn torrent_value(hash: &str, name: &str, progress: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "hash": hash,
            "name": name,
            "progress": progress,
            "ratio": 0.0,
            "state": "downloading"
        })
    }

    #[test]
    fn failed_incremental_delta_does_not_partially_mutate_snapshot() {
        let mut snapshot = TorrentSnapshot::default();
        snapshot
            .apply(SyncDelta {
                rid: 1,
                full_update: true,
                torrents: [(
                    "a".to_string(),
                    torrent_value("a", "original", serde_json::json!(0.5)),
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
                    "b".to_string(),
                    torrent_value("b", "invalid", serde_json::json!("not-a-number")),
                )]
                .into_iter()
                .collect(),
                torrents_removed: vec!["a".to_string()],
            })
            .unwrap_err();

        assert!(error.to_string().contains("merge torrent delta"));
        assert_eq!(snapshot.rid, 1);
        assert_eq!(snapshot.get("a").unwrap().name, "original");
        assert!(snapshot.get("b").is_none());
    }

    #[test]
    fn incremental_delta_updates_only_changed_entries() {
        let mut snapshot = TorrentSnapshot::default();
        snapshot
            .apply(SyncDelta {
                rid: 1,
                full_update: true,
                torrents: [
                    (
                        "a".to_string(),
                        torrent_value("a", "kept", serde_json::json!(0.5)),
                    ),
                    (
                        "b".to_string(),
                        torrent_value("b", "removed", serde_json::json!(0.5)),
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
                torrents: [("a".to_string(), serde_json::json!({"progress": 1.0}))]
                    .into_iter()
                    .collect(),
                torrents_removed: vec!["b".to_string()],
            })
            .unwrap();

        assert_eq!(snapshot.rid, 2);
        assert_eq!(snapshot.get("a").unwrap().name, "kept");
        assert_eq!(snapshot.get("a").unwrap().progress, 1.0);
        assert!(snapshot.get("b").is_none());
    }
}
