use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::*;

fn linked(names: &[&str]) -> Vec<Peer> {
    names
        .iter()
        .map(|name| Peer {
            name: name.to_string(),
            web_base_url: format!("https://{name}.example"),
            git_base_url: format!("https://{name}.example"),
            ..Default::default()
        })
        .collect()
}

#[test]
fn report_upserts_and_accumulates_distinct_reporters() {
    let table = GossipTable::default();
    table.report("acme", "https://acme.example", "https://acme.example", Some("peer-a"));
    table.report("acme", "https://acme.example", "https://acme.example", Some("peer-b"));
    let snap = table.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].name, "acme");
}

#[test]
fn auto_link_requires_both_enough_linked_sources_and_enough_age() {
    let table = GossipTable::default();
    table.report("acme", "https://acme.example", "https://acme.example", Some("linked-a"));
    table.report("acme", "https://acme.example", "https://acme.example", Some("linked-b"));

    let linked = linked(&["linked-a", "linked-b"]);
    // Only 2 qualifying sources, threshold is 3: not yet eligible even though old enough (age 0 >= 0).
    assert!(table.auto_link_candidates(3, 0, &linked).is_empty());
    // Lower the bar to 2 sources: now eligible (age requirement is 0).
    assert_eq!(table.auto_link_candidates(2, 0, &linked).len(), 1);
}

#[test]
fn another_instance_announcing_a_known_name_never_takes_its_entry_over() {
    let table = GossipTable::default();
    table.report("acme", "https://acme.example", "https://acme.example", Some("linked-a"));
    table.report("acme", "https://acme.example", "https://acme.example", Some("linked-b"));
    let linked = linked(&["linked-a", "linked-b"]);

    table.report("acme", "https://evil.example", "https://evil.example", None);
    table.report("acme", "https://evil.example", "https://evil.example", Some("linked-a"));

    let snap = table.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].web_base_url, "https://acme.example");
    assert_eq!(snap[0].git_base_url, "https://acme.example");
    let promoted = table.auto_link_candidates(2, 0, &linked);
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].web_base_url, "https://acme.example");
}

#[test]
fn report_refuses_a_name_no_peer_could_be_linked_under() {
    let table = GossipTable::default();
    let long = "n".repeat(129);
    for name in ["../x", "a/b", "a\nb", "a\u{0}b", "..", long.as_str()] {
        table.report(name, "https://acme.example", "https://acme.example", None);
    }
    assert!(table.snapshot().is_empty());
}

#[test]
fn report_refuses_an_oversized_or_malformed_url() {
    let table = GossipTable::default();
    let long = format!("https://acme.example/{}", "p".repeat(600));
    table.report("acme", &long, "https://acme.example", None);
    table.report("acme", "https://acme.example", &long, None);
    table.report("acme", "javascript:alert(1)", "https://acme.example", None);
    table.report("acme", "https://acme.example", "file:///etc", None);
    assert!(table.snapshot().is_empty());
}

#[test]
fn one_linked_peer_vouches_for_a_bounded_number_of_candidates() {
    let table = GossipTable::default();
    for i in 0..200 {
        let url = format!("https://c{i}.example");
        table.report(&format!("c{i}"), &url, &url, Some("linked-a"));
    }
    let linked = linked(&["linked-a"]);
    assert!(table.auto_link_candidates(1, 0, &linked).len() <= 64);
}

#[test]
fn an_anonymous_flood_never_evicts_a_corroborated_candidate() {
    let table = GossipTable::default();
    table.report("acme", "https://acme.example", "https://acme.example", Some("linked-a"));
    // `last_seen` has one-second resolution: make the flood strictly newer
    // so the old oldest-first eviction would pick the corroborated entry.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    for i in 0..600 {
        let url = format!("https://flood{i}.example");
        table.report(&format!("flood{i}"), &url, &url, None);
    }
    let linked = linked(&["linked-a"]);
    let promoted = table.auto_link_candidates(1, 0, &linked);
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].name, "acme");
    assert!(table.snapshot().len() <= 500);
}

#[test]
fn auto_link_ignores_reporters_that_arent_currently_linked() {
    let table = GossipTable::default();
    table.report(
        "acme",
        "https://acme.example",
        "https://acme.example",
        Some("stranger-1"),
    );
    table.report(
        "acme",
        "https://acme.example",
        "https://acme.example",
        Some("stranger-2"),
    );
    table.report(
        "acme",
        "https://acme.example",
        "https://acme.example",
        Some("stranger-3"),
    );
    let linked = linked(&[]);
    assert!(table.auto_link_candidates(3, 0, &linked).is_empty());
}

#[test]
fn auto_link_never_reoffers_an_already_linked_name() {
    let table = GossipTable::default();
    table.report("acme", "https://acme.example", "https://acme.example", Some("linked-a"));
    let linked = linked(&["acme", "linked-a"]);
    assert!(table.auto_link_candidates(1, 0, &linked).is_empty());
}

#[test]
fn report_refuses_a_candidate_whose_git_is_on_another_host() {
    let table = GossipTable::default();
    table.report(
        "acme",
        "https://acme.example",
        "ssh://git.elsewhere.example",
        Some("linked-a"),
    );
    table.report("acme", "https://acme.example", "https://acme.example.evil", None);
    assert!(table.snapshot().is_empty());

    table.report("acme", "https://acme.example", "ssh://acme.example:2222", None);
    assert_eq!(table.snapshot().len(), 1);
}

#[test]
fn report_ignores_an_empty_name_or_url() {
    let table = GossipTable::default();
    table.report("", "https://acme.example", "https://acme.example", None);
    table.report("acme", "", "", None);
    assert!(table.snapshot().is_empty());
}
