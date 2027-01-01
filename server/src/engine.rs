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

//! Takes writes, and moves them from the write-ahead log to segments. One thread writes the log
//! and one task changes the segments.

use std::{
    collections::BTreeMap,
    ffi::CString,
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use futures::TryStreamExt;
use lance_core::{Result, cache::LanceCache};
use minobserve_core::{
    disk::Location,
    journal::{Durable, Journal},
    private::create_private_dir,
};
use tokio::sync::{Notify, oneshot};

use crate::{
    budget::{Budget, Charges, STREAM},
    config::Config,
    files::Files,
    logs::Logs,
    metrics::{self, Metrics},
    record,
    remote::Remote,
    remote_log::{Claim, RemoteLog, Saved},
    table::{Segment, Table},
};

const MAX_BATCH: usize = 8 << 20;
/// Merging goes on until segments have this size in memory. Log records only pass through the
/// memory, while all samples have to fit into it.
const LOGS_SEGMENT: u64 = 64 << 20;
const METRICS_SEGMENT: u64 = 16 << 20;
const MIN_UPLOAD_RETRY: Duration = Duration::from_secs(5);
const MAX_UPLOAD_RETRY: Duration = Duration::from_secs(120);
const LOGS: u8 = 1;
const METRICS: u8 = 2;
/// A bit set on the kind of a record whose body is compressed.
const COMPRESSED: u8 = 128;
/// A bit set on the kind of a record with the name of its cluster.
const MARKED: u8 = 64;
/// What the names of streams and fields can take, of one cluster and of all.
const MAX_NAMES: (usize, usize) = (8 << 20, 64 << 20);
/// The same for the descriptions of metrics.
const MAX_TEXTS: (usize, usize) = (2 << 20, 16 << 20);

pub enum Data {
    Logs {
        stream: String,
        chunk: record::Chunk,
    },
    /// Also as the client sent it, since that is small and the log needs no other format.
    Metrics {
        chunk: metrics::Chunk,
        body: Vec<u8>,
    },
}

impl Data {
    /// How large the records are, before compression.
    pub fn size(&self) -> usize {
        match self {
            Self::Logs { chunk, .. } => chunk.bytes,
            Self::Metrics { chunk, .. } => chunk.bytes,
        }
    }
}

/// Why a write is not safe. It can be sent again.
#[derive(Debug)]
pub enum Unwritten {
    /// It needs a new stream, and there is no room for one.
    Full(String),
    Failed(String),
}

impl From<String> for Unwritten {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Who wants to write into a stream that may be new.
#[derive(Clone, Copy)]
struct Writer<'a> {
    /// Empty for the main login.
    cluster: &'a str,
    /// Whether the records are in the log already, and so cannot be refused any more.
    is_logged: bool,
}

/// Shows that a write is safe, and where.
#[derive(Clone, Copy)]
#[allow(
    dead_code,
    reason = "only a write to one of the logs can create what is in it"
)]
pub enum Kept {
    OnDisk(Durable),
    OnS3(Saved),
}

/// The write-ahead log.
enum Log {
    OnDisk(Journal),
    OnS3(RemoteLog),
}

impl Log {
    fn commit(&mut self, records: &[&[u8]]) -> std::result::Result<Kept, String> {
        match self {
            Self::OnDisk(log) => log
                .commit(records)
                .map(Kept::OnDisk)
                .map_err(|e| e.to_string()),
            Self::OnS3(log) => log.commit(records).map(Kept::OnS3),
        }
    }

    fn rotate(&mut self) -> u64 {
        match self {
            Self::OnDisk(log) => log.rotate(),
            Self::OnS3(log) => log.rotate(),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::OnDisk(log) => log.size(),
            Self::OnS3(log) => log.size(),
        }
    }

    /// Deletes files on the disk, and returns the names of those that are to be deleted on S3.
    fn delete_through(&mut self, number: u64) -> std::result::Result<Vec<String>, String> {
        match self {
            Self::OnDisk(log) => {
                let result = log.delete_through(number);
                result.map(|()| vec![]).map_err(|e| e.to_string())
            }
            Self::OnS3(log) => Ok(log.take_through(number)),
        }
    }
}

struct Write {
    cluster: String,
    org: String,
    data: Data,
    record: Vec<u8>,
    reply: oneshot::Sender<std::result::Result<Kept, String>>,
    _waiting: Waiting,
}

/// Counts the memory of a write that waits for the log, also if its client does not wait.
struct Waiting(Arc<AtomicUsize>, usize);

impl Waiting {
    fn new(memory: &Arc<AtomicUsize>, size: usize) -> Self {
        memory.fetch_add(size, Ordering::Relaxed);
        Self(memory.clone(), size)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::Relaxed);
    }
}

enum Message {
    Write(Box<Write>),
    /// Asks for the number of the last file of the log that goes with the frozen records.
    Freeze(oneshot::Sender<u64>),
    /// Forgets those of the streams that still have no records.
    Remove(Vec<Store>, oneshot::Sender<()>),
    /// Deletes the files of the log up to this number, and returns the names of those on S3.
    Delete(
        u64,
        oneshot::Sender<std::result::Result<Vec<String>, String>>,
    ),
}

#[derive(Clone)]
enum Store {
    Logs(Arc<Logs>),
    Metrics(Arc<Metrics>),
}

impl Store {
    fn table(&self) -> &Table {
        match self {
            Self::Logs(logs) => &logs.table,
            Self::Metrics(metrics) => &metrics.table,
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Logs(logs) => format!("the log stream {}/{}", logs.org, logs.name),
            Self::Metrics(metrics) => format!("the metrics of {}", metrics.org),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Logs(logs) => logs.is_empty(),
            Self::Metrics(metrics) => metrics.is_empty(),
        }
    }

    fn freeze(&self, through: u64) {
        match self {
            Self::Logs(logs) => logs.freeze(through),
            Self::Metrics(metrics) => metrics.freeze(through),
        }
    }

    async fn flush(&self) -> Result<usize> {
        match self {
            Self::Logs(logs) => logs.flush().await,
            Self::Metrics(metrics) => metrics.flush().await,
        }
    }

    async fn compact(&self) -> Result<bool> {
        match self {
            Self::Logs(logs) => logs.compact(LOGS_SEGMENT).await,
            Self::Metrics(metrics) => metrics.compact(METRICS_SEGMENT).await,
        }
    }
}

type LogsMap = BTreeMap<(String, String), Arc<Logs>>;

pub struct Engine {
    config: Config,
    max_disk: u64,
    cache: Arc<LanceCache>,
    logs: RwLock<LogsMap>,
    metrics: RwLock<BTreeMap<String, Arc<Metrics>>>,
    names: Arc<Budget>,
    texts: Arc<Budget>,
    /// Held while a stream comes or goes.
    opening: tokio::sync::Mutex<()>,
    sender: mpsc::Sender<Message>,
    /// The bytes of the records that are in no segment yet, with those that wait for the log.
    memory: Arc<AtomicUsize>,
    wal_bytes: AtomicU64,
    /// Why the last write failed, if it did.
    write_error: Mutex<Option<String>>,
    wake: Notify,
    upload_wake: Notify,
    /// What marks an address on S3 as belonging to this server.
    owner_id: String,
    /// Only with the log on S3.
    claim: Option<Claim>,
    /// The part of the log on S3 whose records are in the local tables.
    flushed: AtomicU64,
    /// Files of the log that S3 no longer needs.
    unused: Mutex<Vec<String>>,
    _lock: File,
}

/// Takes the room that a new stream needs, if the writer may have it.
fn has_room(charges: &mut Charges, writer: Option<Writer>) -> bool {
    match writer {
        None => false,
        Some(writer) if writer.is_logged => {
            charges.add(writer.cluster, STREAM);
            true
        }
        Some(writer) => charges.take(writer.cluster, STREAM),
    }
}

/// A directory name for any text.
pub fn clean_name(name: &str) -> String {
    let clean = name.chars().take(100).map(|c| match c {
        c if c.is_ascii_alphanumeric() || c == '-' => c.to_ascii_lowercase(),
        _ => '_',
    });
    let clean: String = clean.collect();
    if clean.is_empty() {
        "default".to_string()
    } else {
        clean
    }
}

pub fn now() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| now.as_micros() as i64)
}

fn free_space(path: &Path) -> io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the struct has only numbers, and the path ends with a zero byte
    let stats = unsafe {
        let mut stats: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut stats) != 0 {
            return Err(io::Error::last_os_error());
        }
        stats
    };
    Ok(stats.f_bavail * stats.f_frsize)
}

fn dir_size(dir: &Path) -> io::Result<u64> {
    let mut size = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        size += match metadata.is_dir() {
            true => dir_size(&entry.path())?,
            false => metadata.len(),
        };
    }
    Ok(size)
}

/// Most of the space that is free or already used by this server. The largest value so far is
/// kept in a file: if the disk is full for a while, a restart must not delete records.
fn default_max_disk(dir: &Path, free: u64) -> io::Result<u64> {
    let path = dir.join("max_disk");
    let known = fs::read_to_string(&path).ok();
    let known = known
        .and_then(|known| known.trim().parse().ok())
        .unwrap_or(0);
    let max = (free + dir_size(dir)?) / 5 * 4;
    if max <= known {
        return Ok(known);
    }
    if let Err(error) = fs::write(&path, max.to_string()) {
        eprintln!("The disk limit cannot be saved: {error}");
    }
    Ok(max)
}

fn subdirs(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        entries => entries?,
    };
    entries
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect()
}

impl Write {
    fn encode(cluster: &str, org: &str, data: &Data) -> io::Result<Vec<u8>> {
        let (mut kind, stream, mut body) = match data {
            Data::Logs { stream, chunk } => (LOGS, stream.as_str(), chunk.encode()),
            Data::Metrics { body, .. } => (METRICS, "", body.clone()),
        };
        if kind == LOGS && body.len() > 500 {
            body = zstd::encode_all(&*body, 1)?;
            kind |= COMPRESSED;
        }
        let (mut mark, mut names) = (vec![], [kind, org.len() as u8, stream.len() as u8]);
        if !cluster.is_empty() {
            names[0] |= MARKED;
            mark.push(cluster.len() as u8);
            mark.extend_from_slice(cluster.as_bytes());
        }
        Ok([&names, org.as_bytes(), stream.as_bytes(), &mark, &body].concat())
    }

    /// The cluster, the organization, and the records.
    fn decode(record: &[u8]) -> Option<(String, String, Data)> {
        let ([kind, org, stream], rest) = record.split_first_chunk()?;
        let (org, rest) = rest.split_at_checked(*org as usize)?;
        let (stream, rest) = rest.split_at_checked(*stream as usize)?;
        let (cluster, body) = match kind & MARKED {
            // of the main login, or of an older version
            0 => (&[][..], rest),
            _ => {
                let (length, rest) = rest.split_first()?;
                rest.split_at_checked(*length as usize)?
            }
        };
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).ok();
        let body = match kind & COMPRESSED {
            0 => body.to_vec(),
            _ => zstd::decode_all(body).ok()?,
        };
        let data = match kind & !(COMPRESSED | MARKED) {
            LOGS => Data::Logs {
                stream: text(stream)?,
                chunk: record::Chunk::decode(&body)?,
            },
            METRICS => Data::Metrics {
                chunk: metrics::parse_saved(&body).ok()?,
                body: vec![],
            },
            _ => return None,
        };
        Some((text(cluster)?, text(org)?, data))
    }
}

impl Engine {
    pub async fn open(config: Config) -> Result<Arc<Self>> {
        let dir = &config.data_dir;
        create_private_dir(dir)?;
        let lock = File::create(dir.join("lock"))?;
        lock.try_lock()
            .map_err(|e| io::Error::other(format!("Another server uses this directory: {e}")))?;
        let max_disk = match config.max_disk {
            Some(max) => max,
            None => default_max_disk(dir, free_space(dir)?)?,
        };

        if Remote::is_cache(dir) && !config.log_on_s3 {
            let message =
                "The records are on S3 with their log, so MINOBSERVE_S3_LOG has to be set";
            return Err(io::Error::other(message).into());
        }
        let (mut owner_id, mut claim) = (String::new(), None);
        match &config.remote {
            Some(remote) if config.log_on_s3 => claim = Some(remote.claim_with_log(dir).await?),
            Some(remote) => owner_id = remote.claim(dir).await?,
            None => {}
        }

        let (sender, receiver) = mpsc::channel();
        let mut engine = Self {
            cache: Arc::new(LanceCache::with_capacity(config.memory_limit)),
            max_disk,
            logs: RwLock::default(),
            metrics: RwLock::default(),
            names: Budget::new(MAX_NAMES.0, MAX_NAMES.1),
            texts: Budget::new(MAX_TEXTS.0, MAX_TEXTS.1),
            opening: tokio::sync::Mutex::default(),
            sender,
            memory: Arc::default(),
            wal_bytes: AtomicU64::new(0),
            write_error: Mutex::default(),
            wake: Notify::new(),
            upload_wake: Notify::new(),
            owner_id,
            claim,
            flushed: AtomicU64::new(0),
            unused: Mutex::default(),
            _lock: lock,
            config,
        };
        engine.open_tables().await?;
        let log = engine.replay().await?;
        let engine = Arc::new(engine);
        let writer = engine.clone();
        thread::Builder::new()
            .name("log".to_string())
            .spawn(move || writer.write_log(log, &receiver))?;
        Ok(engine)
    }

    async fn files(&self, path: &[&str]) -> Result<Files> {
        let dir = path
            .iter()
            .fold(self.config.data_dir.clone(), |dir, name| dir.join(name));
        let remote = self.config.remote.clone();
        let remote = remote.map(|r| path.iter().fold(r, |remote, name| remote.join(name)));
        Files::new(dir, remote, self.cache.clone()).await
    }

    /// Returns nothing if the stream is new and has no room. Without a writer, none is made.
    async fn open_logs(
        &self,
        org: &str,
        stream: &str,
        writer: Option<Writer<'_>>,
    ) -> Result<Option<Arc<Logs>>> {
        let key = (org.to_string(), stream.to_string());
        let find = || self.logs.read().unwrap().get(&key).cloned();
        if let Some(logs) = find() {
            return Ok(Some(logs));
        }
        let _opening = self.opening.lock().await;
        if let Some(logs) = find() {
            return Ok(Some(logs));
        }
        let files = self.files(&["logs", org, stream]).await?;
        let logs = Arc::new(Logs::open(org, stream, files, &self.names).await?);
        if logs.table.is_new() && !logs.with_charges(|charges| has_room(charges, writer)) {
            return Ok(None);
        }
        self.logs.write().unwrap().insert(key, logs.clone());
        Ok(Some(logs))
    }

    async fn open_metrics(
        &self,
        org: &str,
        writer: Option<Writer<'_>>,
    ) -> Result<Option<Arc<Metrics>>> {
        let find = || self.metrics.read().unwrap().get(org).cloned();
        if let Some(metrics) = find() {
            return Ok(Some(metrics));
        }
        let _opening = self.opening.lock().await;
        if let Some(metrics) = find() {
            return Ok(Some(metrics));
        }
        let files = self.files(&["metrics", org]).await?;
        let metrics = Metrics::open(org, files, &self.names, &self.texts).await?;
        let metrics = Arc::new(metrics);
        if metrics.table.is_new() && !metrics.with_charges(|charges| has_room(charges, writer)) {
            return Ok(None);
        }
        let mut all = self.metrics.write().unwrap();
        all.insert(org.to_string(), metrics.clone());
        Ok(Some(metrics))
    }

    async fn open_tables(&self) -> Result<()> {
        let dir = self.config.data_dir.join("logs");
        for org in subdirs(&dir)? {
            for stream in subdirs(&dir.join(&org))? {
                self.open_logs(&org, &stream, None).await?;
            }
        }
        for org in subdirs(&self.config.data_dir.join("metrics"))? {
            self.open_metrics(&org, None).await?;
        }
        Ok(())
    }

    async fn open_store(
        &self,
        writer: Writer<'_>,
        org: &str,
        data: &Data,
    ) -> Result<Option<Store>> {
        Ok(match data {
            Data::Logs { stream, .. } => {
                let logs = self.open_logs(org, stream, Some(writer)).await?;
                logs.map(Store::Logs)
            }
            Data::Metrics { .. } => {
                let metrics = self.open_metrics(org, Some(writer)).await?;
                metrics.map(Store::Metrics)
            }
        })
    }

    fn find_store(&self, org: &str, data: &Data) -> Option<Store> {
        match data {
            Data::Logs { stream, .. } => {
                let logs = self.logs.read().unwrap();
                let logs = logs.get(&(org.to_string(), stream.clone())).cloned();
                logs.map(Store::Logs)
            }
            Data::Metrics { .. } => {
                let metrics = self.metrics.read().unwrap();
                metrics.get(org).cloned().map(Store::Metrics)
            }
        }
    }

    fn apply(store: &Store, cluster: &str, data: Data) -> usize {
        match (store, data) {
            (Store::Logs(logs), Data::Logs { chunk, .. }) => {
                let bytes = chunk.bytes;
                logs.apply(cluster, chunk);
                bytes
            }
            (Store::Metrics(metrics), Data::Metrics { chunk, .. }) => metrics.apply(cluster, chunk),
            _ => unreachable!("the store was opened for this data"),
        }
    }

    /// Brings back what was only in the log when the server stopped.
    async fn replay(&mut self) -> Result<Log> {
        let log = match self.claim.clone() {
            Some(claim) => Log::OnS3(self.replay_s3(RemoteLog::open(claim).await?).await?),
            None => Log::OnDisk(self.replay_disk().await?),
        };
        *self.wal_bytes.get_mut() = log.size();
        Ok(log)
    }

    async fn replay_records(&mut self, number: u64, records: Vec<Vec<u8>>) -> Result<()> {
        for record in records {
            let Some((cluster, org, data)) = Write::decode(&record) else {
                return Err(io::Error::other("A record of the log is not readable").into());
            };
            let writer = Writer {
                cluster: &cluster,
                is_logged: true,
            };
            let store = self.open_store(writer, &org, &data).await?;
            let store = store.expect("always has room for what is in the log");
            if number > store.table().flushed() {
                let bytes = Self::apply(&store, &cluster, data);
                self.memory.fetch_add(bytes, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    async fn replay_s3(&mut self, mut log: RemoteLog) -> Result<RemoteLog> {
        {
            let mut files = std::pin::pin!(log.read());
            while let Some((number, records)) = files.try_next().await? {
                self.replay_records(number, records).await?;
            }
        }
        for store in self.stores() {
            log.start_after(store.table().flushed());
        }
        // a server that came during the start does not know what this one has read
        log.check().await?;
        Ok(log)
    }

    async fn replay_disk(&mut self) -> Result<Journal> {
        let dir = self.config.data_dir.join("wal");
        let mut journal = Journal::open(Location::from(dir)).map_err(io::Error::from)?;
        for file in journal.list() {
            let records = journal.read(file.number).map_err(io::Error::from)?;
            self.replay_records(file.number, records).await?;
        }
        // the log may be empty, but its numbers must never start again
        for store in self.stores() {
            journal.start_after(store.table().flushed());
        }
        Ok(journal)
    }

    fn stores(&self) -> Vec<Store> {
        let logs = self.logs.read().unwrap();
        let metrics = self.metrics.read().unwrap();
        let logs = logs.values().cloned().map(Store::Logs);
        logs.chain(metrics.values().cloned().map(Store::Metrics))
            .collect()
    }

    /// Returns once the data is durable. After an error the client has to send it again. The main
    /// login has no cluster.
    pub async fn write(
        &self,
        cluster: &str,
        org: String,
        data: Data,
    ) -> std::result::Result<Kept, Unwritten> {
        let result = self.try_write(cluster.to_string(), org, data).await;
        // a cluster with too many streams does not concern the others
        if !matches!(result, Err(Unwritten::Full(_))) {
            *self.write_error.lock().unwrap() = match &result {
                Err(Unwritten::Failed(message)) => Some(message.clone()),
                _ => None,
            };
        }
        result
    }

    /// Why the last write failed, if it did.
    pub fn write_error(&self) -> Option<String> {
        self.write_error.lock().unwrap().clone()
    }

    async fn try_write(
        &self,
        cluster: String,
        org: String,
        data: Data,
    ) -> std::result::Result<Kept, Unwritten> {
        if self.memory.load(Ordering::Relaxed) > 2 * self.config.memory_limit {
            self.wake.notify_one();
            let message = "The records so far cannot be saved to the disk fast enough";
            return Err(message.to_string().into());
        }
        // opened here since the thread of the log cannot wait for the disk
        let writer = Writer {
            cluster: &cluster,
            is_logged: false,
        };
        let opened = self.open_store(writer, &org, &data).await;
        let opened = opened.map_err(|e| format!("The stream cannot be opened: {e}"))?;
        if opened.is_none() {
            let message = "There are too many streams or fields for another stream";
            return Err(Unwritten::Full(message.to_string()));
        }
        // a large one would keep other requests waiting
        let encoding = tokio::task::spawn_blocking(move || {
            Write::encode(&cluster, &org, &data).map(|record| (cluster, org, data, record))
        });
        let encoded = encoding.await.map_err(|e| e.to_string())?;
        let (cluster, org, data, record) = encoded.map_err(|e| e.to_string())?;
        let size = record.len();
        let (reply, result) = oneshot::channel();
        let write = Write {
            cluster,
            org,
            data,
            record,
            reply,
            _waiting: Waiting::new(&self.memory, size),
        };
        let sent = self.sender.send(Message::Write(Box::new(write)));
        let result = match sent {
            Ok(()) => result.await.ok(),
            Err(_) => None,
        };
        let result = result.unwrap_or(Err("The server stops".to_string()));
        result.map_err(Unwritten::Failed)
    }

    fn write_log(&self, mut log: Log, receiver: &mpsc::Receiver<Message>) {
        while let Ok(mut message) = receiver.recv() {
            let deadline = Instant::now() + self.config.sync_delay;
            let (mut writes, mut size) = (vec![], 0);
            // what comes after a message that is not a write waits for the writes before it
            let other = loop {
                match message {
                    Message::Write(write) => {
                        size += write.record.len();
                        writes.push(*write);
                    }
                    other => break Some(other),
                }
                let wait = deadline.saturating_duration_since(Instant::now());
                match receiver.recv_timeout(wait) {
                    Ok(next) if size < MAX_BATCH => message = next,
                    Ok(next) => {
                        self.append(&mut log, std::mem::take(&mut writes));
                        (size, message) = (0, next);
                    }
                    Err(_) => break None,
                }
            };
            self.append(&mut log, writes);
            match other {
                Some(Message::Freeze(reply)) => {
                    let through = log.rotate();
                    for store in self.stores() {
                        store.freeze(through);
                    }
                    let _ = reply.send(through);
                }
                Some(Message::Remove(stores, reply)) => {
                    self.forget_empty(&stores);
                    let _ = reply.send(());
                }
                Some(Message::Delete(through, reply)) => {
                    let result = log.delete_through(through);
                    self.wal_bytes.store(log.size(), Ordering::Relaxed);
                    let _ = reply.send(result);
                }
                Some(Message::Write(_)) | None => {}
            }
        }
    }

    /// Forgets those of the streams that still have no records, and deletes their directories. No
    /// write is on its way meanwhile, since this is the thread of the log.
    fn forget_empty(&self, stores: &[Store]) {
        let _opening = self.opening.blocking_lock();
        for store in stores.iter().filter(|store| store.is_empty()) {
            let dir = &self.config.data_dir;
            let dir = match store {
                Store::Logs(logs) => {
                    let key = (logs.org.clone(), logs.name.clone());
                    self.logs.write().unwrap().remove(&key);
                    dir.join("logs").join(&logs.org).join(&logs.name)
                }
                Store::Metrics(metrics) => {
                    self.metrics.write().unwrap().remove(&metrics.org);
                    dir.join("metrics").join(&metrics.org)
                }
            };
            if let Err(error) = fs::remove_dir_all(&dir)
                && error.kind() != io::ErrorKind::NotFound
            {
                eprintln!("An empty stream cannot be deleted: {error}");
            }
            // that of an organization only if it was the last
            let _ = dir.parent().map(fs::remove_dir);
        }
    }

    /// Removes the streams without records, such as those whose records were too old.
    async fn remove_empty(&self) -> Result<()> {
        let mut empty = self.stores();
        empty.retain(Store::is_empty);
        if empty.is_empty() {
            return Ok(());
        }
        if self.config.remote.is_some() {
            self.check_owner().await?;
            let mut done = vec![];
            for store in empty {
                let table = store.table();
                let remote = table.files.remote.as_ref().expect("set for all tables");
                // otherwise S3 still has records of it
                if !table.is_upload_due().await {
                    table.delete_upload(remote).await?;
                    done.push(store);
                }
            }
            empty = done;
        }
        let (reply, result) = oneshot::channel();
        let _ = self.sender.send(Message::Remove(empty, reply));
        Ok(result.await.map_err(io::Error::other)?)
    }

    fn append(&self, log: &mut Log, writes: Vec<Write>) {
        // a stream without records can go between the start of a write and this
        let has_store = |write: &Write| self.find_store(&write.org, &write.data).is_some();
        let (writes, others): (Vec<Write>, Vec<Write>) = writes.into_iter().partition(has_store);
        for write in others {
            let message = "The stream was just removed, since it was empty";
            let _ = write.reply.send(Err(message.to_string()));
        }
        if writes.is_empty() {
            return;
        }
        let records: Vec<&[u8]> = writes.iter().map(|write| &*write.record).collect();
        let size: usize = records.iter().map(|record| record.len()).sum();
        let kept = match log.commit(&records) {
            Ok(kept) => kept,
            Err(error) => {
                eprintln!("The log cannot be written: {error}");
                for write in writes {
                    let message = format!("The log cannot be written: {error}");
                    let _ = write.reply.send(Err(message));
                }
                return;
            }
        };
        self.wal_bytes.fetch_add(size as u64, Ordering::Relaxed);
        for write in writes {
            let store = self.find_store(&write.org, &write.data);
            let store = store.expect("only this thread removes one");
            let bytes = Self::apply(&store, &write.cluster, write.data);
            self.memory.fetch_add(bytes, Ordering::Relaxed);
            let _ = write.reply.send(Ok(kept));
        }
        if self.is_full() {
            self.wake.notify_one();
        }
    }

    fn is_full(&self) -> bool {
        self.memory.load(Ordering::Relaxed) > self.config.memory_limit
            || self.wal_bytes.load(Ordering::Relaxed) > 4 * self.config.memory_limit as u64
    }

    /// Runs for as long as the server.
    pub async fn maintain(self: Arc<Self>) {
        let mut frozen = None;
        let mut last_flush = Instant::now();
        let mut retry = Duration::from_secs(1);
        loop {
            let due = self
                .config
                .flush_interval
                .saturating_sub(last_flush.elapsed());
            let wait = if frozen.is_some() { retry } else { due };
            if frozen.is_some() || !self.is_full() {
                let woken = self.wake.notified();
                // a full memory cannot make a failed flush work sooner
                match frozen.is_some() {
                    true => tokio::time::sleep(wait).await,
                    false => {
                        let _ = tokio::time::timeout(wait, woken).await;
                    }
                }
            }
            let is_due = last_flush.elapsed() >= self.config.flush_interval;
            if frozen.is_none() && !is_due && !self.is_full() {
                continue;
            }
            last_flush = Instant::now();
            if let Err(error) = self.flush(&mut frozen).await {
                eprintln!("Records cannot be saved, which will be tried again: {error}");
                retry = (retry * 2).min(Duration::from_secs(30));
                continue;
            }
            retry = Duration::from_secs(1);
            if let Err(error) = self.tidy().await {
                eprintln!("Old records cannot be tidied up: {error}");
            }
            match &self.claim {
                Some(_) => self.save().await,
                None => self.upload_wake.notify_one(),
            }
        }
    }

    /// Fails while another server has the address on S3.
    pub async fn lost(&self) {
        match &self.claim {
            Some(claim) => claim.lost().await,
            None => std::future::pending().await,
        }
    }

    /// Moves everything from the memory and the log to segments. After an error, `frozen` says
    /// what the next call has to finish first.
    pub async fn flush(&self, frozen: &mut Option<u64>) -> Result<()> {
        // descriptions of metrics are only in the log
        let has_log = self.wal_bytes.load(Ordering::Relaxed) > 0;
        if self.memory.load(Ordering::Relaxed) == 0 && !has_log {
            return Ok(());
        }
        self.enforce_limits(self.memory.load(Ordering::Relaxed) as u64 / 4)
            .await?;
        let through = match *frozen {
            Some(through) => through,
            None => {
                let (reply, result) = oneshot::channel();
                let _ = self.sender.send(Message::Freeze(reply));
                result.await.map_err(io::Error::other)?
            }
        };
        *frozen = Some(through);
        for store in self.stores() {
            let result = store.flush().await;
            let freed = result.inspect_err(|_| eprintln!("Saving {} failed", store.name()))?;
            self.memory.fetch_sub(freed, Ordering::Relaxed);
        }
        *frozen = None;
        self.flushed.store(through, Ordering::Relaxed);
        if self.claim.is_none() {
            self.delete_log(through).await?;
        }
        Ok(())
    }

    async fn delete_log(&self, through: u64) -> Result<Vec<String>> {
        let (reply, result) = oneshot::channel();
        let _ = self.sender.send(Message::Delete(through, reply));
        let result = result.await.map_err(io::Error::other)?;
        Ok(result.map_err(io::Error::other)?)
    }

    /// Brings the tables on S3 up to date. A log that is there too then needs less.
    async fn save_once(&self) -> Result<u64> {
        let sent = self.upload_all().await?;
        let Some(claim) = &self.claim else {
            self.remove_empty().await?;
            return Ok(sent);
        };
        // a server that came before the upload may need the log
        claim.check().await?;
        let more = self
            .delete_log(self.flushed.load(Ordering::Relaxed))
            .await?;
        let mut unused = std::mem::take(&mut *self.unused.lock().unwrap());
        unused.extend(more);
        let result = claim.delete(&mut unused).await;
        *self.unused.lock().unwrap() = unused;
        result?;
        self.remove_empty().await?;
        Ok(sent)
    }

    async fn tidy(&self) -> Result<()> {
        for store in self.stores() {
            while store.compact().await? {
                if self.is_full() {
                    return Ok(());
                }
            }
        }
        self.enforce_limits(0).await?;
        match self.config.remote {
            // once S3 has no records of them any more
            Some(_) => Ok(()),
            None => self.remove_empty().await,
        }
    }

    /// Keeps S3 up to date, for as long as the server runs.
    pub async fn upload(self: Arc<Self>) {
        if self.claim.is_some() || self.config.remote.is_none() {
            return std::future::pending().await;
        }
        loop {
            self.save().await;
            self.upload_wake.notified().await;
        }
    }

    /// Goes on until S3 has everything.
    async fn save(&self) {
        let mut retry = MIN_UPLOAD_RETRY;
        loop {
            match self.save_once().await {
                Ok(sent) => {
                    if sent > 0 {
                        println!("Uploaded {} KB", sent >> 10);
                    }
                    return;
                }
                Err(error) => {
                    eprintln!("Records cannot be uploaded, which will be tried again: {error}");
                    // many servers that lose their connection together must not return together
                    let random = f64::from(uuid::Uuid::new_v4().as_bytes()[0]) / 255.0;
                    tokio::time::sleep(retry.mul_f64(0.5 + random / 2.0)).await;
                    retry = (retry * 2).min(MAX_UPLOAD_RETRY);
                }
            }
        }
    }

    /// Fails if another server has taken over S3.
    async fn check_owner(&self) -> Result<()> {
        match (&self.claim, &self.config.remote) {
            (Some(claim), _) => claim.check().await,
            (None, Some(remote)) => remote.check_owner(&self.owner_id).await,
            (None, None) => Ok(()),
        }
    }

    async fn upload_all(&self) -> Result<u64> {
        let mut due = vec![];
        for store in self.stores() {
            if store.table().is_upload_due().await {
                due.push(store);
            }
        }
        if due.is_empty() {
            return Ok(0);
        }
        self.check_owner().await?;
        let mut sent = 0;
        for store in due {
            let table = store.table();
            let to = table.files.remote.as_ref().expect("set for all tables");
            sent += table.upload(to, self.claim.as_ref()).await?;
        }
        Ok(sent)
    }

    pub fn disk_usage(&self) -> (u64, u64) {
        let tables = self
            .stores()
            .iter()
            .map(|store| store.table().local_bytes())
            .sum::<u64>();
        (
            tables + self.wal_bytes.load(Ordering::Relaxed),
            self.max_disk,
        )
    }

    /// Deletes the oldest segments until `needed` more bytes fit, and those past the age limit.
    /// With S3, only copies of what is there make room, and it is an error if that is too little.
    async fn enforce_limits(&self, needed: u64) -> Result<()> {
        let mut excess = (self.disk_usage().0 + needed).saturating_sub(self.max_disk);
        let has_remote = self.config.remote.is_some();
        if has_remote {
            // others can fill the disk too
            excess = excess.max(needed.saturating_sub(free_space(&self.config.data_dir)?));
        }
        let max_age = self.config.max_age;
        let oldest = max_age.map_or(i64::MIN, |age| now() - age.as_micros() as i64);
        let mut segments: Vec<(usize, Arc<Segment>)> = vec![];
        let stores = self.stores();
        for (index, store) in stores.iter().enumerate() {
            let all = store.table().segments();
            segments.extend(all.iter().map(|segment| (index, segment.clone())));
        }
        segments.sort_by_key(|(_, segment)| segment.info.age_time());
        let mut remove: BTreeMap<usize, Vec<Arc<Segment>>> = BTreeMap::new();
        let (mut is_waiting, mut summaries) = (false, vec![]);
        for (index, segment) in segments {
            let is_old = segment.info.age_time() < oldest;
            if excess == 0 && !is_old {
                break;
            }
            let mut bytes = segment.local_bytes();
            if is_old || !has_remote {
                remove.entry(index).or_default().push(segment);
            } else if !segment.is_uploaded() {
                is_waiting = true;
                continue;
            } else {
                if segment.is_local() {
                    segment.evict();
                    bytes -= segment.local_bytes();
                } else {
                    bytes = 0;
                }
                summaries.push(segment);
            }
            excess = excess.saturating_sub(bytes);
        }
        for (index, segments) in remove {
            println!(
                "Deleting {} old segments of {}",
                segments.len(),
                stores[index].name()
            );
            stores[index].table().remove(segments).await?;
        }
        // the summaries are what is left of segments that are only on S3
        for segment in summaries {
            if excess == 0 {
                break;
            }
            excess = excess.saturating_sub(segment.local_bytes());
            segment.evict_summary();
        }
        if excess > 0 && is_waiting {
            self.upload_wake.notify_one();
            let message = "The disk limit is reached, and older records still have to go to S3";
            return Err(io::Error::other(message).into());
        }
        Ok(())
    }

    pub fn orgs(&self) -> Vec<String> {
        let mut orgs = vec!["default".to_string()];
        orgs.extend(self.logs.read().unwrap().keys().map(|(org, _)| org.clone()));
        orgs.extend(self.metrics.read().unwrap().keys().cloned());
        orgs.sort();
        orgs.dedup();
        orgs
    }

    pub fn logs(&self, org: &str) -> Vec<Arc<Logs>> {
        let org = clean_name(org);
        let logs = self.logs.read().unwrap();
        logs.values()
            .filter(|logs| logs.org == org)
            .cloned()
            .collect()
    }

    pub fn log_stream(&self, org: &str, stream: &str) -> Option<Arc<Logs>> {
        let logs = self.logs.read().unwrap();
        logs.get(&(clean_name(org), clean_name(stream))).cloned()
    }

    pub fn metrics(&self, org: &str) -> Option<Arc<Metrics>> {
        self.metrics.read().unwrap().get(&clean_name(org)).cloned()
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "limits_tests.rs"]
mod limits_tests;

#[cfg(test)]
#[path = "remote_tests.rs"]
mod remote_tests;

#[cfg(test)]
#[path = "takeover_tests.rs"]
mod takeover_tests;
