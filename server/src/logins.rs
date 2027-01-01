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
    collections::HashMap,
    fs, io,
    net::{IpAddr, Ipv6Addr},
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

/// How many wrong passwords an address can try at once, and how long it takes until one more.
const TRIES: u32 = 10;
const TRY_EVERY: Duration = Duration::from_secs(6);
/// Addresses beyond these many share one entry, so that they cannot fill the memory.
const MAX_ADDRESSES: usize = 4096;
const REPORT_EVERY: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Failed {
    /// When an address has all its tries again.
    free_at: HashMap<IpAddr, Instant>,
    unreported: u64,
    reported: Option<Instant>,
}

/// Wrong passwords.
#[derive(Default)]
pub struct Attempts(Mutex<Failed>);

/// One client can have all addresses of an IPv6 network.
pub fn network(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() >> 64 << 64).into(),
        v4 => v4,
    }
}

impl Failed {
    fn key(&self, address: IpAddr) -> IpAddr {
        let key = network(address);
        match self.free_at.len() < MAX_ADDRESSES || self.free_at.contains_key(&key) {
            true => key,
            false => Ipv6Addr::UNSPECIFIED.into(),
        }
    }
}

impl Attempts {
    /// Whether this address has to wait before it can try another password.
    pub fn is_blocked(&self, address: IpAddr) -> bool {
        let failed = self.0.lock().unwrap();
        let free_at = failed.free_at.get(&failed.key(address));
        let limit = Instant::now() + TRY_EVERY * (TRIES - 1);
        free_at.is_some_and(|free_at| *free_at > limit)
    }

    pub fn failed(&self, address: IpAddr) {
        let now = Instant::now();
        let mut failed = self.0.lock().unwrap();
        if failed.free_at.len() >= MAX_ADDRESSES {
            failed.free_at.retain(|_, free_at| *free_at > now);
        }
        let key = failed.key(address);
        let free_at = failed.free_at.entry(key).or_insert(now);
        *free_at = (*free_at).max(now) + TRY_EVERY;
    }

    /// Writes to the log, but not for each of many.
    pub fn report(&self, address: IpAddr, user: &str) {
        let mut failed = self.0.lock().unwrap();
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

    #[test]
    fn an_address_gets_few_tries() {
        let attempts = Attempts::default();
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        for _ in 0..TRIES {
            assert!(!attempts.is_blocked(a));
            attempts.failed(a);
        }
        assert!(attempts.is_blocked(a) && !attempts.is_blocked(b));
        let v6 = |text: &str| text.parse::<IpAddr>().unwrap();
        for n in 0..TRIES {
            attempts.failed(v6(&format!("2001:db8::{n}:1")));
        }
        assert!(attempts.is_blocked(v6("2001:db8::ffff:0:0:1")));
        assert!(!attempts.is_blocked(v6("2001:db8:0:1::1")));
        assert!(attempts.is_blocked(v6("::ffff:10.0.0.1")));
    }

    #[test]
    fn many_addresses_need_little_memory() {
        let attempts = Attempts::default();
        for n in 0..2 * MAX_ADDRESSES as u32 {
            attempts.failed(IpAddr::V4(n.into()));
        }
        assert!(attempts.0.lock().unwrap().free_at.len() <= MAX_ADDRESSES + 1);
        assert!(attempts.is_blocked("99.0.0.1".parse().unwrap()));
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
