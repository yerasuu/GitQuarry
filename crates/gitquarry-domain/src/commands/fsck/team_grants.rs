//! Repo grants that the `group-members` migration may have made by mistake.
//!
//! It turned each group team that covered only some repos into a grant of its
//! members' own on each of them, and nothing in a grant says where it came
//! from. Two kinds of repo should be looked at:
//!
//! - One with no `config.json`. The migration can't tell whether it had left
//!   the group, so its team gets the grant; it opens for nobody until it has a
//!   config again, and then for them too.
//! - One that had left the group before the migration ran. Up to 0.7 the team
//!   got the grant all the same, and so back into a repo it had lost. Only the
//!   audit trail tells that the repo was moved, and that somebody gave a grant
//!   by hand, which is then no mistake.
//!
//! Never changes anything: only someone who knows the people can tell whether
//! a grant is right.

use super::trail;
use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::migrations;
use gitquarry_core::storage::audit::AuditEntry;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, REPOS_PREFIX, list_all_keys, settings};
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, HashMap, HashSet};
use tracing::warn;

const READS_AT_ONCE: usize = 16;

/// The revision whose migration made the grants.
const GROUP_MEMBERS_REVISION: u32 = 1;

type Grants = BTreeMap<Uid, Vec<(String, Permission)>>;

#[derive(Default)]
pub(super) struct TeamGrants {
    on_repos_without_config: Vec<String>,
    on_repos_that_left: Vec<String>,
    unreadable: Vec<String>,
}

impl TeamGrants {
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed. A record that can't be read is
    /// reported instead.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let usernames = access::list_usernames(backend).await?;
        let mut found = TeamGrants::default();
        if usernames.is_empty() {
            return Ok(found);
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        let revision = migrations::ensure_readable(backend, &cipher).await?;
        let grants = found.read_grants(backend, &cipher, &usernames).await;
        let names = found.read_names(backend, &cipher, &grants).await?;
        if revision.version < GROUP_MEMBERS_REVISION {
            return Ok(found);
        }
        let migrated_at = revision
            .applied
            .iter()
            .find(|applied| applied.version == GROUP_MEMBERS_REVISION)
            .map(|applied| applied.at.as_str());
        found
            .look_for_repos_that_left(backend, &cipher, &usernames, &grants, names, migrated_at)
            .await?;
        Ok(found)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.on_repos_without_config.is_empty() && self.on_repos_that_left.is_empty() && self.unreadable.is_empty()
    }

    pub(super) fn report(&self) {
        if !self.on_repos_without_config.is_empty() {
            warn!(
                "permissions on repos without a usable config.json, maybe of a team whose group the repo had left \
                 (they count again once it has a config; see 'gitquarry fsck --help'):"
            );
            for grant in &self.on_repos_without_config {
                warn!("  - {grant}");
            }
        }
        if !self.on_repos_that_left.is_empty() {
            warn!(
                "permissions maybe given by mistake to a team of a group that the repo had left (remove them in the \
                 repo's settings, or save them again there if they are right):"
            );
            for grant in &self.on_repos_that_left {
                warn!("  - {grant}");
            }
        }
        if !self.unreadable.is_empty() {
            warn!("couldn't be read, so the check of team permissions may lack some:");
            for record in &self.unreadable {
                warn!("  - {record}");
            }
        }
    }

    /// Every grant of a user's own, by repo.
    async fn read_grants(&mut self, backend: &dyn Backend, cipher: &Cipher, usernames: &[String]) -> Grants {
        let mut reads = stream::iter(usernames)
            .map(|name| async move { (name, access::get_user(backend, cipher, name).await) })
            .buffered(READS_AT_ONCE);
        let mut grants = Grants::new();
        while let Some((name, read)) = reads.next().await {
            match read {
                Ok((user, _etag)) => {
                    for (repo, tier) in user.into_iter().flat_map(|user| user.repos) {
                        grants.entry(repo).or_default().push((name.clone(), tier));
                    }
                }
                Err(e) => self.unreadable.push(format!("user {name}: {}", without_contents(&e))),
            }
        }
        grants
    }

    /// The names of the repos in `grants`, by name. Reports the grants on those
    /// that have none, unless nothing at all is left of the repo: a purge
    /// leaves its grants behind, and they open nothing.
    async fn read_names(
        &mut self,
        backend: &dyn Backend,
        cipher: &Cipher,
        grants: &Grants,
    ) -> Result<HashMap<String, Uid>> {
        let mut reads = stream::iter(grants)
            .map(|(uid, held)| async move {
                let config = settings::find_repo_config(backend, uid.as_str(), cipher).await;
                (uid, held, config)
            })
            .buffered(READS_AT_ONCE);
        let mut names = HashMap::new();
        while let Some((uid, held, config)) = reads.next().await {
            let name = match config {
                Ok(config) => config.map(|(config, _etag)| config.full_name),
                Err(e) => {
                    self.unreadable
                        .push(format!("config of repo {uid}: {}", without_contents(&e)));
                    continue;
                }
            };
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                names.insert(name, uid.clone());
            } else if !list_all_keys(backend, &format!("{REPOS_PREFIX}/{uid}/"))
                .await?
                .is_empty()
            {
                self.on_repos_without_config.extend(
                    held.iter()
                        .map(|(user, tier)| format!("{user}: {} on repo {uid}", tier_name(*tier))),
                );
            }
        }
        Ok(names)
    }

    async fn look_for_repos_that_left(
        &mut self,
        backend: &dyn Backend,
        cipher: &Cipher,
        usernames: &[String],
        grants: &Grants,
        names: HashMap<String, Uid>,
        migrated_at: Option<&str>,
    ) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let before_migration = |at: &str| migrated_at.is_none_or(|migrated_at| at <= migrated_at);
        let keys = trail::keys(backend).await?;
        let older = keys.partition_point(|key| trail::recorded_at(key).is_some_and(|at| !before_migration(&at)));
        let (newer, older) = keys.split_at(older);
        // Most buckets never had a team, or never moved a repo that early:
        // then the rest of the trail, which only grows, isn't read.
        let older = trail::read(backend, cipher, older, &mut self.unreadable).await;
        if !older.iter().any(|entry| trail::moved_to(entry).is_some()) {
            return Ok(());
        }
        let newer = trail::read(backend, cipher, newer, &mut self.unreadable).await;

        let current: HashMap<Uid, String> = names.iter().map(|(name, uid)| (uid.clone(), name.clone())).collect();
        let mut past = Past::of(names);
        for entry in &newer {
            past.rewind(entry, false);
        }
        for entry in &older {
            past.rewind(entry, true);
        }
        let usernames: HashSet<&str> = usernames.iter().map(String::as_str).collect();
        for (uid, held) in grants {
            let (Some(now), Some(moves)) = (current.get(uid), past.moves.get(uid)) else {
                continue;
            };
            let Some((group, at)) = moves.iter().find_map(|(from, at)| {
                let group = group_left(from, now, &usernames)?;
                Some((group, at))
            }) else {
                continue;
            };
            for (user, tier) in held {
                let by_hand = past.given_by_hand.contains(&(uid.clone(), user.clone()));
                if !by_hand && namespace(now) != Some(user) {
                    self.on_repos_that_left.push(format!(
                        "{user}: {} on {now} (repo {uid}), moved out of {group} on {at}",
                        tier_name(*tier)
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The trail read backwards from what each repo is called now, since its
/// entries name repos and a name changes hands.
struct Past {
    /// Each repo followed, by its name at the point the trail was read back to.
    names: HashMap<String, Uid>,
    /// The name each repo was moved away from before the migration, and when.
    moves: HashMap<Uid, Vec<(String, String)>>,
    /// Who was given or changed a permission on each repo by a person.
    given_by_hand: HashSet<(Uid, String)>,
}

impl Past {
    fn of(names: HashMap<String, Uid>) -> Self {
        Past {
            names,
            moves: HashMap::new(),
            given_by_hand: HashSet::new(),
        }
    }

    /// Must be called with the entries newest first.
    fn rewind(&mut self, entry: &AuditEntry, before_migration: bool) {
        let AuditEntry { at, target, detail, .. } = entry;
        if let Some(to) = trail::moved_to(entry) {
            // Whoever is called `target` later got the name after this move.
            self.names.remove(target);
            if let Some(uid) = self.names.remove(to) {
                if before_migration {
                    let moves = self.moves.entry(uid.clone()).or_default();
                    moves.push((target.clone(), at.clone()));
                }
                self.names.insert(target.clone(), uid);
            }
            return;
        }
        let detail = detail.as_deref().unwrap_or_default();
        let (repo, user) = match entry.action.as_str() {
            "repo.create" | "repo.fork" => {
                self.names.remove(target);
                return;
            }
            // `<user>: <tier>`.
            "repo.set_perm" => (target.as_str(), detail.split(':').next().unwrap_or_default()),
            "user.add_repo_perm" => (detail.trim(), target.as_str()),
            _ => return,
        };
        if let Some(uid) = self.names.get(repo) {
            self.given_by_hand.insert((uid.clone(), user.to_string()));
        }
    }
}

fn namespace(full_name: &str) -> Option<&str> {
    full_name.rsplit_once('/').map(|(namespace, _name)| namespace)
}

/// The group that a repo now called `now` left with the move away from `from`,
/// if `from` was a group's and `now` isn't still under it.
fn group_left<'a>(from: &'a str, now: &str, usernames: &HashSet<&str>) -> Option<&'a str> {
    let group = namespace(from).filter(|group| !usernames.contains(group))?;
    let still_under = access::ancestor_group_names(namespace(now).unwrap_or_default())
        .iter()
        .any(|ancestor| ancestor == group);
    (!still_under).then_some(group)
}

fn tier_name(tier: Permission) -> &'static str {
    match tier {
        Permission::Guest => "guest",
        Permission::Reporter => "reporter",
        Permission::Developer => "developer",
        Permission::Maintainer => "maintainer",
        Permission::Owner => "owner",
    }
}
