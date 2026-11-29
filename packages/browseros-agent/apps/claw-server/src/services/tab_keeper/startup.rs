// neo-local
//! Browser-start detection and the startup check that restores windows lost in a crash.

use super::{
    TabKeeper,
    logic::{self, find_missing_windows},
    restore::{Reuse, restore_windows},
    snapshot::{LiveWindow, ProfileSnapshot, WinSnap, live_windows, profile_contexts},
};
use crate::config::TabKeeperMode;
use browseros_core::BrowserSession;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The server is a child of the browser. It counts as a browser start when the parent process
/// started less than this long before the server's first connection.
pub const BROWSER_START_WINDOW_MS: i64 = 120_000;
/// The tab count must hold for this long before the check reads the live windows.
pub const STABLE_MS: i64 = 4_000;
/// The check gives up waiting for a stable tab count after this long.
pub const STABLE_MAX_MS: i64 = 25_000;
const POLL: Duration = Duration::from_millis(500);

/// Whether a parent that started at `parent_start_ms` makes `now_ms` a browser start.
#[must_use]
pub fn is_browser_start(parent_start_ms: Option<i64>, now_ms: i64) -> bool {
    parent_start_ms.is_some_and(|start| now_ms >= start && now_ms - start < BROWSER_START_WINDOW_MS)
}

/// Seconds from `ps -o etime=` output: `[[dd-]hh:]mm:ss`.
#[must_use]
pub fn parse_etime(text: &str) -> Option<i64> {
    let text = text.trim();
    let (days, rest) = match text.split_once('-') {
        Some((d, rest)) => (d.parse::<i64>().ok()?, rest),
        None => (0, text),
    };
    let parts: Vec<i64> = rest
        .split(':')
        .map(|p| p.parse::<i64>().ok())
        .collect::<Option<_>>()?;
    let seconds = match parts.as_slice() {
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(days * 86_400 + seconds)
}

/// When the parent process started, in epoch milliseconds. Read with `ps` because the workspace
/// forbids the `unsafe` a direct `sysctl(KERN_PROC_PID)` call needs.
#[cfg(unix)]
pub async fn parent_start_ms() -> Option<i64> {
    let parent = std::os::unix::process::parent_id();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("ps")
            .args(["-o", "etime=", "-p", &parent.to_string()])
            .output()
    })
    .await
    .ok()?
    .ok()?;
    let elapsed = parse_etime(&String::from_utf8_lossy(&output.stdout))?;
    Some(crate::clock::now_epoch_ms() - elapsed * 1000)
}

#[cfg(not(unix))]
pub async fn parent_start_ms() -> Option<i64> {
    None
}

/// Tells when a count has not changed for `STABLE_MS`.
#[derive(Debug)]
pub struct Stability {
    last: Option<usize>,
    since_ms: i64,
    hold_ms: i64,
}

impl Default for Stability {
    fn default() -> Self {
        Self::holding(STABLE_MS)
    }
}

impl Stability {
    /// A count that must hold for `hold_ms`.
    #[must_use]
    pub fn holding(hold_ms: i64) -> Self {
        Self {
            last: None,
            since_ms: 0,
            hold_ms,
        }
    }

    /// Feeds one sample; true once the count has held for `STABLE_MS`.
    pub fn observe(&mut self, count: usize, now_ms: i64) -> bool {
        if self.last != Some(count) {
            self.last = Some(count);
            self.since_ms = now_ms;
        }
        now_ms - self.since_ms >= self.hold_ms
    }
}

#[must_use]
pub fn is_ntp(url: &str) -> bool {
    url.starts_with("chrome://newtab") || url.starts_with("chrome://new-tab-page")
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestorePlan {
    pub missing: Vec<WinSnap>,
    pub reuse: Option<Reuse>,
}

/// What to restore for one profile: the stored windows the live ones do not cover, and the
/// new-tab-page window to restore into when the profile has just that.
#[must_use]
pub fn plan_restore(stored: &ProfileSnapshot, live: &[LiveWindow]) -> RestorePlan {
    let live_urls = logic::countable(
        live.iter()
            .flat_map(|w| w.tabs.iter())
            .map(|t| t.url.as_str()),
    );
    let missing: Vec<WinSnap> = find_missing_windows(Some(stored), &live_urls)
        .into_iter()
        .cloned()
        .collect();
    let reuse = match live {
        [only] if only.tabs.len() == 1 && is_ntp(&only.tabs[0].url) && !missing.is_empty() => {
            Some(Reuse {
                window_id: only.window_id,
                ntp_tab_id: Some(only.tabs[0].tab_id),
            })
        }
        _ => None,
    };
    RestorePlan { missing, reuse }
}

async fn tab_count(session: &BrowserSession) -> Option<usize> {
    let tabs = session.cdp("Browser.getTabs", json!({}), None).await.ok()?;
    Some(tabs["tabs"].as_array()?.len())
}

/// Waits until the tab count is stable, or `STABLE_MAX_MS` passes. False on cancel.
pub(super) async fn wait_stable(session: &BrowserSession, cancel: &CancellationToken) -> bool {
    let start = Instant::now();
    let mut stability = Stability::default();
    loop {
        let now = start.elapsed().as_millis() as i64;
        if let Some(count) = tab_count(session).await
            && stability.observe(count, now)
        {
            return true;
        }
        if now >= STABLE_MAX_MS {
            return true;
        }
        tokio::select! {
            () = cancel.cancelled() => return false,
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

/// Windows and tabs together: either changing means the browser is still opening things.
async fn window_and_tab_count(session: &BrowserSession) -> Option<usize> {
    let tabs = tab_count(session).await?;
    let windows = session
        .cdp("Browser.getWindows", json!({}), None)
        .await
        .ok()?;
    Some(tabs + windows["windows"].as_array()?.len() * 1_000_000)
}

// neo-local
/// Waits until the window count and the tab count have held for `stable_ms`, or `STABLE_MAX_MS`
/// passes. After a profile reopen the browser may restore several windows one by one. False on
/// cancel.
pub(super) async fn wait_settled(
    session: &BrowserSession,
    cancel: &CancellationToken,
    stable_ms: i64,
) -> bool {
    let start = Instant::now();
    let mut stability = Stability::holding(stable_ms);
    loop {
        let now = start.elapsed().as_millis() as i64;
        if let Some(count) = window_and_tab_count(session).await
            && stability.observe(count, now)
        {
            return true;
        }
        if now >= STABLE_MAX_MS {
            return true;
        }
        tokio::select! {
            () = cancel.cancelled() => return false,
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

/// Restores the windows the stored snapshots have and the browser lost. In shadow mode it only
/// logs what it would restore.
pub async fn run_check(
    keeper: &TabKeeper,
    session: &Arc<BrowserSession>,
    cancel: &CancellationToken,
) {
    if !wait_stable(session, cancel).await {
        return;
    }
    if let Err(error) = check(keeper, session).await {
        tracing::warn!(%error, "tab keeper: startup check failed");
        keeper.stats().set_error(format!("startup check: {error}"));
    }
}

pub(super) async fn check(keeper: &TabKeeper, session: &Arc<BrowserSession>) -> Result<(), String> {
    let live = live_windows(session).await.map_err(|e| e.to_string())?;
    let profiles = session
        .cdp("Browser.getProfiles", json!({}), None)
        .await
        .map_err(|e| e.to_string())?;
    let contexts = profile_contexts(&live, &profiles);
    let dry_run = keeper.mode() != TabKeeperMode::On;
    // neo-local: only the person's windows count, and their agent-group tabs do not match the
    // saved windows. An agent window is not a reason to restore into it.
    let user_ids = keeper.user_window_ids(session, &live).await;
    let groups = super::agent::agent_group_ids(session).await;
    let live = super::agent::without_agent_tabs(&live, &groups);
    for profile in keeper.store().profiles().await.map_err(|e| e.to_string())? {
        let Some(stored) = keeper
            .store()
            .current(&profile)
            .await
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        let live_here: Vec<LiveWindow> = live
            .iter()
            .filter(|w| w.profile_key == profile && user_ids.contains(&w.window_id))
            .cloned()
            .collect();
        if live_here.is_empty() {
            // The person closed this profile, or only an agent has windows in it. Its windows
            // come back when they reopen it.
            tracing::info!(
                profile,
                "tab keeper: the profile has no window of the person's; not restoring"
            );
            continue;
        }
        let mut plan = plan_restore(&stored.snap, &live_here);
        if plan.missing.is_empty() {
            continue;
        }
        // neo-local: a lone new-tab window may be the person's own; restore into new windows.
        plan.reuse = None;
        let Some(context) = contexts.get(&profile) else {
            tracing::warn!(
                profile,
                "tab keeper: no browser context for the profile; not restoring"
            );
            continue;
        };
        let report = restore_windows(
            keeper,
            session,
            &profile,
            context,
            &plan.missing,
            plan.reuse,
            dry_run,
        )
        .await?;
        if dry_run {
            tracing::info!(
                profile,
                windows = plan.missing.len(),
                "tab_keeper would: restore {} missing window(s) after the browser start",
                plan.missing.len()
            );
        } else {
            tracing::info!(
                profile,
                windows = report.window_ids.len(),
                tabs = report.tabs,
                "tab keeper: startup restore done"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::{LiveTab, TabSnap};
    use super::*;

    #[test]
    fn browser_start_is_a_parent_younger_than_120_seconds() {
        let now = 1_000_000_000;
        assert!(is_browser_start(Some(now - 119_999), now));
        assert!(!is_browser_start(Some(now - 120_000), now));
        assert!(!is_browser_start(Some(now - 3_600_000), now));
        assert!(!is_browser_start(None, now));
        assert!(
            !is_browser_start(Some(now + 5_000), now),
            "a parent from the future is no start"
        );
    }

    #[test]
    fn etime_parses_every_ps_format() {
        assert_eq!(parse_etime("  01:05\n"), Some(65));
        assert_eq!(parse_etime("02:01:05"), Some(7265));
        assert_eq!(parse_etime("3-00:00:10"), Some(259_210));
        assert_eq!(parse_etime(""), None);
        assert_eq!(parse_etime("abc"), None);
    }

    #[test]
    fn stability_needs_four_unchanged_seconds() {
        let mut s = Stability::default();
        assert!(!s.observe(10, 0));
        assert!(!s.observe(10, 3_999));
        assert!(s.observe(10, 4_000));
        assert!(!s.observe(11, 4_500), "a changed count restarts the wait");
        assert!(s.observe(11, 8_500));
    }

    fn stored(windows: Vec<Vec<&str>>) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_key: "Default".into(),
            windows: windows
                .into_iter()
                .map(|urls| WinSnap {
                    tabs: urls
                        .into_iter()
                        .map(|u| TabSnap {
                            url: u.into(),
                            ..TabSnap::default()
                        })
                        .collect(),
                    ..WinSnap::default()
                })
                .collect(),
            ..ProfileSnapshot::default()
        }
    }

    fn live(window_id: i64, urls: &[&str]) -> LiveWindow {
        LiveWindow {
            window_id,
            profile_key: "Default".into(),
            profile_name: "Default".into(),
            context_id: Some("c".into()),
            focused: false,
            tabs: urls
                .iter()
                .enumerate()
                .map(|(i, u)| LiveTab {
                    tab_id: 100 + i as i64,
                    window_id,
                    url: (*u).into(),
                    active: i == 0,
                    pinned: false,
                    group_id: None,
                })
                .collect(),
        }
    }

    #[test]
    fn crash_leaving_an_ntp_window_restores_into_it() {
        let snap = stored(vec![vec!["https://a.com/", "https://b.com/"]]);
        let plan = plan_restore(&snap, &[live(7, &["chrome://newtab/"])]);
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(
            plan.reuse,
            Some(Reuse {
                window_id: 7,
                ntp_tab_id: Some(100)
            })
        );
    }

    #[test]
    fn normal_restore_by_the_browser_finds_nothing_missing() {
        let snap = stored(vec![vec!["https://a.com/", "https://b.com/"]]);
        let plan = plan_restore(&snap, &[live(7, &["https://a.com/", "https://b.com/"])]);
        assert!(plan.missing.is_empty());
        assert_eq!(plan.reuse, None);
    }

    #[test]
    fn two_live_windows_never_reuse_and_missing_ones_are_listed() {
        let snap = stored(vec![vec!["https://a.com/"], vec!["https://b.com/"]]);
        let plan = plan_restore(
            &snap,
            &[live(1, &["https://a.com/"]), live(2, &["chrome://newtab/"])],
        );
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(plan.reuse, None);
    }
}
