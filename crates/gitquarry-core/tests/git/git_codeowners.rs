use gitquarry_core::git::codeowners::*;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn parse_skips_comments_and_blank_lines() {
    let rules = parse(
        "\
# top comment
*.rs @alice

docs/ @bob @carol
",
    );
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].pattern, "*.rs");
    assert_eq!(rules[0].owners, vec!["alice".to_string()]);
    assert_eq!(rules[1].pattern, "docs/");
    assert_eq!(rules[1].owners, vec!["bob".to_string(), "carol".to_string()]);
}

#[test]
fn parse_strips_leading_at_from_owners() {
    let rules = parse("*.md @alice");
    assert_eq!(rules[0].owners, vec!["alice".to_string()]);
}

#[test]
fn parse_skips_a_line_with_no_owners() {
    let rules = parse("*.rs\ndocs/ @alice");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].pattern, "docs/");
}

#[test]
fn exact_path_matches_only_itself() {
    let rules = parse("src/lib.rs @alice");
    assert_eq!(owners_for_path(&rules, "src/lib.rs"), ["alice"]);
    assert!(owners_for_path(&rules, "src/main.rs").is_empty());
}

#[test]
fn directory_pattern_matches_everything_under_it() {
    let rules = parse("docs/ @alice");
    assert_eq!(owners_for_path(&rules, "docs/readme.md"), ["alice"]);
    assert_eq!(owners_for_path(&rules, "docs/sub/deep.md"), ["alice"]);
    assert_eq!(owners_for_path(&rules, "docs"), ["alice"]);
    assert!(owners_for_path(&rules, "src/docs/x.md").is_empty());
}

#[test]
fn bare_glob_matches_repo_wide_by_basename() {
    let rules = parse("*.rs @alice");
    assert_eq!(owners_for_path(&rules, "lib.rs"), ["alice"]);
    assert_eq!(owners_for_path(&rules, "src/deep/lib.rs"), ["alice"]);
    assert!(owners_for_path(&rules, "lib.txt").is_empty());
}

#[test]
fn single_star_never_crosses_a_path_segment() {
    let rules = parse("src/*.rs @alice");
    assert_eq!(owners_for_path(&rules, "src/lib.rs"), ["alice"]);
    assert!(owners_for_path(&rules, "src/deep/lib.rs").is_empty());
}

#[test]
fn double_star_matches_any_depth() {
    let rules = parse("**/*.rs @alice");
    assert_eq!(owners_for_path(&rules, "lib.rs"), ["alice"]);
    assert_eq!(owners_for_path(&rules, "src/lib.rs"), ["alice"]);
    assert_eq!(owners_for_path(&rules, "src/deep/lib.rs"), ["alice"]);
    assert!(owners_for_path(&rules, "src/lib.txt").is_empty());
}

#[test]
fn last_matching_rule_wins_not_a_union() {
    let rules = parse(
        "\
* @default-owner
docs/ @docs-owner
docs/secret.md @secret-owner
",
    );
    assert_eq!(owners_for_path(&rules, "src/lib.rs"), ["default-owner"]);
    assert_eq!(owners_for_path(&rules, "docs/readme.md"), ["docs-owner"]);
    assert_eq!(owners_for_path(&rules, "docs/secret.md"), ["secret-owner"]);
}

#[test]
fn no_matching_rule_returns_empty() {
    let rules = parse("docs/ @alice");
    assert!(owners_for_path(&rules, "src/lib.rs").is_empty());
}

#[test]
fn empty_codeowners_matches_nothing() {
    let rules = parse("");
    assert!(rules.is_empty());
    assert!(owners_for_path(&rules, "anything").is_empty());
}

#[test]
fn segments_match_wildcards_one_segment_at_a_time() {
    assert!(segments_match("release/*", "release/1.0"));
    assert!(!segments_match("release/*", "team/release/1.0"), "* never crosses a /");
    assert!(!segments_match("release/*", "release/1.0/hotfix"));
}

#[test]
fn segments_match_double_star_spans_segments() {
    assert!(segments_match("**/release/*", "team/release/1.0"));
    assert!(
        segments_match("**/release/*", "release/1.0"),
        "** matches zero segments too"
    );
}

#[test]
fn segments_match_has_no_codeowners_basename_special_case() {
    // Unlike `matches`, a slash-free pattern is anchored to the whole
    // (single-segment) candidate, never any path's last segment.
    assert!(segments_match("main", "main"));
    assert!(!segments_match("main", "team/main"));
}

/// Every shape a rule can take, against paths on both sides of its boundary.
#[test]
fn patterns_match_exactly_the_paths_they_name() {
    let table: &[(&str, &[&str], &[&str])] = &[
        ("*", &["a", "a/b", ".env"], &[]),
        ("**", &["a", "a/b/c"], &[]),
        ("/", &[], &["a", "a/b"]),
        ("Makefile", &["Makefile", "a/Makefile"], &["Makefile.am", "Makefile/a"]),
        ("/Makefile", &["Makefile", "a/Makefile"], &["Makefile.am"]),
        ("*.tar.*", &["x.tar.gz", "a/.tar."], &["x.tar", "tar.gz"]),
        ("a*b*c", &["abc", "a-b-c", "abcbc"], &["ab", "acb", "abcd", "xabc"]),
        ("a*a", &["aa", "aba"], &["a", "ab"]),
        (
            "docs/",
            &["docs", "docs/a", "docs/a/b"],
            &["docs2", "docs2/a", "a/docs/b"],
        ),
        ("/docs/", &["docs", "docs/a"], &["a/docs/b"]),
        ("docs/api/", &["docs/api", "docs/api/v1/a"], &["docs", "docs/apis/a"]),
        ("**/logs/", &["**/logs/a"], &["logs/a", "a/logs/b"]),
        ("docs/*", &["docs/a", "docs/.a"], &["docs", "docs/a/b", "a/docs/b"]),
        ("docs/**", &["docs", "docs/a", "docs/a/b"], &["docs2/a", "a/docs/b"]),
        ("/src/*/mod.rs", &["src/a/mod.rs"], &["src/mod.rs", "src/a/b/mod.rs"]),
        (
            "**/mod.rs",
            &["mod.rs", "a/mod.rs", "a/b/mod.rs"],
            &["a/mod.rs/b", "xmod.rs"],
        ),
        (
            "src/**/*.rs",
            &["src/a.rs", "src/a/b/c.rs"],
            &["a.rs", "src/a.txt", "x/src/a.rs"],
        ),
        (
            "a/**/b/**/c",
            &["a/b/c", "a/x/b/y/z/c", "a/b/b/c/c", "a/c/b/c"],
            &["a/c", "a/c/b", "a/b/c/d"],
        ),
        (
            "**/a/b",
            &["a/b", "a/a/b", "a/b/a/b", "a/x/a/b"],
            &["a/b/a", "b", "a/b/c"],
        ),
        ("**/a/*/c", &["a/b/c", "a/a/b/c", "a/b/a/b/c"], &["a/c", "a/b/b/c"]),
        ("**/**/a", &["a", "x/a", "x/y/a"], &["x", "a/x"]),
        ("a/**/**", &["a", "a/b", "a/b/c"], &["b", "b/a"]),
        ("a/x**y/b", &["a/xy/b", "a/x-y/b"], &["a/x/y/b", "a/b"]),
        ("a//b", &[], &["a/b", "a/x/b"]),
        ("caf\u{e9}/*", &["caf\u{e9}/\u{f1}"], &["cafe/a"]),
    ];
    for (pattern, matching, others) in table {
        let rules = parse(&format!("{pattern} @alice"));
        for path in *matching {
            assert_eq!(owners_for_path(&rules, path), ["alice"], "{pattern} on {path}");
        }
        for path in *others {
            assert!(owners_for_path(&rules, path).is_empty(), "{pattern} on {path}");
        }
    }
}

/// Fails, instead of hanging the run, when `check` isn't done in ten seconds:
/// what it runs either takes milliseconds or outlives the machine.
fn finishes(check: impl FnOnce() + Send + 'static) {
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        check();
        let _ = done.send(());
    });
    wait.recv_timeout(Duration::from_secs(10))
        .expect("still matching, or panicked, after ten seconds");
}

#[test]
fn a_pattern_with_many_double_stars_is_matched_quickly() {
    finishes(|| {
        let pattern = format!("{}b", "**/a/".repeat(20));
        let path = vec!["a"; 60].join("/");
        let rules = parse(&format!("{pattern} @alice"));
        assert!(owners_for_path(&rules, &path).is_empty());
        assert_eq!(owners_for_path(&rules, &format!("{path}/b")), ["alice"]);
        assert!(!segments_match(&pattern, &path));
        assert!(segments_match(&pattern, &format!("{path}/b")));
    });
}

/// As many `**` as fit in the largest `CODEOWNERS` that is read: one stack
/// frame for each would overflow the thread's stack and abort the process.
#[test]
fn a_pattern_as_long_as_the_file_does_not_exhaust_the_stack() {
    finishes(|| {
        let rules = parse(&format!("{}b @alice", "**/".repeat(1_000_000)));
        assert!(owners_for_path(&rules, "a").is_empty());
        assert_eq!(owners_for_path(&rules, "a/b"), ["alice"]);
    });
}
