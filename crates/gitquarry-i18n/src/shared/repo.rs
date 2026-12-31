//! Repo-domain messages: existence/branch/tag/permission/query-param checks —
//! reused across `domain::repo`, `webui::repo::*`, `webui::repo_settings`, `webui::fork`.

use super::super::{Locale, msg};

msg!(
    /// A repo name that doesn't resolve to any existing repo — confirmed
    /// duplicated verbatim across `auth::domain::user::{parse_repos_field,set_repo_perm}`, `webui::fork`,
    /// `webui::repo::releases`, `auth::web::favorites`.
    repo_not_found(repo: &str) {
        Locale::Es => "repo '{repo}' no existe",
        Locale::En => "repo '{repo}' doesn't exist",
    }
);

msg!(
    /// Placeholder for a uid-keyed repo reference (`User::repos`) whose
    /// `RepoConfig` no longer resolves — single call site
    /// (`auth::web::users::render_user`).
    repo_deleted() {
        Locale::Es => "(repo eliminado)",
        Locale::En => "(deleted repo)",
    }
);

msg!(
    /// `branch` isn't one of the repo's actual branches — confirmed
    /// duplicated verbatim across `domain::repo::{set_default_branch,
    /// set_protected_branches}`.
    not_a_branch(branch: &str) {
        Locale::Es => "'{branch}' no es una rama de este repo",
        Locale::En => "'{branch}' isn't a branch of this repo",
    }
);

msg!(
    /// `tag` isn't one of the repo's actual tags — confirmed duplicated
    /// verbatim across `domain::repo::set_protected_tags`,
    /// `domain::release::create`.
    not_a_tag(tag: &str) {
        Locale::Es => "'{tag}' no es un tag de este repo",
        Locale::En => "'{tag}' isn't a tag of this repo",
    }
);

msg!(
    /// `tag` already names a ref in this repo — `domain::repo::create_tag`.
    tag_already_exists(tag: &str) {
        Locale::Es => "ya existe una referencia '{tag}' en este repo",
        Locale::En => "a ref named '{tag}' already exists in this repo",
    }
);

msg!(
    /// `domain::repo::create_tag` when a purge took the repo away meanwhile.
    repo_purged_meanwhile() {
        Locale::Es => "el repo se ha eliminado mientras se creaba el tag",
        Locale::En => "the repo was deleted while the tag was being created",
    }
);

msg!(
    /// `domain::repo::create_tag`: git keeps `v1` and `v1/rc1` as a file and
    /// a directory of the same name, so only one of them can exist.
    tag_nested_in_another(tag: &str, other: &str) {
        Locale::Es => "la etiqueta '{tag}' no puede existir junto a '{other}': el nombre de una está dentro del de la otra",
        Locale::En => "tag '{tag}' can't exist next to '{other}': one is inside the name of the other",
    }
);

msg!(
    /// `domain::repo::delete_tag`: rejects deleting a protected tag, same
    /// invariant `mirror::hook::check_protected` enforces at push time.
    protected_tag_cannot_be_deleted(tag: &str) {
        Locale::Es => "'{tag}' es una etiqueta protegida y no puede eliminarse",
        Locale::En => "'{tag}' is a protected tag and can't be deleted",
    }
);

msg!(
    /// `domain::repo::create_tag`: a protected name that is still free is for
    /// whoever may push to it, as in a `git push`.
    protected_tag_is_for_owners(tag: &str) {
        Locale::Es => "'{tag}' es una etiqueta protegida y solo puede crearla un propietario",
        Locale::En => "'{tag}' is a protected tag and only an owner can create it",
    }
);

msg!(
    /// As [`protected_tag_is_for_owners`], for an owner who acts by a token
    /// with a lower ceiling.
    protected_tag_needs_owner_token(tag: &str) {
        Locale::Es => "'{tag}' es una etiqueta protegida: solo puede crearla un propietario, y el tope de este token es menor",
        Locale::En => "'{tag}' is a protected tag: only an owner can create it, and this token's ceiling is lower",
    }
);

msg!(
    /// `domain::repo::TagHasRelease`: a tag can't be deleted while its
    /// release exists (decision #278), so the release goes first.
    tag_has_release(tag: &str) {
        Locale::Es => "la etiqueta '{tag}' tiene un lanzamiento; elimina antes el lanzamiento",
        Locale::En => "tag '{tag}' has a release; delete the release first",
    }
);

msg!(
    /// `domain::repo::delete_branch`: unconditional, same "no owner bypass"
    /// shape as [`protected_tag_cannot_be_deleted`] — the nuanced
    /// owners-can-still-force-push exception `mirror::RefActor`
    /// applies at the git-push layer doesn't carry over to this button.
    protected_branch_cannot_be_deleted(branch: &str) {
        Locale::Es => "'{branch}' es una rama protegida y no puede eliminarse",
        Locale::En => "'{branch}' is a protected branch and can't be deleted",
    }
);

msg!(
    /// `domain::repo::delete_branch`: the repo's `Manifest::head` can't be
    /// removed out from under it — same "pick a new one first" requirement
    /// GitHub/Forgejo both enforce on their own default branch.
    default_branch_cannot_be_deleted(branch: &str) {
        Locale::Es => "'{branch}' es la rama por defecto y no puede eliminarse",
        Locale::En => "'{branch}' is the default branch and can't be deleted",
    }
);

msg!(
    /// A downloadable `git archive` of a rev, gzipped-tar form — the summary
    /// tab's own `rev` and a release's tag both link here (`repo_link(...,
    /// "snapshot", rev).fmt("tar.gz")`), same message either way.
    snapshot_tar_gz() {
        Locale::Es => "instantánea .tar.gz",
        Locale::En => "snapshot .tar.gz",
    }
);

msg!(
    /// Same as [`snapshot_tar_gz`], zip form.
    snapshot_zip() {
        Locale::Es => "instantánea .zip",
        Locale::En => "snapshot .zip",
    }
);

msg!(
    /// A typed repo name that slugifies to nothing (only punctuation or
    /// whitespace), so there's no path to put the repo at.
    repo_name_needs_alnum() {
        Locale::Es => "el nombre tiene que tener al menos una letra o un dígito.",
        Locale::En => "name must contain at least one letter or digit.",
    }
);

msg!(
    /// A destination repo name already claimed by a live repo — confirmed
    /// duplicated verbatim across `webui::fork`, `webui::repo_settings` (move).
    repo_already_exists_at(name: &str) {
        Locale::Es => "ya existe un repo en '{name}'",
        Locale::En => "there's already a repo at '{name}'",
    }
);

msg!(
    /// A repo-name collision on the *destination* of a move/fork, when the
    /// destination is literally the same repo it started from — confirmed
    /// duplicated verbatim across `webui::fork`, `webui::repo_settings` (move).
    destination_is_same_repo() {
        Locale::Es => "el destino es el mismo repo",
        Locale::En => "the destination is the same repo",
    }
);

msg!(
    /// `fork`'s post-copy existence check failed — single call site,
    /// converted since its only caller (`webui::fork`) already resolves a
    /// `Locale`.
    copy_seems_to_have_failed() {
        Locale::Es => "la copia parece haber fallado, reintenta",
        Locale::En => "the copy seems to have failed, try again",
    }
);

msg!(
    /// `domain::repo::create_from_template`: the named source repo exists
    /// but never opted into `RepoConfig::is_template` — use `webui::fork`
    /// instead if the intent is a real fork, not a template.
    repo_not_a_template() {
        Locale::Es => "ese repo no está marcado como plantilla",
        Locale::En => "that repo isn't marked as a template",
    }
);

msg!(
    /// Same fact as [`repo_not_found`] but the "en el bucket" phrasing
    /// three admin-page 404s (`webui::repo_settings`, `webui::repo::mod`'s
    /// summary/settings-tab dispatch) use verbatim — kept as its own key
    /// rather than merged into `repo_not_found`: the extra words are a
    /// deliberate wording choice for those specific pages, not incidental
    /// drift to collapse away.
    repo_not_found_in_bucket(repo: &str) {
        Locale::Es => "repo '{repo}' no existe en el bucket",
        Locale::En => "repo '{repo}' doesn't exist in the bucket",
    }
);

msg!(
    /// A raw-export route (`webui::raw`) hitting a repo with nothing
    /// pushed yet: there's no HEAD to default to, so it 404s instead of
    /// the HTML views' `empty_repo_body` fallback — a raw response has
    /// nothing sensible to render for "empty".
    repo_has_no_commits(repo: &str) {
        Locale::Es => "repo '{repo}' no tiene commits todavía",
        Locale::En => "repo '{repo}' has no commits yet",
    }
);

msg!(
    /// `webui::fork::handler_fork_post`: the target namespace isn't the
    /// user's own username, nor a group they own/admin.
    invalid_namespace(namespace: &str) {
        Locale::Es => "namespace inválido: '{namespace}' no es tuyo ni un grupo que administres",
        Locale::En => "invalid namespace: '{namespace}' isn't yours nor a group you manage",
    }
);

msg!(
    /// `webui::repo_settings::handler_repo_conf_post`'s `delete_repo`
    /// confirmation: the typed name doesn't match the repo's own.
    type_name_to_confirm_deletion(name: &str) {
        Locale::Es => "escribí '{name}' exacto para confirmar el borrado",
        Locale::En => "type '{name}' exactly to confirm deletion",
    }
);

msg!(
    /// `webui::repo_settings::move_repo`'s confirmation: same shape as
    /// `type_name_to_confirm_deletion` but for a move, not a
    /// delete — kept as its own key rather than a shared "action" param so
    /// each locale's own `format!` stays independent, per this module's
    /// own doc comment.
    type_name_to_confirm_move(name: &str) {
        Locale::Es => "escribí '{name}' exacto para confirmar el movimiento",
        Locale::En => "type '{name}' exactly to confirm the move",
    }
);

msg!(
    /// `webui::repo_settings::move_repo`: `domain::repo::transfer_target`
    /// refused `new_namespace`. One text whether it exists or not, so the
    /// refusal doesn't reveal which namespaces do.
    move_target_not_allowed(namespace: &str) {
        Locale::Es => "no puedes mover el repo a '{namespace}': tiene que ser tu propio namespace o un grupo que gestiones",
        Locale::En => "you can't move the repo to '{namespace}': it must be your own namespace or a group you manage",
    }
);

msg!(
    /// `domain::repo::MoveOverQuota`: the moved repo doesn't fit in what is
    /// left of the destination owner's storage quota. Names only the repo's
    /// own size: the destination's usage and limit aren't the actor's to see.
    move_over_quota(repo_bytes: u64) {
        Locale::Es => "el repo ({repo_bytes} bytes) no cabe en la cuota de almacenamiento del namespace de destino",
        Locale::En => "the repo ({repo_bytes} bytes) doesn't fit in the destination namespace's storage quota",
    }
);

msg!(
    /// `owner_quota::OverQuota` for a fork or a repo from a template, shown to
    /// someone who controls the destination namespace.
    copy_over_quota(used: u64, limit: u64) {
        Locale::Es => "la copia no cabe en la cuota de almacenamiento del namespace de destino ({used} de {limit} bytes ocupados, contando las copias en curso)",
        Locale::En => "the copy doesn't fit in the destination namespace's storage quota ({used} of {limit} bytes taken, copies in progress included)",
    }
);

msg!(
    /// `repo_quota::TooManyRepos`, for a repo created in or moved to
    /// `account`, a user or a top-level group.
    too_many_repos(account: &str, limit: u32) {
        Locale::Es => "'{account}' ha llegado al límite de {limit} repos por usuario o grupo principal de esta instancia (cuentan los de sus subgrupos, los que se están creando y los eliminados que aún no se han purgado)",
        Locale::En => "'{account}' has reached this instance's limit of {limit} repos per user or top-level group (those in its subgroups, being created, or deleted and not purged yet all count)",
    }
);

msg!(
    /// `copy_slots::TooManyCopies`: a fork or a repo from a template waited
    /// for its turn and didn't get one.
    too_many_copies() {
        Locale::Es => "hay demasiadas copias de repos en curso, tuyas o de otros: prueba de nuevo cuando termine alguna",
        Locale::En => "too many repo copies are running, yours or other people's: try again when one ends",
    }
);

msg!(
    /// `webui::repo_settings::move_repo`: `domain::repo::can_move_out_of`
    /// refused the repo's own namespace, which the actor already sees in
    /// the repo's name. Checked before the destination, so it says nothing
    /// about `new_namespace`.
    move_out_not_allowed(namespace: &str) {
        Locale::Es => "no puedes sacar el repo de '{namespace}': hace falta gestionar ese namespace; dentro de él sí puedes renombrarlo",
        Locale::En => "you can't move the repo out of '{namespace}': that takes managing the namespace; you can still rename it inside it",
    }
);

msg!(
    /// `webui::repo::releases::require_write_target`: `me`'s effective
    /// permission on the repo is below `Write` — shared by every release
    /// mutation (create/edit/delete/asset upload/asset delete), all of
    /// which funnel through this one check.
    write_permission_required() {
        Locale::Es => "necesitas permiso de escritura sobre este repo",
        Locale::En => "you need write permission on this repo",
    }
);

msg!(
    /// A change to what an archived repo holds, archived already or while the
    /// change was being made.
    repo_is_archived() {
        Locale::Es => "el repo está archivado y es de solo lectura: desarchívalo primero",
        Locale::En => "the repo is archived and read-only: unarchive it first",
    }
);

msg!(
    /// `webui::error`: a write that took a while found its repo deleted, or
    /// out of the actor's sight, right before publishing.
    write_lost_repo() {
        Locale::Es => "no se ha escrito nada: el repo ya no existe",
        Locale::En => "nothing was written: the repo no longer exists",
    }
);

msg!(
    /// `webui::error`: the same, for a session or an account that ended.
    write_lost_session() {
        Locale::Es => "no se ha escrito nada: tu sesión terminó antes de acabar",
        Locale::En => "nothing was written: your session ended before it finished",
    }
);

msg!(
    /// `webui::error`: the same, for a permission taken away meanwhile, or one
    /// that couldn't be read again.
    write_lost_permission() {
        Locale::Es => "no se ha escrito nada: no se ha podido confirmar que sigas teniendo permiso",
        Locale::En => "nothing was written: your permission could not be confirmed again",
    }
);

msg!(
    /// `webui::repo::writable_repo`: a write, or a copy, of a
    /// soft-deleted repo. Only for someone who may know it exists (an admin);
    /// everyone else gets [`repo_not_found`].
    repo_is_deleted(repo: &str) {
        Locale::Es => "el repo '{repo}' está borrado: restáuralo primero",
        Locale::En => "repo '{repo}' is deleted: restore it first",
    }
);

msg!(
    /// A restore or a purge of a repo that somebody restored meanwhile.
    repo_not_deleted(repo: &str) {
        Locale::Es => "el repo '{repo}' no está borrado",
        Locale::En => "repo '{repo}' isn't deleted",
    }
);

msg!(
    /// A restore of a repo whose contents are already being wiped.
    repo_being_purged(repo: &str) {
        Locale::Es => "el repo '{repo}' se está purgando y ya no se puede restaurar",
        Locale::En => "repo '{repo}' is being purged and can't be restored any more",
    }
);

msg!(
    /// `webui::repo_settings::require_repo_authority`: the actor has some
    /// permission on this repo but not enough for the action attempted
    /// (below `Maintainer` for settings, below `Owner` for delete/transfer/
    /// membership) — distinct from `account_is_not_admin`, since this actor
    /// isn't necessarily lacking global admin, just this repo's tier.
    insufficient_repo_permission() {
        Locale::Es => "tu permiso sobre este repo no alcanza para esta acción",
        Locale::En => "your permission on this repo isn't enough for this action",
    }
);

msg!(
    /// `webui::repo::require_sha`: the `?sha=` query param a `commit`/
    /// `patch`/`rawdiff` view needs wasn't present at all.
    missing_sha_param() {
        Locale::Es => "falta ?sha=",
        Locale::En => "missing ?sha=",
    }
);

msg!(
    /// `webui::repo::require_tag`: the `?tag=` query param a `release`/
    /// `release_asset` view needs wasn't present at all.
    missing_tag_param() {
        Locale::Es => "falta ?tag=",
        Locale::En => "missing ?tag=",
    }
);

msg!(
    /// `webui::repo::require_number`: the `?number=` query param the `merge`
    /// view needs wasn't present, or wasn't a valid MR number.
    missing_number_param() {
        Locale::Es => "falta o es inválido ?number=",
        Locale::En => "missing or invalid ?number=",
    }
);

msg!(
    /// `webui::repo::require_filename`: the `?filename=` query param a
    /// `release_asset` view needs wasn't present at all.
    missing_filename_param() {
        Locale::Es => "falta ?filename=",
        Locale::En => "missing ?filename=",
    }
);

msg!(
    /// `webui::repo::handler_repo`'s `compare` view: the `?base=` query
    /// param wasn't present at all.
    missing_base_param() {
        Locale::Es => "falta ?base=",
        Locale::En => "missing ?base=",
    }
);

msg!(
    /// `webui::repo::handler_repo`'s `compare` view: the `?head=` query
    /// param wasn't present at all.
    missing_head_param() {
        Locale::Es => "falta ?head=",
        Locale::En => "missing ?head=",
    }
);

msg!(
    /// `webui::repo::handler_repo`'s `blame` view: `?path=` was empty — blame
    /// is inherently per-file, unlike `log`'s optional path filter.
    blame_requires_path() {
        Locale::Es => "blame necesita ?path=",
        Locale::En => "blame needs ?path=",
    }
);

msg!(
    /// `webui::repo::handler_repo`'s final `match view` arm — a `?view=`
    /// value that doesn't name any view this handler knows.
    unknown_view(other: &str) {
        Locale::Es => "view desconocida: {other}",
        Locale::En => "unknown view: {other}",
    }
);

msg!(
    /// `domain::issue::edit`: a submitted label name isn't in the repo's
    /// own `RepoConfig.labels` vocabulary.
    unknown_label(name: &str) {
        Locale::Es => "no existe la etiqueta \"{name}\" en este repo",
        Locale::En => "no such label \"{name}\" on this repo",
    }
);

msg!(
    /// `domain::merge_request::edit_metadata` and
    /// `domain::repo::set_required_reviewers`: a submitted username isn't an
    /// account with a grant on the repo. Says the same for a missing account
    /// and an ungranted one, so the field can't probe usernames.
    invalid_assignee(username: &str) {
        Locale::Es => "\"{username}\" no se puede asignar en este repo",
        Locale::En => "\"{username}\" can't be assigned on this repo",
    }
);
