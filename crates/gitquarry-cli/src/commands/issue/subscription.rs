//! What the token's owner is told of an issue: `gq issue subscribe`, `unsubscribe`,
//! `mute` and `subscription`.

use super::super::Ctx;
use super::super::tracker::Numbered;
use super::{StateArgs, issue_url};
use crate::cli::outcome;
use crate::client::Client;
use crate::error::Result;
use crate::output;
use reqwest::Method;
use serde_json::{Value, json};

pub async fn view(issue: &Numbered, ctx: &Ctx, client: &Client) -> Result<()> {
    let body = client.get(issue_url(client, issue, &["subscription"]).await?).await?;
    ctx.out.show(&body, |body| meaning(issue.number, body));
    Ok(())
}

/// `state` is one of the API's: `default`, `subscribed` or `muted`.
pub async fn set(state: &str, args: StateArgs, ctx: &Ctx, client: &Client) -> Result<()> {
    let StateArgs { issue, write } = args;
    let url = issue_url(client, &issue, &["subscription"]).await?;
    let fields = json!({ "state": state });
    let body = client.write(Method::PATCH, url, Some(&fields), &write).await?;
    ctx.out.show(&body, |body| {
        let (done, would) = ("Done.", "From then on:");
        format!("{} {}", outcome(&write, done, would), meaning(issue.number, body))
    });
    Ok(())
}

fn meaning(number: u64, body: &Value) -> String {
    match body["state"].as_str() {
        Some("subscribed") => format!("#{number} is subscribed: you are told of every new comment"),
        Some("muted") => {
            format!("#{number} is muted: you are only told if you are mentioned, assigned, asked or answered")
        }
        Some("default") => format!(
            "#{number} is at the default: you are told if you are mentioned, assigned, asked or answered, and of comments if it is yours or assigned to you"
        ),
        _ => format!("#{number}: {}", output::field(body, "state")),
    }
}
