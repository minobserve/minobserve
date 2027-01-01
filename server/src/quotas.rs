// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! How much each cluster can write per day, so that none can take the place of the others.

use std::{collections::HashMap, sync::Mutex, time::Instant};

const DAY: f64 = 86_400.0;

/// What a cluster can still write now. It can go below zero, since a request is never split.
struct Left {
    bytes: f64,
    at: Instant,
}

pub struct Quotas {
    per_day: f64,
    /// Only the clusters that have written something, whose names the server knows.
    left: Mutex<HashMap<String, Left>>,
}

impl Quotas {
    pub fn new(per_day: u64) -> Self {
        Self {
            per_day: per_day as f64,
            left: Mutex::default(),
        }
    }

    /// What the cluster can write at this time.
    fn refill<'a>(
        &self,
        all: &'a mut HashMap<String, Left>,
        cluster: &str,
        now: Instant,
    ) -> &'a mut f64 {
        let left = all.entry(cluster.to_string()).or_insert(Left {
            bytes: self.per_day,
            at: now,
        });
        let more = now.duration_since(left.at).as_secs_f64() / DAY * self.per_day;
        left.bytes = (left.bytes + more).min(self.per_day);
        left.at = now;
        &mut left.bytes
    }

    pub fn is_used_up(&self, cluster: &str) -> bool {
        let mut all = self.left.lock().unwrap();
        *self.refill(&mut all, cluster, Instant::now()) <= 0.0
    }

    /// Counts what is about to be written, if anything is left.
    pub fn take(&self, cluster: &str, bytes: usize) -> bool {
        let mut all = self.left.lock().unwrap();
        let left = self.refill(&mut all, cluster, Instant::now());
        let has_some = *left > 0.0;
        if has_some {
            *left -= bytes as f64;
        }
        has_some
    }

    /// For what could not be written.
    pub fn give_back(&self, cluster: &str, bytes: usize) {
        let mut all = self.left.lock().unwrap();
        *self.refill(&mut all, cluster, Instant::now()) += bytes as f64;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_cluster_gets_its_share_back_over_a_day() {
        let quotas = Quotas::new(1000);
        let start = Instant::now();
        let after = |hours: u64| start + Duration::from_secs(hours * 3600);
        let mut all = HashMap::new();
        *quotas.refill(&mut all, "a", start) -= 1500.0;
        for (hours, left) in [(0, -500.0), (6, -250.0), (18, 250.0), (100, 1000.0)] {
            assert!((*quotas.refill(&mut all, "a", after(hours)) - left).abs() < 0.1);
        }
    }

    #[test]
    fn only_one_request_can_go_beyond_the_limit() {
        let quotas = Quotas::new(1000);
        assert!(quotas.take("a", 5000));
        assert!(!quotas.take("a", 5000) && quotas.is_used_up("a"));
        quotas.give_back("a", 5000);
        assert!(!quotas.is_used_up("a") && quotas.take("a", 1));
    }
}
