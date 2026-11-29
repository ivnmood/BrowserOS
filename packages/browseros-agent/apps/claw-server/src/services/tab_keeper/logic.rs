// neo-local
//! Pure tab keeper decisions, ported from the extension's `lib/logic.js`. No I/O.

use super::snapshot::{ProfileSnapshot, WinSnap};
use std::collections::HashMap;

pub const IGNORED_PREFIXES: [&str; 5] = [
    "chrome://",
    "chrome-untrusted://",
    "about:",
    "edge://",
    "devtools://",
];

/// A previous window is present when at least this share of its countable URLs is live.
pub const PRESENT_THRESHOLD: f64 = 0.6;
/// A new window that overlaps a restored one by this share is the browser's own restore.
pub const DUPLICATE_THRESHOLD: f64 = 0.8;
pub const SHRINK_MIN_TABS: usize = 5;
pub const PUSH_HISTORY_INTERVAL_MS: i64 = 30 * 60 * 1000;
pub const HISTORY_MAX: usize = 20;
pub const AGENT_IDLE_MS: i64 = 15 * 60 * 1000;
pub const STRAY_BLANK_MS: i64 = 90 * 1000;

/// Agent client names that start a group title (`claude/wi-elections`).
pub const AGENT_CLIENTS: [&str; 6] = ["claude", "codex", "cursor", "opencode", "gemini", "agent"];

/// The real URL of a tab, or `None` for URLs that do not count (browser pages, extensions, empty).
#[must_use]
pub fn norm_url(url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    if IGNORED_PREFIXES.iter().any(|p| url.starts_with(p)) || url.starts_with("chrome-extension://")
    {
        return None;
    }
    Some(url.to_string())
}

/// Unwraps a page the old Tab Keeper extension parked (`chrome-extension://<id>/parked.html?u=..`).
/// Any other URL comes back unchanged.
#[must_use]
pub fn unwrap_parked(url: &str) -> String {
    if !url.starts_with("chrome-extension://") || !url.contains("/parked.html") {
        return url.to_string();
    }
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .query_pairs()
                .find(|(key, _)| key == "u")
                .map(|(_, value)| value.into_owned())
        })
        .filter(|real| !real.is_empty())
        .unwrap_or_else(|| url.to_string())
}

/// The countable URLs of `urls`.
#[must_use]
pub fn countable<'a>(urls: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    urls.into_iter().filter_map(norm_url).collect()
}

/// The share of `a`'s URLs found in `b`, counting duplicates as a multiset.
#[must_use]
pub fn overlap(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() {
        return 1.0;
    }
    let mut bag: HashMap<&str, usize> = HashMap::new();
    for url in b {
        *bag.entry(url.as_str()).or_insert(0) += 1;
    }
    let mut hit = 0usize;
    for url in a {
        if let Some(n) = bag.get_mut(url.as_str())
            && *n > 0
        {
            hit += 1;
            *n -= 1;
        }
    }
    hit as f64 / a.len() as f64
}

#[must_use]
pub fn is_present(prev_window_urls: &[String], live_urls: &[String]) -> bool {
    overlap(prev_window_urls, live_urls) >= PRESENT_THRESHOLD
}

/// The windows of `prev` that are missing now. `live_urls` must be normalized. Each window is
/// matched against the live URLs left after earlier windows matched, so two identical windows need
/// two live copies.
#[must_use]
pub fn find_missing_windows<'a>(
    prev: Option<&'a ProfileSnapshot>,
    live_urls: &[String],
) -> Vec<&'a WinSnap> {
    let Some(prev) = prev else {
        return Vec::new();
    };
    let mut missing = Vec::new();
    let mut pool: Vec<String> = live_urls.to_vec();
    for window in &prev.windows {
        let urls = countable(window.tabs.iter().map(|t| t.url.as_str()));
        if urls.is_empty() {
            continue;
        }
        if is_present(&urls, &pool) {
            for url in &urls {
                if let Some(i) = pool.iter().position(|u| u == url) {
                    pool.remove(i);
                }
            }
        } else {
            missing.push(window);
        }
    }
    missing
}

#[must_use]
pub fn tab_count(snap: Option<&ProfileSnapshot>) -> usize {
    snap.map_or(0, |s| s.windows.iter().map(|w| w.tabs.len()).sum())
}

/// Every tab URL, windows in order, used to tell whether two snapshots differ.
#[must_use]
pub fn url_key(snap: Option<&ProfileSnapshot>) -> String {
    snap.map_or_else(String::new, |s| {
        s.windows
            .iter()
            .map(|w| {
                w.tabs
                    .iter()
                    .map(|t| t.url.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect::<Vec<_>>()
            .join("\n--\n")
    })
}

/// Whether `next` shrinks `current` enough to keep a copy of `current` first.
#[must_use]
pub fn is_shrink(current: Option<&ProfileSnapshot>, next: Option<&ProfileSnapshot>) -> bool {
    let c = tab_count(current);
    c >= SHRINK_MIN_TABS && (tab_count(next) as f64) < c as f64 * 0.5
}

/// Whether to push `current` into history before writing `next`: always on a shrink, otherwise at
/// most once every 30 minutes and only when the URLs differ from the newest history entry.
#[must_use]
pub fn should_push_history(
    current: Option<&ProfileSnapshot>,
    next: Option<&ProfileSnapshot>,
    newest_history: Option<&ProfileSnapshot>,
    last_push_ms: i64,
    now_ms: i64,
) -> bool {
    if tab_count(current) == 0 {
        return false;
    }
    if is_shrink(current, next) {
        return true;
    }
    if now_ms - last_push_ms < PUSH_HISTORY_INTERVAL_MS {
        return false;
    }
    url_key(current) != url_key(newest_history)
}

/// Agents name their groups `<client>/<task>`, for example `claude/wi-elections`.
#[must_use]
pub fn is_agent_group_title(title: Option<&str>) -> bool {
    let Some(title) = title else {
        return false;
    };
    let Some((client, task)) = title.split_once('/') else {
        return false;
    };
    let client_ok = !client.is_empty()
        && client
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    client_ok
        && task.chars().next().is_some_and(|c| !c.is_whitespace())
        && AGENT_CLIENTS.contains(&client.to_ascii_lowercase().as_str())
}

/// What `is_stray_blank` needs to know about a tab.
#[derive(Debug, Clone, Default)]
pub struct BlankTab {
    pub url: String,
    pub pending_url: Option<String>,
    pub active: bool,
    pub pinned: bool,
    pub audible: bool,
    pub discarded: bool,
    /// `None` when the tab is in no group.
    // neo-local: group ids are opaque strings in the browser's API.
    pub group_id: Option<String>,
}

/// A tab left at `about:blank` by a failed open, closed after it stayed blank for `grace_ms`.
/// Only agent groups and ungrouped tabs count: the user's own new tabs are `chrome://newtab`.
#[must_use]
pub fn is_stray_blank(
    tab: &BlankTab,
    group_title: Option<&str>,
    blank_since_ms: i64,
    now_ms: i64,
    grace_ms: i64,
) -> bool {
    if tab.url != "about:blank" || tab.pending_url.as_deref().is_some_and(|u| !u.is_empty()) {
        return false;
    }
    if tab.active || tab.pinned || tab.audible || tab.discarded {
        return false;
    }
    if tab.group_id.as_deref().is_some_and(|g| !g.is_empty()) && !is_agent_group_title(group_title)
    {
        return false;
    }
    blank_since_ms > 0 && now_ms - blank_since_ms >= grace_ms
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::{TabSnap, WinSnap};
    use super::*;

    fn win(urls: &[String]) -> WinSnap {
        WinSnap {
            window_id: 0,
            focused: false,
            tabs: urls
                .iter()
                .map(|url| TabSnap {
                    url: url.clone(),
                    title: String::new(),
                    pinned: false,
                    group_key: None,
                })
                .collect(),
            groups: Vec::new(),
        }
    }

    fn snap(wins: &[Vec<String>]) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_key: "Default".into(),
            profile_name: "Default".into(),
            taken_at_ms: 0,
            live_context_id: None,
            windows: wins.iter().map(|w| win(w)).collect(),
        }
    }

    fn n(k: usize, base: &str) -> Vec<String> {
        (0..k).map(|i| format!("{base}{i}")).collect()
    }

    fn x(k: usize) -> Vec<String> {
        n(k, "https://x.com/")
    }

    fn y(k: usize) -> Vec<String> {
        n(k, "https://y.com/")
    }

    #[test]
    fn norm_url_drops_browser_pages() {
        assert_eq!(norm_url("chrome://newtab/"), None);
        assert_eq!(norm_url("about:blank"), None);
        assert_eq!(norm_url("chrome-extension://other/x.html"), None);
        assert_eq!(norm_url("https://a.com/"), Some("https://a.com/".into()));
        assert_eq!(norm_url(""), None);
    }

    #[test]
    fn unwrap_parked_returns_the_real_url() {
        let parked = "chrome-extension://abc/parked.html?u=https%3A%2F%2Fa.com%2F%3Fq%3D1&t=A";
        assert_eq!(unwrap_parked(parked), "https://a.com/?q=1");
        assert_eq!(unwrap_parked("https://a.com/"), "https://a.com/");
        let no_target = "chrome-extension://abc/parked.html?t=A";
        assert_eq!(unwrap_parked(no_target), no_target);
    }

    #[test]
    fn overlap_counts_duplicates_as_a_multiset() {
        let a = |s: &str| s.to_string();
        assert_eq!(overlap(&[a("a"), a("a")], &[a("a")]), 0.5);
        assert_eq!(overlap(&[a("a"), a("a")], &[a("a"), a("a")]), 1.0);
        assert_eq!(overlap(&[], &[a("a")]), 1.0);
    }

    #[test]
    fn is_present_threshold_is_60_percent() {
        let prev = n(100, "https://x.com/");
        assert!(!is_present(&prev, &prev[..59]));
        assert!(is_present(&prev, &prev[..60]));
    }

    #[test]
    fn missing_windows_after_a_crash_that_leaves_nothing() {
        let prev = snap(&[x(30), y(100)]);
        assert_eq!(find_missing_windows(Some(&prev), &[]).len(), 2);
    }

    #[test]
    fn missing_windows_none_after_a_normal_restore() {
        let prev = snap(&[x(30), y(100)]);
        let live: Vec<String> = x(30).into_iter().chain(y(100)).collect();
        assert!(find_missing_windows(Some(&prev), &live).is_empty());
    }

    #[test]
    fn two_identical_windows_need_two_live_copies() {
        let prev = snap(&[x(5), x(5)]);
        assert_eq!(find_missing_windows(Some(&prev), &x(5)).len(), 1);
    }

    #[test]
    fn windows_without_web_tabs_are_ignored() {
        let prev = snap(&[vec!["chrome://newtab/".to_string()]]);
        assert!(find_missing_windows(Some(&prev), &[]).is_empty());
        assert!(find_missing_windows(None, &[]).is_empty());
    }

    #[test]
    fn shrink_is_five_or_more_tabs_dropping_below_half() {
        assert!(is_shrink(Some(&snap(&[x(10)])), Some(&snap(&[x(4)]))));
        assert!(!is_shrink(Some(&snap(&[x(10)])), Some(&snap(&[x(5)]))));
        assert!(!is_shrink(Some(&snap(&[x(4)])), Some(&snap(&[x(1)]))));
    }

    #[test]
    fn push_history_on_shrink_or_every_30_min_when_urls_differ() {
        let now = 100 * 60 * 1000;
        let min = 60 * 1000;
        let cur = snap(&[x(10)]);
        let same = snap(&[x(10)]);
        let other = snap(&[n(10, "https://z.com/")]);
        assert!(should_push_history(
            Some(&cur),
            Some(&snap(&[x(2)])),
            None,
            now - 1000,
            now
        ));
        assert!(!should_push_history(
            Some(&cur),
            Some(&other),
            None,
            now - 29 * min,
            now
        ));
        assert!(should_push_history(
            Some(&cur),
            Some(&other),
            Some(&other),
            now - 31 * min,
            now
        ));
        assert!(!should_push_history(
            Some(&cur),
            Some(&other),
            Some(&same),
            now - 31 * min,
            now
        ));
        assert!(!should_push_history(None, Some(&other), None, 0, now));
    }

    #[test]
    fn duplicate_guard_threshold_is_80_percent() {
        assert!(overlap(&x(10), &x(8)) >= DUPLICATE_THRESHOLD);
        assert!(overlap(&x(10), &x(7)) < DUPLICATE_THRESHOLD);
    }

    #[test]
    fn agent_group_titles() {
        assert!(is_agent_group_title(Some("claude/wi-elections")));
        assert!(is_agent_group_title(Some("Codex/fix-ci")));
        assert!(!is_agent_group_title(Some("Tools")));
        assert!(!is_agent_group_title(Some("AI/usage")));
        assert!(!is_agent_group_title(Some("claude/")));
        assert!(!is_agent_group_title(None));
    }

    #[test]
    fn stray_blank_tab_is_closed_only_after_the_grace_time() {
        let now = 10 * STRAY_BLANK_MS;
        let tab = BlankTab {
            url: "about:blank".into(),
            group_id: Some("251EA38E3DADA90817518181D96716BE".into()),
            ..BlankTab::default()
        };
        let old = now - STRAY_BLANK_MS;
        let check = |tab: &BlankTab, title: Option<&str>, since: i64| {
            is_stray_blank(tab, title, since, now, STRAY_BLANK_MS)
        };
        assert!(check(&tab, Some("claude/x"), old));
        let ungrouped = BlankTab {
            group_id: None,
            ..tab.clone()
        };
        assert!(check(&ungrouped, None, old));
        assert!(!check(&tab, Some("claude/x"), now - 1000));
        assert!(!check(&tab, Some("claude/x"), 0));
        assert!(!check(&tab, Some("Tools"), old));
        let with = |f: fn(&mut BlankTab)| {
            let mut t = tab.clone();
            f(&mut t);
            t
        };
        assert!(!check(
            &with(|t| t.pending_url = Some("https://x.org/".into())),
            Some("claude/x"),
            old
        ));
        assert!(!check(
            &with(|t| t.url = "chrome://newtab/".into()),
            Some("claude/x"),
            old
        ));
        assert!(!check(&with(|t| t.active = true), Some("claude/x"), old));
        assert!(!check(&with(|t| t.pinned = true), Some("claude/x"), old));
        assert!(!check(&with(|t| t.discarded = true), Some("claude/x"), old));
    }
}
