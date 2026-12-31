//! A log in numbered files. Once `append` has returned, its records are found after any crash.

use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
use crate::disk::{DirView, FileView, crash, grown, is_fresh};
use crate::{
    disk::{Dir, Error, Location, error},
    frame::*,
};

verus! {

/// What the proofs know of a file.
pub struct Kept {
    /// All records that may be in it, also those whose write failed.
    pub all: Seq<Record>,
    /// How many of them are certain to be there after a crash.
    pub committed: nat,
}

pub type Files = Map<u64, Kept>;

pub open spec fn no_records() -> Kept {
    Kept { all: Seq::empty(), committed: 0 }
}

pub open spec fn file_ok(f: FileView, kept: Kept) -> bool {
    &&& kept.committed <= kept.all.len()
    &&& f.durable <= f.written.len()
    &&& kept.committed > 0 ==> f.durable > 0
    &&& forall|k: int| f.durable <= k <= f.written.len() ==> is_start(parse(#[trigger] f.written.take(k)), kept)
}

/// Whether these are the first records of the file, with at least the committed ones.
pub open spec fn is_start(found: Seq<Record>, kept: Kept) -> bool {
    kept.committed <= found.len() <= kept.all.len() && found == kept.all.take(found.len() as int)
}

/// Holds for the file that takes new records.
pub open spec fn open_ok(f: FileView, kept: Kept) -> bool {
    &&& all_valid(kept.all)
    &&& f.written == encode(kept.all)
    &&& encode(kept.all.take(kept.committed as int)).len() <= f.durable
    &&& !f.deleted
}

/// The records of a directory that was just opened.
pub open spec fn found_in(d: DirView) -> Files {
    Map::new(
        d.dom(),
        |n: u64| Kept { all: parse(d[n].written), committed: parse(d[n].written).len() },
    )
}

/// If a file has some first part of the encoded records, then any cut is some first part of the
/// records.
proof fn part_is_ok(f: FileView, kept: Kept, k: int)
    requires
        all_valid(kept.all),
        kept.committed <= kept.all.len(),
        0 <= k <= encode(kept.all).len(),
        f.written == encode(kept.all).take(k),
        encode(kept.all.take(kept.committed as int)).len() <= f.durable <= f.written.len(),
    ensures file_ok(f, kept),
{
    let whole = encode(kept.all);
    if kept.committed > 0 {
        encode_grows(kept.all.take(kept.committed as int));
    }
    assert forall|k: int| f.durable <= k <= f.written.len() implies is_start(
        parse(#[trigger] f.written.take(k)),
        kept,
    ) by {
        assert(f.written.take(k) =~= whole.take(k));
        let n = parse_of_cut(kept.all, k);
        assert(encode(kept.all.take(kept.committed as int)).len() <= k);
    }
}

pub struct Listed {
    pub number: u64,
    pub size: u64,
}

/// Shows that records are safe on the disk.
#[derive(Clone, Copy)]
pub struct Durable {
    _created_here: (),
}

pub struct Journal {
    dir: Dir,
    /// The files that are there, with ascending numbers.
    list: Vec<Listed>,
    /// Greater than the number of any file so far.
    next: u64,
    /// Whether the last file takes more records.
    is_open: bool,
    written_bytes: u64,
    durable_bytes: u64,
    files: Ghost<Files>,
}

impl Journal {
    pub closed spec fn dir(&self) -> DirView {
        self.dir@
    }

    /// The records of all files, also of the deleted ones, which power loss may bring back.
    pub closed spec fn files(&self) -> Files {
        self.files@
    }

    pub closed spec fn is_live(&self, n: u64) -> bool {
        self.dir@.dom().contains(n) && !self.dir@[n].deleted
    }

    pub closed spec fn takes_records(&self) -> bool {
        self.is_open
    }

    /// The number of the file that the next records go to.
    pub closed spec fn target(&self) -> u64 {
        if self.is_open { self.list@.last().number } else { self.next }
    }

    pub closed spec fn inv(&self) -> bool {
        &&& self.files@.dom() == self.dir@.dom()
        &&& forall|n: u64| #[trigger] self.dir@.dom().contains(n) ==> n < self.next
            && file_ok(self.dir@[n], self.files@[n])
        &&& self.list_ok()
        &&& self.is_open ==> self.open_ok()
    }

    closed spec fn list_ok(&self) -> bool {
        &&& forall|n: u64| #[trigger] self.is_live(n) ==> self.is_listed(n)
        &&& forall|i: int| 0 <= i < self.list@.len() ==> self.is_live((#[trigger] self.list@[i]).number)
        &&& forall|i: int, j: int| 0 <= i < j < self.list@.len()
            ==> (#[trigger] self.list@[i]).number < (#[trigger] self.list@[j]).number
    }

    closed spec fn open_ok(&self) -> bool {
        let last = self.list@.last().number;
        &&& self.list@.len() > 0
        &&& self.next == last + 1
        &&& self.written_bytes == self.dir@[last].written.len()
        &&& self.durable_bytes == self.dir@[last].durable
        &&& open_ok(self.dir@[last], self.files@[last])
    }

    /// What holds after the first file of the list was deleted.
    proof fn first_deleted(&self, before: Journal)
        requires
            before.inv(),
            before.list@.len() > 0,
            before.is_open ==> before.list@.len() > 1,
            self.list@ == before.list@.remove(0),
            self.files@ == before.files@,
            self.is_open == before.is_open,
            self.next == before.next,
            self.written_bytes == before.written_bytes,
            self.durable_bytes == before.durable_bytes,
            self.dir@ == before.dir@.insert(
                before.list@[0].number,
                FileView { deleted: true, ..before.dir@[before.list@[0].number] },
            ),
        ensures
            self.inv(),
            self.target() == before.target(),
            forall|n: u64| #[trigger] self.is_live(n) == (before.is_live(n) && n
                != before.list@[0].number),
    {
        let gone = before.list@[0].number;
        assert(before.is_live(before.list@[0].number));
        assert(self.files@.dom() =~= self.dir@.dom());
        assert forall|n: u64| #[trigger] self.dir@.dom().contains(n) implies n < self.next
            && file_ok(self.dir@[n], self.files@[n]) by {
            assert(before.dir@.dom().contains(n));
            assert(file_ok(before.dir@[n], before.files@[n]));
        }
        assert forall|i: int| 0 <= i < self.list@.len() implies (#[trigger] self.list@[i])
            == before.list@[i + 1] && gone < self.list@[i].number by {
            assert(before.list@[0].number < before.list@[i + 1].number);
        }
        assert forall|n: u64| #[trigger] self.is_live(n) implies self.is_listed(n) by {
            assert(before.is_live(n));
            assert(before.is_listed(n));
            let i = choose|i: int| 0 <= i < before.list@.len()
                && (#[trigger] before.list@[i]).number == n;
            assert(self.list@[i - 1].number == n);
        }
        assert forall|i: int| 0 <= i < self.list@.len() implies self.is_live(
            (#[trigger] self.list@[i]).number,
        ) by {
            assert(before.is_live(before.list@[i + 1].number));
        }
        assert forall|i: int, j: int| 0 <= i < j < self.list@.len() implies (
        #[trigger] self.list@[i]).number < (#[trigger] self.list@[j]).number by {
            assert(before.list@[i + 1].number < before.list@[j + 1].number);
        }
        if self.is_open {
            assert(self.list@.last() == before.list@.last());
            assert(before.list@[0].number < before.list@[before.list@.len() - 1].number);
        }
    }

    /// The list stays right if the same files are there.
    proof fn list_stays(&self, before: Journal)
        requires
            before.list_ok(),
            forall|n: u64| #[trigger] self.is_live(n) == before.is_live(n),
            self.list@.len() == before.list@.len(),
            forall|i: int| 0 <= i < self.list@.len() ==> (#[trigger] self.list@[i]).number
                == before.list@[i].number,
        ensures self.list_ok(),
    {
        assert forall|n: u64| #[trigger] self.is_live(n) implies self.is_listed(n) by {
            assert(before.is_live(n));
            assert(before.is_listed(n));
            let i = choose|i: int| 0 <= i < before.list@.len()
                && (#[trigger] before.list@[i]).number == n;
            assert(self.list@[i].number == n);
        }
        assert forall|i: int| 0 <= i < self.list@.len() implies self.is_live(
            (#[trigger] self.list@[i]).number,
        ) by {
            assert(before.is_live(before.list@[i].number));
        }
        assert forall|i: int, j: int| 0 <= i < j < self.list@.len() implies (
        #[trigger] self.list@[i]).number < (#[trigger] self.list@[j]).number by {
            assert(before.list@[i].number < before.list@[j].number);
        }
    }

    pub closed spec fn is_listed(&self, n: u64) -> bool {
        exists|i: int| 0 <= i < self.list@.len() && (#[trigger] self.list@[i]).number == n
    }

    /// The files after these records went to the target.
    pub open spec fn with(&self, records: Seq<Record>, is_synced: bool) -> Files {
        let n = self.target();
        let kept = if self.takes_records() { self.files()[n] } else { no_records() };
        let all = kept.all + records;
        let committed = if is_synced { all.len() } else { kept.committed };
        self.files().insert(n, Kept { all, committed })
    }

    /// What holds in every state, for those who build on this.
    pub proof fn facts(&self)
        requires self.inv(),
        ensures
            forall|n: u64| #[trigger] self.files().dom().contains(n) ==> self.files()[n].committed
                <= self.files()[n].all.len(),
            forall|n: u64| #[trigger] self.is_live(n) ==> self.files().dom().contains(n),
            forall|n: u64| #[trigger] self.files().dom().contains(n) ==> n <= self.target(),
            !self.takes_records() ==> !self.files().dom().contains(self.target()),
            self.takes_records() ==> self.is_live(self.target()),
    {
        if self.is_open {
            let last = self.list@.last();
            assert(self.is_live(self.list@[self.list@.len() - 1].number));
            assert(self.files().dom().contains(last.number));
        }
        assert forall|n: u64| #[trigger] self.files().dom().contains(n) implies n <= self.target()
            && self.files()[n].committed <= self.files()[n].all.len() by {
            assert(self.dir@.dom().contains(n));
        }
    }

    /// Opens the log, and finds what a crash has left of it.
    pub fn open(location: Location) -> (result: Result<Journal, Error>)
        ensures
            result matches Ok(journal) ==> {
                &&& journal.inv()
                &&& is_fresh(journal.dir())
                &&& journal.files() == found_in(journal.dir())
                &&& !journal.takes_records()
                &&& forall|n: u64| #[trigger] journal.files().dom().contains(n) ==> journal.is_live(n)
            },
    {
        let (dir, numbers) = Dir::open(location)?;
        let mut list: Vec<Listed> = Vec::new();
        let mut next: u64 = 1;
        let mut i = 0;
        while i < numbers.len()
            invariant
                i <= numbers.len(),
                i == list.len(),
                forall|j: int| 0 <= j < i ==> (#[trigger] list@[j]).number == numbers@[j],
                forall|j: int| 0 <= j < i ==> #[trigger] numbers@[j] < next,
                forall|j: int| 0 <= j < numbers@.len() ==> #[trigger] numbers@[j] < u64::MAX,
                forall|a: int, b: int| 0 <= a < b < numbers@.len() ==> numbers@[a] < numbers@[b],
            decreases numbers.len() - i,
        {
            let number = numbers[i];
            list.push(Listed { number, size: dir.size(number) });
            next = number + 1;
            i += 1;
        }
        let files = Ghost(found_in(dir@));
        let journal = Journal { dir, list, next, is_open: false, written_bytes: 0, durable_bytes: 0, files };
        proof {
            assert(journal.files@.dom() =~= journal.dir@.dom());
            assert forall|n: u64| #[trigger] journal.dir@.dom().contains(n) implies n < journal.next
                && file_ok(journal.dir@[n], journal.files@[n]) by {
                assert(numbers@.contains(n));
                let f = journal.dir@[n];
                assert(f.written.take(f.written.len() as int) =~= f.written);
                let all = parse(f.written);
                assert(all.take(all.len() as int) =~= all);
            }
            assert forall|n: u64| #[trigger] journal.is_live(n) implies journal.is_listed(n) by {
                assert(numbers@.contains(n));
                let j = choose|j: int| 0 <= j < numbers@.len() && numbers@[j] == n;
                assert(journal.list@[j].number == n);
            }
            assert forall|j: int| 0 <= j < journal.list@.len() implies journal.is_live(
                (#[trigger] journal.list@[j]).number,
            ) by {
                assert(numbers@.contains(numbers@[j]));
            }
        }
        Ok(journal)
    }

    /// The files that are there, with ascending numbers.
    pub fn list(&self) -> (list: &Vec<Listed>)
        requires self.inv(),
        ensures
            forall|i: int| 0 <= i < list@.len() ==> self.is_live((#[trigger] list@[i]).number),
            forall|n: u64| #[trigger] self.is_live(n) ==> exists|i: int| 0 <= i < list@.len()
                && (#[trigger] list@[i]).number == n,
            forall|i: int, j: int| 0 <= i < j < list@.len() ==> (#[trigger] list@[i]).number
                < (#[trigger] list@[j]).number,
    {
        proof {
            assert forall|n: u64| #[trigger] self.is_live(n) implies exists|i: int| 0 <= i
                < self.list@.len() && (#[trigger] self.list@[i]).number == n by {
                assert(self.is_listed(n));
            }
        }
        &self.list
    }

    /// Makes later numbers greater than this one, which a user has seen before.
    pub fn start_after(&mut self, number: u64)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            final(self).files() == old(self).files(),
            final(self).dir() == old(self).dir(),
    {
        if !self.is_open && self.next <= number && number < u64::MAX {
            self.next = number + 1;
            proof {
                self.list_stays(*old(self));
            }
        }
    }

    /// The records of a file up to the first one that is damaged.
    pub fn read(&self, number: u64) -> (result: Result<Vec<Vec<u8>>, Error>)
        requires self.inv(),
        ensures
            result matches Ok(records) ==> self.is_live(number) && is_start(
                deep(records@),
                self.files()[number],
            ),
    {
        let mut i = 0;
        while i < self.list.len()
            invariant self.inv(),
            decreases self.list.len() - i,
        {
            if self.list[i].number == number {
                assert(self.is_live(self.list@[i as int].number));
                let bytes = self.dir.read(number)?;
                assert(file_ok(self.dir@[number], self.files@[number]));
                return Ok(read_records(&bytes));
            }
            i += 1;
        }
        Err(error("There is no such file in the log"))
    }

    /// Closes the file after an error, so that nothing follows a record that is cut short.
    fn close(&mut self)
        requires
            old(self).files@.dom() == old(self).dir@.dom(),
            forall|n: u64| #[trigger] old(self).dir@.dom().contains(n) ==> n < old(self).next
                && file_ok(old(self).dir@[n], old(self).files@[n]),
            old(self).list_ok(),
        ensures
            final(self).inv(),
            final(self).files() == old(self).files(),
            !final(self).takes_records(),
            final(self).target() == old(self).next,
            final(self).next == old(self).next,
            forall|n: u64| #[trigger] final(self).is_live(n) == old(self).is_live(n),
    {
        self.dir.cut(self.durable_bytes);
        self.is_open = false;
        proof {
            self.list_stays(*old(self));
        }
    }

    fn start_file(&mut self) -> (result: Result<(), Error>)
        requires old(self).inv(), !old(self).is_open,
        ensures
            final(self).inv(),
            final(self).takes_records() == (result is Ok),
            final(self).files() == old(self).files() || final(self).files() == old(self).with(
                Seq::empty(),
                false,
            ),
            final(self).target() >= old(self).target(),
            result is Ok ==> final(self).files() == old(self).with(Seq::empty(), false)
                && final(self).target() == old(self).target() && final(self).written_bytes == 0,
            forall|n: u64| n != old(self).target() ==> #[trigger] final(self).is_live(n) == old(
                self,
            ).is_live(n),
    {
        let number = self.next;
        if number == u64::MAX {
            return Err(error("The log has no more file numbers"));
        }
        assert(!self.dir@.dom().contains(number));
        let created = self.dir.create(number);
        self.next = number + 1;
        self.files = Ghost(self.files@.insert(number, no_records()));
        proof {
            assert(no_records().all + Seq::<Record>::empty() =~= Seq::<Record>::empty());
            assert(self.files@ == old(self).with(Seq::empty(), false));
            assert(self.files@.dom() =~= self.dir@.dom());
            let f = self.dir@[number];
            assert(no_records().all.take(0) =~= Seq::<Record>::empty());
            assert(f.written =~= encode(no_records().all).take(0));
            part_is_ok(f, no_records(), 0);
        }
        if let Err(e) = created {
            proof {
                self.list_stays(*old(self));
            }
            return Err(e);
        }
        self.list.push(Listed { number, size: 0 });
        self.is_open = true;
        self.written_bytes = 0;
        self.durable_bytes = 0;
        proof {
            let (list, before) = (self.list@, old(self).list@);
            assert(list.last().number == number);
            assert forall|n: u64| #[trigger] self.is_live(n) implies self.is_listed(n) by {
                if n == number {
                    assert(list[list.len() - 1].number == n);
                } else {
                    assert(old(self).is_live(n));
                    assert(old(self).is_listed(n));
                    let i = choose|i: int| 0 <= i < before.len() && (#[trigger] before[i]).number == n;
                    assert(list[i].number == n);
                }
            }
            assert forall|i: int| 0 <= i < list.len() implies self.is_live(
                (#[trigger] list[i]).number,
            ) by {
                if i < before.len() {
                    assert(old(self).is_live(before[i].number));
                }
            }
            assert forall|i: int, j: int| 0 <= i < j < list.len() implies (#[trigger] list[i]).number
                < (#[trigger] list[j]).number by {
                assert(old(self).is_live(before[i].number));
                if j < before.len() {
                    assert(before[i].number < before[j].number);
                }
            }
        }
        Ok(())
    }

    /// Adds the records, and returns once they are durable, or if not `sync`, once they are
    /// written. After an error they may or may not be found later, but those before them are.
    #[verifier::rlimit(60)]
    pub fn append(&mut self, records: &[&[u8]], sync: bool) -> (result: Result<(), Error>)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            result is Ok ==> final(self).files() == old(self).with(views(records@), sync)
                && final(self).takes_records() && final(self).target() == old(self).target(),
            result is Err ==> !final(self).takes_records() && {
                ||| final(self).files() == old(self).files()
                ||| final(self).files() == old(self).with(views(records@), false)
                ||| final(self).files() == old(self).with(Seq::empty(), false)
            },
            forall|n: u64| n != old(self).target() ==> #[trigger] final(self).is_live(n) == old(
                self,
            ).is_live(n),
            old(self).takes_records() ==> final(self).is_live(old(self).target()),
            final(self).target() >= old(self).target(),
    {
        proof {
            self.facts();
        }
        let bytes = write_records(records);
        let room = if self.is_open { u64::MAX - self.written_bytes } else { u64::MAX };
        let bytes = match bytes {
            Some(bytes) if bytes.len() as u64 <= room => bytes,
            _ => {
                if self.is_open {
                    self.close();
                }
                return Err(error("The size of a log record is out of range"));
            }
        };
        if !self.is_open {
            self.start_file()?;
        }
        let ghost middle = *self;
        let last = self.list.len() - 1;
        let number = self.list[last].number;
        let ghost kept = self.files@[number];
        let ghost all = kept.all + views(records@);
        proof {
            encode_concat(kept.all, views(records@));
            assert(all_valid(all)) by {
                assert forall|i: int| 0 <= i < all.len() implies is_valid(#[trigger] all[i]) by {
                    if i < kept.all.len() {
                        assert(is_valid(kept.all[i]));
                    } else {
                        assert(is_valid(views(records@)[i - kept.all.len()]));
                    }
                }
            }
            assert(all.take(kept.committed as int) =~= kept.all.take(kept.committed as int));
            assert(self.dir@.dom().contains(number)) by {
                assert(self.is_live(self.list@[last as int].number));
            }
            assert(file_ok(self.dir@[number], kept));
        }
        let written = self.dir.write(number, &bytes);
        self.files = Ghost(self.files@.insert(number, Kept { all, committed: kept.committed }));
        proof {
            let f = self.dir@[number];
            let whole = encode(all);
            let k = if written is Ok {
                assert(f.written =~= whole.take(whole.len() as int));
                whole.len() as int
            } else {
                let k = choose|k: int| 0 <= k <= bytes@.len() && self.dir@ == middle.dir@.insert(
                    number,
                    grown(middle.dir@[number], #[trigger] bytes@.take(k)),
                );
                assert(f.written =~= whole.take(middle.dir@[number].written.len() + k));
                middle.dir@[number].written.len() + k
            };
            part_is_ok(f, self.files@[number], k);
            assert(self.files@.dom() =~= self.dir@.dom());
            self.list_stays(middle);
            assert(self.files@ =~= old(self).with(views(records@), false));
            assert(number == old(self).target());
            assert forall|n: u64| n != number implies #[trigger] self.is_live(n) == old(
                self,
            ).is_live(n) by {
                assert(self.is_live(n) == middle.is_live(n));
            }
        }
        let ghost failed = *self;
        if let Err(e) = written {
            self.close();
            return Err(e);
        }
        self.written_bytes = self.written_bytes + bytes.len() as u64;
        proof {
            assert(self.dir@[number].written =~= encode(all));
            self.list_stays(middle);
        }
        if sync {
            let ghost middle = *self;
            if let Err(e) = self.dir.sync(number) {
                proof {
                    self.list_stays(middle);
                    assert forall|n: u64| n != number implies #[trigger] self.is_live(n) == old(
                        self,
                    ).is_live(n) by {
                        assert(self.is_live(n) == failed.is_live(n));
                    }
                }
                self.close();
                return Err(e);
            }
            self.files = Ghost(self.files@.insert(number, Kept { all, committed: all.len() }));
            self.durable_bytes = self.written_bytes;
            proof {
                assert(all.take(all.len() as int) =~= all);
                let whole = encode(all);
                assert(self.dir@[number].written =~= whole.take(whole.len() as int));
                part_is_ok(self.dir@[number], self.files@[number], whole.len() as int);
                assert(self.files@.dom() =~= self.dir@.dom());
                self.list_stays(middle);
                assert(self.files@ =~= old(self).with(views(records@), true));
            }
        }
        let ghost middle = *self;
        self.list.set(last, Listed { number, size: self.written_bytes });
        proof {
            self.list_stays(middle);
            assert forall|n: u64| n != number implies #[trigger] self.is_live(n) == old(
                self,
            ).is_live(n) by {
                assert(self.is_live(n) == failed.is_live(n));
            }
        }
        Ok(())
    }

    pub fn is_open(&self) -> (is_open: bool)
        ensures is_open == self.takes_records(),
    {
        self.is_open
    }

    /// The bytes of the file that takes records, or 0.
    pub fn open_size(&self) -> (bytes: u64)
        requires self.inv(),
    {
        if self.is_open { self.written_bytes } else { 0 }
    }

    /// The bytes of all files.
    pub fn size(&self) -> (bytes: u64)
        requires self.inv(),
    {
        let mut bytes: u64 = 0;
        let mut i = 0;
        while i < self.list.len()
            decreases self.list.len() - i,
        {
            bytes = bytes.saturating_add(self.list[i].size);
            i += 1;
        }
        bytes
    }

    /// Makes the records durable. Only this can create what a success reply needs.
    pub fn commit(&mut self, records: &[&[u8]]) -> (result: Result<Durable, Error>)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            result is Ok ==> final(self).files() == old(self).with(views(records@), true),
    {
        match self.append(records, true) {
            Ok(()) => Ok(Durable { _created_here: () }),
            Err(error) => Err(error),
        }
    }

    /// Lets the next records go to a new file. Returns a number that all files so far are below
    /// or have.
    pub fn rotate(&mut self) -> (through: u64)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            !final(self).takes_records(),
            final(self).target() >= old(self).target(),
            final(self).dir() == old(self).dir(),
            final(self).files() == old(self).files(),
            forall|n: u64| #[trigger] final(self).files().dom().contains(n) ==> n <= through,
            forall|n: u64| #[trigger] final(self).is_live(n) == old(self).is_live(n),
    {
        self.is_open = false;
        proof {
            self.list_stays(*old(self));
        }
        if self.next == 0 { 0 } else { self.next - 1 }
    }

    /// Deletes the files up to this number, apart from the one that takes records.
    pub fn delete_through(&mut self, number: u64) -> (result: Result<(), Error>)
        requires old(self).inv(),
        ensures
            final(self).inv(),
            final(self).files() == old(self).files(),
            final(self).takes_records() == old(self).takes_records(),
            final(self).target() == old(self).target(),
            forall|n: u64| #[trigger] final(self).is_live(n) ==> old(self).is_live(n),
            forall|n: u64| n > number ==> #[trigger] final(self).is_live(n) == old(self).is_live(n),
    {
        while self.list.len() > 0
            invariant
                self.inv(),
                self.files() == old(self).files(),
                self.takes_records() == old(self).takes_records(),
                self.target() == old(self).target(),
                forall|n: u64| #[trigger] self.is_live(n) ==> old(self).is_live(n),
                forall|n: u64| n > number ==> #[trigger] self.is_live(n) == old(self).is_live(n),
            decreases self.list.len(),
        {
            let oldest = self.list[0].number;
            if oldest > number || (self.is_open && self.list.len() == 1) {
                break;
            }
            let ghost middle = *self;
            assert(self.is_live(self.list@[0].number));
            if let Err(e) = self.dir.delete(oldest) {
                assert(self.dir@ == middle.dir@);
                proof {
                    assert forall|n: u64| #[trigger] self.is_live(n) == middle.is_live(n) by {}
                    self.list_stays(middle);
                }
                return Err(e);
            }
            self.list.remove(0);
            proof {
                self.first_deleted(middle);
            }
        }
        Ok(())
    }
}

/// After any crash, a restart finds the committed records of each file that was not deleted.
pub proof fn committed_records_survive(journal: Journal, after: DirView)
    requires journal.inv(), crash(journal.dir(), after),
    ensures
        forall|n: u64| #[trigger] found_in(after).dom().contains(n) ==> journal.files().dom().contains(n)
            && is_start(found_in(after)[n].all, journal.files()[n]),
        forall|n: u64| #[trigger] journal.is_live(n) && journal.files()[n].committed > 0
            ==> found_in(after).dom().contains(n),
{
    assert forall|n: u64| #[trigger] found_in(after).dom().contains(n) implies journal.files().dom().contains(n)
        && is_start(found_in(after)[n].all, journal.files()[n]) by {
        assert(after.dom().contains(n));
        assert(file_ok(journal.dir@[n], journal.files@[n]));
    }
    assert forall|n: u64| #[trigger] journal.is_live(n) && journal.files()[n].committed > 0
        implies found_in(after).dom().contains(n) by {
        assert(file_ok(journal.dir@[n], journal.files@[n]));
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn open(dir: &Path) -> (Journal, Vec<(u64, Vec<u8>)>) {
        let journal = Journal::open(Location::from(dir.to_path_buf())).unwrap();
        let mut found = vec![];
        for file in journal.list() {
            let records = journal.read(file.number).unwrap();
            found.extend(records.into_iter().map(|record| (file.number, record)));
        }
        (journal, found)
    }

    #[test]
    fn finds_what_was_appended() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, found) = open(dir.path());
        assert!(found.is_empty());
        journal.append(&[b"a", b"bc"], true).unwrap();
        assert_eq!(journal.rotate(), 1);
        journal.append(&[b"d"], true).unwrap();
        let all = [(1, b"a".to_vec()), (1, b"bc".to_vec()), (2, b"d".to_vec())];
        assert_eq!(open(dir.path()).1, all);
        journal.delete_through(5).unwrap();
        let (mut journal, found) = open(dir.path());
        assert_eq!(found, all[2..]);
        journal.start_after(7);
        journal.append(&[b"e"], true).unwrap();
        assert_eq!(open(dir.path()).1.last(), Some(&(8, b"e".to_vec())));
        assert!(journal.append(&[b""], true).is_err());
    }

    #[test]
    fn an_error_does_not_hide_later_records() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _) = open(dir.path());
        journal.append(&[b"a"], true).unwrap();
        journal.dir.break_for_test(1);
        assert!(journal.append(&[b"lost"], true).is_err());
        journal.append(&[b"b"], true).unwrap();
        let found: Vec<_> = open(dir.path()).1.into_iter().map(|(_, r)| r).collect();
        assert_eq!(found, [b"a".to_vec(), b"b".to_vec()]);
    }
}
