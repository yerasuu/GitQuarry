//! How a module tells core what it did for the user core sent, so that core
//! writes it in the audit trail. The module's pages answer 200 whether or not
//! the action worked, and their body is the browser's, so it travels in a
//! header that core takes off before answering.

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;

/// An [`AuditNote`], form-encoded so that a name outside ASCII fits in a
/// header. Sent only for an action that changed something. A core that
/// predates it relays it to the browser, so it holds nothing the user who
/// acted may not see; a module that predates it sends none, and nothing is
/// recorded.
pub const AUDIT_HEADER: &str = "x-gitquarry-audit";

const MAX_ACTION_BYTES: usize = 64;
const MAX_TARGET_BYTES: usize = 512;
/// Room for a ban's reason or the two URLs of a peer. Past it the text is cut,
/// because a header too long would lose the module's whole answer.
const MAX_DETAIL_BYTES: usize = 2048;

/// One audit entry but for its actor, which is never the module's to say: core
/// knows the user it sent the request for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditNote {
    /// The slug the trail stores, such as `peer.ban`.
    pub action: String,
    pub target: String,
    /// Never a secret: the trail is shown to every admin.
    pub detail: Option<String>,
}

/// `text` on one line and at most `max` bytes long.
fn clamped(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].replace(char::is_control, " ")
}

/// `response` with `note` for core to record.
pub fn with_audit(mut response: Response, note: &AuditNote) -> Response {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("action", &note.action)
        .append_pair("target", &clamped(&note.target, MAX_TARGET_BYTES));
    if let Some(detail) = &note.detail {
        form.append_pair("detail", &clamped(detail, MAX_DETAIL_BYTES));
    }
    match HeaderValue::try_from(form.finish()) {
        Ok(value) => {
            response.headers_mut().insert(AUDIT_HEADER, value);
        }
        Err(e) => {
            tracing::error!(error = %e, action = note.action, "an action couldn't be reported for the audit trail")
        }
    }
    response
}

/// Takes every [`AUDIT_HEADER`] off `headers` and returns the note it held.
/// `None` without one, and for one that is malformed or repeated, which is
/// logged.
pub fn take_audit(headers: &mut HeaderMap) -> Option<AuditNote> {
    let repeated = headers.get_all(AUDIT_HEADER).iter().count() > 1;
    let value = headers.remove(AUDIT_HEADER)?;
    let note = parse(value.as_bytes()).filter(|_| !repeated);
    if note.is_none() {
        tracing::warn!("a module reported an action that can't be read, it is not in the audit trail");
    }
    note
}

fn parse(value: &[u8]) -> Option<AuditNote> {
    let (mut action, mut target, mut detail) = (None, None, None);
    for (key, value) in form_urlencoded::parse(value) {
        match &*key {
            "action" => action = Some(value.into_owned()),
            "target" => target = Some(clamped(&value, MAX_TARGET_BYTES)),
            "detail" => detail = Some(clamped(&value, MAX_DETAIL_BYTES)),
            // A field a later module adds is no reason to lose the entry.
            _ => {}
        }
    }
    let is_slug = |action: &String| {
        action.len() <= MAX_ACTION_BYTES
            && !action.is_empty()
            && action
                .bytes()
                .all(|b| b.is_ascii_lowercase() || matches!(b, b'.' | b'_'))
    };
    Some(AuditNote {
        action: action.filter(is_slug)?,
        target: target?,
        detail,
    })
}
