//! What the supervisor lets this child hold: the last `Grant`, asked before
//! every new isolate.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use iso4_core::{process_rss_bytes, Admission, Ask, AskKind, Refusal};
use iso4_wire::frame::Grant;

const MB: u64 = 1024 * 1024;

/// Without a grant nothing is refused here; the engine's own lines hold either way.
#[derive(Debug, Default)]
pub struct Grants {
    held: Mutex<Option<Held>>,
}

#[derive(Clone, Copy, Debug)]
struct Held {
    max_bytes: u64,
    lease_ends: Instant,
}

impl Grants {
    /// Replaces the last grant; the lease runs from `now`.
    pub fn set(&self, grant: Grant, now: Instant) {
        let held = Held {
            max_bytes: grant.max_bytes,
            lease_ends: now + Duration::from_millis(grant.lease_ms.into()),
        };
        *self.held.lock().unwrap_or_else(|p| p.into_inner()) = Some(held);
    }
}

impl Admission for Grants {
    fn admit(&self, ask: &Ask) -> Result<(), Refusal> {
        // Neither starts an isolate.
        if matches!(ask.kind, AskKind::Join | AskKind::Reuse) {
            return Ok(());
        }
        let rss = process_rss_bytes();
        let held = *self.held.lock().unwrap_or_else(|p| p.into_inner());
        match held {
            Some(held) => check(held, ask, Instant::now(), rss).map_err(Refusal::Capacity),
            None => Ok(()),
        }
    }
}

/// `Err` holds the refusal text for a new isolate.
fn check(held: Held, ask: &Ask, now: Instant, rss: Option<u64>) -> Result<(), String> {
    if now >= held.lease_ends {
        return Err(format!(
            "no capacity for a new isolate: the memory lease from this process's supervisor \
             ran out {} ms ago; warm instances keep serving",
            now.duration_since(held.lease_ends).as_millis()
        ));
    }
    if held.max_bytes == 0 {
        return Err(
            "no capacity for a new isolate: the memory ceiling set by this process's supervisor \
             is 0 MB; warm instances keep serving"
                .to_string(),
        );
    }
    // Any other ceiling is off then, as the engine's own lines are.
    let Some(rss) = rss else {
        return Ok(());
    };
    let used = rss.saturating_add(ask.starting_bytes);
    let ceiling_mb = held.max_bytes / MB;
    if ask.cap_bytes == 0 {
        if used < held.max_bytes {
            return Ok(());
        }
        return Err(format!(
            "no capacity for a new isolate: this run is uncapped (memoryMb: 0), and measured \
             iso4 memory plus isolates still starting ({} MB) is at or above the memory \
             ceiling set by this process's supervisor ({ceiling_mb} MB)",
            used / MB
        ));
    }
    let total = used.saturating_add(ask.cap_bytes);
    if total <= held.max_bytes {
        return Ok(());
    }
    Err(format!(
        "no capacity for a new isolate: measured iso4 memory ({} MB), isolates still starting \
         ({} MB) and this run's heap ceiling ({} MB) total {} MB, crossing the memory ceiling \
         set by this process's supervisor ({ceiling_mb} MB)",
        rss / MB,
        ask.starting_bytes / MB,
        ask.cap_bytes / MB,
        // Rounded up: it must not read like the ceiling itself.
        total.div_ceil(MB)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(kind: AskKind, cap_mb: u64, starting_mb: u64) -> Ask {
        Ask {
            kind,
            cap_bytes: cap_mb * MB,
            starting_bytes: starting_mb * MB,
        }
    }

    #[test]
    fn a_new_isolate_must_fit_under_the_ceiling() {
        let now = Instant::now();
        let held = Held {
            max_bytes: 200 * MB,
            lease_ends: now + Duration::from_secs(1),
        };
        let at = |cap, starting, rss_mb| {
            let ask = ask(AskKind::OneOff, cap, starting);
            check(held, &ask, now, Some(rss_mb * MB))
        };
        assert_eq!(at(128, 0, 72), Ok(()), "exactly on the ceiling");
        for over in [at(128, 0, 73), at(128, 1, 72)] {
            assert!(over.unwrap_err().contains("memory ceiling"));
        }
        let by_a_byte = check(held, &ask(AskKind::OneOff, 128, 0), now, Some(72 * MB + 1));
        assert!(by_a_byte.unwrap_err().contains("total 201 MB"));
        assert_eq!(at(0, 0, 199), Ok(()), "uncapped, below the ceiling");
        assert!(at(0, 0, 200).unwrap_err().contains("uncapped"));
        assert!(at(0, 1, 199).unwrap_err().contains("uncapped"));

        let unreadable = |now| check(held, &ask(AskKind::OneOff, 300, 0), now, None);
        assert_eq!(unreadable(now), Ok(()));
        assert!(unreadable(held.lease_ends).unwrap_err().contains("lease"));
        let none = Held {
            max_bytes: 0,
            ..held
        };
        for cap in [0, 128] {
            let refusal = check(none, &ask(AskKind::OneOff, cap, 0), now, None);
            assert!(refusal.unwrap_err().contains("memory ceiling"));
        }
    }

    #[test]
    fn a_lease_ends_on_time_and_a_new_grant_starts_another() {
        let grants = Grants::default();
        let refusal = |kind| match grants.admit(&ask(kind, 1, 0)) {
            Ok(()) => None,
            Err(Refusal::Capacity(text)) => Some(text),
            Err(other) => panic!("{other:?}"),
        };
        let new = [AskKind::OneOff, AskKind::Spawn];
        assert!(new.iter().all(|k| refusal(*k).is_none()), "no grant yet");

        let grant = Grant {
            max_bytes: u64::MAX,
            lease_ms: 10_000,
        };
        let over = Grant {
            lease_ms: 0,
            ..grant
        };
        grants.set(over, Instant::now());
        for kind in new {
            assert!(refusal(kind).unwrap().contains("lease"));
        }
        assert!(refusal(AskKind::Join).is_none() && refusal(AskKind::Reuse).is_none());
        grants.set(grant, Instant::now());
        assert!(new.iter().all(|k| refusal(*k).is_none()));
    }
}
