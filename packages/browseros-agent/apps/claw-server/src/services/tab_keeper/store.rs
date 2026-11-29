// neo-local
//! Saved snapshots with the history rules from `logic`.

use super::{
    logic::{self, HISTORY_MAX},
    snapshot::ProfileSnapshot,
};
use crate::{db::tab_snapshots::TabSnapshotsRepository, error::AppResult};

/// A snapshot with the row it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSnapshot {
    pub id: i64,
    pub snap: ProfileSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written {
        pushed_history: bool,
    },
    /// The new snapshot has no tabs (all windows closed), so the last real state stays.
    SkippedEmpty,
}

#[derive(Clone)]
pub struct SnapshotStore {
    repo: TabSnapshotsRepository,
}

fn parse(id: i64, json: &str) -> Option<StoredSnapshot> {
    match serde_json::from_str::<ProfileSnapshot>(json) {
        Ok(snap) => Some(StoredSnapshot { id, snap }),
        Err(error) => {
            tracing::warn!(id, %error, "tab keeper: unreadable stored snapshot");
            None
        }
    }
}

impl SnapshotStore {
    #[must_use]
    pub fn new(repo: TabSnapshotsRepository) -> Self {
        Self { repo }
    }

    pub async fn current(&self, profile: &str) -> AppResult<Option<StoredSnapshot>> {
        Ok(self
            .repo
            .current(profile)
            .await?
            .and_then(|row| parse(row.id, &row.json)))
    }

    /// History, newest first, up to `HISTORY_MAX` entries.
    pub async fn history(&self, profile: &str) -> AppResult<Vec<StoredSnapshot>> {
        Ok(self
            .repo
            .history(profile, HISTORY_MAX as i64)
            .await?
            .into_iter()
            .filter_map(|row| parse(row.id, &row.json))
            .collect())
    }

    pub async fn get(&self, id: i64) -> AppResult<Option<StoredSnapshot>> {
        Ok(self
            .repo
            .get(id)
            .await?
            .and_then(|row| parse(row.id, &row.json)))
    }

    pub async fn profiles(&self) -> AppResult<Vec<String>> {
        self.repo.profiles().await
    }

    pub async fn is_empty(&self) -> AppResult<bool> {
        Ok(self.repo.count().await? == 0)
    }

    pub async fn write_current(
        &self,
        profile: &str,
        snap: &ProfileSnapshot,
    ) -> AppResult<WriteOutcome> {
        self.write_current_at(profile, snap, crate::clock::now_epoch_ms())
            .await
    }

    /// Writes `snap` as the profile's current snapshot. The one being replaced goes to history
    /// when `logic::should_push_history` says so.
    pub async fn write_current_at(
        &self,
        profile: &str,
        snap: &ProfileSnapshot,
        now_ms: i64,
    ) -> AppResult<WriteOutcome> {
        if logic::tab_count(Some(snap)) == 0 {
            return Ok(WriteOutcome::SkippedEmpty);
        }
        let current = self.current(profile).await?;
        let newest = self.history(profile).await?.into_iter().next();
        let last_push = self
            .repo
            .meta(&format!("last_push_ms:{profile}"))
            .await?
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        let push = logic::should_push_history(
            current.as_ref().map(|c| &c.snap),
            Some(snap),
            newest.as_ref().map(|h| &h.snap),
            last_push,
            now_ms,
        );
        let json = serde_json::to_string(snap)?;
        self.repo
            .replace_current(
                profile,
                snap.taken_at_ms,
                &json,
                push.then_some(now_ms),
                HISTORY_MAX as i64,
            )
            .await?;
        Ok(WriteOutcome::Written {
            pushed_history: push,
        })
    }

    pub async fn meta(&self, key: &str) -> AppResult<Option<String>> {
        self.repo.meta(key).await
    }

    pub async fn set_meta(&self, key: &str, value: &str) -> AppResult<()> {
        self.repo.set_meta(key, value).await
    }

    /// Whether a bookkeeping flag was set.
    pub async fn meta_flag(&self, key: &str) -> AppResult<bool> {
        Ok(self.repo.meta(key).await?.is_some())
    }

    pub async fn set_meta_flag(&self, key: &str) -> AppResult<()> {
        self.repo.set_meta(key, "1").await
    }

    /// Stores an imported history entry as is (one-time import).
    pub async fn add_history(&self, profile: &str, snap: &ProfileSnapshot) -> AppResult<()> {
        let json = serde_json::to_string(snap)?;
        self.repo
            .insert_history(profile, snap.taken_at_ms, &json)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::services::tab_keeper::snapshot::{TabSnap, WinSnap};
    use tempfile::tempdir;

    const MIN: i64 = 60 * 1000;

    async fn store(dir: &std::path::Path) -> anyhow::Result<SnapshotStore> {
        let db = Database::open(dir.join("browserclaw.sqlite")).await?;
        Ok(SnapshotStore::new(TabSnapshotsRepository::new(db)))
    }

    fn snap(base: &str, tabs: usize, at: i64) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_key: "Default".into(),
            profile_name: "Default".into(),
            taken_at_ms: at,
            live_context_id: None,
            windows: vec![WinSnap {
                window_id: 0,
                focused: true,
                tabs: (0..tabs)
                    .map(|i| TabSnap {
                        url: format!("https://{base}/{i}"),
                        ..TabSnap::default()
                    })
                    .collect(),
                groups: Vec::new(),
            }],
        }
    }

    #[tokio::test]
    async fn first_write_is_current_and_empty_snapshots_are_ignored() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let store = store(dir.path()).await?;
        assert!(store.is_empty().await?);
        assert_eq!(
            store
                .write_current_at("Default", &snap("a.com", 3, 1), 1)
                .await?,
            WriteOutcome::Written {
                pushed_history: false
            }
        );
        assert_eq!(
            store
                .write_current_at("Default", &snap("a.com", 0, 2), 2)
                .await?,
            WriteOutcome::SkippedEmpty
        );
        let current = store.current("Default").await?;
        assert_eq!(current.map(|c| c.snap.taken_at_ms), Some(1));
        assert!(store.history("Default").await?.is_empty());
        assert_eq!(store.profiles().await?, vec!["Default"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_shrink_pushes_the_old_snapshot_to_history_at_once() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let store = store(dir.path()).await?;
        store
            .write_current_at("Default", &snap("a.com", 10, 1), MIN)
            .await?;
        let outcome = store
            .write_current_at("Default", &snap("a.com", 2, 2), MIN + 1000)
            .await?;
        assert_eq!(
            outcome,
            WriteOutcome::Written {
                pushed_history: true
            }
        );
        let history = store.history("Default").await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].snap.windows[0].tabs.len(), 10);
        let by_id = store.get(history[0].id).await?;
        assert_eq!(by_id.map(|s| s.snap.taken_at_ms), Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn without_a_shrink_history_moves_at_most_every_30_minutes() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let store = store(dir.path()).await?;
        let t0 = 100 * MIN;
        store
            .write_current_at("Default", &snap("a.com", 10, 1), t0)
            .await?;
        // Different URLs but only 5 minutes later, and no push has happened yet: the first push
        // is allowed since last_push is 0.
        let first = store
            .write_current_at("Default", &snap("b.com", 10, 2), t0 + 5 * MIN)
            .await?;
        assert_eq!(
            first,
            WriteOutcome::Written {
                pushed_history: true
            }
        );
        let soon = store
            .write_current_at("Default", &snap("c.com", 10, 3), t0 + 10 * MIN)
            .await?;
        assert_eq!(
            soon,
            WriteOutcome::Written {
                pushed_history: false
            }
        );
        let later = store
            .write_current_at("Default", &snap("d.com", 10, 4), t0 + 36 * MIN)
            .await?;
        assert_eq!(
            later,
            WriteOutcome::Written {
                pushed_history: true
            }
        );
        // The current snapshot equals the newest history entry: no push even after 30 minutes.
        store
            .write_current_at("Default", &snap("c.com", 10, 5), t0 + 40 * MIN)
            .await?;
        let same = store
            .write_current_at("Default", &snap("e.com", 10, 6), t0 + 80 * MIN)
            .await?;
        assert_eq!(
            same,
            WriteOutcome::Written {
                pushed_history: false
            }
        );
        assert_eq!(store.history("Default").await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn history_keeps_20_entries_newest_first_per_profile() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let store = store(dir.path()).await?;
        let mut now = 100 * MIN;
        for i in 0..25 {
            store
                .write_current_at("Default", &snap(&format!("s{i}.com"), 10, i), now)
                .await?;
            now += 31 * MIN;
        }
        store
            .write_current_at("Other", &snap("o.com", 3, 0), now)
            .await?;
        let history = store.history("Default").await?;
        assert_eq!(history.len(), HISTORY_MAX);
        assert_eq!(history[0].snap.taken_at_ms, 23);
        assert!(store.history("Other").await?.is_empty());
        assert_eq!(store.profiles().await?, vec!["Default", "Other"]);
        Ok(())
    }

    #[tokio::test]
    async fn snapshots_survive_a_restart() -> anyhow::Result<()> {
        let dir = tempdir()?;
        {
            let store = store(dir.path()).await?;
            store
                .write_current_at("Default", &snap("a.com", 4, 7), MIN)
                .await?;
        }
        let store = store(dir.path()).await?;
        assert!(!store.is_empty().await?);
        assert_eq!(
            store
                .current("Default")
                .await?
                .map(|c| c.snap.windows[0].tabs.len()),
            Some(4)
        );
        Ok(())
    }
}
