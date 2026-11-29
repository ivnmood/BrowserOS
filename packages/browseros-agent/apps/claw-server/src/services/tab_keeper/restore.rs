// neo-local
//! Reopens saved windows and guards against the browser's own restore doing it twice.

use super::{
    TabKeeper,
    logic::{self, DUPLICATE_THRESHOLD},
    snapshot::{LiveWindow, WinSnap, live_windows},
};
use browseros_core::BrowserSession;
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

/// For five minutes after the server restores windows, a new window that overlaps one of them by
/// 80% means the person pressed the browser's Restore: the server's copy is closed.
pub const GUARD_MS: i64 = 5 * 60 * 1000;

/// A window that holds only a new-tab page and takes the first restored window's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reuse {
    pub window_id: i64,
    /// The new-tab page to close afterwards, when the window has one.
    pub ntp_tab_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub window_ids: Vec<i64>,
    pub tabs: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestoredWindow {
    pub window_id: i64,
    pub urls: Vec<String>,
    /// The window was the person's own new-tab window, which took the restored tabs. It is never
    /// the server's copy.
    pub reused: bool,
}

/// What the duplicate guard watches after a restore.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreRecord {
    pub profile: String,
    pub at_ms: i64,
    pub windows: Vec<RestoredWindow>,
    /// Windows that existed before the restore began. Only newer ones, other than the windows the
    /// restore made, can be the browser's copy.
    pub known_window_ids: BTreeSet<i64>,
}

/// Whether the server's copy still looks like what it restored: every countable URL it has now
/// was in the restored window (the person added nothing), and it still has at least
/// `DUPLICATE_THRESHOLD` of the restored URLs (the person did not close most of them).
#[must_use]
fn copy_is_untouched(restored: &[String], current: &[String]) -> bool {
    !current.is_empty()
        && logic::overlap(current, restored) >= 1.0
        && logic::overlap(restored, current) >= DUPLICATE_THRESHOLD
}

/// Restored windows that a newer window duplicates, to close.
#[must_use]
pub fn duplicates_to_close(record: &RestoreRecord, live: &[LiveWindow], now_ms: i64) -> Vec<i64> {
    if now_ms - record.at_ms > GUARD_MS {
        return Vec::new();
    }
    let server_made: BTreeSet<i64> = record.windows.iter().map(|w| w.window_id).collect();
    let mut out = Vec::new();
    for restored in &record.windows {
        if restored.urls.is_empty() || restored.reused {
            continue;
        }
        let Some(copy) = live.iter().find(|w| w.window_id == restored.window_id) else {
            continue;
        };
        let current = logic::countable(copy.tabs.iter().map(|t| t.url.as_str()));
        if !copy_is_untouched(&restored.urls, &current) {
            continue;
        }
        let duplicated = live.iter().any(|w| {
            w.profile_key == record.profile
                && !record.known_window_ids.contains(&w.window_id)
                && !server_made.contains(&w.window_id)
                && {
                    let urls = logic::countable(w.tabs.iter().map(|t| t.url.as_str()));
                    !urls.is_empty() && logic::overlap(&restored.urls, &urls) >= DUPLICATE_THRESHOLD
                }
        });
        if duplicated {
            out.push(restored.window_id);
        }
    }
    out
}

fn id_of(value: &Value, path: &[&str]) -> Option<i64> {
    let mut cur = value;
    for key in path {
        cur = &cur[*key];
    }
    cur.as_i64()
}

/// Restores `windows` of `profile` in the browser context `context`. In `dry_run` it only logs
/// `tab_keeper would: ...`. Each tab opens in the background and is discarded at once, so nothing
/// loads. With `reuse`, the first window's tabs go into that window and its new-tab page closes.
pub async fn restore_windows(
    keeper: &TabKeeper,
    session: &Arc<BrowserSession>,
    profile: &str,
    context: &str,
    windows: &[WinSnap],
    reuse: Option<Reuse>,
    dry_run: bool,
) -> Result<RestoreReport, String> {
    let mut report = RestoreReport::default();
    let mut record_windows = Vec::new();
    // The windows that exist before the restore makes any. Read first: a window the browser
    // restores while this runs is not one of these, so the guard can see it. When the browser
    // cannot be read, the guard is not armed rather than guessing.
    let known_before: Option<BTreeSet<i64>> = if dry_run {
        None
    } else {
        live_windows(session)
            .await
            .ok()
            .map(|live| live.iter().map(|w| w.window_id).collect())
    };
    let mut reuse = reuse;
    for window in windows {
        // Tabs that count; browser pages like the new-tab page are not worth reopening.
        let tabs: Vec<&super::snapshot::TabSnap> = window
            .tabs
            .iter()
            .filter(|t| logic::norm_url(&t.url).is_some())
            .collect();
        if tabs.is_empty() {
            continue;
        }
        if dry_run {
            tracing::info!(
                profile,
                tabs = tabs.len(),
                "tab_keeper would: restore a window of {} tabs",
                tabs.len()
            );
            continue;
        }
        let reused = reuse.take();
        let (window_id, first_tab) = match reused {
            Some(r) => (r.window_id, None),
            None => {
                let created = session
                    .cdp(
                        "Browser.createWindow",
                        json!({"url": tabs[0].url, "browserContextId": context}),
                        None,
                    )
                    .await
                    .map_err(|e| format!("createWindow: {e}"))?;
                let window_id = id_of(&created, &["window", "windowId"])
                    .ok_or("createWindow returned no window")?;
                let first = match id_of(&created, &["window", "activeTabId"]) {
                    Some(id) => Some(id),
                    None => first_tab_of(session, window_id).await,
                };
                (window_id, first)
            }
        };
        let mut tab_ids: Vec<Option<i64>> = Vec::with_capacity(tabs.len());
        let mut to_discard: Vec<(i64, String)> = Vec::new();
        for (i, tab) in tabs.iter().enumerate() {
            if i == 0 && reused.is_none() {
                // Opened with the window, and it is the active tab, which cannot be discarded.
                if let (true, Some(id)) = (tab.pinned, first_tab) {
                    let _ = session
                        .cdp("Browser.pinTab", json!({"tabId": id}), None)
                        .await;
                }
                tab_ids.push(first_tab);
                continue;
            }
            let created = session
                .cdp(
                    "Browser.createTab",
                    json!({"url": tab.url, "windowId": window_id,
                           "background": true, "pinned": tab.pinned}),
                    None,
                )
                .await;
            let id = match created {
                Ok(value) => id_of(&value, &["tab", "tabId"]),
                Err(error) => {
                    tracing::warn!(%error, url = %tab.url, "tab keeper: could not reopen a tab");
                    None
                }
            };
            if let Some(id) = id {
                to_discard.push((id, tab.url.clone()));
            }
            tab_ids.push(id);
        }
        for group in &window.groups {
            let ids: Vec<i64> = tabs
                .iter()
                .zip(&tab_ids)
                .filter(|(t, _)| !t.pinned && t.group_key.as_deref() == Some(group.key.as_str()))
                .filter_map(|(_, id)| *id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            let made = session
                .cdp(
                    "Browser.createTabGroup",
                    json!({"tabIds": ids, "title": group.title}),
                    None,
                )
                .await;
            let Some(group_id) = made
                .ok()
                .and_then(|v| v["group"]["groupId"].as_str().map(str::to_string))
            else {
                tracing::warn!(title = %group.title, "tab keeper: could not recreate a tab group");
                continue;
            };
            let _ = session
                .cdp(
                    "Browser.updateTabGroup",
                    json!({"groupId": group_id, "title": group.title,
                           "color": if group.color.is_empty() { "grey" } else { group.color.as_str() },
                           "collapsed": group.collapsed}),
                    None,
                )
                .await;
        }
        if let Some(Reuse {
            ntp_tab_id: Some(ntp),
            ..
        }) = reused
        {
            close_if_still_ntp(session, ntp).await;
        }
        discard_committed(keeper, session, context, to_discard).await;
        report.window_ids.push(window_id);
        report.tabs += tabs.len();
        record_windows.push(RestoredWindow {
            window_id,
            urls: logic::countable(tabs.iter().map(|t| t.url.as_str())),
            reused: reused.is_some(),
        });
    }
    if !report.window_ids.is_empty() {
        keeper
            .stats()
            .restored
            .fetch_add(report.tabs as u64, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            profile,
            windows = report.window_ids.len(),
            tabs = report.tabs,
            "tab keeper: restored windows"
        );
        if let Some(known) = known_before {
            keeper.record_restore(RestoreRecord {
                profile: profile.to_string(),
                at_ms: crate::clock::now_epoch_ms(),
                windows: record_windows,
                known_window_ids: known,
            });
        }
    }
    Ok(report)
}

/// Closes the new-tab page a restore took over, after checking that the tab is still a new-tab
/// page: the person may have typed an address in it while the restore ran. A tab that cannot be
/// read, or that is navigating, stays open.
async fn close_if_still_ntp(session: &BrowserSession, tab_id: i64) {
    let Ok(info) = session
        .cdp("Browser.getTabInfo", json!({"tabId": tab_id}), None)
        .await
    else {
        return;
    };
    let tab = &info["tab"];
    let url = tab["url"].as_str().unwrap_or_default();
    let navigating = tab["pendingUrl"].as_str().is_some_and(|u| !u.is_empty());
    if !super::startup::is_ntp(url) || navigating {
        tracing::info!(
            tab_id,
            url,
            "tab keeper: left the tab open, it is no longer a new-tab page"
        );
        return;
    }
    let _ = session
        .cdp("Browser.closeTab", json!({"tabId": tab_id}), None)
        .await;
}

/// Discards each tab once its navigation has committed; a tab that never commits stays loaded.
/// A few at a time, in order.
async fn discard_committed(
    keeper: &TabKeeper,
    session: &Arc<BrowserSession>,
    context: &str,
    tabs: Vec<(i64, String)>,
) {
    use futures_util::StreamExt;
    let timing = keeper.commit_timing();
    futures_util::stream::iter(tabs)
        .map(|(id, url)| async move {
            if !super::commit::wait_committed(session, id, timing).await {
                tracing::warn!(tab_id = id, %url, "tab keeper: a restored tab never committed; leaving it loaded");
                return;
            }
            match keeper.bridge().discard(session, context, id).await {
                Ok(true) => {
                    keeper.stats().discarded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(false) => {}
                Err(error) => tracing::debug!(%error, "tab keeper: could not discard a restored tab"),
            }
        })
        .buffered(8)
        .collect::<Vec<()>>()
        .await;
}

async fn first_tab_of(session: &BrowserSession, window_id: i64) -> Option<i64> {
    let tabs = session
        .cdp("Browser.getTabs", json!({"windowId": window_id}), None)
        .await
        .ok()?;
    tabs["tabs"].as_array()?.first()?["tabId"].as_i64()
}

#[cfg(test)]
mod tests {
    use super::super::{
        bridge::{CLAW_EXTENSION_ID, mock::MockCdp},
        snapshot::{GroupSnap, LiveTab, TabSnap},
    };
    use super::*;
    use crate::{
        config::TabKeeperMode,
        db::{Database, tab_snapshots::TabSnapshotsRepository},
    };
    use tempfile::tempdir;

    async fn keeper(dir: &std::path::Path, mode: TabKeeperMode) -> anyhow::Result<Arc<TabKeeper>> {
        let db = Database::open(dir.join("browserclaw.sqlite")).await?;
        Ok(TabKeeper::new(mode, TabSnapshotsRepository::new(db)))
    }

    fn tab(url: &str, pinned: bool, group: Option<&str>) -> TabSnap {
        TabSnap {
            url: url.into(),
            title: String::new(),
            pinned,
            group_key: group.map(str::to_string),
        }
    }

    fn window() -> WinSnap {
        WinSnap {
            window_id: 0,
            focused: true,
            tabs: vec![
                tab("https://a.com/", true, None),
                tab("https://b.com/", false, Some("g1")),
                tab("chrome://newtab/", false, None),
                tab("https://c.com/", false, Some("g1")),
                tab("https://d.com/", false, None),
            ],
            groups: vec![GroupSnap {
                key: "g1".into(),
                title: "claude/x".into(),
                color: "blue".into(),
                collapsed: true,
            }],
        }
    }

    fn mock() -> Arc<MockCdp> {
        MockCdp::new(
            vec![serde_json::json!({"type":"service_worker","targetId":"w",
                "url":format!("chrome-extension://{CLAW_EXTENSION_ID}/b.js"),
                "browserContextId":"ctx"})],
            serde_json::json!(true),
        )
    }

    const OF_INTEREST: [&str; 8] = [
        "Browser.createWindow",
        "Browser.createTab",
        "Browser.pinTab",
        "Browser.createTabGroup",
        "Browser.updateTabGroup",
        "Browser.closeTab",
        "Browser.closeWindow",
        "Runtime.evaluate",
    ];

    fn trace(cdp: &MockCdp) -> Vec<String> {
        cdp.calls_of(&OF_INTEREST)
            .into_iter()
            .map(|(m, p)| match m.as_str() {
                "Runtime.evaluate" => "discard".to_string(),
                "Browser.createTab" => format!("createTab {}", p["url"].as_str().unwrap_or("")),
                "Browser.createWindow" => {
                    format!("createWindow {}", p["url"].as_str().unwrap_or(""))
                }
                _ => m.trim_start_matches("Browser.").to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn restore_creates_window_tabs_then_groups_and_discards_each_tab() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = mock();
        let session = cdp.session();
        let report = restore_windows(
            &keeper,
            &session,
            "Default",
            "ctx",
            &[window()],
            None,
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert_eq!(report.tabs, 4);
        assert_eq!(report.window_ids.len(), 1);
        assert_eq!(
            trace(&cdp),
            [
                "createWindow https://a.com/",
                "pinTab",
                "createTab https://b.com/",
                "createTab https://c.com/",
                "createTab https://d.com/",
                "createTabGroup",
                "updateTabGroup",
                "discard",
                "discard",
                "discard",
            ]
        );
        let group = cdp.calls_of(&["Browser.updateTabGroup"]);
        assert_eq!(group[0].1["title"], "claude/x");
        assert!(
            group[0].1["groupId"].is_string(),
            "the group id is the browser's string"
        );
        assert_eq!(group[0].1["collapsed"], true);
        let create = cdp.calls_of(&["Browser.createWindow"]);
        assert_eq!(create[0].1["browserContextId"], "ctx");
        let tabs = cdp.calls_of(&["Browser.createTab"]);
        assert_eq!(tabs[0].1["background"], true);
        Ok(())
    }

    fn one_a() -> WinSnap {
        WinSnap {
            tabs: vec![tab("https://a.com/", false, None)],
            ..WinSnap::default()
        }
    }

    #[tokio::test]
    async fn restore_into_an_ntp_window_reuses_it_and_closes_the_ntp() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = mock();
        cdp.set_sequence(
            "Browser.getTabInfo",
            vec![serde_json::json!({"tab":{"url":"chrome://newtab/"}})],
        );
        let session = cdp.session();
        let reuse = Reuse {
            window_id: 7,
            ntp_tab_id: Some(70),
        };
        restore_windows(
            &keeper,
            &session,
            "Default",
            "ctx",
            &[one_a()],
            Some(reuse),
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert_eq!(
            trace(&cdp),
            ["createTab https://a.com/", "closeTab", "discard"]
        );
        assert_eq!(cdp.calls_of(&["Browser.closeTab"])[0].1["tabId"], 70);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_ntp_is_not_closed_when_the_person_navigated_it_meanwhile() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = mock();
        // Every tab reads as a real page now, the NTP included.
        let session = cdp.session();
        let reuse = Reuse {
            window_id: 7,
            ntp_tab_id: Some(70),
        };
        restore_windows(
            &keeper,
            &session,
            "Default",
            "ctx",
            &[one_a()],
            Some(reuse),
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert!(
            cdp.calls_of(&["Browser.closeTab"]).is_empty(),
            "a tab with a real page was closed"
        );
        let infos = cdp.calls_of(&["Browser.getTabInfo"]);
        assert!(
            infos.iter().any(|(_, p)| p["tabId"] == 70),
            "the tab was re-read"
        );
        Ok(())
    }

    fn one_tab_window() -> WinSnap {
        WinSnap {
            tabs: vec![
                tab("https://a.com/", false, None),
                tab("https://b.com/", false, None),
            ],
            ..WinSnap::default()
        }
    }

    fn fast(keeper: &TabKeeper) {
        keeper.set_commit_timing(super::super::commit::CommitTiming {
            poll: std::time::Duration::from_millis(1),
            max: std::time::Duration::from_millis(30),
        });
    }

    #[tokio::test]
    async fn a_tab_is_discarded_only_after_its_navigation_commits() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        fast(&keeper);
        let cdp = mock();
        // The restored tab has no URL, then a blank page, then commits.
        cdp.set_sequence(
            "Browser.getTabInfo",
            vec![
                serde_json::json!({"tab":{"url":""}}),
                serde_json::json!({"tab":{"url":"about:blank"}}),
                serde_json::json!({"tab":{"url":"https://b.com/"}}),
            ],
        );
        let session = cdp.session();
        restore_windows(
            &keeper,
            &session,
            "Default",
            "ctx",
            &[one_tab_window()],
            None,
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let calls = cdp.calls_of(&["Browser.getTabInfo", "Runtime.evaluate"]);
        let first_discard = calls.iter().position(|(m, _)| m == "Runtime.evaluate");
        let polls_before = calls
            .iter()
            .take(first_discard.unwrap_or(0))
            .filter(|(m, _)| m == "Browser.getTabInfo")
            .count();
        assert!(
            first_discard.is_some(),
            "the tab is discarded once committed"
        );
        assert_eq!(polls_before, 3, "it polled until the URL committed");
        Ok(())
    }

    #[tokio::test]
    async fn a_tab_that_never_commits_is_left_loaded() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        fast(&keeper);
        let cdp = mock();
        cdp.set_sequence(
            "Browser.getTabInfo",
            vec![serde_json::json!({"tab":{"url":""}})],
        );
        let session = cdp.session();
        restore_windows(
            &keeper,
            &session,
            "Default",
            "ctx",
            &[one_tab_window()],
            None,
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert!(cdp.expressions().is_empty(), "nothing was discarded");
        Ok(())
    }

    #[tokio::test]
    async fn dry_run_restore_sends_no_browser_call() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::Shadow).await?;
        let cdp = mock();
        let session = cdp.session();
        let report = restore_windows(&keeper, &session, "Default", "ctx", &[window()], None, true)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(report, RestoreReport::default());
        assert!(cdp.methods().is_empty());
        Ok(())
    }

    fn live(window_id: i64, urls: &[&str]) -> LiveWindow {
        LiveWindow {
            window_id,
            profile_key: "Default".into(),
            profile_name: "Default".into(),
            context_id: None,
            focused: false,
            tabs: urls
                .iter()
                .enumerate()
                .map(|(i, u)| LiveTab {
                    tab_id: i as i64,
                    window_id,
                    url: (*u).into(),
                    active: false,
                    pinned: false,
                    group_id: None,
                })
                .collect(),
        }
    }

    fn record(windows: Vec<RestoredWindow>, known: &[i64]) -> RestoreRecord {
        RestoreRecord {
            profile: "Default".into(),
            at_ms: 1000,
            windows,
            known_window_ids: known.iter().copied().collect(),
        }
    }

    fn restored(window_id: i64, urls: &[String], reused: bool) -> RestoredWindow {
        RestoredWindow {
            window_id,
            urls: urls.to_vec(),
            reused,
        }
    }

    #[test]
    fn duplicate_guard_closes_the_servers_copy_of_a_window_the_browser_restored() {
        let urls: Vec<String> = (0..10).map(|i| format!("https://x.com/{i}")).collect();
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        let rec = record(vec![restored(5, &urls, false)], &[1]);
        let server_copy = live(5, &refs);
        let browser_copy = live(9, &refs[..8]);
        let partial = live(9, &refs[..7]);
        let old = live(1, &refs);
        assert_eq!(
            duplicates_to_close(
                &rec,
                &[old.clone(), server_copy.clone(), browser_copy.clone()],
                2000
            ),
            [5]
        );
        assert!(
            duplicates_to_close(&rec, &[old.clone(), server_copy.clone(), partial], 2000)
                .is_empty()
        );
        assert!(duplicates_to_close(&rec, &[old, server_copy.clone()], 2000).is_empty());
        assert!(
            duplicates_to_close(&rec, &[server_copy, browser_copy], 1000 + GUARD_MS + 1).is_empty(),
            "the guard lasts five minutes"
        );
    }

    // neo-local
    #[test]
    fn the_servers_copy_is_closed_only_while_the_person_has_not_used_it() {
        let urls: Vec<String> = (0..10).map(|i| format!("https://x.com/{i}")).collect();
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        let rec = record(vec![restored(5, &urls, false)], &[1]);
        let browser_copy = live(9, &refs);
        // The person opened a page of their own in the copy.
        let mut extra = refs.clone();
        extra.push("https://mine.com/");
        assert!(
            duplicates_to_close(&rec, &[live(5, &extra), browser_copy.clone()], 2000).is_empty()
        );
        // The person closed most of it: 7 of 10 left is under 80%.
        assert!(
            duplicates_to_close(&rec, &[live(5, &refs[..7]), browser_copy.clone()], 2000)
                .is_empty()
        );
        // 8 of 10 left and nothing added: still the server's copy.
        assert_eq!(
            duplicates_to_close(&rec, &[live(5, &refs[..8]), browser_copy.clone()], 2000),
            [5]
        );
        // The copy is gone already.
        assert!(duplicates_to_close(&rec, &[browser_copy], 2000).is_empty());
    }

    // neo-local
    #[test]
    fn the_persons_own_new_tab_window_is_never_the_servers_copy() {
        let urls: Vec<String> = (0..10).map(|i| format!("https://x.com/{i}")).collect();
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        // The restore reused window 7: it is the person's, even with a browser copy beside it.
        let rec = record(vec![restored(7, &urls, true)], &[7]);
        assert!(duplicates_to_close(&rec, &[live(7, &refs), live(9, &refs)], 2000).is_empty());
    }

    // neo-local
    #[test]
    fn windows_the_restore_made_are_not_taken_for_the_browsers_copy() {
        let urls: Vec<String> = (0..10).map(|i| format!("https://x.com/{i}")).collect();
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        // The profile had two identical windows; the restore made both. Neither is a duplicate of
        // the other: `known` was read before either existed.
        let rec = record(
            vec![restored(5, &urls, false), restored(6, &urls, false)],
            &[1],
        );
        assert!(duplicates_to_close(&rec, &[live(5, &refs), live(6, &refs)], 2000).is_empty());
    }

    // neo-local
    #[tokio::test]
    async fn the_guard_reads_the_known_windows_before_it_makes_any() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let keeper = keeper(dir.path(), TabKeeperMode::On).await?;
        let cdp = mock();
        cdp.set_reply(
            "Browser.getTabs",
            serde_json::json!({"tabs":[{"tabId":1,"url":"https://old.com/","windowId":1,"index":0,
                "isActive":true,"browserContextId":"ctx","browserProfileId":"Default"}]}),
        );
        cdp.set_reply(
            "Browser.getWindows",
            serde_json::json!({"windows":[{"windowId":1,"windowType":"normal"}]}),
        );
        let session = cdp.session();
        restore_windows(
            &keeper,
            &session,
            "Default",
            "ctx",
            &[one_tab_window()],
            None,
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let methods = cdp.methods();
        let first_read = methods.iter().position(|m| m == "Browser.getWindows");
        let first_create = methods.iter().position(|m| m == "Browser.createWindow");
        assert!(
            first_read < first_create,
            "windows were read before the first createWindow"
        );
        let records = keeper.restores_for_test();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].known_window_ids, BTreeSet::from([1]));
        Ok(())
    }
}
