//! Attempt counting for login and password change (DESIGN §8, work item AUTH-01).
//!
//! In memory and per process: a restart forgets, which is fine for a brake on guessing.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use portal_core::DomainError;

/// Failed attempts one login may collect per window.
pub const PER_LOGIN: u32 = 5;
/// Failed attempts one client address may collect per window, across all logins.
pub const PER_ADDRESS: u32 = 30;

pub struct Limiter {
    window: Duration,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl Limiter {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, Instant)>> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Refuses once `max` failures have been recorded inside the current window.
    pub fn check(&self, key: &str, max: u32) -> Result<(), DomainError> {
        let map = self.map();
        if let Some((count, since)) = map.get(key) {
            let age = since.elapsed();
            if *count >= max && age < self.window {
                return Err(DomainError::TooManyRequests {
                    retry_after: (self.window - age).as_secs().max(1),
                });
            }
        }
        Ok(())
    }

    pub fn fail(&self, key: &str) {
        let mut map = self.map();
        if map.len() > 50_000 {
            let window = self.window;
            map.retain(|_, (_, since)| since.elapsed() < window);
        }
        let now = Instant::now();
        let entry = map.entry(key.to_string()).or_insert((0, now));
        if entry.1.elapsed() >= self.window {
            *entry = (0, now);
        }
        entry.0 += 1;
    }

    pub fn clear(&self, key: &str) {
        self.map().remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_failures_per_window() {
        let l = Limiter::new(Duration::from_millis(60));
        for _ in 0..3 {
            assert!(l.check("login:alice", 3).is_ok());
            l.fail("login:alice");
        }
        match l.check("login:alice", 3) {
            Err(DomainError::TooManyRequests { retry_after }) => assert!(retry_after >= 1),
            other => panic!("{other:?}"),
        }
        // another key is unaffected, a success clears, and the window runs out
        assert!(l.check("login:bob", 3).is_ok());
        l.clear("login:alice");
        assert!(l.check("login:alice", 3).is_ok());
        for _ in 0..3 {
            l.fail("login:alice");
        }
        assert!(l.check("login:alice", 3).is_err());
        std::thread::sleep(Duration::from_millis(80));
        assert!(l.check("login:alice", 3).is_ok());
        l.fail("login:alice");
        assert!(
            l.check("login:alice", 3).is_ok(),
            "the old window does not count any more"
        );
    }
}
