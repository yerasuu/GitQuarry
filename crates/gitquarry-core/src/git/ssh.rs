//! Embedded SSH server: one of the two publicly supported transports
//! (alongside [`super::http`], git smart-HTTP) for cloning/pushing via
//! `ssh://`. Requires pubkey auth and enforces per-repo permissions
//! (read/write) stored in the bucket — see [`crate::auth::access`].
//!
//! Doesn't rely on the system's sshd or OS users: everything (host key and
//! authorized keys) lives in the bucket, so identity isn't lost on restart
//! in a fresh container (the server is meant to be dockerized).

use crate::app::{AppContext, REQUEST_BACKEND, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::crypto::Cipher;
use crate::domain;
use crate::domain::repo_lookup::{Asker, Named, RepoLookup};
use crate::mirror::{Commands, PushCommands, resync_after_push, spawn_git_subcommand};
use crate::storage::entities::{OwnerRef, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas};
use crate::validate;
use anyhow::{Context, Result, bail};
use gitquarry_wire::without_contents;
use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
use russh::server::{self, Auth, Config, Handle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, Disconnect, MethodKind, MethodSet};
use s3db::Singleton;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::ChildStdin;
use tracing::{debug, error, info, warn};

pub(crate) const HOST_KEY: Singleton = Singleton::new(".conf/ssh_host_key.json");
/// An object of its own, so that a version that only knows [`HOST_KEY`] keeps
/// reading that one, with the same key in it, on the same bucket.
pub(crate) const HYBRID_HOST_KEY: Singleton = Singleton::new(".conf/ssh_host_key_mldsa44_ed25519.json");
/// Size of the read buffers when pumping git's stdout/stderr to the SSH
/// channel.
const STDOUT_CHUNK: usize = 32 * 1024;
const STDERR_CHUNK: usize = 4096;

/// What an ssh client still connected when the drain grace runs out reads,
/// on the channel's stderr and as the disconnect description.
const RESTART_NOTICE: &str = "server restarting, retry the operation";
/// How long a forced session gets to put the disconnect on the wire.
const DISCONNECT_FLUSH: Duration = Duration::from_secs(5);

/// Serves ssh:// until [`crate::shutdown::Shutdown::begin_drain`], then
/// returns `Ok` with the listener closed, so a new connection is refused at
/// the TCP level. Sessions already accepted keep running on their own tasks
/// until they end or the drain is forced.
///
/// The accept loop is ours rather than russh's `run_on_socket`: that one's
/// `RunningServerHandle::shutdown` disconnects every session at once, while a
/// drain has to stop accepting and still let running clones and pushes
/// finish, which needs one
/// [`run_stream`](https://docs.rs/russh/0.67.1/russh/server/fn.run_stream.html)
/// per connection.
///
/// # Errors
///
/// Loading a host key from the bucket, binding `bind_addr`, or an accept
/// error on the listener.
pub async fn run_server(bind_addr: &str, ctx: Arc<AppContext>) -> Result<()> {
    let mut config = Config::default();
    config.keys = host_keys(&ctx).await?;
    // The list also goes out as `server-sig-algs`, which is where a client
    // reads the user keys it may offer.
    config
        .preferred
        .key
        .to_mut()
        .retain(|algorithm| *algorithm != Algorithm::MlDsa87P384);
    // Pubkey only: no password or keyboard-interactive, so the client
    // doesn't even offer them.
    config.methods = MethodSet::from(&[MethodKind::PublicKey][..]);
    let config = Arc::new(config);

    let socket = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("couldn't listen on {bind_addr}"))?;
    info!(
        bind_addr,
        bucket = %ctx.bucket,
        mirrors_root = %ctx.mirrors_root.display(),
        "ssh:// listening"
    );
    ctx.readiness.set_ssh_listening(true);

    loop {
        let (stream, _peer_addr) = tokio::select! {
            biased;
            () = ctx.shutdown.drain_started() => break,
            accepted = socket.accept() => accepted.context("SSH server failed")?,
        };
        // A clone/push channel is a long burst of packfile bytes, not a
        // back-and-forth of tiny interactive writes, so there's nothing for
        // Nagle's algorithm to batch in exchange for — it only adds latency
        // waiting to coalesce writes that were already large.
        if let Err(e) = stream.set_nodelay(true) {
            debug!(error = %e, "ssh: couldn't set TCP_NODELAY");
        }
        ctx.shutdown
            .spawn_ssh_session(serve_connection(Arc::clone(&config), stream, Arc::clone(&ctx)));
    }
    ctx.readiness.set_ssh_listening(false);
    info!(bind_addr, "ssh:// stopped accepting connections");
    Ok(())
}

/// One connection from handshake to close, or to the forced disconnect
/// once the drain grace is over.
async fn serve_connection(config: Arc<Config>, stream: TcpStream, ctx: Arc<AppContext>) {
    let handler = ConnHandler::new(Arc::clone(&ctx));
    let exec_channel = Arc::clone(&handler.exec_channel);
    let handshake = tokio::select! {
        started = server::run_stream(config, stream, handler) => started,
        () = ctx.shutdown.forced() => return,
    };
    let mut session = match handshake {
        Ok(session) => session,
        Err(e) => return log_session_error(&e),
    };
    let handle = session.handle();
    tokio::select! {
        ended = &mut session => {
            if let Err(e) = ended {
                log_session_error(&e);
            }
        }
        () = ctx.shutdown.forced() => {
            // OpenSSH prints channel stderr as it arrives, and the
            // disconnect description only at its default log level, so the
            // notice goes out both ways.
            if let Some(&channel) = exec_channel.get() {
                let _ = handle
                    .extended_data(channel, 1, format!("gitquarry: {RESTART_NOTICE}\n").into_bytes())
                    .await;
            }
            let _ = handle
                .disconnect(Disconnect::ByApplication, RESTART_NOTICE.to_string(), "en".to_string())
                .await;
            // `run_stream` runs the session on a task of its own; waiting
            // for it is what gets the disconnect onto the wire before the
            // process exits.
            let _ = tokio::time::timeout(DISCONNECT_FLUSH, session).await;
        }
    }
}

/// The keys the server proves its identity with. A client gets the first type
/// of its own list that is here, so Ed25519 unless it knows the hybrid one
/// and prefers it.
async fn host_keys(ctx: &AppContext) -> Result<Vec<PrivateKey>> {
    let backend = ctx.backend.as_ref();
    let mut keys = vec![load_or_create_host_key(&HOST_KEY, Algorithm::Ed25519, backend, &ctx.cipher).await?];
    if ctx.ssh_hybrid_host_key {
        let hybrid = load_or_create_host_key(&HYBRID_HOST_KEY, Algorithm::MlDsa44Ed25519, backend, &ctx.cipher)
            .await
            .context("the ssh-mldsa44-ed25519 host key ([ssh] hybrid_host_key)")?;
        keys.push(hybrid);
    }
    Ok(keys)
}

/// Loads the host key persisted in the bucket as `stored`, or generates it
/// and saves it with CAS (create-if-absent) if it's the first time. Lives in
/// the bucket (not on local disk) so identity isn't lost across restarts in
/// ephemeral containers. It's a PRIVATE key: `stored` encrypts it like any
/// other bucket data, it never stays in the clear.
async fn load_or_create_host_key(
    stored: &Singleton,
    algorithm: Algorithm,
    backend: &dyn Backend,
    cipher: &Cipher,
) -> Result<PrivateKey> {
    #[derive(Debug, Default, Serialize, Deserialize)]
    struct HostKeyDoc {
        #[serde(default)]
        openssh: Option<String>,
    }

    let (doc, _etag) = stored.get::<HostKeyDoc>(backend, cipher).await?;
    if let Some(openssh) = doc.openssh {
        return PrivateKey::from_openssh(&openssh).context("invalid host key in bucket");
    }

    let key = PrivateKey::random(&mut rand::rng(), algorithm).context("generating SSH host key")?;
    let openssh = key
        .to_openssh(LineEnding::LF)
        .context("serializing SSH host key")?
        .to_string();
    let new_doc = HostKeyDoc { openssh: Some(openssh) };
    match stored.put(backend, cipher, &new_doc, None).await? {
        Cas::Ok => Ok(key),
        // Two instances starting at once: doesn't matter which wins, we use
        // whichever ended up stored.
        Cas::Conflict => {
            let (doc, _etag) = stored.get::<HostKeyDoc>(backend, cipher).await?;
            let openssh = doc
                .openssh
                .context("host key disappeared from bucket after a CAS conflict")?;
            PrivateKey::from_openssh(&openssh).context("invalid host key in bucket")
        }
    }
}

/// `error` when it only says that the client hung up mid-connection (network
/// drop, `git` killed, a TCP health check), which is no server error.
fn benign_disconnect_reason(error: &anyhow::Error) -> Option<&russh::Error> {
    use std::io::ErrorKind;
    let error = error.downcast_ref::<russh::Error>()?;
    // russh answers a connection closed before the client's identification
    // line with `Disconnect` rather than an I/O error.
    let hung_up = matches!(error, russh::Error::Disconnect)
        || matches!(error, russh::Error::IO(io_err) if matches!(
            io_err.kind(),
            ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
        ));
    hung_up.then_some(error)
}

/// Keeps hang-ups at debug, so that whatever is probing the port every minute
/// doesn't bury the protocol and authentication failures logged as errors.
fn log_session_error(error: &anyhow::Error) {
    match benign_disconnect_reason(error) {
        Some(reason) => debug!(error = %reason, "SSH client disconnected before finishing"),
        None => error!(error = %error, "SSH session failed"),
    }
}

/// One `ConnHandler` per SSH connection. A git client opens exactly one
/// session channel per operation (clone/fetch/push), so it's enough to
/// store the current process's stdin instead of a per-channel map.
struct ConnHandler {
    ctx: Arc<AppContext>,
    /// Fingerprint of the key `auth_publickey` accepted. Not the user it
    /// resolved to: a connection may stay open for hours and run one command
    /// after another (OpenSSH's `ControlPersist`), so each command asks again
    /// whose key it is.
    accepted_key: Option<String>,
    /// The channel the git command runs on, shared with
    /// [`serve_connection`] so a forced disconnect can tell the client why
    /// on that channel's stderr.
    exec_channel: Arc<OnceLock<ChannelId>>,
    /// Stdin of the running `git upload-pack`/`git receive-pack`, so
    /// `data()` (client input) can write to it.
    stdin: Option<ChildStdin>,
    /// Set while a `receive-pack` runs: sees the client's input before git.
    push_commands: Option<PushCommands>,
    active_channel: Option<ChannelId>,
}

impl ConnHandler {
    fn new(ctx: Arc<AppContext>) -> Self {
        ConnHandler {
            ctx,
            accepted_key: None,
            exec_channel: Arc::default(),
            stdin: None,
            push_commands: None,
            active_channel: None,
        }
    }
}

/// Which repo a command is served from ([`ConnHandler::asked_repo`]).
struct AskedRepo {
    name: String,
    found: Found,
}

enum Found {
    /// A repo the user may read, with their permission on it.
    Repo(Uid, Permission),
    /// None, and the push creates it for this owner, which only a name with no
    /// namespace lacks, and with this visibility. For a name a repo
    /// moved from, never more open than that repo, deleted since or not: the push
    /// may come from a clone whose remote was never updated, and a private repo's
    /// contents must not end up in a public one.
    ToCreate(Option<OwnerRef>, Visibility),
}

/// `permission` if it lets its holder know that the repo is there.
fn readable(permission: Option<Permission>) -> Option<Permission> {
    permission.filter(|&permission| permission >= Permission::Reporter)
}

impl server::Handler for ConnHandler {
    type Error = anyhow::Error;

    // `auth_publickey_offered` keeps russh's default (accept every key) on
    // purpose: it runs before the signature is checked, so it only lets the
    // client go on to sign. The user is resolved here, from a key russh has
    // already verified the signature of.
    async fn auth_publickey(&mut self, _user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        // The username from the url ssh://<user>@host is ignored: identity
        // is the pubkey (resolved to a User), not this string (same as
        // github/gitolite).
        let fingerprint = access::fingerprint_of(key.public_key);
        let user = access::resolve_by_fingerprint(self.ctx.backend().as_ref(), &self.ctx.cipher, &fingerprint).await?;
        match user {
            Some(_) => {
                self.accepted_key = Some(fingerprint);
                Ok(Auth::Accept)
            }
            None => Ok(Auth::reject()),
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Err(e) = self.start_git_service(channel, data, session).await {
            warn!(error = %e, "ssh request rejected");
            let _ = session
                .handle()
                .extended_data(
                    channel,
                    1,
                    format!("gitquarry: {}\n", without_contents(&e)).into_bytes(),
                )
                .await;
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    async fn data(&mut self, channel: ChannelId, data: &[u8], _session: &mut Session) -> Result<(), Self::Error> {
        if self.active_channel == Some(channel)
            && let Some(commands) = self.push_commands.as_mut()
        {
            match commands.observe(data).await {
                Ok(Commands::Reading) => {}
                Ok(Commands::Seen) => self.push_commands = None,
                // Without its input git ends the push before the hook runs.
                Ok(Commands::Malformed) => {
                    warn!("ssh: refused a push with a line break inside a command");
                    self.stdin = None;
                }
                Err(e) => {
                    warn!(error = %e, "ssh: couldn't read the commands of a push");
                    self.stdin = None;
                }
            }
        }
        if self.active_channel == Some(channel)
            && let Some(stdin) = self.stdin.as_mut()
        {
            let _ = stdin.write_all(data).await;
        }
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, _session: &mut Session) -> Result<(), Self::Error> {
        // The client finished sending (pack data of a push, typically).
        // Dropping stdin closes the fd, which is how git gets told no more
        // input is coming.
        if self.active_channel == Some(channel) {
            self.stdin = None;
        }
        Ok(())
    }
}

impl ConnHandler {
    /// The repo to serve for `name`: what the repo that had that name before a
    /// move is called now, for a `user` who may read it under its new name, so
    /// their fetch is served from there as if they had asked for it. Anyone
    /// else keeps `name`, and the answer a name nobody ever had gets. So does
    /// the push of an owner of `name`'s namespace where a push may create
    /// repos: the name is theirs to give to another one.
    ///
    /// # Errors
    ///
    /// Any other push, which says where the repo went: it must not land in a
    /// repo other than the one its remote names. A repo that `user` can't read, or
    /// that is deleted, gets the error of a name of no repo, after the same reads.
    async fn asked_repo(&self, user: &User, git_subcmd: &str, name: String) -> Result<AskedRepo> {
        let (mut lookup, named) = RepoLookup::find(&self.ctx, &name).await?;
        let is_push = git_subcmd == "receive-pack";
        match named {
            Named::Repo(repo) if repo.config.deleted_at.is_none() => {
                if let Some(permission) = readable(lookup.permission(user, &repo).await?) {
                    let found = Found::Repo(repo.resolved.uid, permission);
                    return Ok(AskedRepo { name, found });
                }
            }
            Named::Former(repo) => {
                let permission = readable(lookup.permission(user, &repo).await?);
                if let Some(permission) = permission
                    && lookup.still_leads(&repo).await?
                {
                    if !is_push {
                        return Ok(AskedRepo {
                            name: repo.full_name,
                            found: Found::Repo(repo.resolved.uid, permission),
                        });
                    }
                    if self.ctx.push_create.is_none() || !self.owns_namespace_of(user, &name).await? {
                        bail!(
                            "repo '{name}' moved to '{}': point the remote at its new address to push",
                            repo.full_name
                        );
                    }
                }
            }
            Named::Repo(_) | Named::Nothing => {}
        }
        if let Some(configured) = self.ctx.push_create.filter(|_| is_push && lookup.holder().is_none()) {
            let backend = self.ctx.backend();
            let nothing = Uid::default();
            let permission =
                access::permission_by_config(backend.as_ref(), &self.ctx.cipher, user, &name, &nothing, None).await?;
            let allowed = permission >= Some(required_permission(git_subcmd));
            let owner = match name.rsplit_once('/').filter(|_| allowed) {
                Some((namespace, _)) => domain::repo::resolve_owner_ref(&self.ctx, namespace).await?,
                None => None,
            };
            // A `default_permission` reaches any name, one in nobody's namespace
            // included, and nothing would say whose a repo there is.
            if allowed && (owner.is_some() || !name.contains('/')) {
                let former = domain::repo_redirect::visibility_of_former(&self.ctx, &name).await?;
                let visibility = former.map_or(configured, |former| configured.strictest(former));
                return Ok(AskedRepo {
                    name,
                    found: Found::ToCreate(owner, visibility),
                });
            }
        }
        lookup.refuse(Asker::User(user)).await?;
        bail!("repo '{name}' doesn't exist, or this key has no access to it")
    }

    /// Whether `user` owns the namespace a repo called `name` goes in: their
    /// own, or a group they are an owner of.
    async fn owns_namespace_of(&self, user: &User, name: &str) -> Result<bool> {
        let Some((namespace, _)) = name.rsplit_once('/') else {
            return Ok(false);
        };
        let Some(owner) = domain::repo::resolve_owner_ref(&self.ctx, namespace).await? else {
            return Ok(false);
        };
        let backend = self.ctx.backend();
        let permission =
            access::effective_namespace_permission_for_user(backend.as_ref(), &self.ctx.cipher, user, &owner).await?;
        Ok(permission >= Some(Permission::Owner))
    }

    async fn start_git_service(&mut self, channel: ChannelId, data: &[u8], session: &mut Session) -> Result<()> {
        let (git_subcmd, raw_path) = parse_exec_command(data)?;
        let name = validate::sanitize_path(&raw_path)?;

        // The user and their grants are both read now rather than when the
        // connection was authenticated, so a removed key, a deleted account
        // or a revoked grant stops the next command on an open connection. A
        // push doesn't take the read cache's word for them, nor for which repo
        // the name is and whether it is deleted.
        let backend = match git_subcmd {
            "receive-pack" => self.ctx.latest_backend(),
            _ => self.ctx.backend(),
        };
        let fingerprint = self.accepted_key.as_deref().context("not authenticated")?;
        let user = access::resolve_by_fingerprint(backend.as_ref(), &self.ctx.cipher, fingerprint)
            .await?
            .context("this key no longer belongs to any user")?;
        let asked = self.asked_repo(&user, git_subcmd, name);
        let AskedRepo { name, found } = REQUEST_BACKEND.scope(Arc::clone(&backend), asked).await?;
        let (username, is_admin) = (user.username, user.is_admin);
        let resolved = match found {
            Found::Repo(_, permission) if permission < required_permission(git_subcmd) => {
                bail!("key has no write permission on '{name}'")
            }
            // Over the shared backend: what `backend` remembers would be out of
            // date once the push is in.
            Found::Repo(uid, _) => ResolvedRepo {
                remote: self.ctx.remote_for_uid(&uid),
                uid,
            },
            // A nonexistent repo under a namespace this pusher can write to is
            // exactly "first push creates it" — same implicit-create
            // `webui::repo_new` assumes for a personal namespace, just reached via
            // `git push` instead of `/_new`. Only where `allow_push_create` is on:
            // a typo'd repo name shouldn't silently create a new empty repo.
            //
            // Goes through `domain::repo::create` (writes a real
            // `RepoConfig`, not just the identity claim `AppContext::create_repo`
            // alone would) — the fix for a push-created repo previously
            // showing up as a blank row on `/`/`/_profile/<user>`, since
            // those list by `RepoConfig::full_name`, which nothing used to
            // write for this path.
            Found::ToCreate(owner, visibility) => {
                let created = domain::repo::create(&self.ctx, &name, None, owner, None, visibility);
                crate::repo_quota::exempt_if(is_admin, created)
                    .await?
                    .with_context(|| format!("couldn't create '{name}'"))?
            }
        };

        // Reads only, same reasoning as `git::http`'s own call: pulling
        // from the external side immediately before accepting a push is how
        // a valid push gets rejected as stale.
        if git_subcmd != "receive-pack" {
            crate::mirror::sync_external_before_serving(&self.ctx, &resolved).await;
        }
        // Shared for `upload-pack` (a read), exclusive for `receive-pack`
        // — same split `git::http` makes for the same reason.
        let mirror = if git_subcmd == "receive-pack" {
            self.ctx.open_mirror(&resolved).await?
        } else {
            self.ctx.open_mirror_read(&resolved).await?
        };
        // Snapshot taken before the push so the post-push block can diff
        // against it — the ref-update data the `pre-receive` hook parses
        // never reaches this process, it runs as a separate subprocess (see
        // `events::diff_refs`'s own doc comment).
        let before_refs = if git_subcmd == "receive-pack" {
            crate::events::mirror_refs(&mirror.path).await
        } else {
            None
        };
        let mut child = spawn_git_subcommand(
            &self.ctx,
            git_subcmd,
            crate::mirror::RepoRef {
                name: &name,
                uid: &resolved.uid,
            },
            &mirror,
            None,
            Stdio::piped(),
            crate::mirror::SshActor {
                username: &username,
                key: fingerprint,
            },
        )?;
        let stdin = child.stdin.take().context("git stdin")?;
        let stdout = child.stdout.take().context("git stdout")?;
        let stderr = child.stderr.take().context("git stderr")?;

        self.stdin = Some(stdin);
        self.push_commands = (git_subcmd == "receive-pack").then(|| PushCommands::new(&mirror.path));
        self.active_channel = Some(channel);
        // A git client runs one command per connection, so the first one is
        // the one a forced disconnect has to write to.
        let _ = self.exec_channel.set(channel);
        session.channel_success(channel)?;

        let handle = session.handle();
        let git_subcmd = git_subcmd.to_string();
        let language_ctx = Arc::clone(&self.ctx);
        let language_uid = resolved.uid.clone();
        let event_ctx = Arc::clone(&self.ctx);
        let event_uid = resolved.uid.clone();
        let pusher = username.clone();
        // Tracked so a drain waits for a push's bookkeeping below; git
        // itself is a child of this task and is killed if the process exits
        // first (see `spawn_git_subcommand`).
        self.ctx.shutdown.spawn(async move {
            let client_gone = if git_subcmd == "receive-pack" {
                ClientGone::Finish
            } else {
                ClientGone::Stop
            };
            let (_, _, status) = tokio::join!(
                pump_data(&handle, channel, stdout, client_gone),
                pump_extended_data(&handle, channel, stderr, client_gone),
                child.wait(),
            );

            if git_subcmd == "receive-pack" && matches!(&status, Ok(s) if s.success()) {
                // Taken before the re-sync below, which also brings in what
                // others pushed and would blur the diff.
                let after_refs = crate::events::mirror_refs(&mirror.path).await;
                // the pre-receive hook already synced S3; refresh the
                // mirror just in case (another concurrent push, deleted
                // refs, etc), same as git smart-HTTP does after a push.
                if let Err(e) = resync_after_push(&mirror.remote, &mirror.path).await {
                    warn!(error = %e, "ssh: couldn't re-sync after push");
                }
                // Detached: see `domain::repo::update_primary_language`'s
                // own doc comment for why it takes a fresh lock instead of
                // reusing `mirror`'s (about to be dropped at the end of
                // this scope). `update_search_index` shares the same
                // reasoning and the same detached task — both are
                // best-effort bookkeeping the client's own push response
                // never waits on.
                let path = mirror.path.clone();
                let tracker_ctx = Arc::clone(&language_ctx);
                tracker_ctx.shutdown.spawn(async move {
                    domain::repo::update_primary_language(&language_ctx, &language_uid, &path).await;
                    domain::repo::update_search_index(&language_ctx, &language_uid, &path).await;
                });
                // Detached, same reasoning as the language/search-index
                // updates above: webhook/CI delivery must never make the
                // pusher wait.
                if let (Some(before_refs), Some(after_refs)) = (before_refs, after_refs) {
                    let refs = crate::events::diff_refs(&before_refs, &after_refs);
                    if !refs.is_empty() {
                        let event = crate::events::RepoEvent::Push {
                            repo_uid: event_uid,
                            refs,
                            pusher: Some(pusher),
                        };
                        let tracker_ctx = Arc::clone(&event_ctx);
                        tracker_ctx
                            .shutdown
                            .spawn(async move { crate::events::emit(&event_ctx, event) });
                    }
                }
            }

            let code = status.ok().and_then(|s| s.code()).unwrap_or(1) as u32;
            let _ = handle.exit_status_request(channel, code).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });

        Ok(())
    }
}

/// What to do with git's output once there is no client to send it to.
#[derive(Clone, Copy)]
enum ClientGone {
    /// Close it, which stops a clone nobody waits for.
    Stop,
    /// Read it to the end. A push whose pack arrived whole lands anyway, and a
    /// `receive-pack` killed by its next write would leave it with no event.
    Finish,
}

impl ClientGone {
    async fn settle(self, mut rest: impl AsyncRead + Unpin) {
        if let ClientGone::Finish = self {
            // An error ends the output just as EOF does.
            let _ = tokio::io::copy(&mut rest, &mut tokio::io::sink()).await;
        }
    }
}

async fn pump_data(handle: &Handle, channel: ChannelId, mut r: impl AsyncRead + Unpin, client_gone: ClientGone) {
    let mut buf = [0u8; STDOUT_CHUNK];
    loop {
        match r.read(&mut buf).await {
            // A read error ends the pump like EOF does, since the exit status
            // sent after both pumps is what tells the client how it ended.
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if handle.data(channel, buf[..n].to_vec()).await.is_err() {
                    client_gone.settle(r).await;
                    break;
                }
            }
        }
    }
}

async fn pump_extended_data(
    handle: &Handle,
    channel: ChannelId,
    mut r: impl AsyncRead + Unpin,
    client_gone: ClientGone,
) {
    let mut buf = [0u8; STDERR_CHUNK];
    loop {
        match r.read(&mut buf).await {
            // A read error ends the pump like EOF does, since the exit status
            // sent after both pumps is what tells the client how it ended.
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // ext == 1: SSH_EXTENDED_DATA_STDERR.
                if handle.extended_data(channel, 1, buf[..n].to_vec()).await.is_err() {
                    client_gone.settle(r).await;
                    break;
                }
            }
        }
    }
}

/// Minimum tier `git_subcmd` needs to proceed — `Developer` to push,
/// `Reporter` to clone/fetch, same floor `git::http::authorize` already
/// applies for the equivalent smart-HTTP paths. Before this existed,
/// `upload-pack` had no tier check at all beyond "`effective_permission_for`
/// returned *some* permission" — a `Guest` (explicitly "grants no code-read
/// rights at all" per [`Permission`]'s own doc comment) could still clone
/// over SSH, even though HTTP/web both require at least `Reporter` for the
/// same repo.
fn required_permission(git_subcmd: &str) -> Permission {
    if git_subcmd == "receive-pack" {
        Permission::Developer
    } else {
        Permission::Reporter
    }
}

/// Parses the command a git client sends via SSH `exec`:
/// `git-upload-pack '/repo/name'` or `git-receive-pack '/repo/name'`. The
/// path usually comes in POSIX sh-style single quotes (mirroring the
/// `shell_quote` `mirror/mod.rs` already uses for the hook); if it doesn't
/// come quoted it's used as-is (`validate::sanitize_path` validates the result).
fn parse_exec_command(raw: &[u8]) -> Result<(&'static str, String)> {
    let s = std::str::from_utf8(raw).context("ssh command isn't utf8")?.trim();
    let (cmd, rest) = s
        .split_once(' ')
        .with_context(|| format!("ssh command with no argument: {s}"))?;
    let git_subcmd = match cmd {
        "git-upload-pack" => "upload-pack",
        "git-receive-pack" => "receive-pack",
        other => bail!("unsupported ssh command: {other}"),
    };
    let rest = rest.trim();
    let path = match rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        Some(inner) => inner.replace("'\\''", "'"),
        None => rest.to_string(),
    };
    Ok((git_subcmd, path))
}
