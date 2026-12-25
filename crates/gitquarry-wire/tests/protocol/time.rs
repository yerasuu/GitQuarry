use gitquarry_wire::time::{civil_from_days, format_unix_secs, now_stamp};

#[test]
fn epoch_formats_as_1970() {
    assert_eq!(format_unix_secs(0), "1970-01-01T00:00:00Z");
}

#[test]
fn known_instants_format_exactly() {
    assert_eq!(format_unix_secs(1_709_641_696), "2024-03-05T12:28:16Z");
    // 2024 is a leap year: day 59 after 1 January is the 29th of February.
    assert_eq!(format_unix_secs(1_709_164_800), "2024-02-29T00:00:00Z");
}

#[test]
fn civil_from_days_handles_days_before_the_epoch() {
    assert_eq!(civil_from_days(-1), (1969, 12, 31));
    assert_eq!(civil_from_days(19_782), (2024, 2, 29));
}

#[test]
fn now_stamp_is_fixed_width_utc() {
    let stamp = now_stamp();
    assert_eq!(stamp.len(), "1970-01-01T00:00:00Z".len());
    assert!(stamp.ends_with('Z'));
}
