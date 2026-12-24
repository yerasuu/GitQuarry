//! Merge-request messages — `domain::merge_request` and the review/comment
//! checks it shares no other domain needs.

use super::super::{Locale, msg};

msg!(
    /// No `MergeRequestMeta` exists for `number` in this repo — confirmed
    /// duplicated across `domain::merge_request::{get, transition, add_comment}`.
    merge_request_not_found(number: u64) {
        Locale::Es => "no existe el merge request #{number}",
        Locale::En => "no merge request #{number} exists",
    }
);

msg!(
    /// `domain::merge_request::merge` refusing a fast-forward: the target
    /// branch moved on, so no pointer move expresses the merge any more.
    merge_request_not_fast_forwardable(branch: &str) {
        Locale::Es => "no se puede avanzar {branch} sin crear un commit: la rama ha divergido, usa merge, squash o rebase",
        Locale::En => "can't fast-forward {branch} without creating a commit: the branch has diverged, use merge, squash or rebase",
    }
);

msg!(
    /// `domain::merge_request::transition`: the MR's current status doesn't
    /// allow the requested move (e.g. reopening a merged MR, closing an
    /// already-closed one).
    merge_request_wrong_status() {
        Locale::Es => "este merge request no esta en un estado valido para esa accion",
        Locale::En => "this merge request isn't in a valid status for that action",
    }
);

msg!(
    /// `domain::merge_request::create`: a cross-repo MR's `source_repo` isn't
    /// actually a fork of the target repo (`RepoConfig::forked_from` doesn't
    /// point back at it) — cross-repo MRs are only allowed fork -> upstream,
    /// never between two unrelated repos.
    source_repo_not_a_fork() {
        Locale::Es => "el repo origen no es un fork de este repo",
        Locale::En => "the source repo isn't a fork of this repo",
    }
);

msg!(
    /// `domain::merge_request::create`: `branch` isn't in the manifest this
    /// server read. A push writes `refs.json` from the hook's own process,
    /// so a server's backend cache can serve the pre-push copy until its
    /// `resilience.cache.ttl` runs out: a branch pushed moments ago may not
    /// be visible yet, and a retry finds it.
    merge_request_branch_not_found(branch: &str) {
        Locale::Es => "'{branch}' no es una rama de este repo; si se acaba de subir, puede que este servidor aun no la vea: reintentalo en unos segundos",
        Locale::En => "'{branch}' isn't a branch of this repo; if it was just pushed, this server may not see it yet: retry in a few seconds",
    }
);

msg!(
    /// `domain::merge_request::create`: source and target are the same branch
    /// of the same repo.
    merge_request_into_itself(branch: &str) {
        Locale::Es => "no se puede fusionar '{branch}' en si misma: elige otra rama de origen o de destino",
        Locale::En => "can't merge '{branch}' into itself: pick another source or target branch",
    }
);

msg!(
    /// `domain::merge_request::merge`: the MR is still a draft — flip it
    /// with `domain::merge_request::mark_ready` before merging.
    merge_request_is_draft() {
        Locale::Es => "este merge request todavia es un borrador",
        Locale::En => "this merge request is still a draft",
    }
);

msg!(
    /// `domain::merge_request::merge`: at least one reviewer's *latest*
    /// verdict that counts (`domain::merge_request::counted_reviews`) is
    /// `ChangesRequested` — merging is blocked until they either submit a
    /// new verdict or the requested changes land.
    merge_request_changes_requested_pending() {
        Locale::Es => "hay cambios pedidos sin resolver en este merge request",
        Locale::En => "this merge request has unresolved requested changes",
    }
);

msg!(
    /// `domain::merge_request::merge`, via `missing_required_reviewers`:
    /// `names` is a comma-separated list of usernames who still haven't
    /// approved but are required to, either by `RepoConfig::required_reviewers`
    /// or by `CODEOWNERS` for a path this MR touches.
    merge_request_missing_required_reviewers(names: &str) {
        Locale::Es => "falta la aprobacion de: {names}",
        Locale::En => "still missing approval from: {names}",
    }
);

msg!(
    /// `merge_request_missing_required_reviewers` and all that can follow it,
    /// for a federation peer: names nobody.
    merge_request_missing_required_approvals() {
        Locale::Es => "faltan aprobaciones obligatorias en este merge request",
        Locale::En => "this merge request is missing required approvals",
    }
);

msg!(
    /// Follows `merge_request_missing_required_reviewers` when some of those
    /// names lost their grant on the repo, or were left as guests, after being required: on a private
    /// repo they can't open the merge request to approve it, so waiting for
    /// them never ends.
    required_reviewers_without_grant(names: &str) {
        Locale::Es => "sin acceso concedido en este repo: {names} (el rol guest no basta; un maintainer puede quitarlos en los ajustes del repo, reviewers requeridos)",
        Locale::En => "without access granted on this repo: {names} (the guest role isn't enough; a maintainer can remove them in the repo's settings, required reviewers)",
    }
);

msg!(
    /// Follows `merge_request_missing_required_reviewers` when someone named
    /// there did approve but holds no grant on the repo, or only as guest: the page still shows
    /// that review, so the refusal says why it isn't enough.
    merge_request_approvals_without_grant(names: &str) {
        Locale::Es => "no cuentan las aprobaciones de guests ni de quien no tiene acceso concedido en este repo: {names}",
        Locale::En => "approvals from guests and from people without access granted on this repo don't count: {names}",
    }
);

msg!(
    /// Follows `merge_request_missing_required_reviewers` when `CODEOWNERS`
    /// asks for people whose approval wouldn't count. Says the same for a name
    /// with no account, so writing one there can't probe usernames.
    merge_request_codeowners_without_grant(branch: &str, names: &str) {
        Locale::Es => "el CODEOWNERS de '{branch}' pide la aprobación de quien no tiene acceso concedido en este repo: {names} (dales un rol por encima de guest o cambia ese archivo)",
        Locale::En => "CODEOWNERS on '{branch}' asks for approval from people without access granted on this repo: {names} (grant them a role above guest or change that file)",
    }
);

msg!(
    /// `domain::merge_request::merge`: the fork a cross-fork merge request
    /// comes from is deleted (it can still be restored until it is purged) or
    /// lost its `config.json`.
    merge_request_source_repo_gone() {
        Locale::Es => "el repo de origen de este merge request ya no existe, así que no se puede fusionar",
        Locale::En => "the source repo of this merge request no longer exists, so it can't be merged",
    }
);

msg!(
    /// `domain::merge_request::merge`, via `codeowners_rules`: the target
    /// branch's `CODEOWNERS` is a symlink, which is never followed.
    merge_request_codeowners_is_symlink(branch: &str) {
        Locale::Es => "el CODEOWNERS de '{branch}' es un enlace simbolico, asi que no se sabe quien debe aprobar: reemplazalo por un archivo normal con un push a esa rama",
        Locale::En => "CODEOWNERS on '{branch}' is a symlink, so its required reviewers can't be known: replace it with a regular file by pushing to that branch",
    }
);

msg!(
    /// `domain::merge_request::merge`, via `codeowners_rules`: the target
    /// branch's `CODEOWNERS` is over the size that is read.
    merge_request_codeowners_too_large(branch: &str, max_mib: u64) {
        Locale::Es => "el CODEOWNERS de '{branch}' supera los {max_mib} MiB, asi que no se sabe quien debe aprobar: achicalo con un push a esa rama",
        Locale::En => "CODEOWNERS on '{branch}' is over {max_mib} MiB, so its required reviewers can't be known: shorten it by pushing to that branch",
    }
);

msg!(
    /// `domain::merge_request::merge`, via `codeowners_rules`: the target
    /// branch's `CODEOWNERS` has more rules than are matched.
    merge_request_codeowners_too_many_rules(branch: &str, max_rules: usize) {
        Locale::Es => "el CODEOWNERS de '{branch}' tiene más de {max_rules} reglas, así que no se comprueba quién debe aprobar: redúcelo con un push a esa rama",
        Locale::En => "CODEOWNERS on '{branch}' has over {max_rules} rules, so its required reviewers aren't checked: shorten it by pushing to that branch",
    }
);

msg!(
    /// `domain::merge_request::edit_metadata`: a submitted reviewer username
    /// isn't an account with a grant on the repo. Says the same for a missing
    /// account and an ungranted one, so the field can't probe usernames; same
    /// check as `invalid_assignee`, worded for the reviewers field.
    invalid_reviewer(username: &str) {
        Locale::Es => "\"{username}\" no se puede pedir como revisor en este repo",
        Locale::En => "\"{username}\" can't be requested as a reviewer on this repo",
    }
);

msg!(
    /// `domain::merge_request::add_line_comment`: the submitted anchor has no
    /// path, or a line number of 0 (line numbers are 1-based) — a hand-rolled
    /// POST, since every form that offers a line comment fills both in.
    invalid_comment_anchor() {
        Locale::Es => "el comentario no apunta a una linea valida del diff",
        Locale::En => "the comment doesn't point at a valid diff line",
    }
);

msg!(
    /// `domain::merge_request::add_review`: an MR's own author submitting an
    /// approval or a change request on it. Reviewing your own work isn't a
    /// signal, so only the neutral `Commented` verdict is allowed there.
    cannot_review_own_merge_request() {
        Locale::Es => "no podes aprobar ni pedir cambios en tu propio merge request",
        Locale::En => "you can't approve or request changes on your own merge request",
    }
);

msg!(
    /// `domain::merge_request::add_review`: the source branch moved after
    /// the page the reviewer submitted from was rendered, so what they
    /// reviewed is no longer what would be merged.
    review_of_outdated_head() {
        Locale::Es => "la rama origen cambio desde que cargaste la pagina: recarga y revisa el codigo actual",
        Locale::En => "the source branch changed since you loaded the page: reload and review the current code",
    }
);

msg!(
    /// Editing a comment is strictly author-only, no override at all.
    /// Deleting one is author-only too *unless* the actor is `Developer`+ on
    /// the repo (`domain::issue::delete_comment`'s own `is_moderator`
    /// param) — moderating someone else's abusive comment away is different
    /// from silently rewriting it. Shared between
    /// `domain::issue::{edit_comment, delete_comment}` and
    /// `domain::merge_request`'s own equivalents.
    not_comment_author() {
        Locale::Es => "solo quien escribio el comentario puede editarlo o borrarlo",
        Locale::En => "only the comment's own author can edit or delete it",
    }
);

msg!(
    /// An MR was submitted with no title and its source branch's tip commit
    /// has no subject either, so there is nothing to name it with — see
    /// `gitquarry_core::domain::merge_request::resolve_title_and_description`.
    merge_request_needs_a_title() {
        Locale::Es => "el merge request necesita un titulo, y el ultimo commit de la rama no tiene asunto",
        Locale::En => "the merge request needs a title, and the branch's last commit has no subject",
    }
);
