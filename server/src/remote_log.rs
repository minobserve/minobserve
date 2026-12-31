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

//! The write-ahead log on S3, for servers whose disk does not last. A server first claims the
//! address with the next number of `epochs/`. Whatever it writes counts only if there is no higher
//! number afterwards, since a server that comes later reads what was there when it made its claim.
//! `core/proofs/takeover.rs` proves that this loses nothing, however long the old server lives on.

use std::{sync::Arc, time::Duration};

use futures::{Stream, StreamExt, stream};
use lance_core::{Error, Result};
use minobserve_core::frame::{HEADER, read_records, write_records};
use tokio::{runtime::Handle, sync::Notify, time::timeout};

use crate::remote::Remote;

const EPOCHS: &str = "epochs";
const LOG: &str = "wal";
/// After this, clients should rather send again.
const MAX_WAIT: Duration = Duration::from_secs(20);
const PARALLEL: usize = 8;

/// The right to write to an address, until another server claims it.
#[derive(Clone)]
pub struct Claim {
    remote: Remote,
    epoch: u64,
    lost: Arc<Notify>,
}

fn taken_over() -> Error {
    Error::io("Another server has taken over the address on S3")
}

impl Claim {
    pub async fn new(remote: &Remote) -> Result<Self> {
        loop {
            let names = remote.names(EPOCHS).await?;
            let last = names.iter().filter_map(|name| name.parse::<u64>().ok());
            let epoch = last.max().unwrap_or(0) + 1;
            // also false if a retry finds what it has created itself, which only skips a number
            if remote.create(EPOCHS, &format!("{epoch:010}")).await? {
                return Ok(Self {
                    remote: remote.clone(),
                    epoch,
                    lost: Arc::default(),
                });
            }
        }
    }

    /// Fails if another server has the address by now, or if that cannot be known.
    pub async fn check(&self) -> Result<()> {
        let next = format!("{:010}", self.epoch + 1);
        if self.remote.exists(EPOCHS, &next).await? {
            self.lost.notify_one();
            return Err(taken_over());
        }
        Ok(())
    }

    pub async fn lost(&self) {
        self.lost.notified().await;
    }

    /// Deletes files of the log. Only after a check that came after the tables had their records.
    /// Those that fail stay in the list.
    pub async fn delete(&self, names: &mut Vec<String>) -> Result<()> {
        let all = stream::iter(std::mem::take(names));
        let results = all.map(async |name| (self.remote.delete(LOG, &name).await, name));
        let mut results = std::pin::pin!(results.buffer_unordered(PARALLEL));
        let mut result = Ok(());
        while let Some((deleted, name)) = results.next().await {
            if deleted.is_err() {
                names.push(name);
                result = deleted;
            }
        }
        result
    }

    /// The next version of a table after one that was found on S3. It is higher than those of all
    /// servers before this one, and lower than those of all servers after it.
    pub fn version_after(&self, found: u64) -> Result<u64> {
        if found >> 32 > self.epoch {
            self.lost.notify_one();
            return Err(taken_over());
        }
        Ok(found.max(self.epoch << 32) + 1)
    }

    pub fn is_own_version(&self, version: u64) -> bool {
        version >> 32 == self.epoch
    }
}

/// Shows that S3 has a write, and that every later server will find it. Only this file can make it.
#[derive(Clone, Copy, Debug)]
pub struct Saved(());

struct LogFile {
    number: u64,
    name: String,
    size: u64,
}

pub struct RemoteLog {
    claim: Claim,
    files: Vec<LogFile>,
    /// The number of the last file that is known to be there.
    last: u64,
    next: u64,
    runtime: Handle,
}

impl RemoteLog {
    pub async fn open(claim: Claim) -> Result<Self> {
        let mut files = vec![];
        for (name, size) in claim.remote.files(LOG).await? {
            let number = name.split('-').next().and_then(|n| n.parse().ok());
            let number = number.ok_or(Error::io(format!("{LOG}/{name} is not part of the log")))?;
            files.push(LogFile { number, name, size });
        }
        files.sort_by(|a, b| (a.number, &a.name).cmp(&(b.number, &b.name)));
        let last = files.last().map_or(0, |file| file.number);
        Ok(Self {
            claim,
            files,
            last,
            next: last + 1,
            runtime: Handle::current(),
        })
    }

    /// The number and records of each file. One that the server before has just deleted has none,
    /// since its records are in the tables.
    pub fn read(&self) -> impl Stream<Item = Result<(u64, Vec<Vec<u8>>)>> {
        let read = move |(number, name): (u64, String)| async move {
            let Some(bytes) = self.claim.remote.find(LOG, &name).await? else {
                return Ok((number, vec![]));
            };
            let records = read_records(&bytes);
            let sizes = records.iter().map(|record| record.len() + HEADER);
            if sizes.sum::<usize>() != bytes.len() {
                return Err(Error::io(format!("{LOG}/{name} is damaged")));
            }
            Ok((number, records))
        };
        let files = self.files.iter().map(|f| (f.number, f.name.clone()));
        stream::iter(files.collect::<Vec<_>>())
            .map(read)
            .buffered(PARALLEL)
    }

    pub async fn check(&self) -> Result<()> {
        self.claim.check().await
    }

    pub fn start_after(&mut self, number: u64) {
        self.last = self.last.max(number);
        self.next = self.next.max(self.last + 1);
    }

    /// Not for a thread of the runtime, since it waits.
    pub fn commit(&mut self, records: &[&[u8]]) -> std::result::Result<Saved, String> {
        let bytes = write_records(records).ok_or("A record is empty or too large")?;
        // a failed write can still arrive later, so that its name must not be used again
        let number = self.next;
        self.next += 1;
        let name = format!("{number:020}-{:010}", self.claim.epoch);
        self.files.push(LogFile {
            number,
            name: name.clone(),
            size: bytes.len() as u64,
        });
        let claim = &self.claim;
        let save = async {
            claim.remote.put(LOG, &name, bytes).await?;
            claim.check().await
        };
        let result = self
            .runtime
            .block_on(async { timeout(MAX_WAIT, save).await });
        result
            .map_err(|_| "S3 takes too long".to_string())?
            .map_err(|error| error.to_string())?;
        self.last = number;
        Ok(Saved(()))
    }

    /// The number of the last file. One that failed does not count, since the next server may use
    /// its number.
    pub fn rotate(&self) -> u64 {
        self.last
    }

    pub fn size(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }

    /// Forgets the files up to this number, and returns their names for [`Claim::delete`].
    pub fn take_through(&mut self, number: u64) -> Vec<String> {
        let (old, new) = std::mem::take(&mut self.files)
            .into_iter()
            .partition(|file| file.number <= number);
        self.files = new;
        old.into_iter().map(|file: LogFile| file.name).collect()
    }
}
