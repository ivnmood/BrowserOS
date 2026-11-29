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
        "tabs" => action == Some("new"),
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
}
