// neo-local
//! Tab keeper: keeps the browser's windows saved in the server's database, and (in later steps)
//! restores them after a crash and unloads idle tabs. It replaces the Tab Keeper browser extension.
//!
//! Mode: `off` does nothing, `shadow` stores snapshots and only logs what it would do (prefix
//! `tab_keeper would:`), `on` acts. Hosted servers are always `off`.

pub mod admin;
pub mod agent;
pub mod bridge;
pub mod commit;
pub mod lazy;
pub mod logic;
pub mod restore;
pub mod snapshot;
pub mod startup;
pub mod store;

use self::{
    bridge::{BridgeError, ExtensionTabs},
    restore::{RestoreRecord, duplicates_to_close},
    snapshot::ProfileSnapshot,
    store::{SnapshotStore, WriteOutcome},
};
use super::browser::{BrowserService, extension_worker};
use crate::{
    config::TabKeeperMode,
    db::{session_tabs::SessionTabLedger, tab_snapshots::TabSnapshotsRepository},
};
use browseros_core::BrowserSession;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

/// The Tab Keeper browser extension this module replaces. Its storage is imported once.
pub const OLD_EXTENSION_ID: &str = "poblmancknpdekkocnompjnnplinkkij";
const DEBOUNCE: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_secs(60);
const EPOCH_CHECK: Duration = Duration::from_secs(5);
const IMPORT_META_KEY: &str = "import_done";
/// Tries to find the old extension's worker this many times, a second apart, before giving up.
const IMPORT_WORKER_TRIES: usize = 3;

/// Counters and the last error, for the state route.
#[derive(Default)]
pub struct Stats {
    pub discarded: AtomicU64,
    pub closed: AtomicU64,
    pub restored: AtomicU64,
    last_error: Mutex<Option<String>>,
    last_snapshot_ms: Mutex<BTreeMap<String, i64>>,
}

impl Stats {
    pub fn set_error(&self, message: impl Into<String>) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(message.into());
    }

    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// When each profile's snapshot was last written, by profile key.
    #[must_use]
    pub fn last_snapshots(&self) -> BTreeMap<String, i64> {
        self.last_snapshot_ms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn snapshot_written(&self, profile: &str, at_ms: i64) {
        self.last_snapshot_ms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(profile.to_string(), at_ms);
    }
}

pub struct TabKeeper {
    mode: TabKeeperMode,
    bridge: ExtensionTabs,
    store: SnapshotStore,
    frozen: AtomicBool,
    stats: Stats,
    restores: Mutex<Vec<RestoreRecord>>,
    commit_timing: Mutex<commit::CommitTiming>,
    /// The windows the server made for agents in this browser run (see `agent`).
    agent: Arc<agent::AgentSet>,
    /// When an agent window was first seen without agent tabs, by window id.
    empty_since: Mutex<BTreeMap<i64, i64>>,
    /// How many of their own windows each profile had at the last look.
    user_counts: Mutex<BTreeMap<String, usize>>,
    /// When the browser this server belongs to started; window ids only mean something within it.
    browser_instance: Arc<Mutex<Option<i64>>>,
    // neo-local
    /// One agent window is made at a time.
    agent_window_lock: tokio::sync::Mutex<()>,
    /// Which tabs an agent session owns, for lazy start.
    session_tabs: std::sync::OnceLock<Arc<SessionTabLedger>>,
    cancel: std::sync::OnceLock<CancellationToken>,
}

impl TabKeeper {
    /// `mode` is the effective mode: callers pass `Off` for a hosted server.
    #[must_use]
    pub fn new(mode: TabKeeperMode, repo: TabSnapshotsRepository) -> Arc<Self> {
        let store = SnapshotStore::new(repo);
        let browser_instance: Arc<Mutex<Option<i64>>> = Arc::default();
        Arc::new(Self {
            mode,
            bridge: ExtensionTabs::new(),
            agent: Arc::new(agent::AgentSet::new(
                store.clone(),
                browser_instance.clone(),
            )),
            store,
            frozen: AtomicBool::new(false),
            stats: Stats::default(),
            restores: Mutex::default(),
            commit_timing: Mutex::default(),
            empty_since: Mutex::default(),
            user_counts: Mutex::default(),
            browser_instance,
            agent_window_lock: tokio::sync::Mutex::new(()),
            session_tabs: std::sync::OnceLock::new(),
            cancel: std::sync::OnceLock::new(),
        })
    }

    /// Lets lazy start see which tabs an agent session owns.
    pub fn set_session_tabs(&self, ledger: Arc<SessionTabLedger>) {
        let _ = self.session_tabs.set(ledger);
    }

    #[must_use]
    pub fn mode(&self) -> TabKeeperMode {
        self.mode
    }

    #[must_use]
    pub fn bridge(&self) -> &ExtensionTabs {
        &self.bridge
    }

    #[must_use]
    pub fn store(&self) -> &SnapshotStore {
        &self.store
    }

    #[must_use]
    pub fn commit_timing(&self) -> commit::CommitTiming {
        *self
            .commit_timing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_commit_timing(&self, timing: commit::CommitTiming) {
        *self
            .commit_timing
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = timing;
    }

    #[must_use]
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// While frozen, the loop writes no snapshots. The startup check freezes writes so the state
    /// the browser had before it restarted is still stored when the check reads it.
    pub async fn freeze_writes(&self, frozen: bool) {
        self.frozen.store(frozen, Ordering::SeqCst);
    }

    #[must_use]
    pub fn writes_frozen(&self) -> bool {
        self.frozen.load(Ordering::SeqCst)
    }

    /// Starts the snapshot loop. In `off` mode the task ends at once.
    pub fn start(
        self: &Arc<Self>,
        browser: Arc<BrowserService>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let keeper = self.clone();
        let _ = keeper.cancel.set(cancel.clone());
        tokio::spawn(async move {
            if keeper.mode == TabKeeperMode::Off {
                return;
            }
            let mut first = true;
            loop {
                let session = tokio::select! {
                    () = cancel.cancelled() => return,
                    session = browser.session() => session,
                };
                let Some(session) = session else {
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    }
                };
                if std::mem::take(&mut first) {
                    keeper.first_connection(&session, &cancel).await;
                    if cancel.is_cancelled() {
                        return;
                    }
                }
                keeper.run_epoch(&browser, session, &cancel).await;
                if cancel.is_cancelled() {
                    return;
                }
            }
        })
    }

    /// Snapshots while `session` is the browser's current session. Returns when the connection
    /// epoch changes (the caller then takes the new session) or on cancel.
    async fn run_epoch(
        &self,
        browser: &BrowserService,
        session: Arc<BrowserSession>,
        cancel: &CancellationToken,
    ) {
        let epoch = session.connection().connection_epoch();
        tracing::info!(epoch, mode = self.mode.as_str(), "tab keeper attached");
        let mut events = session.cdp_events();
        self.snapshot_once(&session).await;

        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.reset();
        let mut epoch_check = tokio::time::interval(EPOCH_CHECK);
        epoch_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Set by a tab event; the snapshot runs once the browser has been quiet for DEBOUNCE.
        let mut due: Option<Instant> = None;
        loop {
            let debounce = async {
                match due {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = debounce => {
                    due = None;
                    self.snapshot_once(&session).await;
                    self.run_duplicate_guard(&session).await;
                }
                _ = tick.tick() => {
                    due = None;
                    self.snapshot_once(&session).await;
                    self.run_duplicate_guard(&session).await;
                }
                _ = epoch_check.tick() => {
                    let moved = match browser.session().await {
                        Some(current) => !Arc::ptr_eq(&current, &session),
                        None => true,
                    };
                    if moved || !session.is_connected() {
                        return;
                    }
                }
                event = events.recv() => match event {
                    Ok(event) => {
                        if is_tab_event(&event.method, &event.params) {
                            due = Some(Instant::now() + DEBOUNCE);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        events = session.cdp_events();
                        due = Some(Instant::now() + DEBOUNCE);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }

    /// Runs once, on the first connection after the server starts, before any snapshot is written:
    /// the one-time import, and after a browser start the startup check and lazy start. Writes stay
    /// frozen from a browser start until the check is over, on every path.
    async fn first_connection(
        self: &Arc<Self>,
        session: &Arc<BrowserSession>,
        cancel: &CancellationToken,
    ) {
        let parent_start = startup::parent_start_ms().await;
        let now_ms = crate::clock::now_epoch_ms();
        let browser_start = startup::is_browser_start(parent_start, now_ms);
        // neo-local: window ids only mean something within one browser run, which the browser's
        // start time (rounded to 10 s) names.
        self.note_browser_start(parent_start);
        // Dropping the guard unfreezes, so an early return or a panic cannot leave writes frozen.
        let _unfreeze = if browser_start {
            self.freeze_writes(true).await;
            Some(Unfreeze(&self.frozen))
        } else {
            None
        };
        self.rekey_stored_profiles(session).await;
        self.import_from_extension(session).await;
        if browser_start {
            tracing::info!(
                mode = self.mode.as_str(),
                "tab keeper: browser start detected"
            );
            startup::run_check(self, session, cancel).await;
            if !cancel.is_cancelled() {
                // The set is kept in its own task, so it survives this function.
                // neo-local: the windows count from the browser's start, not from now.
                let since_start_ms = parent_start.map_or(0, |start| now_ms - start).max(0);
                tokio::spawn(lazy::run(
                    self.clone(),
                    session.clone(),
                    cancel.child_token(),
                    since_start_ms,
                ));
            }
        }
    }

    /// neo-local: moves data stored under `browserProfileId` (random, new on every browser start)
    /// to the profile's directory, once. Needs the browser's profile list.
    pub(super) async fn rekey_stored_profiles(&self, session: &Arc<BrowserSession>) {
        let Ok(profiles) = session.cdp("Browser.getProfiles", json!({}), None).await else {
            return;
        };
        let infos = snapshot::profile_infos(&profiles);
        if infos.is_empty() {
            return;
        }
        let current: Vec<(String, String)> = infos
            .iter()
            .map(|i| (i.dir.clone(), i.name.clone()))
            .collect();
        if let Err(error) = self.store.rekey_to_directories(&current).await {
            tracing::warn!(%error, "tab keeper: could not move snapshots to profile directories");
            return;
        }
        let dirs: BTreeSet<String> = infos.into_iter().map(|i| i.dir).collect();
        agent::drop_agent_windows_outside(&self.store, &dirs).await;
    }

    /// Names the browser run by its parent's start time, rounded to 10 s.
    pub(super) fn note_browser_start(&self, parent_start_ms: Option<i64>) {
        *self
            .browser_instance
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = parent_start_ms.map(|s| s / 10_000 * 10_000);
    }

    /// Remembers a restore for the duplicate guard.
    pub fn record_restore(&self, record: RestoreRecord) {
        self.restores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }

    #[cfg(test)]
    fn restores_for_test(&self) -> Vec<RestoreRecord> {
        self.restores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Closes the server's copy of a restored window when the browser restored the same one.
    async fn run_duplicate_guard(&self, session: &Arc<BrowserSession>) {
        let now = crate::clock::now_epoch_ms();
        {
            let mut records = self.restores.lock().unwrap_or_else(PoisonError::into_inner);
            records.retain(|r| now - r.at_ms <= restore::GUARD_MS);
            if records.is_empty() {
                return;
            }
        }
        let Ok(live) = snapshot::live_windows(session).await else {
            return;
        };
        let to_close: Vec<i64> = {
            let records = self.restores.lock().unwrap_or_else(PoisonError::into_inner);
            records
                .iter()
                .flat_map(|r| duplicates_to_close(r, &live, now))
                .collect()
        };
        for window_id in to_close {
            if self.mode == TabKeeperMode::On {
                tracing::info!(
                    window_id,
                    "tab keeper: closing the restored copy, the browser restored it too"
                );
                let closed = session
                    .cdp("Browser.closeWindow", json!({"windowId": window_id}), None)
                    .await;
                if closed.is_ok() {
                    self.stats.closed.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                tracing::info!(
                    window_id,
                    "tab_keeper would: close window {window_id}, a duplicate of the browser's restore"
                );
            }
            for record in self
                .restores
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_mut()
            {
                record.windows.retain(|w| w.window_id != window_id);
            }
        }
    }

    /// Collects the live windows and stores each profile's snapshot, unless writes are frozen.
    pub async fn snapshot_once(&self, session: &Arc<BrowserSession>) {
        if self.writes_frozen() {
            return;
        }
        // The person reopening a profile they had closed brings their windows back, before the
        // new, nearly empty state replaces the stored one.
        let Some((reopened, mut user_windows)) = self.observe_user_windows(session).await else {
            tracing::debug!("tab keeper: could not read windows");
            return;
        };
        for profile in &reopened {
            tracing::info!(profile, "tab keeper: the profile was reopened");
            self.handle_reopen(session, profile).await;
        }
        if !reopened.is_empty() {
            // The restore made windows of the person's own.
            let Ok(live) = snapshot::live_windows(session).await else {
                return;
            };
            user_windows = self.user_window_ids(session, &live).await;
        }
        // Agent tabs in the person's windows are left out of what is saved.
        let agent_groups = agent::agent_group_ids(session).await;
        let agent_windows = self.agent_window_ids();
        let snaps = match snapshot::collect(session).await {
            Ok(snaps) => snaps,
            Err(error) => {
                tracing::debug!(%error, "tab keeper: could not read tabs");
                self.stats.set_error(format!("read tabs: {error}"));
                return;
            }
        };
        for mut snap in snaps {
            // neo-local: only the person's windows are saved. An agent window in a profile the
            // person closed must not replace what they had open.
            // A profile the person has no window in is saved as it was; the agent's window must
            // not replace it. With the person's windows open, tabs outside the agent groups that
            // sit in an agent window go in too: the person may have opened them.
            let has_user_window = snap
                .windows
                .iter()
                .any(|w| user_windows.contains(&w.window_id));
            snap.windows.retain(|w| {
                user_windows.contains(&w.window_id)
                    || (has_user_window && agent_windows.contains(&w.window_id))
            });
            agent::drop_agent_groups(&mut snap, &agent_groups);
            for window in &mut snap.windows {
                if agent_windows.contains(&window.window_id) {
                    window.focused = false;
                    window.tabs.retain(|t| logic::norm_url(&t.url).is_some());
                }
            }
            snap.windows.retain(|w| !w.tabs.is_empty());
            if snap.windows.is_empty() {
                continue;
            }
            // Checked again per profile: a freeze can arrive while we write.
            if self.writes_frozen() {
                return;
            }
            match self.store.write_current(&snap.profile_key, &snap).await {
                Ok(WriteOutcome::Written { pushed_history }) => {
                    if pushed_history {
                        tracing::info!(profile = %snap.profile_key, "tab keeper: kept the previous snapshot in history");
                    }
                    self.stats
                        .snapshot_written(&snap.profile_key, snap.taken_at_ms);
                }
                Ok(WriteOutcome::SkippedEmpty) => {}
                Err(error) => {
                    tracing::warn!(%error, profile = %snap.profile_key, "tab keeper: could not store snapshot");
                    self.stats.set_error(format!("store snapshot: {error}"));
                }
            }
        }
        self.sweep_agent_windows(session).await;
    }

    /// One-time import of the old Tab Keeper extension's saved state, when nothing is stored yet.
    async fn import_from_extension(&self, session: &Arc<BrowserSession>) {
        match self.import_inner(session).await {
            Ok(0) => {}
            Ok(profiles) => {
                tracing::info!(profiles, "tab keeper: imported the extension's snapshots")
            }
            Err(error) => {
                tracing::warn!(%error, "tab keeper: import from the extension failed");
                self.stats.set_error(format!("import: {error}"));
            }
        }
    }

    async fn import_inner(&self, session: &Arc<BrowserSession>) -> Result<usize, String> {
        let done = self
            .store
            .meta_flag(IMPORT_META_KEY)
            .await
            .map_err(|e| e.to_string())?;
        // neo-local: only the flag gates the import. A snapshot the server wrote meanwhile (the
        // worker was asleep on an earlier start) must not stop the old history from coming across.
        if done {
            return Ok(0);
        }
        // A sleeping worker is not listed. Look again a few times in case it wakes.
        let mut workers = Vec::new();
        for attempt in 0..IMPORT_WORKER_TRIES {
            workers = extension_worker::list_workers(session, OLD_EXTENSION_ID).await?;
            if !workers.is_empty() {
                break;
            }
            if attempt + 1 < IMPORT_WORKER_TRIES {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        if workers.is_empty() {
            return Ok(0);
        }
        let profiles = session
            .cdp("Browser.getProfiles", json!({}), None)
            .await
            .map_err(|e| e.to_string())?;
        let mut imported = 0;
        for worker in workers {
            let Some(context) = worker.browser_context_id else {
                continue;
            };
            let Some((key, name)) = profile_of_context(&profiles, &context) else {
                continue;
            };
            let storage = match self
                .bridge
                .eval_in_worker(
                    session,
                    &context,
                    OLD_EXTENSION_ID,
                    "chrome.storage.local.get(['current','history'])",
                )
                .await
            {
                Ok(value) => value,
                Err(BridgeError::NoWorker(_)) => continue,
                Err(error) => return Err(error.to_string()),
            };
            let (current, history) = parse_extension_storage(&storage, &key, &name);
            let have: BTreeSet<i64> = self
                .store
                .history(&key)
                .await
                .map_err(|e| e.to_string())?
                .iter()
                .map(|h| h.snap.taken_at_ms)
                .collect();
            let mut took = false;
            // Oldest first, so the newest entry gets the highest id. An entry already stored
            // (an import that stopped half way) is not added twice.
            for entry in history.iter().rev() {
                if have.contains(&entry.taken_at_ms) {
                    continue;
                }
                self.store
                    .add_history(&key, entry)
                    .await
                    .map_err(|e| e.to_string())?;
                took = true;
            }
            // The server's own current snapshot is newer than the extension's: keep it.
            let has_current = self
                .store
                .current(&key)
                .await
                .map_err(|e| e.to_string())?
                .is_some();
            if let (Some(current), false) = (current, has_current) {
                self.store
                    .write_current(&key, &current)
                    .await
                    .map_err(|e| e.to_string())?;
                took = true;
            }
            if took {
                imported += 1;
            }
        }
        // Mark done only when something came across; with no worker the next start tries again.
        if imported > 0 {
            self.store
                .set_meta_flag(IMPORT_META_KEY)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(imported)
    }
}

/// Unfreezes snapshot writes when dropped.
struct Unfreeze<'a>(&'a AtomicBool);

impl Drop for Unfreeze<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// A page tab appeared, changed or went away.
fn is_tab_event(method: &str, params: &Value) -> bool {
    match method {
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            params["targetInfo"]["type"] == "page"
        }
        // The destroyed event names no type; any destroyed target may be a tab.
        "Target.targetDestroyed" => true,
        _ => false,
    }
}

/// The profile (directory and name) whose `Browser.getProfiles` entry has this browser context.
fn profile_of_context(profiles: &Value, context: &str) -> Option<(String, String)> {
    snapshot::profile_infos(profiles)
        .into_iter()
        .find(|p| p.context.as_deref() == Some(context))
        .map(|p| (p.dir, p.name))
}

/// Reads `{current, history}` from the extension's `chrome.storage.local`, unwrapping parked pages.
/// History comes back newest first, as the extension stored it.
fn parse_extension_storage(
    storage: &Value,
    key: &str,
    name: &str,
) -> (Option<ProfileSnapshot>, Vec<ProfileSnapshot>) {
    let load = |value: &Value| -> Option<ProfileSnapshot> {
        let mut snap: ProfileSnapshot = serde_json::from_value(value.clone()).ok()?;
        snap.profile_key = key.to_string();
        snap.profile_name = name.to_string();
        for window in &mut snap.windows {
            for tab in &mut window.tabs {
                tab.url = logic::unwrap_parked(&tab.url);
            }
        }
        Some(snap)
    };
    let current = load(&storage["current"]);
    let history = storage["history"]
        .as_array()
        .map(|list| list.iter().filter_map(load).collect())
        .unwrap_or_default();
    (current, history)
}

#[cfg(test)]
mod tests {
    use super::bridge::mock::MockCdp;
    use super::*;
    use crate::db::{Database, session_tabs::SessionTabLedger};
    use tempfile::tempdir;

    async fn keeper(dir: &std::path::Path, mode: TabKeeperMode) -> anyhow::Result<Arc<TabKeeper>> {
        let db = Database::open(dir.join("browserclaw.sqlite")).await?;
        Ok(TabKeeper::new(mode, TabSnapshotsRepository::new(db)))
    }

    #[test]
    fn tab_events_are_page_targets_and_destroyed_targets() {
        let page = json!({"targetInfo":{"type":"page"}});
        let worker = json!({"targetInfo":{"type":"service_worker"}});
        assert!(is_tab_event("Target.targetCreated", &page));
        assert!(is_tab_event("Target.targetInfoChanged", &page));
        assert!(!is_tab_event("Target.targetInfoChanged", &worker));
        assert!(is_tab_event(
            "Target.targetDestroyed",
            &json!({"targetId":"x"})
        ));
        assert!(!is_tab_event("Page.loadEventFired", &page));
    }

    #[test]
    fn extension_storage_is_converted_and_parked_pages_unwrapped() {
        let storage = json!({
            "current": {"ts": 10, "windows":[{"focused":true,"tabs":[
                {"url":"chrome-extension://abc/parked.html?u=https%3A%2F%2Fa.com%2F&t=A",
                 "title":"A","pinned":false,"groupKey":null},
                {"url":"https://b.com/","title":"B","pinned":true,"groupKey":"4"}],
                "groups":[{"key":"4","title":"g","color":"blue","collapsed":false}]}]},
            "history": [{"ts": 9, "windows":[]}, {"ts": 8, "windows":[]}]
        });
        let (current, history) = parse_extension_storage(&storage, "Default", "Work");
        let current = current.expect("current");
        assert_eq!(current.profile_key, "Default");
        assert_eq!(current.profile_name, "Work");
        assert_eq!(current.taken_at_ms, 10);
        assert_eq!(current.windows[0].tabs[0].url, "https://a.com/");
        assert_eq!(current.windows[0].tabs[1].group_key.as_deref(), Some("4"));
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].taken_at_ms, 9);
    }

    #[test]
    fn profile_is_found_by_browser_context() {
        let profiles = json!({"profiles":[
            {"browserProfileId":"667376500F94C1A2B3D4E5F600112233","name":"Work","directory":"Default","browserContextId":"c1"},
            {"browserProfileId":"4B5370980A1B2C3D4E5F607182930A1B","name":"Personal","directory":"Profile 1","browserContextId":"c2"}]});
        assert_eq!(
            profile_of_context(&profiles, "c2"),
            Some(("Profile 1".to_string(), "Personal".to_string()))
        );
        assert_eq!(profile_of_context(&profiles, "c3"), None);
    }

    #[tokio::test]
    async fn freeze_stops_snapshot_writes() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let cdp = MockCdp::new(Vec::new(), json!(null));
        let session = cdp.session();
        keeper.freeze_writes(true).await;
        keeper.snapshot_once(&session).await;
        assert!(cdp.methods().is_empty(), "a frozen keeper reads nothing");
        keeper.freeze_writes(false).await;
        keeper.snapshot_once(&session).await;
        assert!(cdp.methods().contains(&"Browser.getTabs".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn import_reads_each_old_worker_once_and_stores_its_state() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let storage = json!({
            "current": {"ts": 10, "windows":[{"focused":true,"tabs":[
                {"url":"https://a.com/","title":"A","pinned":false,"groupKey":null}],"groups":[]}]},
            "history": [{"ts": 9, "windows":[{"focused":false,"tabs":[
                {"url":"https://old.com/","title":"","pinned":false,"groupKey":null}],"groups":[]}]}]
        });
        let cdp = MockCdp::new(
            vec![json!({"type":"service_worker","targetId":"old-w",
                "url":format!("chrome-extension://{OLD_EXTENSION_ID}/sw.js"),
                "browserContextId":"c1"})],
            storage,
        );
        // MockCdp answers Browser.getProfiles with {}, so script the profile list through targets:
        // the import needs it, so extend the mock reply for this call.
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[{"browserProfileId":"667376500F94C1A2B3D4E5F600112233","directory":"Default","name":"Work","browserContextId":"c1"}]}),
        );
        let session = cdp.session();
        keeper.import_from_extension(&session).await;
        let current = keeper.store().current("Default").await?.expect("current");
        assert_eq!(current.snap.windows[0].tabs[0].url, "https://a.com/");
        assert_eq!(keeper.store().history("Default").await?.len(), 1);
        // A second start does not import again.
        let before = cdp.methods().len();
        keeper.import_from_extension(&session).await;
        assert_eq!(cdp.methods().len(), before);
        Ok(())
    }

    // neo-local
    fn old_storage() -> Value {
        json!({
            "current": {"ts": 10, "windows":[{"focused":true,"tabs":[
                {"url":"https://old.com/","title":"A","pinned":false,"groupKey":null}],"groups":[]}]},
            "history": [{"ts": 9, "windows":[{"focused":false,"tabs":[
                {"url":"https://older.com/","title":"","pinned":false,"groupKey":null}],"groups":[]}]}]
        })
    }

    fn old_worker_mock() -> Arc<MockCdp> {
        let cdp = MockCdp::new(
            vec![json!({"type":"service_worker","targetId":"old-w",
                "url":format!("chrome-extension://{OLD_EXTENSION_ID}/sw.js"),
                "browserContextId":"c1"})],
            old_storage(),
        );
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[{"browserProfileId":"667376500F94C1A2B3D4E5F600112233","directory":"Default","name":"Work","browserContextId":"c1"}]}),
        );
        cdp
    }

    // neo-local
    #[tokio::test]
    async fn an_import_retry_adds_history_but_keeps_the_servers_own_current() -> anyhow::Result<()>
    {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        // An earlier start found no worker; the server has written its own snapshot since.
        let own = ProfileSnapshot {
            profile_key: "Default".into(),
            profile_name: "Work".into(),
            taken_at_ms: 50,
            windows: vec![snapshot::WinSnap {
                tabs: vec![snapshot::TabSnap {
                    url: "https://own.com/".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        keeper.store().write_current("Default", &own).await?;
        let cdp = old_worker_mock();
        let session = cdp.session();
        keeper.import_from_extension(&session).await;
        let current = keeper.store().current("Default").await?.expect("current");
        assert_eq!(current.snap.windows[0].tabs[0].url, "https://own.com/");
        let history = keeper.store().history("Default").await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].snap.windows[0].tabs[0].url, "https://older.com/");
        // Done: a second start does not read the worker or add the entry again.
        let before = cdp.methods().len();
        keeper.import_from_extension(&session).await;
        assert_eq!(cdp.methods().len(), before);
        assert_eq!(keeper.store().history("Default").await?.len(), 1);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn an_import_that_stopped_half_way_does_not_duplicate_history() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        // The history entry came across, the flag was never set.
        let (_, history) = parse_extension_storage(&old_storage(), "Default", "Work");
        keeper.store().add_history("Default", &history[0]).await?;
        let cdp = old_worker_mock();
        keeper.import_from_extension(&cdp.session()).await;
        assert_eq!(keeper.store().history("Default").await?.len(), 1);
        assert!(keeper.store().current("Default").await?.is_some());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_browser_run_is_named_at_the_first_connection_start() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        assert_eq!(
            *keeper
                .browser_instance
                .lock()
                .map_err(|e| anyhow::anyhow!("{e}"))?,
            None
        );
        keeper.note_browser_start(Some(1_700_000_004_321));
        assert_eq!(
            *keeper
                .browser_instance
                .lock()
                .map_err(|e| anyhow::anyhow!("{e}"))?,
            Some(1_700_000_000_000)
        );
        // And the first connection sets it from the real parent process.
        let fresh = self::keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let cdp = old_worker_mock();
        // Cancelled up front, so a start that looks like a browser start does not wait 25 s.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        fresh.first_connection(&cdp.session(), &cancelled).await;
        let instance = *fresh
            .browser_instance
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        assert!(instance.is_some_and(|i| i % 10_000 == 0), "{instance:?}");
        Ok(())
    }

    const MUTATING: [&str; 7] = [
        "Browser.createWindow",
        "Browser.createTab",
        "Browser.pinTab",
        "Browser.createTabGroup",
        "Browser.updateTabGroup",
        "Browser.closeTab",
        "Browser.closeWindow",
    ];

    /// Calls that change the browser: the Browser.* writes and any tab discard.
    fn mutations(cdp: &MockCdp) -> Vec<String> {
        let mut out: Vec<String> = cdp
            .calls_of(&MUTATING)
            .into_iter()
            .map(|(m, _)| m)
            .collect();
        out.extend(
            cdp.expressions()
                .into_iter()
                .filter(|e| e.contains("chrome.tabs.discard")),
        );
        out
    }

    fn claw_worker() -> Value {
        json!({"type":"service_worker","targetId":"w",
            "url":format!("chrome-extension://{}/b.js", bridge::CLAW_EXTENSION_ID),
            "browserContextId":"ctx"})
    }

    async fn crashed_keeper(
        dir: &std::path::Path,
        mode: TabKeeperMode,
    ) -> anyhow::Result<(Arc<TabKeeper>, Arc<MockCdp>)> {
        crashed_keeper_with(dir, mode, true).await
    }

    /// `ntp_window`: the browser came back with one new-tab window (the profile is open).
    /// Without it the profile has no window at all (the person had closed it).
    async fn crashed_keeper_with(
        dir: &std::path::Path,
        mode: TabKeeperMode,
        ntp_window: bool,
    ) -> anyhow::Result<(Arc<TabKeeper>, Arc<MockCdp>)> {
        let keeper = keeper(dir, mode).await?;
        let stored = ProfileSnapshot {
            profile_key: "Default".into(),
            profile_name: "Default".into(),
            taken_at_ms: 1,
            live_context_id: None,
            windows: vec![snapshot::WinSnap {
                window_id: 0,
                focused: true,
                tabs: vec![snapshot::TabSnap {
                    url: "https://a.com/".into(),
                    ..Default::default()
                }],
                groups: Vec::new(),
            }],
        };
        keeper.store().write_current("Default", &stored).await?;
        // After the crash the browser has a new-tab window, or none; the tab list also serves the
        // lazy scan.
        let cdp = MockCdp::new(
            vec![claw_worker()],
            json!([
                {"id":1,"discarded":false,"lastAccessed":null,"audible":false,"autoDiscardable":true,
                 "active":false,"pinned":false,"url":"https://x.com/","groupId":-1}
            ]),
        );
        if ntp_window {
            cdp.set_reply(
                "Browser.getTabs",
                json!({"tabs":[{"tabId":70,"url":"chrome://newtab/","windowId":7,"index":0,
                    "isActive":true,"browserContextId":"ctx","browserProfileId":"667376500F94C1A2B3D4E5F600112233"}]}),
            );
            cdp.set_reply(
                "Browser.getWindows",
                json!({"windows":[{"windowId":7,"windowType":"normal","isActive":true}]}),
            );
            cdp.set_sequence(
                "Browser.getTabInfo",
                vec![json!({"tab":{"url":"chrome://newtab/"}})],
            );
        } else {
            cdp.set_reply("Browser.getTabs", json!({"tabs":[]}));
            cdp.set_reply("Browser.getWindows", json!({"windows":[]}));
        }
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[{"browserProfileId":"667376500F94C1A2B3D4E5F600112233","directory":"Default","name":"Default","browserContextId":"ctx"}]}),
        );
        Ok((keeper, cdp))
    }

    #[tokio::test]
    async fn shadow_mode_startup_check_and_lazy_start_change_nothing() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, cdp) = crashed_keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let session = cdp.session();
        startup::check(&keeper, &session)
            .await
            .map_err(anyhow::Error::msg)?;
        let timing = lazy::Timing {
            window_ms: 200,
            scan: Duration::from_millis(40),
            since_start_ms: 0,
        };
        lazy::run_with(
            keeper.clone(),
            session.clone(),
            CancellationToken::new(),
            timing,
        )
        .await;
        assert!(
            cdp.expressions()
                .iter()
                .any(|e| e.contains("chrome.tabs.query")),
            "lazy start did scan"
        );
        assert_eq!(mutations(&cdp), Vec::<String>::new());
        Ok(())
    }

    #[tokio::test]
    async fn on_mode_restores_the_lost_window_and_lazy_start_discards() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, cdp) = crashed_keeper(dir.path(), TabKeeperMode::On).await?;
        let session = cdp.session();
        startup::check(&keeper, &session)
            .await
            .map_err(anyhow::Error::msg)?;
        // neo-local: the lone new-tab window may be the person's own; it is left alone and the
        // saved window opens as a new one.
        assert_eq!(cdp.calls_of(&["Browser.createWindow"]).len(), 1);
        assert!(
            cdp.calls_of(&["Browser.closeTab"])
                .iter()
                .all(|c| c.1["tabId"] != 70)
        );
        let timing = lazy::Timing {
            window_ms: 100,
            scan: Duration::from_millis(40),
            since_start_ms: 0,
        };
        lazy::run_with(
            keeper.clone(),
            session.clone(),
            CancellationToken::new(),
            timing,
        )
        .await;
        assert!(
            mutations(&cdp)
                .iter()
                .any(|m| m.contains("chrome.tabs.discard(1)"))
        );
        Ok(())
    }

    fn ext_tab(id: i64, group: i64) -> Value {
        json!({"id":id,"discarded":false,"lastAccessed":null,"audible":false,
            "autoDiscardable":true,"active":false,"pinned":false,
            "url":format!("https://t{id}.com/"),"groupId":group})
    }

    // neo-local
    #[tokio::test]
    async fn lazy_start_leaves_agent_group_tabs_and_agent_owned_tabs_alone() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().join("browserclaw.sqlite")).await?;
        let keeper = TabKeeper::new(TabKeeperMode::On, TabSnapshotsRepository::new(db.clone()));
        let ledger = Arc::new(SessionTabLedger::new(db));
        ledger.enqueue_claim_tab_for_session(3, None, "s".into(), "a".into(), 1);
        ledger.drain_writes().await;
        keeper.set_session_tabs(ledger);
        // Tab 1 is in an agent group, tab 3 is owned by a session, tab 2 is the person's.
        let cdp = MockCdp::new(
            vec![claw_worker()],
            json!([ext_tab(1, 5), ext_tab(2, -1), ext_tab(3, -1)]),
        );
        cdp.set_reply(
            "Browser.getTabGroups",
            json!({"groups":[{"groupId":"251EA38E3DADA90817518181D96716BE","title":"claude/x","tabIds":[1]}]}),
        );
        let timing = lazy::Timing {
            window_ms: 100,
            scan: Duration::from_millis(40),
            since_start_ms: 0,
        };
        lazy::run_with(keeper, cdp.session(), CancellationToken::new(), timing).await;
        let discards: Vec<String> = mutations(&cdp);
        assert!(
            discards
                .iter()
                .any(|m| m.contains("chrome.tabs.discard(2)")),
            "{discards:?}"
        );
        assert!(
            !discards
                .iter()
                .any(|m| m.contains("chrome.tabs.discard(1)")),
            "{discards:?}"
        );
        assert!(
            !discards
                .iter()
                .any(|m| m.contains("chrome.tabs.discard(3)")),
            "{discards:?}"
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn lazy_start_windows_count_from_the_browser_start() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = MockCdp::new(vec![claw_worker()], json!([ext_tab(2, -1)]));
        // The startup check took 16 s: the tab is older than the 15 s a tab may join in.
        let late = lazy::Timing {
            window_ms: 100_000,
            scan: Duration::from_millis(20),
            since_start_ms: 16_000,
        };
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            stop.cancel();
        });
        lazy::run_with(keeper.clone(), cdp.session(), cancel, late).await;
        assert!(
            cdp.expressions()
                .iter()
                .any(|e| e.contains("chrome.tabs.query")),
            "lazy start was still running"
        );
        assert!(
            mutations(&cdp).is_empty(),
            "a tab that came after 15 s joined the set"
        );
        // Past the 90 s window, from the browser start: nothing runs.
        let over = lazy::Timing {
            window_ms: 90_000,
            scan: Duration::from_millis(20),
            since_start_ms: 95_000,
        };
        let quiet = MockCdp::new(vec![claw_worker()], json!([ext_tab(2, -1)]));
        lazy::run_with(keeper, quiet.session(), CancellationToken::new(), over).await;
        assert!(quiet.methods().is_empty());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn shadow_mode_snapshot_sweep_and_duplicate_guard_change_nothing() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let cdp = MockCdp::new(vec![claw_worker()], json!(true));
        let tab = |id: i64, window: i64, url: &str| {
            json!({"tabId":id,"url":url,"windowId":window,"index":0,"isActive":true,
                "browserContextId":"ctx","browserProfileId":"667376500F94C1A2B3D4E5F600112233"})
        };
        cdp.set_reply(
            "Browser.getTabs",
            json!({"tabs":[tab(1, 1, "https://a.com/"), tab(2, 5, "chrome://newtab/"),
                tab(3, 9, "https://a.com/")]}),
        );
        cdp.set_reply(
            "Browser.getWindows",
            json!({"windows":[{"windowId":1,"windowType":"normal","isActive":true},
                {"windowId":5,"windowType":"normal"},{"windowId":9,"windowType":"normal"}]}),
        );
        // An agent window that has been empty for ever, and a restore with a browser copy of it.
        keeper.mark_agent_window(5);
        keeper
            .empty_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(5, 0);
        keeper.record_restore(RestoreRecord {
            profile: "Default".into(),
            at_ms: crate::clock::now_epoch_ms(),
            windows: vec![restore::RestoredWindow {
                window_id: 1,
                urls: vec!["https://a.com/".into()],
                reused: false,
            }],
            known_window_ids: BTreeSet::new(),
        });
        let session = cdp.session();
        keeper.snapshot_once(&session).await;
        keeper.run_duplicate_guard(&session).await;
        keeper.sweep_agent_windows(&session).await;
        assert_eq!(mutations(&cdp), Vec::<String>::new());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_profile_the_person_closed_is_not_restored_at_browser_start() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, cdp) = crashed_keeper_with(dir.path(), TabKeeperMode::On, false).await?;
        let session = cdp.session();
        startup::check(&keeper, &session)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(mutations(&cdp), Vec::<String>::new());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn an_agent_window_alone_does_not_make_the_startup_check_restore() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let (keeper, cdp) = crashed_keeper_with(dir.path(), TabKeeperMode::On, false).await?;
        let session = cdp.session();
        let agent = keeper
            .agent_window(&session, "ctx")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let before = cdp.calls_of(&["Browser.createWindow"]).len();
        cdp.set_reply(
            "Browser.getTabs",
            json!({"tabs":[{"tabId":80,"url":"chrome://newtab/","windowId":agent,"index":0,
                "isActive":true,"browserContextId":"ctx","browserProfileId":"667376500F94C1A2B3D4E5F600112233"}]}),
        );
        cdp.set_reply(
            "Browser.getWindows",
            json!({"windows":[{"windowId":agent,"windowType":"normal","isActive":false}]}),
        );
        startup::check(&keeper, &session)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(cdp.calls_of(&["Browser.createWindow"]).len(), before);
        assert!(cdp.calls_of(&["Browser.createTab"]).is_empty());
        assert!(cdp.calls_of(&["Browser.closeTab"]).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_frozen_first_connection_unfreezes_on_every_path() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        {
            keeper.freeze_writes(true).await;
            let _guard = Unfreeze(&keeper.frozen);
        }
        assert!(!keeper.writes_frozen());
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn snapshots_stored_under_last_runs_profile_id_are_found_after_a_restart()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let old = ProfileSnapshot {
            profile_key: "DB39F88B0A1B2C3D4E5F607182930A1B".into(),
            profile_name: "Work".into(),
            taken_at_ms: 5,
            windows: vec![snapshot::WinSnap {
                tabs: vec![snapshot::TabSnap {
                    url: "https://a.com/".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        keeper
            .store()
            .write_current("DB39F88B0A1B2C3D4E5F607182930A1B", &old)
            .await?;
        // This browser run: Work has a new random id, the same directory.
        let cdp = MockCdp::new(Vec::new(), json!(null));
        cdp.set_reply(
            "Browser.getProfiles",
            json!({"profiles":[{"browserProfileId":"667376500F94C1A2B3D4E5F600112233",
                "name":"Work","directory":"Default","browserContextId":"6205CE00"}]}),
        );
        keeper.rekey_stored_profiles(&cdp.session()).await;
        assert_eq!(keeper.store().profiles().await?, ["Default"]);
        let stored = keeper.store().current("Default").await?.expect("found");
        assert_eq!(stored.snap.profile_key, "Default");
        assert_eq!(stored.snap.windows[0].tabs[0].url, "https://a.com/");
        Ok(())
    }
}
