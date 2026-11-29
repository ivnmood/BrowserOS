// neo-local
//! A profile the person closed stays closed. When an agent needs a page in such a profile, it gets
//! one dedicated agent window, and the person's tabs are not restored. Their windows come back only
//! when the person reopens the profile themselves.
//!
//! A window is an agent window only when the server made it for an agent: through
//! `agent_window`, or through core on an agent's behalf (reported by the window provider). Every
//! other normal window is the person's.

use super::{
    TabKeeper,
    logic::{countable, is_agent_group_title},
    snapshot::{LiveWindow, ProfileSnapshot, live_windows, profile_contexts},
    startup::{self, plan_restore},
    store::SnapshotStore,
};
use crate::config::TabKeeperMode;
use browseros_core::{BrowserSession, WindowId, WindowProvider};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, Weak, atomic::Ordering},
};

/// An agent window with no agent tabs is closed after this long.
pub const EMPTY_GRACE_MS: i64 = 60_000;
/// The browser's start time is read to the second and rounded to 10 s; two reads of the same start
/// can land in neighbouring buckets.
const INSTANCE_SLACK_MS: i64 = 10_000;
/// Windows and tabs must hold still this long after a reopen before the restore reads them.
pub const REOPEN_STABLE_MS: i64 = 3_000;
const AGENT_IDS_KEY: &str = "agent_windows";
/// Most URLs remembered for one profile's agent windows.
const AGENT_URLS_MAX: usize = 300;

#[derive(Debug)]
pub enum AgentWindowError {
    /// The tab keeper is not `on`, so it does not manage agent windows. The caller keeps its
    /// existing way of opening pages.
    NotActive,
    /// The profile has a window of the person's, so agents use the usual path.
    HasUserWindow,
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

/// The tab groups agents made, as `Browser.getTabGroups` lists them. Group ids are opaque
/// strings (32 hex digits); a group's tabs are listed by their integer tab ids.
#[derive(Debug, Default, Clone)]
pub struct AgentGroups {
    pub groups: BTreeSet<String>,
    pub tabs: BTreeSet<i64>,
}

impl AgentGroups {
    #[must_use]
    pub fn holds(&self, tab_id: i64, group_id: Option<&str>) -> bool {
        self.tabs.contains(&tab_id) || group_id.is_some_and(|g| self.groups.contains(g))
    }
}

/// A window is the person's unless the server made it for an agent.
#[must_use]
pub fn is_user_window(window: &LiveWindow, agent_windows: &BTreeSet<i64>) -> bool {
    !agent_windows.contains(&window.window_id)
}

pub(super) async fn agent_group_ids(session: &BrowserSession) -> AgentGroups {
    let groups = session
        .cdp("Browser.getTabGroups", json!({}), None)
        .await
        .unwrap_or(Value::Null);
    let mut out = AgentGroups::default();
    for group in groups["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| is_agent_group_title(g["title"].as_str()))
    {
        out.groups
            .extend(group["groupId"].as_str().map(str::to_string));
        out.tabs.extend(
            group["tabIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64),
        );
    }
    out
}

/// The windows without the agent-group tabs: agent tabs in the person's window are neither
/// matched against a saved snapshot nor counted. The windows themselves stay.
#[must_use]
pub fn without_agent_tabs(live: &[LiveWindow], groups: &AgentGroups) -> Vec<LiveWindow> {
    live.iter()
        .map(|w| {
            let mut w = w.clone();
            w.tabs
                .retain(|t| !groups.holds(t.tab_id, t.group_id.as_deref()));
            w
        })
        .collect()
}

/// Takes the agent-group tabs and groups out of a snapshot, and the windows left without a tab.
pub fn drop_agent_groups(snap: &mut ProfileSnapshot, groups: &AgentGroups) {
    for window in &mut snap.windows {
        window.tabs.retain(|t| {
            !t.group_key
                .as_deref()
                .is_some_and(|g| groups.groups.contains(g))
        });
        window.groups.retain(|g| !groups.groups.contains(&g.key));
    }
    snap.windows.retain(|w| !w.tabs.is_empty());
}

// neo-local
/// Why the server counts a window as an agent window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// Made by `agent_window`: the shared window of a profile the person closed. Closed by the
    /// sweep when no agent tabs are left.
    Provider,
    /// Opened through core on an agent's behalf (`windows create`, a raw `Browser.createWindow`,
    /// a new Default window), or recognized after a browser restart. Never swept.
    CoreExplicit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AgentWin {
    origin: Origin,
    #[serde(default)]
    profile: String,
    /// Countable URLs the window holds now (replaced on each look, never grown), kept so a
    /// browser restart that restores it is recognized.
    #[serde(default)]
    urls: BTreeSet<String>,
    /// Recognized after a browser restart by this server process, not made by the server. Its
    /// tabs count as agent tabs only while an agent session owns them. Not saved: a restarted
    /// server has lost the owners (`release_all_open`), so it falls back to looking at the pages.
    #[serde(skip)]
    recognized: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    instance: i64,
    windows: BTreeMap<i64, AgentWin>,
}

#[derive(Default)]
struct Inner {
    windows: BTreeMap<i64, AgentWin>,
    /// The agent windows of the browser run before this one: profile and URL list of each.
    prev_windows: Vec<(String, BTreeSet<String>)>,
    loaded: bool,
    /// The saved set belongs to another browser run (or there is none).
    new_run: bool,
    first_look_done: bool,
}

/// The windows the server made for agents in this browser run, and how it knows them. One save
/// path writes them: it takes a lock and writes what the set holds at that moment, so two quick
/// changes cannot lose one.
pub struct AgentSet {
    inner: Mutex<Inner>,
    save_lock: tokio::sync::Mutex<()>,
    store: SnapshotStore,
    instance: Arc<Mutex<Option<i64>>>,
}

impl AgentSet {
    pub(super) fn new(store: SnapshotStore, instance: Arc<Mutex<Option<i64>>>) -> Self {
        Self {
            inner: Mutex::default(),
            save_lock: tokio::sync::Mutex::new(()),
            store,
            instance,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn ids(&self) -> BTreeSet<i64> {
        self.lock().windows.keys().copied().collect()
    }

    #[must_use]
    pub fn origin(&self, id: i64) -> Option<Origin> {
        self.lock().windows.get(&id).map(|w| w.origin)
    }

    fn insert(&self, id: i64, origin: Origin, profile: Option<&str>) {
        let mut inner = self.lock();
        let entry = inner.windows.entry(id).or_insert_with(|| AgentWin {
            origin,
            profile: String::new(),
            urls: BTreeSet::new(),
            recognized: false,
        });
        // A window the server made itself stays what it was, whoever reports it later.
        if entry.origin == Origin::CoreExplicit && origin == Origin::Provider {
            entry.origin = origin;
        }
        if let Some(profile) = profile {
            entry.profile = profile.to_string();
        }
    }

    /// Adds a window recognized after a restart.
    fn insert_recognized(&self, id: i64, origin: Origin, profile: &str, urls: BTreeSet<String>) {
        self.lock().windows.insert(
            id,
            AgentWin {
                origin,
                profile: profile.to_string(),
                urls,
                recognized: true,
            },
        );
    }

    fn is_recognized(&self, id: i64) -> bool {
        self.lock().windows.get(&id).is_some_and(|w| w.recognized)
    }

    fn remove(&self, id: i64) {
        self.lock().windows.remove(&id);
    }

    fn payload(&self) -> Option<String> {
        let instance = (*self.instance.lock().unwrap_or_else(PoisonError::into_inner))?;
        let windows = self.lock().windows.clone();
        serde_json::to_string(&Saved { instance, windows }).ok()
    }

    /// Writes the set as it is now. Called after every change; the lock keeps the writes in order.
    pub async fn save(&self) {
        let _one_at_a_time = self.save_lock.lock().await;
        if let Some(payload) = self.payload() {
            let _ = self.store.set_meta(AGENT_IDS_KEY, &payload).await;
        }
    }

    fn save_in_background(self: &Arc<Self>) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let set = self.clone();
            runtime.spawn(async move { set.save().await });
        }
    }

    /// Reads what an earlier server run saved. Window ids restart with the browser, so the ids
    /// count only for the same browser run; for another run only the URLs are kept.
    async fn load(&self) {
        if self.lock().loaded {
            return;
        }
        let Some(instance) = *self.instance.lock().unwrap_or_else(PoisonError::into_inner) else {
            return;
        };
        let saved = match self.store.meta(AGENT_IDS_KEY).await {
            Ok(saved) => saved.and_then(|s| serde_json::from_str::<Saved>(&s).ok()),
            Err(_) => return,
        };
        let mut inner = self.lock();
        if inner.loaded {
            return;
        }
        inner.loaded = true;
        match saved {
            Some(saved) if (saved.instance - instance).abs() <= INSTANCE_SLACK_MS => {
                for (id, win) in saved.windows {
                    inner.windows.entry(id).or_insert(win);
                }
            }
            Some(saved) => {
                inner.new_run = true;
                for win in saved.windows.into_values() {
                    if !win.urls.is_empty() {
                        inner.prev_windows.push((win.profile, win.urls));
                    }
                }
            }
            None => inner.new_run = true,
        }
    }

    /// True once, at the first look of a new browser run.
    fn take_first_look(&self) -> bool {
        let mut inner = self.lock();
        let first = inner.new_run && !inner.first_look_done;
        inner.first_look_done = true;
        first
    }

    /// The URL lists of the agent windows the earlier browser run had in this profile.
    fn previous_windows(&self, profile: &str) -> Vec<BTreeSet<String>> {
        self.lock()
            .prev_windows
            .iter()
            .filter(|(p, _)| p == profile)
            .map(|(_, urls)| urls.clone())
            .collect()
    }

    /// Remembers the profile and countable URLs of each live agent window, replacing what it
    /// remembered before. True when anything changed.
    fn refresh_urls(&self, live: &[LiveWindow]) -> bool {
        let mut inner = self.lock();
        let mut changed = false;
        for window in live {
            let Some(entry) = inner.windows.get_mut(&window.window_id) else {
                continue;
            };
            if entry.profile != window.profile_key {
                entry.profile.clone_from(&window.profile_key);
                changed = true;
            }
            let now: BTreeSet<String> = countable(window.tabs.iter().map(|t| t.url.as_str()))
                .into_iter()
                .take(AGENT_URLS_MAX)
                .collect();
            // A window with nothing countable keeps the last list: it may be closing down.
            if !now.is_empty() && entry.urls != now {
                entry.urls = now;
                changed = true;
            }
        }
        changed
    }
}

/// Drops saved agent windows of a profile that is not a current directory: older versions saved
/// them under `browserProfileId`, which changes on every browser start. A window with no profile
/// yet is kept. The entries are only hints for recognizing a restored window, so they are dropped
/// rather than rekeyed.
pub(super) async fn drop_agent_windows_outside(store: &SnapshotStore, dirs: &BTreeSet<String>) {
    let Ok(Some(saved)) = store.meta(AGENT_IDS_KEY).await else {
        return;
    };
    let Ok(mut saved) = serde_json::from_str::<Saved>(&saved) else {
        return;
    };
    let before = saved.windows.len();
    saved
        .windows
        .retain(|_, w| w.profile.is_empty() || dirs.contains(&w.profile));
    if saved.windows.len() != before
        && let Ok(payload) = serde_json::to_string(&saved)
    {
        let _ = store.set_meta(AGENT_IDS_KEY, &payload).await;
    }
}

/// Whether two URL lists are the same window: each covers at least 80% of the other.
#[must_use]
fn same_window(live: &BTreeSet<String>, saved: &BTreeSet<String>) -> bool {
    if live.is_empty() || saved.is_empty() {
        return false;
    }
    let both = live.intersection(saved).count();
    both * 5 >= live.len() * 4 && both * 5 >= saved.len() * 4
}

/// The index of the one saved agent window `urls` matches.
fn matching_saved(urls: &BTreeSet<String>, saved: &[BTreeSet<String>]) -> Option<usize> {
    saved.iter().position(|s| same_window(urls, s))
}

/// Whether a window the browser restored after a restart was one of an agent's: it holds tabs of
/// agent groups and nothing else but new-tab or blank pages, or its countable URLs match one
/// saved agent window of that profile (80% both ways) and none of them is in the person's own
/// stored snapshot. Returns the saved window it matched, if it matched by URLs.
#[must_use]
pub fn looks_like_agent_window(
    window: &LiveWindow,
    groups: &AgentGroups,
    saved: &[BTreeSet<String>],
    user_urls: &BTreeSet<String>,
) -> Option<Option<usize>> {
    let in_group = |t: &super::snapshot::LiveTab| groups.holds(t.tab_id, t.group_id.as_deref());
    let blank = |t: &super::snapshot::LiveTab| {
        t.url.is_empty() || t.url == "about:blank" || startup::is_ntp(&t.url)
    };
    let urls: BTreeSet<String> = countable(window.tabs.iter().map(|t| t.url.as_str()))
        .into_iter()
        .collect();
    // A page the person has in their own stored windows makes this window theirs, even when an
    // agent visited the same page or the person moved the page into an agent group.
    if urls.iter().any(|u| user_urls.contains(u)) {
        return None;
    }
    if window.tabs.iter().any(in_group) && window.tabs.iter().all(|t| in_group(t) || blank(t)) {
        return Some(None);
    }
    matching_saved(&urls, saved).map(Some)
}

/// Gives core the agent window of a profile the person has no window in, in place of a new window.
/// Only in `on` mode; in `shadow` and `off` it answers nothing, and core keeps its own path.
pub struct KeeperWindows {
    pub keeper: Arc<TabKeeper>,
    pub session: Weak<BrowserSession>,
}

impl WindowProvider for KeeperWindows {
    fn window_for_profile<'a>(&'a self, context: &'a str) -> BoxFuture<'a, Option<WindowId>> {
        Box::pin(async move {
            if self.keeper.mode != TabKeeperMode::On {
                return None;
            }
            let session = self.session.upgrade()?;
            match self.keeper.agent_window(&session, context).await {
                Ok(id) => Some(WindowId(id)),
                Err(AgentWindowError::HasUserWindow | AgentWindowError::NotActive) => None,
                Err(error) => {
                    tracing::warn!(?error, "tab keeper: no agent window; core opens its own");
                    None
                }
            }
        })
    }

    fn window_created_for_agent(&self, window: WindowId) {
        if self.keeper.mode == TabKeeperMode::Off {
            return;
        }
        self.keeper.mark_agent_window(window.0);
    }

    fn is_agent_window(&self, window: WindowId) -> bool {
        self.keeper.mode == TabKeeperMode::On && self.keeper.agent.origin(window.0).is_some()
    }

    fn is_provider_window(&self, window: WindowId) -> bool {
        self.keeper.mode == TabKeeperMode::On
            && self.keeper.agent.origin(window.0) == Some(Origin::Provider)
    }
}

impl TabKeeper {
    /// The windows the server made for agents in this browser run.
    pub(super) fn agent_window_ids(&self) -> BTreeSet<i64> {
        self.agent.ids()
    }

    /// Records a window core made for an agent. Called from core's window paths, so it cannot
    /// wait on the database: the save runs on its own.
    pub fn mark_agent_window(&self, id: i64) {
        self.agent.insert(id, Origin::CoreExplicit, None);
        self.agent.save_in_background();
    }

    async fn forget_agent_window(&self, id: i64) {
        self.agent.remove(id);
        self.empty_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        self.agent.save().await;
    }

    /// The ids of the person's windows among `live`: every normal window the server did not make
    /// for an agent. At the first look of a new browser run, windows the browser restored from an
    /// agent window of the run before are recognized and become agent windows.
    pub(super) async fn user_window_ids(
        &self,
        session: &BrowserSession,
        live: &[LiveWindow],
    ) -> BTreeSet<i64> {
        self.agent.load().await;
        if self.agent.take_first_look() {
            self.recognize_restored(session, live).await;
        }
        let agent = self.agent.ids();
        live.iter()
            .filter(|w| is_user_window(w, &agent))
            .map(|w| w.window_id)
            .collect()
    }

    /// First look of a new browser run: marks the windows the browser restored from agent
    /// windows of the run before. In a profile with no window of the person's, a recognized
    /// window no agent session owns a tab in is closed; one an agent still owns becomes a shared
    /// window, swept once those sessions end. In a profile with windows of the person's, it stays
    /// a window core never closes.
    async fn recognize_restored(&self, session: &BrowserSession, live: &[LiveWindow]) {
        let groups = agent_group_ids(session).await;
        let mut found: Vec<&LiveWindow> = Vec::new();
        let mut profiles: BTreeMap<String, (Vec<BTreeSet<String>>, BTreeSet<String>)> =
            BTreeMap::new();
        for window in live {
            if !profiles.contains_key(&window.profile_key) {
                let user_urls: BTreeSet<String> =
                    match self.store.current(&window.profile_key).await {
                        Ok(Some(stored)) => countable(
                            stored
                                .snap
                                .windows
                                .iter()
                                .flat_map(|w| w.tabs.iter().map(|t| t.url.as_str())),
                        )
                        .into_iter()
                        .collect(),
                        _ => BTreeSet::new(),
                    };
                profiles.insert(
                    window.profile_key.clone(),
                    (self.agent.previous_windows(&window.profile_key), user_urls),
                );
            }
            let (saved, user_urls) = profiles
                .get_mut(&window.profile_key)
                .expect("inserted above");
            let Some(matched) = looks_like_agent_window(window, &groups, saved, user_urls) else {
                continue;
            };
            // Each saved window answers for one live window.
            if let Some(index) = matched {
                saved.remove(index);
            }
            found.push(window);
        }
        let agent_ids: BTreeSet<i64> = found.iter().map(|w| w.window_id).collect();
        for window in &found {
            // A window with only new-tab or blank pages is not a reason to keep the profile's
            // restored agent window out of the sweep.
            let has_user_window = live.iter().any(|w| {
                w.profile_key == window.profile_key
                    && !agent_ids.contains(&w.window_id)
                    && has_agent_tabs(w)
            });
            let urls: BTreeSet<String> = countable(window.tabs.iter().map(|t| t.url.as_str()))
                .into_iter()
                .collect();
            tracing::info!(
                window_id = window.window_id,
                profile = window.profile_key,
                "tab keeper: the browser restored an agent window; not the person's"
            );
            let mut origin = Origin::CoreExplicit;
            if !has_user_window && self.mode == TabKeeperMode::On {
                if self.window_has_owned_tabs(window).await {
                    origin = Origin::Provider;
                } else {
                    tracing::info!(
                        window_id = window.window_id,
                        "tab keeper: closing a restored agent window no session owns"
                    );
                    // Kept in the set until the sweep sees it gone: it is not the person's.
                    origin = Origin::Provider;
                    if session
                        .cdp(
                            "Browser.closeWindow",
                            json!({"windowId": window.window_id}),
                            None,
                        )
                        .await
                        .is_ok()
                    {
                        self.stats.closed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            self.agent
                .insert_recognized(window.window_id, origin, &window.profile_key, urls);
        }
        self.agent.save().await;
    }

    /// Whether an agent session still owns a page of the window. When the ledger cannot answer,
    /// the window counts as owned.
    async fn window_has_owned_tabs(&self, window: &LiveWindow) -> bool {
        let Some(ledger) = self.session_tabs.get() else {
            return true;
        };
        for tab in &window.tabs {
            if tab.url.is_empty() || tab.url == "about:blank" || startup::is_ntp(&tab.url) {
                continue;
            }
            if ledger.open_owner_exists(tab.tab_id).await.unwrap_or(true) {
                return true;
            }
        }
        false
    }

    /// Removes the tabs lazy start must leave alone: tabs in an agent group, and tabs an agent
    /// session owns. Only tabs it could discard are looked up in the ledger.
    pub(super) async fn drop_agent_tabs(
        &self,
        tabs: &mut Vec<super::bridge::ExtTab>,
        agent_groups: &AgentGroups,
    ) {
        // `ExtTab.group_id` is chrome.tabs' own integer, not the browser's string id: match by
        // tab id.
        tabs.retain(|t| !agent_groups.holds(t.id, None));
        let Some(ledger) = self.session_tabs.get() else {
            return;
        };
        let mut keep = Vec::with_capacity(tabs.len());
        for tab in tabs.drain(..) {
            let candidate = !tab.active && !tab.discarded && tab.url.starts_with("http");
            // When the ledger cannot answer, the tab is treated as owned: leave it alone.
            let owned = candidate && ledger.open_owner_exists(tab.id).await.unwrap_or(true);
            if !owned {
                keep.push(tab);
            }
        }
        *tabs = keep;
    }

    /// The agent window of the profile with this browser context: the existing one, or a new one
    /// created unfocused, which the person's tabs never go into. Only for a profile that has no
    /// window of the person's. Returns its window id.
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
        // One at a time, so two agents opening pages together share one window.
        let _one_at_a_time = self.agent_window_lock.lock().await;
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

        self.agent.load().await;
        let agent = self.agent_window_ids();
        let here = || live.iter().filter(|w| w.profile_key == profile);
        if here().any(|w| is_user_window(w, &agent)) {
            return Err(AgentWindowError::HasUserWindow);
        }
        if let Some(existing) = here()
            .filter(|w| agent.contains(&w.window_id))
            .map(|w| w.window_id)
            .min()
        {
            // An agent is about to put a page in it: it is not empty any more.
            self.empty_since
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&existing);
            return Ok(existing);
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
        // Marked before anything else can look: it is an agent window from the first moment.
        self.agent.insert(id, Origin::Provider, Some(&profile));
        self.agent.save().await;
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
        self.empty_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        Ok(id)
    }

    /// Closes agent windows that have held no agent tab for a while.
    pub async fn sweep_agent_windows(&self, session: &Arc<BrowserSession>) {
        self.sweep_agent_windows_at(session, crate::clock::now_epoch_ms())
            .await;
    }

    pub(super) async fn sweep_agent_windows_at(&self, session: &Arc<BrowserSession>, now_ms: i64) {
        // Shadow and off never close anything.
        if self.mode != TabKeeperMode::On {
            return;
        }
        self.agent.load().await;
        // Only the shared windows the server made itself (`Provider`) are closed when empty.
        // A window an agent asked core for was made on purpose, and is left to the agent.
        let shared: Vec<i64> = self
            .agent
            .ids()
            .into_iter()
            .filter(|id| self.agent.origin(*id) == Some(Origin::Provider))
            .collect();
        if shared.is_empty() {
            return;
        }
        let Ok(live) = live_windows(session).await else {
            return;
        };
        for id in shared {
            let Some(window) = live.iter().find(|w| w.window_id == id) else {
                self.forget_agent_window(id).await;
                continue;
            };
            let since = self
                .empty_since
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                .copied();
            // A window recognized after a restart holds agent tabs only while a session owns one.
            let has_tabs = if self.agent.is_recognized(id) {
                self.window_has_owned_tabs(window).await
            } else {
                has_agent_tabs(window)
            };
            match sweep_decision(has_tabs, since, now_ms) {
                SweepAction::Keep => {
                    if has_tabs {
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
                        profile = window.profile_key,
                        window_id = id,
                        "tab keeper: closing the agent window, no agent tabs are left"
                    );
                    if session
                        .cdp("Browser.closeWindow", json!({"windowId": id}), None)
                        .await
                        .is_ok()
                    {
                        self.stats.closed.fetch_add(1, Ordering::Relaxed);
                    }
                    self.forget_agent_window(id).await;
                }
            }
        }
    }

    /// Counts each profile's own windows and returns the profiles that just got their first one:
    /// the person reopened the profile. Agent windows do not count.
    #[cfg(test)]
    pub(super) async fn track_user_windows(&self, session: &BrowserSession) -> Vec<String> {
        self.observe_user_windows(session)
            .await
            .map(|(reopened, _)| reopened)
            .unwrap_or_default()
    }

    /// `track_user_windows`, and the ids of the person's windows. `None` when the browser's
    /// windows cannot be read.
    pub(super) async fn observe_user_windows(
        &self,
        session: &BrowserSession,
    ) -> Option<(Vec<String>, BTreeSet<i64>)> {
        let live = live_windows(session).await.ok()?;
        let user_ids = self.user_window_ids(session, &live).await;
        // What the agent windows hold now, in case the browser restores them after a restart.
        if self.agent.refresh_urls(&live) {
            self.agent.save().await;
        }
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for key in self.store.profiles().await.unwrap_or_default() {
            counts.insert(key, 0);
        }
        for window in &live {
            if user_ids.contains(&window.window_id) {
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
        Some((reopened, user_ids))
    }

    /// The person reopened a profile: waits until its windows and tabs hold still (the browser
    /// may be restoring several windows), then restores the windows its stored snapshot has and
    /// the browser does not. In shadow mode it only logs.
    pub(super) async fn handle_reopen(&self, session: &Arc<BrowserSession>, profile: &str) {
        let cancel = self.cancel.get().cloned().unwrap_or_default();
        if !startup::wait_settled(session, &cancel, REOPEN_STABLE_MS).await {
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
            let user_ids = self.user_window_ids(session, &live).await;
            let groups = agent_group_ids(session).await;
            let own: Vec<LiveWindow> = without_agent_tabs(&live, &groups)
                .into_iter()
                .filter(|w| w.profile_key == profile && user_ids.contains(&w.window_id))
                .collect();
            if own.is_empty() {
                // The window that looked like a reopen was an agent's, or is gone.
                return Ok(());
            }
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
    use std::time::Duration;
    use tempfile::tempdir;

    fn tab(url: &str, group: Option<&str>) -> LiveTab {
        LiveTab {
            tab_id: 1,
            window_id: 1,
            url: url.into(),
            active: false,
            pinned: false,
            group_id: group.map(str::to_string),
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
    fn only_windows_made_for_agents_are_not_the_persons() {
        let agent_windows = BTreeSet::from([5]);
        assert!(!is_user_window(
            &window(5, vec![tab("https://a.com/", None)]),
            &agent_windows
        ));
        // A window of the person's with an agent-group tab in it is still theirs.
        assert!(is_user_window(
            &window(6, vec![tab("https://a.com/", Some("g9"))]),
            &agent_windows
        ));
        assert!(is_user_window(
            &window(7, vec![tab("https://a.com/", None)]),
            &agent_windows
        ));
    }

    // neo-local
    #[tokio::test]
    async fn agent_tabs_leave_the_persons_window_but_the_window_stays() -> anyhow::Result<()> {
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        cdp.set_reply(
            "Browser.getTabGroups",
            json!({"groups":[
                {"groupId":"251EA38E3DADA90817518181D96716BE","title":"claude/task","tabIds":[1]},
                {"groupId":"B6C0FFEE00000000000000000000AAAA","title":"Recipes","tabIds":[2]}]}),
        );
        let groups = agent_group_ids(&session).await;
        let mut agent_tab = tab("https://a.com/", Some("251EA38E3DADA90817518181D96716BE"));
        agent_tab.tab_id = 1;
        let mut mine = tab("https://b.com/", Some("B6C0FFEE00000000000000000000AAAA"));
        mine.tab_id = 2;
        let live = [window(9, vec![agent_tab, mine])];
        let stripped = without_agent_tabs(&live, &groups);
        assert_eq!(stripped.len(), 1, "the window stays");
        assert_eq!(stripped[0].tabs.len(), 1);
        assert_eq!(stripped[0].tabs[0].url, "https://b.com/");
        Ok(())
    }

    async fn keeper(dir: &std::path::Path, mode: TabKeeperMode) -> anyhow::Result<Arc<TabKeeper>> {
        let db = Database::open(dir.join("browserclaw.sqlite")).await?;
        Ok(TabKeeper::new(mode, TabSnapshotsRepository::new(db)))
    }

    fn profiles_reply(cdp: &MockCdp) {
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[
            {"browserProfileId":"667376500F94C1A2B3D4E5F600112233","directory":"Default","name":"Work","browserContextId":"ctx"}]}),
        );
    }

    fn live_reply(cdp: &MockCdp, window_id: i64, urls: &[&str]) {
        live_windows_reply(cdp, &[(window_id, false, urls)]);
    }

    /// The browser's windows: `(window id, focused, tab urls)`.
    fn live_windows_reply(cdp: &MockCdp, windows: &[(i64, bool, &[&str])]) {
        let tabs: Vec<Value> = windows
            .iter()
            .flat_map(|(window_id, _, urls)| {
                urls.iter().enumerate().map(move |(i, u)| {
                    json!({"tabId": window_id * 1000 + i as i64, "url": u, "windowId": window_id,
                    "index": i, "isActive": i == 0, "browserContextId": "ctx",
                    "browserProfileId": "667376500F94C1A2B3D4E5F600112233"})
                })
            })
            .collect();
        cdp.set_reply("Browser.getTabs", json!({ "tabs": tabs }));
        let list: Vec<Value> = windows
            .iter()
            .map(|(id, focused, _)| json!({"windowId": id, "windowType":"normal", "isActive": focused}))
            .collect();
        cdp.set_reply("Browser.getWindows", json!({ "windows": list }));
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[
            {"browserProfileId":"667376500F94C1A2B3D4E5F600112233","directory":"Default","name":"Work","browserContextId":"ctx"}]}),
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

        // Any other window is the person's, focused or not.
        live_reply(&cdp, 4243, &["chrome://newtab/"]);
        assert_eq!(keeper.track_user_windows(&session).await, ["Default"]);
        assert!(
            keeper.track_user_windows(&session).await.is_empty(),
            "reported once"
        );
        Ok(())
    }

    // neo-local
    fn store_current(url: &str) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_key: "Default".into(),
            taken_at_ms: 1,
            windows: vec![WinSnap {
                tabs: vec![TabSnap {
                    url: url.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    // neo-local
    #[tokio::test]
    async fn a_snapshot_skips_an_agent_only_profile_and_keeps_loose_tabs_of_an_agent_window()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        keeper
            .store()
            .write_current("Default", &store_current("https://mine.com/"))
            .await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(&cdp, &[]);
        // First look: the profile is closed.
        keeper.snapshot_once(&session).await;
        let agent = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;

        // Only the agent window is open: the stored snapshot stays as the person left it.
        live_windows_reply(
            &cdp,
            &[(agent, false, &["chrome://newtab/", "https://agent.com/"])],
        );
        keeper.snapshot_once(&session).await;
        let kept = keeper
            .store()
            .current("Default")
            .await?
            .ok_or_else(|| anyhow::anyhow!("gone"))?;
        assert_eq!(kept.snap.taken_at_ms, 1);
        assert_eq!(kept.snap.windows[0].tabs[0].url, "https://mine.com/");

        // The person opens a window: only that one is saved, not the agent's.
        live_windows_reply(
            &cdp,
            &[
                (agent, false, &["chrome://newtab/", "https://agent.com/"]),
                (77, true, &["https://new.com/"]),
            ],
        );
        keeper.freeze_writes(false).await;
        keeper.snapshot_once(&session).await;
        let now = keeper
            .store()
            .current("Default")
            .await?
            .ok_or_else(|| anyhow::anyhow!("gone"))?;
        let urls: Vec<&str> = now
            .snap
            .windows
            .iter()
            .flat_map(|w| w.tabs.iter().map(|t| t.url.as_str()))
            .collect();
        // The agent window is not a window of the snapshot, but a tab outside the agent groups
        // in it is kept: the person may have opened it.
        assert_eq!(now.snap.windows.len(), 2, "{urls:?}");
        assert!(urls.contains(&"https://agent.com/"), "{urls:?}");
        assert!(urls.contains(&"https://new.com/"), "{urls:?}");
        assert!(!urls.contains(&"chrome://newtab/"), "{urls:?}");
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn every_window_the_server_did_not_make_for_an_agent_is_the_persons() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(
            &cdp,
            &[
                (1, false, &["https://a.com/"]),
                (2, false, &["https://b.com/"]),
            ],
        );
        let live = live_windows(&session).await?;
        assert_eq!(
            keeper.user_window_ids(&session, &live).await,
            BTreeSet::from([1, 2])
        );
        // Core made window 2 for an agent and said so.
        let provider = KeeperWindows {
            keeper: keeper.clone(),
            session: Arc::downgrade(&session),
        };
        provider.window_created_for_agent(WindowId(2));
        assert_eq!(
            keeper.user_window_ids(&session, &live).await,
            BTreeSet::from([1])
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_provider_gives_the_agent_window_only_in_on_mode() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let on = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        profiles_reply(&cdp);
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        let provider = KeeperWindows {
            keeper: on,
            session: Arc::downgrade(&session),
        };
        let first = provider.window_for_profile("ctx").await;
        assert!(first.is_some());
        let create = cdp.calls_of(&["Browser.createWindow"]);
        assert_eq!(create[0].1["hidden"], true);

        for mode in [TabKeeperMode::Shadow, TabKeeperMode::Off] {
            let dir = tempdir()?;
            let quiet = KeeperWindows {
                keeper: keeper(dir.path(), mode).await?,
                session: Arc::downgrade(&session),
            };
            let before = cdp.methods().len();
            assert_eq!(quiet.window_for_profile("ctx").await, None);
            assert_eq!(cdp.methods().len(), before, "{mode:?} sent a call");
        }
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_window_handed_to_an_agent_is_not_swept_as_empty() -> anyhow::Result<()> {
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
        // An agent asks for the window again just before the grace runs out.
        keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        keeper
            .sweep_agent_windows_at(&session, 1_000 + EMPTY_GRACE_MS)
            .await;
        assert!(
            cdp.calls_of(&["Browser.closeWindow"]).is_empty(),
            "the window was closed under the agent"
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_sweep_does_nothing_unless_the_mode_is_on() -> anyhow::Result<()> {
        for mode in [TabKeeperMode::Shadow, TabKeeperMode::Off] {
            let dir = tempdir()?;
            let keeper = keeper(dir.path(), mode).await?;
            keeper.mark_agent_window(5);
            let cdp = MockCdp::new(Vec::new(), json!(null));
            let session = cdp.session();
            live_reply(&cdp, 5, &["chrome://newtab/"]);
            keeper.sweep_agent_windows_at(&session, 1_000).await;
            keeper
                .sweep_agent_windows_at(&session, 1_000 + EMPTY_GRACE_MS)
                .await;
            assert!(cdp.methods().is_empty(), "{mode:?} touched the browser");
        }
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_saved_agent_window_counts_only_for_the_same_browser_run() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let first = keeper(dir.path(), TabKeeperMode::On).await?;
        first.note_browser_start(Some(1_700_000_004_321));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        profiles_reply(&cdp);
        let id = first
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(
            *first
                .browser_instance
                .lock()
                .map_err(|e| anyhow::anyhow!("{e}"))?,
            Some(1_700_000_000_000)
        );
        live_windows_reply(&cdp, &[(id, false, &["chrome://newtab/"])]);
        let live = live_windows(&session).await?;
        // A new server run, same browser run (start read a second later): still an agent window.
        let same = keeper(dir.path(), TabKeeperMode::On).await?;
        same.note_browser_start(Some(1_700_000_005_900));
        assert!(same.user_window_ids(&session, &live).await.is_empty());
        // A browser that started a minute later: its window ids mean something else.
        let later = keeper(dir.path(), TabKeeperMode::On).await?;
        later.note_browser_start(Some(1_700_000_064_000));
        assert_eq!(
            later.user_window_ids(&session, &live).await,
            BTreeSet::from([id])
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn an_agent_window_is_made_only_for_a_profile_without_a_window_of_the_persons()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(&cdp, &[(3, true, &["https://mine.com/"])]);
        assert!(matches!(
            keeper.agent_window(&session, "ctx").await,
            Err(AgentWindowError::HasUserWindow)
        ));
        assert!(cdp.calls_of(&["Browser.createWindow"]).is_empty());
        let provider = KeeperWindows {
            keeper,
            session: Arc::downgrade(&session),
        };
        assert_eq!(provider.window_for_profile("ctx").await, None);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_window_of_the_persons_with_an_agent_tab_stays_in_the_snapshot_without_it()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let g = "251EA38E3DADA90817518181D96716BE";
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        let tab = |id: i64, url: &str, group: Option<&str>| {
            let mut t = json!({"tabId":id,"url":url,"windowId":4,"index":id - 40,"isActive":id == 40,
                "browserContextId":"ctx","browserProfileId":"667376500F94C1A2B3D4E5F600112233"});
            if let Some(group) = group {
                t["groupId"] = json!(group);
            }
            t
        };
        cdp.set_reply(
            "Browser.getTabs",
            json!({"tabs":[tab(40,"https://mine.com/",None), tab(41,"https://agent.com/",Some(g))]}),
        );
        cdp.set_reply(
            "Browser.getWindows",
            json!({"windows":[{"windowId":4,"windowType":"normal","isActive":true}]}),
        );
        cdp.set_reply(
            "Browser.getTabGroups",
            json!({"groups":[{"groupId":g,"windowId":4,"title":"claude/x","color":"blue",
                "collapsed":false,"tabIds":[41]}]}),
        );
        profiles_reply(&cdp);
        keeper.snapshot_once(&session).await;
        let stored = keeper.store().current("Default").await?.expect("saved");
        assert_eq!(stored.snap.windows.len(), 1, "the window is kept");
        let urls: Vec<&str> = stored.snap.windows[0]
            .tabs
            .iter()
            .map(|t| t.url.as_str())
            .collect();
        assert_eq!(urls, ["https://mine.com/"]);
        assert!(stored.snap.windows[0].groups.is_empty());
        Ok(())
    }

    // neo-local
    async fn reopen_keeper(dir: &std::path::Path) -> anyhow::Result<Arc<TabKeeper>> {
        let keeper = keeper(dir, TabKeeperMode::On).await?;
        let win = |urls: &[&str]| WinSnap {
            tabs: urls
                .iter()
                .map(|u| TabSnap {
                    url: (*u).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        keeper
            .store()
            .write_current(
                "Default",
                &ProfileSnapshot {
                    profile_key: "Default".into(),
                    taken_at_ms: 1,
                    windows: vec![
                        win(&["https://a.com/", "https://a2.com/"]),
                        win(&["https://b.com/", "https://b2.com/"]),
                        win(&["https://c.com/", "https://c2.com/"]),
                    ],
                    ..Default::default()
                },
            )
            .await?;
        Ok(keeper)
    }

    // neo-local
    #[tokio::test]
    async fn a_continue_where_you_left_off_reopen_of_three_windows_opens_no_duplicates()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = reopen_keeper(dir.path()).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(&cdp, &[]);
        keeper.snapshot_once(&session).await;
        // The browser restores all three of the person's windows.
        live_windows_reply(
            &cdp,
            &[
                (11, true, &["https://a.com/", "https://a2.com/"]),
                (12, false, &["https://b.com/", "https://b2.com/"]),
                (13, false, &["https://c.com/", "https://c2.com/"]),
            ],
        );
        keeper.snapshot_once(&session).await;
        assert!(
            cdp.calls_of(&["Browser.createWindow", "Browser.createTab"])
                .is_empty(),
            "a window was restored twice"
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_reopen_restores_only_the_windows_the_browser_did_not() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = reopen_keeper(dir.path()).await?;
        let cdp = MockCdp::new(vec![], json!(true));
        let session = cdp.session();
        live_windows_reply(&cdp, &[]);
        keeper.snapshot_once(&session).await;
        live_windows_reply(
            &cdp,
            &[
                (11, true, &["https://a.com/", "https://a2.com/"]),
                (12, false, &["https://b.com/", "https://b2.com/"]),
            ],
        );
        keeper.snapshot_once(&session).await;
        let created = cdp.calls_of(&["Browser.createWindow"]);
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].1["url"], "https://c.com/");
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_window_core_made_for_an_agent_is_not_a_reopen() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = reopen_keeper(dir.path()).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(&cdp, &[]);
        keeper.snapshot_once(&session).await;
        let provider = KeeperWindows {
            keeper: keeper.clone(),
            session: Arc::downgrade(&session),
        };
        provider.window_created_for_agent(WindowId(21));
        live_windows_reply(
            &cdp,
            &[(21, false, &["chrome://newtab/", "https://agent.com/"])],
        );
        keeper.snapshot_once(&session).await;
        assert!(
            cdp.calls_of(&["Browser.createWindow", "Browser.createTab"])
                .is_empty()
        );
        let stored = keeper.store().current("Default").await?.expect("kept");
        assert_eq!(
            stored.snap.windows.len(),
            3,
            "the person's snapshot is untouched"
        );
        Ok(())
    }

    // neo-local
    /// The browser's tabs and groups: windows of `(id, [(url, group)])`.
    fn grouped_reply(cdp: &MockCdp, windows: &[(i64, &[(&str, Option<&str>)])], agent_group: &str) {
        let mut tabs = Vec::new();
        let mut list = Vec::new();
        let mut group_tabs = Vec::new();
        let mut next = 5000;
        for (window_id, entries) in windows {
            list.push(json!({"windowId": window_id, "windowType":"normal", "isActive": false}));
            for (i, (url, group)) in entries.iter().enumerate() {
                next += 1;
                let mut t = json!({"tabId": next, "url": url, "windowId": window_id, "index": i,
                    "isActive": i == 0, "browserContextId":"ctx", "browserProfileId":"667376500F94C1A2B3D4E5F600112233"});
                if let Some(g) = group {
                    t["groupId"] = json!(g);
                    group_tabs.push(next);
                }
                tabs.push(t);
            }
        }
        cdp.set_reply("Browser.getTabs", json!({ "tabs": tabs }));
        cdp.set_reply("Browser.getWindows", json!({ "windows": list }));
        cdp.set_reply(
            "Browser.getTabGroups",
            json!({"groups":[{"groupId":agent_group,"windowId":1,"title":"claude/x",
                "color":"blue","collapsed":false,"tabIds":group_tabs}]}),
        );
        profiles_reply(cdp);
    }

    const AGENT_GROUP: &str = "251EA38E3DADA90817518181D96716BE";

    // neo-local
    #[tokio::test]
    async fn an_agent_window_the_browser_restores_after_a_restart_is_not_the_persons()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        // The old run: an agent window held two pages.
        let old = keeper(dir.path(), TabKeeperMode::On).await?;
        old.note_browser_start(Some(1_700_000_000_000));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        profiles_reply(&cdp);
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        let id = old
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        live_windows_reply(
            &cdp,
            &[(
                id,
                false,
                &[
                    "chrome://newtab/",
                    "https://agent1.com/",
                    "https://agent2.com/",
                ],
            )],
        );
        old.snapshot_once(&session).await;

        // The browser restarted and restored that window with its pages, no group, new id.
        let new = keeper(dir.path(), TabKeeperMode::On).await?;
        new.note_browser_start(Some(1_700_009_000_000));
        let session = cdp.session();
        live_windows_reply(
            &cdp,
            &[(77, true, &["https://agent1.com/", "https://agent2.com/"])],
        );
        let live = live_windows(&session).await?;
        assert!(
            new.user_window_ids(&session, &live).await.is_empty(),
            "a restored agent window was taken for the person's"
        );
        assert!(new.agent_window_ids().contains(&77));

        // A window of pages the agent never had is the person's.
        let other = keeper(dir.path(), TabKeeperMode::On).await?;
        other.note_browser_start(Some(1_700_009_000_000));
        live_windows_reply(&cdp, &[(78, true, &["https://mine.com/"])]);
        let live = live_windows(&session).await?;
        assert_eq!(
            other.user_window_ids(&session, &live).await,
            BTreeSet::from([78])
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_restored_window_of_agent_group_tabs_is_an_agent_window_and_not_a_restore_target()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = reopen_keeper(dir.path()).await?;
        keeper.note_browser_start(Some(1_700_009_000_000));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        grouped_reply(
            &cdp,
            &[(
                90,
                &[
                    ("chrome://newtab/", None),
                    ("https://x.com/", Some(AGENT_GROUP)),
                    ("https://y.com/", Some(AGENT_GROUP)),
                ],
            )],
            AGENT_GROUP,
        );
        // Startup: the profile's only window is an agent window, so nothing is restored.
        super::super::startup::check(&keeper, &session)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(
            cdp.calls_of(&[
                "Browser.createWindow",
                "Browser.createTab",
                "Browser.closeTab"
            ])
            .is_empty()
        );
        assert!(keeper.agent_window_ids().contains(&90));
        // A window of only new-tab pages is not recognized: it may be the person's.
        let fresh = reopen_keeper(tempdir()?.path()).await?;
        fresh.note_browser_start(Some(1_700_009_000_000));
        live_windows_reply(&cdp, &[(91, true, &["chrome://newtab/"])]);
        let live = live_windows(&session).await?;
        assert_eq!(
            fresh.user_window_ids(&session, &live).await,
            BTreeSet::from([91])
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn only_shared_windows_are_swept_whether_or_not_the_person_has_windows()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        profiles_reply(&cdp);
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        let shared = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        keeper.mark_agent_window(900); // core made it for an agent
        // The person has a window too, and both agent windows hold only new-tab pages.
        live_windows_reply(
            &cdp,
            &[
                (3, true, &["https://mine.com/"]),
                (shared, false, &["chrome://newtab/"]),
                (900, false, &["chrome://newtab/"]),
            ],
        );
        keeper.sweep_agent_windows_at(&session, 1_000).await;
        keeper
            .sweep_agent_windows_at(&session, 1_000 + EMPTY_GRACE_MS)
            .await;
        let closed = cdp.calls_of(&["Browser.closeWindow"]);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].1["windowId"], shared);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn quick_marks_never_lose_an_id_in_the_saved_set() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        keeper.note_browser_start(Some(1_700_000_000_000));
        for id in 1..=20 {
            keeper.mark_agent_window(id);
        }
        // Background saves may still be running; one more save is ordered after them.
        keeper.agent.save().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        keeper.agent.save().await;
        let saved = keeper.store().meta("agent_windows").await?.expect("saved");
        let parsed: serde_json::Value = serde_json::from_str(&saved)?;
        assert_eq!(parsed["windows"].as_object().map_or(0, |w| w.len()), 20);
        Ok(())
    }

    // neo-local
    /// An earlier browser run in which an agent window held `urls`, and the person's own windows
    /// are stored as `user_urls` (if any). Leaves the store in `dir`.
    async fn earlier_run(
        dir: &std::path::Path,
        urls: &[&str],
        user_urls: &[&str],
    ) -> anyhow::Result<()> {
        let old = keeper(dir, TabKeeperMode::On).await?;
        old.note_browser_start(Some(1_700_000_000_000));
        if !user_urls.is_empty() {
            let win = WinSnap {
                tabs: user_urls
                    .iter()
                    .map(|u| TabSnap {
                        url: (*u).into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            old.store()
                .write_current(
                    "Default",
                    &ProfileSnapshot {
                        profile_key: "Default".into(),
                        taken_at_ms: 1,
                        windows: vec![win],
                        ..Default::default()
                    },
                )
                .await?;
        }
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        profiles_reply(&cdp);
        cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
        let id = old
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        live_windows_reply(&cdp, &[(id, false, urls)]);
        old.snapshot_once(&session).await;
        Ok(())
    }

    /// The new browser run's first look at one window holding `urls`: whether it is the agent's.
    async fn restored_is_agent(dir: &std::path::Path, urls: &[&str]) -> anyhow::Result<bool> {
        let new = keeper(dir, TabKeeperMode::On).await?;
        new.note_browser_start(Some(1_700_009_000_000));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(&cdp, &[(77, true, urls)]);
        let live = live_windows(&session).await?;
        Ok(new.user_window_ids(&session, &live).await.is_empty())
    }

    // neo-local
    #[tokio::test]
    async fn a_window_must_match_one_saved_agent_window_at_eighty_percent_both_ways()
    -> anyhow::Result<()> {
        let five: [&'static str; 5] = [
            "https://a1.com/",
            "https://a2.com/",
            "https://a3.com/",
            "https://a4.com/",
            "https://a5.com/",
        ];
        // One browser run's first look is made once, so each case starts from its own store.
        let case = |live: Vec<&'static str>| async move {
            let dir = tempdir()?;
            earlier_run(dir.path(), &five, &[]).await?;
            restored_is_agent(dir.path(), &live).await
        };
        // The same pages, and four of five: the agent's window.
        assert!(case(five.to_vec()).await?);
        assert!(case(five[..4].to_vec()).await?);
        // One page the agent also visited: not enough.
        assert!(!case(five[..1].to_vec()).await?);
        assert!(!case(five[..3].to_vec()).await?);
        // All five saved pages plus five more of the person's own: the window is bigger.
        let mut big = five.to_vec();
        big.extend([
            "https://m1.com/",
            "https://m2.com/",
            "https://m3.com/",
            "https://m4.com/",
            "https://m5.com/",
        ]);
        assert!(!case(big).await?);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn two_saved_windows_are_not_pooled_to_match_one_live_window() -> anyhow::Result<()> {
        let a = ["https://a1.com/", "https://a2.com/"];
        let b = ["https://b1.com/", "https://b2.com/"];
        let case = |live: Vec<&'static str>| async move {
            // Two agent windows in the earlier run: one saved list per window.
            let dir = tempdir()?;
            let old = keeper(dir.path(), TabKeeperMode::On).await?;
            old.note_browser_start(Some(1_700_000_000_000));
            old.agent.insert(1, Origin::CoreExplicit, Some("Default"));
            old.agent.insert(2, Origin::CoreExplicit, Some("Default"));
            let cdp = MockCdp::new(Vec::new(), json!(null));
            live_windows_reply(&cdp, &[(1, false, &a), (2, false, &b)]);
            let session = cdp.session();
            let now = live_windows(&session).await?;
            assert!(old.agent.refresh_urls(&now));
            old.agent.save().await;
            restored_is_agent(dir.path(), &live).await
        };
        // A window with the pages of both is no agent window; one with the pages of one is.
        assert!(!case(vec![a[0], a[1], b[0], b[1]]).await?);
        assert!(case(b.to_vec()).await?);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_persons_gmail_and_calendar_window_stays_theirs_though_an_agent_visited_them()
    -> anyhow::Result<()> {
        let pages = ["https://mail.google.com/", "https://calendar.google.com/"];
        let dir = tempdir()?;
        earlier_run(dir.path(), &pages, &pages).await?;
        assert!(
            !restored_is_agent(dir.path(), &pages).await?,
            "the person's own window was taken for an agent's"
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_urls_of_an_agent_window_are_replaced_each_look_not_grown() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        keeper
            .agent
            .insert(5, Origin::CoreExplicit, Some("Default"));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        live_windows_reply(&cdp, &[(5, false, &["https://a.com/", "https://b.com/"])]);
        assert!(keeper.agent.refresh_urls(&live_windows(&session).await?));
        live_windows_reply(&cdp, &[(5, false, &["https://c.com/"])]);
        assert!(keeper.agent.refresh_urls(&live_windows(&session).await?));
        let urls = keeper.agent.lock().windows[&5].urls.clone();
        assert_eq!(urls, BTreeSet::from(["https://c.com/".to_string()]));
        // Nothing new, nothing to save.
        assert!(!keeper.agent.refresh_urls(&live_windows(&session).await?));
        Ok(())
    }

    // neo-local
    async fn restored_with_ledger(
        dir: &std::path::Path,
        owned_tab: Option<i64>,
        user_window: Option<&str>,
    ) -> anyhow::Result<(
        Arc<TabKeeper>,
        Arc<crate::db::session_tabs::SessionTabLedger>,
        Arc<MockCdp>,
    )> {
        let db = Database::open(dir.join("browserclaw.sqlite")).await?;
        let keeper = TabKeeper::new(TabKeeperMode::On, TabSnapshotsRepository::new(db.clone()));
        let ledger = Arc::new(crate::db::session_tabs::SessionTabLedger::new(db));
        if let Some(tab) = owned_tab {
            ledger.enqueue_claim_tab_for_session(tab, None, "s".into(), "a".into(), 1);
            ledger.drain_writes().await;
        }
        keeper.set_session_tabs(ledger.clone());
        keeper.note_browser_start(Some(1_700_009_000_000));
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let agent_tabs: &[(&str, Option<&str>)] = &[
            ("chrome://newtab/", None),
            ("https://x.com/", Some(AGENT_GROUP)),
        ];
        if let Some(url) = user_window {
            grouped_reply(&cdp, &[(2, &[(url, None)]), (90, agent_tabs)], AGENT_GROUP);
        } else {
            grouped_reply(&cdp, &[(90, agent_tabs)], AGENT_GROUP);
        }
        let session = cdp.session();
        let live = live_windows(&session).await?;
        keeper.user_window_ids(&session, &live).await;
        Ok((keeper, ledger, cdp))
    }

    // neo-local
    #[tokio::test]
    async fn a_restored_agent_window_nobody_owns_is_closed_when_the_profile_has_no_user_window()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, _ledger, cdp) = restored_with_ledger(dir.path(), None, None).await?;
        let closed = cdp.calls_of(&["Browser.closeWindow"]);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].1["windowId"], 90);
        // It is still not the person's.
        assert!(keeper.agent_window_ids().contains(&90));
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_restored_agent_window_a_session_owns_is_swept_once_the_session_ends()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        // Tab ids of the mock start at 5001: the grouped page is 5002.
        let (keeper, ledger, cdp) = restored_with_ledger(dir.path(), Some(5002), None).await?;
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        assert_eq!(keeper.agent.origin(90), Some(Origin::Provider));
        let session = cdp.session();
        keeper.sweep_agent_windows_at(&session, 1_000).await;
        keeper
            .sweep_agent_windows_at(&session, 1_000 + EMPTY_GRACE_MS)
            .await;
        assert!(
            cdp.calls_of(&["Browser.closeWindow"]).is_empty(),
            "still owned"
        );
        // The session ends: its page is no longer an agent tab, though it is still open.
        ledger.enqueue_release_tab_for_session(5002, "s".into());
        ledger.drain_writes().await;
        keeper
            .sweep_agent_windows_at(&session, 2_000 + EMPTY_GRACE_MS)
            .await;
        keeper
            .sweep_agent_windows_at(&session, 2_000 + 2 * EMPTY_GRACE_MS)
            .await;
        assert_eq!(cdp.calls_of(&["Browser.closeWindow"]).len(), 1);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_restored_agent_window_beside_the_persons_window_is_kept_and_never_swept()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, _ledger, cdp) =
            restored_with_ledger(dir.path(), None, Some("https://mine.com/")).await?;
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        assert_eq!(keeper.agent.origin(90), Some(Origin::CoreExplicit));
        let session = cdp.session();
        keeper.sweep_agent_windows_at(&session, 1_000).await;
        keeper
            .sweep_agent_windows_at(&session, 1_000 + 2 * EMPTY_GRACE_MS)
            .await;
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_window_of_agent_group_tabs_the_person_stored_is_theirs() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        keeper.note_browser_start(Some(1_700_009_000_000));
        // The person's stored window held x.com; they moved it into an agent group.
        keeper
            .store()
            .write_current("Default", &store_current("https://x.com/"))
            .await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        grouped_reply(
            &cdp,
            &[(
                90,
                &[
                    ("chrome://newtab/", None),
                    ("https://x.com/", Some(AGENT_GROUP)),
                ],
            )],
            AGENT_GROUP,
        );
        let session = cdp.session();
        let live = live_windows(&session).await?;
        assert_eq!(
            keeper.user_window_ids(&session, &live).await,
            BTreeSet::from([90])
        );
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn after_a_server_restart_a_recognized_window_is_judged_by_its_pages_not_owners()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (first, ledger, cdp) = restored_with_ledger(dir.path(), Some(5002), None).await?;
        assert_eq!(first.agent.origin(90), Some(Origin::Provider));
        first.agent.save().await;
        // The server restarts in the same browser run: every owner is released.
        ledger.enqueue_release_tab_for_session(5002, "s".into());
        ledger.drain_writes().await;
        let second = keeper(dir.path(), TabKeeperMode::On).await?;
        second.set_session_tabs(ledger);
        second.note_browser_start(Some(1_700_009_000_000));
        let session = cdp.session();
        second.sweep_agent_windows_at(&session, 1_000).await;
        second
            .sweep_agent_windows_at(&session, 1_000 + 2 * EMPTY_GRACE_MS)
            .await;
        assert_eq!(second.agent.origin(90), Some(Origin::Provider));
        assert!(
            cdp.calls_of(&["Browser.closeWindow"]).is_empty(),
            "a window an agent still uses was closed"
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_window_with_only_new_tab_pages_does_not_keep_a_restored_agent_window_out_of_the_sweep()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, _ledger, cdp) =
            restored_with_ledger(dir.path(), Some(5003), Some("chrome://newtab/")).await?;
        // The only other window holds nothing: the profile has no window of the person's.
        assert_eq!(keeper.agent.origin(90), Some(Origin::Provider));
        assert!(cdp.calls_of(&["Browser.closeWindow"]).is_empty());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn saved_agent_windows_of_a_profile_that_is_not_a_directory_are_dropped()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        keeper.note_browser_start(Some(1_700_000_000_000));
        keeper
            .agent
            .insert(1, Origin::CoreExplicit, Some("Default"));
        keeper.agent.insert(
            2,
            Origin::CoreExplicit,
            Some("DB39F88B0A1B2C3D4E5F607182930A1B"),
        );
        keeper.agent.insert(3, Origin::CoreExplicit, None);
        keeper.agent.save().await;
        let dirs = BTreeSet::from(["Default".to_string(), "Profile 1".to_string()]);
        drop_agent_windows_outside(keeper.store(), &dirs).await;
        let saved = keeper.store().meta(AGENT_IDS_KEY).await?.expect("saved");
        let saved: Saved = serde_json::from_str(&saved)?;
        assert_eq!(saved.windows.keys().copied().collect::<Vec<_>>(), [1, 3]);
        Ok(())
    }
}
