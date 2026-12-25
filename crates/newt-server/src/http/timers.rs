//! `POST`, `GET .../timers` and `DELETE .../timers/{id}`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::{ApiError, AppState, authorize, input};
use crate::store::timers::{SetTimerError, Timer};

pub(super) async fn set(
    State(state): State<AppState>,
    Path((agent, key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    authorize(&state, &agent, &key, &headers)?;
    let timer: Timer = serde_json::from_slice(&body).map_err(|_| {
        ApiError::Invalid(
            "a timer needs an id, a due_at such as 2027-01-04T09:00:00+01:00 and an event's fields",
        )
    })?;
    if timer.id.contains('/') {
        return Err(ApiError::Invalid("a timer id must contain no slash"));
    }
    input::id(&timer.id, "timer id must be 1 to 200 bytes")?;
    input::event_content(&timer.text, &timer.images, timer.meta.as_ref())?;
    state.store.set_timer(&agent, &key, timer.clone()).await?;
    Ok(Json(timer).into_response())
}

pub(super) async fn list(
    State(state): State<AppState>,
    Path((agent, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    authorize(&state, &agent, &key, &headers)?;
    let timers = state.store.timers(&agent, &key).await?;
    Ok(Json(json!({ "timers": timers })).into_response())
}

pub(super) async fn delete(
    State(state): State<AppState>,
    Path((agent, key, id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &agent, &key, &headers)?;
    input::no_nul(&id)?;
    if state.store.delete_timer(&agent, &key, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NoTimer)
    }
}

impl From<SetTimerError> for ApiError {
    fn from(error: SetTimerError) -> Self {
        match error {
            SetTimerError::Full => Self::Conflict {
                code: "too_many_timers",
                message: "the session already holds 100 timers; delete one first",
            },
            SetTimerError::Store(error) => Self::Internal(error),
        }
    }
}
