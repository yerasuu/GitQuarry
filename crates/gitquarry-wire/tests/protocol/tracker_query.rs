use gitquarry_wire::tracker::{
    AssigneeFilter, IssueQuery, MAX_QUERY_BYTES, MAX_QUERY_TERMS, MilestoneFilter, QueryErrorKind, QuerySort,
    StateFilter,
};

fn parse(s: &str) -> IssueQuery {
    s.parse().unwrap_or_else(|e| panic!("{s:?}: {e}"))
}

fn kind(s: &str) -> QueryErrorKind {
    s.parse::<IssueQuery>().expect_err(s).kind
}

fn roundtrip(s: &str) {
    let q = parse(s);
    assert_eq!(parse(&q.to_string()), q, "{s:?} -> {q}");
}

#[test]
fn full_query() {
    let q = parse(
        "is:open label:bug label:\"good first\" assignee:me milestone:v1 author:ana sort:updated-desc crash loop",
    );
    assert_eq!(q.state, Some(StateFilter::Open));
    assert_eq!(q.labels, ["bug", "good first"]);
    assert_eq!(q.assignee, Some(AssigneeFilter::Me));
    assert_eq!(q.milestone, Some(MilestoneFilter::Named("v1".into())));
    assert_eq!(q.author.as_deref(), Some("ana"));
    assert_eq!(q.sort, Some(QuerySort::UpdatedDesc));
    assert_eq!(q.text, ["crash", "loop"]);
}

#[test]
fn none_forms_are_the_same_filter() {
    assert_eq!(parse("no:assignee"), parse("assignee:none"));
    assert_eq!(parse("no:milestone"), parse("milestone:none"));
    assert!(parse("no:label").no_label);
    assert_eq!(parse("no:assignee").to_string(), "no:assignee");
}

#[test]
fn me_stays_symbolic() {
    assert_eq!(parse("assignee:me").assignee, Some(AssigneeFilter::Me));
    assert_eq!(parse("assignee:\"me\"").assignee, Some(AssigneeFilter::Me));
    assert_eq!(parse("assignee:me").to_string(), "assignee:me");
}

#[test]
fn quoting_and_escapes() {
    let q = parse(r#"label:"a \"b\" c\\d" "is:open" "two words""#);
    assert_eq!(q.labels, [r#"a "b" c\d"#]);
    assert_eq!(q.text, ["is:open", "two words"]);
    assert_eq!(q.state, None);
}

#[test]
fn round_trips_canonically() {
    for s in [
        "",
        "   ",
        "z a is:closed",
        "sort:created-asc label:x label:y",
        "label:\"é ü\" 日本語 \"quoted:colon\"",
        "z is:confidential is:open label:x",
        "author:\"a b\" no:label no:milestone assignee:bob",
        "label:\"\\\"\" \"\\\\\"",
    ] {
        roundtrip(s);
    }
    assert_eq!(
        parse("crash   sort:created-desc  is:open").to_string(),
        "is:open sort:created-desc crash"
    );
}

#[test]
fn confidential_goes_with_either_state() {
    assert!(!parse("is:open").confidential);
    assert!(!parse("\"is:confidential\"").confidential);
    let q = parse("is:confidential is:closed");
    assert_eq!((q.confidential, q.state), (true, Some(StateFilter::Closed)));
    assert_eq!(q.to_string(), "is:closed is:confidential");
}

#[test]
fn repeated_labels_and() {
    assert_eq!(parse("label:a label:a label:b").labels, ["a", "a", "b"]);
}

#[test]
fn errors_carry_position() {
    assert_eq!(kind("foo:bar"), QueryErrorKind::UnknownKey("foo".into()));
    assert_eq!("is:open bogus:1".parse::<IssueQuery>().unwrap_err().position, 8);
    assert!(matches!(kind("is:maybe"), QueryErrorKind::BadValue { key: "is", .. }));
    assert!(matches!(
        kind("sort:random"),
        QueryErrorKind::BadValue { key: "sort", .. }
    ));
    assert!(matches!(kind("no:sprint"), QueryErrorKind::BadValue { key: "no", .. }));
    assert_eq!(kind("label:"), QueryErrorKind::EmptyValue);
    assert_eq!(kind("label:\"\""), QueryErrorKind::EmptyValue);
    assert_eq!(kind("\"\""), QueryErrorKind::EmptyValue);
    assert_eq!(kind("is:open is:closed"), QueryErrorKind::DuplicateKey("is"));
    assert_eq!(
        kind("is:confidential is:confidential"),
        QueryErrorKind::DuplicateKey("is:confidential")
    );
    assert_eq!(kind("assignee:a assignee:b"), QueryErrorKind::DuplicateKey("assignee"));
    assert!(matches!(kind("no:label label:x"), QueryErrorKind::Conflict(_)));
    assert!(matches!(kind("no:assignee assignee:bob"), QueryErrorKind::Conflict(_)));
}

#[test]
fn adversarial_quotes() {
    let e = "label:\"abc".parse::<IssueQuery>().unwrap_err();
    assert_eq!((e.kind, e.position), (QueryErrorKind::UnterminatedQuote, 6));
    assert_eq!(kind("\"abc"), QueryErrorKind::UnterminatedQuote);
    assert_eq!(kind("label:\"a\"b"), QueryErrorKind::ExpectedSpace);
    assert_eq!(kind("label:\"a\\n\""), QueryErrorKind::BadEscape);
    assert_eq!(kind("label:\"a\\"), QueryErrorKind::BadEscape);
    assert_eq!(kind("ab\"c"), QueryErrorKind::UnexpectedQuote);
    assert_eq!(kind(":x"), QueryErrorKind::UnknownKey(String::new()));
}

#[test]
fn limits() {
    let ok = "a ".repeat(MAX_QUERY_TERMS);
    assert_eq!(parse(&ok).text.len(), MAX_QUERY_TERMS);
    let many = "a ".repeat(MAX_QUERY_TERMS + 1);
    let e = many.parse::<IssueQuery>().unwrap_err();
    assert_eq!(
        (e.kind, e.position),
        (QueryErrorKind::TooManyTerms, 2 * MAX_QUERY_TERMS)
    );
    assert_eq!(kind(&"x".repeat(MAX_QUERY_BYTES + 1)), QueryErrorKind::TooLong);
    assert_eq!(parse(&"x".repeat(MAX_QUERY_BYTES)).text.len(), 1);
    assert_eq!(kind(&"\"".repeat(100_000)), QueryErrorKind::TooLong);
}

#[test]
fn unicode_never_panics() {
    for s in [
        "é:é",
        "label:é\"",
        "\u{3000}a\u{3000}b",
        "label:\"é\\é\"",
        "\"é",
        "😀:😀 😀",
        "a\u{0}b",
    ] {
        let _ = s.parse::<IssueQuery>();
    }
    assert_eq!(parse("\u{3000}a\u{3000}b").text, ["a", "b"]);
    assert_eq!(parse("label:日本語").labels, ["日本語"]);
}
