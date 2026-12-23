// neo-local: guards that keep agents on this computer from the failures seen in practice.
//
// - A profile that was loaded but never selected sends the next page to another profile.
// - A client that drops its `session` handle starts a second task with a second tab group.
//
// The state lives on the session (in memory) and the checks run in `service::call_tool` and in
// the script hook.

use crate::{AppState, services::sessions::Session};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// How long a session counts as live for the missing-`session` note.
const RECENT_SESSION: Duration = Duration::from_secs(10 * 60);

/// What the refusal calls the default profile when the profile list is not available.
pub(super) const DEFAULT_TARGET: &str = "the default profile";

/// Appended to the `browser_profiles load` result.
pub(super) fn load_note(name: &str, current: &str) -> String {
    format!(
        "Loaded {name}. It is not selected: run browser_target action=\"set\" name=\"{name}\" before opening pages, or your pages go to {current}."
    )
}

/// The error for a page-creating call while a loaded profile is still unselected.
pub(super) fn refusal(name: &str, current: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(load_note(name, current))])
}

/// The note added when a handle-less client already had a recent session. It carries no
/// handle: another agent of the same client could otherwise adopt this task.
pub(super) const MISSING_SESSION_NOTE: &str = "This call has no session handle, so it started a new task with a new tab group. If you are continuing earlier work, pass the session handle from your earlier results.";

/// Calls that open a page or a window: `tabs new` and `windows create`. A `run` script is
/// checked where it creates the page (`ScriptInnerCallHook::before_page_create`), and
/// `navigate` needs an existing page, so it is not one.
pub(super) fn is_page_creating(tool: &str, args: &Value) -> bool {
    let action = args.get("action").and_then(Value::as_str);
    match tool {
        "tabs" => matches!(action, Some("open" | "new")),
        "windows" => action == Some("create"),
        _ => false,
    }
}

/// True for a `browser_target` call that ends the "loaded, not selected" state.
pub(super) fn is_target_change(tool: &str, args: &Value) -> bool {
    tool == "browser_target"
        && matches!(
            args.get("action").and_then(Value::as_str),
            Some("set" | "clear")
        )
}

/// The profile a successful `browser_profiles load` loaded, as (id, name, directory).
fn loaded_profile(result: &CallToolResult) -> Option<(String, String, String)> {
    let data = result.structured_content.as_ref()?;
    if data.get("action").and_then(Value::as_str) != Some("load") {
        return None;
    }
    let profile = data.get("profile")?;
    let field = |key: &str| profile.get(key).and_then(Value::as_str).map(str::to_string);
    Some((
        field("browserProfileId")?,
        field("name")?,
        field("directory")?,
    ))
}

/// Adds `note` to a result where a client that shows only `content` or only
/// `structuredContent` will still read it.
pub(super) fn add_note(result: &mut CallToolResult, note: &str) {
    result.content.push(ContentBlock::text(note.to_string()));
    if let Some(Value::Object(structured)) = result.structured_content.as_mut() {
        structured.insert("note".to_string(), json!(note));
    }
}

/// The name of the profile this session's pages go to: its bound target, else the display name
/// of the profile in the "Default" directory, else "the default profile".
pub(super) async fn current_target_name(state: &AppState, session: &Session) -> String {
    if let Some(binding) = state.targets.get(session.id()).await {
        return binding.intent.name;
    }
    let Some(browser) = state.browser.session().await else {
        return DEFAULT_TARGET.to_string();
    };
    browseros_core::target::BrowserView::unbound(browser, None)
        .list_profiles()
        .await
        .ok()
        .and_then(|profiles| {
            profiles
                .into_iter()
                .find(|profile| profile.directory == "Default")
        })
        .map_or_else(|| DEFAULT_TARGET.to_string(), |profile| profile.name)
}

/// After a `browser_profiles` call: when it loaded a profile that is not the session's current
/// target, records "loaded <name>, not selected" and tells the agent. `bound_id` is the bound
/// target's profile id, or `None` for the default profile; `current_name` is where pages go.
pub(super) fn after_profile_call(
    session: &Session,
    args: &Value,
    bound_id: Option<&str>,
    current_name: &str,
    result: &mut CallToolResult,
) {
    if result.is_error.unwrap_or(false)
        || args.get("action").and_then(Value::as_str) != Some("load")
    {
        return;
    }
    let Some((id, name, directory)) = loaded_profile(result) else {
        return;
    };
    let already_current = match bound_id {
        Some(bound) => bound == id,
        None => directory == "Default",
    };
    if already_current {
        return;
    }
    session.set_loaded_not_selected(name.clone());
    add_note(result, &load_note(&name, current_name));
}

/// Before a page-creating call: the refusal to return while the session has a loaded profile it
/// never selected. A bound session is refused too: its pages would go to the bound target.
pub(super) fn before_call(
    session: &Session,
    tool: &str,
    args: &Value,
    current_name: &str,
) -> Option<CallToolResult> {
    if !is_page_creating(tool, args) {
        return None;
    }
    let name = session.loaded_not_selected()?;
    Some(refusal(&name, current_name))
}

/// True when another session of the same client and agent label was active in the last 10
/// minutes, for a handle-less call that just started `current`.
pub(super) async fn had_recent_session(
    sessions: &[std::sync::Arc<Session>],
    current: &Session,
    now: Instant,
) -> bool {
    if current.is_ephemeral() {
        return false;
    }
    for other in sessions {
        if other.id() == current.id()
            || other.is_ephemeral()
            || !other.is_used()
            || other.agent().label() != current.agent().label()
            || other.client_name() != current.client_name()
        {
            continue;
        }
        if other.idle_for(now).await <= RECENT_SESSION {
            return true;
        }
    }
    false
}

// ---- Closing tabs and groups ----
//
// An agent may close, ungroup or update only what its own task owns. The user's tabs and other
// tasks' tabs are refused unless the call says `userRequested: true`.

/// Whose a group or page is, from the calling session's point of view.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Whose {
    Mine,
    AnotherTask,
    User,
}

/// True for `tab_groups` close/update/ungroup/create and `tabs close`.
pub(super) fn is_close_guarded(tool: &str, args: &Value) -> bool {
    let action = args.get("action").and_then(Value::as_str);
    match tool {
        "tab_groups" => matches!(action, Some("close" | "update" | "ungroup" | "create")),
        "tabs" => action == Some("close"),
        _ => false,
    }
}

fn user_requested(args: &Value) -> bool {
    args.get("userRequested").and_then(Value::as_bool) == Some(true)
}

/// The text a refused close or group change returns.
pub(super) fn close_refusal_text(subject: &str, whose: Whose, group: Option<&str>) -> String {
    let owner = match whose {
        Whose::AnotherTask => "another agent task",
        Whose::User | Whose::Mine => "the user",
    };
    let mut text = format!("Refused: {subject} belongs to {owner}, not to this task. ");
    if whose == Whose::AnotherTask {
        if let Some(group) = group {
            text.push_str(&format!(
                "If this group is yours from before a reconnect, pass groupId=\"{group}\" on tabs action=\"open\" first to rejoin it, then retry. "
            ));
        } else {
            text.push_str(
                "If it is yours from before a reconnect, rejoin your group with groupId on tabs action=\"open\" first, then retry. ",
            );
        }
    }
    text.push_str("If the user explicitly asked you to close or change their tabs, retry with userRequested=true.");
    text
}

/// Whose a native group is.
pub(super) async fn group_whose(
    state: &AppState,
    sessions: &[std::sync::Arc<Session>],
    session: &Session,
    group: &str,
) -> Whose {
    let ownership = state.sessions.ownership();
    if state.targets.owns_group(session.id(), group).await {
        return Whose::Mine;
    }
    let is_group = |tab_group: &crate::services::sessions::TabGroup| {
        tab_group.group_ref.as_deref() == Some(group)
    };
    if ownership
        .groups(session.convo_id())
        .await
        .iter()
        .any(is_group)
        || ownership
            .group(session.convo_id())
            .await
            .is_some_and(|g| is_group(&g))
    {
        return Whose::Mine;
    }
    for other in sessions {
        if other.id() == session.id() {
            continue;
        }
        if ownership
            .groups(other.convo_id())
            .await
            .iter()
            .any(is_group)
            || state.targets.owns_group(other.id(), group).await
        {
            return Whose::AnotherTask;
        }
    }
    if state.targets.group_is_claimed(group).await {
        // Claimed by a task that has no live session: possibly this agent before a reconnect.
        return Whose::AnotherTask;
    }
    Whose::User
}

/// Raw CDP methods that close or regroup tabs and windows. A script may not send them: they
/// skip the ownership check of `tabs`, `tab_groups` and `pages.close`.
pub(super) fn is_raw_close_method(method: &str) -> bool {
    matches!(
        method,
        "Browser.closeTab"
            | "Target.closeTarget"
            | "Browser.closeTabGroup"
            | "Browser.updateTabGroup"
            | "Browser.removeTabsFromGroup"
            | "Browser.ungroupTabs"
            | "Browser.closeWindow"
            // Sent to a page session, `Page.close` closes its tab. Moving a tab into a group of
            // the script's own would otherwise let it close that group afterwards.
            | "Page.close"
            | "Browser.addTabsToGroup"
            | "Browser.createTabGroup"
            | "Browser.moveTabs"
    )
}

pub(super) fn raw_close_refusal(method: &str) -> String {
    format!(
        "{method} is not available in a script on this computer: it would skip the check that you close only your own tabs and groups. Use browser.pages.close(page) for a page, and the tab_groups and tabs tools for groups."
    )
}

/// The refusal for a call whose arguments cannot be read: the guard cannot tell whose page or
/// group it names, so it does not let the call through.
fn unreadable_refusal(key: &str) -> String {
    format!(
        "Refused: the \"{key}\" argument is not valid, so this server cannot tell whose it is. Pass a valid {key} for your own tab or group."
    )
}

/// `Ok(None)` when the key is absent (the tool reports that itself), `Err` when it is present
/// but not a string.
fn string_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, ()> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(()),
    }
}

fn page_number(value: &Value) -> Result<u32, ()> {
    value
        .as_u64()
        .and_then(|page| u32::try_from(page).ok())
        .ok_or(())
}

/// The refusal message for a `tabs close` / `tab_groups close|update|ungroup|create` call this
/// session may not make, or `None` when it may. Desktop mode only: the caller skips hosted
/// servers.
pub(super) async fn close_refusal(
    state: &AppState,
    session: &Session,
    tool: &str,
    args: &Value,
) -> Option<String> {
    if !is_close_guarded(tool, args) {
        return None;
    }
    if user_requested(args) {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        tracing::info!(
            session = session.id().as_str(),
            tool,
            action,
            "agent passed userRequested=true for a close or group change"
        );
        return None;
    }
    let sessions = state.sessions.snapshot().await;
    if tool == "tab_groups" {
        let action = args.get("action").and_then(Value::as_str);
        if action == Some("ungroup") {
            return pages_refusal(state, &sessions, session, args, true).await;
        }
        let group = match string_arg(args, "groupId") {
            Ok(group) => group,
            Err(()) => return Some(unreadable_refusal("groupId")),
        };
        if let Some(group) = group {
            let whose = group_whose(state, &sessions, session, group).await;
            if whose != Whose::Mine {
                return Some(close_refusal_text(
                    &format!("tab group {group}"),
                    whose,
                    Some(group),
                ));
            }
        }
        if action == Some("create") {
            return pages_refusal(state, &sessions, session, args, false).await;
        }
        return None;
    }
    let page = match args.get("page") {
        None | Some(Value::Null) => return None,
        Some(value) => match page_number(value) {
            Ok(page) => page,
            Err(()) => return Some(unreadable_refusal("page")),
        },
    };
    let (whose, group) = page_whose(state, &sessions, session, page).await?;
    (whose != Whose::Mine)
        .then(|| close_refusal_text(&format!("page {page}"), whose, group.as_deref()))
}

/// Whose a page is, plus the group it sits in. A blank tab in the session's own group counts
/// as the session's. `None` when the page is unknown: the tool reports that itself.
async fn page_whose(
    state: &AppState,
    sessions: &[std::sync::Arc<Session>],
    session: &Session,
    page: u32,
) -> Option<(Whose, Option<String>)> {
    let page_id = browseros_core::PageId(page);
    let mut owner = state.sessions.owner_of_page(&page_id).await;
    if owner.as_ref() == Some(session.convo_id()) {
        return Some((Whose::Mine, None));
    }
    let browser = state.browser.session().await;
    let info = match browser.as_ref() {
        Some(browser) => browser.pages.get_info(page_id.clone()).await,
        None => None,
    };
    let Some(info) = info else {
        // No live record of the page: an owned page is still someone's, an unknown one is
        // for the tool to report.
        return owner.map(|_| (Whose::AnotherTask, None));
    };
    if owner.is_none()
        && let Some(browser) = &browser
    {
        super::effects::tabs_list_view::adopt_inherited_page_owner(state, browser, &info).await;
        owner = state.sessions.owner_of_page(&page_id).await;
    }
    let whose = resolve_page(
        state,
        sessions,
        session,
        owner.as_ref(),
        info.group_id.as_deref(),
        &info.url,
    )
    .await;
    Some((whose, info.group_id))
}

/// Whose a page is from the facts about it: the conversation that claimed it, the group it sits
/// in and its url. A page the session did not open still counts as the session's when it sits
/// in the session's group and its claimant is gone (a reconnect, a dropped handle) or is the
/// same task (a rejoined or handed-over group), or when it is a blank tab.
async fn resolve_page(
    state: &AppState,
    sessions: &[std::sync::Arc<Session>],
    session: &Session,
    owner: Option<&crate::ids::ConvoId>,
    group: Option<&str>,
    url: &str,
) -> Whose {
    let group_whose = match group {
        Some(group) => Some(group_whose(state, sessions, session, group).await),
        None => None,
    };
    if owner == Some(session.convo_id()) {
        return Whose::Mine;
    }
    if let (Some(group), Some(Whose::Mine)) = (group, group_whose) {
        // A popup the agent's page opened lands in its group and is never claimed.
        if owner.is_none() || is_blank_url(url) {
            return Whose::Mine;
        }
        if let Some(owner) = owner {
            match sessions.iter().find(|other| other.convo_id() == owner) {
                None => return Whose::Mine,
                Some(other) if state.targets.owns_group(other.id(), group).await => {
                    return Whose::Mine;
                }
                Some(_) => {}
            }
        }
    }
    match (owner, group_whose) {
        (Some(_), _) | (None, Some(Whose::AnotherTask)) => Whose::AnotherTask,
        _ => Whose::User,
    }
}

fn is_blank_url(url: &str) -> bool {
    let url = url.trim();
    url.is_empty()
        || url == "about:blank"
        || url.starts_with("chrome://newtab")
        || url.starts_with("chrome://new-tab-page")
        || url.starts_with("chrome-search://local-ntp")
        || url.starts_with("browseros://newtab")
}

/// Refuses a call whose `pages` include one the session does not own. `ungroup` passes
/// `skip_ungrouped_user`: a user's page in no group has nothing to ungroup.
async fn pages_refusal(
    state: &AppState,
    sessions: &[std::sync::Arc<Session>],
    session: &Session,
    args: &Value,
    skip_ungrouped_user: bool,
) -> Option<String> {
    let pages = match args.get("pages") {
        None | Some(Value::Null) => return None,
        Some(Value::Array(pages)) => pages,
        Some(_) => return Some(unreadable_refusal("pages")),
    };
    for page in pages {
        let Ok(page) = page_number(page) else {
            return Some(unreadable_refusal("pages"));
        };
        let Some((whose, group)) = page_whose(state, sessions, session, page).await else {
            continue;
        };
        if whose == Whose::Mine {
            continue;
        }
        if skip_ungrouped_user && group.is_none() && whose == Whose::User {
            continue;
        }
        return Some(close_refusal_text(
            &format!("page {page}"),
            whose,
            group.as_deref(),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{ClientIdentity, ConversationIdentity};
    use crate::ids::SessionId;
    use std::sync::Arc;

    fn session(id: &str, label: &str, now: Instant) -> Arc<Session> {
        let session = Session::new(
            SessionId::new(id),
            ClientIdentity::Ephemeral {
                slug: "codex".to_string(),
                label: label.to_string(),
            },
            ConversationIdentity::new("codex", label.to_string()),
            "codex".to_string(),
            now,
        );
        session.mark_used();
        session
    }

    fn load_result(directory: &str) -> CallToolResult {
        let mut result = CallToolResult::success(vec![ContentBlock::text("profile")]);
        result.structured_content = Some(json!({
            "action": "load",
            "profile": {"browserProfileId": "p1", "name": "Personal", "directory": directory, "loaded": true},
            "loaded": true
        }));
        result
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|text| text.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn load_without_set_refuses_page_creation_until_a_target_is_set() {
        let session = session("s1", "Codex", Instant::now());
        let args = json!({"action": "load", "name": "Personal"});
        let mut result = load_result("Profile 1");
        after_profile_call(&session, &args, None, "Work", &mut result);
        assert!(text(&result).contains(
            "Loaded Personal. It is not selected: run browser_target action=\"set\" name=\"Personal\" before opening pages, or your pages go to Work."
        ));
        assert_eq!(session.loaded_not_selected().as_deref(), Some("Personal"));

        let new_tab = json!({"action": "new", "url": "https://example.com"});
        let refused = before_call(&session, "tabs", &new_tab, "Work").expect("refused");
        assert_eq!(refused.is_error, Some(true));
        assert!(text(&refused).contains("or your pages go to Work."));
        assert!(before_call(&session, "windows", &json!({"action": "create"}), "Work").is_some());
        // Reads and other tools stay allowed; `run` is checked where a page is created.
        assert!(before_call(&session, "tabs", &json!({"action": "list"}), "Work").is_none());
        assert!(before_call(&session, "snapshot", &json!({}), "Work").is_none());
        assert!(
            before_call(
                &session,
                "run",
                &json!({"code": "browser.open('x')"}),
                "Work"
            )
            .is_none()
        );

        // A set or clear ends the state.
        assert!(is_target_change(
            "browser_target",
            &json!({"action": "set"})
        ));
        assert!(is_target_change(
            "browser_target",
            &json!({"action": "clear"})
        ));
        assert!(!is_target_change(
            "browser_target",
            &json!({"action": "get"})
        ));
        session.clear_loaded_not_selected();
        assert!(before_call(&session, "tabs", &new_tab, "Work").is_none());
    }

    #[tokio::test]
    async fn a_session_bound_to_work_is_refused_after_loading_personal() {
        let session = session("s1", "Codex", Instant::now());
        let mut result = load_result("Profile 1");
        after_profile_call(
            &session,
            &json!({"action": "load", "name": "Personal"}),
            Some("work-id"),
            "Work",
            &mut result,
        );
        assert!(text(&result).contains("or your pages go to Work."));
        let new_tab = json!({"action": "new"});
        let refused = before_call(&session, "tabs", &new_tab, "Work").expect("refused");
        assert!(text(&refused).contains("name=\"Personal\""));
        assert!(text(&refused).contains("go to Work."));
        session.clear_loaded_not_selected();
        assert!(before_call(&session, "tabs", &new_tab, "Work").is_none());
    }

    #[tokio::test]
    async fn loading_the_current_target_sets_no_flag() {
        let session = session("s1", "Codex", Instant::now());
        let args = json!({"action": "load", "name": "Personal"});
        let mut bound = load_result("Profile 1");
        after_profile_call(&session, &args, Some("p1"), "Personal", &mut bound);
        let mut default = load_result("Default");
        after_profile_call(&session, &args, None, "Work", &mut default);
        assert!(session.loaded_not_selected().is_none());
        assert!(!text(&bound).contains("not selected"));
        assert!(!text(&default).contains("not selected"));
    }

    #[tokio::test]
    async fn the_note_reaches_structured_content() {
        let session = session("s1", "Codex", Instant::now());
        let mut result = load_result("Profile 1");
        after_profile_call(
            &session,
            &json!({"action": "load"}),
            Some("w1"),
            "Work",
            &mut result,
        );
        assert!(
            result.structured_content.as_ref().expect("structured")["note"]
                .as_str()
                .is_some_and(|note| note.starts_with("Loaded Personal."))
        );
    }

    #[tokio::test]
    async fn a_missing_session_is_noted_without_any_handle() {
        let now = Instant::now();
        let current = session("new1", "Codex", now);
        let sessions = vec![
            current.clone(),
            session("other", "Cursor", now),
            session("old1", "Codex", now),
        ];
        assert!(had_recent_session(&sessions, &current, now).await);
        assert!(!MISSING_SESSION_NOTE.contains("old1"));
        assert!(!MISSING_SESSION_NOTE.contains("session=\""));
        // Nothing to say when only another agent had a session.
        let alone = vec![current.clone(), session("other", "Cursor", now)];
        assert!(!had_recent_session(&alone, &current, now).await);
    }

    #[tokio::test]
    async fn a_session_idle_past_ten_minutes_is_not_recent() {
        let start = Instant::now();
        let current = session("new1", "Codex", start);
        let old = session("old1", "Codex", start);
        let later = start + Duration::from_secs(11 * 60);
        current.touch(later).await;
        let sessions = vec![current.clone(), old];
        assert!(!had_recent_session(&sessions, &current, later).await);
    }

    #[test]
    fn refusal_text_says_whose_and_what_to_do() {
        let other = close_refusal_text("tab group g1", Whose::AnotherTask, Some("g1"));
        assert!(other.contains("another agent task"));
        assert!(other.contains("groupId=\"g1\" on tabs action=\"open\""));
        assert!(other.contains("userRequested=true"));
        let user = close_refusal_text("page 3", Whose::User, None);
        assert!(user.contains("the user"));
        assert!(!user.contains("another agent task"));
        assert!(user.contains("userRequested=true"));
    }

    #[test]
    fn only_close_and_group_changes_are_guarded() {
        assert!(is_close_guarded("tab_groups", &json!({"action": "close"})));
        assert!(is_close_guarded("tab_groups", &json!({"action": "update"})));
        assert!(is_close_guarded(
            "tab_groups",
            &json!({"action": "ungroup"})
        ));
        assert!(is_close_guarded("tabs", &json!({"action": "close"})));
        assert!(!is_close_guarded("tab_groups", &json!({"action": "list"})));
        assert!(!is_close_guarded("tabs", &json!({"action": "new"})));
        assert!(is_blank_url("about:blank") && is_blank_url("chrome://newtab/"));
        assert!(!is_blank_url("https://example.com"));
    }

    async fn state_with(sessions: &[&Arc<Session>]) -> anyhow::Result<AppState> {
        let call = crate::api::mcp::test_support::tool_call("tabs", json!({})).await?;
        for session in sessions {
            call.state
                .sessions
                .insert_for_testing((*session).clone())
                .await;
        }
        Ok(call.state)
    }

    #[tokio::test]
    async fn a_group_of_another_task_is_refused_and_an_own_group_is_allowed() -> anyhow::Result<()>
    {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let other = session("other", "Cursor", now);
        let state = state_with(&[&mine, &other]).await?;
        let ownership = state.sessions.ownership();
        ownership
            .set_tab_group(other.convo_id().clone(), Some("g-other".into()), None)
            .await;
        ownership
            .set_tab_group(mine.convo_id().clone(), Some("g-mine".into()), None)
            .await;
        state
            .targets
            .remember_group(mine.id(), "g-persisted")
            .await?;
        for action in ["close", "update"] {
            let args = json!({"action": action, "groupId": "g-other"});
            let refusal = close_refusal(&state, &mine, "tab_groups", &args)
                .await
                .expect("another task's group is refused");
            assert!(refusal.contains("another agent task"), "{refusal}");
            assert!(refusal.contains("userRequested=true"));
        }
        for group in ["g-mine", "g-persisted"] {
            let args = json!({"action": "close", "groupId": group});
            assert_eq!(
                close_refusal(&state, &mine, "tab_groups", &args).await,
                None
            );
        }
        let user = json!({"action": "close", "groupId": "g-user"});
        let refusal = close_refusal(&state, &mine, "tab_groups", &user)
            .await
            .expect("the user's group is refused");
        assert!(refusal.contains("the user"), "{refusal}");
        Ok(())
    }

    #[tokio::test]
    async fn user_requested_lets_a_close_through() -> anyhow::Result<()> {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let other = session("other", "Cursor", now);
        let state = state_with(&[&mine, &other]).await?;
        state
            .sessions
            .ownership()
            .set_tab_group(other.convo_id().clone(), Some("g-other".into()), None)
            .await;
        let args = json!({"action": "close", "groupId": "g-other", "userRequested": true});
        assert_eq!(
            close_refusal(&state, &mine, "tab_groups", &args).await,
            None
        );
        let args = json!({"action": "close", "groupId": "g-other", "userRequested": false});
        assert!(
            close_refusal(&state, &mine, "tab_groups", &args)
                .await
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn tabs_close_allows_an_inherited_popup_owner_without_a_prior_list() -> anyhow::Result<()>
    {
        use crate::api::mcp::test_support::{ProfileConnection, tool_call};
        let call = tool_call("tabs", json!({})).await?;
        let mine = call
            .identity
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("identity missing"))?
            .session
            .clone();
        let transport = ProfileConnection::new();
        let browser = browseros_core::BrowserSession::new(
            transport,
            browseros_core::BrowserSessionHooks::default(),
        );
        let popup_page = browser
            .pages
            .list()
            .await?
            .into_iter()
            .find(|page| page.tab_id.0 == 103)
            .map(|page| page.page_id)
            .ok_or_else(|| anyhow::anyhow!("fixture popup missing"))?;
        call.state.browser.set_session_for_testing(browser).await;
        call.state.session_tabs.enqueue_claim_tab_for_session(
            103,
            Some("T103".to_string()),
            "s1".to_string(),
            mine.convo_id().as_str().to_string(),
            100,
        );
        call.state.session_tabs.drain_writes().await;
        assert_eq!(
            close_refusal(
                &call.state,
                &mine,
                "tabs",
                &json!({"action": "close", "page": popup_page.0}),
            )
            .await,
            None,
            "an inherited popup owner must be able to close its own popup"
        );
        assert_eq!(
            close_refusal(
                &call.state,
                &mine,
                "tabs",
                &json!({"action": "close", "page": 2}),
            )
            .await
            .as_deref()
            .map(|refusal| refusal.contains("the user")),
            Some(true),
            "a user tab stays refused"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tabs_close_refuses_a_page_of_another_task() -> anyhow::Result<()> {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let other = session("other", "Cursor", now);
        let state = state_with(&[&mine, &other]).await?;
        let ownership = state.sessions.ownership();
        ownership
            .claim_page(other.convo_id().clone(), browseros_core::PageId(5))
            .await;
        ownership
            .claim_page(mine.convo_id().clone(), browseros_core::PageId(6))
            .await;
        let refusal = close_refusal(
            &state,
            &mine,
            "tabs",
            &json!({"action": "close", "page": 5}),
        )
        .await
        .expect("another task's page is refused");
        assert!(refusal.contains("another agent task"), "{refusal}");
        assert_eq!(
            close_refusal(
                &state,
                &mine,
                "tabs",
                &json!({"action": "close", "page": 6})
            )
            .await,
            None
        );
        let forced = json!({"action": "close", "page": 5, "userRequested": true});
        assert_eq!(close_refusal(&state, &mine, "tabs", &forced).await, None);
        Ok(())
    }

    #[tokio::test]
    async fn pages_of_a_group_you_rejoined_after_a_reconnect_are_yours() -> anyhow::Result<()> {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let state = state_with(&[&mine]).await?;
        state
            .sessions
            .ownership()
            .set_tab_group(mine.convo_id().clone(), Some("g1".into()), None)
            .await;
        let sessions = state.sessions.snapshot().await;
        // Opened by a conversation that no longer has a session (a reconnect or a dropped handle).
        let gone = crate::ids::ConvoId::new("codex-gone");
        let page = |owner, group, url| {
            let (state, sessions, mine) = (&state, &sessions, &mine);
            async move { resolve_page(state, sessions, mine, owner, group, url).await }
        };
        assert_eq!(
            page(Some(&gone), Some("g1"), "https://a.test/").await,
            Whose::Mine
        );
        // The same page outside the group stays foreign.
        assert_eq!(
            page(Some(&gone), Some("g-user"), "https://a.test/").await,
            Whose::AnotherTask
        );
        // Unowned in my group (a popup of my page, or a blank tab): mine. Unowned elsewhere: the user's.
        assert_eq!(page(None, Some("g1"), "https://a.test/").await, Whose::Mine);
        assert_eq!(page(None, Some("g1"), "about:blank").await, Whose::Mine);
        assert_eq!(
            page(None, Some("g-user"), "https://a.test/").await,
            Whose::User
        );
        assert_eq!(page(None, None, "https://a.test/").await, Whose::User);
        Ok(())
    }

    #[tokio::test]
    async fn a_handed_over_group_makes_the_old_sessions_pages_yours() -> anyhow::Result<()> {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let old = session("old", "Codex", now);
        let stranger = session("stranger", "Cursor", now);
        let state = state_with(&[&mine, &old, &stranger]).await?;
        state.targets.remember_group(old.id(), "g1").await?;
        state.targets.correlate_group(mine.id(), "g1").await?;
        let sessions = state.sessions.snapshot().await;
        // `old` is still live but is the same task as `mine` now.
        assert_eq!(
            resolve_page(
                &state,
                &sessions,
                &mine,
                Some(old.convo_id()),
                Some("g1"),
                "https://a.test/"
            )
            .await,
            Whose::Mine
        );
        // A live session of another task keeps its pages, even inside a group of mine.
        state
            .sessions
            .ownership()
            .set_tab_group(mine.convo_id().clone(), Some("g2".into()), None)
            .await;
        assert_eq!(
            resolve_page(
                &state,
                &sessions,
                &mine,
                Some(stranger.convo_id()),
                Some("g2"),
                "https://a.test/"
            )
            .await,
            Whose::AnotherTask
        );
        Ok(())
    }

    #[tokio::test]
    async fn group_create_cannot_pull_in_another_groups_or_tasks_tabs() -> anyhow::Result<()> {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let other = session("other", "Cursor", now);
        let state = state_with(&[&mine, &other]).await?;
        let ownership = state.sessions.ownership();
        ownership
            .set_tab_group(other.convo_id().clone(), Some("g-other".into()), None)
            .await;
        ownership
            .claim_page(other.convo_id().clone(), browseros_core::PageId(5))
            .await;
        ownership
            .claim_page(mine.convo_id().clone(), browseros_core::PageId(6))
            .await;
        let join = json!({"action": "create", "groupId": "g-other", "pages": [6]});
        assert!(
            close_refusal(&state, &mine, "tab_groups", &join)
                .await
                .is_some()
        );
        let steal = json!({"action": "create", "pages": [5]});
        assert!(
            close_refusal(&state, &mine, "tab_groups", &steal)
                .await
                .is_some()
        );
        let own = json!({"action": "create", "pages": [6], "title": "x"});
        assert_eq!(close_refusal(&state, &mine, "tab_groups", &own).await, None);
        Ok(())
    }

    #[tokio::test]
    async fn unreadable_arguments_are_refused() -> anyhow::Result<()> {
        let now = Instant::now();
        let mine = session("mine", "Codex", now);
        let state = state_with(&[&mine]).await?;
        for (tool, args) in [
            ("tabs", json!({"action": "close", "page": "7"})),
            ("tabs", json!({"action": "close", "page": -1})),
            ("tab_groups", json!({"action": "close", "groupId": 5})),
            ("tab_groups", json!({"action": "ungroup", "pages": ["a"]})),
            ("tab_groups", json!({"action": "ungroup", "pages": "7"})),
            ("tab_groups", json!({"action": "create", "pages": [1.5]})),
        ] {
            let refusal = close_refusal(&state, &mine, tool, &args).await;
            assert!(
                refusal
                    .as_ref()
                    .is_some_and(|text| text.contains("not valid")),
                "{tool} {args}: {refusal:?}"
            );
        }
        // A missing argument is for the tool to report.
        assert_eq!(
            close_refusal(&state, &mine, "tabs", &json!({"action": "close"})).await,
            None
        );
        Ok(())
    }
}
