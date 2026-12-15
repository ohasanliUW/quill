//! TigerBeetle time-based identifiers.
//!
//! A port of `id()` from TigerBeetle's Rust client
//! (`src/clients/rust/src/time_based_id.rs`, Apache-2.0), kept here so that the
//! SDK does not depend on that client, which is not published on crates.io.
//! Differences from the original: a poisoned lock is recovered rather than
//! panicking (the state is two integers, always left whole), and the lints this
//! workspace enables are satisfied.
//!
//! ## System clock warning
//!
//! Generating these IDs correctly depends on a well-behaved system clock. There
//! are two cases that will cause degenerate behavior:
//!
//! - The system clock changes into the past. IDs will be generated
//!   sequentially from the previous ID until the clock catches up with the
//!   future timestamp.
//!
//! - The system time is prior to the Unix epoch. IDs will be generated
//!   sequentially starting at the Unix epoch (plus a base random number).
//!
//! References:
//!
//! - <https://docs.tigerbeetle.com/coding/data-modeling/#tigerbeetle-time-based-identifiers-recommended>
//! - <https://github.com/ulid/spec>

use std::{
    cmp::Ordering,
    sync::{Mutex, PoisonError},
    time::SystemTime,
};

/// A time-based identifier: 48 bits of milliseconds since the UNIX epoch above
/// 80 random bits. Every call returns a greater number than the one before, and
/// the ids sort the same as numbers and as text.
pub fn id() -> u128 {
    GLOBAL_GENERATOR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(TbidGenerator::new)
        .next()
}

static GLOBAL_GENERATOR: Mutex<Option<TbidGenerator>> = Mutex::new(None);

struct TbidGenerator {
    ms_since_epoch: u128,
    random: u128, // 80 bits
}

impl TbidGenerator {
    fn new() -> TbidGenerator {
        TbidGenerator {
            ms_since_epoch: ms_since_epoch(SystemTime::now()),
            random: random_u80(),
        }
    }

    fn next(&mut self) -> u128 {
        self.next_from_system_time(SystemTime::now())
    }

    fn next_from_system_time(&mut self, now: SystemTime) -> u128 {
        *self = self.next_state_from_system_time(now);

        // Pack `ms_since_epoch` and `random` into a `u128`.
        //
        // |----------|    |----------------|
        //  Timestamp          Randomness
        //    48bits             80bits

        assert!(is_u80(self.random));

        self.ms_since_epoch << 80 | self.random
    }

    fn next_state_from_system_time(&self, now: SystemTime) -> TbidGenerator {
        let previous_ms_since_epoch = self.ms_since_epoch;
        let next_ms_since_epoch = ms_since_epoch(now);

        match next_ms_since_epoch.cmp(&previous_ms_since_epoch) {
            Ordering::Greater => {
                // The new time is greater than previous.
                // Use it and choose a new random number.
                TbidGenerator {
                    ms_since_epoch: next_ms_since_epoch,
                    random: random_u80(),
                }
            }
            Ordering::Equal | Ordering::Less => {
                // The new time is equal or less than previous.
                // Use the old time and increment the random number.
                match self.next_random() {
                    Some(next_random) => TbidGenerator {
                        ms_since_epoch: previous_ms_since_epoch,
                        random: next_random,
                    },
                    None => {
                        // `self.random` would overflow a `u80`. That takes many
                        // ids in a single millisecond and a large initial random
                        // value, though a broken clock can make a "millisecond"
                        // last forever.
                        //
                        // The ULID spec says this is an error. Instead, carry
                        // into the timestamp, moving time forward by 1ms, and
                        // generate a new random number (not zero: that would
                        // risk repeating an id). Generated ids will be ahead of
                        // the wall clock by 1 ms until time catches up.
                        TbidGenerator {
                            // A u128 has far more room than this ever needs.
                            ms_since_epoch: previous_ms_since_epoch.saturating_add(1),
                            random: random_u80(),
                        }
                    }
                }
            }
        }
    }

    fn next_random(&self) -> Option<u128> {
        assert!(is_u80(self.random));
        if self.random == U80_MASK {
            None
        } else {
            Some(self.random + 1)
        }
    }
}

/// Milliseconds since the UNIX epoch; zero for a time before it.
fn ms_since_epoch(time: SystemTime) -> u128 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

const U80_MASK: u128 = 0x_FFFF_FFFF_FFFF_FFFF_FFFF;

fn is_u80(val: u128) -> bool {
    val <= U80_MASK
}

fn random_u80() -> u128 {
    random_u128() & U80_MASK
}

fn random_u128() -> u128 {
    let a = u128::from(random_u64());
    let b = u128::from(random_u64());
    a | (b << 64)
}

/// A random number from the standard library's hasher, which seeds each
/// `RandomState` from the operating system.
fn random_u64() -> u64 {
    std::hash::Hasher::finish(&std::hash::BuildHasher::build_hasher(
        &std::collections::hash_map::RandomState::new(),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime};

    use super::{TbidGenerator, U80_MASK, id, ms_since_epoch};

    struct TestResult {
        id_start: u128,
        id_end: u128,
    }

    fn run_test_for_a_few_ms(mut id_generator: impl FnMut() -> u128) -> TestResult {
        // Enough time to transition between millisecond timestamps
        let test_duration = Duration::from_millis(10);
        let end_instant = Instant::now() + test_duration;

        let mut id_prev = 0;
        let mut id_start = None;
        let mut id_end = None;

        while Instant::now() < end_instant {
            let id_next = id_generator();

            assert!(id_prev < id_next, "ids not monotonically increasing");

            // Regression test - should not reset random to 0 on overflow,
            // but instead generate a new random number.
            let id_next_random_part = id_next & U80_MASK;
            assert_ne!(id_next_random_part, 0);

            // Don't waste other processes' time
            std::thread::yield_now();

            id_start = id_start.or(Some(id_next));
            id_end = Some(id_next);

            id_prev = id_next;
        }

        TestResult {
            id_start: id_start.unwrap(),
            id_end: id_end.unwrap(),
        }
    }

    fn assert_ids_monotonic_and_multiple_timestamps(id_generator: impl FnMut() -> u128) {
        let TestResult { id_start, id_end } = run_test_for_a_few_ms(id_generator);
        // Verify we transitioned between timestamps
        assert_ne!(id_start & !U80_MASK, id_end & !U80_MASK);
    }

    fn assert_ids_monotonic_and_single_timestamp(id_generator: impl FnMut() -> u128) {
        let TestResult { id_start, id_end } = run_test_for_a_few_ms(id_generator);
        // Verify we did not transition between timestamps
        assert_eq!(id_start & !U80_MASK, id_end & !U80_MASK);
    }

    #[test]
    fn test_ids_with_normal_clock() {
        assert_ids_monotonic_and_multiple_timestamps(id);
    }

    #[test]
    fn test_random_overflow_still_monotonic() {
        // Put this test in the future so the ms don't increment
        let future_time = SystemTime::now()
            .checked_add(Duration::from_secs(1_000_000))
            .unwrap();
        let mut idgen = TbidGenerator {
            ms_since_epoch: ms_since_epoch(future_time),
            random: U80_MASK - 10,
        };

        assert_ids_monotonic_and_multiple_timestamps(|| idgen.next());
    }

    #[test]
    fn test_reverse_time() {
        let mut idgen = TbidGenerator {
            ms_since_epoch: ms_since_epoch(SystemTime::now()),
            random: 0,
        };

        let mut count = 0;

        assert_ids_monotonic_and_single_timestamp(|| {
            let past_time_base = SystemTime::UNIX_EPOCH - Duration::from_secs(1_000_000);
            let past_time = past_time_base + Duration::from_millis(count);
            count += 1;
            idgen.next_from_system_time(past_time)
        });
    }

    #[test]
    fn test_reverse_time_then_catch_up() {
        let now = SystemTime::now();
        let mut idgen = TbidGenerator {
            ms_since_epoch: ms_since_epoch(now),
            random: 0,
        };

        let mut count = 0;

        assert_ids_monotonic_and_multiple_timestamps(|| {
            let past_time_base = now - Duration::from_millis(2);
            let past_time = past_time_base + Duration::from_millis(count);
            count += 1;
            idgen.next_from_system_time(past_time)
        });
    }

    #[test]
    fn test_prior_to_unix_epoch() {
        let mut idgen = TbidGenerator {
            ms_since_epoch: 0,
            random: 0,
        };

        let mut count = 0;

        assert_ids_monotonic_and_single_timestamp(|| {
            let past_time_base = SystemTime::UNIX_EPOCH - Duration::from_secs(1_000_000);
            let past_time = past_time_base + Duration::from_millis(count);
            count += 1;
            idgen.next_from_system_time(past_time)
        });
    }
}
