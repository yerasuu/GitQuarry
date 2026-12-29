//! Coloured text stays readable: the error colour on the tinted background it is
//! drawn on (failed badges, code inside an error alert), in both themes, where
//! WCAG AA asks 4.5:1 for text of that size, and a repo's own label colours.

use gitquarry_test_support::{Session, ctx};
use std::sync::Arc;

/// What `--danger-soft-bg` composites to over each theme's page background.
const SOFT_LIGHT: [u8; 3] = [254, 242, 242];
const SOFT_DARK: [u8; 3] = [58, 38, 42];
/// `--info-soft-bg` over the dark page.
const INFO_SOFT_DARK: [u8; 3] = [24, 35, 59];

fn luminance(rgb: [u8; 3]) -> f64 {
    let [r, g, b] = rgb.map(|channel| {
        let c = f64::from(channel) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: [u8; 3], b: [u8; 3]) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The value the cascade ends up with inside `section`.
fn variable(section: &str, name: &str) -> [u8; 3] {
    let value = section.rsplit(name).next().unwrap();
    let hex = value.trim_start().strip_prefix('#').unwrap();
    [0, 2, 4].map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
}

#[tokio::test]
async fn error_text_is_readable_on_its_tint_in_both_themes() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
    let css = Session::get_as(&app, "/_assets/style.css", None).await.body;

    let light = css.split(":root:not([data-theme='light']) {").next().unwrap();
    let dark = css.split(":root[data-theme='dark'] {").nth(1).unwrap();
    let dark = dark.split(":root[data-density='airy']").next().unwrap();

    for (theme, section, tint) in [("light", light, SOFT_LIGHT), ("dark", dark, SOFT_DARK)] {
        let ratio = contrast(variable(section, "--danger-600:"), tint);
        assert!(ratio >= 4.5, "{theme}: {ratio:.2}");
    }
    let info = contrast(variable(dark, "--info-600:"), INFO_SOFT_DARK);
    assert!(info >= 4.5, "info badge: {info:.2}");
}

/// A label's colour is the repo's choice; a dark one has to stay readable as
/// text on the dark page.
#[tokio::test]
async fn a_dark_label_is_readable_on_the_dark_theme() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
    let css = Session::get_as(&app, "/_assets/style.css", None).await.body;
    let js = Session::get_as(&app, "/_assets/app.js", None).await.body;
    assert!(js.contains(r#"setProperty("--label-color""#));
    assert!(!js.contains("el.style.color = el.dataset.labelColor"));

    let share = css.split("color-mix(in srgb, var(--label-color) ").nth(1).unwrap();
    let share = f64::from(share.split('%').next().unwrap().parse::<u8>().unwrap()) / 100.0;
    let dark = css.split(":root[data-theme='dark'] {").nth(1).unwrap();
    let dark = dark.split(":root[data-density='airy']").next().unwrap();
    let (fg, bg) = (variable(dark, "--fg:"), variable(dark, "--bg:"));
    for label in [[0, 100, 0], [0, 0, 128], [0, 0, 0]] {
        let text = [0, 1, 2].map(|at| (f64::from(label[at]) * share + f64::from(fg[at]) * (1.0 - share)).round() as u8);
        let ratio = contrast(text, bg);
        assert!(ratio >= 4.0, "{label:?}: {ratio:.2}");
    }
}
