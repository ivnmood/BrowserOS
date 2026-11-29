// neo-local
//! A profile the person closed stays closed. When an agent needs a page in such a profile, it gets
//! one dedicated agent window, and the person's tabs are not restored. Their windows come back only
//! when the person reopens the profile themselves.

use super::{
    TabKeeper,
    logic::is_agent_group_title,
    snapshot::{LiveWindow, live_windows, profile_contexts},
    startup::{self, plan_restore},
};
use crate::config::TabKeeperMode;
use browseros_core::BrowserSession;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, PoisonError},
};

/// An agent window with no agent tabs is closed after this long.
pub const EMPTY_GRACE_MS: i64 = 60_000;

#[derive(Debug)]
pub enum AgentWindowError {
    /// The tab keeper is not `on`, so it does not manage agent windows. The caller keeps its
    /// existing way of opening pages.
    NotActive,
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum SweepAction {
    Keep,
    /// Start the grace clock.
    MarkEmpty,
    Close,
}

/// A window that only has a new-tab page or a blank page left has no agent tabs.
#[must_use]
pub fn has_agent_tabs(window: &LiveWindow) -> bool {
    window
        .tabs
        .iter()
        .any(|t| !t.url.is_empty() && t.url != "about:blank" && !startup::is_ntp(&t.url))
}

#[must_use]
pub fn sweep_decision(has_tabs: bool, empty_since_ms: Option<i64>, now_ms: i64) -> SweepAction {
    if has_tabs {
        return SweepAction::Keep;
    }
    match empty_since_ms {
        None => SweepAction::MarkEmpty,
        Some(since) if now_ms - since >= EMPTY_GRACE_MS => SweepAction::Close,
        Some(_) => SweepAction::Keep,
    }
}

/// The profile just got its first window of the person's own.
#[must_use]
pub fn profile_reopened(previous_user_windows: Option<usize>, user_windows: usize) -> bool {
    previous_user_windows == Some(0) && user_windows >= 1
}

/// A window the person owns: not an agent window and holding no agent-group tab.
#[must_use]
pub fn is_user_window(
    window: &LiveWindow,
    agent_windows: &BTreeSet<i64>,
    agent_groups: &BTreeSet<i64>,
) -> bool {
    !agent_windows.contains(&window.window_id)
        && !window
            .tabs
            .iter()
            .any(|t| t.group_id.is_some_and(|g| agent_groups.contains(&g)))
}

async fn agent_group_ids(session: &BrowserSession) -> BTreeSet<i64> {
    let groups = session
        .cdp("Browser.getTabGroups", json!({}), None)
        .await
        .unwrap_or(Value::Null);
    groups["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| is_agent_group_title(g["title"].as_str()))
        .filter_map(|g| g["groupId"].as_i64())
        .collect()
}

fn meta_key(profile: &str) -> String {
    format!("agent_window:{profile}")
}

impl TabKeeper {
    fn agent_window_ids(&self) -> BTreeSet<i64> {
        self.agent_windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .copied()
            .collect()
    }

    async fn forget_agent_window(&self, profile: &str) {
        self.agent_windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(profile);
        let _ = self.store.set_meta(&meta_key(profile), "").await;
    }

    /// The agent window of the profile with this browser context: the existing one, or a new one
    /// created unfocused, which the person's tabs never go into. Returns its window id.
    pub async fn agent_window(
        &self,
        session: &Arc<BrowserSession>,
        profile_context: &str,
    ) -> Result<i64, AgentWindowError> {
        if self.mode != TabKeeperMode::On {
            if self.mode == TabKeeperMode::Shadow {
                tracing::info!(
                    "tab_keeper would: open an agent window for the profile with context {profile_context}"
                );
            }
            return Err(AgentWindowError::NotActive);
        }
        let failed = |e: String| AgentWindowError::Failed(e);
        let live = live_windows(session)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let profiles = session
            .cdp("Browser.getProfiles", json!({}), None)
            .await
            .unwrap_or(Value::Null);
        let contexts = profile_contexts(&live, &profiles);
        let profile = contexts
            .iter()
            .find(|(_, c)| c.as_str() == profile_context)
            .map_or_else(|| profile_context.to_string(), |(p, _)| p.clone());

        let mut known = self
            .agent_windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&profile)
            .copied();
        if known.is_none() {
            known = self.persisted_agent_window(&profile).await;
        }
        if let Some(id) = known {
            if live
                .iter()
                .any(|w| w.window_id == id && w.profile_key == profile)
            {
                self.remember_agent_window(&profile, id).await;
                return Ok(id);
            }
            self.forget_agent_window(&profile).await;
        }

        let created = session
            .cdp(
                "Browser.createWindow",
                json!({"browserContextId": profile_context, "hidden": true}),
                None,
            )
            .await
            .map_err(|e| failed(format!("createWindow: {e}")))?;
        let id = created["window"]["windowId"]
            .as_i64()
            .ok_or_else(|| failed("createWindow returned no window".into()))?;
        // Shown without being activated, so it opens behind the person's windows.
        if let Err(error) = session
            .cdp(
                "Browser.setWindowVisibility",
                json!({"windowId": id, "visible": true, "activate": false}),
                None,
            )
            .await
        {
            tracing::warn!(%error, window_id = id, "tab keeper: could not show the agent window");
        }
        tracing::info!(
            profile,
            window_id = id,
            "tab keeper: opened an agent window"
        );
        self.remember_agent_window(&profile, id).await;
        Ok(id)
    }

    async fn remember_agent_window(&self, profile: &str, id: i64) {
        self.agent_windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(profile.to_string(), id);
        if let Some(instance) = *self
            .browser_instance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            let _ = self
                .store
                .set_meta(&meta_key(profile), &format!("{id}@{instance}"))
                .await;
        }
    }

    /// An agent window saved by an earlier server run of the same browser. Window ids restart with
    /// the browser, so a saved one only counts for the browser instance that made it.
    async fn persisted_agent_window(&self, profile: &str) -> Option<i64> {
        let instance = (*self
            .browser_instance
            .lock()
            .unwrap_or_else(PoisonError::into_inner))?;
        let saved = self.store.meta(&meta_key(profile)).await.ok()??;
        let (id, saved_instance) = saved.split_once('@')?;
        (saved_instance.parse::<i64>().ok()? == instance)
            .then(|| id.parse().ok())
            .flatten()
    }

    /// Closes agent windows that have held no agent tab for a while.
    pub async fn sweep_agent_windows(&self, session: &Arc<BrowserSession>) {
        self.sweep_agent_windows_at(session, crate::clock::now_epoch_ms())
            .await;
    }

    pub(super) async fn sweep_agent_windows_at(&self, session: &Arc<BrowserSession>, now_ms: i64) {
        let entries: Vec<(String, i64)> = self
            .agent_windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(p, w)| (p.clone(), *w))
            .collect();
        if entries.is_empty() {
            return;
        }
        let Ok(live) = live_windows(session).await else {
            return;
        };
        for (profile, id) in entries {
            let Some(window) = live.iter().find(|w| w.window_id == id) else {
                self.forget_agent_window(&profile).await;
                self.empty_since
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                continue;
            };
            let since = self
                .empty_since
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                .copied();
            match sweep_decision(has_agent_tabs(window), since, now_ms) {
                SweepAction::Keep => {
                    if has_agent_tabs(window) {
                        self.empty_since
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                    }
                }
                SweepAction::MarkEmpty => {
                    self.empty_since
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id, now_ms);
                }
                SweepAction::Close => {
                    tracing::info!(
                        profile,
                        window_id = id,
                        "tab keeper: closing the agent window, no agent tabs are left"
                    );
                    if session
                        .cdp("Browser.closeWindow", json!({"windowId": id}), None)
                        .await
                        .is_ok()
                    {
                        self.stats
                            .closed
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    self.forget_agent_window(&profile).await;
                    self.empty_since
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                }
            }
        }
    }

    /// Counts each profile's own windows and returns the profiles that just got their first one:
    /// the person reopened the profile. Agent windows do not count.
    pub(super) async fn track_user_windows(&self, session: &BrowserSession) -> Vec<String> {
        let Ok(live) = live_windows(session).await else {
            return Vec::new();
        };
        let agent_windows = self.agent_window_ids();
        let agent_groups = agent_group_ids(session).await;
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for key in self.store.profiles().await.unwrap_or_default() {
            counts.insert(key, 0);
        }
        for window in &live {
            if is_user_window(window, &agent_windows, &agent_groups) {
                *counts.entry(window.profile_key.clone()).or_insert(0) += 1;
            }
        }
        let mut reopened = Vec::new();
        let mut previous = self
            .user_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in previous.keys().cloned().collect::<Vec<_>>() {
            counts.entry(key).or_insert(0);
        }
        for (key, now) in counts {
            let before = previous.insert(key.clone(), now);
            if profile_reopened(before, now) {
                reopened.push(key);
            }
        }
        reopened
    }

    /// The person reopened a profile: restores the windows its stored snapshot has and the browser
    /// does not, after the tab count settles. In shadow mode it only logs.
    pub(super) async fn handle_reopen(&self, session: &Arc<BrowserSession>, profile: &str) {
        let cancel = self.cancel.get().cloned().unwrap_or_default();
        if !startup::wait_stable(session, &cancel).await {
            return;
        }
        let result: Result<(), String> = async {
            let Some(stored) = self
                .store
                .current(profile)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(());
            };
            let live = live_windows(session).await.map_err(|e| e.to_string())?;
            let agent_windows = self.agent_window_ids();
            let agent_groups = agent_group_ids(session).await;
            let own: Vec<LiveWindow> = live
                .iter()
                .filter(|w| {
                    w.profile_key == profile && is_user_window(w, &agent_windows, &agent_groups)
                })
                .cloned()
                .collect();
            let plan = plan_restore(&stored.snap, &own);
            if plan.missing.is_empty() {
                return Ok(());
            }
            let Some(context) = own.first().and_then(|w| w.context_id.clone()) else {
                return Ok(());
            };
            if self.mode != TabKeeperMode::On {
                tracing::info!(
                    profile,
                    windows = plan.missing.len(),
                    "tab_keeper would: restore {} window(s), the profile was reopened",
                    plan.missing.len()
                );
                return Ok(());
            }
            super::restore::restore_windows(
                self,
                session,
                profile,
                &context,
                &plan.missing,
                plan.reuse,
                false,
            )
            .await?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, profile, "tab keeper: restore after a profile reopen failed");
            self.stats.set_error(format!("reopen restore: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        bridge::mock::MockCdp,
        snapshot::{LiveTab, ProfileSnapshot, TabSnap, WinSnap},
    };
    use super::*;
    use crate::db::{Database, tab_snapshots::TabSnapshotsRepository};
    use tempfile::tempdir;

    fn tab(url: &str, group: Option<i64>) -> LiveTab {
        LiveTab {
            tab_id: 1,
            window_id: 1,
            url: url.into(),
            active: false,
            pinned: false,
            group_id: group,
        }
    }

    fn window(id: i64, tabs: Vec<LiveTab>) -> LiveWindow {
        LiveWindow {
            window_id: id,
            profile_key: "Default".into(),
            profile_name: "Default".into(),
            context_id: Some("ctx".into()),
            focused: false,
            tabs,
        }
    }

    #[test]
    fn a_window_with_only_new_tab_pages_has_no_agent_tabs() {
        assert!(!has_agent_tabs(&window(
            1,
            vec![tab("chrome://newtab/", None), tab("about:blank", None)]
        )));
        assert!(has_agent_tabs(&window(
            1,
            vec![tab("chrome://newtab/", None), tab("https://a.com/", None)]
        )));
    }

    #[test]
    fn an_empty_agent_window_closes_after_the_grace() {
        assert_eq!(sweep_decision(true, Some(0), 999_999), SweepAction::Keep);
        assert_eq!(sweep_decision(false, None, 1_000), SweepAction::MarkEmpty);
        assert_eq!(
            sweep_decision(false, Some(1_000), 1_000 + EMPTY_GRACE_MS - 1),
            SweepAction::Keep
        );
        assert_eq!(
            sweep_decision(false, Some(1_000), 1_000 + EMPTY_GRACE_MS),
            SweepAction::Close
        );
    }

    #[test]
    fn only_a_zero_to_some_move_of_the_persons_windows_is_a_reopen() {
        assert!(profile_reopened(Some(0), 1));
        assert!(!profile_reopened(None, 1), "first sight is not a reopen");
        assert!(!profile_reopened(Some(1), 2));
        assert!(!profile_reopened(Some(0), 0));
    }

    #[test]
    fn agent_windows_and_agent_grouped_windows_are_not_the_persons() {
        let agent_windows = BTreeSet::from([5]);
        let agent_groups = BTreeSet::from([9]);
        assert!(!is_user_window(
            &window(5, vec![tab("https://a.com/", None)]),
            &agent_windows,
            &agent_groups
        ));
        assert!(!is_user_window(
            &window(6, vec![tab("https://a.com/", Some(9))]),
            &agent_windows,
            &agent_groups
        ));
        assert!(is_user_window(
            &window(7, vec![tab("https://a.com/", Some(3))]),
            &agent_windows,
            &agent_groups
        ));
    }

    async fn keeper(dir: &std::path::Path, mode: TabKeeperMode) -> anyhow::Result<Arc<TabKeeper>> {
        let db = Database::open(dir.join("browserclaw.sqlite")).await?;
        Ok(TabKeeper::new(mode, TabSnapshotsRepository::new(db)))
    }

    fn profiles_reply(cdp: &MockCdp) {
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[
            {"browserProfileId":"Default","name":"Work","browserContextId":"ctx"}]}),
        );
    }

    fn live_reply(cdp: &MockCdp, window_id: i64, urls: &[&str]) {
        let tabs: Vec<Value> = urls
            .iter()
            .enumerate()
            .map(|(i, u)| {
                json!({"tabId": 1000 + i, "url": u, "windowId": window_id, "index": i,
                "isActive": i == 0, "browserContextId": "ctx", "browserProfileId": "Default"})
            })
            .collect();
        cdp.set_reply("Browser.getTabs", json!({ "tabs": tabs }));
        cdp.set_reply(
            "Browser.getWindows",
            json!({"windows":[{"windowId": window_id, "windowType":"normal"}]}),
        );
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[
            {"browserProfileId":"Default","name":"Work","browserContextId":"ctx"}]}),
        );
    }

    #[tokio::test]
    async fn agent_window_is_created_hidden_then_shown_unfocused_and_reused() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        profiles_reply(&cdp);
        let first = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let create = cdp.calls_of(&["Browser.createWindow"]);
        assert_eq!(create.len(), 1);
        assert_eq!(create[0].1["browserContextId"], "ctx");
        assert_eq!(create[0].1["hidden"], true);
        let show = cdp.calls_of(&["Browser.setWindowVisibility"]);
        assert_eq!(show[0].1["activate"], false);
        assert!(cdp.calls_of(&["Browser.activateWindow"]).is_empty());

        // Now it is live: the same window comes back and nothing new is created.
        live_reply(&cdp, first, &["chrome://newtab/"]);
        let again = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(again, first);
        assert_eq!(cdp.calls_of(&["Browser.createWindow"]).len(), 1);

        // It is gone: a new one is made.
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        cdp.set_reply("Browser.getWindows", json!({"windows":[]}));
        let third = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_ne!(third, first);
        Ok(())
    }

    #[tokio::test]
    async fn agent_window_is_not_managed_in_shadow_or_off() -> anyhow::Result<()> {
        for mode in [TabKeeperMode::Shadow, TabKeeperMode::Off] {
            let dir = tempdir()?;
            let keeper = keeper(dir.path(), mode).await?;
            let cdp = MockCdp::new(Vec::new(), json!(null));
            let session = cdp.session();
            assert!(matches!(
                keeper.agent_window(&session, "ctx").await,
                Err(AgentWindowError::NotActive)
            ));
            assert!(cdp.methods().is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_agent_window_is_swept_and_one_with_a_tab_stays() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        profiles_reply(&cdp);
        let id = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        live_reply(&cdp, id, &["chrome://newtab/"]);
        keeper.sweep_agent_windows_at(&session, 1_000).await;
        keeper
            .sweep_agent_windows_at(&session, 1_000 + EMPTY_GRACE_MS - 1)
            .await;
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        // An agent tab arrives: the clock resets.
        live_reply(&cdp, id, &["chrome://newtab/", "https://a.com/"]);
        keeper
            .sweep_agent_windows_at(&session, 1_000 + EMPTY_GRACE_MS)
            .await;
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        live_reply(&cdp, id, &["chrome://newtab/"]);
        keeper.sweep_agent_windows_at(&session, 200_000).await;
        keeper
            .sweep_agent_windows_at(&session, 200_000 + EMPTY_GRACE_MS)
            .await;
        let closed = cdp.calls_of(&["Browser.closeWindow"]);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].1["windowId"], id);
        Ok(())
    }

    #[tokio::test]
    async fn only_the_persons_own_new_window_reopens_a_profile() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        keeper
            .store()
            .write_current(
                "Default",
                &ProfileSnapshot {
                    profile_key: "Default".into(),
                    taken_at_ms: 1,
                    windows: vec![WinSnap {
                        tabs: vec![TabSnap {
                            url: "https://mine.com/".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        profiles_reply(&cdp);
        assert!(
            keeper.track_user_windows(&session).await.is_empty(),
            "profile has no window"
        );

        // The server opens an agent window: the profile stays closed to the person.
        let agent = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        live_reply(&cdp, agent, &["chrome://newtab/", "https://agent.com/"]);
        assert!(keeper.track_user_windows(&session).await.is_empty());

        // The person opens a window of their own.
        live_reply(&cdp, 4242, &["chrome://newtab/"]);
        assert_eq!(keeper.track_user_windows(&session).await, ["Default"]);
        assert!(
            keeper.track_user_windows(&session).await.is_empty(),
            "reported once"
        );
        Ok(())
    }
}
