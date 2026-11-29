// neo-local
//! What the tab keeper's HTTP routes and page ask of it. These run when the person asks, in
//! `shadow` mode as well as `on`; only `off` refuses.

use super::{
    TabKeeper,
    restore::restore_windows,
    snapshot::{ProfileSnapshot, live_windows, profile_contexts, read_profile_contexts},
    store::StoredSnapshot,
};
use crate::config::TabKeeperMode;
use browseros_core::BrowserSession;
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Debug)]
pub enum AdminError {
    /// The tab keeper is `off`.
    Off,
    // neo-local
    /// The tab keeper is in `shadow` mode, which changes nothing in the browser. Carries the mode.
    NotOn(&'static str),
    NotFound(String),
    /// The browser or the profile cannot be reached right now.
    Unavailable(String),
    Failed(String),
}

fn summary(stored: &StoredSnapshot) -> Value {
    let snap: &ProfileSnapshot = &stored.snap;
    let groups: Vec<&str> = snap
        .windows
        .iter()
        .flat_map(|w| w.groups.iter())
        .map(|g| g.title.as_str())
        .filter(|t| !t.is_empty())
        .take(3)
        .collect();
    json!({
        "id": stored.id,
        "takenAtMs": snap.taken_at_ms,
        "windowCount": snap.windows.len(),
        "tabCount": snap.windows.iter().map(|w| w.tabs.len()).sum::<usize>(),
        "groups": groups,
    })
}

impl TabKeeper {
    // neo-local
    /// Restore and unload change the browser, so they run only in `on` mode. `shadow` never
    /// changes the browser, not even when the person asks over HTTP.
    pub fn require_on(&self) -> Result<(), AdminError> {
        match self.mode {
            TabKeeperMode::On => Ok(()),
            TabKeeperMode::Off => Err(AdminError::Off),
            TabKeeperMode::Shadow => Err(AdminError::NotOn(self.mode.as_str())),
        }
    }

    /// Mode, last snapshot per profile, bridge status per profile, counters and the last error.
    pub async fn state_json(&self, session: Option<&Arc<BrowserSession>>) -> Value {
        let mut workers: Option<BTreeSet<String>> = None;
        let mut contexts = Default::default();
        let mut windows = Vec::new();
        if let Some(session) = session {
            workers = self
                .bridge
                .contexts(session)
                .await
                .ok()
                .map(|c| c.into_iter().collect());
            if let Ok(live) = live_windows(session).await {
                let profiles = session
                    .cdp("Browser.getProfiles", json!({}), None)
                    .await
                    .unwrap_or(Value::Null);
                contexts = profile_contexts(&live, &profiles);
                windows = live
                    .iter()
                    .map(|w| {
                        json!({"windowId": w.window_id, "profileKey": w.profile_key,
                               "profileName": w.profile_name, "tabCount": w.tabs.len(),
                               "focused": w.focused})
                    })
                    .collect();
            }
        }
        let last = self.stats.last_snapshots();
        let mut profiles = Vec::new();
        for key in self.store.profiles().await.unwrap_or_default() {
            let stored = self.store.current(&key).await.ok().flatten();
            let bridge = match (&workers, contexts.get(&key)) {
                (None, _) => "unavailable",
                (Some(w), Some(c)) if w.contains(c) => "ok",
                _ => "noWorker",
            };
            profiles.push(json!({
                "profileKey": key,
                "profileName": stored.as_ref().map(|s| s.snap.profile_name.clone()),
                "lastSnapshotMs": last.get(&key).copied()
                    .or_else(|| stored.as_ref().map(|s| s.snap.taken_at_ms)),
                "bridge": bridge,
            }));
        }
        let count = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
        json!({
            "mode": self.mode.as_str(),
            "writesFrozen": self.writes_frozen(),
            "profiles": profiles,
            "windows": windows,
            "counters": {
                "discarded": count(&self.stats.discarded),
                "closed": count(&self.stats.closed),
                "restored": count(&self.stats.restored),
            },
            "lastError": self.stats.last_error(),
        })
    }

    /// The current snapshot and history of one profile, or of every profile.
    pub async fn snapshots_json(&self, profile: Option<&str>) -> Result<Value, AdminError> {
        let failed = |e: crate::error::AppError| AdminError::Failed(e.to_string());
        let keys = match profile {
            Some(p) => vec![p.to_string()],
            None => self.store.profiles().await.map_err(failed)?,
        };
        let mut out = Vec::new();
        for key in keys {
            let current = self.store.current(&key).await.map_err(failed)?;
            let history = self.store.history(&key).await.map_err(failed)?;
            out.push(json!({
                "profileKey": key,
                "current": current.as_ref().map(summary),
                "history": history.iter().map(summary).collect::<Vec<_>>(),
            }));
        }
        Ok(json!({ "profiles": out }))
    }

    /// Reopens every window of a stored snapshot as new windows, discarded.
    pub async fn restore_snapshot(
        &self,
        session: &Arc<BrowserSession>,
        id: i64,
    ) -> Result<Value, AdminError> {
        self.require_on()?;
        let stored = self
            .store
            .get(id)
            .await
            .map_err(|e| AdminError::Failed(e.to_string()))?
            .ok_or_else(|| AdminError::NotFound(format!("no snapshot {id}")))?;
        let profile = stored.snap.profile_key.clone();
        let contexts = read_profile_contexts(session)
            .await
            .map_err(|e| AdminError::Unavailable(e.to_string()))?;
        let context = contexts
            .get(&profile)
            .ok_or_else(|| AdminError::Unavailable(format!("profile {profile} is not loaded")))?;
        let report = restore_windows(
            self,
            session,
            &profile,
            context,
            &stored.snap.windows,
            None,
            false,
        )
        .await
        .map_err(AdminError::Failed)?;
        Ok(json!({"windows": report.window_ids.len(), "tabs": report.tabs}))
    }

    /// Discards every tab of a window except its active one.
    pub async fn unload_others(
        &self,
        session: &Arc<BrowserSession>,
        window_id: i64,
    ) -> Result<Value, AdminError> {
        self.require_on()?;
        let tabs = session
            .cdp("Browser.getTabs", json!({"windowId": window_id}), None)
            .await
            .map_err(|e| AdminError::Unavailable(e.to_string()))?;
        let list = tabs["tabs"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            return Err(AdminError::NotFound(format!("no window {window_id}")));
        }
        let mut discarded = 0;
        for tab in list.iter().filter(|t| t["isActive"] != true) {
            let (Some(id), Some(context)) = (
                tab["tabId"].as_i64(),
                tab["liveBrowserContextId"]
                    .as_str()
                    .or_else(|| tab["browserContextId"].as_str()),
            ) else {
                continue;
            };
            match self.bridge.discard(session, context, id).await {
                Ok(true) => {
                    discarded += 1;
                    self.stats
                        .discarded
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(false) => {}
                Err(error) => tracing::debug!(%error, "tab keeper: unload could not discard a tab"),
            }
        }
        Ok(json!({"discarded": discarded}))
    }
}

#[cfg(test)]
mod tests {
    use super::super::bridge::{CLAW_EXTENSION_ID, mock::MockCdp};
    use super::*;
    use crate::db::{Database, tab_snapshots::TabSnapshotsRepository};
    use tempfile::tempdir;

    #[tokio::test]
    async fn unload_others_discards_every_inactive_tab_of_the_window() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("browserclaw.sqlite")).await?;
        let keeper = TabKeeper::new(TabKeeperMode::On, TabSnapshotsRepository::new(db));
        let cdp = MockCdp::new(
            vec![json!({"type":"service_worker","targetId":"w",
                "url":format!("chrome-extension://{CLAW_EXTENSION_ID}/b.js"),
                "browserContextId":"ctx"})],
            json!(true),
        );
        cdp.set_reply(
            "Browser.getTabs",
            json!({"tabs":[
                {"tabId":1,"isActive":true,"browserContextId":"ctx"},
                {"tabId":2,"isActive":false,"browserContextId":"ctx"},
                {"tabId":3,"isActive":false,"browserContextId":"ctx"}]}),
        );
        let session = cdp.session();
        let result = keeper
            .unload_others(&session, 9)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(result["discarded"], 2);
        let exprs = cdp.expressions();
        assert_eq!(exprs.len(), 2);
        assert!(exprs[0].contains("chrome.tabs.discard(2)"));
        assert!(exprs[1].contains("chrome.tabs.discard(3)"));
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn shadow_mode_refuses_actions_and_sends_nothing() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("browserclaw.sqlite")).await?;
        let keeper = TabKeeper::new(TabKeeperMode::Shadow, TabSnapshotsRepository::new(db));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        assert!(matches!(
            keeper.unload_others(&session, 1).await,
            Err(AdminError::NotOn("shadow"))
        ));
        assert!(matches!(
            keeper.restore_snapshot(&session, 1).await,
            Err(AdminError::NotOn("shadow"))
        ));
        assert!(cdp.methods().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn off_mode_refuses_actions() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("browserclaw.sqlite")).await?;
        let keeper = TabKeeper::new(TabKeeperMode::Off, TabSnapshotsRepository::new(db));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        assert!(matches!(
            keeper.unload_others(&session, 1).await,
            Err(AdminError::Off)
        ));
        assert!(matches!(
            keeper.restore_snapshot(&session, 1).await,
            Err(AdminError::Off)
        ));
        assert!(cdp.methods().is_empty());
        Ok(())
    }
}
