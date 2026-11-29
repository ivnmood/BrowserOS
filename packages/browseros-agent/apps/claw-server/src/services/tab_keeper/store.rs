// neo-local
//! Saved snapshots with the history rules from `logic`.

use super::{
    logic::{self, HISTORY_MAX},
    snapshot::ProfileSnapshot,
};
use crate::{
    db::tab_snapshots::{KIND_CURRENT, KIND_HISTORY, SnapshotRow, TabSnapshotsRepository},
    error::AppResult,
};
use std::collections::{BTreeMap, BTreeSet};

/// What `rekey_to_directories` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RekeyReport {
    /// Old keys whose rows moved to a directory.
    pub moved: Vec<String>,
    /// Old keys left as they are: no current profile has their name, or several do.
    pub unmatched: Vec<String>,
}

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

    /// Moves snapshots stored under a key that is not a current profile directory to the
    /// directory of the one current profile with the same name. Older versions keyed snapshots by
    /// `browserProfileId`, which changes on every browser start. For each directory the rows of
    /// all its old keys are merged: the newest `current` stays current; the other currents and
    /// every history row become history, newest first, at most `HISTORY_MAX`. The
    /// `last_push_ms:<profile>` entries move the same way. A key whose name matches no current
    /// profile, or several, stays as it is. Running it again changes nothing.
    pub async fn rekey_to_directories(
        &self,
        current: &[(String, String)],
    ) -> AppResult<RekeyReport> {
        let dirs: BTreeSet<&str> = current.iter().map(|(d, _)| d.as_str()).collect();
        let rows = self.repo.all_rows().await?;
        let mut by_key: BTreeMap<String, Vec<&SnapshotRow>> = BTreeMap::new();
        for row in &rows {
            by_key.entry(row.profile_key.clone()).or_default().push(row);
        }
        let mut report = RekeyReport::default();
        // directory -> the old keys that move to it
        let mut moves: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (key, key_rows) in &by_key {
            if dirs.contains(key.as_str()) {
                continue;
            }
            // The name the snapshot was taken under: newest row first.
            let name = key_rows.iter().rev().find_map(|r| {
                serde_json::from_str::<serde_json::Value>(&r.json)
                    .ok()?
                    .get("profile_name")?
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
            });
            let matches: Vec<&str> = name
                .as_deref()
                .map(|n| {
                    current
                        .iter()
                        .filter(|(_, cn)| cn == n)
                        .map(|(d, _)| d.as_str())
                        .collect()
                })
                .unwrap_or_default();
            match matches.as_slice() {
                [dir] => moves
                    .entry((*dir).to_string())
                    .or_default()
                    .push(key.clone()),
                _ => {
                    tracing::warn!(
                        profile_key = key,
                        name = name.as_deref().unwrap_or(""),
                        "tab keeper: snapshots under an old profile key match no single current profile; left as they are"
                    );
                    report.unmatched.push(key.clone());
                }
            }
        }
        for (dir, sources) in moves {
            let mut group: Vec<&SnapshotRow> = Vec::new();
            for key in sources.iter().map(String::as_str).chain([dir.as_str()]) {
                group.extend(by_key.get(key).into_iter().flatten().copied());
            }
            let newest = |kind: &str| {
                group
                    .iter()
                    .filter(|r| r.kind == kind)
                    .max_by_key(|r| (r.taken_at_ms, r.id))
                    .map(|r| r.id)
            };
            let keep = newest(KIND_CURRENT);
            let mut history: Vec<&SnapshotRow> = group
                .iter()
                .filter(|r| Some(r.id) != keep)
                .copied()
                .collect();
            history.sort_by_key(|r| std::cmp::Reverse((r.taken_at_ms, r.id)));
            history.truncate(HISTORY_MAX);
            let retarget = |row: &SnapshotRow| {
                let mut value = serde_json::from_str::<serde_json::Value>(&row.json)
                    .unwrap_or(serde_json::Value::Null);
                if let Some(object) = value.as_object_mut() {
                    object.insert("profile_key".into(), dir.clone().into());
                    serde_json::to_string(&value).unwrap_or_else(|_| row.json.clone())
                } else {
                    row.json.clone()
                }
            };
            let mut new_rows: Vec<(String, i64, String)> = Vec::new();
            if let Some(row) = group.iter().find(|r| Some(r.id) == keep) {
                new_rows.push((KIND_CURRENT.to_string(), row.taken_at_ms, retarget(row)));
            }
            for row in history {
                new_rows.push((KIND_HISTORY.to_string(), row.taken_at_ms, retarget(row)));
            }
            let mut last_push: Option<i64> = None;
            for key in sources.iter().map(String::as_str).chain([dir.as_str()]) {
                if let Some(at) = self
                    .repo
                    .meta(&format!("last_push_ms:{key}"))
                    .await?
                    .and_then(|v| v.parse::<i64>().ok())
                {
                    last_push = last_push.max(Some(at));
                }
            }
            self.repo
                .merge_profiles(&sources, &dir, &new_rows, last_push)
                .await?;
            tracing::info!(
                directory = dir,
                from = ?sources,
                "tab keeper: moved snapshots from old profile ids to the profile directory"
            );
            report.moved.extend(sources);
        }
        Ok(report)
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

    // neo-local
    fn named(key: &str, name: &str, at: i64) -> (ProfileSnapshot, String) {
        let mut snap = snap(&format!("{name}.com"), 1, at);
        snap.profile_key = key.into();
        snap.profile_name = name.into();
        let json = serde_json::to_string(&snap).expect("serializes");
        (snap, json)
    }

    // neo-local
    async fn put(store: &SnapshotStore, key: &str, name: &str, current: i64, history: &[i64]) {
        let (_, json) = named(key, name, current);
        store
            .repo
            .replace_current(key, current, &json, None, 100)
            .await
            .expect("current");
        for at in history {
            let (_, json) = named(key, name, *at);
            store
                .repo
                .insert_history(key, *at, &json)
                .await
                .expect("history");
        }
    }

    // neo-local
    #[tokio::test]
    async fn rows_under_old_profile_ids_move_to_the_directory_and_merge() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let store = store(dir.path()).await?;
        put(&store, "129FBC1C", "Work", 100, &[50, 60]).await;
        put(&store, "DB39F88B", "Work", 200, &[70]).await;
        put(&store, "ABCD0000", "Nobody", 5, &[]).await;
        put(&store, "EEEE0000", "Twin", 6, &[]).await;
        put(&store, "Profile 1", "Personal", 1, &[]).await;
        store.set_meta("last_push_ms:129FBC1C", "111").await?;
        store.set_meta("last_push_ms:DB39F88B", "222").await?;
        let current = [
            ("Default".to_string(), "Work".to_string()),
            ("Profile 1".to_string(), "Personal".to_string()),
            ("Profile 2".to_string(), "Twin".to_string()),
            ("Profile 3".to_string(), "Twin".to_string()),
        ];
        let report = store.rekey_to_directories(&current).await?;
        assert_eq!(report.moved, ["129FBC1C", "DB39F88B"]);
        assert_eq!(report.unmatched, ["ABCD0000", "EEEE0000"]);

        // The newest current stays current, under the directory; the rest is history, newest first.
        let now = store.current("Default").await?.expect("current");
        assert_eq!(now.snap.taken_at_ms, 200);
        assert_eq!(now.snap.profile_key, "Default");
        let times: Vec<i64> = store
            .history("Default")
            .await?
            .iter()
            .map(|h| h.snap.taken_at_ms)
            .collect();
        assert_eq!(times, [100, 70, 60, 50]);
        assert!(
            store
                .history("Default")
                .await?
                .iter()
                .all(|h| h.snap.profile_key == "Default")
        );
        for old in ["129FBC1C", "DB39F88B"] {
            assert!(store.current(old).await?.is_none());
            assert!(store.history(old).await?.is_empty());
            assert!(store.meta(&format!("last_push_ms:{old}")).await?.is_none());
        }
        assert_eq!(
            store.meta("last_push_ms:Default").await?.as_deref(),
            Some("222")
        );
        // Names that match no one or two profiles, and current directories, stay as they were.
        assert!(store.current("ABCD0000").await?.is_some());
        assert!(store.current("EEEE0000").await?.is_some());
        assert_eq!(
            store
                .current("Profile 1")
                .await?
                .expect("kept")
                .snap
                .taken_at_ms,
            1
        );

        // Again: nothing moves.
        let again = store.rekey_to_directories(&current).await?;
        assert!(again.moved.is_empty());
        assert_eq!(store.history("Default").await?.len(), 4);
        assert_eq!(
            store
                .current("Default")
                .await?
                .expect("current")
                .snap
                .taken_at_ms,
            200
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_merge_keeps_what_the_directory_already_has_and_caps_the_history()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let store = store(dir.path()).await?;
        // The directory already has a newer current; the old key has many history rows.
        put(&store, "Default", "Work", 9_000, &[]).await;
        let many: Vec<i64> = (1..=(HISTORY_MAX as i64 + 5)).collect();
        put(&store, "OLDID", "Work", 8_000, &many).await;
        let current = [("Default".to_string(), "Work".to_string())];
        store.rekey_to_directories(&current).await?;
        assert_eq!(
            store
                .current("Default")
                .await?
                .expect("current")
                .snap
                .taken_at_ms,
            9_000
        );
        let history = store.history("Default").await?;
        assert_eq!(history.len(), HISTORY_MAX);
        // The older current (8000) is the newest history row; the oldest rows were cut.
        assert_eq!(history[0].snap.taken_at_ms, 8_000);
        Ok(())
    }
}
