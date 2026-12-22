use gitquarry_core::git::browse::*;
use gitquarry_test_support::{Work, git};

#[tokio::test]
async fn search_filenames_matches_case_insensitively_across_subdirectories() {
    let work = Work::new().await;
    work.commit(
        &[("src/Main.rs", "fn main() {}\n"), ("README.md", "hello\n")],
        "initial commit",
    )
    .await;

    let matches = search_filenames(&work.git_dir(), "main", "main").await.unwrap();
    assert_eq!(matches, vec!["src/Main.rs"]);
    assert!(
        search_filenames(&work.git_dir(), "main", "nope")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn language_stats_sums_bytes_per_language_and_skips_unknown_extensions() {
    let work = Work::new().await;
    work.commit(
        &[
            ("main.rs", "aaaaaaaaaa"), // 10 bytes
            ("lib.rs", "aaaaa"),       // 5 bytes
            ("style.css", "aaa"),      // 3 bytes
            ("LICENSE", "no extension, skipped"),
        ],
        "initial commit",
    )
    .await;

    let stats = language_stats(&work.git_dir(), "main").await.unwrap();
    assert_eq!(stats, vec![("Rust".to_string(), 15), ("CSS".to_string(), 3)]);
}

/// git C-quotes these names unless asked not to: a quoted path names no file,
/// so links built from it fail, and a CODEOWNERS pattern doesn't match it,
/// which lets the change past the review it calls for.
#[tokio::test]
async fn names_git_would_quote_come_back_as_stored() {
    let work = Work::new().await;
    work.commit(&[("README.md", "hello\n")], "base").await;
    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    let names = ["src/a\"b.rs", "src/caf\u{e9}.rs", "src/tab\there.rs"];
    work.commit(&names.map(|name| (name, "aaaaa")), "odd names").await;
    let git_dir = work.git_dir();

    assert_eq!(search_filenames(&git_dir, "feature", ".RS").await.unwrap(), names);
    assert_eq!(diff_range_name_only(&git_dir, "main", "feature").await.unwrap(), names);
    let stats = language_stats(&git_dir, "feature").await.unwrap();
    assert!(stats.contains(&("Rust".to_string(), 15)), "{stats:?}");
}

/// git reports a rename as its new path alone, which would let a change move
/// a file out from under its `CODEOWNERS` pattern without that owner's review.
#[tokio::test]
async fn a_renamed_file_counts_as_a_change_to_its_old_path_too() {
    let work = Work::new().await;
    work.commit(&[("secure/key.rs", "one\ntwo\nthree\n")], "base").await;
    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    git(work.path(), &["mv", "secure/key.rs", "moved.rs"]).await;
    work.commit(&[], "move it").await;

    assert_eq!(
        diff_range_name_only(&work.git_dir(), "main", "feature").await.unwrap(),
        ["moved.rs", "secure/key.rs"]
    );
}
