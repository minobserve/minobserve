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

    fn update(&self, cluster: &str, now: Instant, used: f64) -> f64 {
        let mut all = self.left.lock().unwrap();
        let left = all.entry(cluster.to_string()).or_insert(Left {
            bytes: self.per_day,
            at: now,
        });
        let more = now.duration_since(left.at).as_secs_f64() / DAY * self.per_day;
        left.bytes = (left.bytes + more).min(self.per_day) - used;
        left.at = now;
        left.bytes
    }

    pub fn is_used_up(&self, cluster: &str) -> bool {
        self.update(cluster, Instant::now(), 0.0) <= 0.0
    }

    /// Counts what has been saved.
    pub fn add(&self, cluster: &str, bytes: usize) {
        self.update(cluster, Instant::now(), bytes as f64);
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
        assert_eq!(quotas.update("a", start, 1500.0), -500.0);
        assert!((quotas.update("a", after(6), 0.0) + 250.0).abs() < 0.1);
        assert!((quotas.update("a", after(18), 0.0) - 250.0).abs() < 0.1);
        assert_eq!(quotas.update("a", after(100), 0.0), 1000.0);
        assert!(!quotas.is_used_up("b"));
        quotas.add("b", 1000);
        assert!(quotas.update("b", Instant::now(), 0.0) < 1.0);
    }
}
