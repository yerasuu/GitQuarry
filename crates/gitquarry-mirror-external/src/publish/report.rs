//! The words for what a preview or a run reports, the same on the settings tab
//! and on the command line.

use super::audit::{Finding, Gate};
use super::filter::ExcludedBy;
use super::rewrite::IdentRole;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::publish_mirrors as t;

pub fn rule_label(rule: &ExcludedBy, locale: Locale) -> String {
    match rule {
        ExcludedBy::Config(pattern) => t::rule_config(locale, pattern),
        ExcludedBy::RepoFile(pattern) => t::rule_repo_file(locale, pattern),
        ExcludedBy::FilterFile => t::rule_filter_file(locale),
        ExcludedBy::Submodule => t::rule_submodule(locale),
        ExcludedBy::NotInAllowlist => t::rule_not_in_allowlist(locale),
    }
}

pub fn gate_label(gate: Gate, locale: Locale) -> String {
    match gate {
        Gate::Filter => t::gate_filter(locale),
        Gate::BlobSet => t::gate_blob_set(locale),
        Gate::License => t::gate_license(locale),
        Gate::Secrets => t::gate_secrets(locale),
        Gate::Identity => t::gate_identity(locale),
        Gate::Host => t::gate_host(locale),
    }
}

pub fn finding_text(finding: &Finding, locale: Locale) -> String {
    match finding {
        Finding::RepoFilterInvalid { error } => t::finding_repo_filter_invalid(locale, error),
        Finding::ExcludedPathPublished { path, rule } => {
            t::finding_excluded_path_published(locale, path, &rule_label(rule, locale))
        }
        Finding::BlobAlsoExcluded {
            sha,
            published_path,
            excluded_path,
        } => match (published_path.is_empty(), excluded_path.is_empty()) {
            (true, _) => t::finding_blob_already_public(locale, sha, excluded_path),
            (false, true) => t::finding_blob_excluded_earlier(locale, sha, published_path),
            (false, false) => t::finding_blob_also_excluded(locale, sha, published_path, excluded_path),
        },
        Finding::LicenseMissing => t::finding_license_missing(locale),
        Finding::SpdxNotDeclared { expected } => t::finding_spdx_not_declared(locale, expected),
        Finding::SpdxMismatch { expected, found } => t::finding_spdx_mismatch(locale, expected, found),
        Finding::Secret { path, sha, rule, line } if path.is_empty() => {
            t::finding_secret_in_message(locale, sha, rule, *line)
        }
        Finding::Secret { path, sha, rule, line } => t::finding_secret(locale, path, sha, rule, *line),
        Finding::SecretScanSkipped { path, sha } => t::finding_secret_scan_skipped(locale, path, sha),
        Finding::UnmappedIdentity {
            email,
            role: IdentRole::Author,
            commits,
            example_commit,
        } => t::finding_unmapped_author(locale, email, *commits, example_commit),
        Finding::UnmappedIdentity {
            email,
            role: IdentRole::Committer,
            commits,
            example_commit,
        } => t::finding_unmapped_committer(locale, email, *commits, example_commit),
        Finding::UnmappedIdentity {
            email,
            role: IdentRole::Tagger,
            commits,
            example_commit,
        } => t::finding_unmapped_tagger(locale, email, *commits, example_commit),
        Finding::HostNotAllowed { error } => t::finding_host_not_allowed(locale, error),
        Finding::PublisherMissing => t::finding_publisher_missing(locale),
    }
}
