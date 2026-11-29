//! In-memory registry of pending human-help requests, one per session. A blocked agent opens a
//! request and waits (re-calling the wait tool in bounded chunks); the cockpit surfaces it and a
//! human hands control back, which resolves the request.
//!
//! Lifecycle: an entry is removed only when the agent's own wait call consumes a terminal outcome
//! (resolved, timed out) or a hard cancel (cockpit Stop, session teardown) fires. The cockpit
//! snapshot is a pure read that hides a resolved or expired entry without removing it, so a poll
//! between the agent's bounded wait calls can never drop a hand-back note or turn a timeout into a
//! false resume. Orphans left by a crashed or disconnected agent are swept the next time any
//! session opens a request, bounding stale memory without a background task.

use crate::ids::SessionId;
use claw_api::models::{HelpRequest, HelpRequestKind};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Notify, watch};
// neo-local: tokio time so tests can advance the series window.
use tokio::time::Instant;

/// What the agent said when it opened the request, plus the tab it was blocked on, captured at
/// request time so takeover targets the exact page even if the agent has several tabs open.
pub struct HelpOpenParams {
    pub request_id: String,
    pub reason: String,
    pub details: Option<String>,
    pub resume_hint: Option<String>,
    pub kind: Option<HelpRequestKind>,
    pub browser_tab_id: Option<i64>,
    pub url: Option<String>,
    pub title: Option<String>,
}

/// The outcome the agent observes after waiting a chunk.
#[derive(Debug, PartialEq, Eq)]
pub enum HelpWaitOutcome {
    Resolved {
        note: Option<String>,
    },
    Waiting {
        elapsed_seconds: i64,
    },
    // neo-local: a request on another page replaced this one; the agent waits on the new one.
    Superseded,
    /// A hard cancel (cockpit Stop or session teardown): the request is discarded.
    Cancelled,
    /// This wait call was cancelled by the client (its own timeout or a disconnect). The request
    /// is preserved so the agent's next wait call reattaches instead of losing the request.
    Interrupted,
    TimedOut,
}

// neo-local: what the cockpit shows; a continuation replaces it on the open request.
struct EntryContent {
    reason: String,
    details: Option<String>,
    resume_hint: Option<String>,
    kind: Option<HelpRequestKind>,
    url: Option<String>,
    title: Option<String>,
}

pub struct HelpEntry {
    request_id: String,
    content: StdMutex<EntryContent>,
    // neo-local: captcha series bookkeeping, see `HelpRegistry::open`.
    continuation: AtomicBool,
    sequence: AtomicU32,
    // neo-local: set when a request on another tab replaced this one.
    superseded: AtomicBool,
    browser_tab_id: Option<i64>,
    requested_at_ms: AtomicI64,
    // neo-local: reset by an in-place continuation, which gets the full wait again.
    created: StdMutex<Instant>,
    resolved: AtomicBool,
    note: StdMutex<Option<String>>,
    notify: Notify,
}

impl HelpEntry {
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// The original native tab stays available after resolution so an MCP wait
    /// reply can identify the same tab even when the cockpit no longer shows it.
    #[must_use]
    pub fn browser_tab_id(&self) -> Option<i64> {
        self.browser_tab_id
    }

    // neo-local: true when this request continues the user's previous help on the same tab.
    #[must_use]
    pub fn is_continuation(&self) -> bool {
        self.continuation.load(Ordering::Acquire)
    }

    // neo-local: 1 for a fresh request, 2, 3, ... for each further check in a series.
    #[must_use]
    pub fn sequence(&self) -> u32 {
        self.sequence.load(Ordering::Acquire)
    }

    // neo-local: time since the request was opened or last continued.
    fn age(&self) -> Duration {
        self.created
            .lock()
            .map_or(Duration::ZERO, |created| created.elapsed())
    }

    fn mark_resolved(&self, note: Option<String>) {
        if let Ok(mut slot) = self.note.lock() {
            *slot = note;
        }
        self.resolved.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn take_note(&self) -> Option<String> {
        self.note.lock().ok().and_then(|slot| slot.clone())
    }
}

pub struct HelpRegistry {
    max_wait: Duration,
    entries: Mutex<HashMap<SessionId, Arc<HelpEntry>>>,
    // neo-local: when the person last resolved a request on a tab, and its sequence number.
    last_resolved: StdMutex<HashMap<(SessionId, i64), (Instant, u32)>>,
    // neo-local: ids of replaced requests whose notification still needs clearing.
    superseded_ids: StdMutex<Vec<String>>,
    /// Bumped whenever what the cockpit would show changes, so a listener can re-read instead of
    /// polling: a request opened, resolved, removed, or reaching its cap.
    changes: Arc<watch::Sender<u64>>,
}

impl HelpRegistry {
    #[must_use]
    pub fn new(max_wait: Duration) -> Self {
        Self {
            max_wait,
            entries: Mutex::new(HashMap::new()),
            last_resolved: StdMutex::new(HashMap::new()),
            superseded_ids: StdMutex::new(Vec::new()),
            changes: Arc::new(watch::Sender::new(0)),
        }
    }

    /// A receiver whose value changes whenever the open help requests may have changed.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn announce_change(&self) {
        self.changes
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    #[must_use]
    pub fn max_wait(&self) -> Duration {
        self.max_wait
    }

    /// Open a request, or return the existing one for this session so a re-call reattaches without
    /// resetting the waiting timer. Also sweeps orphaned entries (past the cap, left by a crashed
    /// or disconnected agent) so stale memory cannot accumulate.
    pub async fn open(&self, session: &SessionId, params: HelpOpenParams) -> Arc<HelpEntry> {
        let mut entries = self.entries.lock().await;
        let max_wait = self.max_wait;
        entries.retain(|_, entry| entry.age() < max_wait);
        // neo-local: a captcha series on one tab is one help request.
        let tab = params.browser_tab_id;
        if let Some(existing) = entries.get(session)
            && !existing.resolved.load(Ordering::Acquire)
        {
            if tab.is_some() && existing.browser_tab_id == tab {
                let sequence = existing.sequence.load(Ordering::Acquire) + 1;
                existing.sequence.store(sequence, Ordering::Release);
                existing.continuation.store(true, Ordering::Release);
                if let Ok(mut content) = existing.content.lock() {
                    *content = EntryContent {
                        reason: params.reason,
                        details: continuation_text(sequence, params.details),
                        resume_hint: params.resume_hint,
                        kind: params.kind,
                        url: params.url,
                        title: params.title,
                    };
                }
                // The new check gets the full wait.
                if let Ok(mut created) = existing.created.lock() {
                    *created = Instant::now();
                }
                existing.requested_at_ms.store(now_ms(), Ordering::Release);
                let existing = existing.clone();
                drop(entries);
                self.announce_change();
                self.announce_at_cap();
                return existing;
            }
            if tab.is_none() || existing.browser_tab_id.is_none() {
                return existing.clone();
            }
            // A request on another tab replaces this one; its waiters get a clear outcome.
            existing.superseded.store(true, Ordering::Release);
            existing.notify.notify_waiters();
            if let Ok(mut ids) = self.superseded_ids.lock() {
                ids.push(existing.request_id.clone());
            }
            entries.remove(session);
        }
        let previous = tab.and_then(|tab| {
            let mut resolved = self.last_resolved.lock().ok()?;
            resolved.retain(|_, (at, _)| at.elapsed() < SERIES_WINDOW);
            resolved.get(&(session.clone(), tab)).map(|(_, seq)| *seq)
        });
        let sequence = previous.map_or(1, |seq| seq + 1);
        let details = if previous.is_some() {
            continuation_text(sequence, params.details)
        } else {
            params.details
        };
        let entry = Arc::new(HelpEntry {
            request_id: params.request_id,
            content: StdMutex::new(EntryContent {
                reason: params.reason,
                details,
                resume_hint: params.resume_hint,
                kind: params.kind,
                url: params.url,
                title: params.title,
            }),
            continuation: AtomicBool::new(previous.is_some()),
            sequence: AtomicU32::new(sequence),
            superseded: AtomicBool::new(false),
            browser_tab_id: params.browser_tab_id,
            requested_at_ms: AtomicI64::new(now_ms()),
            created: StdMutex::new(Instant::now()),
            resolved: AtomicBool::new(false),
            note: StdMutex::new(None),
            notify: Notify::new(),
        });
        entries.insert(session.clone(), entry.clone());
        drop(entries);
        self.announce_change();
        self.announce_at_cap();
        entry
    }

    /// An expired request disappears from the snapshot without any call, so say so when the
    /// cap passes; a listener re-reads and drops it. An earlier announcement for a request that
    /// was continued fires too soon, which only makes a listener re-read and find it still live.
    fn announce_at_cap(&self) {
        let changes = self.changes.clone();
        let max_wait = self.max_wait;
        tokio::spawn(async move {
            tokio::time::sleep(max_wait).await;
            changes.send_modify(|version| *version = version.wrapping_add(1));
        });
    }

    pub async fn get(&self, session: &SessionId) -> Option<Arc<HelpEntry>> {
        self.entries.lock().await.get(session).cloned()
    }

    /// Hand control back to a waiting agent. Returns true when a pending request was found.
    pub async fn resolve(&self, session: &SessionId, note: Option<String>) -> bool {
        // neo-local: record and mark under the entries lock, so `open` sees one consistent state.
        let entries = self.entries.lock().await;
        let Some(entry) = entries.get(session) else {
            return false;
        };
        if let Some(tab) = entry.browser_tab_id
            && let Ok(mut resolved) = self.last_resolved.lock()
        {
            resolved.retain(|_, (at, _)| at.elapsed() < SERIES_WINDOW);
            resolved.insert((session.clone(), tab), (Instant::now(), entry.sequence()));
        }
        entry.mark_resolved(note);
        drop(entries);
        self.announce_change();
        true
    }

    /// Remove the entry only if it is still the one this waiter owns, so a stale waiter from an
    /// already-resolved request cannot delete a newer request opened for the same session.
    async fn remove_if_current(&self, session: &SessionId, entry: &Arc<HelpEntry>) {
        let mut entries = self.entries.lock().await;
        if entries
            .get(session)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            entries.remove(session);
            drop(entries);
            self.announce_change();
        }
    }

    /// The terminal outcome to hand the waiting agent if the request has resolved or outlived the
    /// cap, removing the entry as it is consumed. None while the request is still live.
    async fn terminal_state(
        &self,
        session: &SessionId,
        entry: &Arc<HelpEntry>,
    ) -> Option<HelpWaitOutcome> {
        // neo-local: replaced by a request on another tab; nothing to remove.
        if entry.superseded.load(Ordering::Acquire) {
            return Some(HelpWaitOutcome::Superseded);
        }
        if entry.resolved.load(Ordering::Acquire) {
            let note = entry.take_note();
            self.remove_if_current(session, entry).await;
            return Some(HelpWaitOutcome::Resolved { note });
        }
        if entry.age() >= self.max_wait {
            self.remove_if_current(session, entry).await;
            return Some(HelpWaitOutcome::TimedOut);
        }
        None
    }

    /// Wait up to `chunk` for this session's request to resolve. `terminal_cancel` (cockpit Stop or
    /// session teardown) discards the request; `call_cancel` (this wait call's own cancellation)
    /// leaves it in place so the agent's next call reattaches.
    pub async fn wait_chunk(
        &self,
        session: &SessionId,
        entry: &Arc<HelpEntry>,
        chunk: Duration,
        terminal_cancel: &tokio_util::sync::CancellationToken,
        call_cancel: &tokio_util::sync::CancellationToken,
    ) -> HelpWaitOutcome {
        if let Some(outcome) = self.terminal_state(session, entry).await {
            return outcome;
        }
        let waiting = || HelpWaitOutcome::Waiting {
            elapsed_seconds: entry.age().as_secs() as i64,
        };
        tokio::select! {
            () = entry.notify.notified() => {
                self.terminal_state(session, entry).await.unwrap_or_else(waiting)
            }
            () = terminal_cancel.cancelled() => {
                self.remove_if_current(session, entry).await;
                HelpWaitOutcome::Cancelled
            }
            () = call_cancel.cancelled() => HelpWaitOutcome::Interrupted,
            () = tokio::time::sleep(chunk) => {
                self.terminal_state(session, entry).await.unwrap_or_else(waiting)
            }
        }
    }

    // neo-local: the ids of requests replaced since the last call, so their notification can be
    // cleared in every worker.
    pub fn take_superseded(&self) -> Vec<String> {
        self.superseded_ids
            .lock()
            .map(|mut ids| std::mem::take(&mut *ids))
            .unwrap_or_default()
    }

    // neo-local: (request id, native tab id, continuation) of every request the cockpit would
    // still show. A continuation raises no alert, but a worker that missed the wrapper may show one.
    pub async fn open_requests(&self) -> Vec<(String, Option<i64>, bool)> {
        self.entries
            .lock()
            .await
            .values()
            .filter(|e| !e.resolved.load(Ordering::Acquire) && e.age() < self.max_wait)
            .map(|e| (e.request_id.clone(), e.browser_tab_id, e.is_continuation()))
            .collect()
    }

    // neo-local
    pub async fn open_request(&self, request_id: &str) -> Option<Arc<HelpEntry>> {
        self.entries
            .lock()
            .await
            .values()
            .find(|e| {
                e.request_id == request_id
                    && !e.resolved.load(Ordering::Acquire)
                    && e.age() < self.max_wait
            })
            .cloned()
    }

    /// Build the cockpit wire view for a session, or None when there is nothing to show. A pure
    /// read: a resolved or expired entry is hidden but left in place for the agent's own wait call
    /// to consume, so a poll between wait calls cannot drop a hand-back note or mask a timeout.
    ///
    /// The tab pinned at request time wins; the `fallback_*` values (the poll-time most-active owned
    /// tab) only fill in when nothing was captured then, so takeover targets the blocked page even
    /// when the agent has several tabs open.
    pub async fn snapshot(
        &self,
        session: &SessionId,
        fallback_tab_id: Option<i64>,
        fallback_url: Option<String>,
        fallback_title: Option<String>,
    ) -> Option<HelpRequest> {
        let entries = self.entries.lock().await;
        let entry = entries.get(session)?.clone();
        if entry.resolved.load(Ordering::Acquire) || entry.age() >= self.max_wait {
            return None;
        }
        let tab = entry.browser_tab_id.or(fallback_tab_id)?;
        let content = entry.content.lock().ok()?;
        let mut wire = HelpRequest::new(
            entry.request_id.clone(),
            content.reason.clone(),
            tab,
            entry.requested_at_ms.load(Ordering::Acquire),
        );
        wire.details = content.details.clone();
        wire.resume_hint = content.resume_hint.clone();
        wire.kind = content.kind;
        wire.url = content.url.clone().or(fallback_url);
        wire.title = content.title.clone().or(fallback_title);
        Some(wire)
    }
}

// neo-local: a request on the same tab within this long of the last resolution continues it.
const SERIES_WINDOW: Duration = Duration::from_secs(120);

// neo-local
fn continuation_text(sequence: u32, instructions: Option<String>) -> Option<String> {
    let prefix = format!("Another check ({sequence}): ");
    Some(match instructions {
        Some(text) => format!("{prefix}{text}"),
        None => prefix.trim_end().to_string(),
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn listeners_hear_open_resolve_and_removal() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1".to_string());
        let mut changes = registry.subscribe();
        let start = *changes.borrow_and_update();

        let entry = registry.open(&session, params("r1")).await;
        assert!(changes.has_changed().is_ok_and(|changed| changed));
        assert_eq!(*changes.borrow_and_update(), start + 1);

        assert!(registry.resolve(&session, None).await);
        assert_eq!(*changes.borrow_and_update(), start + 2);

        let outcome = wait(&registry, &session, &entry, Duration::from_millis(10)).await;
        assert_eq!(outcome, HelpWaitOutcome::Resolved { note: None });
        assert_eq!(*changes.borrow_and_update(), start + 3);
    }

    #[tokio::test(start_paused = true)]
    async fn listeners_hear_a_request_reach_its_cap() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1".to_string());
        let mut changes = registry.subscribe();
        registry.open(&session, params("r1")).await;
        changes.borrow_and_update();

        tokio::time::sleep(Duration::from_secs(61)).await;
        assert!(changes.has_changed().is_ok_and(|changed| changed));
    }

    fn params(id: &str) -> HelpOpenParams {
        HelpOpenParams {
            request_id: id.to_string(),
            reason: "Enter the code".to_string(),
            details: None,
            resume_hint: Some("resume at 15".to_string()),
            kind: Some(HelpRequestKind::Login),
            browser_tab_id: None,
            url: None,
            title: None,
        }
    }

    /// Wait a chunk with neither cancel token armed, the common case in tests.
    async fn wait(
        registry: &HelpRegistry,
        session: &SessionId,
        entry: &Arc<HelpEntry>,
        chunk: Duration,
    ) -> HelpWaitOutcome {
        registry
            .wait_chunk(
                session,
                entry,
                chunk,
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
    }

    #[tokio::test]
    async fn open_reattaches_without_resetting_the_request() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let first = registry.open(&session, params("req-1")).await;
        let second = registry.open(&session, params("req-2")).await;
        assert_eq!(first.request_id(), "req-1");
        assert_eq!(second.request_id(), "req-1");
    }

    // neo-local
    fn tab_params(id: &str, tab: i64, text: &str) -> HelpOpenParams {
        HelpOpenParams {
            browser_tab_id: Some(tab),
            details: Some(text.to_string()),
            ..params(id)
        }
    }

    // neo-local
    #[tokio::test(start_paused = true)]
    async fn human_help_second_request_within_the_window_is_a_continuation() {
        let registry = HelpRegistry::new(Duration::from_secs(600));
        let session = SessionId::new("s1");
        let first = registry.open(&session, tab_params("r1", 7, "solve")).await;
        assert!(!first.is_continuation());
        assert_eq!(first.sequence(), 1);
        registry.resolve(&session, None).await;
        wait(&registry, &session, &first, Duration::from_secs(1)).await;
        tokio::time::advance(Duration::from_secs(119)).await;
        let second = registry.open(&session, tab_params("r2", 7, "again")).await;
        assert_eq!(second.request_id(), "r2");
        assert!(second.is_continuation());
        assert_eq!(second.sequence(), 2);
        let wire = registry.snapshot(&session, None, None, None).await;
        assert_eq!(
            wire.and_then(|w| w.details).as_deref(),
            Some("Another check (2): again")
        );
        // The series keeps counting.
        registry.resolve(&session, None).await;
        wait(&registry, &session, &second, Duration::from_secs(1)).await;
        let third = registry.open(&session, tab_params("r3", 7, "more")).await;
        assert_eq!(third.sequence(), 3);
    }

    // neo-local
    #[tokio::test(start_paused = true)]
    async fn human_help_request_after_the_window_is_fresh() {
        let registry = HelpRegistry::new(Duration::from_secs(600));
        let session = SessionId::new("s1");
        let first = registry.open(&session, tab_params("r1", 7, "solve")).await;
        registry.resolve(&session, None).await;
        wait(&registry, &session, &first, Duration::from_secs(1)).await;
        tokio::time::advance(Duration::from_secs(121)).await;
        let second = registry.open(&session, tab_params("r2", 7, "again")).await;
        assert!(!second.is_continuation());
        assert_eq!(second.sequence(), 1);
        let wire = registry.snapshot(&session, None, None, None).await;
        assert_eq!(wire.and_then(|w| w.details).as_deref(), Some("again"));
    }

    // neo-local
    #[tokio::test]
    async fn human_help_other_tab_is_not_a_continuation() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let first = registry.open(&session, tab_params("r1", 7, "solve")).await;
        registry.resolve(&session, None).await;
        wait(&registry, &session, &first, Duration::from_secs(1)).await;
        let second = registry.open(&session, tab_params("r2", 8, "other")).await;
        assert!(!second.is_continuation());
    }

    // neo-local
    #[tokio::test]
    async fn human_help_call_while_open_updates_the_open_request() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let first = registry.open(&session, tab_params("r1", 7, "solve")).await;
        let second = registry.open(&session, tab_params("r2", 7, "next")).await;
        assert_eq!(second.request_id(), "r1");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(second.is_continuation());
        assert_eq!(second.sequence(), 2);
        let wire = registry.snapshot(&session, None, None, None).await;
        assert_eq!(
            wire.and_then(|w| w.details).as_deref(),
            Some("Another check (2): next")
        );
        assert_eq!(
            registry.open_requests().await,
            vec![("r1".to_string(), Some(7), true)]
        );
    }

    // neo-local
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn human_help_resolve_racing_a_continuation_keeps_the_sequence() {
        for i in 0..50 {
            let registry = Arc::new(HelpRegistry::new(Duration::from_secs(60)));
            let session = SessionId::new(format!("s{i}"));
            registry.open(&session, tab_params("r1", 7, "solve")).await;
            let resolver = {
                let (registry, session) = (registry.clone(), session.clone());
                tokio::spawn(async move { registry.resolve(&session, None).await })
            };
            let opener = {
                let (registry, session) = (registry.clone(), session.clone());
                tokio::spawn(
                    async move { registry.open(&session, tab_params("r2", 7, "again")).await },
                )
            };
            resolver.await.unwrap();
            let second = opener.await.unwrap();
            assert_eq!(second.sequence(), 2);
            assert!(second.is_continuation());
            // Whichever order won, the next request continues the series at 3 once resolved.
            registry.resolve(&session, None).await;
            let third = registry.open(&session, tab_params("r3", 7, "more")).await;
            assert_eq!(third.sequence(), 3, "iteration {i}");
        }
    }

    // neo-local
    #[tokio::test(start_paused = true)]
    async fn human_help_in_place_continuation_gets_the_full_wait_and_new_content() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        registry.open(&session, tab_params("r1", 7, "solve")).await;
        tokio::time::sleep(Duration::from_secs(59)).await;
        let mut again = tab_params("r2", 7, "next");
        again.reason = "second captcha".into();
        again.url = Some("https://shop/two".into());
        registry.open(&session, again).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        let wire = registry
            .snapshot(&session, None, None, None)
            .await
            .expect("still live 30 s after the second check");
        assert_eq!(wire.reason, "second captcha");
        assert_eq!(wire.url.as_deref(), Some("https://shop/two"));
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert!(
            registry
                .snapshot(&session, None, None, None)
                .await
                .is_none()
        );
    }

    // neo-local
    #[tokio::test]
    async fn human_help_request_on_another_tab_replaces_the_open_one() {
        let registry = Arc::new(HelpRegistry::new(Duration::from_secs(60)));
        let session = SessionId::new("s1");
        let first = registry.open(&session, tab_params("r1", 7, "solve")).await;
        let waiter = {
            let (registry, session, first) = (registry.clone(), session.clone(), first.clone());
            tokio::spawn(
                async move { wait(&registry, &session, &first, Duration::from_secs(30)).await },
            )
        };
        tokio::task::yield_now().await;
        let second = registry.open(&session, tab_params("r2", 8, "other")).await;
        assert_eq!(second.request_id(), "r2");
        assert!(!second.is_continuation());
        assert_eq!(waiter.await.unwrap(), HelpWaitOutcome::Superseded);
        assert_eq!(registry.take_superseded(), vec!["r1".to_string()]);
        assert!(registry.take_superseded().is_empty());
        assert_eq!(registry.get(&session).await.unwrap().request_id(), "r2");
    }

    // neo-local
    #[tokio::test(start_paused = true)]
    async fn human_help_resolve_prunes_old_series_records() {
        let registry = HelpRegistry::new(Duration::from_secs(600));
        let old = SessionId::new("old");
        registry.open(&old, tab_params("r1", 7, "x")).await;
        registry.resolve(&old, None).await;
        tokio::time::advance(Duration::from_secs(121)).await;
        let new = SessionId::new("new");
        registry.open(&new, tab_params("r2", 8, "y")).await;
        registry.resolve(&new, None).await;
        assert_eq!(registry.last_resolved.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resolve_makes_the_wait_return_resolved_with_the_note() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let entry = registry.open(&session, params("req-1")).await;
        assert!(
            registry
                .resolve(&session, Some("2fa done".to_string()))
                .await
        );
        let outcome = wait(&registry, &session, &entry, Duration::from_secs(1)).await;
        assert_eq!(
            outcome,
            HelpWaitOutcome::Resolved {
                note: Some("2fa done".to_string())
            }
        );
        assert!(registry.get(&session).await.is_none());
    }

    #[tokio::test]
    async fn chunk_returns_waiting_and_keeps_the_entry() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let entry = registry.open(&session, params("req-1")).await;
        let outcome = wait(&registry, &session, &entry, Duration::from_millis(20)).await;
        assert!(matches!(outcome, HelpWaitOutcome::Waiting { .. }));
        assert!(registry.get(&session).await.is_some());
    }

    #[tokio::test]
    async fn terminal_cancel_returns_cancelled_and_clears_the_entry() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let entry = registry.open(&session, params("req-1")).await;
        let terminal = CancellationToken::new();
        terminal.cancel();
        let outcome = registry
            .wait_chunk(
                &session,
                &entry,
                Duration::from_secs(1),
                &terminal,
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(outcome, HelpWaitOutcome::Cancelled);
        assert!(registry.get(&session).await.is_none());
    }

    #[tokio::test]
    async fn per_call_cancel_interrupts_but_keeps_the_request() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let entry = registry.open(&session, params("req-1")).await;
        let call = CancellationToken::new();
        call.cancel();
        let outcome = registry
            .wait_chunk(
                &session,
                &entry,
                Duration::from_secs(1),
                &CancellationToken::new(),
                &call,
            )
            .await;
        assert_eq!(outcome, HelpWaitOutcome::Interrupted);
        // The request survives so the agent's next call reattaches.
        assert!(registry.get(&session).await.is_some());
    }

    #[tokio::test]
    async fn chunk_past_the_cap_times_out_and_clears_the_entry() {
        let registry = HelpRegistry::new(Duration::from_millis(1));
        let session = SessionId::new("s1");
        let entry = registry.open(&session, params("req-1")).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let outcome = wait(&registry, &session, &entry, Duration::from_millis(5)).await;
        assert_eq!(outcome, HelpWaitOutcome::TimedOut);
        assert!(registry.get(&session).await.is_none());
    }

    #[tokio::test]
    async fn a_stale_waiter_does_not_delete_a_newer_request() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let first = registry.open(&session, params("req-1")).await;
        // First request is resolved and consumed by its waiter, which removes it.
        registry.resolve(&session, None).await;
        wait(&registry, &session, &first, Duration::from_secs(1)).await;
        // A new request opens for the same session.
        let second = registry.open(&session, params("req-2")).await;
        assert_eq!(second.request_id(), "req-2");
        // A late cleanup from the first waiter must not delete the second.
        registry.remove_if_current(&session, &first).await;
        let Some(current) = registry.get(&session).await else {
            panic!("the newer request must survive");
        };
        assert_eq!(current.request_id(), "req-2");
    }

    #[tokio::test]
    async fn snapshot_shows_then_hides_without_removing_for_the_agent() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        registry.open(&session, params("req-1")).await;
        let Some(wire) = registry
            .snapshot(&session, Some(42), Some("https://x".to_string()), None)
            .await
        else {
            panic!("a pending request");
        };
        assert_eq!(wire.browser_tab_id, 42);
        assert_eq!(wire.resume_hint.as_deref(), Some("resume at 15"));
        // No owned tab to take over -> nothing to show, entry untouched.
        assert!(
            registry
                .snapshot(&session, None, None, None)
                .await
                .is_none()
        );
        // Resolved -> hidden from the cockpit but kept so the agent's wait consumes the note.
        registry
            .resolve(&session, Some("2fa done".to_string()))
            .await;
        assert!(
            registry
                .snapshot(&session, Some(42), None, None)
                .await
                .is_none()
        );
        assert!(registry.get(&session).await.is_some());
    }

    #[tokio::test]
    async fn snapshot_prefers_the_tab_pinned_at_request_time() {
        let registry = HelpRegistry::new(Duration::from_secs(60));
        let session = SessionId::new("s1");
        let mut pinned = params("req-1");
        pinned.browser_tab_id = Some(7);
        pinned.url = Some("https://blocked".to_string());
        registry.open(&session, pinned).await;
        // The poll-time fallback points at a different, more-active tab; the pinned tab wins.
        let Some(wire) = registry
            .snapshot(&session, Some(42), Some("https://other".to_string()), None)
            .await
        else {
            panic!("a pending request");
        };
        assert_eq!(wire.browser_tab_id, 7);
        assert_eq!(wire.url.as_deref(), Some("https://blocked"));
    }

    #[tokio::test]
    async fn open_sweeps_orphaned_entries_past_the_cap() {
        let registry = HelpRegistry::new(Duration::from_millis(1));
        let orphan = SessionId::new("ended");
        registry.open(&orphan, params("req-1")).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        // A later request from any session is the independent expiry path that clears the orphan.
        registry
            .open(&SessionId::new("fresh"), params("req-2"))
            .await;
        assert!(registry.get(&orphan).await.is_none());
    }
}
