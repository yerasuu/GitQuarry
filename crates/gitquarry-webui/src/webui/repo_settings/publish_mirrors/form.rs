//! The add/edit form of a publish mirror: what it shows and how a submission
//! becomes a [`PublishMirror`].

use crate::webui::PreEscaped;
use crate::webui::repo_link;
use crate::webui::repo_settings::{FormChrome, RepoConfForm, checkbox, typed_remote};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::publish_mirrors as t;
use gitquarry_mirror_external::publish::{
    FilterConfig, FilterMode, IdentityMapping, MirrorToken, PublishMirror, PublishMode, Publisher, SecretAllow,
    UnmappedPolicy,
};
use maud::{Html, html};

/// Applies the form's fields over `mirror` (a stored one on edit, so its id
/// survives). `Err` carries a message for the flash; everything that reaches
/// storage is validated again by `publish::create`/`update`.
pub(super) fn mirror_from_form(
    mut mirror: PublishMirror,
    form: &RepoConfForm,
    locale: Locale,
) -> Result<PublishMirror, String> {
    mirror.label = form.label.trim().to_string();
    mirror.remote_url = form.remote_url.trim().to_string();
    // Blank keeps the stored one: the form never shows a token back.
    if !form.token.trim().is_empty() {
        mirror.token = MirrorToken::new(form.token.trim().to_string());
    }
    mirror.enabled = form.mirror_enabled == "1";
    mirror.mode = match form.publish_run_mode.as_str() {
        "" => PublishMode::Snapshot,
        mode => mode.parse().map_err(|_| t::bad_run_mode(locale, mode))?,
    };
    // Only ever by one, and only from the stored epoch: `publish::update`
    // refuses anything else, and refuses an output change without it.
    if form.publish_confirm_epoch_bump == "1" {
        mirror.filter_epoch = mirror.filter_epoch.saturating_add(1);
    }
    let (name, email) = (form.publish_publisher_name.trim(), form.publish_publisher_email.trim());
    mirror.publisher = match (name.is_empty(), email.is_empty()) {
        (true, true) => None,
        (false, false) => Some(Publisher {
            name: name.to_string(),
            email: email.to_string(),
        }),
        _ => return Err(t::publisher_incomplete(locale)),
    };
    mirror.filter = FilterConfig {
        mode: form.publish_mode.parse().unwrap_or_default(),
        include: lines(&form.publish_include).map(str::to_string).collect(),
        exclude: lines(&form.publish_exclude).map(str::to_string).collect(),
        exclude_submodules: form.publish_exclude_submodules == "1",
        strip_empty_dirs: form.publish_strip_empty_dirs == "1",
    };
    mirror.publish_branches = gitquarry_core::domain::repo::parse_csv_field(&form.publish_branches);
    mirror.publish_tags = gitquarry_core::domain::repo::parse_csv_field(&form.publish_tags);
    mirror.identities = lines(&form.publish_identities)
        .map(|line| IdentityMapping::from_line(line).ok_or_else(|| t::bad_identity_line(locale, line)))
        .collect::<Result<_, _>>()?;
    mirror.unmapped = form.publish_unmapped.parse().unwrap_or_default();
    let spdx = form.publish_spdx.trim();
    mirror.spdx = (!spdx.is_empty()).then(|| spdx.to_string());
    mirror.secret_allowlist = lines(&form.publish_secret_allowlist)
        .map(SecretAllow::from_line)
        .collect();
    Ok(mirror)
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| !line.is_empty())
}

/// What the form's inputs show, from a stored mirror or from what the user
/// typed. Never the token, so nothing secret can be echoed back.
struct FormValues {
    label: String,
    remote_url: String,
    enabled: bool,
    history_mode: bool,
    publisher_name: String,
    publisher_email: String,
    exclude_mode: bool,
    include: String,
    exclude: String,
    exclude_submodules: bool,
    strip_empty_dirs: bool,
    branches: String,
    tags: String,
    identities: String,
    passthrough: bool,
    spdx: String,
    allowlist: String,
}

impl FormValues {
    fn of_mirror(mirror: &PublishMirror) -> Self {
        let csv = |set: &std::collections::BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(", ");
        Self {
            label: mirror.label.clone(),
            remote_url: mirror.remote_url.clone(),
            enabled: mirror.enabled,
            history_mode: mirror.mode == PublishMode::History,
            publisher_name: mirror.publisher.as_ref().map_or_else(String::new, |p| p.name.clone()),
            publisher_email: mirror.publisher.as_ref().map_or_else(String::new, |p| p.email.clone()),
            exclude_mode: mirror.filter.mode == FilterMode::Exclude,
            include: mirror.filter.include.join("\n"),
            exclude: mirror.filter.exclude.join("\n"),
            exclude_submodules: mirror.filter.exclude_submodules,
            strip_empty_dirs: mirror.filter.strip_empty_dirs,
            branches: csv(&mirror.publish_branches),
            tags: csv(&mirror.publish_tags),
            identities: mirror
                .identities
                .iter()
                .map(IdentityMapping::to_line)
                .collect::<Vec<_>>()
                .join("\n"),
            passthrough: mirror.unmapped == UnmappedPolicy::Passthrough,
            spdx: mirror.spdx.clone().unwrap_or_default(),
            allowlist: mirror
                .secret_allowlist
                .iter()
                .map(SecretAllow::to_line)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// The raw fields as submitted, so a value the validation refused is
    /// still there to correct. `mirror` is the one the form edits.
    fn of_form(form: &RepoConfForm, mirror: &PublishMirror) -> Self {
        Self {
            label: form.label.clone(),
            remote_url: typed_remote(form, &mirror.remote_url).to_string(),
            enabled: form.mirror_enabled == "1",
            history_mode: form.publish_run_mode == "history",
            publisher_name: form.publish_publisher_name.clone(),
            publisher_email: form.publish_publisher_email.clone(),
            exclude_mode: form.publish_mode == "exclude",
            include: form.publish_include.clone(),
            exclude: form.publish_exclude.clone(),
            exclude_submodules: form.publish_exclude_submodules == "1",
            strip_empty_dirs: form.publish_strip_empty_dirs == "1",
            branches: form.publish_branches.clone(),
            tags: form.publish_tags.clone(),
            identities: form.publish_identities.clone(),
            passthrough: form.publish_unmapped == "passthrough",
            spdx: form.publish_spdx.clone(),
            allowlist: form.publish_secret_allowlist.clone(),
        }
    }
}

/// `retry` is the rejected submission of this very form, if there was one.
/// It supplies the typed values and, on an edit, the etag the browser
/// loaded, so a conflict stays a conflict.
pub(super) fn render_form(
    repo_name: &str,
    existing: Option<(&PublishMirror, &str)>,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    let FormChrome { csrf, confirm, locale } = forms;
    let action_url = repo_link(repo_name, "settings", "").to_string();
    // One form per mirror on the page, plus the empty one.
    let id_prefix = existing.map_or("new", |(mirror, _)| mirror.id.as_str());
    let id = |name: &str| format!("publish-mirror-{id_prefix}-{name}");
    let default = PublishMirror::default();
    let (mirror, stored_etag) = existing.unwrap_or((&default, ""));
    let etag = retry.map_or(stored_etag, |f| f.publish_mirror_etag.as_str());
    let v = retry.map_or_else(
        || FormValues::of_mirror(mirror),
        |form| FormValues::of_form(form, mirror),
    );
    html! {
        form method="post" action=(&action_url) {
            (PreEscaped(csrf))
            @if existing.is_some() {
                input type="hidden" name="conf_action" value="edit_publish_mirror";
                input type="hidden" name="publish_mirror_id" value=(mirror.id);
                input type="hidden" name="publish_mirror_etag" value=(etag);
            } @else {
                input type="hidden" name="conf_action" value="add_publish_mirror";
            }
            div class="field" {
                label for=(id("label")) { (t::field_label(locale)) }
                input name="label" value=(v.label) id=(id("label"));
            }
            div class="field" {
                label for=(id("remote_url")) { (t::field_remote_url(locale)) }
                input type="url" name="remote_url" value=(v.remote_url) required size="40" id=(id("remote_url"));
            }
            div class="field" {
                label for=(id("token")) { (t::field_token(locale)) }
                input type="password" name="token" size="24" autocomplete="off"
                    placeholder=(if existing.is_some() && !mirror.token.is_empty() { t::token_placeholder_keep(locale) } else { t::token_placeholder_new(locale) }) id=(id("token"));
                @if existing.is_some() && !mirror.token.is_empty() {
                    span class="hint" { (gitquarry_i18n::shared::settings::mirror_token_host_change_hint(locale)) }
                }
            }
            (checkbox("mirror_enabled", v.enabled, &t::field_enabled(locale)))
            div class="field" {
                label for=(id("publish_run_mode")) { (t::field_run_mode(locale)) }
                select name="publish_run_mode" id=(id("publish_run_mode")) {
                    option value="snapshot" selected[!v.history_mode] { (t::run_mode_snapshot(locale)) }
                    option value="history" selected[v.history_mode] { (t::run_mode_history(locale)) }
                }
            }
            div class="field" {
                label for=(id("publish_publisher_name")) { (t::field_publisher_name(locale)) }
                input name="publish_publisher_name" value=(v.publisher_name) size="24" id=(id("publish_publisher_name"));
            }
            div class="field" {
                label for=(id("publish_publisher_email")) { (t::field_publisher_email(locale)) }
                input type="email" name="publish_publisher_email" value=(v.publisher_email) size="30" id=(id("publish_publisher_email"));
            }
            div class="field" {
                label for=(id("publish_mode")) { (t::field_mode(locale)) }
                select name="publish_mode" id=(id("publish_mode")) {
                    option value="allowlist" selected[!v.exclude_mode] { (t::mode_allowlist(locale)) }
                    option value="exclude" selected[v.exclude_mode] { (t::mode_exclude(locale)) }
                }
            }
            div class="field" {
                label for=(id("publish_include")) { (t::field_include(locale)) }
                textarea name="publish_include" rows="4" cols="40" id=(id("publish_include")) { (v.include) }
            }
            div class="field" {
                label for=(id("publish_exclude")) { (t::field_exclude(locale)) }
                textarea name="publish_exclude" rows="4" cols="40" id=(id("publish_exclude")) { (v.exclude) }
            }
            (checkbox("publish_exclude_submodules", v.exclude_submodules, &t::field_exclude_submodules(locale)))
            (checkbox("publish_strip_empty_dirs", v.strip_empty_dirs, &t::field_strip_empty_dirs(locale)))
            div class="field" {
                label for=(id("publish_branches")) { (t::field_branches(locale)) }
                input name="publish_branches" value=(v.branches) size="30" id=(id("publish_branches"));
            }
            div class="field" {
                label for=(id("publish_tags")) { (t::field_tags(locale)) }
                input name="publish_tags" value=(v.tags) size="30" id=(id("publish_tags"));
            }
            div class="field" {
                label for=(id("publish_identities")) { (t::field_identities(locale)) }
                textarea name="publish_identities" rows="3" cols="60" id=(id("publish_identities")) { (v.identities) }
            }
            div class="field" {
                label for=(id("publish_unmapped")) { (t::field_unmapped(locale)) }
                select name="publish_unmapped" id=(id("publish_unmapped")) {
                    option value="block" selected[!v.passthrough] { (t::unmapped_block(locale)) }
                    option value="passthrough" selected[v.passthrough] { (t::unmapped_passthrough(locale)) }
                }
            }
            div class="field" {
                label for=(id("publish_spdx")) { (t::field_spdx(locale)) }
                input name="publish_spdx" value=(v.spdx) size="20" id=(id("publish_spdx"));
            }
            div class="field" {
                label for=(id("publish_secret_allowlist")) { (t::field_secret_allowlist(locale)) }
                textarea name="publish_secret_allowlist" rows="3" cols="60" id=(id("publish_secret_allowlist")) { (v.allowlist) }
            }
            @if existing.is_some() {
                fieldset {
                    legend { (t::field_epoch(locale, mirror.filter_epoch)) }
                    div class="field" {
                        label {
                            // Never pre-checked, not even on a retry: each bump
                            // is its own explicit decision.
                            input type="checkbox" name="publish_confirm_epoch_bump" value="1";
                            " " strong { (t::confirm_epoch_bump(locale)) }
                        }
                    }
                }
            }
            (confirm.field(&id("reauth"), locale))
            p { button type="submit" { (if existing.is_some() { t::save_button(locale) } else { t::add_button(locale) }) } }
        }
    }
}
