//! Finding the group of a path or a uid that a request sent, for whoever may not
//! be told that there is one: a refusal takes the same reads
//! ([`EvenReads`]) and has the same answer whether the group is hidden,
//! damaged or not there.

use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::Group;
use crate::storage::even_reads::EvenReads;
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::without_contents;

/// The groups on the way to `path`, outermost first and those that don't exist left
/// out, if `sees` them. `sees` is asked with whatever there is, so it has to check that
/// the last one is `path` where that matters.
///
/// `sees_all` is for whoever sees every group, and so waits for nothing and gets the
/// error of a damaged one.
///
/// # Errors
///
/// The bucket didn't answer, or with `sees_all`, a group can't be read.
pub async fn chain_at(
    ctx: &AppContext,
    path: &str,
    sees_all: bool,
    sees: impl FnOnce(&[Group]) -> bool,
) -> Result<Option<Vec<Group>>> {
    let reads = EvenReads::new(ctx);
    let chain = access::ancestor_group_chain(reads.backend(), &ctx.cipher, path);
    let chain = reads.read(chain).await?;
    if sees_all {
        return chain.map(|chain| sees(&chain).then_some(chain));
    }
    let chain = readable(chain);
    if let Some(chain) = chain.filter(|chain| sees(chain)) {
        return Ok(Some(chain));
    }
    let levels = access::ancestor_group_names(path).len();
    reads.fill(levels, levels).await?;
    Ok(None)
}

/// The group `uid` and those it is inside, outermost first and by its name alone, if
/// `sees` them.
///
/// # Errors
///
/// As [`chain_at`].
pub async fn chain_of(
    ctx: &AppContext,
    uid: &Uid,
    sees_all: bool,
    sees: impl FnOnce(&[Group]) -> bool,
) -> Result<Option<Vec<Group>>> {
    let mut reads = EvenReads::new(ctx);
    let group = access::resolve_group_uid(reads.backend(), &ctx.cipher, uid);
    let group = reads.read(group).await?;
    let group = if sees_all { group? } else { readable(group).flatten() };
    if let Some(group) = group {
        reads.read_groups(&group.name).await?;
        let chain = access::ancestor_group_chain(ctx.backend().as_ref(), &ctx.cipher, &group.name).await;
        let chain = if sees_all { Some(chain?) } else { readable(chain) };
        let is_it = |chain: &[Group]| chain.last().is_some_and(|last| last.uid == *uid);
        if let Some(chain) = chain.filter(|chain| is_it(chain) && sees(chain)) {
            return Ok(Some(chain));
        }
    }
    if !sees_all {
        reads.fill_groups().await?;
        // An index entry and the record it leads to.
        reads.fill(2, 1).await?;
    }
    Ok(None)
}

/// `read` with a damaged record as nothing: its error would say that there is a group.
fn readable<T>(read: Result<T>) -> Option<T> {
    read.inspect_err(|e| {
        tracing::error!(
            target: "gitquarry::auth",
            error = %without_contents(e),
            "a damaged group is answered as one that doesn't exist"
        );
    })
    .ok()
}
