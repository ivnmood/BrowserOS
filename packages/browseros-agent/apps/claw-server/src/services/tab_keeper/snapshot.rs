// neo-local
//! What the browser has open right now, grouped by browser profile.

use browseros_core::{BrowserSession, CoreError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The saved state of one browser profile. The old extension wrote `ts` and `groupKey`; the
/// aliases let its data load unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProfileSnapshot {
    /// The profile's directory (for example `Default` or `Profile 1`), the one key that stays the
    /// same across browser starts. Never `browserProfileId` or the browser context id: both are
    /// random and change on every browser start.
    #[serde(default)]
    pub profile_key: String,
    #[serde(default)]
    pub profile_name: String,
    #[serde(default, alias = "ts")]
    pub taken_at_ms: i64,
    /// The profile's browser context while the browser runs. Set by `collect`, never stored.
    #[serde(skip)]
    pub live_context_id: Option<String>,
    #[serde(default)]
    pub windows: Vec<WinSnap>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WinSnap {
    // neo-local: the browser's window id while the browser runs. Set by `build`, never stored.
    #[serde(skip)]
    pub window_id: i64,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub tabs: Vec<TabSnap>,
    #[serde(default)]
    pub groups: Vec<GroupSnap>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TabSnap {
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, alias = "groupKey")]
    pub group_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct GroupSnap {
    pub key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub collapsed: bool,
}

/// Reads tabs, windows, groups and profiles from the browser and groups them by profile.
/// Normal windows only. Tabs with ignored URLs stay in the snapshot.
pub async fn collect(session: &BrowserSession) -> Result<Vec<ProfileSnapshot>, CoreError> {
    let tabs = session.cdp("Browser.getTabs", json!({}), None).await?;
    let windows = session.cdp("Browser.getWindows", json!({}), None).await?;
    // Groups and profile names are extras: a browser that cannot list them still snapshots.
    let groups = session
        .cdp("Browser.getTabGroups", json!({}), None)
        .await
        .unwrap_or(Value::Null);
    let profiles = session
        .cdp("Browser.getProfiles", json!({}), None)
        .await
        .unwrap_or(Value::Null);
    Ok(build(
        &tabs,
        &windows,
        &groups,
        &profiles,
        crate::clock::now_epoch_ms(),
    ))
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// One entry of `Browser.getProfiles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    /// `browserProfileId`: random, new on every browser start.
    pub id: String,
    /// The profile's directory: the stable key.
    pub dir: String,
    pub name: String,
    pub context: Option<String>,
}

/// The profiles `Browser.getProfiles` lists. An entry with no `directory` (an older browser)
/// is keyed by its `browserProfileId`.
#[must_use]
pub fn profile_infos(profiles: &Value) -> Vec<ProfileInfo> {
    profiles["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let id = text(&p["browserProfileId"])?;
            let dir = text(&p["directory"]).unwrap_or_else(|| id.clone());
            let name = text(&p["name"]).unwrap_or_else(|| dir.clone());
            Some(ProfileInfo {
                id,
                dir,
                name,
                context: text(&p["browserContextId"]),
            })
        })
        .collect()
}

/// A random browser id: 32 hex digits. A directory name never looks like this.
fn is_random_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The profile key (directory) of a tab or window, from its `browserProfileId` and its
/// `browserContextId`. The profile list resolves the id; when it cannot, the context id is the
/// directory unless it is a random id. The id itself is the last resort.
#[must_use]
pub fn directory_of(
    infos: &[ProfileInfo],
    profile_id: Option<String>,
    context_id: Option<String>,
) -> Option<String> {
    if let Some(id) = &profile_id
        && let Some(info) = infos.iter().find(|i| &i.id == id)
    {
        return Some(info.dir.clone());
    }
    context_id.filter(|c| !is_random_id(c)).or(profile_id)
}

/// `directory_of` for a tab, falling back to the window it is in.
fn directory_of_tab(infos: &[ProfileInfo], tab: &Value, window: &Value) -> Option<String> {
    directory_of(
        infos,
        text(&tab["browserProfileId"]).or_else(|| text(&window["browserProfileId"])),
        text(&tab["browserContextId"]).or_else(|| text(&window["browserContextId"])),
    )
}

/// Builds the per-profile snapshots from the raw replies of `Browser.getTabs`,
/// `Browser.getWindows`, `Browser.getTabGroups` and `Browser.getProfiles`.
#[must_use]
pub fn build(
    tabs: &Value,
    windows: &Value,
    groups: &Value,
    profiles: &Value,
    now_ms: i64,
) -> Vec<ProfileSnapshot> {
    let empty = Vec::new();
    let tab_list = tabs["tabs"].as_array().unwrap_or(&empty);
    let window_list = windows["windows"].as_array().unwrap_or(&empty);
    let group_list = groups["groups"].as_array().unwrap_or(&empty);

    let infos = profile_infos(profiles);
    let names: BTreeMap<String, String> = infos
        .iter()
        .map(|i| (i.dir.clone(), i.name.clone()))
        .collect();

    // Normal windows only, by window id.
    let normal: BTreeMap<i64, &Value> = window_list
        .iter()
        .filter(|w| w["windowType"].as_str().is_none_or(|t| t == "normal"))
        .filter_map(|w| Some((w["windowId"].as_i64()?, w)))
        .collect();

    // (profile, window) -> tabs in index order.
    let mut by_window: BTreeMap<(String, i64), Vec<&Value>> = BTreeMap::new();
    let mut contexts: BTreeMap<String, String> = BTreeMap::new();
    for tab in tab_list {
        let Some(window_id) = tab["windowId"].as_i64() else {
            continue;
        };
        let Some(window) = normal.get(&window_id) else {
            continue;
        };
        let Some(profile) = directory_of_tab(&infos, tab, window) else {
            continue;
        };
        if let Some(context) = text(&tab["liveBrowserContextId"])
            .or_else(|| text(&tab["browserContextId"]))
            .or_else(|| text(&window["liveBrowserContextId"]))
            .or_else(|| text(&window["browserContextId"]))
        {
            contexts.entry(profile.clone()).or_insert(context);
        }
        by_window.entry((profile, window_id)).or_default().push(tab);
    }

    let mut out: BTreeMap<String, ProfileSnapshot> = BTreeMap::new();
    for ((profile, window_id), mut window_tabs) in by_window {
        window_tabs.sort_by_key(|t| t["index"].as_i64().unwrap_or(i64::MAX));
        let mut win = WinSnap {
            window_id,
            focused: normal[&window_id]["isActive"].as_bool().unwrap_or(false),
            ..WinSnap::default()
        };
        for tab in &window_tabs {
            win.tabs.push(TabSnap {
                // neo-local: a page the old extension parked is its real page.
                url: super::logic::unwrap_parked(tab["url"].as_str().unwrap_or_default()),
                title: tab["title"].as_str().unwrap_or_default().to_string(),
                pinned: tab["isPinned"].as_bool().unwrap_or(false),
                // neo-local: group ids are 32-hex strings; a tab in no group has none.
                group_key: text(&tab["groupId"]),
            });
        }
        win.groups = group_list
            .iter()
            .filter(|g| g["windowId"].as_i64() == Some(window_id))
            .filter_map(|g| {
                Some(GroupSnap {
                    key: text(&g["groupId"])?,
                    title: g["title"].as_str().unwrap_or_default().to_string(),
                    color: g["color"].as_str().unwrap_or("grey").to_string(),
                    collapsed: g["collapsed"].as_bool().unwrap_or(false),
                })
            })
            .collect();
        out.entry(profile.clone())
            .or_insert_with(|| ProfileSnapshot {
                profile_key: profile.clone(),
                profile_name: names
                    .get(&profile)
                    .cloned()
                    .unwrap_or_else(|| profile.clone()),
                taken_at_ms: now_ms,
                live_context_id: contexts.get(&profile).cloned(),
                windows: Vec::new(),
            })
            .windows
            .push(win);
    }
    out.into_values().collect()
}

/// One tab of a normal window, as the browser lists it right now.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveTab {
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub active: bool,
    pub pinned: bool,
    // neo-local: an opaque string id, as the browser names groups.
    pub group_id: Option<String>,
}

/// A normal window with its tabs in order.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveWindow {
    pub window_id: i64,
    pub profile_key: String,
    pub profile_name: String,
    pub context_id: Option<String>,
    pub focused: bool,
    pub tabs: Vec<LiveTab>,
}

/// Reads the normal windows and their tabs.
pub async fn live_windows(session: &BrowserSession) -> Result<Vec<LiveWindow>, CoreError> {
    let tabs = session.cdp("Browser.getTabs", json!({}), None).await?;
    let windows = session.cdp("Browser.getWindows", json!({}), None).await?;
    let profiles = session
        .cdp("Browser.getProfiles", json!({}), None)
        .await
        .unwrap_or(Value::Null);
    Ok(build_live(&tabs, &windows, &profiles))
}

/// The browser context of each profile: the live one from its tabs when it has windows, else the
/// one `Browser.getProfiles` lists.
#[must_use]
pub fn profile_contexts(live: &[LiveWindow], profiles: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for info in profile_infos(profiles) {
        if let Some(context) = info.context {
            out.insert(info.dir, context);
        }
    }
    for window in live {
        if let Some(context) = &window.context_id {
            out.insert(window.profile_key.clone(), context.clone());
        }
    }
    out
}

/// Reads `profile_contexts` from the browser.
pub async fn read_profile_contexts(
    session: &BrowserSession,
) -> Result<BTreeMap<String, String>, CoreError> {
    let live = live_windows(session).await?;
    let profiles = session
        .cdp("Browser.getProfiles", json!({}), None)
        .await
        .unwrap_or(Value::Null);
    Ok(profile_contexts(&live, &profiles))
}

#[must_use]
pub fn build_live(tabs: &Value, windows: &Value, profiles: &Value) -> Vec<LiveWindow> {
    let empty = Vec::new();
    let tab_list = tabs["tabs"].as_array().unwrap_or(&empty);
    let window_list = windows["windows"].as_array().unwrap_or(&empty);
    let infos = profile_infos(profiles);
    let names: BTreeMap<String, String> = infos
        .iter()
        .map(|i| (i.dir.clone(), i.name.clone()))
        .collect();
    let mut out: Vec<LiveWindow> = Vec::new();
    for window in window_list {
        if window["windowType"].as_str().is_some_and(|t| t != "normal") {
            continue;
        }
        let Some(window_id) = window["windowId"].as_i64() else {
            continue;
        };
        let mut window_tabs: Vec<&Value> = tab_list
            .iter()
            .filter(|t| t["windowId"].as_i64() == Some(window_id))
            .collect();
        if window_tabs.is_empty() {
            continue;
        }
        window_tabs.sort_by_key(|t| t["index"].as_i64().unwrap_or(i64::MAX));
        let Some(profile) = directory_of_tab(&infos, window_tabs[0], window) else {
            continue;
        };
        let context_id = text(&window_tabs[0]["liveBrowserContextId"])
            .or_else(|| text(&window_tabs[0]["browserContextId"]))
            .or_else(|| text(&window["liveBrowserContextId"]))
            .or_else(|| text(&window["browserContextId"]));
        out.push(LiveWindow {
            window_id,
            profile_name: names
                .get(&profile)
                .cloned()
                .unwrap_or_else(|| profile.clone()),
            profile_key: profile,
            context_id,
            focused: window["isActive"].as_bool().unwrap_or(false),
            tabs: window_tabs
                .iter()
                .filter_map(|t| {
                    Some(LiveTab {
                        tab_id: t["tabId"].as_i64()?,
                        window_id,
                        // neo-local
                        url: super::logic::unwrap_parked(t["url"].as_str().unwrap_or_default()),
                        active: t["isActive"].as_bool().unwrap_or(false),
                        pinned: t["isPinned"].as_bool().unwrap_or(false),
                        group_id: text(&t["groupId"]),
                    })
                })
                .collect(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_one_snapshot_per_profile_from_the_raw_replies() {
        let tabs = json!({"tabs":[
            {"tabId":1,"url":"https://b.com/","title":"B","isActive":false,"isPinned":false,
             "windowId":10,"index":1,"browserContextId":"c1","browserProfileId":"667376500F94C1A2B3D4E5F600112233","groupId":"251EA38E3DADA90817518181D96716BE"},
            {"tabId":2,"url":"https://a.com/","title":"A","isActive":true,"isPinned":true,
             "windowId":10,"index":0,"browserContextId":"c1","liveBrowserContextId":"live1",
             "browserProfileId":"667376500F94C1A2B3D4E5F600112233"},
            {"tabId":3,"url":"chrome://newtab/","title":"","isActive":true,"isPinned":false,
             "windowId":20,"index":0,"browserContextId":"c2","browserProfileId":"4B5370980A1B2C3D4E5F607182930A1B"},
            {"tabId":4,"url":"https://popup.com/","isActive":true,"isPinned":false,
             "windowId":30,"index":0,"browserContextId":"c1","browserProfileId":"667376500F94C1A2B3D4E5F600112233"}
        ]});
        let windows = json!({"windows":[
            {"windowId":10,"windowType":"normal","isActive":true},
            {"windowId":20,"windowType":"normal","isActive":false},
            {"windowId":30,"windowType":"popup","isActive":false}
        ]});
        let groups = json!({"groups":[
            {"groupId":"251EA38E3DADA90817518181D96716BE","windowId":10,"title":"claude/x","color":"blue","collapsed":true,"tabIds":[1]},
            {"groupId":"B6C0FFEE00000000000000000000AAAA","windowId":20,"title":"other","color":"red","collapsed":false,"tabIds":[]}
        ]});
        let profiles = json!({"profiles":[
            {"browserProfileId":"667376500F94C1A2B3D4E5F600112233","name":"Work","directory":"Default"},
            {"browserProfileId":"4B5370980A1B2C3D4E5F607182930A1B","name":"Personal","directory":"Profile 1"}
        ]});
        let snaps = build(&tabs, &windows, &groups, &profiles, 99);
        assert_eq!(snaps.len(), 2);
        let work = &snaps[0];
        assert_eq!(work.profile_key, "Default");
        assert_eq!(work.profile_name, "Work");
        assert_eq!(work.taken_at_ms, 99);
        assert_eq!(work.windows.len(), 1, "popup window is skipped");
        let win = &work.windows[0];
        assert!(win.focused);
        assert_eq!(win.tabs[0].url, "https://a.com/");
        assert!(win.tabs[0].pinned);
        assert_eq!(win.tabs[0].group_key, None);
        assert_eq!(
            win.tabs[1].group_key.as_deref(),
            Some("251EA38E3DADA90817518181D96716BE")
        );
        assert_eq!(win.groups.len(), 1);
        assert_eq!(win.groups[0].title, "claude/x");
        assert!(win.groups[0].collapsed);
        assert_eq!(snaps[1].profile_name, "Personal");
        assert_eq!(snaps[1].windows[0].tabs[0].url, "chrome://newtab/");
    }

    // neo-local
    #[test]
    fn a_window_with_groups_in_the_live_browser_shape_records_groups_and_group_keys() {
        // As the browser answers: group ids are 32-hex strings, tab ids are integers.
        let g = "251EA38E3DADA90817518181D96716BE";
        let tabs = json!({"tabs":[
            {"tabId":1672709137,"url":"https://a.com/","title":"A","isActive":true,"isPinned":false,
             "windowId":7,"index":0,"browserContextId":"c1","browserProfileId":"Default"},
            {"tabId":1672709138,"url":"https://b.com/","title":"B","isActive":false,"isPinned":false,
             "windowId":7,"index":1,"browserContextId":"c1","browserProfileId":"Default","groupId":g},
            {"tabId":1672709139,"url":"https://c.com/","title":"C","isActive":false,"isPinned":false,
             "windowId":7,"index":2,"browserContextId":"c1","browserProfileId":"Default","groupId":g}]});
        let windows = json!({"windows":[{"windowId":7,"windowType":"normal","isActive":true}]});
        let groups = json!({"groups":[{"groupId":g,"windowId":7,"title":"claude/x","color":"blue",
            "collapsed":false,"tabIds":[1672709138,1672709139]}]});
        let snaps = build(&tabs, &windows, &groups, &Value::Null, 1);
        let win = &snaps[0].windows[0];
        assert_eq!(win.groups.len(), 1);
        assert_eq!(win.groups[0].key, g);
        assert_eq!(win.groups[0].title, "claude/x");
        assert_eq!(win.tabs[0].group_key, None);
        assert_eq!(win.tabs[1].group_key.as_deref(), Some(g));
        assert_eq!(win.tabs[2].group_key.as_deref(), Some(g));
        // The stored form keeps the string key, and a stored snapshot restores into the group.
        let json = serde_json::to_string(&snaps[0]).expect("serialize");
        let back: ProfileSnapshot = serde_json::from_str(&json).expect("parse");
        assert_eq!(back.windows[0].tabs[1].group_key.as_deref(), Some(g));
    }

    // neo-local
    #[test]
    fn parked_pages_of_the_old_extension_are_their_real_pages() {
        let parked = "chrome-extension://poblmancknpdekkocnompjnnplinkkij/parked.html?u=https%3A%2F%2Fa.com%2F%3Fq%3D1&t=A";
        let tabs = json!({"tabs":[{"tabId":1,"url":parked,"windowId":1,"index":0,
            "isActive":true,"browserProfileId":"Default"}]});
        let windows = json!({"windows":[{"windowId":1,"windowType":"normal"}]});
        let snaps = build(&tabs, &windows, &Value::Null, &Value::Null, 1);
        assert_eq!(snaps[0].windows[0].tabs[0].url, "https://a.com/?q=1");
        let live = build_live(&tabs, &windows, &Value::Null);
        assert_eq!(live[0].tabs[0].url, "https://a.com/?q=1");
    }

    #[test]
    fn missing_profile_name_falls_back_to_the_key_and_empty_replies_are_empty() {
        let tabs = json!({"tabs":[{"tabId":1,"url":"https://a.com/","windowId":1,"index":0,
            "browserProfileId":"Default"}]});
        let windows = json!({"windows":[{"windowId":1,"windowType":"normal"}]});
        let snaps = build(&tabs, &windows, &Value::Null, &Value::Null, 1);
        assert_eq!(snaps[0].profile_name, "Default");
        assert!(build(&Value::Null, &Value::Null, &Value::Null, &Value::Null, 1).is_empty());
    }

    #[test]
    fn live_windows_keep_ids_context_and_tab_order() {
        let tabs = json!({"tabs":[
            {"tabId":2,"url":"https://b.com/","isActive":false,"isPinned":false,"windowId":10,"index":1,
             "browserContextId":"Default","browserProfileId":"Default"},
            {"tabId":1,"url":"https://a.com/","isActive":true,"isPinned":true,"windowId":10,"index":0,
             "browserContextId":"Default","liveBrowserContextId":"live1","browserProfileId":"Default","groupId":"251EA38E3DADA90817518181D96716BE"}]});
        let windows = json!({"windows":[{"windowId":10,"windowType":"normal","isActive":true},
            {"windowId":11,"windowType":"popup"}]});
        let live = build_live(&tabs, &windows, &Value::Null);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].context_id.as_deref(), Some("live1"));
        assert_eq!(live[0].tabs[0].tab_id, 1);
        assert_eq!(
            live[0].tabs[0].group_id.as_deref(),
            Some("251EA38E3DADA90817518181D96716BE")
        );
        assert_eq!(live[0].tabs[1].group_id, None);
        let profiles =
            json!({"profiles":[{"browserProfileId":"Profile 1","browserContextId":"c9"}]});
        let contexts = profile_contexts(&live, &profiles);
        assert_eq!(contexts["Default"], "live1");
        assert_eq!(contexts["Profile 1"], "c9");
    }

    #[test]
    fn extension_snapshots_load_through_the_aliases() -> Result<(), serde_json::Error> {
        let old = json!({"ts": 5, "windows":[{"focused":true,"tabs":[
            {"url":"https://a.com/","title":"A","pinned":false,"groupKey":"3"}],
            "groups":[{"key":"3","title":"g","color":"blue","collapsed":false}]}]});
        let snap: ProfileSnapshot = serde_json::from_value(old)?;
        assert_eq!(snap.taken_at_ms, 5);
        assert_eq!(snap.windows[0].tabs[0].group_key.as_deref(), Some("3"));
        Ok(())
    }

    // neo-local
    const WORK_NOW: &str = "667376500F94C1A2B3D4E5F600112233";
    const WORK_BEFORE: &str = "DB39F88B0A1B2C3D4E5F607182930A1B";

    fn work_tabs(profile_id: &str) -> (Value, Value, Value) {
        // The real shape: a random profile id, and the directory as the tab's context.
        (
            json!({"tabs":[{"tabId":1,"url":"https://a.com/","title":"A","isActive":true,
                "isPinned":false,"windowId":10,"index":0,"browserContextId":"Default",
                "liveBrowserContextId":"6205CE00000000000000000000000001",
                "browserProfileId":profile_id}]}),
            json!({"windows":[{"windowId":10,"windowType":"normal","isActive":true}]}),
            json!({"profiles":[{"browserProfileId":profile_id,"name":"Work","directory":"Default",
                "browserContextId":"6205CE00000000000000000000000001"}]}),
        )
    }

    #[test]
    fn the_profile_key_is_the_directory_whatever_the_random_id_is() {
        for id in [WORK_NOW, WORK_BEFORE] {
            let (tabs, windows, profiles) = work_tabs(id);
            let snaps = build(&tabs, &windows, &json!({}), &profiles, 1);
            assert_eq!(snaps[0].profile_key, "Default");
            assert_eq!(snaps[0].profile_name, "Work");
            assert_eq!(
                snaps[0].live_context_id.as_deref(),
                Some("6205CE00000000000000000000000001")
            );
            let live = build_live(&tabs, &windows, &profiles);
            assert_eq!(live[0].profile_key, "Default");
            assert_eq!(live[0].profile_name, "Work");
            assert_eq!(
                profile_contexts(&live, &profiles)
                    .get("Default")
                    .map(String::as_str),
                Some("6205CE00000000000000000000000001")
            );
        }
    }

    #[test]
    fn a_tab_whose_profile_id_is_unlisted_falls_back_to_its_context_directory() {
        let infos = profile_infos(&json!({"profiles":[]}));
        // The context is a directory: it names the profile.
        assert_eq!(
            directory_of(&infos, Some(WORK_NOW.into()), Some("Profile 1".into())).as_deref(),
            Some("Profile 1")
        );
        // The context is a random id too: the profile id is all there is.
        assert_eq!(
            directory_of(
                &infos,
                Some(WORK_NOW.into()),
                Some("6205CE00000000000000000000000001".into())
            )
            .as_deref(),
            Some(WORK_NOW)
        );
        assert_eq!(directory_of(&infos, None, None), None);
    }
}
