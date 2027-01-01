//! A model of the whole way of a log line: file, agent, network, server log, tables.
//!
//! The rest of core/ proves the running code of the logs on both sides. This proves that the two
//! are enough together: it is about the model below, not about code. The steps stand for:
//!
//!   Push         `Queue::push` returned Ok. Its theorem `nothing_is_lost` makes it one step.
//!   Reply        `Journal::commit` returned Ok, so the server may answer with a success.
//!   Confirm      `Queue::confirm`, which needs a receipt for the first batch of the queue.
//!   Flush, Trim  the server commits a table, and then deletes that part of its log.
//!
//! Assumptions beyond those of src/disk.rs: a commit of a table is durable and atomic. Requests
//! and replies can be lost, delayed, repeated and reordered, but nobody forges a success reply.
//! A log file keeps its lines until the agent has read them. The server deletes no records by
//! age or for space. It takes each record: those that it refuses for good leave this model.

use vstd::prelude::*;

verus! {

pub struct State {
    /// How many lines programs have written so far. A line is known by its number.
    pub written: int,
    pub agent_runs: bool,
    /// Lines below this are durable in the queue, or were.
    pub pushed: int,
    /// Lines below this are confirmed.
    pub head: int,
    /// Lines below this are deleted from the queue.
    pub deleted: int,
    pub requests: Set<int>,
    pub replies: Set<int>,
    pub server_runs: bool,
    /// What the server has written to its log. The first `synced` lines are durable, and the first
    /// `trimmed` are deleted.
    pub log: Seq<int>,
    pub synced: int,
    pub trimmed: int,
    pub tables: Set<int>,
}

pub enum Step {
    Write,
    Push(int),
    Send(int),
    LoseRequest(int),
    Receive(int),
    Sync,
    Reply(int),
    LoseReply(int),
    Confirm,
    Delete(int),
    Flush(int),
    Trim(int),
    /// Also a power loss, which can undo confirmations but not deletions.
    AgentStops(int),
    AgentStarts,
    /// Keeps some of what was not synced.
    ServerStops(int),
    ServerStarts,
}

pub open spec fn init() -> State {
    State {
        written: 0,
        agent_runs: true,
        pushed: 0,
        head: 0,
        deleted: 0,
        requests: Set::empty(),
        replies: Set::empty(),
        server_runs: true,
        log: Seq::empty(),
        synced: 0,
        trimmed: 0,
        tables: Set::empty(),
    }
}

pub open spec fn enabled(s: State, step: Step) -> bool {
    match step {
        Step::Write => true,
        Step::Push(n) => s.agent_runs && s.pushed <= n <= s.written,
        Step::Send(i) => s.agent_runs && s.deleted <= i < s.pushed,
        Step::LoseRequest(_) => true,
        Step::Receive(i) => s.server_runs && s.requests.contains(i),
        Step::Sync => s.server_runs,
        Step::Reply(k) => s.server_runs && 0 <= k < s.synced,
        Step::LoseReply(_) => true,
        Step::Confirm => s.agent_runs && s.replies.contains(s.head),
        Step::Delete(n) => s.agent_runs && s.deleted <= n <= s.head,
        Step::Flush(n) => s.server_runs && s.trimmed <= n <= s.synced,
        Step::Trim(n) => s.server_runs && s.trimmed <= n <= s.synced && forall|k: int|
            s.trimmed <= k < n ==> s.tables.contains(#[trigger] s.log[k]),
        Step::AgentStops(head) => s.deleted <= head <= s.head,
        Step::AgentStarts => true,
        Step::ServerStops(length) => s.synced <= length <= s.log.len(),
        Step::ServerStarts => true,
    }
}

pub open spec fn after(s: State, step: Step) -> State {
    match step {
        Step::Write => State { written: s.written + 1, ..s },
        Step::Push(n) => State { pushed: n, ..s },
        Step::Send(i) => State { requests: s.requests.insert(i), ..s },
        Step::LoseRequest(i) => State { requests: s.requests.remove(i), ..s },
        // the request stays, so that it can arrive again
        Step::Receive(i) => State { log: s.log.push(i), ..s },
        Step::Sync => State { synced: s.log.len() as int, ..s },
        Step::Reply(k) => State { replies: s.replies.insert(s.log[k]), ..s },
        Step::LoseReply(i) => State { replies: s.replies.remove(i), ..s },
        Step::Confirm => State { head: s.head + 1, ..s },
        Step::Delete(n) => State { deleted: n, ..s },
        Step::Flush(n) => State {
            tables: s.tables.union(s.log.subrange(s.trimmed, n).to_set()),
            ..s
        },
        Step::Trim(n) => State { trimmed: n, ..s },
        Step::AgentStops(head) => State { agent_runs: false, head, ..s },
        Step::AgentStarts => State { agent_runs: true, ..s },
        Step::ServerStops(length) => State {
            server_runs: false,
            log: s.log.take(length),
            synced: length,
            ..s
        },
        Step::ServerStarts => State { server_runs: true, ..s },
    }
}

/// Whether the server has the line in a place that a power loss cannot harm.
pub open spec fn is_stored(s: State, i: int) -> bool {
    s.tables.contains(i) || exists|k: int| s.trimmed <= k < s.synced && #[trigger] s.log[k] == i
}

pub open spec fn inv(s: State) -> bool {
    &&& 0 <= s.deleted <= s.head <= s.pushed <= s.written
    &&& 0 <= s.trimmed <= s.synced <= s.log.len()
    &&& forall|i: int| #[trigger] s.requests.contains(i) ==> 0 <= i < s.pushed
    &&& forall|k: int| 0 <= k < s.log.len() ==> 0 <= #[trigger] s.log[k] < s.pushed
    &&& forall|i: int| #[trigger] s.replies.contains(i) ==> 0 <= i < s.pushed && is_stored(s, i)
    &&& forall|i: int| 0 <= i < s.head ==> #[trigger] is_stored(s, i)
    // a log that is deleted is in the tables, for replies that are late
    &&& forall|k: int| 0 <= k < s.trimmed ==> s.tables.contains(#[trigger] s.log[k])
}

proof fn stays_stored(s: State, step: Step, i: int)
    requires inv(s), enabled(s, step), is_stored(s, i),
    ensures is_stored(after(s, step), i),
{
    let t = after(s, step);
    if !s.tables.contains(i) {
        let k = choose|k: int| s.trimmed <= k < s.synced && #[trigger] s.log[k] == i;
        assert(t.log[k] == i);
    }
}

proof fn step_keeps_inv(s: State, step: Step)
    requires inv(s), enabled(s, step),
    ensures inv(after(s, step)),
{
    let t = after(s, step);
    assert forall|i: int| is_stored(s, i) implies #[trigger] is_stored(t, i) by {
        stays_stored(s, step, i);
    }
    match step {
        Step::Reply(k) => {
            let i = s.log[k];
            if k < s.trimmed {
                assert(s.tables.contains(i));
            }
            assert(is_stored(s, i));
        },
        Step::Confirm => {
            assert(is_stored(s, s.head));
        },
        _ => {},
    }
    assert forall|i: int| #[trigger] t.replies.contains(i) implies 0 <= i < t.pushed && is_stored(t, i) by {
        if !s.replies.contains(i) {
            assert(step is Reply);
        } else {
            assert(is_stored(s, i));
        }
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

proof fn runs_keep_inv(s: State, steps: Seq<Step>)
    requires inv(s), can_run(s, steps),
    ensures inv(run(s, steps)),
    decreases steps.len(),
{
    if steps.len() > 0 {
        runs_keep_inv(s, steps.drop_last());
        step_keeps_inv(run(s, steps.drop_last()), steps.last());
    }
}

/// Whatever has happened, each line is safe at the server, in the agent's queue, or still in its
/// file for the agent to read.
pub proof fn no_line_is_lost(history: Seq<Step>, i: int)
    requires can_run(init(), history), 0 <= i < run(init(), history).written,
    ensures ({
        let s = run(init(), history);
        is_stored(s, i) || s.deleted <= i < s.pushed || s.pushed <= i
    }),
{
    runs_keep_inv(init(), history);
}

proof fn then(s: State, steps: Seq<Step>, step: Step) -> (all: Seq<Step>)
    requires inv(s), can_run(s, steps), enabled(run(s, steps), step),
    ensures
        all == steps.push(step),
        can_run(s, all),
        run(s, all) == after(run(s, steps), step),
        inv(run(s, all)),
{
    let all = steps.push(step);
    assert(all.drop_last() =~= steps);
    runs_keep_inv(s, all);
    all
}

/// Sends what is left, one line after the other.
proof fn send_rest(s: State, steps: Seq<Step>) -> (all: Seq<Step>)
    requires
        inv(s),
        can_run(s, steps),
        run(s, steps).agent_runs,
        run(s, steps).server_runs,
    ensures
        can_run(s, all),
        inv(run(s, all)),
        run(s, all).server_runs,
        run(s, all).head == run(s, all).pushed,
        run(s, all).pushed == run(s, steps).pushed,
        run(s, all).written == run(s, steps).written,
    decreases run(s, steps).pushed - run(s, steps).head,
{
    runs_keep_inv(s, steps);
    let now = run(s, steps);
    if now.head == now.pushed {
        steps
    } else {
        let sent = then(s, steps, Step::Send(now.head));
        let received = then(s, sent, Step::Receive(now.head));
        let synced = then(s, received, Step::Sync);
        let place = run(s, synced).log.len() - 1;
        assert(run(s, synced).log[place] == now.head);
        let replied = then(s, synced, Step::Reply(place));
        let confirmed = then(s, replied, Step::Confirm);
        send_rest(s, confirmed)
    }
}

/// Whatever has happened, there is a way on after which all lines are in the tables. It has no
/// failures. That it comes to pass once disks, network and machines work again is not proven.
pub proof fn all_lines_can_arrive(history: Seq<Step>) -> (steps: Seq<Step>)
    requires can_run(init(), history),
    ensures ({
        let s = run(init(), history);
        can_run(s, steps) && forall|i: int| 0 <= i < s.written ==> #[trigger] run(s, steps).tables.contains(i)
    }),
{
    runs_keep_inv(init(), history);
    let s = run(init(), history);
    let agent = then(s, Seq::empty(), Step::AgentStarts);
    let server = then(s, agent, Step::ServerStarts);
    let pushed = then(s, server, Step::Push(s.written));
    let sent = send_rest(s, pushed);
    let end = run(s, sent);
    let steps = then(s, sent, Step::Flush(end.synced));
    assert forall|i: int| 0 <= i < s.written implies #[trigger] run(s, steps).tables.contains(i) by {
        assert(is_stored(end, i));
        if !end.tables.contains(i) {
            let k = choose|k: int| end.trimmed <= k < end.synced && #[trigger] end.log[k] == i;
            assert(end.log.subrange(end.trimmed, end.synced)[k - end.trimmed] == i);
        }
    }
    steps
}

} // verus!

fn main() {}
