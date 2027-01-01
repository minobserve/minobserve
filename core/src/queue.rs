//! What an agent keeps until the server has it. A payload leaves only against a receipt, and all
//! others are found again after any crash.

use vstd::{bytes::*, prelude::*};

#[cfg(verus_keep_ghost)]
use crate::{
    disk::{DirView, crash, is_fresh},
    journal::{Files, Kept, Listed, committed_records_survive, found_in, is_start, no_records},
};
use crate::{
    disk::{Error, Location, error},
    frame::*,
    journal::Journal,
};

verus! {

/// A file that has reached this size takes no more batches.
const FILE_SIZE: u64 = 0x40_0000;
const BATCH: u8 = 1;

const DONE: u8 = 2;

const STATE: u8 = 3;

/// A record of the log. All those with a lower number than a `Done` or `State` have arrived.
pub enum Entry {
    Batch(u64, Seq<u8>),
    Done(u64),
    /// The first record of each file, with what the agent wants to remember.
    State(u64, Seq<u8>),
    Unknown,
}

pub open spec fn entry(r: Record) -> Entry {
    let id = spec_u64_from_le_bytes(r.subrange(1, 9));
    if r.len() < 9 {
        Entry::Unknown
    } else if r[0] == 1 {
        Entry::Batch(id, r.skip(9))
    } else if r[0] == 2 {
        Entry::Done(id)
    } else if r[0] == 3 {
        Entry::State(id, r.skip(9))
    } else {
        Entry::Unknown
    }
}

fn make_entry(kind: u8, id: u64, payload: &[u8]) -> (r: Vec<u8>)
    ensures
        kind == BATCH ==> entry(r@) == Entry::Batch(id, payload@),
        kind == DONE ==> entry(r@) == Entry::Done(id),
        kind == STATE ==> entry(r@) == Entry::State(id, payload@),
{
    let mut r: Vec<u8> = Vec::new();
    let mut number = u64_to_le_bytes(id);
    r.push(kind);
    r.append(&mut number);
    r.extend_from_slice(payload);
    proof {
        lemma_auto_spec_u64_to_from_le_bytes();
        assert(r@.subrange(1, 9) =~= spec_u64_to_le_bytes(id));
        assert(r@.skip(9) =~= payload@);
    }
    r
}

pub enum Read {
    Batch(u64, Vec<u8>),
    Done(u64),
    State(u64, Vec<u8>),
    Unknown,
}

fn read_entry(r: &Vec<u8>) -> (found: Read)
    ensures
        match found {
            Read::Batch(id, payload) => entry(r@) == Entry::Batch(id, payload@),
            Read::Done(id) => entry(r@) == Entry::Done(id),
            Read::State(id, payload) => entry(r@) == Entry::State(id, payload@),
            Read::Unknown => entry(r@) == Entry::Unknown,
        },
{
    if r.len() < 9 {
        return Read::Unknown;
    }
    let id = u64_from_le_bytes(vstd::slice::slice_subrange(r.as_slice(), 1, 9));
    let kind = r[0];
    if kind == DONE {
        return Read::Done(id);
    }
    if kind != BATCH && kind != STATE {
        return Read::Unknown;
    }
    let payload = slice_to_vec(vstd::slice::slice_subrange(r.as_slice(), 9, r.len()));
    assert(payload@ =~= r@.skip(9));
    if kind == BATCH { Read::Batch(id, payload) } else { Read::State(id, payload) }
}

/// Whether each record of this payload is safe: the server has said that it has the record, or that it
/// will never take it, and then the record is in a file that is synced. What happens to such files
/// later is not part of the proofs.
pub uninterp spec fn received(payload: Seq<u8>) -> bool;

/// A batch on its way to the server.
pub struct Item {
    id: u64,
    payload: Vec<u8>,
}

/// Shows that a batch is safe without the queue. Only `Item::deliver` makes one.
pub struct Receipt {
    id: u64,
    payload: Vec<u8>,
}

impl Receipt {
    pub closed spec fn inv(&self) -> bool {
        received(self.payload@)
    }
}

impl Item {
    /// Sends the payload. The function must return true only if the payload is `received`; the
    /// proofs rely on this.
    pub fn deliver<F: FnOnce(&[u8]) -> bool>(self, send: F) -> (result: Option<Receipt>)
        requires
            forall|bytes: &[u8]| #[trigger] send.requires((bytes,)),
            forall|bytes: &[u8]| #[trigger] send.ensures((bytes,), true) ==> received(bytes@),
        ensures result matches Some(receipt) ==> receipt.inv(),
    {
        if send(self.payload.as_slice()) {
            Some(Receipt { id: self.id, payload: self.payload })
        } else {
            None
        }
    }
}

pub open spec fn has(files: Files, n: u64, i: int) -> bool {
    files.dom().contains(n) && 0 <= i < files[n].all.len()
}

pub open spec fn entry_at(files: Files, n: u64, i: int) -> Entry {
    entry(files[n].all[i])
}

/// The number below which all batches have arrived, if the entry has one.
pub open spec fn mark(e: Entry) -> u64 {
    match e {
        Entry::Done(id) => id,
        Entry::State(id, _) => id,
        _ => 0,
    }
}

pub open spec fn is_before(n: u64, i: int, m: u64, j: int) -> bool {
    n < m || n == m && i < j
}

/// The numbers of batches grow with their places, and all entries can be read.
pub open spec fn is_ordered(files: Files) -> bool {
    &&& forall|n: u64, i: int| #[trigger] has(files, n, i) ==> !(entry_at(files, n, i) is Unknown)
    &&& forall|n: u64, i: int, m: u64, j: int|
        #[trigger] has(files, n, i) && #[trigger] has(files, m, j) && is_before(n, i, m, j)
            && entry_at(files, n, i) is Batch && entry_at(files, m, j) is Batch
            ==> entry_at(files, n, i)->Batch_0 < entry_at(files, m, j)->Batch_0
}

/// Whether all marks are at most `head`, and all numbers of batches less than `next`.
pub open spec fn is_within(files: Files, head: u64, next: u64) -> bool {
    forall|n: u64, i: int| #[trigger] has(files, n, i) ==> mark(entry_at(files, n, i)) <= head
        && (entry_at(files, n, i) is Batch ==> entry_at(files, n, i)->Batch_0 < next)
}

pub struct Queue {
    journal: Journal,
    /// All batches below this number have arrived.
    head: u64,
    next: u64,
    /// The file with the oldest batch that has not arrived.
    reading: u64,
    /// Batches from that file, of which the first has to go next.
    loaded: Vec<Item>,
    accepted: Ghost<ISet<(u64, Seq<u8>)>>,
}

/// What a queue tells when it is opened.
pub struct Found {
    /// What the agent wanted to remember last,
    pub state: Vec<u8>,
    /// and the payloads that were added since then.
    pub since: Vec<Vec<u8>>,
}

/// Whether the batch is certain to be found after a crash.
pub open spec fn is_safe(files: Files, n: u64, i: int, batch: (u64, Seq<u8>)) -> bool {
    has(files, n, i) && i < files[n].committed && entry_at(files, n, i) == Entry::Batch(
        batch.0,
        batch.1,
    )
}

/// The file `n`, or an empty one if it is new.
pub open spec fn kept_in(files: Files, n: u64) -> Kept {
    if files.dom().contains(n) { files[n] } else { no_records() }
}

proof fn adding_keeps_order(
    files: Files,
    n: u64,
    records: Seq<Record>,
    after: Files,
    head: u64,
    id: u64,
    next: u64,
)
    requires
        is_ordered(files),
        is_within(files, head, id),
        id <= next,
        forall|m: u64| #[trigger] files.dom().contains(m) ==> m <= n,
        kept_in(files, n).committed <= after[n].committed,
        after == files.insert(
            n,
            Kept { all: kept_in(files, n).all + records, committed: after[n].committed },
        ),
        forall|i: int| 0 <= i < records.len() ==> {
            let e = entry(#[trigger] records[i]);
            !(e is Unknown) && mark(e) <= head && (e is Batch ==> i == records.len() - 1
                && e->Batch_0 == id && id < next)
        },
    ensures
        is_ordered(after),
        is_within(after, head, next),
        forall|m: u64, i: int, batch: (u64, Seq<u8>)| #[trigger] is_safe(files, m, i, batch)
            ==> is_safe(after, m, i, batch),
{
    let kept = kept_in(files, n);
    let old_len = kept.all.len() as int;
    assert forall|m: u64, i: int| #[trigger] has(after, m, i) implies {
        &&& !(entry_at(after, m, i) is Unknown)
        &&& mark(entry_at(after, m, i)) <= head
        &&& entry_at(after, m, i) is Batch ==> entry_at(after, m, i)->Batch_0 < next
        &&& if m == n && i >= old_len {
            entry_at(after, m, i) == entry(records[i - old_len])
        } else {
            has(files, m, i) && entry_at(after, m, i) == entry_at(files, m, i)
        }
    } by {
        if m != n || i < old_len {
            assert(has(files, m, i));
        }
    }
    assert forall|m: u64, i: int, l: u64, j: int| #[trigger] has(after, m, i) && #[trigger] has(after, l, j)
        && is_before(m, i, l, j) && entry_at(after, m, i) is Batch && entry_at(after, l, j) is Batch
        implies entry_at(after, m, i)->Batch_0 < entry_at(after, l, j)->Batch_0 by {
        assert(after.dom().contains(l));
        assert(l <= n);
        if l == n && j >= old_len {
            assert(entry_at(after, l, j)->Batch_0 == id);
            assert(m != n || i < old_len);
            assert(has(files, m, i));
        } else {
            assert(has(files, l, j));
            assert(has(files, m, i));
        }
    }
    assert forall|m: u64, i: int, batch: (u64, Seq<u8>)| #[trigger] is_safe(files, m, i, batch)
        implies is_safe(after, m, i, batch) by {
        assert(has(files, m, i));
    }
}

impl Queue {
    pub closed spec fn dir(&self) -> DirView {
        self.journal.dir()
    }

    /// All batches that `push` has accepted since the queue was opened, or that were found then.
    pub closed spec fn accepted(&self) -> ISet<(u64, Seq<u8>)> {
        self.accepted@
    }

    closed spec fn waits(&self, batch: (u64, Seq<u8>)) -> bool {
        self.accepted@.contains(batch) && !received(batch.1)
    }

    closed spec fn is_stored(&self, batch: (u64, Seq<u8>)) -> bool {
        exists|n: u64, i: int| #[trigger] is_safe(self.journal.files(), n, i, batch)
            && self.journal.is_live(n) && n >= self.reading
    }

    closed spec fn is_loaded(&self, batch: (u64, Seq<u8>)) -> bool {
        exists|k: int| 0 <= k < self.loaded@.len() && (#[trigger] self.loaded@[k]).id == batch.0
            && self.loaded@[k].payload@ == batch.1
    }

    pub closed spec fn inv(&self) -> bool {
        &&& self.journal.inv()
        &&& is_ordered(self.journal.files())
        &&& is_within(self.journal.files(), self.head, self.next)
        &&& self.head <= self.next
        &&& self.reading <= self.journal.target()
        &&& forall|batch: (u64, Seq<u8>)| #[trigger] self.waits(batch) ==> batch.0 >= self.head
            && batch.0 < self.next && self.is_stored(batch)
        &&& self.loaded_ok()
    }

    closed spec fn loaded_ok(&self) -> bool {
        &&& forall|k: int, l: int| 0 <= k < l < self.loaded@.len() ==> (#[trigger] self.loaded@[k]).id
            < (#[trigger] self.loaded@[l]).id
        &&& forall|k: int| 0 <= k < self.loaded@.len() ==> self.head <= (#[trigger] self.loaded@[k]).id
            < self.next
        &&& self.loaded@.len() > 0 ==> forall|batch: (u64, Seq<u8>)| #[trigger] self.waits(batch)
            ==> self.is_loaded(batch) || batch.0 > self.loaded@.last().id
    }

    pub fn len_on_disk(&self) -> (bytes: u64)
        requires self.inv(),
    {
        self.journal.size()
    }

    /// Lets the next batch go to a new file, so that the old one can be deleted at some point.
    fn end_file(&mut self)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            final(self).accepted() == old(self).accepted(),
            final(self).next == old(self).next,
            final(self).head == old(self).head,
    {
        let ghost before = *self;
        let _ = self.journal.rotate();
        proof {
            before.journal.facts();
            self.grew(before, Seq::empty());
        }
    }

    /// Adds a payload, which is safe once this returns. `state` is what the agent wants to
    /// remember from before it. After an error the agent has to keep the payload itself.
    pub fn push(&mut self, payload: &[u8], state: &[u8]) -> (result: Result<(), Error>)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            result is Err ==> final(self).accepted() == old(self).accepted(),
            result is Ok ==> exists|id: u64| final(self).accepted() == #[trigger] old(self).accepted().insert(
                (id, payload@),
            ),
    {
        let id = self.next;
        if id == u64::MAX {
            return Err(error("The queue has no more numbers"));
        }
        if self.journal.open_size() >= FILE_SIZE {
            self.end_file();
        }
        let ghost before = *self;
        let batch = make_entry(BATCH, id, payload);
        let first = make_entry(STATE, self.head, state);
        self.next = id + 1;
        proof {
            self.journal.facts();
        }
        let is_open = self.journal.is_open();
        let result = if is_open {
            let records = [batch.as_slice()];
            let result = self.journal.append(&records, true);
            proof {
                assert(views(records@) =~= seq![batch@]);
                self.grew(before, seq![batch@]);
            }
            result
        } else {
            let records = [first.as_slice(), batch.as_slice()];
            let result = self.journal.append(&records, true);
            proof {
                assert(views(records@) =~= seq![first@, batch@]);
                self.grew(before, seq![first@, batch@]);
            }
            result
        };
        if result.is_ok() {
            let ghost grown = *self;
            self.accepted = Ghost(self.accepted@.insert((id, payload@)));
            proof {
                let kept = self.journal.files()[self.journal.target()];
                assert(kept.all.last() == batch@);
                self.accepts(grown, (id, payload@));
                assert(self.accepted() == old(self).accepted().insert((id, payload@)));
            }
        }
        result
    }

    /// What holds after the log took the records, or failed to.
    proof fn grew(&self, before: Queue, records: Seq<Record>)
        requires
            before.inv(),
            before.next <= self.next,
            self.head == before.head,
            self.reading == before.reading,
            self.loaded == before.loaded,
            self.accepted == before.accepted,
            self.journal.inv(),
            forall|i: int| 0 <= i < records.len() ==> {
                let e = entry(#[trigger] records[i]);
                !(e is Unknown) && mark(e) <= before.head && (e is Batch ==> i == records.len() - 1
                    && e->Batch_0 == before.next && before.next < self.next)
            },
            ({
                ||| self.journal.files() == before.journal.files()
                ||| self.journal.files() == before.journal.with(records, true)
                ||| self.journal.files() == before.journal.with(records, false)
                ||| self.journal.files() == before.journal.with(Seq::empty(), false)
            }),
            forall|n: u64| n != before.journal.target() ==> #[trigger] self.journal.is_live(n)
                == before.journal.is_live(n),
            before.journal.takes_records() ==> self.journal.is_live(before.journal.target()),
            self.journal.target() >= before.journal.target(),
        ensures self.inv(),
    {
        let n = before.journal.target();
        let (old_files, files) = (before.journal.files(), self.journal.files());
        before.journal.facts();
        self.journal.facts();
        let none = Seq::<Record>::empty();
        if files != old_files {
            let added = if files == before.journal.with(none, false) { none } else { records };
            assert(kept_in(old_files, n) == if before.journal.takes_records() {
                old_files[n]
            } else {
                no_records()
            });
            adding_keeps_order(old_files, n, added, files, before.head, before.next, self.next);
        }
        assert forall|b: (u64, Seq<u8>)| #[trigger] self.waits(b) implies b.0 >= self.head && b.0
            < self.next && self.is_stored(b) by {
            assert(before.waits(b));
            let (m, i) = choose|m: u64, i: int| #[trigger] is_safe(old_files, m, i, b)
                && before.journal.is_live(m) && m >= before.reading;
            assert(is_safe(files, m, i, b));
            assert(self.journal.is_live(m));
        }
        assert forall|b: (u64, Seq<u8>)| self.loaded@.len() > 0 && #[trigger] self.waits(b)
            implies self.is_loaded(b) || b.0 > self.loaded@.last().id by {
            assert(before.waits(b));
            assert(before.is_loaded(b) ==> self.is_loaded(b));
        }
    }

    /// What holds once the log has the batch as its last record.
    proof fn accepts(&self, before: Queue, batch: (u64, Seq<u8>))
        requires
            before.inv(),
            before.journal == self.journal,
            before.head == self.head,
            before.next == self.next,
            before.reading == self.reading,
            before.loaded == self.loaded,
            self.accepted@ == before.accepted@.insert(batch),
            self.head <= batch.0 < self.next,
            forall|k: int| 0 <= k < self.loaded@.len() ==> (#[trigger] self.loaded@[k]).id < batch.0,
            self.journal.takes_records(),
            ({
                let kept = self.journal.files()[self.journal.target()];
                kept.all.len() > 0 && kept.committed == kept.all.len() && entry(kept.all.last())
                    == Entry::Batch(batch.0, batch.1)
            }),
        ensures self.inv(),
    {
        let n = self.journal.target();
        self.journal.facts();
        let i = self.journal.files()[n].all.len() - 1;
        assert(is_safe(self.journal.files(), n, i, batch));
        assert(self.is_stored(batch));
        assert forall|b: (u64, Seq<u8>)| #[trigger] self.waits(b) implies b.0 >= self.head && b.0
            < self.next && self.is_stored(b) && (self.loaded@.len() > 0 ==> self.is_loaded(b) || b.0
            > self.loaded@.last().id) by {
            if b != batch {
                assert(before.waits(b));
                assert(before.is_stored(b));
                assert(before.is_loaded(b) ==> self.is_loaded(b));
            }
        }
    }

    /// Takes a batch off the queue that the server has. Any other receipt changes nothing.
    pub fn confirm(&mut self, receipt: Receipt)
        requires old(self).inv(), receipt.inv(),
        ensures final(self).inv(), final(self).accepted() == old(self).accepted(),
    {
        if self.loaded.len() == 0 || self.loaded[0].id != receipt.id
            || !is_same(self.loaded[0].payload.as_slice(), receipt.payload.as_slice()) {
            return;
        }
        let ghost before = *self;
        self.loaded.remove(0);
        self.head = receipt.id + 1;
        proof {
            let all = before.loaded@;
            assert(all[0].payload@ == receipt.payload@);
            assert forall|k: int| 0 < k < all.len() implies receipt.id < (#[trigger] all[k]).id by {
                assert(all[0].id < all[k].id);
            }
            assert(all.last().id >= receipt.id) by {
                assert(all[all.len() - 1].id >= all[0].id);
            }
            assert forall|b: (u64, Seq<u8>)| #[trigger] self.waits(b) implies b.0 >= self.head
                && b.0 < self.next && self.is_stored(b) && (self.loaded@.len() > 0 ==> self.is_loaded(b)
                || b.0 > self.loaded@.last().id) by {
                assert(before.waits(b));
                let (n, i) = choose|n: u64, i: int| #[trigger] is_safe(before.journal.files(), n, i, b)
                    && before.journal.is_live(n) && n >= before.reading;
                assert(is_safe(self.journal.files(), n, i, b));
                assert(self.is_stored(b));
                if before.is_loaded(b) {
                    let k = choose|k: int| 0 <= k < all.len() && (#[trigger] all[k]).id == b.0
                        && all[k].payload@ == b.1;
                    assert(received(receipt.payload@));
                    assert(k != 0);
                    assert(self.loaded@[k - 1] == all[k]);
                    assert(self.is_loaded(b));
                } else {
                    assert(b.0 > all.last().id);
                    if self.loaded@.len() > 0 {
                        assert(self.loaded@.last() == all.last());
                    }
                }
            }
            assert forall|k: int, l: int| 0 <= k < l < self.loaded@.len() implies (
            #[trigger] self.loaded@[k]).id < (#[trigger] self.loaded@[l]).id by {
                assert(all[k + 1].id < all[l + 1].id);
            }
            assert forall|k: int| 0 <= k < self.loaded@.len() implies self.head <= (
            #[trigger] self.loaded@[k]).id < self.next by {
                assert(all[0].id < all[k + 1].id);
                assert(all[k + 1].id < before.next);
            }
            assert(all[0].id >= before.head);
            assert forall|n: u64, i: int| #[trigger] has(self.journal.files(), n, i) implies mark(
                entry_at(self.journal.files(), n, i),
            ) <= self.head by {
                assert(mark(entry_at(before.journal.files(), n, i)) <= before.head);
            }
            self.journal.facts();
        }
        if self.journal.is_open() {
            // may be lost, since the server can take a batch twice
            let done = make_entry(DONE, self.head, &[]);
            let records = [done.as_slice()];
            let ghost before = *self;
            proof {
                self.journal.facts();
            }
            let _ = self.journal.append(&records, false);
            proof {
                assert(views(records@) =~= seq![done@]);
                self.grew(before, seq![done@]);
            }
        }
    }

    /// The batch that has to go next, if there is one.
    pub fn first(&mut self) -> (result: Result<Option<Item>, Error>)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            final(self).accepted() == old(self).accepted(),
            // nothing that waits is overlooked
            result matches Ok(None) ==> forall|batch: (u64, Seq<u8>)| #[trigger]
                final(self).accepted().contains(batch) ==> received(batch.1),
    {
        self.delete_done();
        loop
            invariant
                self.inv(),
                self.accepted() == old(self).accepted(),
            decreases u64::MAX - self.reading, if self.loaded@.len() == 0 { 1int } else { 0 },
        {
            if self.loaded.len() > 0 {
                let item = &self.loaded[0];
                return Ok(Some(Item { id: item.id, payload: slice_to_vec(item.payload.as_slice()) }));
            }
            let (number, is_last) = match self.first_to_read() {
                Some(found) => found,
                None => {
                    proof {
                        self.nothing_waits(None);
                    }
                    return Ok(None);
                },
            };
            let is_empty = self.load(number)?;
            if is_empty {
                if number == u64::MAX || is_last && self.journal.is_open() {
                    proof {
                        self.nothing_waits(Some(number));
                    }
                    return Ok(None);
                }
                proof {
                    self.journal.facts();
                    assert(self.journal.files().dom().contains(number));
                    if !is_last {
                        let n = choose|n: u64| #[trigger] self.journal.is_live(n) && n > number;
                        assert(self.journal.files().dom().contains(n));
                    }
                }
                self.skip_file(number);
            }
        }
    }

    /// Deletes the files that have only batches that have arrived. Only with a newer file, whose
    /// first record has the state.
    fn delete_done(&mut self)
        requires old(self).inv(),
        ensures final(self).inv(), final(self).accepted() == old(self).accepted(),
    {
        if self.reading == 0 || !self.journal.is_open() {
            return;
        }
        let ghost before = *self;
        // tried again with the next batch
        let _ = self.journal.delete_through(self.reading - 1);
        proof {
            assert forall|b: (u64, Seq<u8>)| #[trigger] self.waits(b) implies self.is_stored(b) && b.0
                >= self.head && b.0 < self.next by {
                assert(before.waits(b));
                let (n, i) = choose|n: u64, i: int| #[trigger] is_safe(before.journal.files(), n, i, b)
                    && before.journal.is_live(n) && n >= before.reading;
                assert(is_safe(self.journal.files(), n, i, b));
                assert(self.journal.is_live(n));
            }
            assert(forall|b: (u64, Seq<u8>)| #[trigger] before.is_loaded(b) ==> self.is_loaded(b));
            assert(self.loaded_ok()) by {
                assert forall|b: (u64, Seq<u8>)| self.loaded@.len() > 0 && #[trigger] self.waits(b)
                    implies self.is_loaded(b) || b.0 > self.loaded@.last().id by {
                    assert(before.waits(b));
                }
            }
        }
    }

    /// The first file from `reading` on, and whether it is the last one.
    fn first_to_read(&self) -> (found: Option<(u64, bool)>)
        requires self.inv(),
        ensures
            match found {
                Some((number, is_last)) => {
                    &&& self.journal.is_live(number)
                    &&& number >= self.reading
                    &&& forall|n: u64| #[trigger] self.journal.is_live(n) ==> n < self.reading || n
                        >= number
                    &&& is_last ==> forall|n: u64| #[trigger] self.journal.is_live(n) ==> n <= number
                    &&& !is_last ==> exists|n: u64| #[trigger] self.journal.is_live(n) && n > number
                },
                None => forall|n: u64| #[trigger] self.journal.is_live(n) ==> n < self.reading,
            },
    {
        let list = self.journal.list();
        let mut i = 0;
        while i < list.len()
            invariant
                i <= list.len(),
                forall|k: int| 0 <= k < i ==> (#[trigger] list@[k]).number < self.reading,
                forall|k: int| 0 <= k < list@.len() ==> self.journal.is_live((#[trigger] list@[k]).number),
                forall|n: u64| #[trigger] self.journal.is_live(n) ==> exists|k: int| 0 <= k
                    < list@.len() && (#[trigger] list@[k]).number == n,
                forall|k: int, l: int| 0 <= k < l < list@.len() ==> (#[trigger] list@[k]).number
                    < (#[trigger] list@[l]).number,
            decreases list.len() - i,
        {
            if list[i].number >= self.reading {
                let is_last = i + 1 == list.len();
                proof {
                    assert forall|n: u64| #[trigger] self.journal.is_live(n) implies (n < self.reading
                        || n >= list@[i as int].number) && (is_last ==> n <= list@[i as int].number) by {
                        let k = choose|k: int| 0 <= k < list@.len() && (#[trigger] list@[k]).number == n;
                        if k > i {
                            assert(list@[i as int].number < list@[k].number);
                        }
                    }
                }
                proof {
                    if !is_last {
                        assert(list@[i as int].number < list@[i + 1].number);
                        assert(self.journal.is_live(list@[i + 1].number));
                    }
                }
                return Some((list[i].number, is_last));
            }
            i += 1;
        }
        None
    }

    /// Whether a batch that waits can only be in a file after this one.
    closed spec fn waits_only_after(&self, number: u64) -> bool {
        forall|n: u64, i: int, b: (u64, Seq<u8>)| #[trigger] is_safe(self.journal.files(), n, i, b)
            && self.waits(b) && self.journal.is_live(n) && n >= self.reading ==> n > number
    }

    proof fn nothing_waits(&self, last: Option<u64>)
        requires
            self.inv(),
            match last {
                Some(last) => self.waits_only_after(last) && (last == u64::MAX || forall|n: u64|
                    #[trigger] self.journal.is_live(n) ==> n <= last),
                None => forall|n: u64| #[trigger] self.journal.is_live(n) ==> n < self.reading,
            },
        ensures forall|b: (u64, Seq<u8>)| #[trigger] self.accepted().contains(b) ==> received(b.1),
    {
        assert forall|b: (u64, Seq<u8>)| #[trigger] self.accepted().contains(b) implies received(b.1) by {
            if !received(b.1) {
                assert(self.waits(b));
                let (n, i) = choose|n: u64, i: int| #[trigger] is_safe(self.journal.files(), n, i, b)
                    && self.journal.is_live(n) && n >= self.reading;
                assert(self.journal.is_live(n));
            }
        }
    }

    fn skip_file(&mut self, number: u64)
        requires
            old(self).inv(),
            old(self).waits_only_after(number),
            old(self).reading <= number < old(self).journal.target(),
            old(self).loaded@.len() == 0,
        ensures
            final(self).inv(),
            final(self).accepted() == old(self).accepted(),
            final(self).reading == number + 1,
    {
        let ghost before = *self;
        self.reading = number + 1;
        proof {
            assert forall|b: (u64, Seq<u8>)| #[trigger] self.waits(b) implies self.is_stored(b) && b.0
                >= self.head && b.0 < self.next by {
                assert(before.waits(b));
                let (n, i) = choose|n: u64, i: int| #[trigger] is_safe(before.journal.files(), n, i, b)
                    && before.journal.is_live(n) && n >= before.reading;
                assert(is_safe(self.journal.files(), n, i, b));
            }
        }
    }

    /// Reads the batches of this file that have not arrived. Returns whether there are none.
    fn load(&mut self, number: u64) -> (result: Result<bool, Error>)
        requires
            old(self).inv(),
            old(self).loaded@.len() == 0,
            old(self).journal.is_live(number),
            number >= old(self).reading,
            forall|n: u64| #[trigger] old(self).journal.is_live(n) ==> n < old(self).reading || n
                >= number,
        ensures
            final(self).inv(),
            final(self).accepted() == old(self).accepted(),
            final(self).journal == old(self).journal,
            final(self).reading == old(self).reading,
            result matches Ok(is_empty) ==> is_empty == (final(self).loaded@.len() == 0),
            result is Err ==> final(self).loaded@.len() == 0,
            result matches Ok(true) ==> final(self).waits_only_after(number),
    {
        let records = self.journal.read(number)?;
        let ghost files = self.journal.files();
        let ghost all = deep(records@);
        let mut loaded: Vec<Item> = Vec::new();
        let ghost mut places: Seq<int> = Seq::empty();
        let mut i = 0;
        proof {
            self.journal.facts();
        }
        while i < records.len()
            invariant
                i <= records.len(),
                self.inv(),
                *self == *old(self),
                files == self.journal.files(),
                files.dom().contains(number),
                all == deep(records@),
                is_start(all, files[number]),
                places.len() == loaded@.len(),
                forall|k: int, l: int| 0 <= k < l < places.len() ==> places[k] < places[l],
                forall|k: int| 0 <= k < places.len() ==> 0 <= #[trigger] places[k] < i
                    && loaded@[k].id >= self.head
                    && entry_at(files, number, places[k]) == Entry::Batch(loaded@[k].id, loaded@[k].payload@),
                forall|j: int| 0 <= j < i ==> (#[trigger] entry(all[j]) matches Entry::Batch(id, payload)
                    ==> id >= self.head ==> exists|k: int| 0 <= k < places.len() && #[trigger] places[k] == j),
            decreases records.len() - i,
        {
            assert(all[i as int] == records@[i as int]@);
            assert(all[i as int] == files[number].all[i as int]);
            let ghost before = places;
            if let Read::Batch(id, payload) = read_entry(&records[i]) {
                if id >= self.head {
                    loaded.push(Item { id, payload });
                    proof {
                        places = places.push(i as int);
                        assert(places[places.len() - 1] == i);
                    }
                }
            }
            proof {
                assert forall|j: int| 0 <= j < i + 1 implies (#[trigger] entry(all[j]) matches Entry::Batch(id, payload)
                    ==> id >= self.head ==> exists|k: int| 0 <= k < places.len() && #[trigger] places[k] == j) by {
                    if j < i && entry(all[j]) is Batch && entry(all[j])->Batch_0 >= self.head {
                        let k = choose|k: int| 0 <= k < before.len() && #[trigger] before[k] == j;
                        assert(places[k] == j);
                    }
                }
            }
            i += 1;
        }
        let is_empty = loaded.len() == 0;
        let ghost before = *self;
        self.loaded = loaded;
        proof {
            let loaded = self.loaded@;
            assert forall|k: int| 0 <= k < loaded.len() implies has(files, number, #[trigger] places[k]) by {}
            assert forall|k: int, l: int| 0 <= k < l < loaded.len() implies (#[trigger] loaded[k]).id
                < (#[trigger] loaded[l]).id by {
                assert(has(files, number, places[k]) && has(files, number, places[l]));
                assert(is_before(number, places[k], number, places[l]));
            }
            assert forall|k: int| 0 <= k < loaded.len() implies self.head <= (#[trigger] loaded[k]).id
                < self.next by {
                assert(has(files, number, places[k]));
            }
            assert forall|n: u64, j: int, b: (u64, Seq<u8>)| #[trigger] is_safe(files, n, j, b)
                && self.waits(b) && self.journal.is_live(n) && n >= self.reading implies n > number
                || self.is_loaded(b) by {
                assert(before.waits(b));
                if n == number {
                    assert(entry(all[j]) == Entry::Batch(b.0, b.1));
                    let k = choose|k: int| 0 <= k < places.len() && #[trigger] places[k] == j;
                    assert(loaded[k].id == b.0);
                }
            }
            assert forall|b: (u64, Seq<u8>)| #[trigger] self.waits(b) implies self.is_stored(b) && b.0
                >= self.head && b.0 < self.next && (loaded.len() > 0 ==> self.is_loaded(b) || b.0
                > loaded.last().id) by {
                assert(before.waits(b));
                let (n, j) = choose|n: u64, j: int| #[trigger] is_safe(files, n, j, b)
                    && before.journal.is_live(n) && n >= before.reading;
                assert(is_safe(self.journal.files(), n, j, b));
                if n > number && loaded.len() > 0 {
                    let last = places[places.len() - 1];
                    assert(has(files, number, last) && has(files, n, j));
                    assert(is_before(number, last, n, j));
                }
            }
        }
        Ok(is_empty)
    }

    /// What a queue has right after it was opened.
    pub closed spec fn is_opened(&self) -> bool {
        &&& is_fresh(self.dir())
        &&& self.journal.files() == found_in(self.dir())
        &&& self.head == 0 || exists|n: u64, i: int| #[trigger] has(self.journal.files(), n, i)
            && mark(entry_at(self.journal.files(), n, i)) == self.head
        &&& self.accepted() == waiting_in(self.journal.files(), self.head)
    }

    /// Opens the queue in a directory, which is created if it is not there.
    pub fn open(location: Location) -> (result: Result<(Queue, Found), Error>)
        ensures result matches Ok((queue, _)) ==> queue.inv() && queue.is_opened(),
    {
        let journal = Journal::open(location)?;
        let ghost files = journal.files();
        let mut found = Found { state: Vec::new(), since: Vec::new() };
        let mut head: u64 = 0;
        let mut next: u64 = 0;
        let list = journal.list();
        let mut a = 0;
        while a < list.len()
            invariant
                a <= list.len(),
                journal.inv(),
                files == journal.files(),
                files == found_in(journal.dir()),
                forall|k: int| 0 <= k < list@.len() ==> journal.is_live((#[trigger] list@[k]).number),
                forall|k: int, l: int| 0 <= k < l < list@.len() ==> (#[trigger] list@[k]).number
                    < (#[trigger] list@[l]).number,
                scan_ok(files, numbers(list@), a as int, 0, head, next),
            decreases list.len() - a,
        {
            let number = list[a].number;
            let records = journal.read(number)?;
            let ghost all = files[number].all;
            proof {
                journal.facts();
                assert(journal.is_live(list@[a as int].number));
                assert(deep(records@) =~= all);
            }
            let mut b = 0;
            while b < records.len()
                invariant
                    a < list.len(),
                    b <= records.len(),
                    number == list@[a as int].number,
                    all == files[number].all,
                    deep(records@) == all,
                    files.dom().contains(number),
                    forall|k: int, l: int| 0 <= k < l < list@.len() ==> (#[trigger] list@[k]).number
                        < (#[trigger] list@[l]).number,
                    scan_ok(files, numbers(list@), a as int, b as int, head, next),
                decreases records.len() - b,
            {
                let ghost (old_head, old_next) = (head, next);
                assert(all[b as int] == records@[b as int]@);
                match read_entry(&records[b]) {
                    Read::Batch(id, payload) => {
                        if id < next || id == u64::MAX {
                            return Err(error("The batches of the queue are not in order"));
                        }
                        next = id + 1;
                        found.since.push(payload);
                    },
                    Read::Done(id) => {
                        if id > head {
                            head = id;
                        }
                    },
                    Read::State(id, state) => {
                        if id > head {
                            head = id;
                        }
                        found.state = state;
                        found.since = Vec::new();
                    },
                    Read::Unknown => {
                        return Err(error("The queue has a record of an unknown kind"));
                    },
                }
                proof {
                    scan_one(files, numbers(list@), a as int, b as int, old_head, old_next, head, next);
                }
                b += 1;
            }
            proof {
                scan_file(files, numbers(list@), a as int, head, next);
            }
            a += 1;
        }
        if next < head {
            next = head;
        }
        let ghost accepted = waiting_in(files, head);
        proof {
            assert forall|n: u64, i: int| #[trigger] has(files, n, i) implies is_scanned(
                numbers(list@),
                a as int,
                0,
                n,
                i,
            ) by {
                assert(journal.is_live(n));
                let k = choose|k: int| 0 <= k < list@.len() && (#[trigger] list@[k]).number == n;
                assert(numbers(list@)[k] == n);
            }
        }
        let queue = Queue { journal, head, next, reading: 0, loaded: Vec::new(), accepted: Ghost(accepted) };
        proof {
            assert forall|b: (u64, Seq<u8>)| #[trigger] queue.waits(b) implies b.0 >= queue.head && b.0
                < queue.next && queue.is_stored(b) by {
                let (n, i) = choose|n: u64, i: int| #[trigger] has(files, n, i) && entry_at(files, n, i)
                    == Entry::Batch(b.0, b.1);
                assert(is_safe(files, n, i, b));
                assert(queue.journal.is_live(n));
            }
        }
        Ok((queue, found))
    }
}

/// The batches that a restart takes up again.
pub open spec fn waiting_in(files: Files, head: u64) -> ISet<(u64, Seq<u8>)> {
    ISet::new(
        |b: (u64, Seq<u8>)|
            b.0 >= head && exists|n: u64, i: int| #[trigger] has(files, n, i) && entry_at(files, n, i)
                == Entry::Batch(b.0, b.1),
    )
}

spec fn numbers(list: Seq<Listed>) -> Seq<u64> {
    Seq::new(list.len(), |k: int| list[k].number)
}

/// Whether the place is in the first `a` files, or in the first `b` records of the one after.
spec fn is_scanned(numbers: Seq<u64>, a: int, b: int, n: u64, i: int) -> bool {
    ||| exists|k: int| 0 <= k < a && #[trigger] numbers[k] == n
    ||| 0 <= a < numbers.len() && numbers[a] == n && i < b
}

/// What is known about the places that have been scanned.
spec fn scan_ok(files: Files, numbers: Seq<u64>, a: int, b: int, head: u64, next: u64) -> bool {
    &&& forall|n: u64, i: int| #[trigger] has(files, n, i) && is_scanned(numbers, a, b, n, i) ==> {
        let e = entry_at(files, n, i);
        !(e is Unknown) && mark(e) <= head && (e is Batch ==> e->Batch_0 < next)
    }
    &&& forall|n: u64, i: int, m: u64, j: int|
        #[trigger] has(files, n, i) && #[trigger] has(files, m, j) && is_scanned(numbers, a, b, n, i)
            && is_scanned(numbers, a, b, m, j) && is_before(n, i, m, j) && entry_at(files, n, i) is Batch
            && entry_at(files, m, j) is Batch ==> entry_at(files, n, i)->Batch_0
            < entry_at(files, m, j)->Batch_0
    &&& head == 0 || exists|n: u64, i: int| #[trigger] has(files, n, i) && mark(entry_at(files, n, i))
        == head
}

proof fn scan_one(
    files: Files,
    numbers: Seq<u64>,
    a: int,
    b: int,
    head: u64,
    next: u64,
    new_head: u64,
    new_next: u64,
)
    requires
        scan_ok(files, numbers, a, b, head, next),
        0 <= a < numbers.len(),
        forall|k: int, l: int| 0 <= k < l < numbers.len() ==> #[trigger] numbers[k] < #[trigger] numbers[l],
        has(files, numbers[a], b),
        ({
            let e = entry_at(files, numbers[a], b);
            &&& !(e is Unknown)
            &&& new_head == if mark(e) > head { mark(e) } else { head }
            &&& if e is Batch { next <= e->Batch_0 && new_next == e->Batch_0 + 1 } else { new_next == next }
        }),
    ensures scan_ok(files, numbers, a, b + 1, new_head, new_next),
{
    let here = numbers[a];
    assert forall|n: u64, i: int| #[trigger] has(files, n, i) && is_scanned(numbers, a, b + 1, n, i)
        implies is_scanned(numbers, a, b, n, i) || n == here && i == b by {}
    assert forall|n: u64, i: int, m: u64, j: int|
        #[trigger] has(files, n, i) && #[trigger] has(files, m, j) && is_scanned(numbers, a, b + 1, n, i)
            && is_scanned(numbers, a, b + 1, m, j) && is_before(n, i, m, j) && entry_at(files, n, i) is Batch
            && entry_at(files, m, j) is Batch implies entry_at(files, n, i)->Batch_0
        < entry_at(files, m, j)->Batch_0 by {
        if n == here && i == b {
            if is_scanned(numbers, a, b, m, j) && m != here {
                let k = choose|k: int| 0 <= k < a && #[trigger] numbers[k] == m;
                assert(numbers[k] < numbers[a]);
            }
        } else {
            assert(is_scanned(numbers, a, b, n, i));
        }
    }
    if new_head != head {
        assert(has(files, here, b) && mark(entry_at(files, here, b)) == new_head);
    }
}

proof fn scan_file(files: Files, numbers: Seq<u64>, a: int, head: u64, next: u64)
    requires
        0 <= a < numbers.len(),
        scan_ok(files, numbers, a, files[numbers[a]].all.len() as int, head, next),
        forall|k: int, l: int| 0 <= k < l < numbers.len() ==> #[trigger] numbers[k] < #[trigger] numbers[l],
    ensures scan_ok(files, numbers, a + 1, 0, head, next),
{
    let b = files[numbers[a]].all.len() as int;
    assert forall|n: u64, i: int| #[trigger] has(files, n, i) && is_scanned(numbers, a + 1, 0, n, i)
        implies is_scanned(numbers, a, b, n, i) by {
        let k = choose|k: int| 0 <= k < a + 1 && #[trigger] numbers[k] == n;
        assert(numbers[k] == n);
    }
}

/// The main theorem. Whatever moment the agent or its machine stops at, each payload that the
/// queue has accepted is safe at the server, or a restart takes it up again.
pub proof fn nothing_is_lost(queue: Queue, restarted: Queue, batch: (u64, Seq<u8>))
    requires
        queue.inv(),
        crash(queue.dir(), restarted.dir()),
        restarted.is_opened(),
        queue.accepted().contains(batch),
    ensures received(batch.1) || restarted.accepted().contains(batch),
{
    if !received(batch.1) {
        let (files, after) = (queue.journal.files(), restarted.journal.files());
        committed_records_survive(queue.journal, restarted.dir());
        assert(queue.waits(batch));
        let (n, i) = choose|n: u64, i: int| #[trigger] is_safe(files, n, i, batch)
            && queue.journal.is_live(n) && n >= queue.reading;
        assert(found_in(restarted.dir()).dom().contains(n));
        assert(after[n].all[i] == files[n].all[i]);
        assert(has(after, n, i));
        if restarted.head != 0 {
            let (m, j) = choose|m: u64, j: int| #[trigger] has(after, m, j) && mark(entry_at(after, m, j))
                == restarted.head;
            assert(found_in(restarted.dir()).dom().contains(m));
            assert(after[m].all[j] == files[m].all[j]);
            assert(has(files, m, j));
        }
    }
}

/// A restart never finds the queue out of order, which would keep it from starting.
pub proof fn order_survives(queue: Queue, after: DirView)
    requires queue.inv(), crash(queue.dir(), after),
    ensures is_ordered(found_in(after)),
{
    let (files, found) = (queue.journal.files(), found_in(after));
    committed_records_survive(queue.journal, after);
    assert forall|n: u64, i: int| #[trigger] has(found, n, i) implies has(files, n, i) && entry_at(
        found,
        n,
        i,
    ) == entry_at(files, n, i) by {
        assert(found.dom().contains(n));
        assert(found[n].all[i] == files[n].all[i]);
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;

    fn open(dir: &Path) -> (Queue, Found) {
        Queue::open(Location::from(dir.to_path_buf())).unwrap()
    }

    fn send_all(queue: &mut Queue) -> Vec<String> {
        let mut sent = vec![];
        while let Some(item) = queue.first().unwrap() {
            let receipt = item.deliver(|bytes| {
                sent.push(String::from_utf8(bytes.to_vec()).unwrap());
                true
            });
            queue.confirm(receipt.unwrap());
        }
        sent
    }

    fn files(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn keeps_what_was_not_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let (mut queue, found) = open(dir.path());
        assert!(found.state.is_empty() && queue.first().unwrap().is_none());
        for n in 0..5 {
            queue.push(format!("p{n}").as_bytes(), b"start").unwrap();
        }
        for _ in 0..2 {
            let item = queue.first().unwrap().unwrap();
            assert!(queue.first().unwrap().unwrap().deliver(|_| false).is_none());
            queue.confirm(item.deliver(|_| true).unwrap());
        }
        let (mut queue, found) = open(dir.path());
        assert_eq!(found.state, b"start");
        assert_eq!(found.since.len(), 5);
        queue.push(b"p5", b"later").unwrap();
        assert_eq!(send_all(&mut queue), ["p2", "p3", "p4", "p5"]);
        assert_eq!(files(dir.path()), 1);
        queue.push(b"p6", b"").unwrap();
        assert_eq!(send_all(&mut queue), ["p6"]);
        assert_eq!(files(dir.path()), 1);
        let (mut queue, found) = open(dir.path());
        assert_eq!(found.state, b"later");
        assert_eq!(found.since, [b"p5", b"p6"]);
        assert!(send_all(&mut queue).is_empty());
    }

    #[test]
    fn a_receipt_counts_once_and_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut queue, _) = open(dir.path());
        queue.push(b"a", b"").unwrap();
        queue.push(b"b", b"").unwrap();
        let first = queue.first().unwrap().unwrap().deliver(|_| true).unwrap();
        let again = queue.first().unwrap().unwrap().deliver(|_| true).unwrap();
        queue.confirm(first);
        queue.confirm(again);
        assert_eq!(send_all(&mut queue), ["b"]);
    }

    #[test]
    fn deletes_files_whose_batches_have_arrived() {
        let dir = tempfile::tempdir().unwrap();
        let (mut queue, _) = open(dir.path());
        let payload = "x".repeat(1 << 20);
        for _ in 0..10 {
            queue.push(payload.as_bytes(), b"").unwrap();
        }
        assert_eq!(files(dir.path()), 3);
        assert_eq!(send_all(&mut queue).len(), 10);
        assert_eq!(files(dir.path()), 1);
        assert!(queue.len_on_disk() < 5 << 20);
    }

    /// Cuts the log at each byte, as a power loss could, or damages its end.
    #[test]
    fn any_first_part_of_the_log_can_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        let (mut queue, _) = open(dir.path());
        for n in 0..4 {
            queue.push(format!("p{n}").as_bytes(), b"").unwrap();
        }
        let path = dir.path().join(format!("{:020}.log", 1));
        let whole = fs::read(&path).unwrap();
        let mut last = 0;
        for length in 0..=whole.len() {
            fs::write(&path, [&whole[..length], &[0; 20]].concat()).unwrap();
            let count = open(dir.path()).1.since.len();
            assert!(count == last || count == last + 1);
            last = count;
        }
        assert_eq!(last, 4);
    }
}
