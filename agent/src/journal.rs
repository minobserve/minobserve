//! Reads the journal of systemd through its own program, which knows all versions of its files. As
//! with log files, a position moves on only together with the records before it.

use std::{
    ffi::CString,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value};

use crate::{
    Reporter,
    buffer::{Buffer, Header, Kind},
    config::Config,
    records::{self, Labels},
};

/// What is sent together, before compression.
const MAX_BATCH: usize = 1 << 20;
/// Longer messages become several records.
const MAX_MESSAGE: usize = 256 << 10;
/// Longer entries would need too much memory.
const MAX_ENTRY: usize = 16 << 20;
/// What is left of an entry that is too long. It starts with the position.
const HEAD: usize = 1 << 10;
const RETRY: Duration = Duration::from_secs(10);

/// The fields of the journal that the records get, and their names there.
const FIELDS: [(&str, &str); 6] = [
    ("PRIORITY", "level"),
    ("SYSLOG_IDENTIFIER", "program"),
    ("_SYSTEMD_UNIT", "unit"),
    ("_PID", "pid"),
    ("_HOSTNAME", "host"),
    ("CONTAINER_NAME", "container"),
];
const LEVELS: [&str; 8] = [
    "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
];

/// A field can have several values, and one that is not text is a list of its bytes.
fn bytes(value: &Value) -> Vec<u8> {
    match value {
        Value::String(text) => text.clone().into_bytes(),
        Value::Array(values) if values.iter().all(Value::is_u64) => {
            let values = values.iter().filter_map(Value::as_u64);
            values.map(|byte| byte as u8).collect()
        }
        Value::Array(values) => values.iter().map(bytes).collect::<Vec<_>>().join(&b'\n'),
        _ => vec![],
    }
}

fn write(out: &mut Vec<u8>, entry: &Map<String, Value>, labels: &Labels) {
    let mut labels = labels.clone();
    for (field, name) in FIELDS {
        let Some(value) = entry.get(field) else {
            continue;
        };
        let mut value = String::from_utf8_lossy(&bytes(value)).into_owned();
        if name == "level" {
            let level = value.parse().ok().and_then(|n: usize| LEVELS.get(n));
            value = level.map_or(value, |level| level.to_string());
        }
        labels.entry(name.into()).or_insert(value);
    }
    let time = entry.get("__REALTIME_TIMESTAMP").and_then(Value::as_str);
    let time = time.and_then(|time| time.parse().ok());
    let time = Value::from(time.unwrap_or_else(records::now));
    let message = entry.get("MESSAGE").map(bytes).unwrap_or_default();
    let (first, rest) = message.split_at(message.len().min(MAX_MESSAGE));
    for part in [first].into_iter().chain(rest.chunks(MAX_MESSAGE)) {
        records::write(out, &labels, time.clone(), None, part);
    }
}

/// Appends the records of the complete lines. Returns the bytes of these lines, and the position
/// in the journal after them.
fn append(out: &mut Vec<u8>, bytes: &[u8], labels: &Labels) -> (usize, Option<String>) {
    let end = bytes.iter().rposition(|byte| *byte == b'\n');
    let end = end.map_or(0, |end| end + 1);
    let mut cursor = None;
    for line in bytes[..end].split_inclusive(|byte| *byte == b'\n') {
        if let Ok(entry) = serde_json::from_slice::<Map<_, _>>(line) {
            write(out, &entry, labels);
            let found = entry.get("__CURSOR").and_then(Value::as_str);
            cursor = found.map(String::from).or(cursor);
            continue;
        }
        let text = String::from_utf8_lossy(line);
        let found = text.split_once("\"__CURSOR\"").map(|(_, rest)| rest);
        let found = found.and_then(|rest| rest.split('"').nth(1));
        cursor = found.map(String::from).or(cursor);
        let message = "The agent could not read this entry of the journal";
        records::write(out, labels, records::now().into(), None, message.as_bytes());
        eprintln!("An entry of the journal is too long or not valid: {cursor:?}");
    }
    (end, cursor)
}

/// The output of the program, of which the batches are taken.
struct Output<R> {
    source: R,
    bytes: Vec<u8>,
    /// Whether the rest of an entry that is too long is still to come.
    is_skipping: bool,
}

impl<R: Read + AsRawFd> Output<R> {
    fn wait(&self, time: Option<Duration>) -> io::Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.source.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let time = time.map_or(-1, |time| time.as_millis() as i32);
        // SAFETY: there is one struct
        match unsafe { libc::poll(&mut poll, 1, time) } {
            0 => Ok(false),
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(true),
        }
    }

    /// Waits for something, and then for more until the interval is over or it is enough.
    /// Returns whether more can come.
    fn read_batch(&mut self, interval: Duration) -> io::Result<bool> {
        let mut part = vec![0; 64 << 10];
        let mut end = None;
        while self.bytes.len() < MAX_BATCH || !self.bytes.contains(&b'\n') {
            let left = end.map(|end: Instant| end.saturating_duration_since(Instant::now()));
            if !self.wait(left)? {
                break;
            }
            let length = self.source.read(&mut part)?;
            if length == 0 {
                return Ok(false);
            }
            end.get_or_insert_with(|| Instant::now() + interval);
            let mut new = &part[..length];
            if self.is_skipping {
                let Some(at) = new.iter().position(|byte| *byte == b'\n') else {
                    continue;
                };
                new = &new[at..];
                self.is_skipping = false;
            }
            self.bytes.extend_from_slice(new);
            if self.bytes.len() > MAX_ENTRY && !self.bytes.contains(&b'\n') {
                self.bytes.truncate(HEAD);
                self.is_skipping = true;
            }
        }
        Ok(true)
    }
}

fn start(root: &Path, cursor: Option<String>) -> io::Result<Child> {
    let mut command = Command::new("journalctl");
    command.args(["--quiet", "--follow", "--no-tail", "--all", "--output=json"]);
    let fields = FIELDS.map(|(field, _)| field).join(",");
    command.arg(format!("--output-fields=MESSAGE,{fields}"));
    command.args(cursor.map(|cursor| format!("--after-cursor={cursor}")));
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    let new_root = match root == Path::new("/") {
        true => None,
        false => Some(CString::new(root.as_os_str().as_bytes())?),
    };
    let check = |result| match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    };
    // SAFETY: these calls are allowed after a fork, and the paths end with a zero
    unsafe {
        command.pre_exec(move || {
            // it must not outlive the agent
            check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
            if let Some(root) = &new_root {
                check(libc::chroot(root.as_ptr()))?;
                check(libc::chdir(c"/".as_ptr()))?;
            }
            Ok(())
        })
    };
    command.spawn()
}

fn follow(
    child: &mut Child,
    config: &Config,
    buffer: &Buffer,
    reporter: &mut Reporter,
) -> io::Result<()> {
    let mut output = Output {
        source: child.stdout.take().expect("it is a pipe"),
        bytes: vec![],
        is_skipping: false,
    };
    loop {
        let can_go_on = output.read_batch(config.interval)?;
        let mut out = vec![];
        let (used, cursor) = append(&mut out, &output.bytes, &config.labels);
        output.bytes.drain(..used);
        if cursor.is_some() {
            let out = zstd::encode_all(&*out, 1)?;
            let header = || Header {
                kind: Kind::Logs,
                positions: vec![],
                cursor: cursor.clone(),
            };
            // the program waits as well, since nobody reads what it writes
            while let Err(error) = buffer.add(header(), &out) {
                reporter.report(&format!("The journal has to wait: {error}"));
                thread::sleep(config.interval);
            }
            reporter.resolve("The journal is read again");
        }
        if !can_go_on {
            return Ok(());
        }
    }
}

pub fn collect(root: &Path, config: &Config, buffer: &Buffer) {
    let mut reporter = Reporter::default();
    loop {
        let result = start(root, buffer.cursor()).and_then(|mut child| {
            let result = follow(&mut child, config, buffer, &mut reporter);
            let _ = child.kill();
            result.and(child.wait())
        });
        let reason = result.map_or_else(|error| error.to_string(), |status| status.to_string());
        reporter.report(&format!("journalctl is started again: {reason}"));
        thread::sleep(RETRY);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn records(lines: &str) -> (Vec<Value>, usize, Option<String>) {
        let mut out = vec![];
        let labels = Labels::from([("host".into(), "mine".into())]);
        let (used, cursor) = append(&mut out, lines.as_bytes(), &labels);
        let records = serde_json::Deserializer::from_slice(&out).into_iter();
        (records.map(Result::unwrap).collect(), used, cursor)
    }

    #[test]
    fn makes_records_of_entries() {
        let lines = "{\"__CURSOR\":\"c1\",\"__REALTIME_TIMESTAMP\":\"1700000000000001\",\
                     \"MESSAGE\":\"one\",\"PRIORITY\":\"4\",\"_HOSTNAME\":\"other\",\
                     \"_SYSTEMD_UNIT\":\"a.service\",\"_BOOT_ID\":\"x\"}\n\
                     {\"__CURSOR\":\"c2\",\"MESSAGE\":[104,105,255]}\n{\"__CURSOR\":\"c3\"";
        let (records, used, cursor) = records(lines);
        assert_eq!((records.len(), cursor.as_deref()), (2, Some("c2")));
        assert_eq!(&lines[used..], "{\"__CURSOR\":\"c3\"");
        let expected = serde_json::json!({
            "_timestamp": 1_700_000_000_000_001_u64, "message": "one", "level": "warning",
            "host": "mine", "unit": "a.service",
        });
        assert_eq!(records[0], expected);
        assert_eq!(records[1]["message"], "hi\u{fffd}");
    }

    #[test]
    fn splits_long_messages() {
        let message = "x".repeat(MAX_MESSAGE + 1);
        let (records, ..) = records(&format!("{{\"MESSAGE\":\"{message}\"}}\n"));
        let lengths = records.iter().map(|r| r["message"].as_str().unwrap().len());
        assert_eq!(lengths.collect::<Vec<_>>(), [MAX_MESSAGE, 1]);
    }

    #[test]
    fn goes_on_after_an_entry_that_is_too_long() {
        let (source, mut sink) = io::pipe().unwrap();
        let writer = thread::spawn(move || {
            sink.write_all(b"{\"__CURSOR\" : \"c1\", \"MESSAGE\" : \"")
                .unwrap();
            sink.write_all(&vec![b'x'; MAX_ENTRY + 100_000]).unwrap();
            sink.write_all(b"\"}\n{\"__CURSOR\":\"c2\",\"MESSAGE\":\"next\"}\n")
                .unwrap();
        });
        let mut output = Output {
            source,
            bytes: vec![],
            is_skipping: false,
        };
        while output.read_batch(Duration::from_secs(9)).unwrap() {}
        writer.join().unwrap();
        let text = String::from_utf8(output.bytes).unwrap();
        let (found, _, cursor) = records(&text);
        assert_eq!((found.len(), cursor.as_deref()), (2, Some("c2")));
        assert_eq!(found[1]["message"], "next");
        let first = text.split_inclusive('\n').next().unwrap();
        assert_eq!(records(first).2.as_deref(), Some("c1"));
    }
}
