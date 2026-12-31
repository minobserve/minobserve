//! Reads the metrics that programs offer to Prometheus, and writes them as Prometheus does.

use crate::records::Labels;

/// The size of a request before compression.
const MAX_BODY: usize = 1 << 20;

struct Sample {
    labels: Labels,
    value: f64,
    /// In milliseconds, if the program says it.
    time: Option<i64>,
}

fn unescape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => match chars.next() {
                Some('n') => result.push('\n'),
                Some(c) => result.push(c),
                None => {}
            },
            (c, false) => result.push(c),
        }
    }
    result
}

/// Splits after the quoted text, whose first quote is not in `text`.
fn split_quoted(text: &str) -> Option<(&str, &str)> {
    let mut is_escaped = false;
    let end = text.find(|c| {
        let is_end = c == '"' && !is_escaped;
        is_escaped = c == '\\' && !is_escaped;
        is_end
    })?;
    Some((&text[..end], &text[end + 1..]))
}

/// Reads a line like `name{label="value"} 1.5 1700000000000`.
fn parse_line(line: &str) -> Option<Sample> {
    let end = line.find(|c: char| c == '{' || c.is_whitespace())?;
    let (name, mut rest) = line.split_at(end);
    let mut labels = Labels::from([("__name__".to_string(), name.to_string())]);
    rest = rest.trim_start();
    if let Some(inside) = rest.strip_prefix('{') {
        rest = inside.trim_start();
        while !rest.starts_with('}') {
            let (label, after) = rest.split_once('=')?;
            let (value, after) = split_quoted(after.trim_start().strip_prefix('"')?)?;
            labels.insert(label.trim().to_string(), unescape(value));
            rest = after.trim_start().trim_start_matches(',').trim_start();
        }
        rest = &rest[1..];
    }
    // OpenMetrics can have examples after a #
    let mut parts = rest.split('#').next()?.split_whitespace();
    let value = parts.next()?.parse().ok()?;
    let time = match parts.next() {
        // OpenMetrics has seconds
        Some(time) if time.contains('.') => Some((time.parse::<f64>().ok()? * 1e3) as i64),
        Some(time) => Some(time.parse().ok()?),
        None => None,
    };
    (!name.is_empty()).then_some(Sample {
        labels,
        value,
        time,
    })
}

fn put_number(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

fn put_bytes(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    put_number(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Appends a `TimeSeries` of the remote write protocol to a `WriteRequest`.
fn put_series(out: &mut Vec<u8>, labels: &Labels, value: f64, time: i64) {
    let mut series = vec![];
    for (name, value) in labels {
        let mut label = vec![];
        put_bytes(&mut label, 0x0a, name.as_bytes());
        put_bytes(&mut label, 0x12, value.as_bytes());
        put_bytes(&mut series, 0x0a, &label);
    }
    let mut sample = vec![0x09];
    sample.extend_from_slice(&value.to_le_bytes());
    sample.push(0x10);
    put_number(&mut sample, time as u64);
    put_bytes(&mut series, 0x12, &sample);
    put_bytes(out, 0x0a, &series);
}

/// Collects series for one or more requests.
#[derive(Default)]
pub struct Requests {
    current: Vec<u8>,
    done: Vec<Vec<u8>>,
}

impl Requests {
    fn finish(&mut self) {
        let body = std::mem::take(&mut self.current);
        if !body.is_empty() {
            let body = snap::raw::Encoder::new().compress_vec(&body);
            self.done.push(body.expect("smaller than 4 GB"));
        }
    }

    /// Adds what a target has replied, or that it has not. Returns how many lines were not valid.
    pub fn add(&mut self, reply: Option<&str>, labels: &Labels, time: i64) -> usize {
        let mut failed = 0;
        let lines = reply.unwrap_or_default().lines().map(str::trim);
        for line in lines.filter(|line| !line.is_empty() && !line.starts_with('#')) {
            let Some(mut sample) = parse_line(line) else {
                failed += 1;
                continue;
            };
            for (name, value) in labels {
                if let Some(own) = sample.labels.insert(name.clone(), value.clone()) {
                    sample.labels.insert(format!("exported_{name}"), own);
                }
            }
            let time = sample.time.unwrap_or(time);
            put_series(&mut self.current, &sample.labels, sample.value, time);
            if self.current.len() > MAX_BODY {
                self.finish();
            }
        }
        let mut up = labels.clone();
        up.insert("__name__".into(), "up".into());
        put_series(&mut self.current, &up, f64::from(reply.is_some()), time);
        failed
    }

    pub fn bodies(mut self) -> Vec<Vec<u8>> {
        self.finish();
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_all_kinds_of_lines() {
        let sample = parse_line("up 1").unwrap();
        assert_eq!((sample.value, sample.time), (1.0, None));
        let sample = parse_line(r#"a_b{x="1, \"}\\\n", y = "",} +Inf 1700000000000"#).unwrap();
        assert_eq!(sample.labels["x"], "1, \"}\\\n");
        assert_eq!((sample.labels.len(), sample.labels["y"].as_str()), (3, ""));
        assert_eq!(
            (sample.value, sample.time),
            (f64::INFINITY, Some(1_700_000_000_000))
        );
        let sample = parse_line(r#"a{b="1"}NaN 1.5 # {id="7"} 1"#).unwrap();
        assert!(sample.value.is_nan() && sample.time == Some(1500));
        for line in ["a", "a{b=\"1} 2", "a{b} 1", "a x", "{} 1"] {
            assert!(parse_line(line).is_none(), "{line}");
        }
    }

    #[test]
    fn writes_what_prometheus_would() {
        let mut requests = Requests::default();
        let labels = Labels::from([("job".into(), "j".into())]);
        assert_eq!(
            requests.add(Some("# HELP a\na{job=\"k\"} 2\nbad\n"), &labels, 300),
            1
        );
        let bodies = requests.bodies();
        let body = snap::raw::Decoder::new()
            .decompress_vec(&bodies[0])
            .unwrap();
        let mut expected = vec![0x0a, 58];
        expected.extend(b"\x0a\x0d\x0a\x08__name__\x12\x01a");
        expected.extend(b"\x0a\x11\x0a\x0cexported_job\x12\x01k\x0a\x08\x0a\x03job\x12\x01j");
        expected.extend(b"\x12\x0c\x09\0\0\0\0\0\0\0\x40\x10\xac\x02");
        assert_eq!(
            (body.len(), &body[..expected.len()]),
            (expected.len() + 42, &*expected)
        );
    }
}
