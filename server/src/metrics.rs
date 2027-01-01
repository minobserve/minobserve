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

//! The metrics of one organization: samples in memory, which the write-ahead log protects, and a
//! Lance table with one row per series and stretch of time.

use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    sync::{Arc, Mutex, RwLock},
};

use arrow_array::{
    ArrayRef, Float64Array, Int64Array, ListArray, RecordBatch, StringArray,
    builder::{Float64Builder, Int64Builder, ListBuilder},
    cast::AsArray,
    types::{Float64Type, Int64Type},
};
use arrow_schema::{DataType, Field, Schema as ArrowSchema};
use futures::{StreamExt, TryStreamExt, stream};
use lance_core::{Error, Result, datatypes::Schema};
use promql_parser::label::Matchers;
use prost::{
    Message,
    encoding::{DecodeContext, WireType, decode_key, decode_varint, message, skip_field},
};
use serde::{Deserialize, Serialize};

use crate::{
    budget::{Budget, Charges, STREAM},
    clusters::CLUSTER,
    engine::now,
    files::Files,
    record::{MAX_CHUNK, Refused, TIME},
    table::{Change, Info, Segment, Segments, Table, merged_info},
};

const DESCRIPTIONS: &str = "edge.metrics";
const CHARGES: &str = "edge.charges";
/// Names that are longer have no description, and longer texts lose their end.
const MAX_NAME: usize = 256;
const MAX_HELP: usize = 1024;
/// The samples of a row are read all or none, so this keeps short time ranges fast.
const MAX_SAMPLES: usize = 2048;
const ROWS: usize = 256;
/// A query that needs more would use up the memory.
const MAX_QUERY_SAMPLES: usize = 10_000_000;

/// What a series or description needs beside its texts and samples.
const ENTRY: usize = 100;
/// The size of a request after decompression, and of one series in it.
const MAX_SIZE: usize = 32 << 20;
const MAX_PART: usize = 4 << 20;
const MAX_LABELS: usize = 1000;

/// The messages of the Prometheus remote write protocol.
mod proto {
    #[cfg(test)]
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct WriteRequest {
        #[prost(message, repeated, tag = "1")]
        pub timeseries: Vec<TimeSeries>,
        #[prost(message, repeated, tag = "3")]
        pub metadata: Vec<Metadata>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct TimeSeries {
        #[prost(message, repeated, tag = "1")]
        pub labels: Vec<Label>,
        #[prost(message, repeated, tag = "2")]
        pub samples: Vec<Sample>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Label {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(string, tag = "2")]
        pub value: String,
    }

    #[derive(Clone, Copy, PartialEq, prost::Message)]
    pub struct Sample {
        #[prost(double, tag = "1")]
        pub value: f64,
        /// Milliseconds
        #[prost(int64, tag = "2")]
        pub timestamp: i64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Metadata {
        #[prost(int32, tag = "1")]
        pub kind: i32,
        #[prost(string, tag = "2")]
        pub name: String,
        #[prost(string, tag = "4")]
        pub help: String,
    }
}

/// The time in microseconds and the value.
pub type Sample = (i64, f64);
pub type Labels = BTreeMap<String, String>;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Description {
    pub kind: String,
    pub help: String,
}

/// By the name of the metric and the cluster that it came from, which is empty for the main login.
type Descriptions = BTreeMap<String, BTreeMap<String, Description>>;

fn shorten(help: &str) -> String {
    help[..help.floor_char_boundary(MAX_HELP)].to_string()
}

/// The samples of one request. The name of a series is that of the metric, and the other labels
/// as a JSON object.
#[derive(Default)]
pub struct Chunk {
    series: Vec<((String, String), Vec<Sample>)>,
    descriptions: Vec<(String, Description)>,
    /// About what it needs in the memory.
    pub bytes: usize,
}

fn decompress(body: &[u8], max_size: usize) -> std::result::Result<Vec<u8>, Refused> {
    let invalid = |e| Refused::Invalid(format!("The body is not compressed with snappy: {e}"));
    if snap::raw::decompress_len(body).map_err(invalid)? > max_size {
        return Err(Refused::TooLarge);
    }
    snap::raw::Decoder::new()
        .decompress_vec(body)
        .map_err(invalid)
}

/// A part of a `WriteRequest`, which are read one by one since all together need much memory.
enum Part {
    Series(proto::TimeSeries),
    Metadata(proto::Metadata),
}

/// Refuses a series with too many labels before they take memory and time.
fn check_labels(mut series: &[u8], max: usize) -> std::result::Result<(), Refused> {
    let invalid = |_| Refused::Invalid("The body is no remote write request".to_string());
    let mut count = 0;
    while !series.is_empty() {
        let (tag, wire_type) = decode_key(&mut series).map_err(invalid)?;
        count += usize::from(tag == 1);
        if count > max {
            let message = format!("A series has more than {MAX_LABELS} labels");
            return Err(Refused::Invalid(message));
        }
        skip_field(wire_type, tag, &mut series, DecodeContext::default()).map_err(invalid)?;
    }
    Ok(())
}

/// What a request can have at most.
struct Limits {
    /// After decompression.
    size: usize,
    /// In one series.
    part: usize,
    labels: usize,
}

const REQUEST: Limits = Limits {
    size: MAX_SIZE,
    part: MAX_PART,
    labels: MAX_LABELS,
};
/// With the name of the cluster, which the server has added to each series.
const MARKED: Limits = Limits {
    size: MAX_CHUNK,
    part: MAX_PART + 1024,
    labels: MAX_LABELS + 1,
};
/// What the log has was accepted, maybe by an older version, and so must never be refused.
const SAVED: Limits = Limits {
    size: usize::MAX,
    part: usize::MAX,
    labels: usize::MAX,
};

fn each_part(
    mut bytes: &[u8],
    limits: &Limits,
    mut add: impl FnMut(Part) -> std::result::Result<(), Refused>,
) -> std::result::Result<(), Refused> {
    let invalid = |e: prost::DecodeError| {
        Refused::Invalid(format!("The body is no remote write request: {e}"))
    };
    while !bytes.is_empty() {
        let (tag, wire_type) = decode_key(&mut bytes).map_err(invalid)?;
        if !matches!(tag, 1 | 3) || wire_type != WireType::LengthDelimited {
            skip_field(wire_type, tag, &mut bytes, DecodeContext::default()).map_err(invalid)?;
            continue;
        }
        let length = decode_varint(&mut bytes).map_err(invalid)?;
        let (part, rest) = usize::try_from(length)
            .ok()
            .and_then(|length| bytes.split_at_checked(length))
            .ok_or_else(|| Refused::Invalid("The body ends too early".to_string()))?;
        bytes = rest;
        if part.len() > limits.part {
            return Err(Refused::TooLarge);
        }
        if tag == 1 {
            check_labels(part, limits.labels)?;
        }
        add(match tag {
            1 => Part::Series(proto::TimeSeries::decode(part).map_err(invalid)?),
            _ => Part::Metadata(proto::Metadata::decode(part).map_err(invalid)?),
        })?;
    }
    Ok(())
}

/// Marks the series of a remote write request as those of a cluster. What a series had there gets
/// another name, as Prometheus does it.
pub fn set_cluster(body: &[u8], cluster: &str) -> std::result::Result<Vec<u8>, Refused> {
    let bytes = decompress(body, REQUEST.size)?;
    let mut out = Vec::with_capacity(bytes.len());
    each_part(&bytes, &REQUEST, |part| {
        match part {
            Part::Series(mut series) => {
                mark(&mut series, cluster);
                message::encode(1, &series, &mut out);
            }
            Part::Metadata(metadata) => message::encode(3, &metadata, &mut out),
        }
        match out.len() > MAX_CHUNK {
            true => Err(Refused::TooLarge),
            false => Ok(()),
        }
    })?;
    snap::raw::Encoder::new()
        .compress_vec(&out)
        .map_err(|e| Refused::Invalid(e.to_string()))
}

fn mark(series: &mut proto::TimeSeries, cluster: &str) {
    let has = |labels: &[proto::Label], name: &str| labels.iter().any(|l| l.name == name);
    let mut other = format!("exported_{CLUSTER}");
    while has(&series.labels, &other) {
        other.insert_str(0, "exported_");
    }
    // names are unique in the protocol, and a copy of the new name for each could take much memory
    let own = series.labels.iter().rposition(|l| l.name == CLUSTER);
    let own = own.map(|index| std::mem::take(&mut series.labels[index].value));
    series.labels.retain(|l| l.name != CLUSTER);
    series
        .labels
        .extend(own.map(|value| proto::Label { name: other, value }));
    series.labels.push(proto::Label {
        name: CLUSTER.to_string(),
        value: cluster.to_string(),
    });
    // the protocol wants them sorted
    series.labels.sort_by(|a, b| a.name.cmp(&b.name));
}

/// Reads the body of a remote write request.
pub fn parse(body: &[u8]) -> std::result::Result<Chunk, Refused> {
    parse_within(body, &REQUEST, MAX_CHUNK)
}

/// Reads what [`set_cluster`] returned.
pub fn parse_marked(body: &[u8]) -> std::result::Result<Chunk, Refused> {
    parse_within(body, &MARKED, MAX_CHUNK)
}

/// Reads what the log has.
pub fn parse_saved(body: &[u8]) -> std::result::Result<Chunk, Refused> {
    parse_within(body, &SAVED, usize::MAX)
}

fn parse_within(body: &[u8], limits: &Limits, max: usize) -> std::result::Result<Chunk, Refused> {
    let bytes = decompress(body, limits.size)?;
    let mut chunk = Chunk::default();
    each_part(&bytes, limits, |part| {
        chunk.add(part);
        match chunk.bytes > max {
            true => Err(Refused::TooLarge),
            false => Ok(()),
        }
    })?;
    Ok(chunk)
}

const KINDS: [&str; 8] = [
    "Unknown",
    "Counter",
    "Gauge",
    "Histogram",
    "GaugeHistogram",
    "Summary",
    "Info",
    "StateSet",
];

impl Chunk {
    fn add(&mut self, part: Part) {
        match part {
            Part::Series(series) => self.add_series(series),
            Part::Metadata(metadata) => {
                if metadata.name.len() > MAX_NAME {
                    return;
                }
                let kind = KINDS.get(metadata.kind as usize).unwrap_or(&"Unknown");
                let description = Description {
                    kind: kind.to_string(),
                    help: shorten(&metadata.help),
                };
                self.bytes += ENTRY + metadata.name.len() + description.help.len();
                self.descriptions.push((metadata.name, description));
            }
        }
    }

    fn add_series(&mut self, series: proto::TimeSeries) {
        let labels = series.labels.into_iter();
        let mut labels: Labels = labels
            .filter(|label| !label.value.is_empty())
            .map(|label| (label.name, label.value))
            .collect();
        let Some(name) = labels.remove("__name__") else {
            return;
        };
        let samples = series.samples.into_iter();
        let samples = samples.map(|sample| (sample.timestamp.saturating_mul(1000), sample.value));
        let samples: Vec<Sample> = samples.collect();
        let labels = serde_json::to_string(&labels).unwrap_or_default();
        self.bytes += ENTRY + name.len() + labels.len() + size_of_val(&*samples);
        self.series.push(((name, labels), samples));
    }
}

type Series = HashMap<(String, String), Vec<Sample>>;

/// Returns by how many bytes the memory grows.
fn add(series: &mut Series, key: (String, String), samples: Vec<Sample>) -> usize {
    let size = samples.len() * size_of::<Sample>();
    match series.entry(key) {
        Entry::Occupied(mut entry) => {
            entry.get_mut().extend(samples);
            size
        }
        Entry::Vacant(entry) => {
            let (name, labels) = entry.key();
            let size = size + name.len() + labels.len() + ENTRY;
            entry.insert(samples);
            size
        }
    }
}

/// Sorts by time, and keeps one sample per time. Of repeated ones the last wins.
fn normalize(samples: &mut Vec<Sample>) {
    if !samples.is_sorted_by(|a, b| a.0 < b.0) {
        samples.sort_by_key(|(time, _)| *time);
        samples.reverse();
        samples.dedup_by_key(|(time, _)| *time);
        samples.reverse();
    }
}

struct State {
    active: Series,
    active_bytes: usize,
    frozen: Option<Frozen>,
    descriptions: Descriptions,
    /// Whether some of the descriptions are only in the log.
    is_changed: bool,
    /// The room that the descriptions take.
    texts: Charges,
    /// The room that the table takes.
    charges: Charges,
}

impl State {
    /// Keeps what other clusters said about a metric, since one of them could say anything.
    fn describe(&mut self, cluster: &str, name: String, description: Description) {
        let old = self.descriptions.get(&name);
        let old = old.and_then(|known| known.get(cluster));
        if old == Some(&description) {
            return;
        }
        let size = |help: &str| ENTRY + name.len() + cluster.len() + help.len();
        let before = old.map_or(0, |old| size(&old.help));
        let after = size(&description.help);
        if after > before && !self.texts.take(cluster, after - before) {
            return;
        }
        self.texts.give_back(cluster, before.saturating_sub(after));
        let all = self.descriptions.entry(name).or_default();
        all.insert(cluster.to_string(), description);
        self.is_changed = true;
    }
}

struct Frozen {
    series: Arc<Series>,
    bytes: usize,
    through: u64,
}

pub struct Metrics {
    pub org: String,
    pub table: Table,
    state: RwLock<State>,
    /// The frozen samples in a segment that is not committed yet.
    written: Mutex<Option<Arc<Segment>>>,
}

/// What a series has in one place.
#[derive(Clone, Debug)]
pub struct Summary {
    pub name: String,
    pub labels: String,
    pub samples: u64,
    pub end: i64,
}

fn list(data_type: DataType) -> DataType {
    DataType::List(Arc::new(Field::new("item", data_type, true)))
}

fn arrow_schema() -> Arc<ArrowSchema> {
    let field = |name: &str, data_type| Field::new(name, data_type, false);
    Arc::new(ArrowSchema::new(vec![
        field("metric", DataType::Utf8),
        field("labels", DataType::Utf8),
        field(TIME, DataType::Int64),
        field("end", DataType::Int64),
        field("samples", DataType::Int64),
        field("times", list(DataType::Int64)),
        field("values", list(DataType::Float64)),
    ]))
}

fn to_batch(rows: &[(&(String, String), &[Sample])]) -> Result<RecordBatch> {
    let strings = |text: fn(&(String, String)) -> &String| {
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|(key, _)| text(key)),
        )) as ArrayRef
    };
    let numbers = |number: fn(&[Sample]) -> i64| {
        let numbers = rows.iter().map(|(_, samples)| number(samples));
        Arc::new(Int64Array::from_iter_values(numbers)) as ArrayRef
    };
    let mut times = ListBuilder::new(Int64Builder::new());
    let mut values = ListBuilder::new(Float64Builder::new());
    for (_, samples) in rows {
        for (time, value) in *samples {
            times.values().append_value(*time);
            values.values().append_value(*value);
        }
        times.append(true);
        values.append(true);
    }
    Ok(RecordBatch::try_new(
        arrow_schema(),
        vec![
            strings(|(name, _)| name),
            strings(|(_, labels)| labels),
            numbers(|samples| samples.first().map_or(0, |(time, _)| *time)),
            numbers(|samples| samples.last().map_or(0, |(time, _)| *time)),
            numbers(|samples| samples.len() as i64),
            Arc::new(times.finish()),
            Arc::new(values.finish()),
        ],
    )?)
}

fn strings<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a StringArray> {
    let column = batch.column_by_name(name);
    let column = column.and_then(|column| column.as_string_opt::<i32>());
    column.ok_or_else(|| Error::internal(format!("The column {name} is missing")))
}

fn numbers<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a Int64Array> {
    let column = batch.column_by_name(name);
    let column = column.and_then(|column| column.as_primitive_opt::<Int64Type>());
    column.ok_or_else(|| Error::internal(format!("The column {name} is missing")))
}

/// The samples of a row.
fn samples(batch: &RecordBatch) -> Result<impl Fn(usize) -> Vec<Sample>> {
    let lists = |name: &str| -> Result<ListArray> {
        let column = batch.column_by_name(name);
        let column = column.and_then(|column| column.as_list_opt::<i32>());
        column
            .cloned()
            .ok_or_else(|| Error::internal(format!("The column {name} is missing")))
    };
    let (times, values) = (lists("times")?, lists("values")?);
    Ok(move |row: usize| {
        let (times, values) = (times.value(row), values.value(row));
        let times: &Int64Array = times.as_primitive::<Int64Type>();
        let values: &Float64Array = values.as_primitive::<Float64Type>();
        let pairs = times.values().iter().zip(values.values());
        pairs.map(|(time, value)| (*time, *value)).collect()
    })
}

/// Whether a series is wanted.
pub fn matches(matchers: &Matchers, name: &str, labels: &Labels) -> bool {
    let is_match = |matcher: &promql_parser::label::Matcher| {
        let value = match matcher.name.as_str() {
            "__name__" => name,
            label => labels.get(label).map_or("", String::as_str),
        };
        matcher.is_match(value)
    };
    let or = &matchers.or_matchers;
    matchers.matchers.iter().all(is_match)
        && (or.is_empty() || or.iter().any(|all| all.iter().all(is_match)))
}

/// A quick look at the name of a metric, before its labels are read.
fn may_match(matchers: &Matchers, name: &str) -> bool {
    let mut matchers = matchers.matchers.iter();
    matchers.all(|matcher| matcher.name != "__name__" || matcher.is_match(name))
}

/// Older versions did not know from where a description came.
fn read_descriptions(text: &str) -> Result<Descriptions> {
    if let Ok(descriptions) = serde_json::from_str(text) {
        return Ok(descriptions);
    }
    let old: BTreeMap<String, Description> = serde_json::from_str(text)?;
    let old = old.into_iter();
    let old = old.map(|(name, description)| (name, BTreeMap::from([(String::new(), description)])));
    Ok(old.collect())
}

impl Metrics {
    /// The budgets are those for tables and for descriptions.
    pub async fn open(
        org: &str,
        files: Files,
        budget: &Arc<Budget>,
        texts: &Arc<Budget>,
    ) -> Result<Self> {
        let table = Table::open(files).await?;
        let descriptions = table.metadata(DESCRIPTIONS);
        let descriptions = read_descriptions(descriptions.as_deref().unwrap_or("{}"))?;
        let charges = table.metadata(CHARGES);
        let charges: BTreeMap<String, usize> =
            serde_json::from_str(charges.as_deref().unwrap_or("{}"))?;
        let mut state = State {
            active: Series::new(),
            active_bytes: 0,
            frozen: None,
            descriptions: BTreeMap::new(),
            is_changed: false,
            texts: Charges::new(texts),
            charges: Charges::new(budget),
        };
        if charges.is_empty() && !table.is_new() {
            // of an older version, which did not say who needs it
            state.charges.add("", STREAM);
        }
        for (cluster, bytes) in charges {
            state.charges.add(&cluster, bytes);
        }
        // an older version had no limits
        for (name, all) in descriptions
            .into_iter()
            .filter(|(name, _)| name.len() <= MAX_NAME)
        {
            for (cluster, mut description) in all {
                description.help = shorten(&description.help);
                state.describe(&cluster, name.clone(), description);
            }
        }
        state.is_changed = false;
        Ok(Self {
            org: org.to_string(),
            table,
            state: RwLock::new(state),
            written: Mutex::default(),
        })
    }

    /// Makes samples visible that are in the write-ahead log. Returns their size in memory.
    pub fn apply(&self, cluster: &str, chunk: Chunk) -> usize {
        let mut state = self.state.write().unwrap();
        for (name, description) in chunk.descriptions {
            state.describe(cluster, name, description);
        }
        let mut bytes = 0;
        for (key, samples) in chunk.series {
            bytes += add(&mut state.active, key, samples);
        }
        state.active_bytes += bytes;
        bytes
    }

    /// The different ones of each metric, with that of the main login first.
    pub fn descriptions(&self) -> BTreeMap<String, Vec<Description>> {
        let state = self.state.read().unwrap();
        let descriptions = state.descriptions.iter().map(|(name, all)| {
            let mut different: Vec<Description> = vec![];
            for description in all.values() {
                if !different.contains(description) {
                    different.push(description.clone());
                }
            }
            (name.clone(), different)
        });
        descriptions.collect()
    }

    /// What the table takes of the budget.
    pub fn with_charges<T>(&self, f: impl FnOnce(&mut Charges) -> T) -> T {
        f(&mut self.state.write().unwrap().charges)
    }

    /// Whether nothing is left of it.
    pub fn is_empty(&self) -> bool {
        let state = self.state.read().unwrap();
        state.active.is_empty() && state.frozen.is_none() && self.table.is_empty()
    }

    pub fn freeze(&self, through: u64) {
        let mut state = self.state.write().unwrap();
        if !state.active.is_empty() || state.is_changed {
            assert!(state.frozen.is_none(), "the last flush has not finished");
            state.is_changed = false;
            state.frozen = Some(Frozen {
                series: Arc::new(std::mem::take(&mut state.active)),
                bytes: std::mem::take(&mut state.active_bytes),
                through,
            });
        }
    }

    /// Writes the frozen samples to a segment, and returns how many bytes of memory that frees.
    /// After an error it can be called again.
    pub async fn flush(&self) -> Result<usize> {
        let (series, bytes, through, descriptions, charges) = {
            let state = self.state.read().unwrap();
            let Some(frozen) = &state.frozen else {
                return Ok(0);
            };
            let descriptions = serde_json::to_string(&state.descriptions)?;
            (
                frozen.series.clone(),
                frozen.bytes,
                frozen.through,
                descriptions,
                serde_json::to_string(state.charges.bytes())?,
            )
        };
        let written = self.written.lock().unwrap().take();
        let segment = match written {
            Some(segment) => Some(segment),
            None if series.is_empty() => None,
            None => {
                let mut series: Vec<_> = series.iter().map(|(k, s)| (k, s.clone())).collect();
                Some(Arc::new(
                    self.write(&mut series, bytes as u64, now()).await?,
                ))
            }
        };
        let metadata = [
            Table::flushed_entry(through),
            (DESCRIPTIONS.to_string(), descriptions),
            (CHARGES.to_string(), charges),
        ];
        let change = Change {
            schema: self.schema()?,
            remove: vec![],
            add: segment.clone(),
            metadata: HashMap::from(metadata),
        };
        match self.table.commit(change).await {
            Ok(segments) => {
                let mut state = self.state.write().unwrap();
                state.frozen = None;
                self.table.publish(segments);
                Ok(bytes)
            }
            Err(error) => {
                *self.written.lock().unwrap() = segment;
                Err(error)
            }
        }
    }

    fn schema(&self) -> Result<Schema> {
        match self.table.schema() {
            Some(schema) => Ok(schema),
            None => Schema::try_from(arrow_schema().as_ref()),
        }
    }

    async fn write(
        &self,
        series: &mut [(&(String, String), Vec<Sample>)],
        raw: u64,
        saved: i64,
    ) -> Result<Segment> {
        series.sort_unstable_by_key(|(key, _)| *key);
        series
            .iter_mut()
            .for_each(|(_, samples)| normalize(samples));
        let rows: Vec<(&(String, String), &[Sample])> = series
            .iter()
            .flat_map(|(key, samples)| samples.chunks(MAX_SAMPLES).map(|part| (*key, part)))
            .collect();
        let info = Info {
            rows: rows.len() as u64,
            start: rows.iter().map(|(_, s)| s[0].0).min().unwrap_or(0),
            end: rows
                .iter()
                .map(|(_, s)| s[s.len() - 1].0)
                .max()
                .unwrap_or(0),
            raw,
            saved: Some(saved),
            ..Info::default()
        };
        let batches: Vec<_> = rows.chunks(ROWS).map(to_batch).collect();
        let batches = stream::iter(batches).boxed();
        self.table.write(&self.schema()?, batches, info).await
    }

    /// Merges small segments, and returns whether there may be more to do.
    pub async fn compact(&self, target: u64) -> Result<bool> {
        let segments = self.table.mergeable(target);
        if segments.is_empty() || !self.table.is_settled() {
            return Ok(false);
        }
        let mut merged = Series::new();
        for segment in &segments {
            let mut batches = segment.read(None, None).await?;
            while let Some(batch) = batches.try_next().await? {
                let (names, labels) = (strings(&batch, "metric")?, strings(&batch, "labels")?);
                let samples = samples(&batch)?;
                for row in 0..batch.num_rows() {
                    let key = (names.value(row).to_string(), labels.value(row).to_string());
                    add(&mut merged, key, samples(row));
                }
            }
        }
        let mut series: Vec<_> = merged
            .iter_mut()
            .map(|(k, s)| (k, std::mem::take(s)))
            .collect();
        let Info { raw, saved, .. } = merged_info(&segments);
        let saved = saved.unwrap_or_else(now);
        let segment = self.write(&mut series, raw, saved).await?;
        let change = Change {
            schema: self.schema()?,
            remove: segments,
            add: Some(Arc::new(segment)),
            metadata: HashMap::new(),
        };
        self.table.publish(self.table.commit(change).await?);
        Ok(true)
    }

    /// Calls `f` with each series in memory while no sample can be added.
    fn with_memory(&self, mut f: impl FnMut(&(String, String), &[Sample])) -> Segments {
        let state = self.state.read().unwrap();
        let frozen = state.frozen.iter().flat_map(|frozen| frozen.series.iter());
        for (key, samples) in frozen.chain(&state.active) {
            f(key, samples);
        }
        self.table.segments()
    }

    /// Where any series with samples between the times are, both included. Without a start, only
    /// what is on the local disk counts: a list of names is not worth reading everything on S3.
    pub async fn summaries(&self, start: i64, end: i64) -> Result<Vec<Summary>> {
        let mut found = vec![];
        let segments = self.with_memory(|(name, labels), samples| {
            if samples.iter().any(|(time, _)| (start..=end).contains(time)) {
                found.push(Summary {
                    name: name.clone(),
                    labels: labels.clone(),
                    samples: samples.len() as u64,
                    end: samples.iter().map(|(time, _)| *time).max().unwrap_or(0),
                });
            }
        });
        let columns = ["metric", "labels", TIME, "end", "samples"];
        for segment in overlapping(&segments, start, end) {
            if start == i64::MIN && !segment.is_local() {
                continue;
            }
            let mut batches = segment.read(Some(&columns), None).await?;
            while let Some(batch) = batches.try_next().await? {
                let (names, labels) = (strings(&batch, "metric")?, strings(&batch, "labels")?);
                let (first, last) = (numbers(&batch, TIME)?, numbers(&batch, "end")?);
                let counts = numbers(&batch, "samples")?;
                let rows = 0..batch.num_rows();
                let rows = rows.filter(|row| first.value(*row) <= end && last.value(*row) >= start);
                found.extend(rows.map(|row| Summary {
                    name: names.value(row).to_string(),
                    labels: labels.value(row).to_string(),
                    samples: counts.value(row) as u64,
                    end: last.value(row),
                }));
            }
        }
        Ok(found)
    }

    /// The samples of the matching series between the times, both included.
    pub async fn select(
        &self,
        matchers: &Matchers,
        start: i64,
        end: i64,
    ) -> Result<Vec<(Labels, Vec<Sample>)>> {
        let mut known: HashMap<String, bool> = HashMap::new();
        let mut is_wanted = |name: &str, labels: &str| {
            if !may_match(matchers, name) {
                return false;
            }
            if let Some(known) = known.get(labels) {
                return *known;
            }
            let parsed: Labels = serde_json::from_str(labels).unwrap_or_default();
            // the name can only be left out of the cache if it is the same for all
            let result = matches(matchers, name, &parsed);
            if matchers
                .matchers
                .iter()
                .any(|m| m.name == "__name__" && !is_pattern(m))
            {
                known.insert(labels.to_string(), result);
            }
            result
        };
        let in_range = |(time, _): &Sample| (start..=end).contains(time);
        let mut found = Series::new();
        let mut in_memory = vec![];
        let segments = self.with_memory(|key, samples| {
            let samples: Vec<Sample> = samples.iter().copied().filter(in_range).collect();
            if !samples.is_empty() && is_wanted(&key.0, &key.1) {
                in_memory.push((key.clone(), samples));
            }
        });
        let mut count = 0;
        for segment in overlapping(&segments, start, end) {
            for (key, samples) in self.read(segment, start, end, &mut is_wanted).await? {
                let samples: Vec<Sample> = samples.into_iter().filter(in_range).collect();
                count += samples.len();
                if count > MAX_QUERY_SAMPLES {
                    return Err(Error::invalid_input(
                        "The query needs too many samples. Choose a shorter time or more labels",
                    ));
                }
                add(&mut found, key, samples);
            }
        }
        for (key, samples) in in_memory {
            add(&mut found, key, samples);
        }
        let series = found.into_iter().map(|((name, labels), mut samples)| {
            normalize(&mut samples);
            let mut labels: Labels = serde_json::from_str(&labels).unwrap_or_default();
            labels.insert("__name__".to_string(), name);
            (labels, samples)
        });
        let mut series: Vec<_> = series.filter(|(_, samples)| !samples.is_empty()).collect();
        series.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(series)
    }

    async fn read(
        &self,
        segment: &Segment,
        start: i64,
        end: i64,
        is_wanted: &mut impl FnMut(&str, &str) -> bool,
    ) -> Result<Vec<((String, String), Vec<Sample>)>> {
        let columns = ["metric", "labels", TIME, "end"];
        let mut batches = segment.read(Some(&columns), None).await?;
        let (mut keys, mut rows, mut offset) = (vec![], vec![], 0);
        while let Some(batch) = batches.try_next().await? {
            let (names, labels) = (strings(&batch, "metric")?, strings(&batch, "labels")?);
            let (first, last) = (numbers(&batch, TIME)?, numbers(&batch, "end")?);
            for row in 0..batch.num_rows() {
                let (name, labels) = (names.value(row), labels.value(row));
                let is_in_range = first.value(row) <= end && last.value(row) >= start;
                if is_in_range && is_wanted(name, labels) {
                    keys.push((name.to_string(), labels.to_string()));
                    rows.push(offset + row as u32);
                }
            }
            offset += batch.num_rows() as u32;
        }
        let columns = ["times", "values"];
        let mut batches = segment.read(Some(&columns), Some(&rows)).await?;
        let mut found = Vec::with_capacity(rows.len());
        while let Some(batch) = batches.try_next().await? {
            let samples = samples(&batch)?;
            found.extend((0..batch.num_rows()).map(&samples));
        }
        Ok(keys.into_iter().zip(found).collect())
    }
}

fn is_pattern(matcher: &promql_parser::label::Matcher) -> bool {
    !matches!(matcher.op, promql_parser::label::MatchOp::Equal)
}

fn overlapping(segments: &Segments, start: i64, end: i64) -> impl Iterator<Item = &Arc<Segment>> {
    let is_overlapping =
        move |segment: &&Arc<Segment>| segment.info.start <= end && segment.info.end >= start;
    segments.iter().filter(is_overlapping)
}

#[cfg(test)]
impl Chunk {
    pub fn for_test(name: &str, samples: impl Iterator<Item = Sample>) -> Self {
        Self {
            series: vec![((name.to_string(), "{}".to_string()), samples.collect())],
            descriptions: vec![],
            bytes: 0,
        }
    }
}

#[cfg(test)]
impl Chunk {
    pub fn describe_for_test(mut self, name: &str, help: &str) -> Self {
        let kind = "Gauge".to_string();
        let help = help.to_string();
        let description = Description { kind, help };
        self.descriptions.push((name.to_string(), description));
        self
    }
}

/// The body that a client would send.
#[cfg(test)]
pub fn encode_for_test(chunk: &Chunk) -> Vec<u8> {
    let timeseries = chunk.series.iter().map(|((name, labels), samples)| {
        let mut labels: Labels = serde_json::from_str(labels).unwrap();
        labels.insert("__name__".to_string(), name.clone());
        let labels = labels
            .into_iter()
            .map(|(name, value)| proto::Label { name, value });
        let samples = samples.iter().map(|(time, value)| proto::Sample {
            value: *value,
            timestamp: time / 1000,
        });
        proto::TimeSeries {
            labels: labels.collect(),
            samples: samples.collect(),
        }
    });
    let descriptions = chunk.descriptions.iter();
    let metadata = descriptions.map(|(name, description)| proto::Metadata {
        kind: KINDS.iter().position(|k| *k == description.kind).unwrap() as i32,
        name: name.clone(),
        help: description.help.clone(),
    });
    let request = proto::WriteRequest {
        timeseries: timeseries.collect(),
        metadata: metadata.collect(),
    };
    let mut encoder = snap::raw::Encoder::new();
    encoder.compress_vec(&request.encode_to_vec()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(bytes: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(bytes).unwrap()
    }

    #[test]
    fn small_requests_cannot_need_much_memory() {
        let is_refused = |bytes: &[u8]| {
            let body = compress(bytes);
            let marked = set_cluster(&body, "berlin").and_then(|body| parse_marked(&body));
            for result in [parse(&body), marked] {
                match result {
                    Err(Refused::TooLarge) => {}
                    Err(Refused::Invalid(message)) => panic!("{message}"),
                    Ok(_) => return false,
                }
            }
            true
        };
        // many short series, and one with many empty labels
        let series = b"\x0a\x0f\x0a\x0d\x0a\x08__name__\x12\x01a";
        assert!(!is_refused(&series.repeat(1000)));
        assert!(is_refused(&series.repeat(1 << 20)));
        let mut large = vec![0x0a, 0x80, 0x80, 0x80, 0x04];
        large.extend(b"\x0a\x00".repeat(4 << 20));
        assert!(is_refused(&large));
        // the limit is for what the client sent, with any login
        let long = [&b"\x2a\x80\x80\x40"[..], &b"x".repeat(1 << 20)].concat();
        assert!(!is_refused(&long.repeat(31)));
        assert!(is_refused(&long.repeat(32)));
        // what was accepted before there were limits can still be read
        let saved = parse_saved(&compress(&series.repeat(1 << 20))).unwrap();
        assert_eq!(saved.series.len(), 1 << 20);
        for bytes in [&b"\x0a\x05\x0a"[..], b"\x0a", b"\x0a\xff"] {
            assert!(matches!(parse(&compress(bytes)), Err(Refused::Invalid(_))));
        }
    }

    #[test]
    fn many_labels_cannot_need_much_memory() {
        let label = |name: String| proto::Label {
            name,
            value: "v".into(),
        };
        let body = |labels: Vec<proto::Label>| {
            let request = proto::WriteRequest {
                timeseries: vec![proto::TimeSeries {
                    labels,
                    samples: vec![],
                }],
                metadata: vec![],
            };
            let request = prost::Message::encode_to_vec(&request);
            snap::raw::Encoder::new().compress_vec(&request).unwrap()
        };
        // both the length of the new name and the number of labels are up to the client
        let names = (1..MAX_LABELS / 2).map(|n| format!("{}{CLUSTER}", "exported_".repeat(n)));
        let own = vec![label(CLUSTER.into()); MAX_LABELS / 2];
        let sent = body(names.map(label).chain(own).collect());
        let marked = set_cluster(&sent, "berlin").unwrap();
        let length = |body: &[u8]| snap::raw::decompress_len(body).unwrap();
        assert!(length(&marked) < length(&sent) + 10_000);

        // the label that the server adds does not count
        for (count, is_ok) in [(MAX_LABELS, true), (MAX_LABELS + 1, false)] {
            let sent = body((0..count).map(|n| label(format!("l{n:04}"))).collect());
            let marked = set_cluster(&sent, "berlin").and_then(|body| parse_marked(&body));
            assert_eq!((parse(&sent).is_ok(), marked.is_ok()), (is_ok, is_ok));
        }

        let empty = body(vec![proto::Label::default(); 1_000_000]);
        for refused in [set_cluster(&empty, "berlin").err(), parse(&empty).err()] {
            assert!(matches!(refused, Some(Refused::Invalid(_))));
        }
        assert!(parse_saved(&empty).is_ok());
    }
}
