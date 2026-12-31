//! The format of a log file: records one after another, each with its length and checksum. The
//! proofs say that whatever a crash leaves of a file reads as a prefix of what was written.

use vstd::{bytes::*, prelude::*, slice::slice_subrange};

verus! {

pub type Record = Seq<u8>;

pub const HEADER: usize = 8;

/// Larger records are refused, so that a length always fits its four bytes.
pub const MAX_RECORD: usize = 0x4000_0000;

pub uninterp spec fn checksum(bytes: Seq<u8>) -> u32;

#[verifier::external_body]
fn crc(bytes: &[u8]) -> (sum: u32)
    ensures sum == checksum(bytes@),
{
    crc32fast::hash(bytes)
}

pub open spec fn is_valid(r: Record) -> bool {
    0 < r.len() <= MAX_RECORD
}

pub open spec fn all_valid(rs: Seq<Record>) -> bool {
    forall|i: int| 0 <= i < rs.len() ==> is_valid(#[trigger] rs[i])
}

pub open spec fn frame(r: Record) -> Seq<u8> {
    spec_u32_to_le_bytes(r.len() as u32) + spec_u32_to_le_bytes(checksum(r)) + r
}

pub open spec fn encode(rs: Seq<Record>) -> Seq<u8>
    decreases rs.len(),
{
    if rs.len() == 0 { Seq::empty() } else { frame(rs[0]) + encode(rs.skip(1)) }
}

/// The record at the start, if it is whole and undamaged. A hole that the file system left reads
/// as an empty record, which is none.
pub open spec fn first(b: Seq<u8>) -> Option<Record> {
    if b.len() < HEADER {
        None
    } else {
        let len = spec_u32_from_le_bytes(b.subrange(0, 4)) as int;
        let sum = spec_u32_from_le_bytes(b.subrange(4, 8));
        if 0 < len <= b.len() - HEADER && checksum(b.subrange(8, 8 + len)) == sum {
            Some(b.subrange(8, 8 + len))
        } else {
            None
        }
    }
}

/// All records up to the first one that is incomplete or damaged.
pub open spec fn parse(b: Seq<u8>) -> Seq<Record>
    decreases b.len(),
{
    match first(b) {
        Some(r) => seq![r] + parse(b.skip(HEADER + r.len())),
        None => Seq::empty(),
    }
}

proof fn frame_parts(r: Record)
    requires is_valid(r),
    ensures
        frame(r).len() == HEADER + r.len(),
        frame(r).subrange(0, 4) == spec_u32_to_le_bytes(r.len() as u32),
        frame(r).subrange(4, 8) == spec_u32_to_le_bytes(checksum(r)),
        frame(r).skip(8) == r,
        spec_u32_from_le_bytes(frame(r).subrange(0, 4)) == r.len(),
        spec_u32_from_le_bytes(frame(r).subrange(4, 8)) == checksum(r),
{
    lemma_auto_spec_u32_to_from_le_bytes();
    let f = frame(r);
    let a = spec_u32_to_le_bytes(r.len() as u32);
    let b = spec_u32_to_le_bytes(checksum(r));
    assert(a.len() == 4 && b.len() == 4);
    assert(f.subrange(0, 4) =~= a);
    assert(f.subrange(4, 8) =~= b);
    assert(f.skip(8) =~= r);
}

/// A whole record is found, whatever follows it.
proof fn first_of_frame(r: Record, tail: Seq<u8>)
    requires is_valid(r),
    ensures
        first(frame(r) + tail) == Some(r),
        (frame(r) + tail).skip(HEADER + r.len()) == tail,
{
    frame_parts(r);
    let b = frame(r) + tail;
    assert(b.subrange(0, 4) =~= frame(r).subrange(0, 4));
    assert(b.subrange(4, 8) =~= frame(r).subrange(4, 8));
    assert(b.subrange(8, 8 + r.len() as int) =~= frame(r).skip(8));
    assert(b.skip(HEADER + r.len()) =~= tail);
}

/// A record that was cut short is not taken for one.
proof fn first_of_cut_frame(r: Record, k: int)
    requires is_valid(r), 0 <= k < frame(r).len(),
    ensures first(frame(r).take(k)) is None,
{
    frame_parts(r);
    let b = frame(r).take(k);
    if k >= HEADER {
        assert(b.subrange(0, 4) =~= frame(r).subrange(0, 4));
    }
}

pub proof fn encode_concat(a: Seq<Record>, b: Seq<Record>)
    ensures encode(a + b) == encode(a) + encode(b),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(a + b =~= b);
        assert(encode(a) + encode(b) =~= encode(b));
    } else {
        assert((a + b).skip(1) =~= a.skip(1) + b);
        encode_concat(a.skip(1), b);
        assert(encode(a + b) =~= encode(a) + encode(b));
    }
}

pub proof fn encode_grows(rs: Seq<Record>)
    requires rs.len() > 0,
    ensures encode(rs).len() > 0,
{
    lemma_auto_spec_u32_to_from_le_bytes();
}

/// However much of the encoded records is left, it reads as the first of them, and at least as
/// those that are left as a whole.
pub proof fn parse_of_cut(rs: Seq<Record>, k: int) -> (n: int)
    requires all_valid(rs), 0 <= k <= encode(rs).len(),
    ensures
        0 <= n <= rs.len(),
        parse(encode(rs).take(k)) == rs.take(n),
        forall|c: int| 0 <= c <= rs.len() && (#[trigger] encode(rs.take(c))).len() <= k ==> c <= n,
    decreases rs.len(),
{
    let whole = encode(rs);
    let b = whole.take(k);
    if rs.len() == 0 {
        assert(b =~= Seq::empty());
        assert(rs.take(0) =~= Seq::empty());
        return 0;
    }
    let (r, rest) = (rs[0], rs.skip(1));
    assert(is_valid(r));
    assert(all_valid(rest)) by {
        assert forall|i: int| 0 <= i < rest.len() implies is_valid(#[trigger] rest[i]) by {
            assert(is_valid(rs[i + 1]));
        }
    }
    let size = frame(r).len() as int;
    frame_parts(r);
    if k < size {
        assert(b =~= frame(r).take(k));
        first_of_cut_frame(r, k);
        assert(rs.take(0) =~= Seq::empty());
        assert forall|c: int| 0 <= c <= rs.len()
            && (#[trigger] encode(rs.take(c))).len() <= k implies c <= 0 by {
            if c > 0 {
                assert(rs.take(c)[0] == r);
            }
        }
        0
    } else {
        let tail = encode(rest).take(k - size);
        assert(b =~= frame(r) + tail);
        first_of_frame(r, tail);
        let n = parse_of_cut(rest, k - size);
        assert(seq![r] + rest.take(n) =~= rs.take(n + 1));
        assert forall|c: int| 0 <= c <= rs.len()
            && (#[trigger] encode(rs.take(c))).len() <= k implies c <= n + 1 by {
            if c > 0 {
                assert(rs.take(c)[0] == r);
                assert(rs.take(c).skip(1) =~= rest.take(c - 1));
                assert(encode(rest.take(c - 1)).len() <= k - size);
            }
        }
        n + 1
    }
}

pub open spec fn views(rs: Seq<&[u8]>) -> Seq<Record> {
    Seq::new(rs.len(), |i: int| rs[i]@)
}

pub open spec fn deep(rs: Seq<Vec<u8>>) -> Seq<Record> {
    Seq::new(rs.len(), |i: int| rs[i]@)
}

/// Returns None if a record is empty or too large.
pub fn write_records(records: &[&[u8]]) -> (bytes: Option<Vec<u8>>)
    ensures
        bytes is Some ==> all_valid(views(records@)) && bytes->0@ == encode(views(records@)),
{
    let mut bytes: Vec<u8> = Vec::new();
    let mut i = 0;
    proof {
        assert(views(records@).take(0) =~= Seq::empty());
    }
    while i < records.len()
        invariant
            i <= records.len(),
            forall|j: int| 0 <= j < i ==> is_valid(#[trigger] views(records@)[j]),
            bytes@ == encode(views(records@).take(i as int)),
        decreases records.len() - i,
    {
        let record: &[u8] = records[i];
        if record.len() == 0 || record.len() > MAX_RECORD {
            return None;
        }
        let ghost before = bytes@;
        let mut length = u32_to_le_bytes(record.len() as u32);
        let mut sum = u32_to_le_bytes(crc(record));
        bytes.append(&mut length);
        bytes.append(&mut sum);
        bytes.extend_from_slice(record);
        proof {
            let all = views(records@);
            assert(all[i as int] == record@);
            assert(all.take(i + 1) =~= all.take(i as int) + seq![record@]);
            encode_concat(all.take(i as int), seq![record@]);
            assert(seq![record@].skip(1) =~= Seq::empty());
            assert(encode(seq![record@]) =~= frame(record@)) by {
                reveal_with_fuel(encode, 2);
            }
            assert(bytes@ =~= before + frame(record@));
        }
        i += 1;
    }
    proof {
        assert(views(records@).take(i as int) =~= views(records@));
    }
    Some(bytes)
}

pub fn read_records(bytes: &[u8]) -> (records: Vec<Vec<u8>>)
    ensures deep(records@) == parse(bytes@),
{
    let mut records: Vec<Vec<u8>> = Vec::new();
    let mut at: usize = 0;
    proof {
        assert(bytes@.skip(0) =~= bytes@);
        assert(deep(records@) + parse(bytes@) =~= parse(bytes@));
    }
    while bytes.len() - at >= HEADER
        invariant
            at <= bytes.len(),
            deep(records@) + parse(bytes@.skip(at as int)) == parse(bytes@),
        ensures
            deep(records@) == parse(bytes@),
        decreases bytes.len() - at,
    {
        let ghost rest = bytes@.skip(at as int);
        let length = u32_from_le_bytes(slice_subrange(bytes, at, at + 4)) as usize;
        let sum = u32_from_le_bytes(slice_subrange(bytes, at + 4, at + 8));
        proof {
            assert(rest.subrange(0, 4) =~= bytes@.subrange(at as int, at + 4));
            assert(rest.subrange(4, 8) =~= bytes@.subrange(at + 4, at + 8));
        }
        if length == 0 || length > bytes.len() - at - HEADER {
            proof { assert(deep(records@) + Seq::empty() =~= deep(records@)); }
            return records;
        }
        let record = slice_subrange(bytes, at + HEADER, at + HEADER + length);
        proof {
            assert(rest.subrange(8, 8 + length) =~= record@);
        }
        if crc(record) != sum {
            proof { assert(deep(records@) + Seq::empty() =~= deep(records@)); }
            return records;
        }
        let ghost before = deep(records@);
        records.push(slice_to_vec(record));
        at += HEADER + length;
        proof {
            assert(rest.skip(HEADER + length) =~= bytes@.skip(at as int));
            assert(deep(records@) =~= before + seq![record@]);
            let next = parse(bytes@.skip(at as int));
            assert(before + (seq![record@] + next) =~= before + seq![record@] + next);
        }
    }
    proof {
        assert(deep(records@) + Seq::empty() =~= deep(records@));
    }
    records
}

#[verifier::external_body]
pub fn slice_to_vec(bytes: &[u8]) -> (copy: Vec<u8>)
    ensures copy@ == bytes@,
{
    bytes.to_vec()
}

#[verifier::external_body]
pub fn is_same(a: &[u8], b: &[u8]) -> (same: bool)
    ensures same == (a@ == b@),
{
    a == b
}

} // verus!
