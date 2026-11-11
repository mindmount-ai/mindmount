//! Header parsing that both authentication and the HTTP handlers use. It sits below both, so
//! `auth` does not depend on `api`.

use axum::http::HeaderMap;

use crate::error::{AppError, AppResult};

/// The header's value as text, `None` when it is absent; `invalid_request` when it is not ASCII.
pub fn text_header(headers: &HeaderMap, name: &str) -> AppResult<Option<String>> {
    headers
        .get(name)
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .map_err(|_| AppError::invalid_request(format!("{name} must be ASCII")))
        })
        .transpose()
}
