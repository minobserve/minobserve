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

//! One log stream: records in memory, which the write-ahead log protects, and a Lance table.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Range,
    sync::{Arc, Mutex, RwLock},
};

use arrow_array::{RecordBatch, new_null_array};
use arrow_schema::{DataType, Field, Schema as ArrowSchema};
use futures::{StreamExt, TryStreamExt, stream};
use lance_core::{Result, datatypes::Schema};
use serde::{Deserialize, Serialize};

use crate::{
    budget::{Budget, Charges, STREAM},
    engine::now,
    files::{BATCH_ROWS, Files},
    index::{self, Words},
    record::{
        Chunk, Fields, Kind, OVERFLOW, Reader, TEXT_FIELDS, TIME, Used, clean_field, to_batch,
    },
    summary::Summary,
    table::{Change, Info, Segment, Segments, Table, merged_info},
    words::{self, each_word},
};

/// The fields after these many have no column of their own.
const MAX_FIELDS: usize = 200;
const MAX_NAMES: usize = 1000;
const EXTRA_FIELDS: &str = "edge.extra_fields";
const NAMES: &str = "edge.names";
/// Reading all rows of a smaller segment takes less time than opening an index.
const MIN_INDEXED: u64 = 1 << 20;
const BATCH_BYTES: usize = 8 << 20;
/// Fewer values in all columns become one batch, which saves reading the records twice.
const MAX_VALUES: usize = if cfg!(test) { 1 << 16 } else { 2 << 20 };
/// A record can have a text of many megabytes.
const TEXT_PART: usize = 256 << 10;

pub type Chunks = Arc<Vec<Arc<Chunk>>>;

/// What the table keeps about the names of its fields.
#[derive(Default, Deserialize, Serialize)]
struct Names {
    /// Whether there are others that had no room.
    has_more: bool,
    /// The room that they take, by cluster.
    bytes: BTreeMap<String, usize>,
}

struct State {
    active: Chunks,
    /// On its way to a segment, with the last file of the log that has any of it.
    frozen: Option<(Chunks, u64)>,
    fields: Arc<Fields>,
    /// Names of fields that have no column.
    extra: BTreeSet<String>,
    /// Whether there are others that had no room.
    has_more: bool,
    charges: Charges,
}

/// Whether it looks like `trace:id` or `app.kubernetes.io/name`, and not like an address or a path.
fn is_key(name: &str) -> bool {
    let is_word = |text: &str| {
        let is_part = |c: char| c.is_alphanumeric() || "_.-@".contains(c);
        text.starts_with(char::is_alphanumeric) && text.chars().all(is_part)
    };
    match name.split_once('/') {
        // a label of Kubernetes, whose first part is a domain
        Some((domain, rest)) => domain.contains('.') && is_word(domain) && is_word(rest),
        None => name.split(':').count() <= 2 && name.split(':').all(is_word),
    }
}

/// About what the field needs in the memory if it has a column.
fn column_size(name: &str) -> usize {
    800 + 4 * name.len()
}

/// The same without a column.
fn name_size(name: &str) -> usize {
    100 + 2 * name.len()
}

impl State {
    fn has_field(&self, name: &str) -> bool {
        self.fields.iter().any(|(field, _)| field == name) || self.extra.contains(name)
    }

    fn knows_all(&self) -> bool {
        self.extra.len() < MAX_NAMES && !self.has_more
    }

    fn add_field(&mut self, cluster: &str, name: &str, kind: Kind) {
        if self.has_field(name) {
            return;
        }
        if self.fields.len() < MAX_FIELDS && self.charges.take(cluster, column_size(name)) {
            Arc::make_mut(&mut self.fields).push((name.to_string(), kind));
        } else if self.extra.len() < MAX_NAMES && self.charges.take(cluster, name_size(name)) {
            self.extra.insert(name.to_string());
        } else {
            self.has_more = true;
        }
    }
}

pub struct Logs {
    pub org: String,
    pub name: String,
    pub table: Table,
    state: RwLock<State>,
    /// The frozen records in a segment that is not committed yet.
    written: Mutex<Option<Arc<Segment>>>,
}

/// Everything that is in the stream at one moment.
pub struct Snapshot {
    pub chunks: Vec<Arc<Chunk>>,
    pub fields: Arc<Fields>,
    pub segments: Segments,
}

/// The time of a record, its chunk, and its row there.
type Place = (i64, u32, u32);

fn json_of<'a>(chunks: &'a Chunks, (_, chunk, row): &Place) -> &'a str {
    &chunks[*chunk as usize].rows[*row as usize].1
}

/// Neighbours that go into one batch. It has more than [`BATCH_BYTES`] only if it is one record.
fn split<T>(rows: &[T], size: impl Fn(&T) -> usize) -> Vec<Range<usize>> {
    let (mut parts, mut start, mut bytes) = (vec![], 0, 0);
    for (index, row) in rows.iter().enumerate() {
        let size = size(row);
        let is_full = index - start == BATCH_ROWS || bytes + size > BATCH_BYTES;
        if is_full && index > start {
            parts.push(start..index);
            (start, bytes) = (index, 0);
        }
        bytes += size;
    }
    if start < rows.len() {
        parts.push(start..rows.len());
    }
    parts
}

/// The names of the columns, and the records with these.
type Columns = (Vec<String>, Box<dyn Iterator<Item = RecordBatch> + Send>);

fn to_slices(chunks: &Chunks, rows: &[Place], fields: &Fields) -> Columns {
    let rows = rows.iter().map(|place| (place.0, json_of(chunks, place)));
    let batch = to_batch(rows, fields, None);
    let names = batch.schema_ref().fields().iter();
    let names = names.map(|field| field.name().clone()).collect();
    let starts = (0..batch.num_rows()).step_by(BATCH_ROWS);
    let slices =
        starts.map(move |start| batch.slice(start, BATCH_ROWS.min(batch.num_rows() - start)));
    (names, Box::new(slices))
}

/// An empty record takes a place in each column, so this makes only one batch at a time.
fn to_batches(chunks: Chunks, rows: Vec<Place>, fields: &Fields) -> Columns {
    let used = Used::by(rows.iter().map(|place| json_of(&chunks, place)), fields);
    let names = used.names().into_iter().map(String::from).collect();
    let parts = split(&rows, |place| json_of(&chunks, place).len()).into_iter();
    let batches = parts.map(move |part| {
        let rows = rows[part].iter();
        used.to_batch(rows.map(|place| (place.0, json_of(&chunks, place))))
    });
    (names, Box::new(batches))
}

fn base_schema() -> Result<Schema> {
    Schema::try_from(&ArrowSchema::new(vec![
        Field::new(TIME, DataType::Int64, false),
        Field::new(OVERFLOW, DataType::Utf8, true),
    ]))
}

fn add_index(
    segment: &mut Segment,
    mut summary: Summary,
    (size, words): (u64, Words),
) -> Result<()> {
    segment.info.index_bytes = size;
    summary.first_words = words.first;
    segment.add_summary(&summary, &words.hashes)
}

impl Logs {
    pub async fn open(org: &str, name: &str, files: Files, budget: &Arc<Budget>) -> Result<Self> {
        let table = Table::open(files).await?;
        let mut fields = vec![];
        for field in table.schema().iter().flat_map(|schema| &schema.fields) {
            let is_own = field.name == TIME || field.name == OVERFLOW;
            let kind = Kind::from_data_type(&field.data_type()).filter(|_| !is_own);
            fields.extend(kind.map(|kind| (field.name.clone(), kind)));
        }
        let extra = table.metadata(EXTRA_FIELDS);
        let mut extra: BTreeSet<String> = serde_json::from_str(extra.as_deref().unwrap_or("[]"))?;
        let mut charges = Charges::new(budget);
        let mut has_more = false;
        match table.metadata(NAMES) {
            Some(names) => {
                let names: Names = serde_json::from_str(&names)?;
                has_more = names.has_more;
                for (cluster, bytes) in &names.bytes {
                    charges.add(cluster, *bytes);
                }
            }
            // an older version had no limit, and did not say from where the names came
            None if !table.is_new() => {
                let columns = fields.iter().map(|(name, _)| column_size(name));
                charges.add("", STREAM + columns.sum::<usize>());
                extra.retain(|name| {
                    charges.take("", name_size(name)) || {
                        has_more = true;
                        false
                    }
                });
            }
            None => {}
        }
        let state = State {
            active: Chunks::default(),
            frozen: None,
            fields: Arc::new(fields),
            extra,
            has_more,
            charges,
        };
        Ok(Self {
            org: org.to_string(),
            name: name.to_string(),
            table,
            state: RwLock::new(state),
            written: Mutex::default(),
        })
    }

    /// What the stream takes of the budget.
    pub fn with_charges<T>(&self, f: impl FnOnce(&mut Charges) -> T) -> T {
        f(&mut self.state.write().unwrap().charges)
    }

    /// Whether nothing is left of it.
    pub fn is_empty(&self) -> bool {
        let state = self.state.read().unwrap();
        state.active.is_empty() && state.frozen.is_none() && self.table.is_empty()
    }

    /// Makes records visible that are in the write-ahead log.
    pub fn apply(&self, cluster: &str, chunk: Chunk) {
        let mut state = self.state.write().unwrap();
        for (name, kind) in &chunk.fields {
            if state.fields.len() >= MAX_FIELDS && state.extra.len() >= MAX_NAMES {
                break;
            }
            state.add_field(cluster, name, *kind);
        }
        Arc::make_mut(&mut state.active).push(Arc::new(chunk));
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.read().unwrap();
        let frozen = state.frozen.iter().flat_map(|(chunks, _)| chunks.iter());
        Snapshot {
            chunks: frozen.chain(state.active.iter()).cloned().collect(),
            fields: state.fields.clone(),
            segments: self.table.segments(),
        }
    }

    pub fn fields(&self) -> (Arc<Fields>, BTreeSet<String>) {
        let state = self.state.read().unwrap();
        (state.fields.clone(), state.extra.clone())
    }

    /// Whether no record has the field. Beyond so many names, the server does not know it.
    pub fn is_missing(&self, name: &str) -> bool {
        let state = self.state.read().unwrap();
        !state.has_field(name) && state.knows_all()
    }

    /// The name of the field here, which may have been changed since the client sent it.
    pub fn field_name(&self, name: &str) -> Option<String> {
        let state = self.state.read().unwrap();
        let mut names = [name.to_string(), clean_field(name)].into_iter();
        let known = names.find(|name| state.has_field(name));
        // with too many names to know them all, it may be one if it looks like one
        let may_be = !state.knows_all() && is_key(name);
        known.or_else(|| may_be.then(|| clean_field(name)))
    }

    pub fn freeze(&self, through: u64) {
        let mut state = self.state.write().unwrap();
        if !state.active.is_empty() {
            assert!(state.frozen.is_none(), "the last flush has not finished");
            state.frozen = Some((std::mem::take(&mut state.active), through));
        }
    }

    /// The schema of the table with a column for each field so far.
    fn schema(&self, fields: &Fields) -> Result<Schema> {
        let mut schema = match self.table.schema() {
            Some(schema) => schema,
            None => base_schema()?,
        };
        for (name, kind) in fields {
            if schema.field(name).is_none() {
                let field = Field::new(name, kind.data_type(), true);
                schema.fields.push((&field).try_into()?);
            }
        }
        schema.set_field_id(None);
        Ok(schema)
    }

    /// Writes the frozen records to a segment, and returns how many bytes of memory that frees.
    /// After an error it can be called again.
    pub async fn flush(&self) -> Result<usize> {
        let (chunks, through, fields, extra, names) = {
            let state = self.state.read().unwrap();
            let Some((chunks, through)) = &state.frozen else {
                return Ok(0);
            };
            let extra = serde_json::to_string(&state.extra)?;
            let names = Names {
                has_more: state.has_more,
                bytes: state.charges.bytes().clone().into_iter().collect(),
            };
            let names = serde_json::to_string(&names)?;
            (chunks.clone(), *through, state.fields.clone(), extra, names)
        };
        let bytes = chunks.iter().map(|chunk| chunk.bytes).sum();
        let schema = self.schema(&fields)?;
        let written = self.written.lock().unwrap().take();
        let segment = match written {
            Some(segment) => segment,
            None => Arc::new(self.write(&chunks, &fields, &schema, bytes).await?),
        };
        let metadata = [
            Table::flushed_entry(through),
            (EXTRA_FIELDS.to_string(), extra),
            (NAMES.to_string(), names),
        ];
        let change = Change {
            schema,
            remove: vec![],
            add: Some(segment.clone()),
            metadata: HashMap::from(metadata),
        };
        match self.table.commit(change).await {
            Ok(segments) => {
                // in one step, so that no search sees the records twice or not at all
                let mut state = self.state.write().unwrap();
                state.frozen = None;
                self.table.publish(segments);
                Ok(bytes)
            }
            Err(error) => {
                *self.written.lock().unwrap() = Some(segment);
                Err(error)
            }
        }
    }

    async fn write(
        &self,
        chunks: &Chunks,
        fields: &Fields,
        schema: &Schema,
        raw: usize,
    ) -> Result<Segment> {
        let places = chunks.iter().enumerate().flat_map(|(index, chunk)| {
            let times = chunk.rows.iter().enumerate();
            times.map(move |(row, (time, _))| (*time, index as u32, row as u32))
        });
        let mut rows: Vec<Place> = places.collect();
        rows.sort_by_key(|(time, _, _)| *time);
        let info = Info {
            rows: rows.len() as u64,
            start: rows.first().map_or(0, |(time, ..)| *time),
            end: rows.last().map_or(0, |(time, ..)| *time),
            raw: raw as u64,
            saved: Some(now()),
            ..Info::default()
        };
        let summary = Arc::new(Mutex::new(Summary::new(info.start, info.end)));
        let (adding, chunks) = (summary.clone(), chunks.clone());
        let (names, batches) =
            match raw <= 2 * BATCH_BYTES && rows.len() * fields.len() <= MAX_VALUES {
                true => to_slices(&chunks, &rows, fields),
                false => to_batches(chunks, rows, fields),
            };
        let schema = schema.project(&names)?;
        let batches = batches.map(move |batch| {
            adding.lock().unwrap().add(&batch);
            Ok(batch)
        });
        let batches = stream::iter(batches).boxed();
        let mut segment = self.table.write(&schema, batches, info).await?;
        let summary = std::mem::take(&mut *summary.lock().unwrap());
        if segment.info.raw >= MIN_INDEXED {
            let mut parts = index::Parts::new(&self.table.files);
            self.read_words(&segment, &mut parts, 0).await?;
            let index = parts.write(&segment.name).await?;
            add_index(&mut segment, summary, index)?;
        } else {
            segment.add_summary(&summary, &[])?;
        }
        Ok(segment)
    }

    /// Adds the words of a segment whose rows start at `first` in the index.
    async fn read_words(
        &self,
        segment: &Segment,
        parts: &mut index::Parts<'_>,
        mut first: u32,
    ) -> Result<()> {
        let columns: Vec<&str> = TEXT_FIELDS.into_iter().chain([OVERFLOW]).collect();
        let mut batches = segment.read(Some(&columns), None).await?;
        while let Some(batch) = batches.try_next().await? {
            let reader = Reader::new(&batch);
            for row in 0..batch.num_rows() {
                for text in reader.texts(row) {
                    for part in words::split(&text, TEXT_PART) {
                        each_word(part, |word| parts.add(first + row as u32, word));
                        parts.save_full().await?;
                    }
                }
            }
            first += batch.num_rows() as u32;
        }
        Ok(())
    }

    /// Makes one index of those of the segments, in whose order the rows are.
    async fn merge_words(&self, segments: &[Arc<Segment>], name: &str) -> Result<(u64, Words)> {
        let (mut parts, mut first) = (index::Parts::new(&self.table.files), 0);
        for segment in segments {
            match segment.is_indexed() {
                true => parts.add_index(segment.name.clone(), first),
                false => self.read_words(segment, &mut parts, first).await?,
            }
            first += segment.info.rows as u32;
        }
        parts.write(name).await
    }

    /// Merges small segments, and returns whether there may be more to do.
    pub async fn compact(&self, target: u64) -> Result<bool> {
        let segments = self.table.mergeable(target);
        let Some(schema) = self.table.schema() else {
            return Ok(false);
        };
        if segments.is_empty() || !self.table.is_settled() {
            return Ok(false);
        }
        let has = |id: &i32| {
            segments
                .iter()
                .any(|segment| segment.field_ids().contains(id))
        };
        let fields = schema.fields.iter().filter(|field| has(&field.id));
        let names: Vec<&String> = fields.map(|field| &field.name).collect();
        let merged = schema.project(&names)?;
        let arrow = Arc::new(ArrowSchema::from(&merged));
        let info = merged_info(&segments);
        let summary = Arc::new(Mutex::new(Summary::new(info.start, info.end)));
        let adding = summary.clone();
        let batches = stream::iter(segments.clone())
            .then(async |segment: Arc<Segment>| segment.read(None, None).await)
            .try_flatten()
            .and_then(move |batch| {
                let columns = arrow.fields().iter().map(|field| {
                    let column = batch.column_by_name(field.name()).cloned();
                    column.unwrap_or_else(|| new_null_array(field.data_type(), batch.num_rows()))
                });
                let result = RecordBatch::try_new(arrow.clone(), columns.collect());
                async move { Ok(result?) }
            })
            .inspect_ok(move |batch| adding.lock().unwrap().add(batch))
            .boxed();
        let mut segment = self.table.write(&merged, batches, info).await?;
        let summary = std::mem::take(&mut *summary.lock().unwrap());
        if segment.info.raw >= MIN_INDEXED {
            let index = self.merge_words(&segments, &segment.name).await?;
            add_index(&mut segment, summary, index)?;
        } else {
            segment.add_summary(&summary, &[])?;
        }
        let change = Change {
            schema,
            remove: segments,
            add: Some(Arc::new(segment)),
            metadata: HashMap::new(),
        };
        self.table.publish(self.table.commit(change).await?);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_have_a_limited_size() {
        const MB: usize = 1 << 20;
        let split = |sizes: &[usize]| -> Vec<usize> {
            let parts = split(sizes, |size| *size);
            assert!(parts.iter().flat_map(Clone::clone).eq(0..sizes.len()));
            parts.iter().map(ExactSizeIterator::len).collect()
        };
        assert!(split(&[]).is_empty());
        assert_eq!(split(&[7 * MB, 7 * MB]), [1, 1]);
        assert_eq!(split(&[4 * MB, 4 * MB, 1]), [2, 1]);
        assert_eq!(split(&[1, 30 * MB, 1, 1]), [1, 1, 2]);
        assert_eq!(split(&[30 * MB]), [1]);
        assert_eq!(
            split(&vec![9; 2 * BATCH_ROWS + 1]),
            [BATCH_ROWS, BATCH_ROWS, 1]
        );
    }
}
