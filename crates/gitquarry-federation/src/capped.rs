//! Lists read from another instance. [`crate::instance_client::MAX_PEER_RESPONSE_BYTES`]
//! bounds their bytes, not what entries of a few bytes each take once built,
//! so the count is capped while they are read.

use serde::de::{Deserialize, Deserializer, IgnoredAny, SeqAccess, Visitor};
use std::fmt;
use std::marker::PhantomData;

/// The first `MAX` entries of a list. What is past them is parsed without
/// being held.
pub(crate) struct Capped<T, const MAX: usize> {
    pub(crate) items: Vec<T>,
    pub(crate) over: bool,
}

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for Capped<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries<T, const MAX: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for Entries<T, MAX> {
            type Value = Capped<T, MAX>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while items.len() < MAX {
                    match seq.next_element()? {
                        Some(item) => items.push(item),
                        None => return Ok(Capped { items, over: false }),
                    }
                }
                let mut over = false;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    over = true;
                }
                Ok(Capped { items, over })
            }
        }

        deserializer.deserialize_seq(Entries(PhantomData))
    }
}

/// For a field where what is past `MAX` is simply not looked at.
pub(crate) fn first<'de, T: Deserialize<'de>, D: Deserializer<'de>, const MAX: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Capped::<T, MAX>::deserialize(deserializer).map(|list| list.items)
}
