// neo-local
//! Lazy start: for 90 seconds after a browser start, tabs that load in the background are
//! discarded, so a restored session does not load a hundred pages at once.

use super::{
    TabKeeper,
    bridge::{BridgeError, ExtTab},
};
use crate::config::TabKeeperMode;
use browseros_core::BrowserSession;
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub const WINDOW_MS: i64 = 90_000;
/// Tabs created in this long after the start join the set too.
pub const INCLUDE_NEW_MS: i64 = 15_000;
const SCAN: Duration = Duration::from_secs(2);

/// How long lazy start runs and how often it scans.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub window_ms: i64,
    pub scan: Duration,
    // neo-local: how long the browser had been running when lazy start began. The 15 s and 90 s
    // windows count from the browser's start, not from the end of the startup check.
    pub since_start_ms: i64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            window_ms: WINDOW_MS,
            scan: SCAN,
            since_start_ms: 0,
        }
    }
}

type Key = (String, i64);

/// The tabs lazy start may discard. A tab the person activates leaves it for good.
#[derive(Debug, Default)]
pub struct LazySet {
    members: HashSet<Key>,
    left: HashSet<Key>,
}

impl LazySet {
    /// Feeds one scan of a browser context and returns the ids of tabs to discard now.
    pub fn observe(&mut self, context: &str, tabs: &[ExtTab], elapsed_ms: i64) -> Vec<i64> {
        let mut out = Vec::new();
        for tab in tabs {
            let key = (context.to_string(), tab.id);
            if self.left.contains(&key) {
                continue;
            }
            if tab.active {
                self.members.remove(&key);
                self.left.insert(key);
                continue;
            }
            if elapsed_ms <= INCLUDE_NEW_MS {
                self.members.insert(key.clone());
            }
            let web = tab.url.starts_with("http://") || tab.url.starts_with("https://");
            // A tab with no committed URL, or still navigating, would lose its page if discarded.
            let settled =
                !tab.url.is_empty() && tab.pending_url.as_deref().is_none_or(str::is_empty);
            if self.members.contains(&key) && web && settled && !tab.audible && !tab.discarded {
                out.push(tab.id);
            }
        }
        out
    }
}

/// Scans every 2 s until the window ends or the connection goes away.
pub async fn run(
    keeper: Arc<TabKeeper>,
    session: Arc<BrowserSession>,
    cancel: CancellationToken,
    since_start_ms: i64,
) {
    let timing = Timing {
        since_start_ms,
        ..Timing::default()
    };
    run_with(keeper, session, cancel, timing).await;
}

pub async fn run_with(
    keeper: Arc<TabKeeper>,
    session: Arc<BrowserSession>,
    cancel: CancellationToken,
    timing: Timing,
) {
    let start = Instant::now();
    let offset = timing.since_start_ms.max(0);
    let mut set = LazySet::default();
    let mut logged: HashSet<Key> = HashSet::new();
    let mut warned: HashSet<String> = HashSet::new();
    loop {
        let elapsed = start.elapsed().as_millis() as i64 + offset;
        if elapsed > timing.window_ms || !session.is_connected() {
            return;
        }
        match keeper.bridge().contexts(&session).await {
            Ok(contexts) => {
                // neo-local: agent tabs are the agent's to manage: a group named like an agent's,
                // or a tab a session owns.
                let agent_groups = super::agent::agent_group_ids(&session).await;
                for context in contexts {
                    let tabs = match keeper.bridge().query(&session, &context).await {
                        Ok(tabs) => tabs,
                        Err(BridgeError::NoWorker(_)) => continue,
                        Err(error) => {
                            if warned.insert(context.clone()) {
                                tracing::warn!(%error, context, "tab keeper: lazy start could not read tabs");
                            }
                            continue;
                        }
                    };
                    let mut tabs = tabs;
                    keeper.drop_agent_tabs(&mut tabs, &agent_groups).await;
                    for id in set.observe(&context, &tabs, elapsed) {
                        if keeper.mode() == TabKeeperMode::On {
                            if let Ok(true) = keeper.bridge().discard(&session, &context, id).await
                            {
                                keeper
                                    .stats()
                                    .discarded
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        } else if logged.insert((context.clone(), id)) {
                            tracing::info!(
                                tab_id = id,
                                "tab_keeper would: discard tab {id} (lazy start)"
                            );
                        }
                    }
                }
            }
            Err(error) => {
                if warned.insert(String::new()) {
                    tracing::warn!(%error, "tab keeper: lazy start found no workers");
                }
            }
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(timing.scan) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: i64, url: &str) -> ExtTab {
        ExtTab {
            id,
            discarded: false,
            last_accessed_ms: None,
            audible: false,
            auto_discardable: true,
            active: false,
            pinned: false,
            url: url.into(),
            pending_url: None,
            group_id: -1,
        }
    }

    #[test]
    fn discards_inactive_silent_web_tabs_only() {
        let mut set = LazySet::default();
        let mut active = tab(1, "https://a.com/");
        active.active = true;
        let mut loud = tab(3, "https://c.com/");
        loud.audible = true;
        let mut done = tab(4, "https://d.com/");
        done.discarded = true;
        let tabs = [
            active,
            tab(2, "https://b.com/"),
            loud,
            done,
            tab(5, "chrome://newtab/"),
        ];
        assert_eq!(set.observe("c", &tabs, 0), [2]);
    }

    #[test]
    fn tabs_without_a_committed_url_are_skipped_until_they_commit() {
        let mut set = LazySet::default();
        let empty = tab(1, "");
        let mut navigating = tab(2, "https://a.com/");
        navigating.pending_url = Some("https://b.com/".into());
        assert!(set.observe("c", &[empty, navigating], 0).is_empty());
        // Both commit later and are still in the set (they joined in the first 15 s).
        let committed = [tab(1, "https://x.com/"), tab(2, "https://b.com/")];
        assert_eq!(set.observe("c", &committed, 20_000), [1, 2]);
    }

    #[test]
    fn tabs_created_in_the_first_15_seconds_join_later_ones_do_not() {
        let mut set = LazySet::default();
        assert_eq!(set.observe("c", &[tab(1, "https://a.com/")], 0), [1]);
        assert_eq!(
            set.observe(
                "c",
                &[tab(1, "https://a.com/"), tab(2, "https://b.com/")],
                14_000
            ),
            [1, 2]
        );
        let all = [
            tab(1, "https://a.com/"),
            tab(2, "https://b.com/"),
            tab(3, "https://c.com/"),
        ];
        assert_eq!(
            set.observe("c", &all, 16_000),
            [1, 2],
            "tab 3 came too late"
        );
    }

    #[test]
    fn a_tab_the_person_activates_leaves_the_set_for_good() {
        let mut set = LazySet::default();
        assert_eq!(set.observe("c", &[tab(1, "https://a.com/")], 0), [1]);
        let mut opened = tab(1, "https://a.com/");
        opened.active = true;
        assert!(set.observe("c", &[opened], 2_000).is_empty());
        assert!(
            set.observe("c", &[tab(1, "https://a.com/")], 4_000)
                .is_empty()
        );
    }

    #[test]
    fn contexts_are_kept_apart() {
        let mut set = LazySet::default();
        set.observe("a", &[tab(1, "https://a.com/")], 0);
        let mut active = tab(1, "https://a.com/");
        active.active = true;
        set.observe("b", &[active], 0);
        assert_eq!(set.observe("a", &[tab(1, "https://a.com/")], 2_000), [1]);
    }
}
