//! Which crates answer requests, and why nothing of a confidential issue is in what
//! the ones without issues answer. The crates that do have them go over their own
//! routes: `web_leak_matrix` in the tracker, `api_leak_matrix` in core and
//! `webui_leak_matrix` in the web UI.

use gitquarry_test_support::registered_routes;
use std::collections::BTreeSet;
use std::path::Path;

const WITH_A_MATRIX: [&str; 3] = ["gitquarry-core", "gitquarry-tracker", "gitquarry-webui"];

/// What some routes tell, and which they are.
type Reason = (&'static str, &'static [&'static str]);

/// Each crate, and its routes by what they tell.
const WITHOUT_ISSUES: &[(&str, &[Reason])] = &[
    (
        "gitquarry-artifacts",
        &[(
            "packages and files that somebody published",
            &[
                ".fallback(handler_unmatched)",
                "DELETE /_internal/packages/{format}/{name}",
                "DELETE /_internal/packages/{format}/{name}/versions/{version}",
                "DELETE /_packages/npm/{name}/-/{filename}/-rev/{rev}",
                "DELETE /_packages/npm/{name}/-rev/{rev}",
                "GET /_internal/health",
                "GET /_packages/npm/{name}",
                "GET /_packages/npm/{name}/-/{filename}",
                "GET /_packages/raw/{name}/{version}/{filename}",
                "HEAD /_packages/npm/{name}/-/{filename}",
                "HEAD /_packages/raw/{name}/{version}/{filename}",
                "PUT /_packages/npm/{name}",
                "PUT /_packages/npm/{name}/-rev/{rev}",
                "PUT /_packages/raw/{name}/{version}/{filename}",
            ],
        )],
    ),
    (
        "gitquarry-federation",
        &[
            (
                "what this instance says of itself, its peers and its bans",
                &[
                    "GET /_api/banned-peers",
                    "GET /_api/instance",
                    "GET /_federation/gossip/peers",
                    "GET /_federation/sister/bans",
                    "GET /_internal-out/credential/{peer_name}",
                    "GET /_internal-out/peer/{name}",
                    "GET /_internal-out/peers",
                    "GET /_internal/health",
                    "GET /_peers",
                    "POST /_federation/gossip/announce",
                    "POST /_federation/sister/ban-event",
                    "POST /_federation/sister/end",
                    "POST /_federation/sister/handshake",
                    "POST /_federation/sister/verify",
                    "POST /_peers",
                ],
            ),
            (
                "tokens, by their owner",
                &[
                    "GET /_account/tokens",
                    "POST /_account/tokens",
                    "POST /_internal-out/tokens/resolve",
                    "POST /_internal-out/tokens/revoke-owner",
                ],
            ),
            (
                "repos and merge requests as core's loopback API gives them, which `api_leak_matrix` classifies",
                &[
                    "GET /_api/pulls",
                    "GET /_api/pulls/detail",
                    "GET /_api/repos",
                    "GET /_api/repos/{*name}",
                    "GET /_internal-out/peer-repos",
                    "POST /_api/pulls",
                    "POST /_api/pulls/comment",
                    "POST /_api/pulls/merge",
                    "POST /_internal-out/fork",
                    "POST /_remote_pulls/comment",
                    "POST /_remote_pulls/create",
                ],
            ),
        ],
    ),
    (
        "gitquarry-server",
        &[(
            "the setup of an instance that has nothing yet",
            &[".route(SETUP_PATH)", "GET /"],
        )],
    ),
];

#[test]
fn every_crate_that_answers_requests_is_classified() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut serving = BTreeSet::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let src = crates.join(&name).join("src");
        // Its servers stand in for other programs, and only in tests.
        if name == "gitquarry-test-support" || !src.is_dir() {
            continue;
        }
        let registered = registered_routes(&src);
        if registered.is_empty() {
            continue;
        }
        if let Some((_, reasons)) = WITHOUT_ISSUES.iter().find(|(known, _)| *known == name) {
            let routes = reasons.iter().flat_map(|(_, routes)| *routes);
            let classified: BTreeSet<String> = routes.map(|route| (*route).to_string()).collect();
            assert_eq!(
                registered, classified,
                "say in `WITHOUT_ISSUES` what a new route of {name} tells of a confidential issue"
            );
        }
        serving.insert(name);
    }
    let known: BTreeSet<String> = WITHOUT_ISSUES
        .iter()
        .map(|(name, _)| *name)
        .chain(WITH_A_MATRIX)
        .map(str::to_string)
        .collect();
    assert_eq!(serving, known, "a crate started or stopped answering requests");
}
