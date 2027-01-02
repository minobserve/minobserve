# minobserve

[![CI](https://github.com/minobserve/minobserve/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/minobserve/minobserve/actions/workflows/ci.yml?query=branch%3Amain)
[![test coverage](https://raw.githubusercontent.com/minobserve/minobserve/badges/tests.svg)](#what-the-badges-count)
[![proof coverage of core](https://raw.githubusercontent.com/minobserve/minobserve/badges/proofs.svg)](#what-the-badges-count)

Logs and metrics from small edge devices to one server, without gaps after full disks, crashes and
power loss. Two static programs do it:

| | Does | Size | Memory |
|---|---|---|---|
| [minobserve-agent](agent) | reads log files and the systemd journal, scrapes Prometheus metrics, has those of the machine, buffers all on the disk, sends it | 3.6 MB | 2 to 9 MB |
| [minobserve-server](server) | stores them in Lance tables, has a [web UI](web), log search and PromQL | 23 MB | 17 to 26 MB for one agent, more for large searches |

The images are these programs on Alpine. A server that keeps its records on S3 is 4 MB larger.

Records can arrive twice, for example if a reply gets lost. They can arrive late, since each step
waits for the disk.

## Run

Replace `ADMIN-PASSWORD` and `AGENT-PASSWORD` with random ones, such as from `openssl rand -hex 16`. The server
does not start with these two; `docker logs server` says why.

```sh
./build.sh       # both images; FEATURES=s3 and ARCH=arm64 are possible
docker network create minobserve
docker run -d --restart unless-stopped --name server --network minobserve \
    -p 5080:5080 -v server:/data \
    -e MINOBSERVE_USER=admin -e MINOBSERVE_PASSWORD=ADMIN-PASSWORD \
    -e MINOBSERVE_CLUSTERS=edge-1:AGENT-PASSWORD minobserve-server
docker run -d --restart unless-stopped --name agent --network minobserve \
    -v agent:/data -v /var/log:/var/log:ro -e MINOBSERVE_URL=http://server:5080 \
    -e MINOBSERVE_USER=edge-1 -e MINOBSERVE_PASSWORD=AGENT-PASSWORD \
    -e MINOBSERVE_LOGS='/var/log/*.log' minobserve-agent
```

The UI is at http://localhost:5080, with the login `admin`. The agent has a login that can only write,
so that whoever gets hold of a device cannot read the logs of others.

On another machine, the agent needs no network of its own, only the address of the server. For the
logs of other containers, also give it `-v /var/lib/docker/containers:/var/lib/docker/containers:ro`
and the files `/var/lib/docker/containers/*/*-json.log`. Their records have the text in `log`, and
the ID of the container only as part of `file`.

The agent can also send the [systemd journal](agent#journal-and-syslog) and the
[metrics of the machine](agent#metrics-of-the-machine), and run [as a service](agent#as-a-service)
of systemd or OpenRC.

One server can take the data of many clusters. Each gets such a [login of its own](server#clusters),
by which the server marks all its logs and metrics.

[deploy/cloudflare](deploy/cloudflare) runs the server on Cloudflare, with everything in R2.

For Kubernetes and k3s, [deploy/k8s.yaml](deploy/k8s.yaml) runs the server, and an agent on each
node for the logs of all pods. The settings are in the README of the [agent](agent) and the
[server](server).

## Where it comes from

- The server is the small server of a fork of [OpenObserve](https://github.com/openobserve/openobserve).
  It takes writes at the same addresses, but has none of OpenObserve's own storage code. Its new
  log comes from `core/`.
- The UI is the Leptos UI of the same fork.
- The agent is new code. [Vector](https://github.com/vectordotdev/vector) still has over 100,000
  lines after removing all but the parts needed here, which is too much to prove. The agent follows
  the rules that patches made Vector follow: nothing counts as read before it is synced, only
  synced records are sent, each is sent until the server has it, and none is dropped.

## What is proven

`./verify.sh` proves this with [Verus](https://github.com/verus-lang/verus), for all inputs and all
moments at which a machine can stop:

| | Theorem |
|---|---|
| The log that both programs write ([frame.rs](core/src/frame.rs), [journal.rs](core/src/journal.rs)) | After any crash, failed write or failed sync, a restart finds all records that were committed, in order. Damage at the end of a file hides none of them, and nothing is appended after it. |
| The queue of the agent ([queue.rs](core/src/queue.rs)) | Each accepted batch is found after a restart, or was given up for a `Receipt`, see below: `nothing_is_lost`. A queue that says it is empty has nothing left to send. A restart never finds the queue in a state that it refuses. |
| Lines ([lines.rs](core/src/lines.rs)) | Splitting a file into lines skips no byte. |
| The whole way ([system.rs](core/proofs/system.rs)) | For lines that the server takes: each is always at the server, in the queue, or still in its file, and there is always a way on after which all are in the tables. |
| Taking over on S3 ([takeover.rs](core/proofs/takeover.rs)) | With the [log on S3](server#when-the-disk-does-not-last), each later server finds all confirmed records, even while old servers go on, and requests arrive late or repeatedly. |

The first three are about the code that runs. The last two are about models of the design. They have the
network, lost, late and repeated messages, and the logs.

Types carry two results into the code that is not proven. The queue gives up a batch only for a
`Receipt`, which needs a reply of the server or, for records that the server refuses for good, a synced
copy in another directory. The server can only send a success with a `Durable`,
which only a synced write to the log creates, or with a `Saved`, which needs a write to S3 and a check
after it.

### What is assumed

- [disk.rs](core/src/disk.rs) is not proven. It says what the operating system does. Mainly: what
  `fsync` has confirmed survives. A disk or hypervisor that confirms too early breaks this.
- S3 keeps what it has confirmed, a read sees all earlier writes, and a file that must not exist yet
  can only be created once.
- CRC-32 finds each record that was only partly written.
- Three functions of one line in [frame.rs](core/src/frame.rs) do what they say: the checksum, and
  copying and comparing bytes.
- The code around `core/` is tested, not proven: reading and following files, HTTP, and the way
  from the server's log to the Lance tables.
- Verus, the Rust compiler and the libraries are correct.

### What the badges count

[coverage.py](coverage.py) counts lines that end up in the programs, without those of tests, and CI
updates the badges after each change of `main`:

- **Test coverage:** the lines of the agent, `core/` and the server that `cargo test` runs. The tests
  with whole programs, such as crashes, full disks, S3 and Kubernetes, do not count, and neither does
  the UI.
- **Proof coverage of core:** the lines of `core/` in functions that Verus checks. The rest is mainly
  `disk.rs`, and code that no theorem is about, such as the replies to `--help`. Nothing outside
  `core/` is proven, so of all lines this is about one in twenty.

### What can still be lost

- **Log lines deleted before the agent has read them.** While the agent is not running, or its queue
  or disk is full, it cannot read. Log rotation must keep files for longer than that. The agent
  does not read compressed files.
- **Entries of the systemd journal that journald deletes** before the agent has read them.
- **Lines written between the copy and the truncation** of a log rotation with `copytruncate`.
- **Metrics while the agent is not running**, since a scrape only sees the present. While the disk
  or the queue is full, the agent keeps 4 MB of compressed metrics in its memory.
- **Records that the server refuses for good**, if there are too many of them. The agent
  [puts them aside](agent#log-files), and deletes the oldest at a limit.
- **Old records at the disk limit of the server**, by design, unless it has S3.

## Test

```sh
cargo test                                        # after web/build.sh
./verify.sh                                       # needs Verus
sudo tests/failures.py target/x86_64-unknown-linux-musl/release # crashes, power loss, full disks
tests/k3s.sh                                      # the same in Kubernetes, with its log rotation
SERVER_BIN=... MINIO_BIN=... tests/s3/run.sh      # S3 with OpenBao, and outages of both
SERVER_BIN=... MINIO_BIN=... python3 tests/s3/takeover.py # the log on S3, servers that come and go
BIN=... python3 tests/gateway.py nginx             # client certificates, also with haproxy
BIN=... MINIO_BIN=... python3 tests/cloudflare.py # the container for Cloudflare, with wrangler
```

## Releases

A [release](https://github.com/minobserve/minobserve/releases) has archives with the static programs, and
images at `ghcr.io/minobserve`. To check that an archive or image was built here:

```sh
gh attestation verify minobserve-agent-*.tar.gz --repo minobserve/minobserve \
    --signer-workflow minobserve/minobserve/.github/workflows/release.yml --source-ref refs/heads/main
gh attestation verify oci://ghcr.io/minobserve/minobserve-agent:VERSION --repo minobserve/minobserve \
    --signer-workflow minobserve/minobserve/.github/workflows/release.yml --source-ref refs/heads/main
```

Each `.cdx.json` lists the Rust packages in a program, and `THIRD-PARTY.txt.gz` has their licences. In an
image, it is in `/licenses`.

To make one:

1. Run the workflow [Prepare release](https://github.com/minobserve/minobserve/actions/workflows/prepare.yml)
   with a version, which needs a section in [CHANGELOG.md](CHANGELOG.md) that is `not released yet`. It opens a
   pull request with the version, and the date in the changelog. A trial such as `0.1.0-rc.1` leaves the
   changelog as it is, and should come first.
2. Press *Approve workflows to run* in the pull request, which starts its checks. Then review and merge it.
3. A workflow builds it all and then waits for an approval. Give it after CI has passed on `main`. The images
   are at `ghcr.io` from then on. If the workflows on `main` have changed since the merge, GitHub can refuse the
   draft. The job then stops before the images, and says what an admin has to run.
4. When that job has passed, check the draft of the release, and publish it. Before, it has no archives.
   Publishing creates the tag, which only admins can do.

If the job says that CI has not passed, a later merge may have cancelled it: run CI again for that commit, and
then the job.

If a release turns out to be faulty before it is published, reject the run that waits, delete the draft if
there is one, and revert the pull request of the release. After the fix, prepare the same version again. If its
images are at `ghcr.io` already, take the next version, since somebody may have them: after `0.1.0-rc.1` that
is `0.1.0-rc.2`, with the same heading in the changelog, and after `0.1.0` it is `0.1.1`, with the heading
`## 0.1.1, not released yet`.

Without the workflow, `./version.py prepare VERSION` makes the same changes for a pull request of your own.

Once, in the settings on GitHub: allow Actions to create pull requests, and create the environment `release`
with a reviewer and only for the branch `main`. Without the reviewer, a merge publishes the images at once.
After the first release, make the two packages public, since GitHub creates them as private.

## License

[AGPL-3.0](LICENSE), as OpenObserve.
