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
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// About what a stream needs in the memory, beside the names of its fields.
pub const STREAM: usize = 16 << 10;

/// Limits what stays in the memory for as long as the server runs, such as the names of streams
/// and fields. No cluster can use up the share of the others.
pub struct Budget {
    /// For one cluster.
    share: usize,
    total: usize,
    used: Mutex<HashMap<String, usize>>,
}

impl Budget {
    pub fn new(share: usize, total: usize) -> Arc<Self> {
        Arc::new(Self {
            share,
            total,
            used: Mutex::default(),
        })
    }

    /// The main login has no cluster, and a larger share.
    fn share(&self, cluster: &str) -> usize {
        match cluster {
            "" => self.total / 2,
            _ => self.share,
        }
    }

    fn has_room(&self, used: &HashMap<String, usize>, cluster: &str, bytes: usize) -> bool {
        let own = used.get(cluster).copied().unwrap_or(0);
        // who has more than its share, from the time before there was a limit, blocks no others
        let all = used.iter().map(|(name, used)| self.share(name).min(*used));
        own + bytes <= self.share(cluster) && all.sum::<usize>() + bytes <= self.total
    }
}

/// What one table takes of a budget, by cluster. It goes back when the table is gone.
pub struct Charges {
    budget: Arc<Budget>,
    bytes: HashMap<String, usize>,
}

impl Drop for Charges {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap();
        for (cluster, bytes) in &self.bytes {
            let own = used.get_mut(cluster).expect("added before");
            *own -= bytes;
            if *own == 0 {
                used.remove(cluster);
            }
        }
    }
}

impl Charges {
    pub fn new(budget: &Arc<Budget>) -> Self {
        Self {
            budget: budget.clone(),
            bytes: HashMap::new(),
        }
    }

    /// Returns false if there is no room.
    pub fn take(&mut self, cluster: &str, bytes: usize) -> bool {
        let mut used = self.budget.used.lock().unwrap();
        if !self.budget.has_room(&used, cluster, bytes) {
            return false;
        }
        *used.entry(cluster.to_string()).or_insert(0) += bytes;
        *self.bytes.entry(cluster.to_string()).or_insert(0) += bytes;
        true
    }

    pub fn give_back(&mut self, cluster: &str, bytes: usize) {
        let own = self.bytes.get_mut(cluster).filter(|_| bytes > 0);
        if let Some(own) = own {
            *own -= bytes;
            let mut used = self.budget.used.lock().unwrap();
            *used.get_mut(cluster).expect("added before") -= bytes;
        }
    }

    /// For what is on the disk already, and so cannot be refused any more.
    pub fn add(&mut self, cluster: &str, bytes: usize) {
        let mut used = self.budget.used.lock().unwrap();
        *used.entry(cluster.to_string()).or_insert(0) += bytes;
        *self.bytes.entry(cluster.to_string()).or_insert(0) += bytes;
    }

    /// What each cluster has taken.
    pub fn bytes(&self) -> &HashMap<String, usize> {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_cannot_use_up_the_share_of_others() {
        let budget = Budget::new(10, 30);
        let (mut first, mut second) = (Charges::new(&budget), Charges::new(&budget));
        assert!(first.take("a", 6) && second.take("a", 4) && !second.take("a", 1));
        assert!(second.take("b", 10) && first.take("", 10) && !first.take("c", 1));
        drop(second);
        assert!(first.take("", 5) && !first.take("", 1));
        first.add("a", 100);
        assert!(!first.take("a", 1) && first.take("c", 5) && !first.take("c", 1));
        first.give_back("c", 3);
        assert!(first.take("c", 3) && !first.take("c", 1));
        drop(first);
        assert!(budget.used.lock().unwrap().is_empty());
    }
}
