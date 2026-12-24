//! What `gitquarry repos` prints on stdout: tab-separated tables with a
//! header row, or one JSON document, so a script can read either without
//! scraping prose.

use super::reconcile;
use super::usage::Usage;
use gitquarry_core::domain::repo_batch::{ApplyReport, ItemOutcome, Plan, SkipReason, Skipped};
use gitquarry_core::domain::repo_select::RepoRow;
use gitquarry_core::storage::entities::OwnerRef;
use serde_json::{Value, json};
use std::fmt::Write;

fn owner(row: &RepoRow) -> String {
    owner_label(row.owner.as_ref())
}

fn owner_label(owner: Option<&OwnerRef>) -> String {
    match owner {
        Some(OwnerRef::User(uid)) => format!("user:{uid}"),
        Some(OwnerRef::Group(uid)) => format!("group:{uid}"),
        None => "-".to_string(),
    }
}

fn stamp(at: Option<u64>) -> String {
    at.map_or_else(|| "-".to_string(), |at| at.to_string())
}

pub(super) fn skip_reason(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::AlreadyDone => "already_done",
        SkipReason::Deleted => "deleted",
        SkipReason::NotDeleted => "not_deleted",
        SkipReason::TargetTaken => "target_taken",
        SkipReason::InvalidTarget => "invalid_target",
    }
}

fn outcome(outcome: &ItemOutcome) -> (&'static str, Option<&str>) {
    match outcome {
        ItemOutcome::Applied => ("applied", None),
        ItemOutcome::Conflict => ("conflict", None),
        ItemOutcome::TargetTaken => ("target_taken", None),
        ItemOutcome::OverQuota => ("over_quota", None),
        ItemOutcome::Failed(why) => ("failed", Some(why)),
    }
}

pub(super) fn rows_table(rows: &[RepoRow]) -> String {
    let mut out = String::from("uid\tname\towner\tvisibility\tarchived\tdeleted_at\tlast_push\tbytes\n");
    for row in rows {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            row.uid,
            row.full_name,
            owner(row),
            row.visibility,
            row.archived,
            stamp(row.deleted_at),
            stamp(row.last_push),
            row.total_bytes()
        );
    }
    out
}

pub(super) fn rows_json(rows: &[RepoRow]) -> Value {
    json!({
        "repos": rows.iter().map(|row| json!({
            "uid": row.uid.as_str(),
            "name": row.full_name,
            "owner": owner(row),
            "visibility": row.visibility.to_string(),
            "archived": row.archived,
            "deleted_at": row.deleted_at,
            "last_push": row.last_push,
            "created_at": row.created_at,
            "bytes": row.total_bytes(),
        })).collect::<Vec<_>>(),
    })
}

fn skipped_table(out: &mut String, skipped: &[Skipped]) {
    for s in skipped {
        let _ = writeln!(out, "skip\t{}\t{}\t{}", s.uid, s.full_name, skip_reason(s.reason));
    }
}

fn skipped_json(skipped: &[Skipped]) -> Vec<Value> {
    skipped
        .iter()
        .map(|s| json!({"uid": s.uid.as_str(), "name": s.full_name, "reason": skip_reason(s.reason)}))
        .collect()
}

pub(super) fn plan_table(plan: &Plan) -> String {
    let mut out = String::from("kind\tuid\tname\ttarget\tdrops_grants_of\n");
    for item in &plan.items {
        let drops = match item.drops_grants_of.as_slice() {
            [] => "-".to_string(),
            users => users.join(","),
        };
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{drops}",
            plan.action.slug(),
            item.uid,
            item.full_name,
            item.target_full_name.as_deref().unwrap_or("-")
        );
    }
    skipped_table(&mut out, &plan.skipped);
    let _ = writeln!(out, "plan-digest\t{}", plan.digest);
    out
}

pub(super) fn plan_json(plan: &Plan) -> Value {
    json!({
        "action": plan.action.slug(),
        "applied": false,
        "plan_digest": plan.digest,
        "items": plan.items.iter().map(|item| json!({
            "uid": item.uid.as_str(),
            "name": item.full_name,
            "target": item.target_full_name,
            "drops_grants_of": item.drops_grants_of,
        })).collect::<Vec<_>>(),
        "skipped": skipped_json(&plan.skipped),
    })
}

pub(super) fn report_table(report: &ApplyReport) -> String {
    let mut out = String::from("kind\tuid\tname\tresult\n");
    for r in &report.results {
        let (name, why) = outcome(&r.outcome);
        let _ = writeln!(
            out,
            "result\t{}\t{}\t{}{}",
            r.uid,
            r.full_name,
            name,
            why.map_or(String::new(), |w| format!(": {w}"))
        );
    }
    skipped_table(&mut out, &report.skipped);
    let _ = writeln!(out, "plan-digest\t{}", report.digest);
    out
}

pub(super) fn report_json(report: &ApplyReport) -> Value {
    json!({
        "applied": true,
        "plan_digest": report.digest,
        "results": report.results.iter().map(|r| {
            let (name, why) = outcome(&r.outcome);
            json!({"uid": r.uid.as_str(), "name": r.full_name, "result": name, "error": why})
        }).collect::<Vec<_>>(),
        "skipped": skipped_json(&report.skipped),
    })
}

fn percent(used: u64, limit: u64) -> Option<u64> {
    (limit > 0).then(|| (u128::from(used) * 100 / u128::from(limit)) as u64)
}

pub(super) fn usage_table(usage: &Usage) -> String {
    let mut out = String::from("kind\towner\trepos\tselected_bytes\tused_bytes\tquota_bytes\tpercent\n");
    for o in &usage.owners {
        let num = |n: Option<u64>| n.map_or_else(|| "-".to_string(), |n| n.to_string());
        let pct = o.used.zip(o.limit).and_then(|(u, l)| percent(u, l));
        let _ = writeln!(
            out,
            "owner\t{}\t{}\t{}\t{}\t{}\t{}",
            owner_label(o.owner.as_ref()),
            o.repos,
            o.selected_bytes,
            num(o.used),
            num(o.limit),
            num(pct)
        );
    }
    let _ = writeln!(out, "kind\tuid\tname\towner\tlast_push\tbytes");
    for row in &usage.top {
        let _ = writeln!(
            out,
            "top\t{}\t{}\t{}\t{}\t{}",
            row.uid,
            row.full_name,
            owner(row),
            stamp(row.last_push),
            row.total_bytes()
        );
    }
    out
}

pub(super) fn usage_json(usage: &Usage) -> Value {
    json!({
        "owners": usage.owners.iter().map(|o| json!({
            "owner": owner_label(o.owner.as_ref()),
            "repos": o.repos,
            "selected_bytes": o.selected_bytes,
            "used_bytes": o.used,
            "quota_bytes": o.limit,
            "percent": o.used.zip(o.limit).and_then(|(u, l)| percent(u, l)),
        })).collect::<Vec<_>>(),
        "top": rows_json(&usage.top)["repos"],
    })
}

fn reconcile_state(state: &reconcile::State) -> (&'static str, Option<&str>) {
    match state {
        reconcile::State::InSync => ("in_sync", None),
        reconcile::State::Drifted => ("drifted", None),
        reconcile::State::Corrected => ("corrected", None),
        reconcile::State::Purging => ("purging", None),
        reconcile::State::Conflict => ("conflict", None),
        reconcile::State::Failed(why) => ("failed", Some(why)),
    }
}

pub(super) fn reconcile_table(entries: &[reconcile::Entry]) -> String {
    let mut out = String::from("uid\tname\trecorded\tactual\tdelta\tstate\n");
    for e in entries {
        let (state, why) = reconcile_state(&e.state);
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{:+}\t{state}{}",
            e.row.uid,
            e.row.full_name,
            e.recorded,
            e.actual,
            e.delta(),
            why.map_or_else(String::new, |w| format!(": {w}"))
        );
    }
    out
}

pub(super) fn reconcile_json(entries: &[reconcile::Entry], applied: bool) -> Value {
    json!({
        "applied": applied,
        "repos": entries.iter().map(|e| {
            let (state, why) = reconcile_state(&e.state);
            json!({
                "uid": e.row.uid.as_str(),
                "name": e.row.full_name,
                "recorded_bytes": e.recorded,
                "actual_bytes": e.actual,
                "delta_bytes": e.delta(),
                "state": state,
                "error": why,
            })
        }).collect::<Vec<_>>(),
    })
}
