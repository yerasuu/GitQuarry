use crate::common;

use common::{test_state, test_target};
use gitquarry_tracker::domain::milestone::*;
use gitquarry_tracker::storage::milestones::{self, MilestoneMeta, MilestoneStatus};

#[tokio::test]
async fn create_rejects_an_empty_title() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert!(create(&state, &target, "   ", "d", "", "").await.is_err());
}

#[tokio::test]
async fn create_then_get_roundtrips_and_numbers_increment() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();

    let first = create(&state, &target, "v1.0", "first stable", "2026-12-01", "")
        .await
        .unwrap();
    let second = create(&state, &target, "v2.0", "next", "", "").await.unwrap();
    assert_eq!(first.number, 1);
    assert_eq!(second.number, 2);

    let fetched = get(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(fetched.title, "v1.0");
    assert_eq!(fetched.due_date, "2026-12-01");
    assert_eq!(fetched.status, MilestoneStatus::Open);
}

#[tokio::test]
async fn list_returns_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    create(&state, &target, "v1.0", "", "", "").await.unwrap();
    create(&state, &target, "v2.0", "", "", "").await.unwrap();

    let all = list(&state, &target).await.unwrap();
    assert_eq!(all.items.iter().map(|m| m.number).collect::<Vec<_>>(), vec![2, 1]);
}

#[tokio::test]
async fn close_then_reopen_roundtrips_status() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let milestone = create(&state, &target, "v1.0", "", "", "").await.unwrap();

    let _ = close(&state, &target, milestone.number, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, milestone.number).await.unwrap().unwrap().status,
        MilestoneStatus::Closed
    );

    let _ = reopen(&state, &target, milestone.number, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, milestone.number).await.unwrap().unwrap().status,
        MilestoneStatus::Open
    );
}

#[tokio::test]
async fn closing_an_already_closed_milestone_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let milestone = create(&state, &target, "v1.0", "", "", "").await.unwrap();

    let _ = close(&state, &target, milestone.number, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert!(
        close(&state, &target, milestone.number, gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn transition_on_a_nonexistent_number_errs() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert!(close(&state, &target, 999, gitquarry_i18n::Locale::En).await.is_err());
}

#[tokio::test]
async fn edit_updates_title_description_and_due_date() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let milestone = create(&state, &target, "v1.0", "first cut", "2026-01-01", "")
        .await
        .unwrap();

    let _ = edit(
        &state,
        &target,
        milestone.number,
        MilestoneEdit {
            expected_version: None,
            title: "v1.0.1",
            description: "patch release",
            due_date: "2026-02-01",
            start_date: "",
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let updated = get(&state, &target, milestone.number).await.unwrap().unwrap();
    assert_eq!(updated.title, "v1.0.1");
    assert_eq!(updated.description, "patch release");
    assert_eq!(updated.due_date, "2026-02-01");
}

#[tokio::test]
async fn edit_rejects_an_empty_title() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let milestone = create(&state, &target, "v1.0", "", "", "").await.unwrap();

    assert!(
        edit(
            &state,
            &target,
            milestone.number,
            MilestoneEdit {
                expected_version: None,
                title: "   ",
                description: "",
                due_date: "",
                start_date: ""
            },
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn edit_on_a_nonexistent_number_errs() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert!(
        edit(
            &state,
            &target,
            999,
            MilestoneEdit {
                expected_version: None,
                title: "t",
                description: "d",
                due_date: "",
                start_date: ""
            },
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );
}

fn is_invalid(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<gitquarry_tracker::domain::DomainError>(),
        Some(gitquarry_tracker::domain::DomainError::Invalid(_))
    )
}

#[tokio::test]
async fn create_and_edit_cap_title_description_and_due_date() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let long_title = "t".repeat(257);
    let long_description = "d".repeat(16 * 1024 + 1);
    let long_due = "2".repeat(33);

    for (title, description, due) in [
        (long_title.as_str(), "", ""),
        ("v1", long_description.as_str(), ""),
        ("v1", "", long_due.as_str()),
        ("v1\u{1b}[31m", "", ""),
        ("v1", "bell\u{7}", ""),
        ("v1", "", "2026\n12"),
    ] {
        let err = create(&state, &target, title, description, due, "").await.unwrap_err();
        assert!(is_invalid(&err), "{title:?} {description:?} {due:?}: {err:#}");
    }

    let milestone = create(
        &state,
        &target,
        &"t".repeat(256),
        &format!("line one\r\n\tline two{}", "d".repeat(1024)),
        "2026-12-31",
        "",
    )
    .await
    .unwrap();
    let locale = gitquarry_i18n::Locale::En;
    let err = edit(
        &state,
        &target,
        milestone.number,
        MilestoneEdit {
            expected_version: None,
            title: "v1",
            description: &long_description,
            due_date: "",
            start_date: "",
        },
        locale,
    )
    .await
    .unwrap_err();
    assert!(is_invalid(&err));
    assert_eq!(
        edit(
            &state,
            &target,
            milestone.number,
            MilestoneEdit {
                expected_version: None,
                title: "v1",
                description: "",
                due_date: "2027-01-15",
                start_date: ""
            },
            locale
        )
        .await
        .unwrap(),
        s3db::Cas::Ok
    );
}

#[tokio::test]
async fn due_date_must_be_a_real_iso_day_on_create_and_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let locale = gitquarry_i18n::Locale::En;

    for bad in [
        "Q3 2026",
        "2026-13-01",
        "2026-02-29",
        "2100-02-29",
        "2026-04-31",
        "2026-00-10",
        "2026-1-1",
        "26-01-01",
        "2026/01/01",
        "2026-01-0１",
    ] {
        let err = create(&state, &target, "v1", "", bad, "").await.unwrap_err();
        assert!(is_invalid(&err), "{bad}: {err:#}");
    }
    for good in ["2024-02-29", "2000-02-29", "2026-12-31", " 2026-01-31 "] {
        create(&state, &target, "v1", "", good, "").await.unwrap();
    }

    let milestone = create(&state, &target, "v2", "", "", "").await.unwrap();
    let err = edit(
        &state,
        &target,
        milestone.number,
        MilestoneEdit {
            expected_version: None,
            title: "v2",
            description: "",
            due_date: "2025-02-29",
            start_date: "",
        },
        locale,
    )
    .await
    .unwrap_err();
    assert!(is_invalid(&err));
    assert_eq!(
        get(&state, &target, milestone.number).await.unwrap().unwrap().due_date,
        ""
    );
}

#[tokio::test]
async fn a_free_text_due_date_stored_earlier_still_loads_and_survives_an_unrelated_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let locale = gitquarry_i18n::Locale::En;
    let legacy = MilestoneMeta {
        number: 1,
        title: "old".to_string(),
        due_date: "Q3 2026".to_string(),
        ..MilestoneMeta::default()
    };
    let _ = gitquarry_tracker::storage::milestones::put_milestone(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &legacy,
        None,
    )
    .await
    .unwrap();

    assert_eq!(get(&state, &target, 1).await.unwrap().unwrap().due_date, "Q3 2026");
    assert_eq!(list(&state, &target).await.unwrap().items[0].due_date, "Q3 2026");

    let _ = edit(
        &state,
        &target,
        1,
        MilestoneEdit {
            expected_version: None,
            title: "renamed",
            description: "",
            due_date: "Q3 2026",
            start_date: "",
        },
        locale,
    )
    .await
    .unwrap();
    let renamed = get(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(
        (renamed.title.as_str(), renamed.due_date.as_str()),
        ("renamed", "Q3 2026")
    );

    let err = edit(
        &state,
        &target,
        1,
        MilestoneEdit {
            expected_version: None,
            title: "renamed",
            description: "",
            due_date: "Q4 2026",
            start_date: "",
        },
        locale,
    )
    .await
    .unwrap_err();
    assert!(is_invalid(&err));
}

#[tokio::test]
async fn list_orders_by_due_date_with_undated_and_free_text_last() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    create(&state, &target, "late", "", "2027-06-01", "").await.unwrap();
    create(&state, &target, "undated", "", "", "").await.unwrap();
    create(&state, &target, "soon", "", "2026-01-15", "").await.unwrap();
    let _ = gitquarry_tracker::storage::milestones::put_milestone(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &MilestoneMeta {
            number: 99,
            title: "text".to_string(),
            due_date: "next spring".to_string(),
            ..MilestoneMeta::default()
        },
        None,
    )
    .await
    .unwrap();
    create(&state, &target, "undated newer", "", "", "").await.unwrap();

    let titles: Vec<_> = list(&state, &target)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|m| m.title)
        .collect();
    assert_eq!(titles, ["soon", "late", "text", "undated newer", "undated"]);
}

#[tokio::test]
async fn only_an_open_milestone_past_its_due_date_is_overdue() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let past = create(&state, &target, "past", "", "2020-01-01", "").await.unwrap();
    let today = today();
    let due_today = create(&state, &target, "today", "", &today, "").await.unwrap();
    let future = create(&state, &target, "future", "", "2999-01-01", "").await.unwrap();
    let undated = create(&state, &target, "undated", "", "", "").await.unwrap();
    let free_text = MilestoneMeta {
        due_date: "Q1 2020".to_string(),
        ..MilestoneMeta::default()
    };

    assert!(is_overdue(&past, &today));
    assert!(!is_overdue(&due_today, &today));
    assert!(!is_overdue(&future, &today));
    assert!(!is_overdue(&undated, &today));
    assert!(!is_overdue(&free_text, &today));

    let _ = close(&state, &target, past.number, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let closed = get(&state, &target, past.number).await.unwrap().unwrap();
    assert!(!is_overdue(&closed, &today));
}

#[tokio::test]
async fn start_date_is_validated_ordered_against_the_due_date_and_editable() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let locale = gitquarry_i18n::Locale::En;
    for (due, start) in [("2026-12-01", "2026-12-02"), ("", "2026-02-30"), ("", "soon")] {
        let err = create(&state, &target, "v1", "", due, start).await.unwrap_err();
        assert!(is_invalid(&err), "{due:?} {start:?}: {err:#}");
    }
    let milestone = create(&state, &target, "v1", "", "2026-12-01", "2026-12-01")
        .await
        .unwrap();
    assert_eq!(milestone.start_date, "2026-12-01");
    let err = edit(
        &state,
        &target,
        milestone.number,
        MilestoneEdit {
            expected_version: None,
            title: "v1",
            description: "",
            due_date: "2026-12-01",
            start_date: "2027-01-01",
        },
        locale,
    )
    .await
    .unwrap_err();
    assert!(is_invalid(&err), "{err:#}");
    let _ = edit(
        &state,
        &target,
        milestone.number,
        MilestoneEdit {
            expected_version: None,
            title: "v1",
            description: "",
            due_date: "2026-12-01",
            start_date: "",
        },
        locale,
    )
    .await
    .unwrap();
    assert_eq!(
        get(&state, &target, milestone.number)
            .await
            .unwrap()
            .unwrap()
            .start_date,
        ""
    );
}

/// As a restore of an earlier release left a repo: its counter at a number
/// taken long ago.
#[tokio::test]
async fn create_goes_past_the_numbers_a_rewound_counter_forgot() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    // Two digits, since the bucket lists 10 before 9.
    for number in 1..=10 {
        let made = create(&state, &target, &format!("old {number}"), "b", "", "").await;
        assert_eq!(made.unwrap().number, number);
    }
    let collection = milestones::milestones_collection(&target.uid);
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let (_, etag) = collection
        .get::<serde_json::Value>(backend, cipher, "_counter")
        .await
        .unwrap();
    let rewound = serde_json::json!({ "next": 2 });
    let _ = collection
        .put(backend, cipher, "_counter", &rewound, etag.as_deref())
        .await
        .unwrap();

    let made = futures::future::join_all((0..4).map(|_| create(&state, &target, "new", "b", "", ""))).await;

    let mut numbers: Vec<_> = made.into_iter().map(|made| made.unwrap().number).collect();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), 4, "{numbers:?}");
    assert!(numbers[0] > 10, "{numbers:?}");
    for number in 1..=10 {
        let kept = get(&state, &target, number).await.unwrap().unwrap();
        assert_eq!(kept.title, format!("old {number}"));
    }
    let next = create(&state, &target, "next", "b", "", "").await.unwrap();
    assert!(next.number > numbers[3]);
}
