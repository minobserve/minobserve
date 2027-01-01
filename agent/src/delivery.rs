//! Brings batches to the server. What the server will never take is put aside, so that everything
//! after it can go on.

use std::{
    borrow::Cow,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    buffer::{Header, Kind},
    http::{Client, Failure},
};

/// How often a batch is split to find the records that the server refuses. This is enough for
/// two of them, and keeps a server that refuses all of them from getting many requests.
const MAX_SEARCHES: usize = 64;

/// A request that takes longer could fail if it was larger.
const QUICK: Duration = Duration::from_secs(20);

/// The name of a file that is not complete yet.
const NEW: &str = "new";

/// A directory with what the server has refused.
pub struct Refused {
    dir: PathBuf,
    max_size: u64,
    /// Makes the names in a directory last, which a test lets fail.
    sync_dir: fn(&Path) -> io::Result<()>,
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

impl Refused {
    pub fn new(dir: PathBuf, max_size: u64) -> Self {
        Self {
            dir,
            max_size,
            sync_dir,
        }
    }

    /// Those that are there, the oldest first.
    fn files(&self) -> io::Result<Vec<(SystemTime, u64, PathBuf)>> {
        let mut files = vec![];
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            files.push((metadata.modified()?, metadata.len(), entry.path()));
        }
        files.sort();
        Ok(files)
    }

    fn delete(&self, path: &PathBuf) -> io::Result<()> {
        eprintln!("{} is lost, to make room for newer ones", path.display());
        fs::remove_file(path)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let new = self.dir.join(NEW);
        let mut file = File::create(&new)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&new, self.dir.join(name))?;
        (self.sync_dir)(&self.dir)
    }

    /// Deletes what is left of a write that did not finish, which would take the place of others.
    fn clean(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(NEW)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Returns once the body is safe on the disk. The same body again changes nothing.
    fn keep(&self, kind: Kind, body: &[u8], reason: &str) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        // another try may have created it, and then failed
        self.dir.parent().map_or(Ok(()), self.sync_dir)?;
        let (bytes, end) = match kind {
            Kind::Logs => (zstd::decode_all(body)?, "json"),
            // can be sent again as it is
            Kind::Metrics => (body.to_vec(), "snappy"),
        };
        let name = format!("{:08x}-{}.{end}", crc32fast::hash(&bytes), bytes.len());
        let path = self.dir.join(&name);
        if path.exists() {
            return (self.sync_dir)(&self.dir);
        }
        self.clean()?;
        let mut files = self.files()?;
        let mut size: u64 = files.iter().map(|(_, size, _)| size).sum();
        while size + bytes.len() as u64 > self.max_size && !files.is_empty() {
            let (_, freed, oldest) = files.remove(0);
            self.delete(&oldest)?;
            size -= freed;
        }
        while let Err(error) = self.write(&name, &bytes) {
            self.clean()?;
            // the queue gets smaller only after this, so a full disk must not stop it
            if error.kind() != io::ErrorKind::StorageFull || files.is_empty() {
                return Err(error);
            }
            self.delete(&files.remove(0).2)?;
        }
        eprintln!(
            "The server refuses what is now in {}: {reason}",
            path.display()
        );
        Ok(())
    }
}

fn decompress(kind: Kind, body: &[u8]) -> io::Result<Vec<u8>> {
    match kind {
        Kind::Logs => zstd::decode_all(body),
        Kind::Metrics => Ok(snap::raw::Decoder::new().decompress_vec(body)?),
    }
}

fn compress(kind: Kind, bytes: &[u8]) -> io::Result<Vec<u8>> {
    match kind {
        Kind::Logs => zstd::encode_all(bytes, 1),
        Kind::Metrics => Ok(snap::raw::Encoder::new().compress_vec(bytes)?),
    }
}

/// Where to split into two parts with about half of the records each, or nothing for one record.
fn middle(kind: Kind, bytes: &[u8]) -> Option<usize> {
    match kind {
        Kind::Logs => middle_of_lines(bytes),
        Kind::Metrics => middle_of_series(bytes),
    }
}

fn middle_of_lines(bytes: &[u8]) -> Option<usize> {
    let (first, second) = bytes.split_at(bytes.len() / 2);
    let is_end = |byte: &u8| *byte == b'\n';
    let before = first.iter().rposition(is_end);
    let after = || second.iter().position(is_end).map(|at| first.len() + at);
    let cut = before.or_else(after)? + 1;
    (cut < bytes.len()).then_some(cut)
}

/// The agent only makes requests of series, each with a tag, its length and its bytes.
fn middle_of_series(bytes: &[u8]) -> Option<usize> {
    let (mut at, mut cut) = (0, None);
    while at < bytes.len() {
        if at > 0 && (cut.is_none() || at <= bytes.len() / 2) {
            cut = Some(at);
        }
        let (mut length, mut shift) = (0, 0);
        loop {
            at += 1;
            let byte = *bytes.get(at)?;
            length |= usize::from(byte & 0x7f).checked_shl(shift)?;
            shift += 7;
            if byte < 0x80 {
                break;
            }
        }
        at = at.checked_add(1 + length)?;
    }
    cut
}

/// How much of a batch is at the server or aside, so that the next try does not send it again.
#[derive(Default)]
struct Progress {
    batch: (u32, usize),
    /// Before compression.
    done: usize,
}

/// The largest body that is sent at once. On the way to the server, a larger one got lost.
struct Limit(usize);

impl Limit {
    fn failed(&mut self, size: usize) {
        self.0 = (size / 2).max(1);
    }

    /// The link may be faster again.
    fn worked(&mut self, time: Duration) {
        if time < QUICK {
            self.0 = self.0.saturating_add(self.0 / 8);
        }
    }
}

pub struct Delivery<'a> {
    client: &'a Client,
    refused: &'a Refused,
    progress: Mutex<Progress>,
    limit: Mutex<Limit>,
}

impl<'a> Delivery<'a> {
    pub fn new(client: &'a Client, refused: &'a Refused) -> Self {
        Self {
            client,
            refused,
            progress: Mutex::default(),
            limit: Mutex::new(Limit(usize::MAX)),
        }
    }

    /// Returns without an error only if all records are at the server or have been put aside.
    /// After an error, it has to be called again with the same payload.
    pub fn send(&self, payload: &[u8]) -> Result<(), String> {
        let (header, body) = Header::parse(payload).ok_or("The payload has no header")?;
        let batch = (crc32fast::hash(payload), payload.len());
        let mut progress = self.progress.lock().unwrap();
        if progress.batch != batch {
            *progress = Progress { batch, done: 0 };
        }
        let rest = match progress.done {
            0 => Cow::Borrowed(body),
            done => decompress(header.kind, body)
                .and_then(|bytes| compress(header.kind, &bytes[done..]))
                .map_err(|e| e.to_string())?
                .into(),
        };
        self.send_parts(header.kind, &rest, &mut 0, &mut progress.done)?;
        // the next batch can have the same content
        *progress = Progress::default();
        Ok(())
    }

    fn send_parts(
        &self,
        kind: Kind,
        body: &[u8],
        searches: &mut usize,
        done: &mut usize,
    ) -> Result<(), String> {
        let limit = self.limit.lock().unwrap().0;
        if body.len() > limit {
            let bytes = decompress(kind, body).map_err(|e| e.to_string())?;
            if let Some(cut) = middle(kind, &bytes) {
                return self.send_halves(kind, bytes.split_at(cut), searches, done);
            }
        }
        let start = Instant::now();
        let (message, can_split, by_server) = match self.client.send(kind, body) {
            Ok(()) => {
                self.limit.lock().unwrap().worked(start.elapsed());
                return Ok(());
            }
            Err(Failure::Later(message)) => return Err(message),
            Err(Failure::TooLarge { message, by_server }) => {
                if !by_server {
                    self.limit.lock().unwrap().failed(body.len());
                }
                (message, true, by_server)
            }
            Err(Failure::Invalid(message)) => {
                *searches += 1;
                (message, *searches <= MAX_SEARCHES, true)
            }
        };
        let failed = |e: io::Error| format!("{message} (and then: {e})");
        let bytes = decompress(kind, body).map_err(failed)?;
        if can_split && let Some(cut) = middle(kind, &bytes) {
            return self.send_halves(kind, bytes.split_at(cut), searches, done);
        }
        if !by_server {
            return Err(format!("Not even one record can pass: {message}"));
        }
        self.refused.keep(kind, body, &message).map_err(failed)
    }

    fn send_halves(
        &self,
        kind: Kind,
        (first, second): (&[u8], &[u8]),
        searches: &mut usize,
        done: &mut usize,
    ) -> Result<(), String> {
        for part in [first, second] {
            let (body, before) = (compress(kind, part).map_err(|e| e.to_string())?, *done);
            self.send_parts(kind, &body, searches, done)?;
            *done = before + part.len();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    use super::*;
    use crate::{config::Config, metrics::Requests, records::Labels};

    type Received = Arc<Mutex<Vec<Vec<u8>>>>;

    /// A server that replies with what `check` returns, and keeps what it replied 200 to.
    fn serve(check: impl Fn(&[u8]) -> (u16, String) + Send + 'static) -> (Client, Received) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = Config::for_test(format!("http://{}", listener.local_addr().unwrap()));
        let received = Received::default();
        let saved = received.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let (mut line, mut length) = (String::new(), 0);
                while stream.read_line(&mut line).unwrap() > 2 {
                    let lower = line.to_lowercase();
                    let value = lower.strip_prefix("content-length:");
                    length = value.map_or(length, |value| value.trim().parse().unwrap());
                    line.clear();
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                let body = zstd::decode_all(&*body)
                    .or_else(|_| {
                        Ok::<_, io::Error>(snap::raw::Decoder::new().decompress_vec(&body)?)
                    })
                    .unwrap();
                let (status, reply) = check(&body);
                if status < 300 {
                    saved.lock().unwrap().push(body);
                }
                let length = reply.len();
                let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n");
                let stream = stream.get_mut();
                write!(stream, "{head}Connection: close\r\n\r\n{reply}").unwrap();
            }
        });
        (Client::new(&config).unwrap(), received)
    }

    fn reply(status: u16) -> (u16, String) {
        (status, format!(r#"{{"code":{status}}}"#))
    }

    fn payload(kind: Kind, body: &[u8]) -> Vec<u8> {
        let header = Header {
            kind,
            positions: vec![],
            cursor: None,
        };
        let mut payload = serde_json::to_vec(&header).unwrap();
        payload.push(b'\n');
        payload.extend_from_slice(body);
        payload
    }

    fn logs(lines: &[String]) -> Vec<u8> {
        payload(
            Kind::Logs,
            &zstd::encode_all(lines.concat().as_bytes(), 1).unwrap(),
        )
    }

    fn lines(count: usize) -> Vec<String> {
        (0..count).map(|n| format!("{{\"n\":{n}}}\n")).collect()
    }

    fn texts(dir: &Path) -> Vec<String> {
        let files = fs::read_dir(dir).unwrap();
        let mut texts: Vec<_> = files
            .map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
            .collect();
        texts.sort();
        texts
    }

    #[test]
    fn only_refused_records_are_put_aside() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Refused::new(dir.path().join("refused"), 1 << 20);
        let bad = "{\"n\":77}\n";
        let (client, received) = serve(move |body| {
            let has_bad = String::from_utf8_lossy(body).contains(bad);
            reply(if has_bad { 400 } else { 200 })
        });
        let delivery = Delivery::new(&client, &refused);
        let mut all = lines(1000);
        // the second time is like after an error, and must not add anything
        for _ in 0..2 {
            received.lock().unwrap().clear();
            delivery.send(&logs(&all)).unwrap();
            assert_eq!(texts(&refused.dir), [bad]);
        }
        all.remove(77);
        let received = received.lock().unwrap().concat();
        assert_eq!(String::from_utf8(received).unwrap(), all.concat());
    }

    #[test]
    fn a_server_that_refuses_all_gets_few_requests() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Refused::new(dir.path().join("refused"), 1 << 20);
        let count = Arc::new(Mutex::new(0));
        let counter = count.clone();
        let (client, _) = serve(move |_| {
            *counter.lock().unwrap() += 1;
            reply(400)
        });
        let delivery = Delivery::new(&client, &refused);
        delivery.send(&logs(&lines(1000))).unwrap();
        assert!(*count.lock().unwrap() <= 2 * MAX_SEARCHES + 1);
        let mut kept: Vec<String> = texts(&refused.dir)
            .concat()
            .split_inclusive('\n')
            .map(String::from)
            .collect();
        let mut all = lines(1000);
        kept.sort();
        all.sort();
        assert_eq!(kept, all);
    }

    #[test]
    fn large_batches_are_split() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Refused::new(dir.path().join("refused"), 1 << 20);
        for by_server in [true, false] {
            let (client, received) = serve(move |body| match body.len() > 500 {
                true if by_server => reply(413),
                true => (413, "<html>too large</html>".into()),
                false if body[0] == b'{' => reply(200),
                false => (204, String::new()),
            });
            let delivery = Delivery::new(&client, &refused);
            delivery.send(&logs(&lines(1000))).unwrap();
            let received_logs = std::mem::take(&mut *received.lock().unwrap());
            assert_eq!(received_logs.concat(), lines(1000).concat().as_bytes());

            let mut requests = Requests::default();
            let text: String = (0..300).map(|n| format!("m{n} {n}\n")).collect();
            requests.add(Some(&text), &Labels::new(), 1);
            let body = &requests.bodies()[0];
            delivery.send(&payload(Kind::Metrics, body)).unwrap();
            let whole = snap::raw::Decoder::new().decompress_vec(body).unwrap();
            assert_eq!(received.lock().unwrap().concat(), whole);
            assert!(!refused.dir.exists());

            // only the server knows that a record is too large for it
            let long = format!("{{\"m\":\"{}\"}}\n", "x".repeat(600));
            let result = delivery.send(&logs(std::slice::from_ref(&long)));
            assert_eq!(result.is_ok(), by_server);
            if by_server {
                assert_eq!(texts(&refused.dir), [long]);
                fs::remove_dir_all(&refused.dir).unwrap();
            }
        }
    }

    #[test]
    fn the_size_that_worked_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Refused::new(dir.path().join("refused"), 1 << 20);
        let tries = Arc::new(AtomicUsize::new(0));
        let count = tries.clone();
        let (client, received) = serve(move |body| match body.len() > 20_000 {
            true => {
                count.fetch_add(1, Ordering::Relaxed);
                (413, "<html>too large</html>".into())
            }
            false => reply(200),
        });
        let delivery = Delivery::new(&client, &refused);
        for _ in 0..20 {
            delivery.send(&logs(&lines(10_000))).unwrap();
        }
        let all = lines(10_000).concat().repeat(20);
        assert_eq!(received.lock().unwrap().concat(), all.as_bytes());
        // at first a few, and later only when a larger one could work again; else 7 per batch
        let tries = tries.load(Ordering::Relaxed);
        assert!((3..60).contains(&tries), "{tries}");
        let mut limit = Limit(1000);
        limit.worked(QUICK);
        assert_eq!(limit.0, 1000);
    }

    #[test]
    fn what_has_arrived_is_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Refused::new(dir.path().join("refused"), 1 << 20);
        let limit = Arc::new(Mutex::new(500));
        let proxy = limit.clone();
        let (client, received) = serve(move |body| match body.len() > *proxy.lock().unwrap() {
            true => (413, "<html>too large</html>".into()),
            false => reply(200),
        });
        let delivery = Delivery::new(&client, &refused);
        // some are the same, and still all of them have to arrive
        let mut all = [lines(200), lines(200)].concat();
        all[300] = format!("{{\"m\":\"{}\"}}\n", "x".repeat(600));
        let arrived = || String::from_utf8(received.lock().unwrap().concat()).unwrap();
        for _ in 0..3 {
            assert!(delivery.send(&logs(&all)).is_err());
            assert_eq!(arrived(), all[..300].concat());
        }
        *limit.lock().unwrap() = 5000;
        delivery.send(&logs(&all)).unwrap();
        assert_eq!(arrived(), all.concat());
        // the next batch is not the same one, even with the same content
        delivery.send(&logs(&all)).unwrap();
        assert_eq!(arrived(), all.concat().repeat(2));
    }

    #[test]
    fn a_batch_stays_until_what_is_put_aside_is_durable() {
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        // the directory above, the file, and then both again for the file that is there already
        for works in 0..4 {
            LEFT.store(works, Ordering::Relaxed);
            let mut refused = Refused::new(dir.path().join(works.to_string()), 1 << 20);
            refused.sync_dir = |dir| {
                let left = LEFT.load(Ordering::Relaxed);
                LEFT.store(left.wrapping_sub(1), Ordering::Relaxed);
                match left {
                    0 => Err(io::Error::other("no sync")),
                    _ => sync_dir(dir),
                }
            };
            let (client, _) = serve(|_| reply(400));
            let delivery = Delivery::new(&client, &refused);
            let batch = logs(&lines(1));
            assert_eq!(delivery.send(&batch).is_ok(), works >= 2);
            assert_eq!(delivery.send(&batch).is_ok(), works < 2);
            delivery.send(&batch).unwrap();
            assert_eq!(texts(&refused.dir), lines(1));
        }
    }

    #[test]
    fn what_is_put_aside_has_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let refused = Refused::new(dir.path().join("refused"), 100);
        let keep = |text: &str| {
            let body = zstd::encode_all(text.as_bytes(), 1).unwrap();
            refused.keep(Kind::Logs, &body, "").unwrap();
            // the order of files is that of their times
            thread::sleep(std::time::Duration::from_millis(20));
        };
        let texts_of = |names: &[&str]| names.iter().map(|n| n.repeat(40)).collect::<Vec<_>>();
        ["a", "b", "c"]
            .iter()
            .for_each(|text| keep(&text.repeat(40)));
        assert_eq!(texts(&refused.dir), texts_of(&["b", "c"]));
        // what a crash has left does not count
        fs::write(refused.dir.join(NEW), "x".repeat(90)).unwrap();
        keep(&"c".repeat(20));
        assert_eq!(
            texts(&refused.dir),
            ["b".repeat(40), "c".repeat(20), "c".repeat(40)]
        );
        keep(&"d".repeat(1000));
        assert_eq!(texts(&refused.dir), ["d".repeat(1000)]);
    }
}
