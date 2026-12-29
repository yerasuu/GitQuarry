//! What a publish mirror reports: the dry-run preview and the record of its
//! last runs, with every gate finding in words.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::publish_mirrors as t;
use gitquarry_mirror_external::publish::audit::GateReport;
use gitquarry_mirror_external::publish::log::{GateRecord, PublishRun, RunOutcome};
use gitquarry_mirror_external::publish::preview::{Preview, PublicSide, RefPreview};
use gitquarry_mirror_external::publish::report::{finding_text, gate_label, rule_label};
use gitquarry_mirror_external::publish::{self, PublishMode};
use maud::{Html, html};

fn render_gate(report: &GateReport, locale: Locale) -> Html {
    html! {
        tr {
            td { (gate_label(report.gate, locale)) }
            td {
                @if report.passed() {
                    span class="badge ok" { (t::gate_pass(locale)) }
                } @else {
                    span class="badge danger" { (t::gate_blocked(locale)) }
                    ul {
                        @for finding in &report.findings {
                            li { (finding_text(finding, locale)) }
                        }
                    }
                }
            }
        }
    }
}

fn render_ref(r: &RefPreview, history: bool, locale: Locale) -> Html {
    html! {
        h5 { code { (r.ref_name) } }
        @if let Some(error) = &r.error {
            p class="flash flash-err" { (t::ref_error(locale)) ": " (error) }
        } @else if r.skipped {
            p class="muted" { em { (t::ref_skipped(locale)) } }
        } @else {
            @if let Some(sha) = &r.foreign_head {
                p class="flash flash-err" { (t::preview_foreign(locale, sha)) }
            }
            @if let Some(sha) = &r.moved_tag {
                p class="flash flash-err" { (t::preview_moved_tag(locale, sha)) }
            }
            @if r.public_missing {
                p class="flash flash-err" { (t::preview_public_missing(locale)) }
            }
            @if r.history_truncated {
                p class="flash flash-err" { (t::history_truncated(locale, publish::preview::MAX_PREVIEW_COMMITS)) }
            }
            dl {
                dt { (t::private_head(locale)) } dd { code { (r.private_head) } }
                dt { (t::public_head(locale)) }
                dd {
                    @match &r.public_head {
                        Some(sha) => {
                            code { (sha) }
                            @if r.unchanged { " " em { "(" (t::public_head_unchanged(locale)) ")" } }
                        }
                        None => em { (t::public_head_none(locale)) },
                    }
                }
                dt { (t::published_commits(locale)) } dd { (r.published_commits) }
                @if let Some(collapsed) = r.collapsed_commits {
                    dt { (t::collapsed_commits(locale)) } dd { (collapsed) }
                }
                @if history {
                    dt { (t::commits_to_rewrite(locale)) } dd { (r.commits_to_rewrite) }
                    dt { (t::commits_reused(locale)) } dd { (r.commits_reused) }
                }
            }
            div class="scroll-x" {
                table class="list" {
                    @for gate in &r.gates { (render_gate(gate, locale)) }
                }
            }
            strong { (t::excluded_heading(locale)) }
            @if r.excluded.is_empty() {
                p class="muted" { em { (t::excluded_none(locale)) } }
            } @else {
                ul {
                    @for (rule, count) in &r.excluded {
                        li { (rule_label(rule, locale)) ": " (count) }
                    }
                }
            }
            details {
                summary { (t::published_paths(locale, r.published_paths_total)) }
                @if r.published_paths.len() < r.published_paths_total {
                    p class="muted" { em { (t::paths_truncated(locale, r.published_paths.len(), r.published_paths_total)) } }
                }
                ul {
                    @for path in &r.published_paths { li { code { (path) } } }
                }
            }
        }
    }
}

/// Truncation is the only thing keeping the preview from passing.
fn only_truncated(preview: &Preview) -> bool {
    preview.host.passed()
        && !preview.epoch_bump_needed
        && preview.public_side == PublicSide::Listed
        && !preview.refs.is_empty()
        && preview.refs.iter().any(|r| r.history_truncated)
        && preview.refs.iter().all(|r| {
            r.error.is_none()
                && r.foreign_head.is_none()
                && r.moved_tag.is_none()
                && r.gates.iter().all(GateReport::passed)
        })
}

/// `history` is whether the mirror publishes its history, the only mode
/// with epochs, force pushes and rewrite counts to show.
pub(super) fn render_preview(label: &str, preview: &Preview, history: bool, locale: Locale) -> Html {
    html! {
        div class="publish-preview" {
            h4 { (t::preview_heading(locale, label)) }
            @if history {
                p { (t::preview_epoch(locale, preview.epoch)) }
                @if preview.epoch_bump_needed {
                    p class="flash flash-err" { (t::preview_bump_needed(locale)) }
                }
                @if preview.force_push {
                    p class="flash flash-err" { strong { (t::preview_force_push(locale)) } }
                }
            }
            @if preview.passed() {
                p class="flash flash-ok" { (t::preview_verdict_pass(locale)) }
            } @else if only_truncated(preview) {
                p class="flash flash-err" { (t::preview_verdict_truncated(locale)) }
            } @else {
                p class="flash flash-err" { (t::preview_verdict_blocked(locale)) }
            }
            @match &preview.public_side {
                PublicSide::NoToken => p class="flash flash-err" { (t::preview_no_token(locale)) },
                PublicSide::Unreachable(error) => p class="flash flash-err" { (t::preview_unreachable(locale, error)) },
                PublicSide::NotAsked | PublicSide::Listed => {}
            }
            div class="scroll-x" {
                table class="list" { (render_gate(&preview.host, locale)) }
            }
            @if preview.refs.is_empty() {
                p { em { (t::preview_no_refs(locale)) } }
            }
            @for r in &preview.refs { (render_ref(r, history, locale)) }
        }
    }
}

fn outcome_badge(outcome: RunOutcome, locale: Locale) -> Html {
    let (text, class) = match outcome {
        RunOutcome::Published => (t::outcome_published(locale), "badge ok"),
        RunOutcome::Unchanged => (t::outcome_unchanged(locale), "badge"),
        RunOutcome::Blocked => (t::outcome_blocked(locale), "badge danger"),
        RunOutcome::Diverged => (t::outcome_diverged(locale), "badge warn"),
        RunOutcome::Failed => (t::outcome_failed(locale), "badge danger"),
    };
    html! { span class=(class) { (text) } }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn render_gate_record(record: &GateRecord, locale: Locale) -> Html {
    html! {
        li {
            (gate_label(record.gate, locale)) ": "
            @if record.passed() {
                (t::gate_pass(locale))
            } @else {
                strong { (t::gate_blocked(locale)) }
                ul {
                    @for finding in &record.findings { li { (finding_text(finding, locale)) } }
                    @if record.omitted > 0 { li { em { (t::findings_omitted(locale, record.omitted)) } } }
                }
            }
        }
    }
}

pub(super) fn render_runs(runs: &[PublishRun], locale: Locale) -> Html {
    html! {
        details {
            summary { (t::runs_heading(locale, runs.len())) }
            @if runs.is_empty() {
                p class="muted" { em { (t::runs_none(locale)) } }
            } @else {
                div class="scroll-x" {
                    table class="list" {
                        tr {
                            th { (t::run_started(locale)) }
                            th { (t::run_outcome(locale)) }
                            th { (t::run_refs(locale)) }
                            th { (t::run_gates(locale)) }
                            th { (t::run_duration(locale)) }
                        }
                        @for run in runs {
                            tr {
                                td { (run.started_at) }
                                td {
                                    (outcome_badge(run.outcome, locale))
                                    @if run.mode == PublishMode::History {
                                        br;
                                        small {
                                            @if let Some(epoch) = run.epoch { (t::run_epoch(locale, epoch)) " " }
                                            @if run.forced { strong { (t::run_forced(locale)) } " " }
                                            (t::run_history_counts(
                                                locale,
                                                run.commits_rewritten,
                                                run.commits_reused,
                                                run.commits_collapsed,
                                            ))
                                        }
                                    }
                                    @if let Some(error) = &run.error { br; small { (error) } }
                                }
                                td {
                                    @for r in &run.refs {
                                        div {
                                            code { (r.ref_name) } " "
                                            code { (short(&r.private_head)) } " → "
                                            @match &r.public_head {
                                                Some(head) => code { (short(head)) },
                                                None => em { "—" },
                                            }
                                            " " (t::run_counts(locale, r.published_files, r.excluded_entries))
                                        }
                                    }
                                }
                                td {
                                    @if run.gates_passed() {
                                        (t::gate_pass(locale))
                                    } @else {
                                        ul {
                                            @if let Some(host) = &run.host { (render_gate_record(host, locale)) }
                                            @for r in &run.refs {
                                                @for gate in r.gates.iter().filter(|g| !g.passed()) {
                                                    (render_gate_record(gate, locale))
                                                }
                                            }
                                        }
                                    }
                                }
                                td { (t::run_duration_ms(locale, run.duration_ms)) }
                            }
                        }
                    }
                }
            }
        }
    }
}
