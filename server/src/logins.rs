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

//! What makes it hard to guess the main password, and ends sessions before their time.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    net::{IpAddr, Ipv6Addr},
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

/// How many wrong passwords an address can try at once, and how long it takes until one more.
const TRIES: u32 = 10;
const TRY_EVERY: Duration = Duration::from_secs(6);
/// A larger IPv6 network can be that of one client, or of many that share it.
const NETWORK_TRIES: u32 = 100;
const NETWORK_BITS: u32 = 48;
/// Who has tried the most recently, so that many addresses cannot fill the memory.
const MAX_ENTRIES: usize = 4096;
const REPORT_EVERY: Duration = Duration::from_secs(10);
/// A shorter password can be guessed, however slow the guesses are.
const MIN_PASSWORD: usize = 12;

/// Who tries, and as which cluster, or as the main login. So one cannot use up the tries of another.
type Key = (IpAddr, u32, Option<String>);

#[derive(Default)]
struct Failed {
    /// When somebody has all tries again.
    free_at: HashMap<Key, Instant>,
    unreported: u64,
    reported: Option<Instant>,
}

/// Wrong passwords.
#[derive(Default)]
pub struct Attempts {
    failed: Mutex<Failed>,
    /// From where clusters have sent something. They go on even if somebody behind the same proxy
    /// guesses.
    known: Mutex<HashSet<Key>>,
}

/// The first bits of an IPv6 address.
fn prefix(address: IpAddr, bits: u32) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() >> (128 - bits) << (128 - bits)).into(),
        v4 => v4,
    }
}

/// One client can have all addresses of an IPv6 network.
pub fn network(address: IpAddr) -> IpAddr {
    prefix(address, 64)
}

/// Whose tries count, with how many there are.
fn keys(address: IpAddr, cluster: Option<&str>) -> impl Iterator<Item = (Key, u32)> {
    let has_network = address.to_canonical().is_ipv6();
    let networks = [(64, TRIES), (NETWORK_BITS, NETWORK_TRIES)];
    let networks = networks.into_iter().take(1 + usize::from(has_network));
    let cluster = cluster.map(String::from);
    networks.map(move |(bits, tries)| ((prefix(address, bits), bits, cluster.clone()), tries))
}

/// Whether the password is one that everybody can read.
pub fn is_example(password: &str) -> bool {
    password.contains("change-me")
}

/// What is wrong with the password of a cluster, which no person has to type.
pub fn problem_of(password: &str) -> Option<String> {
    if is_example(password) {
        return Some("the password is that of the example".into());
    }
    let is_short = password.chars().count() < MIN_PASSWORD;
    is_short.then(|| format!("a password needs at least {MIN_PASSWORD} characters"))
}

impl Attempts {
    /// Whether this address has to wait before it can try another password.
    pub fn is_blocked(&self, address: IpAddr, cluster: Option<&str>) -> bool {
        let (now, failed) = (Instant::now(), self.failed.lock().unwrap());
        let mut keys = keys(address, cluster);
        keys.any(|(key, tries)| {
            let limit = now + TRY_EVERY * TRIES / tries * (tries - 1);
            failed.free_at.get(&key).is_some_and(|free| *free > limit)
        })
    }

    pub fn failed(&self, address: IpAddr, cluster: Option<&str>) {
        let now = Instant::now();
        let free_at = &mut self.failed.lock().unwrap().free_at;
        for (key, tries) in keys(address, cluster) {
            if free_at.len() >= MAX_ENTRIES && !free_at.contains_key(&key) {
                free_at.retain(|_, free| *free > now);
                // the one with the fewest wrong tries, so that nobody new is kept out
                let first = free_at.iter().min_by_key(|(_, free)| **free);
                if let Some(first) = first.map(|(key, _)| key.clone())
                    && free_at.len() >= MAX_ENTRIES
                {
                    free_at.remove(&first);
                }
            }
            let free = free_at.entry(key).or_insert(now);
            *free = (*free).max(now) + TRY_EVERY * TRIES / tries;
        }
    }

    /// After the right password of a cluster.
    pub fn worked(&self, address: IpAddr, cluster: &str) {
        let key = (network(address), 64, Some(cluster.to_string()));
        let mut known = self.known.lock().unwrap();
        if !known.contains(&key) {
            if known.len() >= MAX_ENTRIES {
                known.clear();
            }
            known.insert(key);
        }
    }

    pub fn is_known(&self, address: IpAddr, cluster: &str) -> bool {
        let key = (network(address), 64, Some(cluster.to_string()));
        self.known.lock().unwrap().contains(&key)
    }

    /// Writes to the log, but not for each of many.
    pub fn report(&self, address: IpAddr, user: &str) {
        let mut failed = self.failed.lock().unwrap();
        failed.unreported += 1;
        if failed.reported.is_none_or(|at| at.elapsed() > REPORT_EVERY) {
            let user: String = user.chars().take(100).collect();
            eprintln!(
                "{} failed logins, the last one from {address} as {user:?}",
                failed.unreported
            );
            failed.unreported = 0;
            failed.reported = Some(Instant::now());
        }
    }
}

/// Sessions that somebody has ended, with the seconds since 1970 at which they would have ended.
pub struct Ended {
    path: PathBuf,
    sessions: Mutex<HashMap<String, i64>>,
}

impl Ended {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let text = match fs::read_to_string(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            text => text?,
        };
        let sessions = text.lines().filter_map(|line| {
            let (end, id) = line.split_once(' ')?;
            Some((id.to_string(), end.parse().ok()?))
        });
        Ok(Self {
            path,
            sessions: Mutex::new(sessions.collect()),
        })
    }

    pub fn contains(&self, id: &str) -> bool {
        self.sessions.lock().unwrap().contains_key(id)
    }

    /// An error means that the session would work again after a restart.
    pub fn add(&self, id: &str, end: i64, now: i64) -> io::Result<()> {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, end| *end > now);
        sessions.insert(id.to_string(), end);
        let lines = sessions.iter().map(|(id, end)| format!("{end} {id}\n"));
        let new = self.path.with_extension("new");
        fs::write(&new, lines.collect::<String>())?;
        fs::rename(new, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn an_address_gets_few_tries() {
        let attempts = Attempts::default();
        let (a, b) = (ip("10.0.0.1"), ip("10.0.0.2"));
        for _ in 0..TRIES {
            assert!(!attempts.is_blocked(a, None));
            attempts.failed(a, None);
        }
        assert!(attempts.is_blocked(a, None) && !attempts.is_blocked(b, None));
        assert!(!attempts.is_blocked(a, Some("x")));
        for n in 0..TRIES {
            attempts.failed(ip(&format!("2001:db8::{n}:1")), None);
        }
        assert!(attempts.is_blocked(ip("2001:db8::ffff:0:0:1"), None));
        assert!(!attempts.is_blocked(ip("2001:db8:0:1::1"), None));
        assert!(attempts.is_blocked(ip("::ffff:10.0.0.1"), None));
    }

    #[test]
    fn many_addresses_keep_nobody_out() {
        let attempts = Attempts::default();
        let mut tries = 0;
        for n in 0..2 * MAX_ENTRIES {
            let address = ip(&format!("2001:db8:0:{n:x}::1"));
            if !attempts.is_blocked(address, None) {
                attempts.failed(address, None);
                tries += 1;
            }
        }
        // one network, whose owner has all of these
        assert!((NETWORK_TRIES..NETWORK_TRIES + 20).contains(&tries));
        assert!(!attempts.is_blocked(ip("2001:db8:1::1"), None));

        let first = ip("10.0.0.1");
        (0..TRIES).for_each(|_| attempts.failed(first, None));
        for n in 0..2 * MAX_ENTRIES as u32 {
            let address = IpAddr::V4((0x0b00_0000 + n).into());
            assert!(!attempts.is_blocked(address, None));
            attempts.failed(address, None);
        }
        assert!(attempts.failed.lock().unwrap().free_at.len() <= MAX_ENTRIES);
        assert!(!attempts.is_blocked(ip("99.0.0.1"), None));
        assert!(attempts.is_blocked(first, None));
    }

    #[test]
    fn short_passwords_have_a_problem() {
        for password in ["", "secret", "change-me-too", "elevenchars"] {
            assert!(problem_of(password).is_some(), "{password}");
        }
        assert!(problem_of("twelve chars").is_none());
    }

    #[test]
    fn ended_sessions_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ended");
        let ended = Ended::open(path.clone()).unwrap();
        ended.add("a", 10, 5).unwrap();
        ended.add("b", 20, 6).unwrap();
        assert!(ended.contains("a") && ended.contains("b") && !ended.contains("c"));
        ended.add("c", 30, 15).unwrap();
        let ended = Ended::open(path).unwrap();
        assert!(!ended.contains("a") && ended.contains("b") && ended.contains("c"));
    }
}
