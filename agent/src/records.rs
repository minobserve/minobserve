//! Turns the lines of a log file into records for the server.

use std::{borrow::Cow, collections::BTreeMap, path::Path, time::SystemTime};

use minobserve_core::lines::{Line, split_lines};
use serde_json::{Map, Value};

pub type Labels = BTreeMap<String, String>;

pub fn now() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| now.as_micros() as i64)
}

/// The records of one call, before compression. The server takes 32 MB.
const MAX_OUT: usize = 4 << 20;
/// The server puts more fields than this together into one, which must not happen to the labels.
const MAX_FIELDS: usize = 1000;

/// Whether a container runtime wrote the file, and what its records have in common.
pub fn file_labels(path: &Path, labels: &Labels) -> (bool, Labels) {
    let mut labels = labels.clone();
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    // .../pods/{namespace}_{pod}_{uid}/{container}/{restarts}.log
    if let [.., pods, pod, container, _] = parts.as_slice()
        && pods == "pods"
        && let [namespace, name, _] = pod.split('_').collect::<Vec<_>>()[..]
    {
        labels.insert("namespace".into(), namespace.into());
        labels.insert("pod".into(), name.into());
        labels.insert("container".into(), container.to_string());
        return (true, labels);
    }
    labels.insert("file".into(), path.to_string_lossy().into());
    (false, labels)
}

struct Container<'a> {
    time: &'a str,
    stream: &'a str,
    is_partial: bool,
    message: &'a [u8],
}

/// Splits a line like `2026-01-02T03:04:05.678Z stdout F message`.
fn split_container(line: &[u8]) -> Option<Container<'_>> {
    let mut parts = line.splitn(4, |byte| *byte == b' ');
    let mut text = || std::str::from_utf8(parts.next()?).ok();
    let (time, stream, tag) = (text()?, text()?, text()?);
    let is_known = matches!(stream, "stdout" | "stderr") && time.contains('T');
    is_known.then(|| Container {
        time,
        stream,
        is_partial: tag.split(':').next() == Some("P"),
        message: parts.next().unwrap_or_default(),
    })
}

/// How the server writes a name.
fn clean_name(name: &str) -> String {
    let chars = name.chars();
    let chars = chars.map(|c| if c.is_alphanumeric() { c } else { '_' });
    chars.flat_map(char::to_lowercase).collect()
}

/// Gives another name to each field that would become one of these on the server, which also joins
/// the names of nested fields.
fn rename(prefix: &str, record: &mut Map<String, Value>, names: &[String]) {
    let clean = |name: &str| format!("{prefix}{}", clean_name(name));
    let is_taken = |name: &&String| names.contains(&clean(name));
    let taken: Vec<_> = record.keys().filter(is_taken).cloned().collect();
    for name in taken {
        let mut new = name.clone();
        while names.contains(&clean(&new)) || record.contains_key(&new) {
            new.push('_');
        }
        let value = record.remove(&name).unwrap_or_default();
        record.insert(new, value);
    }
    for (name, value) in record {
        if let Value::Object(nested) = value {
            rename(&format!("{}_", clean(name)), nested, names);
        }
    }
}

pub fn write(
    out: &mut Vec<u8>,
    labels: &Labels,
    time: Value,
    stream: Option<&str>,
    message: &[u8],
) {
    let message = String::from_utf8_lossy(message);
    let mut record: Map<String, Value> = match message.trim_start().starts_with('{') {
        true => serde_json::from_str(&message).unwrap_or_default(),
        false => Map::new(),
    };
    // with one for the stream and one for the time
    let count = record.len() + labels.len() + 2;
    if record.is_empty() || count > MAX_FIELDS {
        record.clear();
        record.insert("message".into(), Value::String(message.into_owned()));
    }
    let mut names: Vec<_> = labels.keys().map(|name| clean_name(name)).collect();
    names.extend(stream.map(|_| "stream".into()));
    names.push("_timestamp".into());
    rename("", &mut record, &names);
    let labels = labels.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    let labels = labels.chain(stream.map(|stream| ("stream", stream)));
    let labels = labels.map(|(name, value)| (name, Value::from(value)));
    for (name, value) in labels.chain([("_timestamp", time)]) {
        record.insert(name.into(), value);
    }
    serde_json::to_writer(&mut *out, &record).expect("a map of JSON values can be written");
    out.push(b'\n');
}

/// Pieces of a line that the runtime has split.
#[derive(Default)]
struct Pieces {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Appends the records of the complete lines to `out`, and returns how many bytes of the file they
/// cover. With `is_final`, the last line need not be complete. Short lines with long labels can
/// need several calls.
pub fn append(
    out: &mut Vec<u8>,
    bytes: &[u8],
    is_final: bool,
    is_container: bool,
    labels: &Labels,
) -> usize {
    let (mut lines, mut end) = split_lines(bytes);
    if is_final && end < bytes.len() {
        lines.push(Line {
            start: end,
            end: bytes.len(),
        });
        end = bytes.len();
    }
    let read_at = now();
    let max_length = out.len() + MAX_OUT;
    let mut pieces = Pieces::default();
    // where the first line starts that is not complete, and what `out` had before it
    let mut open: Option<(usize, usize)> = None;
    for line in &lines {
        if open.is_none() && out.len() > max_length {
            return line.start;
        }
        let text = &bytes[line.start..line.end];
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        let split = is_container.then(|| split_container(text)).flatten();
        let Some(split) = split else {
            if !text.is_empty() {
                write(out, labels, read_at.into(), None, text);
            }
            continue;
        };
        let piece = match split.stream {
            "stdout" => &mut pieces.stdout,
            _ => &mut pieces.stderr,
        };
        if split.is_partial {
            open.get_or_insert((line.start, out.len()));
            piece.extend_from_slice(split.message);
            continue;
        }
        let message = match piece.is_empty() {
            true => Cow::Borrowed(split.message),
            false => {
                piece.extend_from_slice(split.message);
                Cow::Owned(std::mem::take(piece))
            }
        };
        if !message.is_empty() {
            write(out, labels, split.time.into(), Some(split.stream), &message);
        }
        if pieces.stdout.is_empty() && pieces.stderr.is_empty() {
            open = None;
        }
    }
    if let Some((start, len)) = open {
        if !is_final {
            out.truncate(len);
            return start;
        }
        for (stream, piece) in [("stdout", pieces.stdout), ("stderr", pieces.stderr)] {
            if !piece.is_empty() {
                write(out, labels, read_at.into(), Some(stream), &piece);
            }
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &str, is_final: bool, is_container: bool) -> (Vec<Value>, usize) {
        let mut out = vec![];
        let labels = Labels::from([("node".into(), "a".into())]);
        let end = append(&mut out, bytes.as_bytes(), is_final, is_container, &labels);
        let records = serde_json::Deserializer::from_slice(&out).into_iter();
        (records.map(Result::unwrap).collect(), end)
    }

    #[test]
    fn leaves_the_line_that_is_not_complete() {
        let (records, end) = read(
            "one\r\n\n{\"node\": 1, \"msg\": \"two\"}\nthr",
            false,
            false,
        );
        assert_eq!(end, 32);
        assert_eq!(records[0]["message"], "one");
        assert_eq!(
            (&records[1]["msg"], &records[1]["node"]),
            (&"two".into(), &"a".into())
        );
        assert_eq!((records[1]["node_"].as_i64(), records.len()), (Some(1), 2));
        assert_eq!(read("one\ntwo", true, false).0.len(), 2);
    }

    #[test]
    fn no_spelling_replaces_a_label() {
        let labels = Labels::from([("My_node".into(), "real".into())]);
        for line in [
            r#"{"My_node":1}"#,
            r#"{"my~node":1}"#,
            r#"{"MY-NODE":1}"#,
            r#"{"my":{"node":1}}"#,
            r#"{"My":{"Node":1,"Node_":2}}"#,
        ] {
            let mut out = vec![];
            append(&mut out, line.as_bytes(), true, false, &labels);
            let record: Map<String, Value> = serde_json::from_slice(&out).unwrap();
            assert_eq!(record["My_node"], "real");
            let nested = record.values().filter_map(Value::as_object);
            let nested = nested.flat_map(|n| n.iter().map(|(k, v)| (format!("my_{k}"), v)));
            let all = record.iter().map(|(name, value)| (name.clone(), value));
            let all: Vec<_> = all.chain(nested).collect();
            let has = |name: &str| all.iter().filter(|(n, _)| clean_name(n) == name).count();
            assert_eq!(has("my_node"), 1, "{line}");
            assert!(all.iter().any(|(_, value)| value.as_i64() == Some(1)));
        }
    }

    #[test]
    fn a_label_takes_the_place_of_no_field() {
        for (line, renamed, value) in [
            (r#"{"node":1,"node_":"keep"}"#, "node__", Value::from(1)),
            (
                r#"{"node":{"id":"a"},"node_":"keep"}"#,
                "node__",
                serde_json::json!({"id": "a"}),
            ),
            (
                r#"{"node":{},"node_":"keep"}"#,
                "node__",
                Value::Object(Map::new()),
            ),
        ] {
            let record = &read(line, true, false).0[0];
            assert_eq!(record["node"], "a");
            assert_eq!(
                (&record["node_"], &record[renamed]),
                (&"keep".into(), &value)
            );
        }
        let labels = ["message", "message_"].map(|name| (name.to_string(), "west".to_string()));
        let long: Map<_, _> = (0..MAX_FIELDS)
            .map(|n| (format!("f{n}"), 1.into()))
            .collect();
        let long = Value::Object(long).to_string();
        for line in ["actual log text", &long] {
            let mut out = vec![];
            write(
                &mut out,
                &labels.clone().into(),
                1.into(),
                None,
                line.as_bytes(),
            );
            let record: Map<String, Value> = serde_json::from_slice(&out).unwrap();
            assert_eq!(
                (&record["message"], &record["message_"]),
                (&"west".into(), &"west".into())
            );
            assert_eq!(record["message__"], line);
        }
        let times = r#"{"_timestamp":1,"_timestamp_":2}"#;
        let record = &read(times, true, false).0[0];
        assert_eq!(
            (&record["_timestamp_"], &record["_timestamp__"]),
            (&2.into(), &1.into())
        );
    }

    #[test]
    fn a_line_with_too_many_fields_stays_text() {
        let fields: Vec<_> = (0..MAX_FIELDS).map(|n| format!("\"f{n}\":1")).collect();
        let line = format!("{{{}}}", fields.join(","));
        let (records, _) = read(&line, true, false);
        assert_eq!(
            (&records[0]["message"], &records[0]["node"]),
            (&line.into(), &"a".into())
        );
        let (records, _) = read(&format!("{{{}}}", fields[..990].join(",")), true, false);
        assert_eq!(records[0]["f989"], 1);
    }

    #[test]
    fn joins_the_pieces_of_a_container_line() {
        let text = "2026-01-02T03:04:05Z stdout F one\n\
                    2026-01-02T03:04:06Z stdout P tw\n\
                    2026-01-02T03:04:07Z stderr F other\n";
        let (records, end) = read(text, false, true);
        assert_eq!((records.len(), end), (1, 34));
        assert_eq!(records[0]["_timestamp"], "2026-01-02T03:04:05Z");
        let (records, end) = read(
            &format!("{text}2026-01-02T03:04:08Z stdout F o\n"),
            false,
            true,
        );
        assert_eq!((records.len(), end), (3, text.len() + 32));
        assert_eq!(
            (&records[2]["message"], &records[2]["stream"]),
            (&"two".into(), &"stdout".into())
        );
        assert_eq!(read(text, true, true).0.len(), 3);
    }

    #[test]
    fn long_labels_cannot_make_a_large_batch() {
        let labels = Labels::from([("site".into(), "x".repeat(250))]);
        for (line, is_container) in [("a\n", false), ("2026-01-02T03:04:05Z stdout F a\n", true)] {
            let text = line.repeat(50_000);
            let (mut at, mut calls, mut count) = (0, 0, 0);
            while at < text.len() {
                let mut out = vec![];
                at += append(
                    &mut out,
                    &text.as_bytes()[at..],
                    true,
                    is_container,
                    &labels,
                );
                assert!(out.len() < MAX_OUT + 1000);
                count += out.iter().filter(|byte| **byte == b'\n').count();
                calls += 1;
            }
            assert_eq!((at, count), (text.len(), 50_000));
            assert!(calls > 1);
        }
    }

    #[test]
    fn knows_the_files_of_kubernetes() {
        let path = Path::new("/var/log/pods/ns_web-1_123-4/app/0.log");
        let (is_container, labels) = file_labels(path, &Labels::new());
        assert!(is_container);
        let values: Vec<_> = labels.values().collect();
        assert_eq!(values, ["app", "ns", "web-1"]);
        assert!(!file_labels(Path::new("/var/log/a.log"), &Labels::new()).0);
    }
}
