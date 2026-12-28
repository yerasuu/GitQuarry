# Per-tag changelogs

One file per released tag, each listing only what that tag added over the
previous one. They are written like `../CHANGELOG.md`, for whoever runs or
uses the server, and say the same: the running instance shows them on
`/_changelog` and each GitHub release attaches its own.

Plain language, one short sentence per change a reader notices or must act
on, under `Breaking`/`Added`/`Changed`/`Removed`/`Fixed`/`Security`/
`Upgrade notes`. No module, function, constant or storage prefix names, and no
purely internal changes: that detail is in the commits and the code at the tag.
Entries come from the commits in the tag's own range
(`git log <previous>..<tag> --no-merges`).

From v0.7.0 on, the first line under the title is the release's
compatibility with the one before it, exactly `compat: rolling` or
`compat: stop-the-world`, with the reason in the paragraph after it. No other
line starts with `compat:`. The deploy script reads it through
`gitquarry release-compat`, and `crates/gitquarry-webui/tests/webui_changelog.rs`
fails the build of a release without a valid one. What makes a release
stop-the-world is in `docs/release-compat.md`.
