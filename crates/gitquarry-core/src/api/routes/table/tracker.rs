use crate::api::routes::Access::Tracker;
use crate::api::routes::{Answer, Op, Route};
use crate::api::tracker;
use crate::auth::entities::ApiScope::TrackerRead;
use crate::auth::entities::Permission::Reporter;

pub(super) fn tracker_routes() -> Vec<Route> {
    vec![Route::new(
        "/repos/{uid}/tracker",
        "tracker",
        vec![
            Op::get("get_tracker", tracker::status, Answer::json("Tracker"))
                .doc(
                    "The repo's issue tracker",
                    "That the instance's issue tracker answers, and what this token may do on the repo's \
                     issues, milestones and board. `tracker:*` scopes cap the tracker on their own: \
                     `repo:*` ones don't reach it, and it doesn't need them.",
                )
                .needs(Tracker(TrackerRead, Reporter)),
        ],
    )]
}
