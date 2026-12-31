//! All that the proofs assume about the operating system. Nothing here is proven: each function
//! promises in its `ensures` what the file system does.
//!
//! * A write reaches the page cache, and may be partial if it fails.
//! * After a sync that succeeded, all that was written survives power loss.
//! * Of what was not synced, power loss leaves some first part. Holes and damage behind that part
//!   do not read as records, since their checksums are wrong.
//! * Synced data does not change on its own.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
use crate::frame::parse;

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn file_path(dir: &Path, number: u64) -> PathBuf {
    dir.join(format!("{number:020}.log"))
}

fn numbers(dir: &Path) -> io::Result<Vec<u64>> {
    let mut numbers = vec![];
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.strip_suffix(".log")?.parse::<u64>().ok());
        // the last number is never used, so that there is always a next one
        numbers.extend(number.filter(|number| *number < u64::MAX));
    }
    numbers.sort_unstable();
    Ok(numbers)
}

fn open_dir(dir: &Path) -> io::Result<Vec<u64>> {
    fs::create_dir_all(dir)?;
    sync_dir(dir.parent().filter(|parent| parent.is_dir()).unwrap_or(dir))?;
    let numbers = numbers(dir)?;
    for number in &numbers {
        // what only the page cache has must not count as saved
        File::open(file_path(dir, *number))?.sync_all()?;
    }
    sync_dir(dir)?;
    Ok(numbers)
}

fn create(dir: &Path, number: u64) -> io::Result<File> {
    let path = file_path(dir, number);
    let file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(&path)?;
    sync_dir(dir).inspect_err(|_| {
        let _ = fs::remove_file(&path);
    })?;
    Ok(file)
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Error {}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        error.0
    }
}

impl From<PathBuf> for Location {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

verus! {

#[verifier::external_body]
pub struct Error(io::Error);

#[verifier::external_body]
pub fn error(message: &'static str) -> Error {
    Error(io::Error::other(message))
}

/// The path of a directory.
#[verifier::external_body]
pub struct Location(PathBuf);

pub struct FileView {
    /// As running programs see it.
    pub written: Seq<u8>,
    /// How much of it survives power loss.
    pub durable: nat,
    /// Whether it was deleted. Power loss may bring it back.
    pub deleted: bool,
}

pub type DirView = Map<u64, FileView>;

/// A directory of files, of which only one is open for writing.
#[verifier::external_body]
pub struct Dir {
    path: PathBuf,
    open: Option<File>,
}

impl View for Dir {
    type V = DirView;

    uninterp spec fn view(&self) -> DirView;
}

/// What may be found in a file later, also after a crash or power loss.
pub open spec fn reads_as(f: FileView, bytes: Seq<u8>) -> bool {
    exists|k: int| f.durable <= k <= f.written.len()
        && parse(bytes) == parse(#[trigger] f.written.take(k))
}

/// What a crash, power loss or restart may do to the directory.
pub open spec fn crash(before: DirView, after: DirView) -> bool {
    &&& forall|n: u64| #[trigger] after.dom().contains(n) ==> before.dom().contains(n)
        && reads_as(before[n], after[n].written)
    // a new file is only certain to stay once something in it was synced
    &&& forall|n: u64| #[trigger] before.dom().contains(n) && !before[n].deleted
        && before[n].durable > 0 ==> after.dom().contains(n)
}

/// A directory that was just opened: it has only what survived, and that is durable.
pub open spec fn is_fresh(d: DirView) -> bool {
    forall|n: u64| #[trigger] d.dom().contains(n) ==> !d[n].deleted && d[n].durable
        == d[n].written.len()
}

pub open spec fn grown(f: FileView, more: Seq<u8>) -> FileView {
    FileView { written: f.written + more, ..f }
}

impl Dir {
    /// Also returns the numbers of its files in ascending order.
    #[verifier::external_body]
    pub fn open(location: Location) -> (result: Result<(Dir, Vec<u64>), Error>)
        ensures
            result matches Ok((dir, numbers)) ==> {
                &&& is_fresh(dir@)
                &&& forall|n: u64| #[trigger] dir@.dom().contains(n) <==> numbers@.contains(n)
                &&& forall|i: int, j: int| 0 <= i < j < numbers@.len() ==> numbers@[i] < numbers@[j]
                &&& forall|i: int| 0 <= i < numbers@.len() ==> #[trigger] numbers@[i] < u64::MAX
            },
    {
        let numbers = open_dir(&location.0).map_err(Error)?;
        Ok((Dir { path: location.0, open: None }, numbers))
    }

    #[verifier::external_body]
    pub fn read(&self, number: u64) -> (result: Result<Vec<u8>, Error>)
        requires self@.dom().contains(number), !self@[number].deleted,
        ensures
            result matches Ok(bytes) ==> reads_as(self@[number], bytes@),
    {
        fs::read(file_path(&self.path, number)).map_err(Error)
    }

    #[verifier::external_body]
    pub fn size(&self, number: u64) -> u64 {
        fs::metadata(file_path(&self.path, number)).map_or(0, |metadata| metadata.len())
    }

    /// Starts a new file, to which `write` and `sync` then go. After an error, power loss may
    /// still bring it back, but without any records.
    #[verifier::external_body]
    pub fn create(&mut self, number: u64) -> (result: Result<(), Error>)
        requires !old(self)@.dom().contains(number),
        ensures ({
            let new = FileView { written: Seq::empty(), durable: 0, deleted: false };
            match result {
                Ok(_) => final(self)@ == old(self)@.insert(number, new),
                Err(_) => final(self)@ == old(self)@.insert(number, FileView { deleted: true, ..new }),
            }
        }),
    {
        self.open = Some(create(&self.path, number).map_err(Error)?);
        Ok(())
    }

    #[verifier::external_body]
    #[allow(unused_variables)]
    pub fn write(&mut self, number: u64, bytes: &[u8]) -> (result: Result<(), Error>)
        requires old(self)@.dom().contains(number),
        ensures
            result is Ok ==> final(self)@ == old(self)@.insert(number, grown(old(self)@[number], bytes@)),
            result is Err ==> exists|k: int| 0 <= k <= bytes@.len() && final(self)@
                == old(self)@.insert(number, grown(old(self)@[number], #[trigger] bytes@.take(k))),
    {
        let file = self.open.as_mut().ok_or(error("No file is open"))?;
        file.write_all(bytes).map_err(Error)
    }

    #[verifier::external_body]
    #[allow(unused_variables)]
    pub fn sync(&mut self, number: u64) -> (result: Result<(), Error>)
        requires old(self)@.dom().contains(number),
        ensures
            result is Err ==> final(self)@ == old(self)@,
            result is Ok ==> final(self)@ == old(self)@.insert(number, FileView {
                durable: old(self)@[number].written.len(),
                ..old(self)@[number]
            }),
    {
        let file = self.open.as_mut().ok_or(error("No file is open"))?;
        file.sync_data().map_err(Error)
    }

    /// Closes the file after a failure, and tries to cut off what is not durable. Else a restart
    /// could find it in the page cache, although it never gets to the disk. No promise is made
    /// about it, since the longer file may come back.
    #[verifier::external_body]
    pub fn cut(&mut self, durable: u64)
        ensures final(self)@ == old(self)@,
    {
        if let Some(file) = self.open.take() {
            let _ = file.set_len(durable).and_then(|()| file.sync_all());
        }
    }

    #[verifier::external_body]
    pub fn delete(&mut self, number: u64) -> (result: Result<(), Error>)
        requires old(self)@.dom().contains(number),
        ensures ({
            let gone = old(self)@.insert(number, FileView { deleted: true, ..old(self)@[number] });
            match result {
                Ok(_) => final(self)@ == gone,
                Err(_) => final(self)@ == old(self)@,
            }
        }),
    {
        match fs::remove_file(file_path(&self.path, number)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error(e)),
            _ => Ok(()),
        }
    }
}

} // verus!

#[cfg(test)]
impl Dir {
    /// Makes all writes to the open file fail.
    pub fn break_for_test(&mut self, number: u64) {
        self.open = Some(File::open(file_path(&self.path, number)).unwrap());
    }
}
