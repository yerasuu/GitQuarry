//! Which gossiped URLs are not worth dialing for now. Anyone can make this
//! instance hear of a URL, and its peers go on repeating one that died, so
//! without a memory of the failures a dead target is dialed for ever, by
//! every instance that ever heard of it.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;
use tokio::time::Instant;

const FIRST_WAIT: Duration = Duration::from_secs(5 * 60);

/// Also how long an instance that comes back can go unnoticed.
const MAX_WAIT: Duration = Duration::from_secs(60 * 60);

/// Failures in a row, over at least 75 minutes, after which a URL is taken for gone.
const GONE_AFTER: u32 = 5;

/// Past this the URL due for its next dial soonest is forgotten.
const MAX_URLS: usize = 2000;

struct Failures {
    count: u32,
    retry_at: Instant,
}

/// Failed URLs by exact address, not by host: a made-up path on a live
/// instance fails too, and must not keep that instance from being dialed.
#[derive(Default)]
pub(crate) struct Backoff {
    inner: RwLock<HashMap<String, Failures>>,
}

impl Backoff {
    pub(crate) fn is_waiting(&self, web_base_url: &str) -> bool {
        self.inner
            .read()
            .expect("backoff lock poisoned")
            .get(&dial_key(web_base_url))
            .is_some_and(|f| Instant::now() < f.retry_at)
    }

    pub(crate) fn is_gone(&self, web_base_url: &str) -> bool {
        self.inner
            .read()
            .expect("backoff lock poisoned")
            .get(&dial_key(web_base_url))
            .is_some_and(|f| f.count >= GONE_AFTER)
    }

    pub(crate) fn reached(&self, web_base_url: &str) {
        self.inner
            .write()
            .expect("backoff lock poisoned")
            .remove(&dial_key(web_base_url));
    }

    /// Doubles the wait before the next dial. Checks of one URL that ran side
    /// by side count as one failure.
    pub(crate) fn failed(&self, web_base_url: &str) {
        let now = Instant::now();
        let mut map = self.inner.write().expect("backoff lock poisoned");
        let failures = map.entry(dial_key(web_base_url)).or_insert(Failures {
            count: 0,
            retry_at: now,
        });
        if now < failures.retry_at {
            return;
        }
        failures.retry_at = now + FIRST_WAIT.saturating_mul(1 << failures.count.min(8)).min(MAX_WAIT);
        failures.count = failures.count.saturating_add(1);
        if map.len() > MAX_URLS
            && let Some(url) = map.iter().min_by_key(|(_, f)| f.retry_at).map(|(url, _)| url.clone())
        {
            map.remove(&url);
        }
    }

    /// Forgets the URLs nobody has asked about since their wait ended.
    pub(crate) fn expire(&self) {
        let now = Instant::now();
        self.inner
            .write()
            .expect("backoff lock poisoned")
            .retain(|_, f| now < f.retry_at + MAX_WAIT);
    }
}

/// One spelling per address a dial of `web_base_url` reaches.
pub(crate) fn dial_key(web_base_url: &str) -> String {
    let url = web_base_url.trim();
    reqwest::Url::parse(url)
        .map_or_else(|_| url.to_string(), String::from)
        .trim_end_matches('/')
        .to_string()
}
