use crate::api::packages;
use crate::api::routes::Access::Packages;
use crate::api::routes::{Answer, Op, Route};
use crate::auth::entities::ApiScope::PackagesWrite;

pub(super) fn package_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/packages/{namespace}/{format}/{package}",
            "package",
            vec![
                Op::delete(
                    "delete_package",
                    packages::delete_package,
                    Answer::json("PackageRemoval"),
                )
                .doc(
                    "Delete a package",
                    "The package and all its versions, for good. Gives their bytes back to the namespace's \
                         quota, and frees the name: any namespace may publish it next. One that fails \
                         part-way leaves the package closed to publishes; send it again to finish.",
                )
                .needs(Packages(PackagesWrite)),
            ],
        ),
        Route::new(
            "/packages/{namespace}/{format}/{package}/versions/{version}",
            "package.version",
            vec![
                Op::delete(
                    "delete_package_version",
                    packages::delete_version,
                    Answer::json("PackageRemoval"),
                )
                .doc(
                    "Delete one version of a package",
                    "The version and its files, for good, giving back to the namespace's quota what no other \
                         version of it uses. Dist-tags that pointed at it go; `latest` moves to the highest \
                         version left. The package keeps its name even without versions.",
                )
                .needs(Packages(PackagesWrite)),
            ],
        ),
    ]
}
