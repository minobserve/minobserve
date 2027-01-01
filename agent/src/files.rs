//! Reads log files as they grow. A position moves on only once the records before it are safe in
//! the buffer, so if the disk is full, the same lines are read again later.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, Metadata},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    buffer::{Buffer, Header, Kind, Position},
    open::open,
    records::{self, Labels},
};

/// The records that are sent together, before compression.
const MAX_BATCH: usize = 1 << 20;
/// What is read from one file before it is the turn of the next. No line is longer.
const MAX_READ: usize = 256 << 10;
/// The bytes before a position that are compared, to notice that a file was written anew.
const TAIL: usize = 256;
/// How often to look for new files while there is much to read.
const LOOK_INTERVAL: Duration = Duration::from_secs(5);
/// A program may go on writing to a renamed file for some time.
const GRACE: Duration = Duration::from_secs(60);
/// Shorter files that start alike may be different ones.
const MIN_COPY: u64 = 4096;
const COMPRESSED: [&str; 5] = ["gz", "zst", "bz2", "xz", "tmp"];

type Id = (u64, u64);

fn id(metadata: &Metadata) -> Id {
    (metadata.dev(), metadata.ino())
}

struct Log {
    file: File,
    position: Position,
    /// The last bytes before the position.
    tail: Vec<u8>,
    seen: Instant,
    is_container: bool,
    labels: Labels,
}

/// What a file has beyond its position.
struct Part {
    position: Position,
    tail: Vec<u8>,
}

/// Whether log rotation could have made this name from the other one, like `app.log.1`.
fn is_rotated(name: &str, original: &str) -> bool {
    let is_compressed = COMPRESSED.iter().any(|end| name.ends_with(end));
    let rest = name.strip_prefix(original);
    !is_compressed && rest.is_some_and(|rest| rest.starts_with(['.', '-', '_']))
}

fn name(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

fn siblings(path: &Path) -> Vec<PathBuf> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).collect()
}

/// The largest of these offsets up to which the file has the same bytes as when it was read.
fn find_offset(file: &File, mut known: Vec<&Position>) -> io::Result<Option<(u64, u32)>> {
    let size = file.metadata()?.len();
    known.retain(|position| position.offset <= size);
    known.sort_by_key(|position| position.offset);
    let (mut hasher, mut at, mut found) = (crc32fast::Hasher::new(), 0, None);
    let mut bytes = vec![0; 64 << 10];
    for position in known {
        while at < position.offset {
            let length = bytes.len().min((position.offset - at) as usize);
            file.read_exact_at(&mut bytes[..length], at)?;
            hasher.update(&bytes[..length]);
            at += length as u64;
        }
        if hasher.clone().finalize() == position.crc {
            found = Some((position.offset, position.crc));
        }
    }
    Ok(found)
}

impl Log {
    fn open(path: PathBuf, known: &[Position], labels: &Labels) -> io::Result<Self> {
        let file = open(&path)?;
        let (dev, ino) = id(&file.metadata()?);
        let own = known.iter().filter(|p| (p.dev, p.ino) == (dev, ino));
        let mut found = find_offset(&file, own.collect())?;
        if found.is_none() {
            // rotation can also copy a file and then empty it
            let is_copy = |p: &&Position| {
                p.offset >= MIN_COPY
                    && p.path.parent() == path.parent()
                    && is_rotated(name(&path), name(&p.path))
            };
            found = find_offset(&file, known.iter().filter(is_copy).collect())?;
        }
        let (offset, crc) = found.unwrap_or((0, 0));
        let mut tail = vec![0; offset.min(TAIL as u64) as usize];
        let start = offset - tail.len() as u64;
        file.read_exact_at(&mut tail, start)?;
        let (is_container, labels) = records::file_labels(&path, labels);
        Ok(Self {
            file,
            position: Position {
                path,
                dev,
                ino,
                offset,
                crc,
            },
            tail,
            seen: Instant::now(),
            is_container,
            labels,
        })
    }

    fn is_gone(&self) -> bool {
        self.seen.elapsed() > GRACE
    }

    /// Appends the new records to `out`. Returns nothing if there are none.
    fn read(&mut self, buffer: &mut Vec<u8>, out: &mut Vec<u8>) -> io::Result<Option<Part>> {
        let size = self.file.metadata()?.len();
        if size == self.position.offset {
            return Ok(None);
        }
        let known = self.tail.len();
        buffer.resize(known + MAX_READ, 0);
        let mut length = 0;
        while length < buffer.len() {
            let start = self.position.offset - known as u64;
            match self
                .file
                .read_at(&mut buffer[length..], start + length as u64)?
            {
                0 => break,
                read => length += read,
            }
        }
        if length < known || buffer[..known] != self.tail {
            self.position.offset = 0;
            self.position.crc = 0;
            self.tail.clear();
            return self.read(buffer, out);
        }
        let new = &buffer[known..length];
        let mut append = |bytes, is_final| {
            records::append(out, bytes, is_final, self.is_container, &self.labels)
        };
        let mut used = append(new, self.is_gone() && length < known + MAX_READ);
        if used == 0 && new.len() == MAX_READ {
            // longer than the longest line that is sent as one record
            let end = new.iter().rposition(|byte| *byte == b'\n');
            used = append(&new[..end.map_or(new.len(), |end| end + 1)], true);
        }
        if used == 0 {
            return Ok(None);
        }
        let mut hasher = crc32fast::Hasher::new_with_initial(self.position.crc);
        hasher.update(&new[..used]);
        let end = known + used;
        Ok(Some(Part {
            position: Position {
                offset: self.position.offset + used as u64,
                crc: hasher.finalize(),
                ..self.position.clone()
            },
            tail: buffer[end.saturating_sub(TAIL)..end].to_vec(),
        }))
    }
}

pub struct Collector {
    patterns: Vec<String>,
    labels: Labels,
    logs: HashMap<Id, Log>,
    /// Whose turn it is. Each file goes to the end after its turn.
    turns: VecDeque<Id>,
    /// What was known when the agent started, until the first look at the files.
    known: Option<Vec<Position>>,
    failed: HashSet<PathBuf>,
}

impl Collector {
    pub fn new(patterns: Vec<String>, labels: Labels, known: Vec<Position>) -> Self {
        Self {
            patterns,
            labels,
            logs: HashMap::new(),
            turns: VecDeque::new(),
            known: Some(known),
            failed: HashSet::new(),
        }
    }

    /// What a pattern finds. The first time, it says if there is no file, since it may be misspelt.
    fn find(&self, pattern: &str) -> Vec<PathBuf> {
        let (mut paths, mut problem) = (vec![], None);
        for path in glob::glob(pattern).into_iter().flatten() {
            match path {
                Ok(path) => paths.push(path),
                Err(error) => problem = Some(error),
            }
        }
        let is_file = |path: &PathBuf| fs::metadata(path).is_ok_and(|m| m.is_file());
        if self.known.is_some() && !paths.iter().any(is_file) {
            match problem {
                Some(error) => eprintln!("{pattern} cannot be read: {error}"),
                None if paths.is_empty() => eprintln!("There is no file {pattern} yet"),
                None => eprintln!("{pattern} is no file. For a directory, add /*.log"),
            }
        }
        paths
    }

    /// The files of the patterns, and what log rotation has made from them.
    fn paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.patterns.iter().flat_map(|p| self.find(p)).collect();
        let mut dirs: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for path in paths.clone() {
            let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
            let all = dirs.entry(dir).or_insert_with(|| siblings(&path));
            let rotated = all.iter().filter(|p| is_rotated(name(p), name(&path)));
            paths.extend(rotated.cloned());
        }
        if let Some(known) = &self.known {
            // files that got another name while the agent was not running
            for position in known {
                let is_same = |path: &PathBuf| {
                    let metadata = fs::metadata(path);
                    metadata.is_ok_and(|m| id(&m) == (position.dev, position.ino))
                };
                paths.extend(siblings(&position.path).into_iter().find(is_same));
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }

    fn look(&mut self, buffer: &Buffer) {
        let paths = self.paths();
        let mut known = self.known.take().unwrap_or_default();
        known.extend(self.logs.values().map(|log| log.position.clone()));
        for path in paths {
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            if let Some(log) = self.logs.get_mut(&id(&metadata)) {
                log.seen = Instant::now();
                log.position.path = path;
                continue;
            }
            match Log::open(path.clone(), &known, &self.labels) {
                Ok(log) => {
                    self.failed.remove(&path);
                    let id = (log.position.dev, log.position.ino);
                    self.logs.insert(id, log);
                    self.turns.push_back(id);
                }
                Err(error) => {
                    if self.failed.insert(path.clone()) {
                        eprintln!("{} cannot be read: {error}", path.display());
                    }
                }
            }
        }
        buffer.retain(|p| self.logs.contains_key(&(p.dev, p.ino)));
    }

    /// Brings all that is new into the buffer. However much one file has, the others get their
    /// turn, and new files are found.
    pub fn collect(&mut self, buffer: &Buffer) -> io::Result<()> {
        self.look(buffer);
        let mut looked = Instant::now();
        let mut bytes = vec![];
        loop {
            if looked.elapsed() > LOOK_INTERVAL {
                self.look(buffer);
                looked = Instant::now();
            }
            let (mut out, mut parts) = (vec![], vec![]);
            // no file twice, since its position moves on only after the batch
            for _ in 0..self.turns.len() {
                let Some(id) = self.turns.pop_front() else {
                    break;
                };
                let Some(log) = self.logs.get_mut(&id) else {
                    continue;
                };
                match log.read(&mut bytes, &mut out) {
                    Ok(Some(part)) => parts.push((id, part)),
                    Ok(None) if log.is_gone() => {
                        self.logs.remove(&id);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("{}: {error}", log.position.path.display()),
                }
                self.turns.push_back(id);
                if out.len() >= MAX_BATCH {
                    break;
                }
            }
            if parts.is_empty() {
                return Ok(());
            }
            let positions = parts.iter().map(|(_, part)| part.position.clone());
            let header = Header {
                kind: Kind::Logs,
                positions: positions.collect(),
                cursor: None,
            };
            buffer.add(header, &zstd::encode_all(&*out, 1)?)?;
            for (id, part) in parts {
                let log = self.logs.get_mut(&id).expect("it was just read");
                (log.position, log.tail) = (part.position, part.tail);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    struct Test {
        dir: tempfile::TempDir,
        buffer: Buffer,
        collector: Collector,
    }

    impl Test {
        fn new() -> Self {
            Self::open(tempfile::tempdir().unwrap())
        }

        fn open(dir: tempfile::TempDir) -> Self {
            let buffer = Buffer::open(dir.path().join("queue"), 64 << 20).unwrap();
            let pattern = dir.path().join("*.log").to_string_lossy().into_owned();
            let collector = Collector::new(vec![pattern], Labels::new(), buffer.positions());
            Self {
                dir,
                buffer,
                collector,
            }
        }

        fn restart(self) -> Self {
            drop(self.buffer);
            Self::open(self.dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write(&self, name: &str, lines: std::ops::Range<usize>) {
            let file = File::options()
                .create(true)
                .append(true)
                .open(self.path(name));
            let lines: String = lines.map(line).collect();
            file.unwrap().write_all(lines.as_bytes()).unwrap();
        }

        /// The messages that reach the server.
        fn sent(&mut self) -> Vec<String> {
            self.collector.collect(&self.buffer).unwrap();
            self.buffer
                .add(
                    Header {
                        kind: Kind::Metrics,
                        positions: vec![],
                        cursor: None,
                    },
                    b"",
                )
                .unwrap();
            let mut all = vec![];
            loop {
                let mut is_last = false;
                let item = self.buffer.next().unwrap();
                let receipt = item.deliver(|payload| {
                    let (header, body) = Header::parse(payload).unwrap();
                    is_last = header.kind == Kind::Metrics;
                    if !is_last {
                        all.extend(messages(body));
                    }
                    true
                });
                self.buffer.confirm(receipt.unwrap());
                if is_last {
                    return all;
                }
            }
        }
    }

    fn messages(body: &[u8]) -> Vec<String> {
        let json = zstd::decode_all(body).unwrap();
        let records = serde_json::Deserializer::from_slice(&json).into_iter();
        let records = records.map(Result::<serde_json::Value, _>::unwrap);
        records
            .map(|record| format!("{}\n", record["message"].as_str().unwrap()))
            .collect()
    }

    fn line(n: usize) -> String {
        format!("line {n} with some more text, as logs have\n")
    }

    fn lines(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(line).collect()
    }

    #[test]
    fn a_large_file_does_not_keep_others_waiting() {
        let mut test = Test::new();
        for n in 0..6 {
            test.write(&format!("large{n}.log"), 0..100_000);
        }
        for n in 0..10 {
            test.write(&format!("small{n}.log"), n..n + 1);
        }
        test.collector.collect(&test.buffer).unwrap();
        let (mut seen, mut batches, mut count) = (HashSet::new(), 0, 0);
        while seen.len() < 16 {
            let item = test.buffer.next().unwrap();
            let receipt = item.deliver(|payload| {
                let (header, body) = Header::parse(payload).unwrap();
                seen.extend(header.positions.into_iter().map(|p| p.path));
                count += messages(body).len();
                true
            });
            test.buffer.confirm(receipt.unwrap());
            batches += 1;
        }
        // one turn of each large file at most, though each has more than ten
        assert!(batches <= 6, "{batches}");
        assert_eq!(count + test.sent().len(), 600_010);
    }

    #[test]
    fn finds_new_files_while_others_grow() {
        let mut test = Test::new();
        test.write("busy.log", 0..10);
        let path = test.path("busy.log");
        let (new, dir) = (test.path("new.log"), test.path("new.tmp"));
        let writer = std::thread::spawn(move || {
            let start = Instant::now();
            let mut file = File::options().append(true).open(path).unwrap();
            let some = line(0).repeat(200);
            while start.elapsed() < LOOK_INTERVAL + Duration::from_secs(2) {
                file.write_all(some.as_bytes()).unwrap();
                std::thread::sleep(Duration::from_millis(5));
                if start.elapsed() > Duration::from_secs(1) && !new.exists() {
                    fs::write(&dir, "new\n").unwrap();
                    fs::rename(&dir, &new).unwrap();
                }
            }
        });
        // in one call, since the busy file never ends
        let start = Instant::now();
        while !writer.is_finished() {
            test.collector.collect(&test.buffer).unwrap();
        }
        writer.join().unwrap();
        assert!(start.elapsed() > LOOK_INTERVAL);
        assert!(test.sent().contains(&"new\n".to_string()));
    }

    #[test]
    fn reads_on_where_it_stopped() {
        let mut test = Test::new();
        test.write("a.log", 0..30_000);
        assert_eq!(test.sent(), lines(0..30_000));
        assert!(test.sent().is_empty());
        let mut test = test.restart();
        test.write("a.log", 30_000..30_010);
        assert_eq!(test.sent(), lines(30_000..30_010));
    }

    #[test]
    fn follows_renamed_files() {
        let mut test = Test::new();
        test.write("a.log", 0..10);
        assert_eq!(test.sent().len(), 10);
        test.write("a.log", 10..20);
        fs::rename(test.path("a.log"), test.path("a.log.1")).unwrap();
        test.write("a.log", 20..30);
        let mut sent = test.sent();
        sent.sort();
        assert_eq!(sent, lines(10..30));
        // twice while the agent is not running, once to a name that it does not expect
        let mut test = test.restart();
        test.write("a.log", 30..40);
        fs::rename(test.path("a.log"), test.path("old-a")).unwrap();
        test.write("a.log", 40..50);
        fs::rename(test.path("a.log"), test.path("a.log.2")).unwrap();
        test.write("a.log", 50..60);
        let mut sent = test.sent();
        sent.sort();
        assert_eq!(sent, lines(30..60));
    }

    #[test]
    fn reads_a_deleted_file_to_its_end() {
        let mut test = Test::new();
        test.write("a.log", 0..10);
        test.sent();
        test.write("a.log", 10..20);
        fs::remove_file(test.path("a.log")).unwrap();
        assert_eq!(test.sent(), lines(10..20));
    }

    #[test]
    fn notices_emptied_files_and_their_copies() {
        let mut test = Test::new();
        test.write("a.log", 0..1000);
        test.sent();
        test.write("a.log", 1000..1010);
        fs::copy(test.path("a.log"), test.path("a.log.1")).unwrap();
        File::create(test.path("a.log")).unwrap();
        test.write("a.log", 1010..3000);
        let mut sent = test.sent();
        sent.sort();
        let mut expected = lines(1000..3000);
        expected.sort();
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_new_file_with_a_known_number_is_read_from_its_start() {
        let mut test = Test::new();
        test.write("a.log", 0..10);
        test.sent();
        let mut test = test.restart();
        File::create(test.path("a.log")).unwrap();
        test.write("a.log", 100..120);
        assert_eq!(test.sent(), lines(100..120));
    }

    #[test]
    fn cuts_endless_lines() {
        let mut test = Test::new();
        fs::write(test.path("a.log"), "x".repeat(600 << 10)).unwrap();
        assert_eq!(test.sent().len(), 2);
        test.write("a.log", 1..2);
        assert_eq!(test.sent().len(), 1);
    }

    #[test]
    fn a_full_buffer_only_delays() {
        let mut test = Test::new();
        test.buffer = Buffer::open(test.path("small"), 1).unwrap();
        test.write("a.log", 0..10);
        test.collector.collect(&test.buffer).unwrap();
        test.write("a.log", 10..20);
        assert!(test.collector.collect(&test.buffer).is_err());
        assert_eq!(
            test.buffer.positions()[0].offset,
            lines(0..10).concat().len() as u64
        );
        test.buffer = Buffer::open(test.path("queue2"), 1 << 20).unwrap();
        assert_eq!(test.sent(), lines(10..20));
    }
}
