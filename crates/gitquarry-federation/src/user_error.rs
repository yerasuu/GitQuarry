//! What a failure may tell the person who caused it. Most errors in this
//! crate name something only the operator may see (a bucket key or path,
//! core's loopback address, a peer's answer), so nothing is shown unless it
//! was marked as written for the user.

use gitquarry_i18n::Locale;
use gitquarry_wire::without_contents;
use std::fmt;

type Translation = Box<dyn Fn(Locale) -> String + Send + Sync>;

/// A sentence safe to show to any user. Return it as the error itself, or
/// attach it with `anyhow`'s `context` to a storage or network failure that
/// needs explaining without being quoted.
pub struct UserError {
    english: String,
    /// Only for the pages that follow the viewer's language.
    translated: Option<Translation>,
}

impl UserError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            english: message.into(),
            translated: None,
        }
    }

    /// A sentence from the message catalog, so a page that knows the viewer's
    /// language can show it in that one. [`fmt::Display`] stays English.
    pub fn translated(message: impl Fn(Locale) -> String + Send + Sync + 'static) -> Self {
        Self {
            english: message(Locale::En),
            translated: Some(Box::new(message)),
        }
    }

    fn in_locale(&self, locale: Locale) -> String {
        self.translated
            .as_ref()
            .map_or_else(|| self.to_string(), |message| message(locale))
    }

    /// `error`'s outermost sentence marked as showable, for a check that only
    /// ever quotes what the user sent. What caused it stays behind it, for the
    /// log alone.
    pub fn from_check(error: anyhow::Error) -> anyhow::Error {
        // Already worded for the user, translation included.
        if error.is::<UserError>() {
            return error;
        }
        let shown = Self::new(error.to_string());
        if error.chain().len() > 1 {
            error.context(shown)
        } else {
            shown.into()
        }
    }
}

impl fmt::Debug for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UserError").field(&self.english).finish()
    }
}

impl fmt::Display for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.english)
    }
}

impl std::error::Error for UserError {}

/// The [`UserError`] in `error`, or "`what` failed" when it carries none.
/// Whatever is left out goes to the log.
pub(crate) fn explain(what: &str, error: &anyhow::Error) -> String {
    let shown = logged(what, error);
    shown.map_or_else(|| format!("{what} failed, try again later"), UserError::to_string)
}

/// [`explain`] in `locale`, with `failed` for an error that carries no
/// [`UserError`].
pub(crate) fn explain_in(locale: Locale, failed: impl Fn(Locale) -> String, error: &anyhow::Error) -> String {
    let shown = logged(&failed(Locale::En), error);
    shown.map_or_else(|| failed(locale), |user| user.in_locale(locale))
}

/// `error` in `locale`: the catalog's sentence where it has one, otherwise as
/// written. For an error whose whole text the page may show.
pub(crate) fn worded(locale: Locale, error: &anyhow::Error) -> String {
    error
        .downcast_ref::<UserError>()
        .map_or_else(|| error.to_string(), |user| user.in_locale(locale))
}

fn logged<'a>(what: &str, error: &'a anyhow::Error) -> Option<&'a UserError> {
    let shown = error.downcast_ref::<UserError>();
    if shown.is_none() || error.chain().len() > 1 {
        tracing::warn!(target: "gitquarry_federation::user_error", what, error = %without_contents(error), "request failed");
    }
    shown
}
