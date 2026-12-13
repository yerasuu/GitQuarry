use crate::webhooks::WebhookSecret;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::fmt::Write;

/// `X-GitQuarry-Signature`: `sha256=` and the hex HMAC-SHA256, keyed by the
/// secret, of `<timestamp>.<body>`. The timestamp is inside the MAC so a
/// receiver that rejects old timestamps also rejects a replayed body.
pub(crate) fn signature(secret: &WebhookSecret, timestamp: u64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.expose().as_bytes()).expect("HMAC accepts a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let mut header = String::with_capacity(7 + digest.len() * 2);
    header.push_str("sha256=");
    for byte in digest {
        let _ = write!(header, "{byte:02x}");
    }
    header
}
