//! What waits for the server, and how far the log files have been read. Both are in one queue on
//! the disk, so that a position can never be ahead of the records that are safe.

use std::{
    io,
    path::PathBuf,
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

use minobserve_core::{
    disk::Location,
    queue::{Item, Queue, Receipt},
};
use serde::{Deserialize, Serialize};

/// How far a file has been read, and the checksum of all bytes up to there.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Position {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub offset: u64,
    pub crc: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Logs,
    Metrics,
}

/// The first line of a payload. The body for the server follows.
#[derive(Deserialize, Serialize)]
pub struct Header {
    pub kind: Kind,
    /// Where the files have been read to, with the records of this payload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub positions: Vec<Position>,
    /// The same for the journal of systemd.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    positions: Vec<Position>,
    cursor: Option<String>,
}

/// Agents that could not read the journal saved only the positions.
#[derive(Deserialize)]
#[serde(untagged)]
enum Saved {
    Positions(Vec<Position>),
    State(State),
}

impl From<Saved> for State {
    fn from(saved: Saved) -> Self {
        match saved {
            Saved::State(state) => state,
            Saved::Positions(positions) => Self {
                positions,
                cursor: None,
            },
        }
    }
}

impl Header {
    pub fn parse(payload: &[u8]) -> Option<(Self, &[u8])> {
        let end = payload.iter().position(|byte| *byte == b'\n')?;
        let header = serde_json::from_slice(&payload[..end]).ok()?;
        Some((header, &payload[end + 1..]))
    }
}

struct Inner {
    queue: Queue,
    state: State,
}

pub struct Buffer {
    inner: Mutex<Inner>,
    added: Condvar,
    max_disk: u64,
}

fn update(state: &mut State, header: Header) {
    let positions = &mut state.positions;
    for position in header.positions {
        let is_same = |p: &&mut Position| (p.dev, p.ino) == (position.dev, position.ino);
        match positions.iter_mut().find(is_same) {
            Some(known) => *known = position,
            None => positions.push(position),
        }
    }
    state.cursor = header.cursor.or(state.cursor.take());
}

fn invalid<E>(_: E) -> io::Error {
    io::Error::other("The queue has an entry that this agent cannot read")
}

impl Buffer {
    pub fn open(dir: PathBuf, max_disk: u64) -> io::Result<Self> {
        let (queue, found) = Queue::open(Location::from(dir))?;
        let mut state = match found.state.is_empty() {
            true => State::default(),
            false => serde_json::from_slice::<Saved>(&found.state)
                .map_err(invalid)?
                .into(),
        };
        for payload in &found.since {
            let (header, _) = Header::parse(payload).ok_or(()).map_err(invalid)?;
            update(&mut state, header);
        }
        Ok(Self {
            inner: Mutex::new(Inner { queue, state }),
            added: Condvar::new(),
            max_disk,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .expect("no thread panics while it has this")
    }

    pub fn positions(&self) -> Vec<Position> {
        self.lock().state.positions.clone()
    }

    pub fn cursor(&self) -> Option<String> {
        self.lock().state.cursor.clone()
    }

    /// Returns once the body is safe on the disk. After an error the caller still has to keep it.
    pub fn add(&self, header: Header, body: &[u8]) -> io::Result<()> {
        let mut payload = serde_json::to_vec(&header)?;
        payload.push(b'\n');
        payload.extend_from_slice(body);
        let mut inner = self.lock();
        if inner.queue.len_on_disk() >= self.max_disk {
            return Err(io::Error::other("Too much waits for the server"));
        }
        let state = serde_json::to_vec(&inner.state)?;
        inner.queue.push(&payload, &state)?;
        update(&mut inner.state, header);
        self.added.notify_all();
        Ok(())
    }

    /// Forgets files that are gone.
    pub fn retain(&self, is_there: impl Fn(&Position) -> bool) {
        self.lock().state.positions.retain(is_there);
    }

    /// Waits until there is something to send.
    pub fn next(&self) -> io::Result<Item> {
        let mut inner = self.lock();
        loop {
            if let Some(item) = inner.queue.first()? {
                return Ok(item);
            }
            let wait = self.added.wait_timeout(inner, Duration::from_secs(60));
            inner = wait.expect("no thread panics while it has this").0;
        }
    }

    pub fn confirm(&self, receipt: Receipt) {
        self.lock().queue.confirm(receipt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(ino: u64, offset: u64) -> Header {
        let path = PathBuf::from("a");
        let position = Position {
            path,
            dev: 1,
            ino,
            offset,
            crc: 0,
        };
        Header {
            kind: Kind::Logs,
            positions: vec![position],
            cursor: None,
        }
    }

    #[test]
    fn positions_survive_with_their_records() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Buffer::open(dir.path().join("queue"), 1 << 20).unwrap();
        let buffer = open();
        buffer.add(header(1, 5), b"x").unwrap();
        buffer.add(header(2, 7), b"y").unwrap();
        let buffer = open();
        buffer.add(header(1, 9), b"z").unwrap();
        for _ in 0..3 {
            let receipt = buffer.next().unwrap().deliver(|_| true).unwrap();
            buffer.confirm(receipt);
        }
        let positions = open().positions();
        let offsets: Vec<_> = positions.iter().map(|p| (p.ino, p.offset)).collect();
        assert_eq!(offsets, [(1, 9), (2, 7)]);
    }

    #[test]
    fn a_cursor_survives_with_its_records() {
        let old: Saved = serde_json::from_slice(b"[]").unwrap();
        assert!(State::from(old).positions.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let open = || Buffer::open(dir.path().join("queue"), 1 << 20).unwrap();
        let buffer = open();
        let cursor = |cursor: &str| Header {
            positions: vec![],
            cursor: Some(cursor.into()),
            ..header(0, 0)
        };
        buffer.add(cursor("a"), b"x").unwrap();
        buffer.add(cursor("b"), b"y").unwrap();
        buffer.add(header(1, 5), b"z").unwrap();
        for _ in 0..3 {
            let receipt = buffer.next().unwrap().deliver(|_| true).unwrap();
            buffer.confirm(receipt);
        }
        let buffer = open();
        assert_eq!(buffer.cursor().as_deref(), Some("b"));
        assert_eq!(buffer.positions().len(), 1);
    }

    #[test]
    fn refuses_more_than_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let buffer = Buffer::open(dir.path().to_path_buf(), 1000).unwrap();
        buffer.add(header(1, 5), &[1; 1000]).unwrap();
        assert!(buffer.add(header(1, 6), b"").is_err());
        assert_eq!(buffer.positions()[0].offset, 5);
    }
}
