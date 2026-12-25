use serde_json::Value;

use super::{ApiError, MAX_NAME_BYTES};

const NUL_MESSAGE: &str = "text must not contain a NUL character";

pub(super) fn no_nul(text: &str) -> Result<(), ApiError> {
    if text.contains('\0') {
        return Err(ApiError::Invalid(NUL_MESSAGE));
    }
    Ok(())
}

fn json_has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(json_has_nul),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains('\0') || json_has_nul(value)),
        _ => false,
    }
}

/// What an event's or a timer's own id must be; `wrong` says so.
pub(super) fn id(id: &str, wrong: &'static str) -> Result<(), ApiError> {
    if id.trim().is_empty() || id.len() > MAX_NAME_BYTES {
        return Err(ApiError::Invalid(wrong));
    }
    no_nul(id)
}

/// Images one event may bring.
const MAX_IMAGES: usize = 10;

pub(super) fn is_http(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn images(urls: &[String]) -> Result<(), ApiError> {
    if urls.len() > MAX_IMAGES {
        return Err(ApiError::Invalid("an event takes at most 10 images"));
    }
    if !urls.iter().all(|url| is_http(url)) {
        return Err(ApiError::Invalid("images must be http:// or https:// URLs"));
    }
    urls.iter().try_for_each(|url| no_nul(url))
}

pub(super) fn event_content(
    text: &str,
    urls: &[String],
    meta: Option<&Value>,
) -> Result<(), ApiError> {
    images(urls)?;
    if urls.is_empty() && text.trim().is_empty() {
        return Err(ApiError::Invalid("an event needs text"));
    }
    no_nul(text)?;
    if meta.is_some_and(json_has_nul) {
        return Err(ApiError::Invalid(NUL_MESSAGE));
    }
    Ok(())
}
