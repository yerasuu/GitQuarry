//! How many repo copies run at once, on tokio's paused clock: a wait that has
//! nothing else to wait for ends at once, with the time it took on the clock.

use gitquarry_core::copy_slots::{COPY_QUEUE_WAIT, CopySlots};
use std::time::Duration;
use tokio::time::{Instant, timeout};

/// Short of the queue's own wait, so a slot that isn't free fails the test
/// instead of being waited for.
const AT_ONCE: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn a_third_copy_of_one_user_waits_and_is_refused() {
    let slots = CopySlots::default();
    let _one = slots.take("alice").await.unwrap();
    let _two = slots.take("alice").await.unwrap();

    let asked = Instant::now();
    assert!(slots.take("alice").await.is_err());
    assert!(asked.elapsed() >= COPY_QUEUE_WAIT);

    assert!(timeout(AT_ONCE, slots.take("bob")).await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_fifth_copy_waits_whoever_asks_and_goes_on_when_one_ends() {
    let slots = CopySlots::default();
    let first = slots.take("alice").await.unwrap();
    let _others = [
        slots.take("alice").await.unwrap(),
        slots.take("bob").await.unwrap(),
        slots.take("bob").await.unwrap(),
    ];
    assert!(slots.take("carol").await.is_err());

    let (carol, ()) = tokio::join!(slots.take("carol"), async {
        tokio::time::sleep(COPY_QUEUE_WAIT / 2).await;
        drop(first);
    });
    assert!(carol.is_ok());
}

#[tokio::test(start_paused = true)]
async fn waiting_for_ones_own_turn_takes_nothing_from_the_others() {
    let slots = CopySlots::default();
    let _alice = [slots.take("alice").await.unwrap(), slots.take("alice").await.unwrap()];

    let (queued, bob) = tokio::join!(slots.take("alice"), async {
        tokio::time::sleep(AT_ONCE).await;
        let first = timeout(AT_ONCE, slots.take("bob")).await.unwrap().unwrap();
        let second = timeout(AT_ONCE, slots.take("bob")).await.unwrap().unwrap();
        [first, second]
    });
    assert!(queued.is_err());
    drop(bob);
}

#[tokio::test(start_paused = true)]
async fn a_wait_given_up_on_keeps_no_slot() {
    let slots = CopySlots::default();
    let running = [slots.take("alice").await.unwrap(), slots.take("alice").await.unwrap()];
    assert!(timeout(AT_ONCE, slots.take("alice")).await.is_err());
    drop(running);

    let _one = timeout(AT_ONCE, slots.take("alice")).await.unwrap().unwrap();
    let _two = timeout(AT_ONCE, slots.take("alice")).await.unwrap().unwrap();
}
