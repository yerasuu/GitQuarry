use serde::de::{Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// A public repo's metadata as handed to a peer — unifies what used to be
/// two near-identical structs (one serialized by `/_api/repos`, one
/// deserialized by the federation refresh client fetching it from a peer).
/// No `default_branch`/`updated_at`: `RepoConfig` doesn't actually store
/// either (`default_branch` lives in the git ref data itself, `updated_at`
/// isn't tracked anywhere), so this only serializes fields that are real
/// today rather than fabricating placeholders for the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoSummary {
    pub name: String,
    pub description: Option<String>,
    /// Only the first [`Self::MAX_TOPICS`] in order are read.
    #[serde(default, deserialize_with = "first_topics")]
    pub topics: BTreeSet<String>,
    #[serde(default)]
    pub star_count: u32,
    #[serde(default)]
    pub fork_count: u32,
}

impl RepoSummary {
    pub const MAX_TOPICS: usize = 20;
}

/// Drops the excess as it arrives: an entry from a peer can list as many
/// topics as fit its response, at several times that size in memory.
fn first_topics<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeSet<String>, D::Error> {
    struct First;

    impl<'de> Visitor<'de> for First {
        type Value = BTreeSet<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut topics = BTreeSet::new();
            while let Some(topic) = seq.next_element()? {
                topics.insert(topic);
                if topics.len() > RepoSummary::MAX_TOPICS {
                    topics.pop_last();
                }
            }
            Ok(topics)
        }
    }

    deserializer.deserialize_seq(First)
}
