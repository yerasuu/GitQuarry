use super::Ctx;
use crate::cli::{ConfirmArgs, PageArgs, WriteArgs, outcome};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::{output, paging};
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TextSize {
    Sm,
    Md,
    Lg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Theme {
    Default,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Density {
    Default,
    Dense,
    Airy,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Language {
    Default,
    Es,
    En,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Every user, for an instance admin (token with admin:read); --username looks one up
    #[command(after_help = "\
A username is public: any token with account:read may look one up with
--username, though naming many that don't exist gets rate_limited for up
to a minute. The full list is for instance admins, with admin:read.

Examples:
  gq user list --username bob --json
  gq user list --all --json")]
    List {
        /// Only this user (a page with them, or an empty one)
        #[arg(long)]
        username: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show a user: the username, and the account when it is yours or you are an admin
    #[command(after_help = "\
Without a username, the token's own owner. The account (email, admin
flag, quota, preferences) is shown for your own user with account:read and
for anyone to an instance admin with admin:read; anyone else sees the
username only.

Examples:
  gq user view
  gq user view bob --json")]
    View {
        /// The username (default: the token's owner)
        username: Option<String>,
    },
    /// Create a user, with no password (instance admins, token with admin:write)
    #[command(after_help = "\
The user signs in with the key given here, or an admin sets a password on
/_users.

Examples:
  gq user create carol --email carol@example.com --pubkey \"$(cat carol.pub)\"
  gq user create ops --admin --dry-run --json")]
    Create {
        username: String,
        #[arg(long)]
        email: Option<String>,
        /// One OpenSSH public key line
        #[arg(long, value_name = "KEY")]
        pubkey: Option<String>,
        /// Make the user an instance admin
        #[arg(long)]
        admin: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change your preferences (account:write) or, as an admin, a user's admin flag and quota (admin:write)
    #[command(after_help = "\
Preferences are changed only on your own account. --admin and
--storage-quota are for instance admins, never on their own admin flag.

Examples:
  gq user edit --theme dark --text-size lg
  gq user edit bob --admin true --storage-quota 10737418240
  gq user edit bob --storage-quota none --dry-run --json")]
    Edit {
        /// The username (default: the token's owner)
        username: Option<String>,
        #[arg(long, value_enum)]
        text_size: Option<TextSize>,
        #[arg(long, value_enum)]
        theme: Option<Theme>,
        #[arg(long, value_enum)]
        density: Option<Density>,
        /// Interface language
        #[arg(long, value_enum)]
        locale: Option<Language>,
        /// Show your favorites on your profile
        #[arg(long, value_name = "true|false")]
        favorites_public: Option<bool>,
        #[arg(long, value_name = "true|false")]
        admin: Option<bool>,
        /// Bytes the user may store, or `none` for no limit
        #[arg(long, value_name = "BYTES|none", value_parser = quota)]
        storage_quota: Option<Value>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Delete a user for good (instance admins, token with admin:write; asks first; --yes to skip)
    #[command(after_help = "\
Never your own account. --dry-run checks everything and deletes nothing,
and needs no --yes.

Examples:
  gq user delete carol --dry-run
  gq user delete carol --yes")]
    Delete {
        username: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

/// `--storage-quota`: a byte count, or `none` (JSON `null`) for no limit.
pub fn quota(raw: &str) -> std::result::Result<Value, String> {
    if raw == "none" {
        return Ok(Value::Null);
    }
    raw.parse::<u64>()
        .map(Value::from)
        .map_err(|_| "expected a number of bytes or `none`".to_string())
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { username, page } => {
            let mut url = client.url(&["users"])?;
            if let Some(username) = &username {
                url.query_pairs_mut().append_pair("username", username);
            }
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|user| {
                        let account = &user["account"];
                        vec![
                            output::field(user, "username"),
                            output::field(user, "uid"),
                            output::field(account, "email"),
                            output::field(account, "is_admin"),
                        ]
                    })
                    .collect();
                output::table(&["USERNAME", "UID", "EMAIL", "ADMIN"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { username } => {
            let uid = user_or_self(&client, username.as_deref()).await?;
            let body = client.get(client.url(&["users", &uid])?).await?;
            ctx.out.show(&body, describe);
        }
        Command::Create {
            username,
            email,
            pubkey,
            admin,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("username".into(), json!(username));
            insert(&mut fields, "email", email.map(Value::from));
            insert(&mut fields, "pubkey", pubkey.map(Value::from));
            if admin {
                fields.insert("is_admin".into(), json!(true));
            }
            let url = client.url(&["users"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Created", "Would create")));
        }
        Command::Edit {
            username,
            text_size,
            theme,
            density,
            locale,
            favorites_public,
            admin,
            storage_quota,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "text_size", text_size.map(|v| json!(text_size_str(v))));
            insert(&mut fields, "theme", theme.map(|v| json!(theme_str(v))));
            insert(&mut fields, "density", density.map(|v| json!(density_str(v))));
            insert(&mut fields, "locale", locale.map(|v| json!(locale_str(v))));
            insert(&mut fields, "favorites_public", favorites_public.map(Value::from));
            insert(&mut fields, "is_admin", admin.map(Value::from));
            insert(&mut fields, "storage_quota_bytes", storage_quota);
            if fields.is_empty() {
                return Err(Error::usage("nothing to change").with_hint(
                    "pass --text-size, --theme, --density, --locale, --favorites-public, --admin or --storage-quota",
                ));
            }
            let uid = user_or_self(&client, username.as_deref()).await?;
            let url = client.url(&["users", &uid])?;
            let body = client
                .write(Method::PATCH, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Updated", "Would update")));
        }
        Command::Delete {
            username,
            confirm,
            write,
        } => {
            let uid = user_uid(&client, &username).await?;
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Delete the user {username} for good"))?;
            }
            let url = client.url(&["users", &uid])?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Deleted", "Would delete")));
        }
    }
    Ok(())
}

/// The uid of the user `username` names, looked up with
/// `GET /users?username=`.
///
/// # Errors
///
/// `not_found` for a username no user has; whatever the lookup fails with.
pub async fn user_uid(client: &Client, username: &str) -> Result<String> {
    client.uid_by(&["users"], "username", username).await?.ok_or_else(|| {
        Error::name_not_found(
            format!("no user {username}"),
            "check the username; `gq user list --username <name>` looks one up",
        )
    })
}

/// [`user_uid`] of `username`, or the token owner's uid from `/whoami`.
async fn user_or_self(client: &Client, username: Option<&str>) -> Result<String> {
    if let Some(username) = username {
        return user_uid(client, username).await;
    }
    let whoami = client.get(client.url(&["whoami"])?).await?;
    whoami["user"]["uid"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| Error::invalid_response("/whoami answered no user uid"))
}

fn text_size_str(value: TextSize) -> &'static str {
    match value {
        TextSize::Sm => "sm",
        TextSize::Md => "md",
        TextSize::Lg => "lg",
    }
}

/// `default` is the empty value: no personal pick, the instance's own.
fn theme_str(value: Theme) -> &'static str {
    match value {
        Theme::Default => "",
        Theme::Dark => "dark",
        Theme::Light => "light",
    }
}

fn density_str(value: Density) -> &'static str {
    match value {
        Density::Default => "",
        Density::Dense => "dense",
        Density::Airy => "airy",
    }
}

fn locale_str(value: Language) -> &'static str {
    match value {
        Language::Default => "",
        Language::Es => "es",
        Language::En => "en",
    }
}

fn insert(fields: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        fields.insert(key.to_string(), value);
    }
}

fn written(body: &Value, write: &WriteArgs, (done, would): (&str, &str)) -> String {
    format!(
        "{} user {}\n\n{}",
        outcome(write, done, would),
        output::field(body, "username"),
        describe(body)
    )
}

fn describe(user: &Value) -> String {
    let mut lines = vec![
        output::field(user, "username"),
        format!("Uid:            {}", output::field(user, "uid")),
    ];
    let account = &user["account"];
    if account.is_object() {
        let preferences = &account["preferences"];
        lines.extend([
            format!("Email:          {}", output::field(account, "email")),
            format!("Admin:          {}", output::field(account, "is_admin")),
            format!("Password set:   {}", output::field(account, "has_password")),
            format!("2FA:            {}", output::field(account, "totp_enabled")),
            format!("Storage quota:  {}", output::field(account, "storage_quota_bytes")),
            format!("Theme:          {}", output::field(preferences, "theme")),
            format!("Text size:      {}", output::field(preferences, "text_size")),
            format!("Density:        {}", output::field(preferences, "density")),
            format!("Language:       {}", output::field(preferences, "locale")),
        ]);
    }
    lines.join("\n")
}
