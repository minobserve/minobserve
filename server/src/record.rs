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

//! Turns the JSON of a client into flat records, and those into columns.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fmt,
    sync::Arc,
};

use arrow_array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
    builder::{ArrayBuilder, BooleanBuilder, Float64Builder, Int64Builder, StringBuilder},
};
use arrow_schema::{DataType, Field, Schema};
use chrono::DateTime;
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value, value::RawValue};

use crate::clusters;

pub const TIME: &str = "_timestamp";
/// A JSON object with the fields that have no column, or whose value does not fit into it.
pub const OVERFLOW: &str = "_overflow";
/// What is left of a record that has too many fields, or fields with too long names.
const MORE: &str = "more_fields";
const MAX_RECORD_FIELDS: usize = 1000;
/// A nested field has the names of all fields around it too, which could need much memory.
const MAX_NAME: usize = 256;
/// A small value can need a hundred times as much memory as its JSON.
const MAX_VALUES: usize = 10_000;
/// What the records of one request can need in the memory.
pub const MAX_CHUNK: usize = 64 << 20;
/// The fields that a word search looks at.
pub const TEXT_FIELDS: [&str; 9] = [
    "log", "message", "msg", "content", "data", "body", "json", "error", "event",
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Int,
    Float,
    Bool,
    Text,
}

impl Kind {
    fn of(value: &Value) -> Self {
        match value {
            Value::Bool(_) => Self::Bool,
            Value::Number(number) if number.is_i64() => Self::Int,
            Value::Number(number) if number.is_f64() => Self::Float,
            _ => Self::Text,
        }
    }

    /// Whether a column of this kind can have the value.
    fn can_hold(self, value: &Value) -> bool {
        match self {
            Self::Int => value.as_i64().is_some(),
            // a large integer would lose digits
            Self::Float => value
                .as_f64()
                .is_some_and(|n| value.as_i64().is_none_or(|i| n as i64 == i)),
            Self::Bool => value.is_boolean(),
            Self::Text => value.is_string(),
        }
    }

    pub fn data_type(self) -> DataType {
        match self {
            Self::Int => DataType::Int64,
            Self::Float => DataType::Float64,
            Self::Bool => DataType::Boolean,
            Self::Text => DataType::Utf8,
        }
    }

    pub fn from_data_type(data_type: &DataType) -> Option<Self> {
        [Self::Int, Self::Float, Self::Bool, Self::Text]
            .into_iter()
            .find(|kind| kind.data_type() == *data_type)
    }
}

/// Fields with the type of their first value, in the order in which they appeared.
pub type Fields = Vec<(String, Kind)>;

/// The records of one request.
#[derive(Debug, Default, PartialEq)]
pub struct Chunk {
    /// The time in microseconds, and the other fields as JSON.
    pub rows: Vec<(i64, Box<str>)>,
    pub fields: Fields,
    pub bytes: usize,
}

/// Why a request can never be accepted as it is.
#[derive(Debug)]
pub enum Refused {
    Invalid(String),
    /// The same records in several requests are fine.
    TooLarge,
}

impl Chunk {
    /// One line per record, as the log keeps them.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.bytes);
        for (time, json) in &self.rows {
            bytes.extend_from_slice(time.to_string().as_bytes());
            bytes.push(b' ');
            bytes.extend_from_slice(json.as_bytes());
            bytes.push(b'\n');
        }
        bytes.pop();
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut builder = ChunkBuilder::default();
        for line in std::str::from_utf8(bytes).ok()?.lines() {
            let (time, json) = line.split_once(' ')?;
            builder.push(time.parse().ok()?, &serde_json::from_str(json).ok()?);
        }
        Some(builder.chunk)
    }
}

#[derive(Default)]
struct ChunkBuilder {
    chunk: Chunk,
    names: HashSet<String>,
}

impl ChunkBuilder {
    fn push(&mut self, time: i64, record: &Map<String, Value>) {
        let chunk = &mut self.chunk;
        for (name, value) in record {
            if !self.names.contains(name) {
                self.names.insert(name.clone());
                chunk.bytes += name.len() + size_of::<(String, Kind)>();
                chunk.fields.push((name.clone(), Kind::of(value)));
            }
        }
        let json = serde_json::to_string(record).unwrap_or_default();
        chunk.bytes += json.len() + size_of::<(i64, Box<str>)>();
        chunk.rows.push((time, json.into()));
    }
}

/// Hands the values of an array on one by one, since all of them together can need much memory.
struct Each<F>(F);

impl<'de, F: FnMut(&'de RawValue) -> Result<(), Refused>> Visitor<'de> for Each<F> {
    type Value = Result<(), Refused>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an array")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self::Value, A::Error> {
        while let Some(value) = seq.next_element()? {
            if let Err(refused) = self.0(value) {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                return Ok(Err(refused));
            }
        }
        Ok(Ok(()))
    }
}

/// The fields of an object, or nothing if there are too many.
struct Entries<'a>(Option<Vec<(String, &'a RawValue)>>);

impl<'de: 'a, 'a> Deserialize<'de> for Entries<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(EntriesVisitor)
    }
}

struct EntriesVisitor;

impl<'de> Visitor<'de> for EntriesVisitor {
    type Value = Entries<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries = vec![];
        while let Some(entry) = map.next_entry()? {
            entries.push(entry);
            if entries.len() > MAX_RECORD_FIELDS {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                return Ok(Entries(None));
            }
        }
        Ok(Entries(Some(entries)))
    }
}

/// At least as many as the values in the JSON.
fn count_values(json: &str) -> usize {
    let (mut count, mut is_text, mut is_escaped) = (1, false, false);
    for byte in json.bytes() {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' => is_escaped = true,
            b'"' => is_text = !is_text,
            b',' | b'[' | b'{' if !is_text => count += 1,
            _ => {}
        }
    }
    count
}

/// Reads a record, or nothing if it is no object. What has too many values stays JSON text.
fn read(json: &str) -> Option<Map<String, Value>> {
    if !json.starts_with('{') {
        return None;
    }
    if count_values(json) <= MAX_VALUES
        && let Ok(record) = serde_json::from_str(json)
    {
        return Some(record);
    }
    let entries = serde_json::from_str(json).unwrap_or(Entries(None));
    let Some(entries) = entries.0 else {
        return Some(Map::from_iter([("message".to_string(), json.into())]));
    };
    let mut left = MAX_VALUES;
    let entries = entries.into_iter().map(|(name, value)| {
        let (json, count) = (value.get(), count_values(value.get()));
        // a single value needs no more memory than its text, and can be a label or the time
        let count = if count == 1 { 0 } else { count };
        if count <= left
            && let Ok(value) = serde_json::from_str(json)
        {
            left -= count;
            return (name, value);
        }
        (name, json.into())
    });
    Some(entries.collect())
}

/// Reads an array of records, one record, or one record per line. Returns how many of them were
/// no JSON objects. The records are marked as those of `cluster`, if there is one.
pub fn parse(body: &[u8], now: i64, cluster: Option<&str>) -> Result<(Chunk, usize), Refused> {
    let mut builder = ChunkBuilder::default();
    let mut failed = 0;
    let mut add = |json: &RawValue| {
        let Some(record) = read(json.get()) else {
            failed += 1;
            return Ok(());
        };
        let time = [TIME, "@timestamp", "timestamp"]
            .iter()
            .find_map(|name| time(record.get(*name)?));
        let mut flat = flatten(record);
        flat.remove(TIME);
        // after the names have their final form, so that no other spelling remains
        if let Some(cluster) = cluster {
            clusters::set_field(&mut flat, cluster);
        }
        builder.push(time.unwrap_or(now), &flat);
        match builder.chunk.bytes > MAX_CHUNK {
            true => Err(Refused::TooLarge),
            false => Ok(()),
        }
    };
    let invalid = |e| Refused::Invalid(format!("The body is not valid JSON: {e}"));
    for value in serde_json::Deserializer::from_slice(body).into_iter::<&RawValue>() {
        let value = value.map_err(invalid)?;
        match value.get().starts_with('[') {
            true => serde_json::Deserializer::from_str(value.get())
                .deserialize_seq(Each(&mut add))
                .map_err(invalid)??,
            false => add(value)?,
        }
    }
    Ok((builder.chunk, failed))
}

/// Microseconds since 1970, of a number in any usual unit or of an RFC 3339 text.
fn time(value: &Value) -> Option<i64> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => match DateTime::parse_from_rfc3339(text) {
            Ok(time) => return Some(time.timestamp_micros()),
            Err(_) => text.parse().ok()?,
        },
        _ => return None,
    };
    let exact = value.as_i64();
    Some(match number {
        n if n <= 0.0 || !n.is_finite() => return None,
        n if n < 1e11 => (n * 1e6) as i64,
        n if n < 1e14 => (n * 1e3) as i64,
        n if n < 1e17 => exact.unwrap_or(n as i64),
        n => exact.unwrap_or(n as i64) / 1000,
    })
}

/// The form that the name of a field gets.
pub fn clean_field(name: &str) -> String {
    let chars = name.chars();
    let chars = chars.map(|c| if c.is_alphanumeric() { c } else { '_' });
    chars.flat_map(char::to_lowercase).collect()
}

/// Gives each nested value a field of its own, within limits. Beyond them, objects stay JSON text,
/// and other values are together in the field [`MORE`].
fn flatten(record: Map<String, Value>) -> Map<String, Value> {
    let mut flat = Flat {
        fields: Map::new(),
        more: Map::new(),
        left: MAX_RECORD_FIELDS.saturating_sub(record.len()),
    };
    let mut own: Vec<_> = record.into_iter().collect();
    // the first field with a name keeps it, which is the one that already has its final form
    own.sort_by_key(|(name, value)| (value.is_object(), clean_field(name) != *name));
    let more = own.split_off(own.len().min(MAX_RECORD_FIELDS));
    flat.more.extend(more);
    flat.add("", own);
    let Flat {
        mut fields, more, ..
    } = flat;
    if !more.is_empty() {
        let mut name = MORE.to_string();
        while fields.contains_key(&name) {
            name.push('_');
        }
        fields.insert(name, Value::Object(more).to_string().into());
    }
    fields
}

struct Flat {
    fields: Map<String, Value>,
    more: Map<String, Value>,
    /// How many fields nested values can still add.
    left: usize,
}

impl Flat {
    fn add(&mut self, prefix: &str, record: impl IntoIterator<Item = (String, Value)>) {
        for (name, value) in record {
            let mut name = clean_field(&name);
            if !prefix.is_empty() {
                name = format!("{prefix}_{name}");
            }
            if name == OVERFLOW || name.is_empty() {
                name.push('_');
            }
            let is_short = name.len() <= MAX_NAME;
            let value = match value {
                Value::Null => continue,
                Value::Object(nested) if is_short && nested.len() <= self.left => {
                    self.left -= nested.len();
                    self.add(&name, nested);
                    continue;
                }
                Value::Object(_) | Value::Array(_) => value.to_string().into(),
                value => value,
            };
            let second = format!("{name}_");
            let mut names = [name.clone(), second].into_iter();
            match names.find(|name| is_short && !self.fields.contains_key(name)) {
                Some(name) => self.fields.insert(name, value),
                None if self.more.contains_key(&name) => {
                    let number = self.more.len();
                    self.more.insert(format!("{name} {number}"), value)
                }
                None => self.more.insert(name, value),
            };
        }
    }
}

enum Builder {
    Int(Int64Builder),
    Float(Float64Builder),
    Bool(BooleanBuilder),
    Text(StringBuilder),
}

impl Builder {
    fn new(kind: Kind) -> Self {
        match kind {
            Kind::Int => Self::Int(Int64Builder::new()),
            Kind::Float => Self::Float(Float64Builder::new()),
            Kind::Bool => Self::Bool(BooleanBuilder::new()),
            Kind::Text => Self::Text(StringBuilder::new()),
        }
    }

    fn append(&mut self, value: &Value) {
        match self {
            Self::Int(column) => column.append_option(value.as_i64()),
            Self::Float(column) => column.append_option(value.as_f64()),
            Self::Bool(column) => column.append_option(value.as_bool()),
            Self::Text(column) => column.append_option(value.as_str()),
        }
    }

    /// Adds missing values until there are as many as `rows`.
    fn fill(&mut self, rows: usize) {
        match self {
            Self::Int(column) => column.append_nulls(rows - column.len()),
            Self::Float(column) => column.append_nulls(rows - column.len()),
            Self::Bool(column) => column.append_nulls(rows - column.len()),
            Self::Text(column) => column.append_nulls(rows - column.len()),
        }
    }

    fn finish(self) -> ArrayRef {
        match self {
            Self::Int(mut column) => Arc::new(column.finish()),
            Self::Float(mut column) => Arc::new(column.finish()),
            Self::Bool(mut column) => Arc::new(column.finish()),
            Self::Text(mut column) => Arc::new(column.finish()),
        }
    }
}

fn is_empty(array: &ArrayRef) -> bool {
    array.null_count() == array.len()
}

/// The records as columns, without those that would be empty. `only` limits the columns.
pub fn to_batch<'a>(
    rows: impl IntoIterator<Item = (i64, &'a str)>,
    fields: &Fields,
    only: Option<&[String]>,
) -> RecordBatch {
    let mut columns = to_columns(rows, fields, only);
    columns.retain(|(name, array)| *name == TIME || !is_empty(array));
    batch_of(columns)
}

/// The columns that some records need, which is known before they are in the memory.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Used {
    fields: Fields,
    overflow: bool,
}

impl Used {
    pub fn by<'a>(rows: impl IntoIterator<Item = &'a str>, fields: &Fields) -> Self {
        let index = by_name(fields);
        let mut is_used = vec![false; fields.len()];
        let mut overflow = false;
        for json in rows {
            let record: Map<String, Value> = serde_json::from_str(json).unwrap_or_default();
            for (name, value) in &record {
                match index.get(name.as_str()) {
                    Some(index) if fields[*index].1.can_hold(value) => is_used[*index] = true,
                    _ => overflow = true,
                }
            }
        }
        let used = fields.iter().zip(is_used).filter(|(_, is_used)| *is_used);
        Self {
            fields: used.map(|(field, _)| field.clone()).collect(),
            overflow,
        }
    }

    pub fn names(&self) -> Vec<&str> {
        let names = self.fields.iter().map(|(name, _)| name.as_str());
        let all = [TIME].into_iter().chain(names);
        all.chain(self.overflow.then_some(OVERFLOW)).collect()
    }

    /// Some of the records, always with the same columns.
    pub fn to_batch<'a>(&self, rows: impl IntoIterator<Item = (i64, &'a str)>) -> RecordBatch {
        let mut columns = to_columns(rows, &self.fields, None);
        columns.retain(|(name, _)| *name != OVERFLOW || self.overflow);
        batch_of(columns)
    }
}

fn by_name(fields: &Fields) -> BTreeMap<&str, usize> {
    let names = fields.iter().enumerate();
    names
        .map(|(index, (name, _))| (name.as_str(), index))
        .collect()
}

/// A value for each of the records, also if all are missing.
fn to_columns<'a, 'f>(
    rows: impl IntoIterator<Item = (i64, &'a str)>,
    fields: &'f Fields,
    only: Option<&[String]>,
) -> Vec<(&'f str, ArrayRef)> {
    let is_wanted = |name: &str| only.is_none_or(|only| only.iter().any(|o| o == name));
    let index = by_name(fields);
    let mut columns: Vec<Option<Builder>> = fields
        .iter()
        .map(|(name, kind)| is_wanted(name).then(|| Builder::new(*kind)))
        .collect();
    let mut times = Int64Builder::new();
    let mut overflow = StringBuilder::new();
    for (row, (time, json)) in rows.into_iter().enumerate() {
        let mut record: Map<String, Value> = serde_json::from_str(json).unwrap_or_default();
        times.append_value(time);
        // what is left has no column, or a value that does not fit into it
        record.retain(|name, value| {
            let Some(index) = index.get(name.as_str()) else {
                return is_wanted(name);
            };
            let Some(column) = &mut columns[*index] else {
                return false;
            };
            let has_place = fields[*index].1.can_hold(value);
            if has_place {
                column.fill(row);
                column.append(value);
            }
            !has_place
        });
        let rest = (!record.is_empty()).then(|| Value::Object(record).to_string());
        overflow.append_option(rest);
    }
    let times = times.finish();
    let named = fields
        .iter()
        .zip(columns)
        .filter_map(|((name, _), column)| {
            let mut column = column?;
            column.fill(times.len());
            Some((name.as_str(), column.finish()))
        });
    let named: Vec<_> = named.collect();
    let mut arrays = vec![(TIME, Arc::new(times) as ArrayRef)];
    arrays.extend(named);
    arrays.push((OVERFLOW, Arc::new(overflow.finish())));
    arrays
}

fn batch_of(arrays: Vec<(&str, ArrayRef)>) -> RecordBatch {
    let schema = arrays
        .iter()
        .map(|(name, array)| Field::new(*name, array.data_type().clone(), *name != TIME));
    let schema = Arc::new(Schema::new(schema.collect::<Vec<_>>()));
    let arrays = arrays.into_iter().map(|(_, array)| array).collect();
    RecordBatch::try_new(schema, arrays).expect("the columns have equal lengths")
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cell<'a> {
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(Cow<'a, str>),
}

impl<'a> Cell<'a> {
    pub fn from_json(value: &'a Value) -> Option<Self> {
        Some(match value {
            Value::Number(number) => Self::Int(number.as_i64()?),
            Value::Bool(flag) => Self::Bool(*flag),
            Value::String(text) => Self::Text(text.into()),
            _ => return None,
        })
    }

    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Int(number) => number.to_string().into(),
            Self::Float(number) => number.to_string().into(),
            Self::Bool(flag) => flag.to_string().into(),
            Self::Text(text) => text.as_ref().into(),
        }
    }

    pub fn json(self) -> Value {
        match self {
            Self::Int(number) => number.into(),
            Self::Float(number) => number.into(),
            Self::Bool(flag) => flag.into(),
            Self::Text(text) => text.into(),
        }
    }
}

pub enum Column<'a> {
    Int(&'a Int64Array),
    Float(&'a Float64Array),
    Bool(&'a BooleanArray),
    Text(&'a StringArray),
}

impl<'a> Column<'a> {
    fn new(array: &'a ArrayRef) -> Option<Self> {
        let array = array.as_any();
        None.or_else(|| array.downcast_ref().map(Self::Int))
            .or_else(|| array.downcast_ref().map(Self::Float))
            .or_else(|| array.downcast_ref().map(Self::Bool))
            .or_else(|| array.downcast_ref().map(Self::Text))
    }

    pub fn get(&self, row: usize) -> Option<Cell<'a>> {
        match self {
            Self::Int(array) => array.is_valid(row).then(|| Cell::Int(array.value(row))),
            Self::Float(array) => array.is_valid(row).then(|| Cell::Float(array.value(row))),
            Self::Bool(array) => array.is_valid(row).then(|| Cell::Bool(array.value(row))),
            Self::Text(array) => array
                .is_valid(row)
                .then(|| Cell::Text(array.value(row).into())),
        }
    }
}

/// Reads records from a batch that [`to_batch`] made, also after it was in a file.
pub struct Reader<'a> {
    columns: BTreeMap<&'a str, Column<'a>>,
    overflow: Option<&'a StringArray>,
}

impl<'a> Reader<'a> {
    pub fn new(batch: &'a RecordBatch) -> Self {
        let schema = batch.schema_ref();
        let named = schema.fields().iter().zip(batch.columns());
        let columns = named.filter(|(field, _)| field.name() != OVERFLOW);
        let columns =
            columns.filter_map(|(field, array)| Some((field.name().as_str(), Column::new(array)?)));
        Self {
            columns: columns.collect(),
            overflow: batch
                .column_by_name(OVERFLOW)
                .and_then(|array| array.as_any().downcast_ref()),
        }
    }

    pub fn column(&self, name: &str) -> Option<&Column<'a>> {
        self.columns.get(name)
    }

    fn overflow(&self, row: usize) -> Option<Map<String, Value>> {
        let overflow = self.overflow.filter(|array| array.is_valid(row))?;
        serde_json::from_str(overflow.value(row)).ok()
    }

    pub fn get(&self, field: &str, row: usize) -> Option<Cell<'a>> {
        let column = self.column(field).and_then(|column| column.get(row));
        column.or_else(|| {
            Some(match self.overflow(row)?.remove(field)? {
                Value::Number(number) => match number.as_i64() {
                    Some(number) => Cell::Int(number),
                    None => Cell::Float(number.as_f64()?),
                },
                Value::Bool(flag) => Cell::Bool(flag),
                Value::String(text) => Cell::Text(text.into()),
                _ => return None,
            })
        })
    }

    /// The texts of a record that a word search looks at.
    pub fn texts(&self, row: usize) -> impl Iterator<Item = Cow<'a, str>> {
        TEXT_FIELDS
            .into_iter()
            .filter_map(move |field| match self.get(field, row) {
                Some(Cell::Text(text)) => Some(text),
                _ => None,
            })
    }

    pub fn record(&self, row: usize) -> Map<String, Value> {
        let columns = self.columns.iter();
        let mut record: Map<String, Value> = columns
            .filter_map(|(name, column)| Some((name.to_string(), column.get(row)?.json())))
            .collect();
        record.extend(self.overflow(row).unwrap_or_default());
        record
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn records(batch: &RecordBatch) -> Vec<Value> {
        let reader = Reader::new(batch);
        let rows = 0..batch.num_rows();
        rows.map(|row| Value::Object(reader.record(row))).collect()
    }

    fn batch(chunk: &Chunk, only: Option<&[String]>) -> RecordBatch {
        let rows = chunk.rows.iter().map(|(time, json)| (*time, &**json));
        to_batch(rows, &chunk.fields, only)
    }

    #[test]
    fn a_batch_of_some_records_has_the_columns_of_all() {
        let body =
            br#"[{"a":1},{"a":"x","b":2.5},{"c":true},{"c":"no"},{"d":9007199254740993},{"a":2}]"#;
        let (chunk, _) = parse(body, 5, None).unwrap();
        let mut fields = chunk.fields.clone();
        fields.push(("none".to_string(), Kind::Text));
        // in this column an integer would lose digits
        fields.iter_mut().find(|(name, _)| name == "d").unwrap().1 = Kind::Float;
        let used = Used::by(chunk.rows.iter().map(|(_, json)| &**json), &fields);
        assert_eq!(used.names(), [TIME, "a", "b", "c", OVERFLOW]);
        let parts = chunk.rows.iter().map(|(time, json)| {
            let part = used.to_batch([(*time, &**json)]);
            assert_eq!(part.num_columns(), 5);
            records(&part).remove(0)
        });
        let whole = batch(&chunk, None);
        assert_eq!(parts.collect::<Vec<_>>(), records(&whole));
        let rows = chunk.rows[..1].iter().map(|(time, json)| (*time, &**json));
        assert_eq!(Used::by(["{}"], &fields).to_batch(rows).num_columns(), 1);
    }

    #[test]
    fn records_keep_their_values() {
        let body =
            br#"[{"_timestamp":1700000000000000,"A-b":{"C":1,"d":[1,"x"]},"n":null,"code":5},
            {"_timestamp":1700000000000001,"code":"x","_overflow":true,"big":18446744073709551615},
            {"_timestamp":1700000000000002,"code":7.5}, 3]"#;
        let (chunk, failed) = parse(body, 0, None).unwrap();
        assert_eq!(failed, 1);
        let batch = batch(&chunk, None);
        assert_eq!(batch.column_by_name("code").unwrap().null_count(), 2);
        assert_eq!(
            records(&batch),
            [
                json!({"_timestamp":1700000000000000i64,"a_b_c":1,"a_b_d":"[1,\"x\"]","code":5}),
                json!({"_timestamp":1700000000000001i64,"code":"x","_overflow_":true,"big":18446744073709551615u64}),
                json!({"_timestamp":1700000000000002i64,"code":7.5}),
            ]
        );
        assert_eq!(Chunk::decode(&chunk.encode()).unwrap(), chunk);
        assert!(parse(b"{\"a\":", 0, None).is_err());
    }

    #[test]
    fn a_nested_record_stays_small() {
        let depth = 120;
        let deep = format!("{}1{}", r#"{"abcdefgh":"#.repeat(depth), "}".repeat(depth));
        let wide = |count: usize| {
            let fields: Vec<String> = (0..count).map(|n| format!(r#""f{n}":{n}"#)).collect();
            format!("{{{}}}", fields.join(","))
        };
        let long = "n".repeat(5000);
        let body = format!(
            r#"{{"a":{deep},"b":{},"c":{},"d":{},"{long}":7,"file":"x"}}"#,
            wide(900),
            wide(900),
            wide(20_000),
        );
        let (chunk, failed) = parse(body.as_bytes(), 0, None).unwrap();
        assert_eq!((chunk.rows.len(), failed), (1, 0));
        let record: Map<String, Value> = serde_json::from_str(&chunk.rows[0].1).unwrap();
        assert!(record.len() <= MAX_RECORD_FIELDS);
        assert!(record.keys().all(|name| name.len() <= MAX_NAME + 100));
        assert!(chunk.bytes < 3 * body.len(), "{}", chunk.bytes);
        // nothing is lost
        assert_eq!(record["file"], "x");
        assert_eq!(record["b_f899"], 899);
        assert_eq!(record["c"], Value::from(sorted(&wide(900))));
        assert_eq!(record["d"], Value::from(wide(20_000)));
        let more: Map<String, Value> =
            serde_json::from_str(record[MORE].as_str().unwrap()).unwrap();
        assert_eq!((more.len(), &more[&long]), (2, &7.into()));
        let (name, rest) = more.iter().next().unwrap();
        let levels = name.matches("abcdefgh").count();
        let rest = rest.as_str().unwrap();
        assert_eq!(levels + rest.matches("abcdefgh").count(), depth);
    }

    fn sorted(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap().to_string()
    }

    #[test]
    fn a_record_with_too_many_fields_keeps_them_all() {
        let fields: Vec<String> = (0..3000).map(|n| format!(r#""f{n:04}":{n}"#)).collect();
        let body = format!("{{{}}}", fields.join(","));
        let (chunk, _) = parse(body.as_bytes(), 0, Some("berlin")).unwrap();
        let record: Map<String, Value> = serde_json::from_str(&chunk.rows[0].1).unwrap();
        assert_eq!(record.len(), MAX_RECORD_FIELDS + 2);
        assert_eq!(record["cluster"], "berlin");
        let more: Map<String, Value> =
            serde_json::from_str(record[MORE].as_str().unwrap()).unwrap();
        assert_eq!(more.len(), 2000);
        assert_eq!(more["f2999"], 2999);
        // what comes after a large value is still found
        let body = format!(
            r#"{{"a":[0{}],"node":"n1","_timestamp":1700000000}}"#,
            ",0".repeat(9998)
        );
        let (chunk, _) = parse(body.as_bytes(), 0, None).unwrap();
        let record: Map<String, Value> = serde_json::from_str(&chunk.rows[0].1).unwrap();
        assert_eq!(
            (chunk.rows[0].0, &record["node"]),
            (1_700_000_000_000_000, &"n1".into())
        );
        // even the names alone would need much memory
        let fields: Vec<String> = (0..20_000).map(|n| format!(r#""f{n}":{n}"#)).collect();
        let body = format!("{{{}}}", fields.join(","));
        let (chunk, _) = parse(body.as_bytes(), 0, None).unwrap();
        let record: Map<String, Value> = serde_json::from_str(&chunk.rows[0].1).unwrap();
        assert_eq!(record["message"], body);
    }

    #[test]
    fn a_nested_or_misspelt_name_does_not_replace_a_field() {
        let fields = |json: &str| Value::Object(flatten(serde_json::from_str(json).unwrap()));
        let nested = fields(r#"{"a":{"b":"nested"},"a_b":"own"}"#);
        assert_eq!(nested, json!({"a_b": "own", "a_b_": "nested"}));
        let many = fields(r#"{"A_b":1,"a_b":"own","a~b":22,"a-b":33}"#);
        assert_eq!((&many["a_b"], &many["a_b_"]), (&json!("own"), &json!(1)));
        let more = many[MORE].as_str().unwrap();
        assert!(more.contains("22") && more.contains("33"));
    }

    #[test]
    fn small_requests_cannot_need_much_memory() {
        let body = format!("[{}{{}}]", "{},".repeat(5_000_000));
        let result = parse(body.as_bytes(), 0, None);
        assert!(matches!(result, Err(Refused::TooLarge)));
        // what is no record needs none at all
        let body = format!("[{}0]", "0,".repeat(5_000_000));
        assert_eq!(parse(body.as_bytes(), 0, None).unwrap().1, 5_000_001);
        // deeper than the JSON library reads
        let body = format!(r#"{{"a":{}{},"b":1}}"#, "[".repeat(9000), "]".repeat(9000));
        let (chunk, _) = parse(body.as_bytes(), 0, None).unwrap();
        assert!(chunk.rows[0].1.ends_with(r#"","b":1}"#));
        assert!(parse(br#"[{"a":1},{"b"}]"#, 0, None).is_err());
        assert!(parse(br#"[{"a":1}"#, 0, None).is_err());
    }

    #[test]
    fn a_projection_finds_values_that_do_not_fit() {
        let (chunk, _) = parse(b"{\"a\":1,\"b\":2}\n{\"a\":\"x\",\"b\":\"y\"}", 9, None).unwrap();
        let batch = batch(&chunk, Some(&["a".to_string()]));
        assert_eq!(
            records(&batch),
            [
                json!({"_timestamp":9,"a":1}),
                json!({"_timestamp":9,"a":"x"})
            ]
        );
    }

    #[test]
    fn times_in_all_units() {
        for text in [
            r#"{"_timestamp":1700000000}"#,
            r#"{"@timestamp":1700000000000}"#,
            r#"{"_timestamp":1700000000000000}"#,
            r#"{"_timestamp":1700000000000000000}"#,
            r#"{"timestamp":"2023-11-14T22:13:20Z"}"#,
            r#"{"_timestamp":"1700000000"}"#,
        ] {
            let chunk = parse(text.as_bytes(), 5, None).unwrap().0;
            assert_eq!(chunk.rows[0].0, 1_700_000_000_000_000, "{text}");
        }
        assert_eq!(
            parse(b"{\"timestamp\":\"soon\"}", 5, None).unwrap().0.rows[0].0,
            5
        );
    }
}
