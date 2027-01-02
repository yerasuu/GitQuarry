use gitquarry_wire::tracker::parse_duration;

#[test]
fn a_duration_is_read_in_hours_and_minutes() {
    for (typed, minutes) in [
        ("1h30m", 90),
        ("1,5h", 90),
        ("1.25h", 75),
        ("90m", 90),
        ("2h", 120),
        ("1 h 30 min", 90),
        (" 45 MIN ", 45),
        ("0h", 0),
    ] {
        assert_eq!(parse_duration(typed), Some(minutes), "{typed:?}");
    }
}

#[test]
fn what_could_mean_something_else_is_refused() {
    for typed in [
        "",
        "90",
        "1h30",
        "h",
        "m",
        "-1h",
        "+5m",
        "1,01h",
        "1.h",
        ",5h",
        "1.5m",
        "30m1h",
        "1h 1h",
        "99999999999h",
        "1,00000000000h",
        "1d",
    ] {
        assert_eq!(parse_duration(typed), None, "{typed:?}");
    }
}
