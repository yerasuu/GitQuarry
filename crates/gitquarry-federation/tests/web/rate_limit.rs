use gitquarry_federation::rate_limit::*;
use std::time::{Duration, Instant};

#[test]
fn allows_up_to_max_then_blocks_within_the_window() {
    let limiter = PeerRateLimiter::default();
    let window = Duration::from_secs(60);
    assert!(limiter.check_public("1.2.3.4", 1, 2, window));
    assert!(limiter.check_public("1.2.3.4", 1, 2, window));
    assert!(!limiter.check_public("1.2.3.4", 1, 2, window));
}

#[test]
fn keys_are_independent() {
    let limiter = PeerRateLimiter::default();
    let window = Duration::from_secs(60);
    assert!(limiter.check_public("1.2.3.4", 1, 1, window));
    assert!(!limiter.check_public("1.2.3.4", 1, 1, window));
    // A different IP has its own independent allowance.
    assert!(limiter.check_public("5.6.7.8", 1, 1, window));
}

#[test]
fn public_and_token_buckets_are_independent() {
    let limiter = PeerRateLimiter::default();
    let window = Duration::from_secs(60);
    assert!(limiter.check_public("alice", 1, 1, window));
    assert!(!limiter.check_public("alice", 1, 1, window));
    // Same key string, but the token bucket is a separate counter.
    assert!(limiter.check_token("alice", 1, 1, window));
}

#[test]
fn a_zero_max_blocks_immediately() {
    let limiter = PeerRateLimiter::default();
    assert!(!limiter.check_public("1.2.3.4", 1, 0, Duration::from_secs(60)));
}

#[test]
fn evicting_idle_keys_never_resets_a_key_still_at_its_ceiling() {
    let open = Duration::from_secs(3600);
    let mut gap = Duration::from_millis(50);
    loop {
        let limiter = PeerRateLimiter::default();
        assert!(limiter.check_public("idle", 1, 1, open));
        let after_idle = Instant::now();
        std::thread::sleep(gap);
        let before_busy = Instant::now();
        assert!(limiter.check_public("busy", 1, 1, open));

        // One window since the first sweep, so this call sweeps: "idle" has
        // expired and goes, "busy" is still inside its window and stays.
        let window = after_idle.elapsed();
        assert!(limiter.check_public("other", 1, 1, window));
        // Stalled for longer than the gap, "busy" may have expired too and the
        // sweep be right to drop it: that round proves nothing.
        if before_busy.elapsed() < window {
            assert!(!limiter.check_public("busy", 1, 1, open));
            // Only the sweep can have forgotten a request this window still holds.
            assert!(limiter.check_public("idle", 1, 1, open));
            return;
        }
        gap *= 2;
    }
}

#[test]
fn an_expired_window_frees_up_the_allowance_again() {
    let limiter = PeerRateLimiter::default();
    // Every check says how long its window is, so the same request can be inside
    // one that no slow machine outlasts and past one that the sleep always does.
    let (open, expired) = (Duration::from_secs(3600), Duration::from_millis(20));
    assert!(limiter.check_public("1.2.3.4", 1, 1, open));
    std::thread::sleep(Duration::from_millis(30));
    assert!(!limiter.check_public("1.2.3.4", 1, 1, open));
    assert!(limiter.check_public("1.2.3.4", 1, 1, expired));
}
