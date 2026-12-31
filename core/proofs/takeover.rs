//! A model of servers that keep their log and tables on S3, and take over from each other.
//!
//! An old server can go on for any time after a new one has started, and any of its requests can
//! arrive late. This proves that a confirmed record is found by every later server all the same.
//! It is about the model below, not about code. The steps stand for:
//!
//!   Claim               `Claim::new`, which creates the next number in `epochs/`.
//!   ReadTable, ListLog, ReadFile, Ready
//!                       the start of a server. The last one is a `Claim::check`.
//!   PutLog, Confirm     `RemoteLog::commit`, whose reply waits for a `Claim::check`.
//!   Flush, Merge        the local tables get another segment, or another in place of some.
//!   PutTable, Check     `Table::upload` writes a list of segments with a new version, and checks
//!                       the claim. Only then may it delete what the list makes unnecessary.
//!   Land...             a request has its effect, maybe late, again, or after its server is gone.
//!
//! Assumptions: S3 keeps what it has confirmed, a read sees all earlier writes, and only one
//! request can create a file that must not exist yet. One table stands for all, since a server
//! writes the lists of all tables before a check. Nothing is deleted for its age.

use vstd::prelude::*;

verus! {

/// The claim of the server, and a number that counts its own writes.
pub type Version = (int, int);

/// The number in the log, and the claim of the server that wrote the file.
pub type Name = (int, int);

pub struct Table {
    pub segments: ISet<int>,
    /// Files of the log up to this number are in the segments.
    pub flushed: int,
}

pub enum Phase {
    Claimed,
    HasTable,
    Listed,
    Ready,
}

pub struct Server {
    pub phase: Phase,
    pub table: Table,
    /// Segments that S3 has confirmed.
    pub known: ISet<int>,
    /// Files of the log that are still to be read.
    pub unread: ISet<Name>,
    /// Records that are in no segment yet.
    pub memory: ISet<int>,
    /// The last file of the log that is in the memory or the table.
    pub last: int,
    pub next: int,
    /// The number of its last list of segments.
    pub version: int,
}

pub struct State {
    /// The highest claim. Its server is the only one that may confirm or delete.
    pub claims: int,
    /// Servers by claim. One that crashes is no longer there.
    pub servers: IMap<int, Server>,
    /// What each file of the log has, or will have once the write arrives.
    pub files: IMap<Name, ISet<int>>,
    pub log: ISet<Name>,
    pub contents: IMap<int, ISet<int>>,
    pub segments: ISet<int>,
    pub sent: IMap<Version, Table>,
    /// The highest version on S3, which a new server reads. Only lower ones are ever deleted.
    pub newest: Version,
    /// What some server may delete at any time from now on.
    pub old_files: ISet<Name>,
    pub old_segments: ISet<int>,
    /// Up to this number files are in `old_files`.
    pub trimmed: int,
    pub confirmed: ISet<int>,
}

pub enum Step {
    Claim,
    ReadTable(int),
    /// With the highest number so far.
    ListLog(int, int),
    ReadFile(int, Name),
    Ready(int),
    PutLog(int, int, ISet<int>),
    LandFile(Name),
    Confirm(int, Name),
    Flush(int, int),
    Merge(int, ISet<int>, int),
    LandSegment(int),
    /// The reply to an upload.
    Uploaded(int, int),
    PutTable(int),
    LandTable(Version),
    Check(int),
    DeleteFile(Name),
    DeleteSegment(int),
    Crash(int),
}

pub open spec fn is_before(a: Version, b: Version) -> bool {
    a.0 < b.0 || a.0 == b.0 && a.1 < b.1
}

pub open spec fn empty_table() -> Table {
    Table { segments: ISet::empty(), flushed: 0 }
}

pub open spec fn init() -> State {
    State {
        claims: 0,
        servers: IMap::empty(),
        files: IMap::empty(),
        log: ISet::empty(),
        contents: IMap::empty(),
        segments: ISet::empty(),
        sent: IMap::empty().insert((0, 0), empty_table()),
        newest: (0, 0),
        old_files: ISet::empty(),
        old_segments: ISet::empty(),
        trimmed: 0,
        confirmed: ISet::empty(),
    }
}

pub open spec fn is_ready(s: State, e: int) -> bool {
    s.servers.contains_key(e) && s.servers[e].phase is Ready
}

pub open spec fn enabled(s: State, step: Step) -> bool {
    match step {
        Step::Claim => true,
        Step::ReadTable(e) => s.servers.contains_key(e) && s.servers[e].phase is Claimed,
        Step::ListLog(e, last) => s.servers.contains_key(e) && s.servers[e].phase is HasTable
            && last >= s.servers[e].table.flushed
            && (last == s.servers[e].table.flushed || exists|f: Name| #[trigger] s.log.contains(f) && f.0 == last)
            && forall|f: Name| #[trigger] s.log.contains(f) ==> f.0 <= last,
        Step::ReadFile(e, f) => s.servers.contains_key(e) && s.servers[e].phase is Listed
            && s.servers[e].unread.contains(f),
        Step::Ready(e) => s.servers.contains_key(e) && s.servers[e].phase is Listed
            && s.servers[e].unread =~= ISet::empty() && s.claims == e,
        Step::PutLog(e, n, _) => is_ready(s, e) && n >= s.servers[e].next,
        Step::LandFile(f) => s.files.contains_key(f),
        Step::Confirm(e, f) => is_ready(s, e) && s.claims == e && s.log.contains(f) && f.1 == e
            && f.0 > s.servers[e].last,
        Step::Flush(e, id) => is_ready(s, e) && !s.contents.contains_key(id),
        Step::Merge(e, old, id) => is_ready(s, e) && !s.contents.contains_key(id)
            && old.subset_of(s.servers[e].table.segments),
        Step::LandSegment(id) => s.contents.contains_key(id),
        Step::Uploaded(e, id) => is_ready(s, e) && s.segments.contains(id)
            && s.servers[e].table.segments.contains(id) && !s.old_segments.contains(id),
        Step::PutTable(e) => is_ready(s, e)
            && s.servers[e].table.segments.subset_of(s.servers[e].known),
        Step::LandTable(v) => s.sent.contains_key(v),
        // the table does not change during its upload
        Step::Check(e) => is_ready(s, e) && s.claims == e && s.newest == (e, s.servers[e].version)
            && s.sent[s.newest] == s.servers[e].table,
        Step::DeleteFile(f) => s.old_files.contains(f),
        Step::DeleteSegment(id) => s.old_segments.contains(id),
        Step::Crash(_) => true,
    }
}

pub open spec fn with(s: State, e: int, server: Server) -> State {
    State { servers: s.servers.insert(e, server), ..s }
}

pub open spec fn all_in(s: State, segments: ISet<int>) -> ISet<int> {
    ISet::new(|r: int| holds(s, segments, r))
}

pub open spec fn after(s: State, step: Step) -> State {
    match step {
        Step::Claim => {
            let server = Server {
                phase: Phase::Claimed,
                table: empty_table(),
                known: ISet::empty(),
                unread: ISet::empty(),
                memory: ISet::empty(),
                last: 0,
                next: 0,
                version: 0,
            };
            State { claims: s.claims + 1, ..with(s, s.claims + 1, server) }
        },
        Step::ReadTable(e) => {
            let table = s.sent[s.newest];
            let phase = Phase::HasTable;
            with(s, e, Server { phase, table, known: table.segments, ..s.servers[e] })
        },
        Step::ListLog(e, last) => {
            let phase = Phase::Listed;
            with(s, e, Server { phase, unread: s.log, last, next: last + 1, ..s.servers[e] })
        },
        Step::ReadFile(e, f) => {
            let old = s.servers[e];
            let is_new = s.log.contains(f) && f.0 > old.table.flushed;
            let memory = if is_new { old.memory.union(s.files[f]) } else { old.memory };
            with(s, e, Server { unread: old.unread.remove(f), memory, ..old })
        },
        Step::Ready(e) => with(s, e, Server { phase: Phase::Ready, ..s.servers[e] }),
        Step::PutLog(e, n, records) => State {
            files: s.files.insert((n, e), records),
            ..with(s, e, Server { next: n + 1, ..s.servers[e] })
        },
        Step::LandFile(f) => State { log: s.log.insert(f), ..s },
        Step::Confirm(e, f) => State {
            confirmed: s.confirmed.union(s.files[f]),
            ..with(s, e, Server {
                memory: s.servers[e].memory.union(s.files[f]),
                last: f.0,
                ..s.servers[e]
            })
        },
        Step::Flush(e, id) => {
            let old = s.servers[e];
            let table = Table { segments: old.table.segments.insert(id), flushed: old.last };
            State {
                contents: s.contents.insert(id, old.memory),
                ..with(s, e, Server { table, memory: ISet::empty(), ..old })
            }
        },
        Step::Merge(e, merged, id) => {
            let old = s.servers[e];
            let segments = old.table.segments.difference(merged).insert(id);
            let table = Table { segments, ..old.table };
            State {
                contents: s.contents.insert(id, all_in(s, merged)),
                ..with(s, e, Server { table, ..old })
            }
        },
        Step::LandSegment(id) => State { segments: s.segments.insert(id), ..s },
        Step::Uploaded(e, id) => {
            let old = s.servers[e];
            with(s, e, Server { known: old.known.insert(id), ..old })
        },
        Step::PutTable(e) => {
            let old = s.servers[e];
            State {
                sent: s.sent.insert((e, old.version + 1), old.table),
                ..with(s, e, Server { version: old.version + 1, ..old })
            }
        },
        Step::LandTable(v) => if is_before(s.newest, v) { State { newest: v, ..s } } else { s },
        Step::Check(e) => {
            let table = s.servers[e].table;
            State {
                old_files: s.old_files.union(s.files.dom().filter(|f: Name| f.0 <= table.flushed)),
                old_segments: s.old_segments.union(s.segments.difference(table.segments)),
                trimmed: table.flushed,
                ..s
            }
        },
        Step::DeleteFile(f) => State { log: s.log.remove(f), ..s },
        Step::DeleteSegment(id) => State { segments: s.segments.remove(id), ..s },
        Step::Crash(e) => State { servers: s.servers.remove(e), ..s },
    }
}

/// Whether one of the segments has the record.
pub open spec fn holds(s: State, segments: ISet<int>, r: int) -> bool {
    exists|id: int| #[trigger] segments.contains(id) && s.contents[id].contains(r)
}

pub open spec fn is_there(s: State, f: Name) -> bool {
    s.log.contains(f) && !s.old_files.contains(f)
}

/// Whether the log has the record after this number, where nothing deletes it.
pub open spec fn in_log(s: State, after: int, r: int) -> bool {
    exists|f: Name| #[trigger] is_there(s, f) && f.0 > after && s.files[f].contains(r)
}

/// Whether the number is that of a file which every later server sees, or of one that is in every
/// table which a later server can read.
pub open spec fn is_known(s: State, number: int) -> bool {
    number <= s.trimmed || exists|f: Name| #[trigger] is_there(s, f) && f.0 >= number
}

/// Whether a server that starts with this table finds everything.
pub open spec fn is_good(s: State, table: Table) -> bool {
    &&& s.trimmed <= table.flushed
    &&& is_known(s, table.flushed)
    &&& forall|id: int| #[trigger] table.segments.contains(id) ==> s.contents.contains_key(id)
    &&& forall|r: int| #[trigger] s.confirmed.contains(r) ==> holds(s, table.segments, r)
        || in_log(s, table.flushed, r)
}

pub open spec fn is_on_s3(s: State, segments: ISet<int>) -> bool {
    forall|id: int| #[trigger] segments.contains(id) ==> s.segments.contains(id) && !s.old_segments.contains(id)
}

/// Whether lists of segments from this claim can still become the newest.
pub open spec fn matters(s: State, e: int) -> bool {
    e >= s.newest.0
}

pub open spec fn ready_inv(s: State, e: int) -> bool {
    let server = s.servers[e];
    &&& is_good(s, server.table)
    &&& is_on_s3(s, server.table.segments.intersect(server.known))
    &&& server.table.flushed <= server.last
    &&& is_known(s, server.last)
    &&& forall|r: int| #[trigger] s.confirmed.contains(r) ==> holds(s, server.table.segments, r)
        || server.memory.contains(r) || in_log(s, server.last, r)
}

/// While a server starts, no other can confirm or delete, or it will not become ready.
pub open spec fn start_inv(s: State, e: int) -> bool {
    let server = s.servers[e];
    &&& server.version == 0
    &&& !(server.phase is Claimed) ==> server.known == server.table.segments
    &&& forall|f: Name| #[trigger] s.files.contains_key(f) ==> f.1 != e
    &&& !(server.phase is Claimed) ==> is_good(s, server.table) && is_on_s3(s, server.table.segments)
    &&& server.phase is Listed ==> {
        &&& server.table.flushed <= server.last
        &&& is_known(s, server.last)
        &&& forall|r: int| #[trigger] s.confirmed.contains(r) ==> holds(s, server.table.segments, r)
            || server.memory.contains(r) || exists|f: Name| #[trigger] server.unread.contains(f)
            && is_there(s, f) && f.0 > server.table.flushed && s.files[f].contains(r)
    }
}

/// Whether the server at the highest claim gives higher numbers than any that others may skip.
pub open spec fn is_ahead(s: State) -> bool {
    let server = s.servers[s.claims];
    s.servers.contains_key(s.claims) && (server.phase is Listed || server.phase is Ready) ==> {
        &&& server.last < server.next
        &&& forall|e: int| #[trigger] is_ready(s, e) && matters(s, e) && e != s.claims
            ==> is_below(s, s.servers[e].last)
        &&& forall|v: Version| #[trigger] s.sent.contains_key(v) && !is_before(v, s.newest)
            ==> s.sent[v].flushed <= server.last || is_below(s, s.sent[v].flushed)
    }
}

/// Whether the server at the highest claim has given and will give only higher numbers.
pub open spec fn is_below(s: State, number: int) -> bool {
    &&& number < s.servers[s.claims].next
    &&& forall|f: Name| #[trigger] s.files.contains_key(f) && f.1 == s.claims ==> number < f.0
}

/// Whether the newest server finds each confirmed record in its tables or memory.
pub open spec fn shows_all(s: State) -> bool {
    is_ready(s, s.claims) ==> forall|r: int| #[trigger] s.confirmed.contains(r)
        ==> holds(s, s.servers[s.claims].table.segments, r) || s.servers[s.claims].memory.contains(r)
}

pub open spec fn names_inv(s: State) -> bool {
    &&& s.claims >= 0
    &&& s.sent.contains_key(s.newest)
    &&& forall|e: int| #[trigger] s.servers.contains_key(e) ==> 1 <= e <= s.claims
    &&& forall|v: Version| #[trigger] s.sent.contains_key(v) ==> v.0 <= s.claims
        && (s.servers.contains_key(v.0) ==> v.1 <= s.servers[v.0].version)
    &&& forall|f: Name| #[trigger] s.files.contains_key(f) ==> 1 <= f.1 <= s.claims
        && (is_ready(s, f.1) ==> f.0 < s.servers[f.1].next)
    &&& forall|f: Name| #[trigger] s.log.contains(f) ==> s.files.contains_key(f)
    &&& forall|f: Name| #[trigger] s.old_files.contains(f) ==> s.files.contains_key(f) && f.0 <= s.trimmed
    &&& forall|id: int| #[trigger] s.segments.contains(id) ==> s.contents.contains_key(id)
    &&& forall|id: int| #[trigger] s.old_segments.contains(id) ==> s.contents.contains_key(id)
    &&& forall|e: int, id: int| is_ready(s, e) && #[trigger] s.servers[e].known.contains(id)
        ==> s.contents.contains_key(id)
}

pub open spec fn inv(s: State) -> bool {
    &&& names_inv(s)
    &&& forall|v: Version| #[trigger] s.sent.contains_key(v) && !is_before(v, s.newest)
        ==> is_good(s, s.sent[v]) && is_on_s3(s, s.sent[v].segments)
    &&& forall|e: int| #[trigger] is_ready(s, e) && matters(s, e) ==> ready_inv(s, e)
    &&& s.servers.contains_key(s.claims) && !is_ready(s, s.claims) ==> start_inv(s, s.claims)
    &&& is_ahead(s)
    &&& shows_all(s)
}

/// Whether nothing that a table or server relies on has changed.
pub open spec fn keeps(s: State, t: State) -> bool {
    &&& t.trimmed == s.trimmed
    &&& t.confirmed == s.confirmed
    &&& forall|f: Name| #[trigger] is_there(s, f) ==> is_there(t, f) && t.files[f] == s.files[f]
    &&& forall|id: int| #[trigger] s.contents.contains_key(id) ==> t.contents.contains_key(id)
        && t.contents[id] == s.contents[id]
    &&& forall|id: int| #[trigger] s.segments.contains(id) && !s.old_segments.contains(id)
        ==> t.segments.contains(id) && !t.old_segments.contains(id)
}

proof fn stays_held(s: State, t: State, segments: ISet<int>, r: int)
    requires
        keeps(s, t),
        holds(s, segments, r),
        forall|id: int| #[trigger] segments.contains(id) ==> s.contents.contains_key(id),
    ensures holds(t, segments, r),
{
    let id = choose|id: int| #[trigger] segments.contains(id) && s.contents[id].contains(r);
    assert(s.contents.contains_key(id));
    assert(segments.contains(id) && t.contents[id].contains(r));
}

proof fn stays_in_log(s: State, t: State, after: int, r: int)
    requires keeps(s, t), in_log(s, after, r),
    ensures in_log(t, after, r),
{
    let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 > after && s.files[f].contains(r);
    assert(is_there(t, f));
}

proof fn stays_known(s: State, t: State, number: int)
    requires keeps(s, t), is_known(s, number),
    ensures is_known(t, number),
{
    if number > s.trimmed {
        let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 >= number;
        assert(is_there(t, f));
    }
}

proof fn stays_good(s: State, t: State, table: Table)
    requires keeps(s, t), is_good(s, table),
    ensures is_good(t, table),
{
    stays_known(s, t, table.flushed);
    assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, table.segments, r)
        || in_log(t, table.flushed, r) by {
        if holds(s, table.segments, r) {
            stays_held(s, t, table.segments, r);
        } else {
            stays_in_log(s, t, table.flushed, r);
        }
    }
}

proof fn stays_ready(s: State, t: State, e: int)
    requires keeps(s, t), ready_inv(s, e), t.servers[e] == s.servers[e],
    ensures ready_inv(t, e),
{
    let server = s.servers[e];
    stays_good(s, t, server.table);
    stays_known(s, t, server.last);
    assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, server.table.segments, r)
        || server.memory.contains(r) || in_log(t, server.last, r) by {
        if holds(s, server.table.segments, r) {
            stays_held(s, t, server.table.segments, r);
        } else if !server.memory.contains(r) {
            stays_in_log(s, t, server.last, r);
        }
    }
}

proof fn stays_starting(s: State, t: State, e: int)
    requires
        keeps(s, t),
        start_inv(s, e),
        t.servers[e] == s.servers[e],
        forall|f: Name| #[trigger] t.files.contains_key(f) ==> f.1 != e,
    ensures start_inv(t, e),
{
    let server = s.servers[e];
    if !(server.phase is Claimed) {
        stays_good(s, t, server.table);
    }
    if server.phase is Listed {
        stays_known(s, t, server.last);
        assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, server.table.segments, r)
            || server.memory.contains(r) || exists|f: Name| #[trigger] server.unread.contains(f)
            && is_there(t, f) && f.0 > server.table.flushed && t.files[f].contains(r) by {
            if holds(s, server.table.segments, r) {
                stays_held(s, t, server.table.segments, r);
            } else if !server.memory.contains(r) {
                let f = choose|f: Name| #[trigger] server.unread.contains(f)
                    && is_there(s, f) && f.0 > server.table.flushed && s.files[f].contains(r);
                assert(server.unread.contains(f) && is_there(t, f));
            }
        }
    }
}

/// For steps that only add to what is there, and change at most one server.
proof fn others_keep(s: State, t: State, changed: int)
    requires
        inv(s),
        keeps(s, t),
        t.claims == s.claims,
        t.newest == s.newest || is_before(s.newest, t.newest),
        forall|e: int| e != changed ==> (#[trigger] t.servers.contains_key(e) <==> s.servers.contains_key(e))
            && t.servers[e] == s.servers[e],
        forall|v: Version| #[trigger] t.sent.contains_key(v) && s.sent.contains_key(v) ==> t.sent[v] == s.sent[v],
        forall|f: Name| #[trigger] t.files.contains_key(f) && !s.files.contains_key(f) ==> f.1 == changed,
    ensures
        forall|v: Version| #[trigger] t.sent.contains_key(v) && s.sent.contains_key(v) && !is_before(v, t.newest)
            ==> is_good(t, t.sent[v]) && is_on_s3(t, t.sent[v].segments),
        forall|e: int| e != changed && #[trigger] is_ready(t, e) && matters(t, e) ==> ready_inv(t, e),
        changed != s.claims && t.servers.contains_key(s.claims) && !is_ready(t, s.claims)
            ==> start_inv(t, s.claims),
{
    assert forall|v: Version| #[trigger] t.sent.contains_key(v) && s.sent.contains_key(v)
        && !is_before(v, t.newest) implies is_good(t, t.sent[v]) && is_on_s3(t, t.sent[v].segments) by {
        assert(!is_before(v, s.newest));
        stays_good(s, t, s.sent[v]);
    }
    assert forall|e: int| e != changed && #[trigger] is_ready(t, e) && matters(t, e) implies ready_inv(t, e) by {
        assert(t.servers.contains_key(e));
        assert(is_ready(s, e) && matters(s, e));
        stays_ready(s, t, e);
    }
    if changed != s.claims && t.servers.contains_key(s.claims) && !is_ready(t, s.claims) {
        assert(s.servers.contains_key(s.claims) && !is_ready(s, s.claims));
        stays_starting(s, t, s.claims);
    }
}

proof fn claim_keeps(s: State)
    requires inv(s),
    ensures inv(after(s, Step::Claim)),
{
    let t = after(s, Step::Claim);
    let new = s.claims + 1;
    assert(!s.servers.contains_key(new));
    assert forall|v: Version| #[trigger] t.sent.contains_key(v) && !is_before(v, t.newest)
        implies is_good(t, t.sent[v]) && is_on_s3(t, t.sent[v].segments) by {
        stays_good(s, t, s.sent[v]);
    }
    assert forall|e: int| #[trigger] is_ready(t, e) && matters(t, e) implies ready_inv(t, e) by {
        assert(is_ready(s, e) && matters(s, e));
        stays_ready(s, t, e);
    }
}

proof fn start_keeps(s: State, step: Step)
    requires
        inv(s),
        enabled(s, step),
        step is ReadTable || step is ListLog || step is ReadFile || step is Ready,
    ensures inv(after(s, step)),
{
    let t = after(s, step);
    let e = match step {
        Step::ReadTable(e) => e,
        Step::ListLog(e, _) => e,
        Step::ReadFile(e, _) => e,
        Step::Ready(e) => e,
        _ => 0,
    };
    others_keep(s, t, e);
    let (old, new) = (s.servers[e], t.servers[e]);
    if e == s.claims {
        assert(!is_ready(s, e));
        assert(start_inv(s, e));
        let table = new.table;
        if step is ReadTable {
            assert(!is_before(s.newest, s.newest));
        }
        stays_good(s, t, table);
        assert forall|r: int| step is ListLog && #[trigger] s.confirmed.contains(r) implies
            holds(t, table.segments, r) || exists|f: Name| #[trigger] new.unread.contains(f)
            && is_there(t, f) && f.0 > table.flushed && t.files[f].contains(r) by {
            if holds(s, table.segments, r) {
                stays_held(s, t, table.segments, r);
            } else {
                let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 > table.flushed && s.files[f].contains(r);
                assert(new.unread.contains(f) && is_there(t, f));
            }
        }
        if step is ListLog {
            if new.last != table.flushed {
                let f = choose|f: Name| #[trigger] s.log.contains(f) && f.0 == new.last;
                if s.old_files.contains(f) {
                    assert(new.last <= s.trimmed);
                } else {
                    assert(is_there(t, f));
                }
            }
            assert(is_known(t, new.last));
            // no other can skip a number that this one will give
            assert forall|number: int| #[trigger] is_known(s, number) implies number <= new.last by {
                if number > s.trimmed {
                    let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 >= number;
                    assert(s.log.contains(f));
                }
            }
            assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) && o != e implies is_below(t, t.servers[o].last) by {
                assert(is_ready(s, o) && matters(s, o));
                assert(ready_inv(s, o));
                assert(is_known(s, s.servers[o].last));
            }
            assert forall|v: Version| #[trigger] t.sent.contains_key(v) && !is_before(v, t.newest)
                implies t.sent[v].flushed <= new.last by {
                assert(is_good(s, s.sent[v]));
                assert(is_known(s, s.sent[v].flushed));
            }
        }
        if let Step::ReadFile(_, read) = step {
            stays_known(s, t, old.last);
            assert forall|r: int| #[trigger] s.confirmed.contains(r) implies holds(t, table.segments, r)
                || new.memory.contains(r) || exists|f: Name| #[trigger] new.unread.contains(f)
                && is_there(t, f) && f.0 > table.flushed && t.files[f].contains(r) by {
                if holds(s, table.segments, r) {
                    stays_held(s, t, table.segments, r);
                } else if !old.memory.contains(r) {
                    let f = choose|f: Name| #[trigger] old.unread.contains(f) && is_there(s, f)
                        && f.0 > table.flushed && s.files[f].contains(r);
                    if f != read {
                        assert(new.unread.contains(f) && is_there(t, f));
                    }
                }
            }
        }
        if step is Ready {
            stays_known(s, t, old.last);
            assert forall|r: int| #[trigger] s.confirmed.contains(r) implies holds(t, table.segments, r)
                || new.memory.contains(r) by {
                if holds(s, table.segments, r) {
                    stays_held(s, t, table.segments, r);
                } else if !old.memory.contains(r) {
                    let f = choose|f: Name| #[trigger] old.unread.contains(f) && is_there(s, f)
                        && f.0 > table.flushed && s.files[f].contains(r);
                    assert(false);
                }
            }
            assert(ready_inv(t, e));
        }
    }
    if !(e == s.claims && step is ListLog) {
        assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) && o != t.claims
            && t.servers.contains_key(t.claims)
            && (t.servers[t.claims].phase is Listed || t.servers[t.claims].phase is Ready)
            implies is_below(t, t.servers[o].last) by {
            assert(is_ready(s, o) && matters(s, o));
        }
        assert(is_ahead(t));
    }
    assert(shows_all(t)) by {
        if e != s.claims && is_ready(t, s.claims) {
            assert(is_ready(s, s.claims));
            same_view(s, t);
        }
    }
    assert forall|o: int, id: int| is_ready(t, o) && #[trigger] t.servers[o].known.contains(id)
        implies t.contents.contains_key(id) by {
        if o == e {
            assert(new.table.segments.contains(id));
        } else {
            assert(is_ready(s, o) && s.servers[o].known.contains(id));
        }
    }
    assert(names_inv(t));
    assert(is_ahead(t));
    if t.servers.contains_key(t.claims) && !is_ready(t, t.claims) && e == s.claims {
        assert(new.phase is Listed ==> new.table.flushed <= new.last && is_known(t, new.last));
        assert(is_good(t, new.table));
        assert(is_on_s3(t, new.table.segments));
        assert(start_inv(t, t.claims));
    }
}

/// What the newest server shows stays, if it has not changed itself.
proof fn same_view(s: State, t: State)
    requires
        inv(s),
        keeps(s, t),
        t.claims == s.claims,
        is_ready(s, s.claims),
        t.servers[s.claims] == s.servers[s.claims],
    ensures shows_all(t),
{
    let table = s.servers[s.claims].table;
    if is_ready(t, t.claims) {
        newest_matters(s);
        assert(ready_inv(s, s.claims));
        assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, table.segments, r)
            || t.servers[t.claims].memory.contains(r) by {
            if holds(s, table.segments, r) {
                stays_held(s, t, table.segments, r);
            }
        }
    }
}

proof fn newest_matters(s: State)
    requires inv(s),
    ensures matters(s, s.claims),
{
    assert(s.sent.contains_key(s.newest));
}

/// Requests that arrive, deletions, and the end of a server.
proof fn outside_keeps(s: State, step: Step)
    requires
        inv(s),
        enabled(s, step),
        step is LandFile || step is LandSegment || step is LandTable || step is DeleteFile
            || step is DeleteSegment || step is Crash,
    ensures inv(after(s, step)),
{
    let t = after(s, step);
    let gone = if let Step::Crash(e) = step { e } else { -1 };
    others_keep(s, t, gone);
    assert forall|e: int| #[trigger] is_ready(t, e) && matters(t, e) implies is_ready(s, e) && matters(s, e) by {}
    if is_ready(t, t.claims) {
        assert(is_ready(s, s.claims));
        same_view(s, t);
    }
}

proof fn put_log_keeps(s: State, e: int, n: int, records: ISet<int>)
    requires inv(s), enabled(s, Step::PutLog(e, n, records)),
    ensures inv(after(s, Step::PutLog(e, n, records))),
{
    let t = after(s, Step::PutLog(e, n, records));
    assert(is_ready(s, e));
    assert(!s.files.contains_key((n, e)));
    others_keep(s, t, e);
    let (old, new) = (s.servers[e], t.servers[e]);
    if matters(s, e) {
        let same = State { servers: s.servers, ..t };
        stays_ready(s, same, e);
        assert(ready_inv(same, e));
        moves_server(same, t, e);
    }
    assert(is_ahead(t)) by {
        assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) implies is_ready(s, o) && matters(s, o) by {}
    }
    if is_ready(t, t.claims) {
        assert(is_ready(s, s.claims));
        shows_same(s, t);
    }
}

/// What matters for a server depends on nothing but its table, segments, memory and last number.
proof fn moves_server(s: State, t: State, e: int)
    requires
        ready_inv(s, e),
        t == (State { servers: t.servers, ..s }),
        t.servers[e].table == s.servers[e].table,
        t.servers[e].known == s.servers[e].known,
        t.servers[e].memory == s.servers[e].memory,
        t.servers[e].last == s.servers[e].last,
    ensures ready_inv(t, e),
{
    let same = s.servers[e];
    assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, same.table.segments, r)
        || same.memory.contains(r) || in_log(t, same.last, r) by {
        if holds(s, same.table.segments, r) {
            stays_held(s, t, same.table.segments, r);
        } else if !same.memory.contains(r) {
            stays_in_log(s, t, same.last, r);
        }
    }
    stays_good(s, t, same.table);
    stays_known(s, t, same.last);
}

proof fn shows_same(s: State, t: State)
    requires
        inv(s),
        keeps(s, t),
        t.claims == s.claims,
        is_ready(s, s.claims),
        t.servers[s.claims].table == s.servers[s.claims].table,
        t.servers[s.claims].memory == s.servers[s.claims].memory,
    ensures shows_all(t),
{
    let table = s.servers[s.claims].table;
    newest_matters(s);
    assert(ready_inv(s, s.claims));
    assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, table.segments, r)
        || t.servers[t.claims].memory.contains(r) by {
        if holds(s, table.segments, r) {
            stays_held(s, t, table.segments, r);
        }
    }
}

proof fn confirm_keeps(s: State, e: int, f: Name)
    requires inv(s), enabled(s, Step::Confirm(e, f)),
    ensures inv(after(s, Step::Confirm(e, f))),
{
    let t = after(s, Step::Confirm(e, f));
    newest_matters(s);
    assert(ready_inv(s, e) && is_ready(s, e));
    assert(s.files.contains_key(f));
    let (old, new) = (s.servers[e], t.servers[e]);
    assert(s.trimmed <= old.last);
    assert(is_there(s, f)) by {
        assert(!s.old_files.contains(f));
    }
    // all but the confirmed records is as before
    let same = State { confirmed: s.confirmed, ..t };
    assert(keeps(s, same));
    assert(is_there(t, f));
    assert forall|table: Table, r: int| is_good(s, table) && t.confirmed.contains(r) && table.flushed < f.0
        implies #[trigger] holds(t, table.segments, r) || in_log(t, table.flushed, r) by {
        if s.confirmed.contains(r) {
            if holds(s, table.segments, r) {
                stays_held(s, same, table.segments, r);
                assert(holds(t, table.segments, r));
            } else {
                let g = choose|g: Name| #[trigger] is_there(s, g) && g.0 > table.flushed && s.files[g].contains(r);
                assert(is_there(t, g));
                assert(in_log(t, table.flushed, r));
            }
        } else {
            assert(in_log(t, table.flushed, r));
        }
    }
    assert forall|v: Version| #[trigger] t.sent.contains_key(v) && !is_before(v, t.newest)
        implies is_good(t, t.sent[v]) && is_on_s3(t, t.sent[v].segments) by {
        let table = s.sent[v];
        assert(is_good(s, table));
        assert(table.flushed <= old.last || is_below(s, table.flushed));
        stays_known(s, same, table.flushed);
        assert(is_known(t, table.flushed));
    }
    assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) implies ready_inv(t, o) by {
        assert(is_ready(s, o) && matters(s, o));
        assert(ready_inv(s, o));
        let server = s.servers[o];
        assert(o == e || is_below(s, server.last));
        assert(server.last < f.0);
        stays_known(s, same, server.table.flushed);
        stays_known(s, same, server.last);
        assert(is_known(t, server.table.flushed));
        assert(is_known(t, t.servers[o].last));
        assert(is_good(t, server.table));
        assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, server.table.segments, r)
            || t.servers[o].memory.contains(r) || in_log(t, t.servers[o].last, r) by {
            if s.confirmed.contains(r) {
                if holds(s, server.table.segments, r) {
                    stays_held(s, same, server.table.segments, r);
                    assert(holds(t, server.table.segments, r));
                } else if o == e {
                    assert(shows_all(s));
                } else if !server.memory.contains(r) {
                    let g = choose|g: Name| #[trigger] is_there(s, g) && g.0 > server.last && s.files[g].contains(r);
                    assert(is_there(t, g));
                    assert(in_log(t, server.last, r));
                }
            }
        }
    }
    assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, new.table.segments, r)
        || new.memory.contains(r) by {
        if s.confirmed.contains(r) && holds(s, old.table.segments, r) {
            stays_held(s, same, old.table.segments, r);
            assert(holds(t, new.table.segments, r));
        }
    }
    assert(f.0 < old.next);
    assert(names_inv(t));
    assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) && o != e
        implies is_below(t, t.servers[o].last) by {
        assert(is_ready(s, o) && matters(s, o));
        assert(is_below(s, s.servers[o].last));
    }
    assert forall|v: Version| #[trigger] t.sent.contains_key(v) && !is_before(v, t.newest)
        implies t.sent[v].flushed <= new.last || is_below(t, t.sent[v].flushed) by {
        assert(s.sent[v].flushed <= old.last || is_below(s, s.sent[v].flushed));
    }
    assert(is_ahead(t));
    assert(shows_all(t));
}

/// Flush and Merge: another table with the same records.
proof fn table_keeps(s: State, step: Step)
    requires inv(s), enabled(s, step), step is Flush || step is Merge,
    ensures inv(after(s, step)),
{
    let t = after(s, step);
    let (e, id) = match step {
        Step::Flush(e, id) => (e, id),
        Step::Merge(e, _, id) => (e, id),
        _ => (0, 0),
    };
    assert(is_ready(s, e));
    others_keep(s, t, e);
    let (old, new) = (s.servers[e], t.servers[e]);
    assert(new.table.segments.contains(id));
    if matters(s, e) {
        assert(ready_inv(s, e));
        assert forall|r: int| #[trigger] holds(s, old.table.segments, r) implies holds(t, new.table.segments, r) by {
            let from = choose|from: int| #[trigger] old.table.segments.contains(from) && s.contents[from].contains(r);
            assert(s.contents.contains_key(from));
            if new.table.segments.contains(from) {
                assert(t.contents[from].contains(r));
            } else if let Step::Merge(_, merged, _) = step {
                assert(merged.contains(from));
                assert(holds(s, merged, r));
                assert(t.contents[id].contains(r));
            }
        }
        assert forall|r: int| step is Flush && #[trigger] old.memory.contains(r) implies
            holds(t, new.table.segments, r) by {
            assert(t.contents[id].contains(r));
        }
        stays_known(s, t, old.last);
        stays_known(s, t, old.table.flushed);
        assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, new.table.segments, r)
            || in_log(t, new.table.flushed, r) by {
            if in_log(s, old.last, r) {
                stays_in_log(s, t, old.last, r);
            }
            if in_log(s, old.table.flushed, r) {
                stays_in_log(s, t, old.table.flushed, r);
            }
        }
        assert(is_good(t, new.table));
        assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, new.table.segments, r)
            || new.memory.contains(r) || in_log(t, new.last, r) by {
            if in_log(s, old.last, r) {
                stays_in_log(s, t, old.last, r);
            }
        }
        assert(is_on_s3(t, new.table.segments.intersect(new.known))) by {
            assert forall|i: int| #[trigger] new.table.segments.intersect(new.known).contains(i)
                implies t.segments.contains(i) && !t.old_segments.contains(i) by {
                assert(new.known.contains(i));
                assert(s.contents.contains_key(i));
                assert(old.table.segments.intersect(old.known).contains(i));
            }
        }
        assert(ready_inv(t, e));
    }
    assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) implies is_ready(s, o) && matters(s, o) by {}
    if is_ready(t, t.claims) {
        newest_matters(s);
        if e != s.claims {
            assert(is_ready(s, s.claims));
            same_view(s, t);
        } else {
            assert(shows_all(s));
            assert(shows_all(t));
        }
    }
}

proof fn upload_keeps(s: State, step: Step)
    requires inv(s), enabled(s, step), step is Uploaded || step is PutTable,
    ensures inv(after(s, step)),
{
    let t = after(s, step);
    let e = match step {
        Step::Uploaded(e, _) => e,
        Step::PutTable(e) => e,
        _ => 0,
    };
    assert(is_ready(s, e));
    let (old, new) = (s.servers[e], t.servers[e]);
    if step is PutTable {
        assert(!s.sent.contains_key((e, old.version + 1)));
    }
    others_keep(s, t, e);
    if matters(s, e) {
        assert(ready_inv(s, e));
        stays_good(s, t, old.table);
        stays_known(s, t, old.last);
        assert forall|r: int| #[trigger] t.confirmed.contains(r) implies holds(t, old.table.segments, r)
            || old.memory.contains(r) || in_log(t, old.last, r) by {
            if holds(s, old.table.segments, r) {
                stays_held(s, t, old.table.segments, r);
            } else if !old.memory.contains(r) {
                stays_in_log(s, t, old.last, r);
            }
        }
        assert forall|i: int| #[trigger] new.table.segments.intersect(new.known).contains(i)
            implies t.segments.contains(i) && !t.old_segments.contains(i) by {
            if old.known.contains(i) {
                assert(old.table.segments.intersect(old.known).contains(i));
            }
        }
        assert(ready_inv(t, e));
        if step is PutTable {
            assert(old.table.segments.intersect(old.known) =~= old.table.segments);
            assert(is_on_s3(t, old.table.segments));
            assert(old.table.flushed <= old.last);
        }
    }
    assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) implies is_ready(s, o) && matters(s, o) by {}
    if is_ready(t, t.claims) {
        assert(is_ready(s, s.claims));
        shows_same(s, t);
    }
}

proof fn check_keeps(s: State, e: int)
    requires inv(s), enabled(s, Step::Check(e)),
    ensures inv(after(s, Step::Check(e))),
{
    let t = after(s, Step::Check(e));
    let server = s.servers[e];
    let table = server.table;
    assert(ready_inv(s, e));
    // no other list can become the newest
    assert forall|v: Version| #[trigger] t.sent.contains_key(v) && !is_before(v, t.newest) implies v == s.newest by {}
    assert forall|o: int| #[trigger] is_ready(t, o) && matters(t, o) implies o == e by {}
    assert forall|r: int, after: int| after >= table.flushed && #[trigger] in_log(s, after, r)
        implies in_log(t, after, r) by {
        let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 > after && s.files[f].contains(r);
        assert(is_there(t, f));
    }
    assert forall|r: int| #[trigger] holds(s, table.segments, r) implies holds(t, table.segments, r) by {
        let id = choose|id: int| #[trigger] table.segments.contains(id) && s.contents[id].contains(r);
        assert(table.segments.contains(id) && t.contents[id].contains(r));
    }
    assert(is_known(t, server.last)) by {
        if server.last > table.flushed {
            let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 >= server.last;
            assert(is_there(t, f));
        }
    }
    assert(is_on_s3(s, s.sent[s.newest].segments));
    assert(is_good(t, table));
    assert(ready_inv(t, e));
    assert(shows_all(t)) by {
        assert(is_ready(s, s.claims));
        assert(shows_all(s));
    }
}

proof fn step_keeps_inv(s: State, step: Step)
    requires inv(s), enabled(s, step),
    ensures inv(after(s, step)),
{
    match step {
        Step::Claim => claim_keeps(s),
        Step::ReadTable(_) | Step::ListLog(_, _) | Step::ReadFile(_, _) | Step::Ready(_) => start_keeps(s, step),
        Step::PutLog(e, n, records) => put_log_keeps(s, e, n, records),
        Step::Confirm(e, f) => confirm_keeps(s, e, f),
        Step::Flush(_, _) | Step::Merge(_, _, _) => table_keeps(s, step),
        Step::Uploaded(_, _) | Step::PutTable(_) => upload_keeps(s, step),
        Step::Check(e) => check_keeps(s, e),
        _ => outside_keeps(s, step),
    }
}

pub open spec fn run(s: State, steps: Seq<Step>) -> State
    decreases steps.len(),
{
    if steps.len() == 0 { s } else { after(run(s, steps.drop_last()), steps.last()) }
}

pub open spec fn can_run(s: State, steps: Seq<Step>) -> bool
    decreases steps.len(),
{
    steps.len() == 0 || can_run(s, steps.drop_last()) && enabled(run(s, steps.drop_last()), steps.last())
}

proof fn runs_keep_inv(steps: Seq<Step>)
    requires can_run(init(), steps),
    ensures inv(run(init(), steps)),
    decreases steps.len(),
{
    if steps.len() > 0 {
        runs_keep_inv(steps.drop_last());
        step_keeps_inv(run(init(), steps.drop_last()), steps.last());
    } else {
        assert(is_good(init(), empty_table()));
    }
}

/// Whatever has happened, a confirmed record is on S3, where the next server looks: in a segment
/// of the newest list, or in a file of the log that this list does not cover.
pub proof fn no_record_is_lost(history: Seq<Step>, r: int)
    requires can_run(init(), history), run(init(), history).confirmed.contains(r),
    ensures ({
        let s = run(init(), history);
        let table = s.sent[s.newest];
        ||| exists|id: int| #[trigger] table.segments.contains(id) && s.segments.contains(id)
            && s.contents[id].contains(r)
        ||| exists|f: Name| #[trigger] s.log.contains(f) && f.0 > table.flushed && s.files[f].contains(r)
    }),
{
    runs_keep_inv(history);
    let s = run(init(), history);
    let table = s.sent[s.newest];
    assert(is_good(s, table) && is_on_s3(s, table.segments));
    if holds(s, table.segments, r) {
        let id = choose|id: int| #[trigger] table.segments.contains(id) && s.contents[id].contains(r);
        assert(table.segments.contains(id) && s.segments.contains(id));
    } else {
        let f = choose|f: Name| #[trigger] is_there(s, f) && f.0 > table.flushed && s.files[f].contains(r);
        assert(s.log.contains(f));
    }
}

/// The newest server, once it has started, finds all confirmed records.
pub proof fn the_newest_server_has_all(history: Seq<Step>, r: int)
    requires
        can_run(init(), history),
        run(init(), history).confirmed.contains(r),
        is_ready(run(init(), history), run(init(), history).claims),
    ensures ({
        let s = run(init(), history);
        let server = s.servers[s.claims];
        holds(s, server.table.segments, r) || server.memory.contains(r)
    }),
{
    runs_keep_inv(history);
}

} // verus!

fn main() {}
