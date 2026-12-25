use crate::app::AppContext;
use crate::events::{Consumer, MergeRequestAction, RepoEvent};
use crate::storage::merge_requests::{self, MrStatus};
use crate::storage::settings;
use crate::storage::uid::Uid;
use gitquarry_wire::without_contents;
use std::sync::Arc;
use tracing::warn;

/// The bus consumer that turns every [`RepoEvent::Push`] into one
/// [`MergeRequestAction::SourceMoved`] per open merge request whose source
/// branch the push moved, naming the pusher and the new head. Those merge
/// requests live on the pushed repo itself and, when it is a fork, on its
/// parent, where cross-fork ones are stored. A deleted branch raises
/// nothing, and neither do closed or merged merge requests, nor one whose
/// record can't be parsed, which the log names. Register it
/// once per [`AppContext`], or each event goes out once per registration.
pub fn source_push_consumer(ctx: Arc<AppContext>) -> Consumer {
    Arc::new(move |event| {
        let RepoEvent::Push { repo_uid, refs, pusher } = event else {
            return;
        };
        let moved: Vec<(String, String)> = refs
            .into_iter()
            .filter_map(|update| Some((update.refname.strip_prefix("refs/heads/")?.to_string(), update.new?)))
            .collect();
        if moved.is_empty() {
            return;
        }
        let task_ctx = Arc::clone(&ctx);
        ctx.shutdown
            .spawn(async move { emit_updates(&task_ctx, &repo_uid, &moved, pusher.as_deref()).await });
    })
}

async fn emit_updates(ctx: &AppContext, source: &Uid, moved: &[(String, String)], pusher: Option<&str>) {
    let backend = ctx.backend();
    let parent = match settings::get_repo_config(backend.as_ref(), source.as_str(), &ctx.cipher).await {
        Ok((config, _etag)) => config.forked_from,
        Err(e) => {
            warn!(repo = %source, error = %without_contents(&e), "couldn't read a pushed repo's config for merge request events");
            None
        }
    };
    for target in std::iter::once(source).chain(parent.as_ref()) {
        let mrs = match merge_requests::list_readable_merge_requests(&backend, &ctx.cipher, target).await {
            Ok(mrs) => mrs.items,
            Err(e) => {
                warn!(repo = %target, error = %without_contents(&e), "couldn't list merge requests for a push");
                continue;
            }
        };
        for mr in mrs
            .iter()
            .filter(|mr| mr.status == MrStatus::Open && &mr.source_repo == source)
        {
            let Some((_, head)) = moved.iter().find(|(branch, _)| *branch == mr.source_branch) else {
                continue;
            };
            crate::events::emit(
                ctx,
                RepoEvent::MergeRequest {
                    repo_uid: target.clone(),
                    number: mr.number,
                    action: MergeRequestAction::SourceMoved,
                    actor: pusher.map(str::to_string),
                    head_sha: Some(head.clone()),
                    merge_commit_sha: None,
                },
            );
        }
    }
}
