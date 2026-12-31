use super::PAGE_QUERY;
use crate::api::releases;
use crate::api::routes::Access::Repo;
use crate::api::routes::Kind::{Bytes, Text};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::auth::entities::Permission::{Developer, Reporter};

const UPLOAD_QUERY: &[Param] = &[
    Param::required("name", Text, "The asset's file name: one segment, at most 255 bytes."),
    Param::optional(
        "size",
        Bytes,
        "The body's size, checked against the cap before anything is read; how a dry run, which \
         sends no body, previews the real file.",
    ),
];

const RELEASE_WRITE: &str = "Needs developer from the token and its owner both. A token confined to paths in the \
repo can't, since a release spans the tree.";

pub(super) fn release_routes() -> Vec<Route> {
    let read = Repo("releases:read", Reporter);
    let write = Repo("releases:write", Developer);
    vec![
        Route::new(
            "/repos/{uid}/releases",
            "release",
            vec![
                Op::get("list_releases", releases::list, Answer::json("ReleasePage"))
                    .doc(
                        "List releases",
                        "One page of the repo's releases, newest first; drafts only for a token that could \
                         publish them.",
                    )
                    .needs(read)
                    .query(PAGE_QUERY),
                Op::post(
                    "create_release",
                    releases::create,
                    Answer::json("ReleaseCreated").created(),
                )
                .doc(
                    "Create a release",
                    "Of `tag`, creating the tag at `target` first when the repo doesn't have it, which \
                         for a protected name takes one of those who may push it and a token whose ceiling is \
                         owner. The source archives show up as assets once generated in the background.",
                )
                .needs(write)
                .body(Body::Json("ReleaseCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/releases/{tag}",
            "release",
            vec![
                Op::get("get_release", releases::view, Answer::json("Release").etag())
                    .doc(
                        "View a release",
                        "With its notes and assets; a draft only for a token that could publish it.",
                    )
                    .needs(read),
                Op::patch("update_release", releases::edit, Answer::json("Release"))
                    .doc("Edit a release", RELEASE_WRITE)
                    .needs(write)
                    .body(Body::Json("ReleaseUpdate"))
                    .if_match(),
                Op::delete("delete_release", releases::delete, Answer::json("Release"))
                    .doc(
                        "Delete a release",
                        "The release and every asset of it, irreversibly; the tag stays. Answers the release \
                         as it was. Needs developer from the token and its owner both.",
                    )
                    .needs(write)
                    .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/releases/{tag}/assets",
            "release.assets",
            vec![
                Op::post(
                    "upload_release_asset",
                    releases::upload,
                    Answer::json("Asset").created().previewed_as("AssetUploadPreview"),
                )
                .doc(
                    "Upload a release asset",
                    "The request body, as is, becomes the asset `name`, streamed, up to 2 GiB; past that \
                         `request_too_large` with nothing stored. `forbidden` when the repo owner's storage quota \
                         has no room for it. A dry run reads no body: `size` is how it checks the real file \
                         against the cap and the quota. Needs developer from the token and its owner both.",
                )
                .needs(write)
                .query(UPLOAD_QUERY)
                .body(Body::Binary),
            ],
        ),
        Route::new(
            "/repos/{uid}/releases/{tag}/assets/{name}",
            "release.assets",
            vec![
                Op::get("download_release_asset", releases::download, Answer::BINARY)
                    .doc(
                        "Download a release asset",
                        "The asset's bytes, streamed, with its `Content-Type`, `Content-Length` and an \
                         `attachment` disposition; not held to `[api] max_response_bytes`.",
                    )
                    .needs(read),
                Op::delete("delete_release_asset", releases::delete_asset, Answer::json("Asset"))
                    .doc(
                        "Delete a release asset",
                        "Answers the asset as it was. Needs developer from the token and its owner both.",
                    )
                    .needs(write),
            ],
        ),
    ]
}
