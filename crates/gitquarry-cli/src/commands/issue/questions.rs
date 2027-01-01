//! `gq issue ask`, `answer` and `questions`: a question put to one person, who
//! answers it.

use super::super::tracker::Numbered;
use super::super::{Ctx, read_text};
use crate::cli::{PageArgs, RepoArg, WriteArgs, outcome};
use crate::client::Client;
use crate::error::Result;
use crate::output;
use crate::paging;
use clap::{Args, ValueEnum};
use reqwest::Method;
use serde_json::{Value, json};

#[derive(Debug, Args)]
pub struct AskArgs {
    #[command(flatten)]
    issue: Numbered,
    /// The username of the one person asked
    #[arg(long, value_name = "USER")]
    to: String,
    /// The question, at most 8 KiB; - reads stdin
    text: String,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Args)]
pub struct AnswerArgs {
    #[command(flatten)]
    issue: Numbered,
    /// The question's id, as `gq issue questions` shows it
    id: String,
    /// The answer, at most 8 KiB; - reads stdin
    text: String,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[command(flatten)]
    repo: RepoArg,
    /// Only those on this issue
    number: Option<u64>,
    /// Only those put to the token's owner
    #[arg(long)]
    mine: bool,
    /// Default: all
    #[arg(long, value_enum)]
    state: Option<State>,
    #[command(flatten)]
    page: PageArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum State {
    Open,
    Answered,
    Withdrawn,
    All,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Answered => "answered",
            State::Withdrawn => "withdrawn",
            State::All => "all",
        }
    }
}

pub async fn ask(args: AskArgs, ctx: &Ctx, client: &Client) -> Result<()> {
    let number = args.issue.number.to_string();
    let url = client
        .repo_resource(&args.issue.repo.repo, &["issues", &number, "questions"])
        .await?;
    let fields = json!({ "to": args.to, "body": text_or_stdin(args.text)? });
    let answer = client.write(Method::POST, url, Some(&fields), &args.write).await?;
    ctx.out
        .show(&answer, |question| done(&args.write, "Asked", "Would ask", question));
    Ok(())
}

pub async fn answer(args: AnswerArgs, ctx: &Ctx, client: &Client) -> Result<()> {
    let number = args.issue.number.to_string();
    let url = client
        .repo_resource(
            &args.issue.repo.repo,
            &["issues", &number, "questions", &args.id, "answer"],
        )
        .await?;
    let fields = json!({ "body": text_or_stdin(args.text)? });
    let answer = client.write(Method::POST, url, Some(&fields), &args.write).await?;
    ctx.out.show(&answer, |question| {
        done(&args.write, "Answered", "Would answer", question)
    });
    Ok(())
}

pub async fn list(args: ListArgs, ctx: &Ctx, client: &Client) -> Result<()> {
    let number = args.number.map(|number| number.to_string());
    let segments = match &number {
        Some(number) => vec!["issues", number.as_str(), "questions"],
        None => vec!["questions"],
    };
    let mut url = client.repo_resource(&args.repo.repo, &segments).await?;
    if let Some(state) = args.state {
        url.query_pairs_mut().append_pair("state", state.as_str());
    }
    if args.mine {
        url.query_pairs_mut().append_pair("to", "me");
    }
    let body = paging::list(client, &url, &args.page, ctx.out).await?;
    ctx.out.show(&body, |body| {
        output::items(body).iter().map(describe).collect::<Vec<_>>().join("\n")
    });
    ctx.out.more(&body);
    Ok(())
}

fn text_or_stdin(text: String) -> Result<String> {
    if text == "-" { read_text("-") } else { Ok(text) }
}

fn done(write: &WriteArgs, done: &str, would: &str, question: &Value) -> String {
    format!("{}:\n{}", outcome(write, done, would), describe(question))
}

/// The texts are indented, so that none can pass for another question.
fn describe(question: &Value) -> String {
    let indented = |text: &Value, key: &str| output::field(text, key).replace('\n', "\n    ");
    let id = match question["id"].as_str() {
        Some(_) => format!("{} ", output::field(question, "id")),
        None => String::new(),
    };
    let mut out = format!(
        "{id}on #{}, {} asked {} at {} [{}]{}:\n    {}",
        output::field(question, "issue"),
        output::field(question, "asked_by"),
        output::field(question, "to"),
        output::field(question, "created_at"),
        output::field(question, "state"),
        if question["recipient_has_access"] == false {
            " (who can no longer see the issue)"
        } else {
            ""
        },
        indented(question, "body")
    );
    let answer = &question["answer"];
    if answer.is_object() {
        out.push_str(&format!(
            "\n  answered at {}:\n    {}",
            output::field(answer, "created_at"),
            indented(answer, "body")
        ));
    }
    let withdrawn = &question["withdrawn"];
    if withdrawn.is_object() {
        out.push_str(&format!(
            "\n  withdrawn by {} at {}",
            output::field(withdrawn, "by"),
            output::field(withdrawn, "at")
        ));
    }
    out
}
