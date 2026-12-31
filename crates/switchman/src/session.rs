// The session pin table's pieces: the pin, its key, and the two pure rules
// that expire it and bound its size.
//
// A session is named by the value of a request header (SPEC-0001). The pin
// table remembers, per (model, header value), the backend that last served
// the session and when it was last used. The rules here are pure: they take
// the time as an argument, so a test fixes the clock and the expiry and the
// least-recently-used drop are deterministic. The reorder rule itself is the
// core's `session::apply_pin`; the table that feeds it lives in `state.rs`,
// inside the one critical section that guards the in-flight counts.
//
// @joestump-agent 12/30/2026 - Added for issue #25: the pin, its key, and
//   the expiry and size rules.

use std::collections::HashMap;

use switchman_core::session::PinOutcome;

/// The key of a pin: the model the request names and the session header's
/// value. One pin per model, so a session that uses two models carries two
/// pins, one for each.
// Governing: SPEC-0001 REQ "Session Pinning"
pub type Key = (String, String);

/// One pin: the backend a session is pinned to, when it was last used, and a
/// counter that orders pins by recency for the least-recently-used drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    /// Index into the configured backends.
    pub backend: usize,
    /// Millis since the epoch of the pin's last use; the clock the TTL reads.
    pub last_used: u64,
    /// A monotonic counter that breaks ties in recency, so the drop is
    /// deterministic even when two pins share a last-use millisecond.
    pub order: u64,
}

/// Drops pins not used within `ttl_millis` of `now`. Pure: the time is an
/// argument, so a test fixes the clock rather than waiting on the wall.
// Governing: SPEC-0001 REQ "Session Pinning"
pub fn expire(pins: &mut HashMap<Key, Pin>, now: u64, ttl_millis: u64) {
    pins.retain(|_, pin| now.saturating_sub(pin.last_used) <= ttl_millis);
}

/// Drops the least recently used pins until at most `max_entries` remain.
/// The order counter makes the drop deterministic even when two pins share a
/// last-use millisecond.
// Governing: SPEC-0001 REQ "Session Pinning"
pub fn enforce_limit(pins: &mut HashMap<Key, Pin>, max_entries: usize) {
    while pins.len() > max_entries {
        let oldest = pins
            .iter()
            .min_by_key(|(_, pin)| pin.order)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(key) => {
                pins.remove(&key);
            }
            None => break,
        }
    }
}

/// The pin outcome as the metric label carries it, in the spec's lowercase:
/// `new`, `kept`, `spilled` or `unavailable`.
// Governing: SPEC-0001 REQ "Session Pinning"
//
// @joestump-agent 12/31/2026 - Added for issue #25: the label of the
//   `switchman_session_pins_total` counter, one series per outcome.
pub fn outcome_label(outcome: PinOutcome) -> &'static str {
    match outcome {
        PinOutcome::New => "new",
        PinOutcome::Kept => "kept",
        PinOutcome::Spilled => "spilled",
        PinOutcome::Unavailable => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::{Key, Pin, enforce_limit, expire};
    use std::collections::HashMap;

    fn pins(entries: &[(Key, usize, u64, u64)]) -> HashMap<Key, Pin> {
        entries
            .iter()
            .map(|(key, backend, last_used, order)| {
                (
                    key.clone(),
                    Pin {
                        backend: *backend,
                        last_used: *last_used,
                        order: *order,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_pin_older_than_the_ttl_is_dropped_and_a_fresh_one_survives() {
        // Fixed clock: now is 10_000, the TTL is 1_000 millis.
        let mut table = pins(&[
            (("qwen".into(), "fresh".into()), 0, 9_500, 1),
            (("qwen".into(), "stale".into()), 1, 8_999, 2),
        ]);
        expire(&mut table, 10_000, 1_000);
        // 10_000 - 9_500 = 500 <= 1_000: kept. 10_000 - 8_999 = 1_001 > 1_000:
        // dropped. The boundary (exactly the TTL) is kept.
        assert_eq!(
            table
                .get(&("qwen".into(), "fresh".into()))
                .map(|p| p.backend),
            Some(0)
        );
        assert!(!table.contains_key(&("qwen".into(), "stale".into())));
    }

    #[test]
    fn a_pin_used_exactly_at_the_ttl_boundary_survives() {
        let mut table = pins(&[(("qwen".into(), "edge".into()), 0, 9_000, 1)]);
        expire(&mut table, 10_000, 1_000);
        assert_eq!(table.len(), 1, "now - last_used == ttl is not expired");
    }

    #[test]
    fn the_least_recently_used_pin_is_dropped_when_the_table_is_full() {
        // Three pins over a limit of two. The one with the smallest order is
        // the least recently used, so it goes first; the drop stops once the
        // table holds at most the limit.
        let mut table = pins(&[
            (("qwen".into(), "a".into()), 0, 100, 1),
            (("qwen".into(), "b".into()), 1, 200, 2),
            (("qwen".into(), "c".into()), 2, 300, 3),
        ]);
        enforce_limit(&mut table, 2);
        assert_eq!(table.len(), 2);
        assert!(
            !table.contains_key(&("qwen".into(), "a".into())),
            "oldest order dropped"
        );
        assert!(table.contains_key(&("qwen".into(), "b".into())));
        assert!(table.contains_key(&("qwen".into(), "c".into())));
    }

    #[test]
    fn the_order_counter_breaks_a_last_use_millisecond_tie() {
        // Two pins share a last-use millisecond. The order counter is handed
        // out in the order pins are recorded, so the smaller order was recorded
        // first and is the least recently used: it is the one dropped, and the
        // larger order stays.
        let mut table = pins(&[
            (("qwen".into(), "a".into()), 0, 500, 7),
            (("qwen".into(), "b".into()), 1, 500, 3),
        ]);
        enforce_limit(&mut table, 1);
        assert_eq!(table.len(), 1);
        assert!(
            table.contains_key(&("qwen".into(), "a".into())),
            "the larger order was recorded later, so it stays"
        );
        assert!(
            !table.contains_key(&("qwen".into(), "b".into())),
            "the smaller order was recorded first, so it is dropped"
        );
    }

    #[test]
    fn enforcing_a_limit_never_shrinks_a_table_already_under_it() {
        let table = pins(&[
            (("qwen".into(), "a".into()), 0, 100, 1),
            (("qwen".into(), "b".into()), 1, 200, 2),
        ]);
        let mut table = table;
        enforce_limit(&mut table, 10);
        assert_eq!(table.len(), 2);
    }
}
