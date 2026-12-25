use super::Ctx;
use super::tracker::outcome;
use crate::cli::{ConfirmArgs, RepoArg, WriteArgs};
use crate::client::Client;
use crate::error::Result;
use crate::output;
use clap::{ArgGroup, Subcommand};
use reqwest::{Method, Url};
use serde_json::{Value, json};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show the columns and their cards, in order
    #[command(after_help = "\
Columns are addressed by their `index` (0 is the first), cards by their `id`, as this shows them.
The API doesn't manage columns; the web UI does.

Examples:
  gq board show -R team/api
  gq board show -R team/api --json")]
    Show {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Put an issue, a merge request or a note at the end of a column
    #[command(
        group(ArgGroup::new("card").required(true).args(["issue", "mr", "note"])),
        after_help = "\
An issue or merge request is on the board once; a note any number of times. A column bound to a
workflow state moves the issue to that state as the token's owner. Answers the board as it is
after the write, with the new card's id.

Examples:
  gq board add-card -R team/api --column 0 --issue 12
  gq board add-card -R team/api --column 2 --note \"Waiting on legal\""
    )]
    AddCard {
        #[command(flatten)]
        repo: RepoArg,
        /// The column's index
        #[arg(long, value_name = "INDEX")]
        column: u64,
        /// An issue, by number
        #[arg(long, value_name = "NUMBER")]
        issue: Option<u64>,
        /// A merge request, by number
        #[arg(long, value_name = "NUMBER")]
        mr: Option<u64>,
        /// A free-text note
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Move a card to a column, at a position
    #[command(after_help = "\
Without --position the card goes to the end of the column. A column bound to a workflow state
moves the card's issue to that state. A race with another writer is exit 5, edit_conflict:
show the board again.

Example:
  gq board move-card -R team/api 7 --column 1 --position 0")]
    MoveCard {
        #[command(flatten)]
        repo: RepoArg,
        /// The card's id
        card: u64,
        /// The destination column's index
        #[arg(long, value_name = "INDEX")]
        column: u64,
        /// Where in the column, counting from 0
        #[arg(long, value_name = "N")]
        position: Option<u64>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Take a card off the board (asks first; --yes to skip)
    #[command(
        after_help = "Examples:\n  gq board remove-card -R team/api 7 --dry-run\n  gq board remove-card -R team/api 7 --yes"
    )]
    RemoveCard {
        #[command(flatten)]
        repo: RepoArg,
        /// The card's id
        card: u64,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

async fn board_url(client: &Client, repo: &RepoArg, below: &[&str]) -> Result<Url> {
    let mut segments = vec!["board"];
    segments.extend(below);
    client.repo_resource(&repo.repo, &segments).await
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::Show { repo } => {
            let body = client.get(board_url(&client, &repo, &[]).await?).await?;
            ctx.out.show(&body, describe);
        }
        Command::AddCard {
            repo,
            column,
            issue,
            mr,
            note,
            write,
        } => {
            let card = match (issue, mr, note) {
                (Some(number), ..) => json!({ "type": "issue", "number": number }),
                (None, Some(number), _) => json!({ "type": "merge_request", "number": number }),
                (None, None, text) => json!({ "type": "note", "text": text }),
            };
            let column = column.to_string();
            let url = board_url(&client, &repo, &["columns", &column, "cards"]).await?;
            let answer = client.write(Method::POST, url, Some(&card), &write).await?;
            ctx.out.show(&answer, |board| {
                format!(
                    "{}\n{}",
                    outcome(&write, "Added the card.", "Would add the card."),
                    describe(board)
                )
            });
        }
        Command::MoveCard {
            repo,
            card,
            column,
            position,
            write,
        } => {
            let mut fields = json!({ "column": column });
            if let Some(position) = position {
                fields["position"] = json!(position);
            }
            let card = card.to_string();
            let url = board_url(&client, &repo, &["cards", &card, "move"]).await?;
            let answer = client.write(Method::POST, url, Some(&fields), &write).await?;
            ctx.out.show(&answer, |board| {
                format!(
                    "{}\n{}",
                    outcome(&write, "Moved the card.", "Would move the card."),
                    describe(board)
                )
            });
        }
        Command::RemoveCard {
            repo,
            card,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Take card {card} off the board of {}", repo.repo))?;
            }
            let card = card.to_string();
            let url = board_url(&client, &repo, &["cards", &card]).await?;
            let answer = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&answer, |board| {
                format!(
                    "{}\n{}",
                    outcome(&write, "Removed the card.", "Would remove the card."),
                    describe(board)
                )
            });
        }
    }
    Ok(())
}

fn describe(board: &Value) -> String {
    let columns = board["columns"].as_array().map_or(&[][..], Vec::as_slice);
    if columns.is_empty() {
        return "No columns: the board is set up in the web UI.".to_string();
    }
    let mut out = Vec::new();
    for column in columns {
        let bound = match column.get("bound_state").filter(|s| !s.is_null()) {
            Some(_) => format!(" -> {}", output::field(column, "bound_state")),
            None => String::new(),
        };
        out.push(format!(
            "[{}] {}{bound}",
            output::field(column, "index"),
            output::field(column, "name")
        ));
        for card in column["cards"].as_array().map_or(&[][..], Vec::as_slice) {
            out.push(format!("  {}", card_line(card)));
        }
    }
    out.join("\n")
}

fn card_line(card: &Value) -> String {
    let what = match card["type"].as_str() {
        Some("issue") => format!("issue #{}", output::field(card, "number")),
        // The server leaves the number out for a token that can't read them.
        Some("merge_request") if card["number"].is_null() => "merge request".to_string(),
        Some("merge_request") => format!("merge request !{}", output::field(card, "number")),
        _ => format!("note: {}", output::field(card, "text")),
    };
    format!("card {}: {what}", output::field(card, "id"))
}
