//! Finds the complete lines of a log file, without skipping any byte of it.

use vstd::prelude::*;

verus! {

/// A line, without the newline at `end`.
#[derive(Clone, Copy)]
pub struct Line {
    pub start: usize,
    pub end: usize,
}

pub open spec fn after(lines: Seq<Line>) -> int {
    if lines.len() == 0 { 0 } else { lines.last().end + 1 }
}

/// The lines follow each other from the first byte on, and each is exactly one.
pub open spec fn are_lines(bytes: Seq<u8>, lines: Seq<Line>) -> bool {
    &&& forall|i: int| 0 <= i < lines.len() ==> {
        let line = #[trigger] lines[i];
        &&& line.start <= line.end < bytes.len()
        &&& line.start == after(lines.take(i))
        &&& bytes[line.end as int] == 10
        &&& forall|j: int| line.start <= j < line.end ==> #[trigger] bytes[j] != 10
    }
}

/// Returns the lines, and where the rest that has no newline yet starts.
pub fn split_lines(bytes: &[u8]) -> (result: (Vec<Line>, usize))
    ensures
        are_lines(bytes@, result.0@),
        result.1 == after(result.0@),
        result.1 <= bytes@.len(),
        forall|j: int| result.1 <= j < bytes@.len() ==> #[trigger] bytes@[j] != 10,
{
    let mut lines: Vec<Line> = Vec::new();
    let mut start: usize = 0;
    let mut i: usize = 0;
    while i < bytes.len()
        invariant
            start <= i <= bytes@.len(),
            are_lines(bytes@, lines@),
            start == after(lines@),
            forall|j: int| start <= j < i ==> #[trigger] bytes@[j] != 10,
        decreases bytes@.len() - i,
    {
        if bytes[i] == 10 {
            let ghost before = lines@;
            lines.push(Line { start, end: i });
            proof {
                assert forall|k: int| 0 <= k < lines@.len() implies (#[trigger] lines@[k]).start
                    == after(lines@.take(k)) by {
                    assert(lines@.take(k) =~= before.take(k));
                    assert(before.take(before.len() as int) =~= before);
                }
            }
            start = i + 1;
        }
        i += 1;
    }
    (lines, start)
}

} // verus!
