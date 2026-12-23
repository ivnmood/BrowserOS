//! Which tab an agent's next page should reuse, if any.
//!
//! `tabs action="open"` and `browser.open` are the default way an agent asks for a new
//! page. Without this module each call created a tab, so one research run left one tab
//! per page and a lost `session` handle left one group per connection. The policy here
//! answers the missing question — may this call continue in an existing tab? — from the
//! state the server already keeps:
//!
//! - the conversation's working tab (updated on creation and on every page action);
//! - tabs the conversation owns;
//! - tabs in the agent product's shared group, which is what a reconnect has left to
//!   continue from before the group machinery runs again;
//! - the live page inventory, so closed, pinned, active or loading tabs are never taken
//!   from under the person or another agent.
//!
//! Reuse is a lease, not a claim. Two parallel `browser.open` calls ask before either
//! navigates; the second sees the first's lease, picks another eligible tab or creates
//! one, which keeps `Promise.all(urls.map(...))` working exactly as before. The lease is
//! released after the navigation (or expires), and ownership is never changed by reuse: a
//! tab that belonged to an earlier session of the same product stays labelled the way
//! `tabs list` showed it.
//!
//! Explicit new-tab requests (`tabs action="new"`, `browser.pages.newPage`) keep their
//! meaning: a tab that stays open beside the current one. They still ask this module
//! whether the task already shows the exact URL. Handing back that page is the same tab
//! the caller asked for, with no navigation and no duplicate; `fresh: true` keeps the
//! old create-always behavior when a second tab at the same URL is genuinely wanted.

use crate::{
    AppState,
    api::mcp::{dispatch::ToolIdentity, naming::is_session_group_candidate},
    ids::ConvoId,
};
use browseros_core::{
    pages::{PageInfo, same_page_url},
    target::BrowserView,
};
use serde_json::json;
use std::collections::HashSet;

/// Returns a tab leased for this open call, or `None` when the call must create one.
///
/// `default_group` is the server's current group for the conversation; `required_group`
/// is an explicit `groupId` from the call. A required group narrows reuse to that group;
/// an omitted one lets the product's shared groups participate, which is how a new
/// session continues in a tab its predecessor opened.
pub(crate) async fn reusable_page(
    state: &AppState,
    identity: &ToolIdentity,
    view: &BrowserView,
    default_group: Option<&str>,
    required_group: Option<&str>,
    url: &str,
) -> Option<u32> {
    let mut pages = candidate_pages(
        state,
        identity,
        view,
        default_group,
        required_group,
        url,
        false,
    )
    .await?;
    let ownership = state.sessions.ownership();
    let working = ownership.working_page(&identity.ownership_key).await;

    // Best candidate first: the exact URL (no navigation at all), then the tab the
    // conversation used last, then the newest tab in the shared group.
    pages.sort_by_key(|page| {
        let exact = same_page_url(&page.url, url);
        let is_working = working
            .as_ref()
            .is_some_and(|page_id| *page_id == page.page_id);
        (!exact, !is_working, std::cmp::Reverse(page.page_id.0))
    });
    lease_first(state, &identity.ownership_key, pages).await
}

/// Returns a tab already showing exactly `url`, for an explicit new-tab request.
///
/// The caller asked for a tab at this URL, not for a duplicate of one the task already
/// has. Only the task's own pages and its claimed agent groups qualify, so a user's tab
/// at the same URL is never handed back. No navigation happens: the page already shows
/// what was asked for.
pub(crate) async fn exact_page_for_new_tab(
    state: &AppState,
    identity: &ToolIdentity,
    view: &BrowserView,
    default_group: Option<&str>,
    required_group: Option<&str>,
    url: &str,
) -> Option<u32> {
    let mut pages = candidate_pages(
        state,
        identity,
        view,
        default_group,
        required_group,
        url,
        true,
    )
    .await?;
    pages.sort_by_key(|page| std::cmp::Reverse(page.page_id.0));
    lease_first(state, &identity.ownership_key, pages).await
}

/// Tabs an open call may continue in, best-last ordering left to the caller.
///
/// `exact_only` is the difference between the two policies: reuse may navigate any
/// eligible tab, while an explicit new-tab request may only be satisfied by the URL the
/// caller named.
async fn candidate_pages(
    state: &AppState,
    identity: &ToolIdentity,
    view: &BrowserView,
    default_group: Option<&str>,
    required_group: Option<&str>,
    url: &str,
    exact_only: bool,
) -> Option<Vec<PageInfo>> {
    if !state.config.behavior.page_reuse {
        return None;
    }
    let listing = view.list_pages().await.ok()?;
    if listing.pages.is_empty() {
        return None;
    }
    // Popups are listed and operable, but `open`/`new` must not navigate or hand back a
    // popup as if it were a normal tab: only normal windows are placement targets. Without
    // a readable window inventory, stay on the safe create path.
    let normal_windows = view
        .list_windows()
        .await
        .ok()?
        .into_iter()
        .filter(|window| {
            window
                .window_type
                .to_string()
                .eq_ignore_ascii_case("normal")
        })
        .map(|window| window.window_id)
        .collect::<HashSet<_>>();
    let ownership = state.sessions.ownership();
    let own = ownership.owned_pages(&identity.ownership_key).await;
    let groups = candidate_groups(identity, view, default_group, required_group).await;
    let sessions = state.sessions.snapshot().await;
    let help_tabs: HashSet<i64> = state
        .help
        .open_requests()
        .await
        .into_iter()
        .filter_map(|(_, tab_id, _)| tab_id)
        .collect();

    let mut eligible: Vec<PageInfo> = Vec::new();
    for page in &listing.pages {
        if page
            .window_id
            .is_none_or(|window| !normal_windows.contains(&window.0))
        {
            continue;
        }
        if exact_only && !same_page_url(&page.url, url) {
            continue;
        }
        let in_own = own.contains(&page.page_id);
        let in_group = page
            .group_id
            .as_ref()
            .is_some_and(|group| groups.contains(group));
        if !in_own && !in_group {
            continue;
        }
        // An explicit group is a promise about where the page goes. A page in
        // another group must not satisfy it.
        if let Some(required) = required_group
            && page.group_id.as_deref() != Some(required)
        {
            continue;
        }
        if page.is_pinned || page.is_loading {
            continue;
        }
        // The person may be reading the tab. Returning the exact URL they already
        // show is harmless; navigating it is not.
        if page.is_active && !same_page_url(&page.url, url) {
            continue;
        }
        if help_tabs.contains(&page.tab_id.0) {
            continue;
        }
        if state.captcha.as_ref().is_some_and(|captcha| {
            captcha
                .reservations()
                .busy_message(page.page_id.0)
                .is_some()
        }) {
            continue;
        }
        if !in_own {
            match ownership.owner_of_page(&page.page_id).await {
                Some(owner) => {
                    // A shared group can hold another task's tab. Reuse it only while
                    // that task is not dispatching; a live, busy owner would lose its
                    // page.
                    let busy = match sessions.iter().find(|session| session.convo_id() == &owner) {
                        Some(session) => session.active_dispatch_count().await > 0,
                        None => false,
                    };
                    if busy {
                        continue;
                    }
                }
                None => {
                    // A server restart drops the in-memory owners while the browser
                    // keeps the group and its tabs. The durable group correlation is
                    // what still says this page is agent work; without it the page
                    // could be the person's own tab dragged into the group.
                    let agent_group = match page.group_id.as_deref() {
                        Some(group) => state.targets.group_is_claimed(group).await,
                        None => false,
                    };
                    if !agent_group {
                        continue;
                    }
                }
            }
        }
        eligible.push(page.clone());
    }
    Some(eligible)
}

/// Leases the first free page in `pages`, publishing it as the task's working tab.
async fn lease_first(state: &AppState, convo_id: &ConvoId, pages: Vec<PageInfo>) -> Option<u32> {
    let ownership = state.sessions.ownership();
    for page in pages {
        if ownership.try_begin_reuse(&page.page_id).await {
            ownership
                .set_working_page(convo_id.clone(), page.page_id.clone())
                .await;
            return Some(page.page_id.0);
        }
    }
    None
}

/// The groups an open call may continue in: the conversation's current group, the
/// product's shared groups (the reconnect path), and an explicitly requested group.
async fn candidate_groups(
    identity: &ToolIdentity,
    view: &BrowserView,
    default_group: Option<&str>,
    required_group: Option<&str>,
) -> HashSet<String> {
    if let Some(required) = required_group {
        return HashSet::from([required.to_string()]);
    }
    let mut groups = HashSet::new();
    if let Some(group) = default_group {
        groups.insert(group.to_string());
    }
    // The group machinery discovers and folds these on the next creation; reuse needs
    // them before that has run. A failed listing only loses the reconnect fallback.
    if let Ok(result) = view.cdp("Browser.getTabGroups", json!({}), None).await
        && let Some(open) = result.get("groups").and_then(serde_json::Value::as_array)
    {
        for group in open {
            let Some(id) = group.get("groupId").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let title = group
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if is_session_group_candidate(&identity.session, title) {
                groups.insert(id.to_string());
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::mcp::{
            dispatch::ToolCall,
            test_support::{ProfileConnection, tool_call_with_behavior},
        },
        config::{Behavior, ServerMode},
    };
    use browseros_core::{BrowserSession, BrowserSessionHooks, PageId};
    use serde_json::{Value, json};

    struct Fixture {
        call: ToolCall,
        native: std::sync::Arc<ProfileConnection>,
    }

    async fn fixture(behavior: Behavior) -> anyhow::Result<Fixture> {
        let native = ProfileConnection::new();
        let browser = BrowserSession::new(native.clone(), BrowserSessionHooks::default());
        browser.pages.list().await?;
        let mut call =
            tool_call_with_behavior("tabs", json!({}), ServerMode::Desktop, behavior).await?;
        call.browser_session = Some(browser.clone());
        call.view = Some(BrowserView::unbound(browser.clone(), None));
        Ok(Fixture { call, native })
    }

    fn identity(fixture: &Fixture) -> anyhow::Result<ToolIdentity> {
        fixture
            .call
            .identity
            .clone()
            .ok_or_else(|| anyhow::anyhow!("identity missing"))
    }

    fn set_tab(
        native: &ProfileConnection,
        tab_id: i64,
        field: &str,
        value: Value,
    ) -> anyhow::Result<()> {
        let mut tabs = native.tabs.lock().unwrap_or_else(|p| p.into_inner());
        let tab = tabs
            .iter_mut()
            .find(|tab| tab["tabId"] == tab_id)
            .ok_or_else(|| anyhow::anyhow!("synthetic tab {tab_id} exists"))?;
        tab[field] = value;
        Ok(())
    }

    async fn reuse(fixture: &Fixture, url: &str) -> anyhow::Result<Option<u32>> {
        let identity = identity(fixture)?;
        let view = fixture
            .call
            .view
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("view missing"))?;
        Ok(reusable_page(&fixture.call.state, &identity, view, None, None, url).await)
    }

    async fn exact(fixture: &Fixture, url: &str) -> anyhow::Result<Option<u32>> {
        let identity = identity(fixture)?;
        let view = fixture
            .call
            .view
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("view missing"))?;
        Ok(exact_page_for_new_tab(&fixture.call.state, &identity, view, None, None, url).await)
    }

    async fn claim(fixture: &Fixture, page: u32) -> anyhow::Result<()> {
        let identity = identity(fixture)?;
        fixture
            .call
            .state
            .sessions
            .ownership()
            .claim_page(identity.ownership_key.clone(), PageId(page))
            .await;
        Ok(())
    }

    async fn set_working(fixture: &Fixture, page: u32) -> anyhow::Result<()> {
        let identity = identity(fixture)?;
        fixture
            .call
            .state
            .sessions
            .ownership()
            .set_working_page(identity.ownership_key.clone(), PageId(page))
            .await;
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn an_exact_url_beats_the_working_tab_even_when_that_tab_is_active() -> anyhow::Result<()>
    {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        claim(&fixture, 1).await?;
        claim(&fixture, 2).await?;
        set_working(&fixture, 2).await?;
        // Every synthetic tab is active. Only the exact URL is safe to take from a
        // person reading that page; the working tab must not win over it.
        assert_eq!(
            reuse(&fixture, "https://synthetic.test/101").await?,
            Some(1)
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn the_working_tab_is_reused_and_leased_against_parallel_opens() -> anyhow::Result<()> {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        claim(&fixture, 3).await?;
        set_working(&fixture, 3).await?;
        set_tab(&fixture.native, 103, "isActive", json!(false))?;

        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            Some(3)
        );
        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            None,
            "a leased working tab must send a parallel open to a new tab"
        );

        let identity = identity(&fixture)?;
        fixture
            .call
            .state
            .sessions
            .ownership()
            .finish_reuse(&PageId(3))
            .await;
        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            Some(3),
            "the lease is released after the navigation"
        );
        assert_eq!(
            fixture
                .call
                .state
                .sessions
                .ownership()
                .working_page(&identity.ownership_key)
                .await,
            Some(PageId(3))
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn pinned_loading_and_active_tabs_are_never_navigated() -> anyhow::Result<()> {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        claim(&fixture, 1).await?;
        set_working(&fixture, 1).await?;

        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            None,
            "an active tab showing another url belongs to the person"
        );

        set_tab(&fixture.native, 101, "isActive", json!(false))?;
        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            Some(1)
        );
        let ownership = fixture.call.state.sessions.ownership();
        ownership.finish_reuse(&PageId(1)).await;

        set_tab(&fixture.native, 101, "isPinned", json!(true))?;
        assert_eq!(reuse(&fixture, "https://elsewhere.test/next").await?, None);
        set_tab(&fixture.native, 101, "isPinned", json!(false))?;

        set_tab(&fixture.native, 101, "isLoading", json!(true))?;
        assert_eq!(reuse(&fixture, "https://elsewhere.test/next").await?, None);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn reuse_is_off_when_the_deployment_says_so() -> anyhow::Result<()> {
        let mut behavior = Behavior::defaults(ServerMode::Desktop);
        behavior.page_reuse = false;
        let fixture = fixture(behavior).await?;
        claim(&fixture, 1).await?;
        set_working(&fixture, 1).await?;
        set_tab(&fixture.native, 101, "isActive", json!(false))?;
        assert_eq!(reuse(&fixture, "https://elsewhere.test/next").await?, None);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_reconnect_continues_only_in_a_claimed_product_group() -> anyhow::Result<()> {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        // No live owner survives a restart; the tab is agent work only because its
        // product group is still correlated with a task.
        set_tab(&fixture.native, 102, "isActive", json!(false))?;
        set_tab(&fixture.native, 102, "groupId", json!("G7"))?;
        fixture
            .native
            .groups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(json!({
                "groupId": "G7",
                "windowId": 2,
                "title": "codex/agile-alpaca",
                "tabIds": [102]
            }));

        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            None,
            "an unclaimed group could be the person's own tabs"
        );

        fixture
            .call
            .state
            .targets
            .remember_group(&fixture.call.session_id, "G7")
            .await?;
        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            Some(2)
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_new_tab_returns_the_task_page_that_already_shows_the_url() -> anyhow::Result<()> {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        claim(&fixture, 1).await?;
        claim(&fixture, 2).await?;
        assert_eq!(
            exact(&fixture, "https://synthetic.test/102").await?,
            Some(2)
        );
        fixture
            .call
            .state
            .sessions
            .ownership()
            .finish_reuse(&PageId(2))
            .await;
        assert_eq!(
            exact(&fixture, "https://synthetic.test/102/").await?,
            Some(2),
            "a trailing slash is not a different page"
        );
        assert_eq!(
            exact(&fixture, "https://synthetic.test/other").await?,
            None,
            "only the exact url satisfies an explicit new-tab request"
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn popup_pages_are_never_reused_by_open_or_new() -> anyhow::Result<()> {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        claim(&fixture, 1).await?;
        set_working(&fixture, 1).await?;
        set_tab(&fixture.native, 101, "isActive", json!(false))?;
        fixture
            .native
            .windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter_mut()
            .find(|window| window["windowId"] == 1)
            .ok_or_else(|| anyhow::anyhow!("fixture window missing"))?["windowType"] =
            json!("popup");

        assert_eq!(reuse(&fixture, "https://elsewhere.test/next").await?, None);
        assert_eq!(exact(&fixture, "https://synthetic.test/101").await?, None);

        // A normal-window page the task owns is still reusable.
        claim(&fixture, 2).await?;
        set_working(&fixture, 2).await?;
        set_tab(&fixture.native, 102, "isActive", json!(false))?;
        assert_eq!(
            reuse(&fixture, "https://elsewhere.test/next").await?,
            Some(2)
        );
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn a_new_tab_never_reuses_a_page_the_task_does_not_own() -> anyhow::Result<()> {
        let fixture = fixture(Behavior::defaults(ServerMode::Desktop)).await?;
        // Tab 101 is the person's: neither owned by the task nor in a claimed group.
        assert_eq!(exact(&fixture, "https://synthetic.test/101").await?, None);
        Ok(())
    }
}
