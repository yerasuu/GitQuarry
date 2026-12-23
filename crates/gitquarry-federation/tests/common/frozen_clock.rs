//! Tokio's clock held still while a test does real network I/O. The dials'
//! timeouts, the waiting budgets and the cache lifetimes under test go by
//! that clock, so on a loaded machine none of them runs out unless the test
//! moves it (`tokio::time::advance`), however long the I/O takes.
//!
//! Only for a runtime of one thread, as `#[tokio::test]` makes by default.

use std::future::Future;
use std::sync::mpsc;
use std::time::Duration;

/// Keeps the clock from moving on its own until dropped.
pub struct FrozenClock {
    _until_dropped: mpsc::Sender<()>,
}

/// Paused alone, the clock jumps to the next timer whenever the runtime is
/// idle, and waiting for a socket counts as idle. It doesn't while a blocking
/// task runs, so one runs for as long as the guard lives.
pub fn freeze() -> FrozenClock {
    tokio::time::pause();
    let (sender, dropped) = mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || dropped.recv());
    FrozenClock { _until_dropped: sender }
}

/// Real time, during which the runtime's other tasks and its I/O go on.
pub async fn pause_for(time: Duration) {
    tokio::task::spawn_blocking(move || std::thread::sleep(time))
        .await
        .unwrap();
}

/// What `future` gives without the clock moving: one that waits for a timer
/// never ends, and panics here after five real minutes.
pub async fn soon<F: Future>(future: F) -> F::Output {
    let give_up = async {
        for _ in 0..3000 {
            pause_for(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        output = future => output,
        () = give_up => panic!("still waiting, with the clock stopped"),
    }
}
