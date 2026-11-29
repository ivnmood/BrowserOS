// neo-local
//! Discarding a tab whose navigation has not committed drops its URL (7 of 49 restored tabs came
//! back empty). A tab is discarded only after the browser reports a committed URL.

use browseros_core::BrowserSession;
use serde_json::json;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct CommitTiming {
    pub poll: Duration,
    pub max: Duration,
}

impl Default for CommitTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(250),
            max: Duration::from_secs(15),
        }
    }
}

/// A committed tab reports a real URL. A pending one reports none, or the blank page it started on.
#[must_use]
pub fn is_committed(url: &str) -> bool {
    !url.is_empty() && url != "about:blank"
}

/// Polls `Browser.getTabInfo` until the tab has a committed URL. False when it never does within
/// `timing.max`; the caller then leaves the tab loaded.
pub async fn wait_committed(session: &BrowserSession, tab_id: i64, timing: CommitTiming) -> bool {
    let polls = (timing.max.as_millis() / timing.poll.as_millis().max(1)).max(1);
    for attempt in 0..=polls {
        if let Ok(info) = session
            .cdp("Browser.getTabInfo", json!({"tabId": tab_id}), None)
            .await
            && is_committed(info["tab"]["url"].as_str().unwrap_or_default())
        {
            return true;
        }
        if attempt < polls {
            tokio::time::sleep(timing.poll).await;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_url_counts_as_committed() {
        assert!(is_committed("https://a.com/"));
        assert!(!is_committed(""));
        assert!(!is_committed("about:blank"));
    }
}
