// neo-local
//! Tab keeper routes: state, saved snapshots, restore, unload other tabs, and the page that
//! shows them. The JSON is built by the service; these handlers only map errors to statuses.

use super::error;
use crate::{
    AppState,
    error::{CanonicalError, RequestId},
    services::tab_keeper::admin::AdminError,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse},
    routing::{get, post},
};
use browseros_core::BrowserSession;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

const PAGE: &str = include_str!("tab_keeper.html");

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/tab-keeper", get(page))
        .route("/api/v1/tab-keeper/state", get(state))
        .route("/api/v1/tab-keeper/snapshots", get(snapshots))
        .route("/api/v1/tab-keeper/snapshots/{id}/restore", post(restore))
        .route("/api/v1/tab-keeper/unload-others", post(unload_others))
}

// neo-local: the page must not be framed, or another site could click its buttons.
async fn page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        Html(PAGE),
    )
}

async fn browser(
    state: &AppState,
    request_id: &RequestId,
) -> Result<Arc<BrowserSession>, CanonicalError> {
    state.browser.session().await.ok_or_else(|| {
        error(
            request_id,
            StatusCode::SERVICE_UNAVAILABLE,
            "browser_unavailable",
            "the browser is not connected",
        )
    })
}

fn admin_error(request_id: &RequestId, error_value: AdminError) -> CanonicalError {
    match error_value {
        AdminError::Off => error(
            request_id,
            StatusCode::CONFLICT,
            "tab_keeper_off",
            "the tab keeper is off",
        ),
        // neo-local
        AdminError::NotOn(mode) => error(
            request_id,
            StatusCode::CONFLICT,
            "tab_keeper_not_on",
            &format!(
                "the tab keeper is in {mode} mode and changes nothing in the browser; set tab_keeper to on to use this"
            ),
        ),
        AdminError::NotFound(message) => {
            error(request_id, StatusCode::NOT_FOUND, "not_found", &message)
        }
        AdminError::Unavailable(message) => error(
            request_id,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            &message,
        ),
        AdminError::Failed(message) => error(
            request_id,
            StatusCode::INTERNAL_SERVER_ERROR,
            "tab_keeper_failed",
            &message,
        ),
    }
}

async fn state(State(state): State<AppState>) -> Json<Value> {
    let session = state.browser.session().await;
    Json(state.tab_keeper.state_json(session.as_ref()).await)
}

#[derive(Deserialize)]
struct SnapshotsQuery {
    profile: Option<String>,
}

async fn snapshots(
    Extension(request_id): Extension<RequestId>,
    State(state): State<AppState>,
    Query(query): Query<SnapshotsQuery>,
) -> Result<Json<Value>, CanonicalError> {
    state
        .tab_keeper
        .snapshots_json(query.profile.as_deref())
        .await
        .map(Json)
        .map_err(|e| admin_error(&request_id, e))
}

async fn restore(
    Extension(request_id): Extension<RequestId>,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, CanonicalError> {
    state
        .tab_keeper
        .require_on()
        .map_err(|e| admin_error(&request_id, e))?;
    let session = browser(&state, &request_id).await?;
    state
        .tab_keeper
        .restore_snapshot(&session, id)
        .await
        .map(Json)
        .map_err(|e| admin_error(&request_id, e))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnloadBody {
    window_id: i64,
}

async fn unload_others(
    Extension(request_id): Extension<RequestId>,
    State(state): State<AppState>,
    Json(body): Json<UnloadBody>,
) -> Result<Json<Value>, CanonicalError> {
    state
        .tab_keeper
        .require_on()
        .map_err(|e| admin_error(&request_id, e))?;
    let session = browser(&state, &request_id).await?;
    state
        .tab_keeper
        .unload_others(&session, body.window_id)
        .await
        .map(Json)
        .map_err(|e| admin_error(&request_id, e))
}

#[cfg(test)]
mod tests {
    use crate::api::http::request_context;
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        middleware::from_fn,
        routing::{get, post},
    };
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/api/v1/tab-keeper/unload-others",
                post(|| async { "done" }),
            )
            .route("/api/v1/tab-keeper/state", get(|| async { "state" }))
            .route("/tab-keeper", get(|| async { "page" }))
            .layer(from_fn(request_context))
    }

    async fn status(
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> anyhow::Result<StatusCode> {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        Ok(app().oneshot(request.body(Body::empty())?).await?.status())
    }

    const UNLOAD: &str = "/api/v1/tab-keeper/unload-others";

    #[tokio::test]
    async fn http_tab_keeper_routes_reject_web_origins() -> anyhow::Result<()> {
        let web = [
            ("origin", "http://evil.example"),
            ("sec-fetch-site", "cross-site"),
        ];
        assert_eq!(status("POST", UNLOAD, &web).await?, StatusCode::FORBIDDEN);
        assert_eq!(
            status("GET", "/api/v1/tab-keeper/state", &web).await?,
            StatusCode::FORBIDDEN
        );
        // A cross-site page that only sends an Origin is refused as well.
        let only_origin = [("origin", "http://evil.example")];
        assert_eq!(
            status("POST", UNLOAD, &only_origin).await?,
            StatusCode::FORBIDDEN
        );
        // A page that rebinds its own name to loopback is same-origin but not a loopback host.
        let rebound = [
            ("origin", "http://evil.example:9200"),
            ("host", "evil.example:9200"),
            ("sec-fetch-site", "same-origin"),
        ];
        assert_eq!(
            status("POST", UNLOAD, &rebound).await?,
            StatusCode::FORBIDDEN
        );
        Ok(())
    }

    #[tokio::test]
    async fn http_tab_keeper_routes_accept_native_clients_and_its_own_page() -> anyhow::Result<()> {
        assert_eq!(status("POST", UNLOAD, &[]).await?, StatusCode::OK);
        let own_page = [
            ("origin", "http://127.0.0.1:9200"),
            ("host", "127.0.0.1:9200"),
            ("sec-fetch-site", "same-origin"),
        ];
        assert_eq!(status("POST", UNLOAD, &own_page).await?, StatusCode::OK);
        let same_get = [
            ("host", "localhost:9200"),
            ("sec-fetch-site", "same-origin"),
        ];
        assert_eq!(
            status("GET", "/api/v1/tab-keeper/state", &same_get).await?,
            StatusCode::OK
        );
        // The page itself is static and not restricted.
        assert_eq!(
            status("GET", "/tab-keeper", &[("sec-fetch-site", "cross-site")]).await?,
            StatusCode::OK
        );
        Ok(())
    }
}
