# minobserve-server

A server for edge devices with little memory and disk space. It takes logs and Prometheus metrics
at the same addresses as OpenObserve, and answers a write only once it is on the disk. The data is
in [Lance](https://github.com/lance-format/lance) tables, which other Lance tools can read.

It has a [small web UI](../web), log search and PromQL. It has no SQL, traces, dashboards,
alerts, pipelines, clusters or users other than the one from the settings, and no
TLS: put it behind a proxy if others can reach the network.

## Settings

| Variable | Default | |
|---|---|---|
| `MINOBSERVE_USER`, `MINOBSERVE_PASSWORD` | | the login, required |
| `MINOBSERVE_CLUSTERS_FILE` or `MINOBSERVE_CLUSTERS` | | the logins of agents, which can only write, see [below](#clusters) |
| `MINOBSERVE_GATEWAY_PASSWORD` | off | lets a gateway name the cluster, see [below](#client-certificates) |
| `MINOBSERVE_CLUSTER_HEADER` | `x-mo-cluster` | the header in which it does so |
| `MINOBSERVE_CLIENT_IP_HEADER` | off | the header in which a proxy puts the address of the client, see [below](#logins-and-connections) |
| `MINOBSERVE_MAX_CONNECTIONS` | 1024 | at least 1, and fewer than set if the limit for open files is low |
| `MINOBSERVE_ADDR`, `MINOBSERVE_PORT` | `0.0.0.0`, `5080` | |
| `MINOBSERVE_DATA_DIR` | `./data/`, in the image `/data` | |
| `MINOBSERVE_MAX_DISK_MB` | 80% of the free space at the start | the oldest records make room for new ones |
| `MINOBSERVE_MAX_AGE_DAYS` | no limit | see [below](#what-gets-deleted) |
| `MINOBSERVE_CLUSTER_MB_PER_DAY` | no limit | how much each cluster can write, see [below](#what-gets-deleted) |
| `MINOBSERVE_MEMORY_MB` | 4 | records in memory before they go into a file; twice as many at most |
| `MINOBSERVE_FLUSH_SECONDS` | 600 | seconds after which they go into a file in any case |
| `MINOBSERVE_S3_URI` | | `s3://bucket/device`, see [below](#s3) |
| `MINOBSERVE_S3_LOG` | 0 | 1 for a disk that does not last, see [below](#when-the-disk-does-not-last) |
| `MINOBSERVE_SYNC_DELAY_MS` | 50, or 1000 with `MINOBSERVE_S3_LOG` | how long a write waits for others, to share one fsync or one write to S3 |

### What gets deleted

The server deletes whole segments. The age of one is that of its newest record, by the time of the
record or, if that is in the future, by the time at which the server saved it. So a device with a wrong
clock cannot make others lose their records. Since a segment can have records of different ages, some
can stay for longer than `MINOBSERVE_MAX_AGE_DAYS`: up to this many days after the server got them, or
got others that were merged with them.

Nothing else removes records. There is no way to delete a single one, such as a password that got into
the logs. So change such a password at once. To get rid of the record itself before its time, set
`MINOBSERVE_MAX_AGE_DAYS` to fewer days until the server has deleted it, which also deletes all others
of that age, and those on S3. Whoever can read copies of the data directory still has it.

At the disk limit, the oldest records go first, whoever they are from. A cluster that writes very much
then leaves less room for the others. `MINOBSERVE_CLUSTER_MB_PER_DAY` limits each cluster, counted before
compression. Beyond the limit it gets status 429, and its agents keep the records and send them later.
As a start, take the disk limit, times 10 for compression, divided by the number of clusters and of days
that you want to keep. A restart of the server starts a new day.

The default disk limit only ever grows, and is kept in the file `max_disk`. If something else fills
the disk, the server refuses writes with status 503 until there is space again, and deletes nothing.
Clients have to send refused writes again, as [minobserve-agent](../agent) does. A record can then
arrive twice.

## Limits of a write

- The names of streams and fields stay in the memory, and those of one cluster can need 8 MB: about
  500 streams, or 7,000 fields with a column. Beyond that, new fields work as before but are not
  listed, and a write into a new stream gets the status 429. All clusters together have 64 MB, of which
  the main login can use half. A stream without records, such as after the age limit, goes away.
- A cluster can describe about 5,000 metrics with short texts, or 900 with the longest, which has 1 KB.
  It cannot change what others say.
- A request can have 32 MB after decompression, and its records can need 64 MB of memory. Otherwise
  the reply has status 413, and the client has to send fewer records at once.
- All requests together can need about 100 MB, and those of one login two thirds of it. Beyond that they
  get status 503. A client that sends nothing for 30 seconds in the middle of a request gets 408, as does
  one that is slower than 16 KB/s after a minute. Both can be sent again.
- A series can have 1000 labels. Otherwise the whole request gets status 400.
- A log record can have 1000 fields. More of them, and those whose name has more than 256 bytes, are
  together in the field `more_fields` as JSON text. Objects that would exceed these limits stay JSON
  text too, as does a record or field with more than 10,000 values. Nothing is left out. If two
  names become the same, the one that is already in its final form and not nested keeps it, and another
  gets a `_` at its end.

## Logins and connections

- An address can try 10 wrong names or passwords, and one more every 6 seconds. After that it gets
  status 429, also for the main login. An IPv6 network counts as one address, and a /48 together can try
  100. Failed logins are in the log of the server.
- The right login of a cluster or gateway always works, however many others fail, so that nobody can keep
  agents out by failing on purpose. So nothing slows down somebody who guesses it. It needs 12 characters,
  but something like `berlin-12345` is still weak: take a random one, such as from `openssl rand -hex 16`.
- The server does not start with a password of the examples.
- Behind a proxy, all clients have the address of the proxy. With `MINOBSERVE_CLIENT_IP_HEADER`, the
  server takes it from this header, such as `X-Real-IP`. The proxy has to set it in each request, since
  otherwise a client can choose its address.
- A session of the UI ends after 7 days or with "Log out". On Cloudflare and other places without a
  lasting disk, an ended session works again after a restart until its 7 days are over. A new main
  password ends all sessions.
- The cookie gets `Secure` if the browser uses HTTPS. No other site can show the UI in a frame.
- A client has 20 seconds for the head of a request, and there can be `MINOBSERVE_MAX_CONNECTIONS`.
  One address can have half of them, or all with `MINOBSERVE_CLIENT_IP_HEADER`, so set that behind a proxy.
  The log of the server says when connections have to wait or are refused.
- `/healthz` replies with 200 while the server runs, and says `"status":"writes fail"` if the last write
  has failed, such as with a full disk. `/writez` then replies with 503, for monitoring. Do not use it as
  the readiness probe of Kubernetes: without requests, no write could ever work again.

## Clusters

With `MINOBSERVE_CLUSTERS_FILE`, many clusters can send to one server. The file has a line
`name:password` for each of them, where a name has letters, digits and `-_.` only:

```
berlin-3:a-long-random-password
paris-1:another-random-password
```

`MINOBSERVE_CLUSTERS` has the same without a file, with spaces between the clusters, so a
password in it cannot have spaces. It cannot change without a restart.

The agents of a cluster get its name as `MINOBSERVE_USER`, and its password. No agent needs the main
login, with which whoever has the device could read all logs.

- Such a login can only write. It cannot search, list anything, or log in to the UI.
- The server gives each log record the field `cluster` with this name, and each metric the label
  `cluster`. A search for `cluster=berlin-3` finds them, as does `up{cluster="berlin-3"}`.
- What the agent itself has sent as `cluster` moves to the field `cluster_`, or to the label
  `exported_cluster`. So no cluster can pass for another.
- Changes to the file count at once, without a restart. If the new content is not valid, the
  server reports the line and keeps the last valid list.
- With the main login, nothing is added.

The passwords and data are only as safe as the way to the server. It has no TLS, so clusters
elsewhere need a proxy with HTTPS in front of it.

### Client certificates

Clusters can also identify themselves with client certificates. A gateway, such as nginx or HAProxy,
checks them, and tells the server the name of the cluster in a header:

```
X-Mo-Cluster: berlin-3
Authorization: Basic ...        # gateway:PASSWORD in base64
```

This is off until `MINOBSERVE_GATEWAY_PASSWORD` is set. The header counts only together with the login
`gateway` and this password, so that nobody else who can reach the server can name a cluster. A
request without the header, with two of them, or with a name that has other characters than letters,
digits and `-_.` gets status 401. All else is as with the logins above, which also go on working for
agents that reach the server another way. A new cluster needs only a certificate.

[deploy/gateway](../deploy/gateway) has examples for nginx and HAProxy that take the name from the CN of
the certificate. For other gateways:

- It has to replace both headers if the client has sent them, not add its own.
- It has to accept bodies of 32 MB.
- It should have a way to refuse a certificate before its end, as below.
- The UI needs another host name or port without client certificates, where the gateway does not
  set these headers.

### A lost device

If a device used a login, delete its line from `MINOBSERVE_CLUSTERS_FILE`. That counts at once.
`MINOBSERVE_CLUSTERS` needs a restart.

A certificate works until it ends, so short ones that a program renews are the easiest way. To refuse one
earlier, the gateway needs a revocation list (CRL) of the authority. One who has the authority as the
files `clusters-ca.pem` and `clusters-ca.key` can make it with OpenSSL:

```sh
cat >crl.cnf <<'END'
[ca]
default_ca = clusters
[clusters]
database = revoked.txt
crlnumber = crl-number
default_md = sha256
END
touch revoked.txt && echo 01 >crl-number
revoke() { openssl ca -config crl.cnf -cert clusters-ca.pem -keyfile clusters-ca.key "$@"; }
revoke -revoke berlin-3.pem                    # the certificate of the lost device
revoke -gencrl -crldays 365 -out crl.pem       # again after each change
```

Put `crl.pem` beside the other files of the gateway, activate the line for it in the example, and
reload the gateway after each change. **After `-crldays`, the gateway refuses all clusters** until it
has a new list, so renew it in time. Their agents keep the records until then, as far as their disk has
space. Keep a copy of each certificate that you give away, since `-revoke` needs it.

## S3

Only a server built with `FEATURES=s3` has this. With `MINOBSERVE_S3_URI`, all segments also go to S3 soon after they are written, and the local disk keeps
the newest ones as a cache. Each device needs an address of its own. The tables there are complete
Lance tables, apart from the last minutes.

- Writes do not wait for S3. If it is away, segments wait on the disk.
- At the disk limit, only segments that are on S3 lose their local copy. If that is not enough, the
  server refuses writes with status 503 until S3 is back. Nothing is deleted. The write-ahead log
  can exceed the limit by a few times `MINOBSERVE_MEMORY_MB`.
- Records on S3 are deleted only after `MINOBSERVE_MAX_AGE_DAYS`. A lifecycle rule must not
  delete them, but should abort incomplete multipart uploads.
- A server with an empty data directory takes over the records at its address, and the previous
  server stops uploading. What was not uploaded yet stays on the old disk.
- A search first looks at the summary of each segment, which stays on the disk. Counts over time, by
  level or by another field with at most 16 values often need nothing else. Neither do words that
  are nowhere. All else reads only the parts of the files that can match.
- The first start needs S3. Later ones do not, unless the log is there too.
- Lists of metrics and labels without a time range cover only what is on the disk.

The bucket and keys come from the usual variables: `AWS_REGION`, `AWS_ENDPOINT_URL` for other
servers than AWS, and `AWS_ACCESS_KEY_ID` with `AWS_SECRET_ACCESS_KEY`. Without keys, these work:

| | |
|---|---|
| Web identity (STS) | `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN`, maybe `AWS_ENDPOINT_URL_STS` (HTTPS) |
| EKS Pod Identity, ECS | the variables that these set |
| EC2, or a program that acts like it | maybe `AWS_METADATA_ENDPOINT` |

`SSL_CERT_FILE` names the certificates of a private authority. The server needs to read, write, list
and delete below its address.

With OpenBao or Vault as the issuer, its agent keeps the token file fresh. The agent reads the token
again every `static_secret_render_interval`, by default 5 minutes. For tokens of an hour, 30 minutes
are enough. [tests/s3/run.sh](../tests/s3/run.sh) has a complete example.

### When the disk does not last

Containers of some clouds, such as those of Cloudflare, start with an empty disk each time. With
`MINOBSERVE_S3_LOG=1`, the server replies to a write only once S3 has it, in `wal/`. The local disk is
only a cache, which each start empties. A new server reads the lists of the tables and the log, and
goes on where the last one stopped.

- A write takes about a second, most of which is `MINOBSERVE_SYNC_DELAY_MS`. While S3 is away, the
  server refuses writes with status 503, and the agents keep the data.
- All writes of that time share one `PUT` and one `HEAD`. A shorter delay means more requests, which
  S3 and R2 charge for. Without writes there are almost none.
- The server that starts last has the address. Any other notices it before its next reply, and stops
  with an error. So the old one may still run during an update, but never let two servers restart
  each other: only one at a time should be meant to run.
- Each start leaves an empty file in `epochs/`. Nothing may delete these, since an old server that
  was frozen could then go on.
- The bucket has to support `If-None-Match` for `PUT`, as AWS, R2 and MinIO do.
- An existing server without this setting has its newest records only on its disk. To change over, stop
  the agents, wait for `MINOBSERVE_FLUSH_SECONDS` and the message about the upload, and start a server with
  an empty data directory. There is no way back to a log on the disk at the same address.

[deploy/cloudflare](../deploy/cloudflare) has all that is needed to run the server there. For R2 with
another host, set `AWS_ENDPOINT_URL=https://ACCOUNT.r2.cloudflarestorage.com`, `AWS_REGION=auto`, and the
keys of an R2 token that can read and write the bucket. So far this is tested with MinIO only.

## API

All but the login and `/healthz` and `/writez` need basic auth, or the cookie of the login. The login of a
[cluster](#clusters) is enough for the first two.

| Request | |
|---|---|
| `POST /api/{org}/{stream}/_json`, `_multi` | logs as a JSON array, or one object per line |
| `POST /api/{org}/prometheus/api/v1/write` | Prometheus remote write |
| `POST /api/{org}/_query` | log search |
| `GET /api/{org}/prometheus/api/v1/...` | `query`, `query_range`, `labels`, `label/{name}/values`, `series`, `metadata` |
| `GET /api/{org}/streams?type=logs`, `metrics` | names, fields and sizes |

Names of organizations and streams become lowercase, and other characters than letters, digits and `-`
become `_`: `Prod/My.App` is `prod/my_app`. Requests can use either form. So two names that differ only
in this way share their data.

A log search has times in microseconds, and the same [search text](../web#search) as the UI:

```json
{"stream": "app", "search": "timeout level=error", "start": 0, "end": 1800000000000000, "size": 100}
```

It returns the newest records as `hits`, and a `notice` if no record has one of the fields. With `"step": 60` or `"by": "level"` it returns `counts`
instead: a list of time, value and number of records.

## How it stores data

1. All writes go to one log in `wal/`, whose code is [proven](../README.md#what-is-proven). Writes
   that arrive together share an fsync.
2. Records are also in memory, until there are enough for a segment: a Lance file, and an index of
   its words from 1 MB on. The new version of the table is then written, and the log deleted.
3. Eight or more small segments become one.
4. Each segment of logs has a summary in `meta/`: counts for each minute (or longer, if it covers
   more than a day or very many different times), the time and number ranges of each 1024 records, and a Bloom filter of the
   words. It takes 1 to 2 % of the space of the segment.

However the records look, a segment is made in batches of 8192 records, and its index in parts of
32 MB, so this needs little more memory than the records themselves.

After a crash the log fills the memory again. Each table knows the last log file it has saved, so
that nothing is added twice.

A log stream has a column for each of its first 200 fields, with the type of the first value. Other
fields and values are in the JSON column `_overflow`. The metrics of an organization are one table
with a row per series and stretch of time.
