//! Required query parameters of the repo views.

use crate::webui::AppError;
use anyhow::{Context, Result};
use gitquarry_core::validate;
use std::collections::HashMap;

pub(crate) fn require_sha(params: &HashMap<String, String>, locale: gitquarry_i18n::Locale) -> Result<&str, AppError> {
    let sha = params
        .get("sha")
        .context(gitquarry_i18n::shared::repo::missing_sha_param(locale))
        .map_err(AppError::bad_request)?;
    validate::validate_sha(sha).map_err(AppError::bad_request)?;
    Ok(sha.as_str())
}

pub(crate) fn require_tag(params: &HashMap<String, String>, locale: gitquarry_i18n::Locale) -> Result<&str, AppError> {
    let tag = params
        .get("tag")
        .context(gitquarry_i18n::shared::repo::missing_tag_param(locale))
        .map_err(AppError::bad_request)?;
    validate::validate_rev(tag).map_err(AppError::bad_request)?;
    Ok(tag.as_str())
}

pub(crate) fn require_number(
    params: &HashMap<String, String>,
    locale: gitquarry_i18n::Locale,
) -> Result<u64, AppError> {
    params
        .get("number")
        .and_then(|s| s.parse().ok())
        .context(gitquarry_i18n::shared::repo::missing_number_param(locale))
        .map_err(AppError::bad_request)
}

pub(crate) fn require_filename(
    params: &HashMap<String, String>,
    locale: gitquarry_i18n::Locale,
) -> Result<&str, AppError> {
    params
        .get("filename")
        .map(String::as_str)
        .context(gitquarry_i18n::shared::repo::missing_filename_param(locale))
        .map_err(AppError::bad_request)
}
