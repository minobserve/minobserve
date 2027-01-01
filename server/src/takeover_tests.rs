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

//! Servers with their log on S3, which take over from each other while the old ones still run.

use std::{
    collections::BTreeSet,
    fmt,
    sync::atomic::{AtomicBool, AtomicI64},
};

use futures::{StreamExt, stream::BoxStream};
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result as S3Result, memory::InMemory,
    path::Path as Key,
};
use serde_json::json;
use tempfile::TempDir;

use super::{tests::*, *};

const URI: &str = "s3://bucket/fleet";
/// How many writes have to be confirmed for a run to count.
const ENOUGH: usize = 50;

struct Random(Mutex<u64>);

impl Random {
    fn below(&self, end: u64) -> u64 {
        let mut state = self.0.lock().unwrap();
        // splitmix64
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % end
    }

    async fn pause(&self, max_ms: u64) {
        tokio::time::sleep(Duration::from_millis(self.below(max_ms))).await;
    }
}

/// The way of one server to S3. Requests take long, fail, work without a reply, or arrive late.
struct BadLink {
    bucket: Arc<InMemory>,
    random: Arc<Random>,
    is_bad: Arc<AtomicBool>,
}

impl fmt::Debug for BadLink {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("BadLink")
    }
}

impl fmt::Display for BadLink {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("BadLink")
    }
}

fn no_reply() -> object_store::Error {
    object_store::Error::Generic {
        store: "test",
        source: "no reply".into(),
    }
}

impl BadLink {
    async fn delay(&self) -> S3Result<()> {
        if !self.is_bad.load(Ordering::Relaxed) {
            return Ok(());
        }
        // now and then as if the whole server had stopped for a while
        let max = if self.random.below(40) == 0 { 150 } else { 3 };
        self.random.pause(max).await;
        match self.random.below(30) {
            0 => Err(no_reply()),
            _ => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl ObjectStore for BadLink {
    async fn put_opts(
        &self,
        key: &Key,
        payload: PutPayload,
        options: PutOptions,
    ) -> S3Result<PutResult> {
        self.delay().await?;
        let is_bad = self.is_bad.load(Ordering::Relaxed);
        match self.random.below(25) {
            0 if is_bad => {
                self.bucket.put_opts(key, payload, options).await?;
                Err(no_reply())
            }
            1 if is_bad => {
                let (bucket, random) = (self.bucket.clone(), self.random.clone());
                let key = key.clone();
                tokio::spawn(async move {
                    random.pause(200).await;
                    let _ = bucket.put_opts(&key, payload, options).await;
                });
                Err(no_reply())
            }
            _ => self.bucket.put_opts(key, payload, options).await,
        }
    }

    async fn put_multipart_opts(
        &self,
        key: &Key,
        options: PutMultipartOptions,
    ) -> S3Result<Box<dyn MultipartUpload>> {
        self.bucket.put_multipart_opts(key, options).await
    }

    async fn get_opts(&self, key: &Key, options: GetOptions) -> S3Result<GetResult> {
        self.delay().await?;
        self.bucket.get_opts(key, options).await
    }

    fn delete_stream(
        &self,
        keys: BoxStream<'static, S3Result<Key>>,
    ) -> BoxStream<'static, S3Result<Key>> {
        self.bucket.delete_stream(keys)
    }

    fn list(&self, prefix: Option<&Key>) -> BoxStream<'static, S3Result<ObjectMeta>> {
        self.bucket.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Key>) -> S3Result<ListResult> {
        self.delay().await?;
        self.bucket.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Key, to: &Key, options: CopyOptions) -> S3Result<()> {
        self.bucket.copy_opts(from, to, options).await
    }
}

struct Server {
    engine: Arc<Engine>,
    is_bad: Arc<AtomicBool>,
    _dir: TempDir,
}

fn config_with(dir: &Path, link: BadLink) -> Config {
    Config {
        remote: Some(Remote::new(Arc::new(link), URI).unwrap()),
        log_on_s3: true,
        ..Config::for_test(dir)
    }
}

/// Starts a server on an empty disk, as often as it takes.
async fn start(bucket: &Arc<InMemory>, random: &Arc<Random>, is_bad: bool) -> Server {
    for attempt in 0.. {
        let dir = tempfile::tempdir().unwrap();
        // a long log would never be read without an error, since nothing here tries again
        let flag = Arc::new(AtomicBool::new(is_bad && attempt < 3));
        let link = BadLink {
            bucket: bucket.clone(),
            random: random.clone(),
            is_bad: flag.clone(),
        };
        match Engine::open(config_with(dir.path(), link)).await {
            Ok(engine) => {
                flag.store(is_bad, Ordering::Relaxed);
                return Server {
                    engine,
                    is_bad: flag,
                    _dir: dir,
                };
            }
            Err(error) => assert!(is_bad && error.to_string().contains("no reply"), "{error}"),
        }
    }
    unreachable!()
}

async fn found(server: &Server) -> BTreeSet<i64> {
    let was_bad = server.is_bad.swap(false, Ordering::Relaxed);
    let numbers = match server.engine.log_stream("o", "s") {
        Some(_) => numbers(&search(&server.engine, "").await),
        None => vec![],
    };
    server.is_bad.store(was_bad, Ordering::Relaxed);
    numbers.into_iter().collect()
}

#[derive(Default)]
struct Shared {
    next: AtomicI64,
    saved: Mutex<BTreeSet<i64>>,
}

/// Writes, flushes, merges and uploads, and does not care whether others have taken over.
async fn work(server: Arc<Server>, random: Arc<Random>, shared: Arc<Shared>) {
    let engine = &server.engine;
    let mut frozen = None;
    loop {
        let n = shared.next.fetch_add(1, Ordering::Relaxed);
        let (chunk, _) = record::parse(log(n).to_string().as_bytes(), now(), None).unwrap();
        let stream = "s".to_string();
        let data = Data::Logs { stream, chunk };
        if engine.write("o".into(), data).await.is_ok() {
            shared.saved.lock().unwrap().insert(n);
        }
        if random.below(4) == 0 {
            let _ = engine.flush(&mut frozen).await;
            let _ = engine.tidy().await;
            let _ = engine
                .save_once(engine.config.remote.as_ref().unwrap())
                .await;
        }
    }
}

async fn take_over_again_and_again(seed: u64) -> (usize, usize) {
    let bucket = Arc::new(InMemory::new());
    let random = Arc::new(Random(Mutex::new(seed)));
    let shared = Arc::new(Shared::default());
    let mut running = vec![];
    // a busy machine needs more rounds until enough was saved to lose
    for round in 0..200 {
        let saved = shared.saved.lock().unwrap().clone();
        if round >= 25 && saved.len() > ENOUGH {
            break;
        }
        let server = Arc::new(start(&bucket, &random, true).await);
        let found = found(&server).await;
        let lost: Vec<_> = saved.difference(&found).collect();
        assert!(lost.is_empty(), "seed {seed}, round {round}: {lost:?} lost");
        let task = work(server, random.clone(), shared.clone());
        running.push(tokio::spawn(task));
        // some last only for a moment, and some old ones go on for several rounds
        let max = [20, 100, 300][random.below(3) as usize];
        random.pause(max).await;
        while running.len() > random.below(4) as usize {
            let index = random.below(running.len() as u64) as usize;
            running.swap_remove(index).abort();
        }
    }
    for task in running {
        task.abort();
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let saved = shared.saved.lock().unwrap().clone();
    let server = start(&bucket, &random, false).await;
    let found = found(&server).await;
    let lost: Vec<_> = saved.difference(&found).collect();
    assert!(lost.is_empty(), "seed {seed}: {lost:?} lost at the end");
    assert!(saved.len() > ENOUGH, "seed {seed}: only {}", saved.len());
    (saved.len(), found.len())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_lost_while_servers_overlap() {
    let seeds = std::env::var("SEEDS").ok().and_then(|n| n.parse().ok());
    let first = std::env::var("SEED").ok().and_then(|n| n.parse().ok());
    let first = first.unwrap_or(1);
    let runs = (first..first + seeds.unwrap_or(6)).map(take_over_again_and_again);
    let mut runs = futures::stream::iter(runs).buffer_unordered(6);
    while let Some((saved, found)) = runs.next().await {
        println!("{saved} saved, {found} found");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_disk_has_everything_and_the_log_shrinks() {
    let bucket = Arc::new(InMemory::new());
    let random = Arc::new(Random(Mutex::new(1)));
    let old = start(&bucket, &random, false).await;
    let remote = old.engine.config.remote.clone().unwrap();
    for n in 0..20 {
        write(&old.engine, json!([log(n)])).await;
        write_metric(&old.engine, n..n + 1).await;
    }
    assert_eq!(remote.names("wal").await.unwrap().len(), 40);
    let new = start(&bucket, &random, false).await;
    assert!(found(&new).await.into_iter().eq(0..20));
    assert_eq!(samples(&new.engine).await, 20.0);

    // the old server neither confirms nor deletes anything any more
    let (chunk, _) = record::parse(b"{}", now(), None).unwrap();
    let stream = "s".to_string();
    let refused = old
        .engine
        .write("o".into(), Data::Logs { stream, chunk })
        .await;
    assert!(refused.err().unwrap().contains("taken over"));
    old.engine.lost().await;
    old.engine.flush(&mut None).await.unwrap();
    assert!(old.engine.save_once(&remote).await.is_err());

    new.engine.flush(&mut None).await.unwrap();
    assert!(!remote.names("wal").await.unwrap().is_empty());
    new.engine.save_once(&remote).await.unwrap();
    // one is that of the old server
    assert!(remote.names("wal").await.unwrap().len() <= 1);
    write(&new.engine, json!([log(20)])).await;
    let newest = start(&bucket, &random, false).await;
    assert!(found(&newest).await.is_superset(&(0..21).collect()));
    assert_eq!(samples(&newest.engine).await, 20.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_list_of_an_old_server_changes_nothing() {
    let bucket = Arc::new(InMemory::new());
    let random = Arc::new(Random(Mutex::new(1)));
    let old = start(&bucket, &random, false).await;
    let remote = old.engine.config.remote.clone().unwrap();
    write(&old.engine, json!([log(0)])).await;
    old.engine.flush(&mut None).await.unwrap();

    let new = start(&bucket, &random, false).await;
    for n in 1..3 {
        write(&new.engine, json!([log(n)])).await;
        new.engine.flush(&mut None).await.unwrap();
        new.engine.save_once(&remote).await.unwrap();
    }
    // as if the old server had made its last check before all this
    let table = &old.engine.log_stream("o", "s").unwrap().table;
    for _ in 0..3 {
        let to = table.files.remote.as_ref().unwrap();
        let result = table.upload(to, old.engine.claim.as_ref()).await;
        let _ = result.inspect_err(|e| assert!(e.to_string().contains("taken over")));
    }
    let newest = start(&bucket, &random, false).await;
    assert!(found(&newest).await.into_iter().eq(0..3));
}

#[tokio::test(flavor = "multi_thread")]
async fn does_not_mix_with_a_log_on_the_disk() {
    let bucket = Arc::new(InMemory::new());
    let random = Arc::new(Random(Mutex::new(1)));
    let link = || BadLink {
        bucket: bucket.clone(),
        random: random.clone(),
        is_bad: Arc::default(),
    };
    let dir = tempfile::tempdir().unwrap();
    let with_log = config_with(dir.path(), link());
    let without = Config {
        log_on_s3: false,
        ..with_log.clone()
    };
    let error = async |config: &Config| match Engine::open(config.clone()).await {
        Ok(_) => panic!("this must not start"),
        Err(error) => error.to_string(),
    };
    // this has records that are nowhere else
    let engine = Engine::open(without.clone()).await.unwrap();
    write(&engine, json!([log(0)])).await;
    stop(engine).await;
    assert!(error(&with_log).await.contains("needs an empty one"));

    let cache = tempfile::tempdir().unwrap();
    let with_log = config_with(cache.path(), link());
    for n in 0..2 {
        let engine = Engine::open(with_log.clone()).await.unwrap();
        write(&engine, json!([log(n)])).await;
        assert_eq!(search(&engine, "").await.len(), n as usize + 1);
        stop(engine).await;
    }
    let mut config = Config {
        log_on_s3: false,
        ..with_log
    };
    assert!(error(&config).await.contains("MINOBSERVE_S3_LOG"));
    let empty = tempfile::tempdir().unwrap();
    config.data_dir = empty.path().to_path_buf();
    assert!(error(&config).await.contains("MINOBSERVE_S3_LOG"));
}
