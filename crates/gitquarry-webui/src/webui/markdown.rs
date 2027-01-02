//! README rendering for the summary tab.
//!
//! A README is untrusted content: anyone with write access to a repo
//! controls what gets rendered here for every other viewer of the summary
//! page. Two things get stripped before handing events to pulldown-cmark's
//! own (already-escaping) HTML writer:
//! - raw HTML blocks/inline HTML (`Event::Html`/`Event::InlineHtml`) — the
//!   direct stored-XSS vector. Collapsible blocks are the one exception, see
//!   `Collapsibles`.
//! - non-http(s)/mailto/relative link and image targets (`javascript:...`
//!   etc) — pulldown-cmark happily emits whatever scheme the source used.
//!
//! A fenced code block with a language tag (` ```rust `) gets the same
//! `<pre class="blob"><code class="language-*">` shape
//! `repo::blob::render_blob` emits — `highlight.js` (client-side, vendored,
//! see `app.js`'s own doc comment) tokenizes it there, the fence's language
//! token doubling as the `language-*` class directly (no lookup needed: a
//! fence token like ` ```rust ` already *is* the identifier `highlight.js`
//! expects). A fence with no language tag (or an indented code block)
//! renders exactly as before: plain, escaped, unhighlighted.
//!
//! GitHub-style alert blockquotes (`> [!NOTE]`/`[!TIP]`/`[!IMPORTANT]`/
//! `[!WARNING]`/`[!CAUTION]`) are pulldown-cmark's own native `ENABLE_GFM`
//! feature — it parses the marker line itself (nothing to strip by hand
//! here) and emits `<blockquote class="markdown-alert-note">` etc.; the
//! bold label line (`::before`) and colors are pure CSS, see
//! `.readme .markdown-alert-*` in `style/*.css`.

use super::{esc, url_encode};
use gitquarry_wire::mentions::{MentionKind, UserMentions, scan_number_mentions, scan_user_mentions};
use pulldown_cmark::{CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd, TextMergeStream, html};
use std::collections::HashMap;
use std::ops::Range;

pub fn render(markdown: &str) -> String {
    render_with_mentions(markdown, &HashMap::new())
}

/// How much HTML the Markdown of one page may still make. A short text can
/// render to hundreds of times its size, and whoever may comment can send as
/// many as they like.
struct HtmlBudget {
    left: usize,
}

impl HtmlBudget {
    /// Several times what the longest thread another instance sends takes, a
    /// [`gitquarry_wire::MrDetail::MAX_THREAD_BYTES`] of comments and another of
    /// reviews.
    const MAX_BYTES: usize = 8 * 1024 * 1024;

    fn new() -> Self {
        Self { left: Self::MAX_BYTES }
    }

    /// What `render` makes of `markdown`, or its escaped source once the
    /// allowance is spent. The text that spends it is still rendered whole.
    fn render(&mut self, markdown: &str, render: impl FnOnce(&str) -> String) -> String {
        if self.left == 0 {
            return source(markdown);
        }
        let html = render(markdown);
        self.left = self.left.saturating_sub(html.len());
        html
    }
}

fn source(markdown: &str) -> String {
    maud::html! { pre { (markdown) } }.into_string()
}

/// The texts of one page's thread on this instance, rendered as
/// [`render_with_mentions`] does until they have made as much HTML as a page
/// may hold; from there on they are shown as their source. The caller renders
/// first what must not lose its format to the comments of others.
pub(crate) struct ThreadMarkdown<'a> {
    mentions: &'a HashMap<(MentionKind, u64), String>,
    users: Users,
    budget: HtmlBudget,
}

impl<'a> ThreadMarkdown<'a> {
    pub(crate) fn new(mentions: &'a HashMap<(MentionKind, u64), String>) -> Self {
        Self {
            mentions,
            users: Users::Plain,
            budget: HtmlBudget::new(),
        }
    }

    /// The thread of an issue, whose texts also link `@user` as
    /// [`render_issue_text`] does.
    #[cfg(feature = "tracker")]
    pub(crate) fn of_issue(mentions: &'a HashMap<(MentionKind, u64), String>) -> Self {
        Self {
            users: Users::Linked,
            ..Self::new(mentions)
        }
    }

    pub(crate) fn render(&mut self, markdown: &str) -> String {
        self.budget
            .render(markdown, |text| to_html(events(text, self.mentions, self.users)))
    }

    /// [`Self::render`] with each task-list marker drawn as an issue's task
    /// box: a toggle form for an editor, a disabled checkbox otherwise.
    #[cfg(feature = "tracker")]
    pub(crate) fn render_with_tasks(&mut self, markdown: &str, tasks: &TaskBoxes<'_>) -> String {
        self.budget.render(markdown, |text| {
            to_html(draw_task_boxes(events(text, self.mentions, self.users), tasks))
        })
    }
}

/// Markdown another instance sent, for one page. That instance is another
/// party's and may be hostile, so on top of what [`render`] strips:
/// - only an absolute `http(s)` or `mailto` link stays one. A relative link
///   would point at this server's own pages, with the viewer's session.
/// - an image becomes a link to it, for the viewer's browser to fetch nothing
///   by itself.
/// - there are no footnotes, whose `id`s the author chooses.
/// - the HTML of all its texts is bounded, as that of a [`ThreadMarkdown`].
pub(crate) struct PeerMarkdown {
    budget: HtmlBudget,
}

impl PeerMarkdown {
    pub(crate) fn new() -> Self {
        Self {
            budget: HtmlBudget::new(),
        }
    }

    /// The HTML of `markdown`, or its escaped source once the page's allowance
    /// is spent or if it is longer than an instance of this version takes.
    pub(crate) fn render(&mut self, markdown: &str) -> crate::webui::PreEscaped<String> {
        if gitquarry_core::validate::validate_text_body(markdown).is_err() {
            return crate::webui::PreEscaped(source(markdown));
        }
        crate::webui::PreEscaped(self.budget.render(markdown, |text| {
            let parser = Parser::new_ext(text, options() - Options::ENABLE_FOOTNOTES);
            to_html(keep_absolute_links(highlight_code_blocks(parser, None)))
        }))
    }
}

/// `events` with every link and image that isn't absolute reduced to its text,
/// and every other image turned into a link.
fn keep_absolute_links(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    let mut out = Vec::with_capacity(events.len());
    let mut depth = 0usize;
    // The depth of the open link that was kept: HTML has no link in a link.
    let mut kept = None;
    for event in events {
        match event {
            Event::Start(
                Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    id,
                }
                | Tag::Image {
                    link_type,
                    dest_url,
                    title,
                    id,
                },
            ) => {
                depth += 1;
                // The writer puts the `mailto:` of an `<a@b.c>` itself.
                if kept.is_none() && (link_type == LinkType::Email || is_absolute(&dest_url)) {
                    kept = Some(depth);
                    out.push(Event::Start(Tag::Link {
                        link_type,
                        dest_url,
                        title,
                        id,
                    }));
                }
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if kept == Some(depth) {
                    kept = None;
                    // An image without a description would leave nothing to click.
                    if let Some(Event::Start(Tag::Link { dest_url, .. })) = out.last() {
                        let shown = dest_url.clone();
                        out.push(Event::Text(shown));
                    }
                    out.push(Event::End(TagEnd::Link));
                }
                depth = depth.saturating_sub(1);
            }
            other => out.push(other),
        }
    }
    out
}

fn is_absolute(url: &str) -> bool {
    ["http://", "https://", "mailto:"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

/// Same, plus `#123` and `!123` mentions turned into links. `mentions` maps a
/// kind and number to its href; a mention missing from it stays plain text
/// rather than becoming a dead link, so the caller decides what exists by
/// what it puts in the map.
///
/// The substitution happens on the parsed event stream, not on the source
/// text, because only the parser knows what is prose: a `#123` inside a
/// fenced block or a backtick span is code and must survive verbatim, and
/// one inside an existing link would nest an `<a>` in an `<a>`.
pub(crate) fn render_with_mentions(markdown: &str, mentions: &HashMap<(MentionKind, u64), String>) -> String {
    to_html(events(markdown, mentions, Users::Plain))
}

/// [`render_with_mentions`] plus `@user` linked to that profile, for what is
/// written on an issue. Whether the account exists is not looked up: a link only
/// for those that do would tell whoever previews a text which names are taken,
/// and the profile page answers a free name as it does an account with nothing
/// to show.
#[cfg(feature = "tracker")]
pub(crate) fn render_issue_text(markdown: &str, mentions: &HashMap<(MentionKind, u64), String>) -> String {
    to_html(events(markdown, mentions, Users::Linked))
}

/// Whether `@user` is a link. Only on an issue does a mention reach anyone.
#[derive(Clone, Copy, PartialEq)]
enum Users {
    Plain,
    #[cfg(feature = "tracker")]
    Linked,
}

/// What a task box needs to post its own toggle back to `/_issues/task`.
#[cfg(feature = "tracker")]
pub(crate) struct TaskBoxes<'a> {
    pub repo: &'a str,
    pub number: u64,
    pub version: Option<&'a str>,
    pub csrf_html: &'a str,
    pub editable: bool,
    pub check_label: &'a str,
    pub uncheck_label: &'a str,
}

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
}

fn events<'a>(markdown: &'a str, mentions: &HashMap<(MentionKind, u64), String>, users: Users) -> Vec<Event<'a>> {
    let parser = Parser::new_ext(markdown, options());
    link_mentions(
        highlight_code_blocks(parser, Some(Collapsibles::default())),
        mentions,
        users,
    )
}

/// The one exception to stripping raw HTML: `<details>`, `<summary>` and
/// `</details>` on lines of their own, without attributes, for collapsible
/// blocks. The tags are written here, never copied from the source, and each
/// block is closed inside the quote, list item or other element that opened it,
/// so the author cannot unbalance the page around the text. A raw HTML block
/// that starts with anything else is dropped whole, and so is a comment inside
/// one: a tag commented out there would open a block over the rest of the text.
#[derive(Default)]
struct Collapsibles {
    nesting: usize,
    /// Whether the current raw HTML block starts with one of the tags, `None`
    /// until its first line with text.
    honoured: Option<bool>,
    in_comment: bool,
    /// The nesting at which each block still open was opened.
    open: Vec<usize>,
}

impl Collapsibles {
    /// Writes to `out` what `event` adds or closes, and returns `event` unless
    /// it was raw HTML, which this consumes.
    fn take<'a>(&mut self, event: Event<'a>, out: &mut Vec<Event<'a>>) -> Option<Event<'a>> {
        match &event {
            Event::Start(Tag::HtmlBlock) => {
                self.honoured = None;
                self.in_comment = false;
            }
            Event::End(TagEnd::HtmlBlock) => {}
            Event::Start(_) => self.nesting += 1,
            Event::End(_) => {
                self.nesting = self.nesting.saturating_sub(1);
                self.close_deeper_than(self.nesting, out);
            }
            Event::Html(line) => {
                let line = line.trim();
                if !line.is_empty() && self.honours(line) {
                    self.line(line, out);
                }
                return None;
            }
            _ => {}
        }
        Some(event)
    }

    /// Whether `line`, the next one with text of the current block, can hold a tag.
    fn honours(&mut self, line: &str) -> bool {
        let honoured = *self.honoured.get_or_insert_with(|| {
            ["<details>", "<summary>", "</details>"]
                .iter()
                .any(|tag| line.starts_with(tag))
        });
        let commented = self.in_comment;
        if let Some(at) = line.rfind("<!--") {
            self.in_comment = !line[at..].contains("-->");
        } else if line.contains("-->") {
            self.in_comment = false;
        }
        honoured && !commented
    }

    fn line<'a>(&mut self, line: &str, out: &mut Vec<Event<'a>>) {
        if line == "</details>" {
            if self.open.last() == Some(&self.nesting) {
                self.open.pop();
                out.push(Event::Html(CowStr::Borrowed("</details>\n")));
            }
            return;
        }
        let (opens, rest) = match line.strip_prefix("<details>") {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        let summary = rest
            .strip_prefix("<summary>")
            .and_then(|text| text.strip_suffix("</summary>"))
            .filter(|text| !text.contains('<'));
        if opens && (rest.is_empty() || summary.is_some()) {
            self.open.push(self.nesting);
            out.push(Event::Html(CowStr::Borrowed("<details>\n")));
        }
        // A summary outside a block would show as a stray disclosure widget.
        if let Some(text) = summary
            && self.open.last() == Some(&self.nesting)
        {
            // Entities the author wrote stay as written rather than doubly escaped.
            let text = text.replace('>', "&gt;").replace('"', "&quot;");
            out.push(Event::Html(CowStr::from(format!("<summary>{text}</summary>\n"))));
        }
    }

    fn close_deeper_than<'a>(&mut self, nesting: usize, out: &mut Vec<Event<'a>>) {
        while self.open.last().is_some_and(|&opened| opened > nesting) {
            self.open.pop();
            out.push(Event::Html(CowStr::Borrowed("</details>\n")));
        }
    }

    fn finish<'a>(&mut self, out: &mut Vec<Event<'a>>) {
        for _ in self.open.drain(..) {
            out.push(Event::Html(CowStr::Borrowed("</details>\n")));
        }
    }
}

fn to_html(events: Vec<Event<'_>>) -> String {
    let mut out = String::new();
    html::push_html(&mut out, events.into_iter());
    out
}

#[cfg(feature = "tracker")]
/// Done and total task-list items in `markdown`, counted by the same parser
/// pass [`toggle_task`] indexes with, so `n/m` and the boxes agree.
pub(crate) fn task_counts(markdown: &str) -> (usize, usize) {
    let mut done = 0;
    let mut total = 0;
    for event in Parser::new_ext(markdown, options()) {
        if let Event::TaskListMarker(checked) = event {
            total += 1;
            done += usize::from(checked);
        }
    }
    (done, total)
}

#[cfg(feature = "tracker")]
/// `markdown` with its `index`th task marker flipped, `None` if it has no
/// such task. Markers are the parser's own, so a `- [ ]` inside a fence or a
/// backtick span is never counted, and only the one byte between the
/// brackets changes: the rest of the body stays byte for byte.
pub(crate) fn toggle_task(markdown: &str, index: usize) -> Option<String> {
    let (checked, range) = Parser::new_ext(markdown, options())
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::TaskListMarker(checked) => Some((checked, range)),
            _ => None,
        })
        .nth(index)?;
    let open = range.start + markdown[range.clone()].find('[')?;
    let mark = open + 1;
    let replacement = if checked { " " } else { "x" };
    let mut flipped = String::with_capacity(markdown.len());
    flipped.push_str(&markdown[..mark]);
    flipped.push_str(replacement);
    flipped.push_str(markdown.get(mark + 1..)?);
    Some(flipped)
}

#[cfg(feature = "tracker")]
fn draw_task_boxes<'a>(events: Vec<Event<'a>>, tasks: &TaskBoxes<'_>) -> Vec<Event<'a>> {
    let mut index = 0usize;
    events
        .into_iter()
        .map(|event| match event {
            Event::TaskListMarker(checked) => {
                let html = task_box(index, checked, tasks);
                index += 1;
                Event::Html(CowStr::from(html))
            }
            other => other,
        })
        .collect()
}

#[cfg(feature = "tracker")]
fn task_box(index: usize, checked: bool, tasks: &TaskBoxes<'_>) -> String {
    let id = format!("issue-task-{index}");
    if !tasks.editable {
        let state = if checked { " checked" } else { "" };
        return format!("<input type=\"checkbox\" id=\"{id}\" disabled{state}> ");
    }
    let (class, label) = if checked {
        ("task-box task-box-checked", tasks.uncheck_label)
    } else {
        ("task-box", tasks.check_label)
    };
    let version = tasks
        .version
        .map(|v| format!("<input type=\"hidden\" name=\"version\" value=\"{}\">", esc(v)))
        .unwrap_or_default();
    format!(
        "<form method=\"post\" action=\"/_issues/task\" class=\"task-form\">{csrf}\
         <input type=\"hidden\" name=\"repo\" value=\"{repo}\">\
         <input type=\"hidden\" name=\"number\" value=\"{number}\">\
         <input type=\"hidden\" name=\"index\" value=\"{index}\">{version}\
         <button type=\"submit\" id=\"{id}\" class=\"{class}\" role=\"checkbox\" aria-checked=\"{checked}\" \
         aria-label=\"{label}\" title=\"{label}\"></button></form> ",
        csrf = tasks.csrf_html,
        repo = esc(tasks.repo),
        number = tasks.number,
        label = esc(label),
    )
}

/// Rewrites `#123`, `!123` and, as `users` says, `@user` inside prose text events
/// into link events. Inline code
/// arrives as `Event::Code` and is never touched; a fenced or indented
/// block's contents arrive as `Event::Text` *between* the code-block tags,
/// which is what `in_code` tracks.
fn link_mentions<'a>(
    events: Vec<Event<'a>>,
    mentions: &HashMap<(MentionKind, u64), String>,
    users: Users,
) -> Vec<Event<'a>> {
    if mentions.is_empty() && users == Users::Plain {
        return events;
    }
    let mut out = Vec::with_capacity(events.len());
    let mut in_code = 0usize;
    let mut in_link = 0usize;
    let mut admitted = (users != Users::Plain).then(UserMentions::default);
    // The parser cuts a text at every character that could have been markup, the
    // `_` of `@john_doe` among them.
    for event in TextMergeStream::new(events.into_iter()) {
        match &event {
            Event::Start(Tag::CodeBlock(_)) => in_code += 1,
            Event::End(TagEnd::CodeBlock) => in_code = in_code.saturating_sub(1),
            Event::Start(Tag::Link { .. }) => in_link += 1,
            Event::End(TagEnd::Link) => in_link = in_link.saturating_sub(1),
            _ => {}
        }
        match event {
            Event::Text(text) if in_code == 0 && in_link == 0 => {
                push_linked_text(&mut out, &text, mentions, admitted.as_mut());
            }
            other => out.push(other),
        }
    }
    out
}

fn push_linked_text<'a>(
    out: &mut Vec<Event<'a>>,
    text: &str,
    mentions: &HashMap<(MentionKind, u64), String>,
    users: Option<&mut UserMentions>,
) {
    let mut links: Vec<(Range<usize>, String)> = scan_number_mentions(text)
        .filter_map(|(span, key)| Some((span, mentions.get(&key)?.clone())))
        .collect();
    if let Some(users) = users {
        links.extend(
            scan_user_mentions(text)
                .filter(|(_, name)| users.admits(name))
                .map(|(span, name)| (span, format!("/_profile/{}", url_encode(name)))),
        );
        links.sort_by_key(|(span, _)| span.start);
    }
    let mut last = 0;
    for (span, href) in links {
        if span.start > last {
            out.push(Event::Text(CowStr::from(text[last..span.start].to_string())));
        }
        out.push(Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            dest_url: CowStr::from(href),
            title: CowStr::Borrowed(""),
            id: CowStr::Borrowed(""),
        }));
        out.push(Event::Text(CowStr::from(text[span.clone()].to_string())));
        out.push(Event::End(TagEnd::Link));
        last = span.end;
    }
    if last < text.len() {
        out.push(Event::Text(CowStr::from(text[last..].to_string())));
    }
}

/// Buffers a fenced code block's text between its `Start`/`End` events (they
/// can arrive as more than one `Event::Text` for a single block) and, once
/// closed, emits one pre-rendered `Event::Html` in its place — everything
/// else passes through [`sanitize_event`] unchanged. The synthesized
/// block's HTML is escaped here (`esc`), so it must NOT be run through
/// `sanitize_event` — that strips `Event::Html` outright, on the
/// assumption it's untrusted raw HTML from the README itself.
fn highlight_code_blocks<'a>(
    parser: impl Iterator<Item = Event<'a>>,
    mut collapsibles: Option<Collapsibles>,
) -> Vec<Event<'a>> {
    let mut out = Vec::new();
    let mut current: Option<(String, String)> = None; // (language token, accumulated text)
    for event in parser {
        let event = match &mut collapsibles {
            Some(open) => match open.take(event, &mut out) {
                Some(event) => event,
                None => continue,
            },
            None => event,
        };
        match event {
            // Only the first word is the language: the rest would be class
            // names of the author's choice.
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(ref info)))
                if let Some(lang) = info.split_whitespace().next() =>
            {
                current = Some((lang.to_string(), String::new()));
            }
            Event::Text(text) if current.is_some() => {
                current.as_mut().expect("just checked is_some").1.push_str(&text);
            }
            Event::End(TagEnd::CodeBlock) if current.is_some() => {
                let (lang, code) = current.take().expect("just checked is_some");
                let html = format!(
                    "<pre class=\"blob\"><code class=\"language-{}\">{}</code></pre>",
                    esc(&lang),
                    esc(&code)
                );
                out.push(Event::Html(CowStr::from(html)));
            }
            other => {
                if let Some(sanitized) = sanitize_event(other) {
                    out.push(sanitized);
                }
            }
        }
    }
    if let Some(open) = &mut collapsibles {
        open.finish(&mut out);
    }
    out
}

fn sanitize_event(event: Event<'_>) -> Option<Event<'_>> {
    match event {
        Event::Html(_) | Event::InlineHtml(_) => None,
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Some(Event::Start(Tag::Link {
            link_type,
            dest_url: sanitize_url(dest_url),
            title,
            id,
        })),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Some(Event::Start(Tag::Image {
            link_type,
            dest_url: sanitize_url(dest_url),
            title,
            id,
        })),
        other => Some(other),
    }
}

fn sanitize_url(url: CowStr<'_>) -> CowStr<'_> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let safe = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || !lower.contains(':'); // relative path or #fragment, no scheme at all
    if safe { url } else { CowStr::Borrowed("#") }
}
