# minobserve-agent

Sends log files, the systemd journal, Prometheus metrics and those of the machine to [minobserve-server](../server). All of it first goes to a
queue on the disk. If the server is away, it waits there. If the queue or the disk is full, the
agent stops reading log files until there is space again, and then goes on where it stopped.

## Settings

| Variable | Default | |
|---|---|---|
| `MINOBSERVE_URL` | | the server, such as `https://logs.example.com`, required |
| `MINOBSERVE_USER`, `MINOBSERVE_PASSWORD` | | the login, required without a certificate; with the login of a [cluster](../server#clusters), the server marks all as from there |
| `MINOBSERVE_ORG` | `default` | |
| `MINOBSERVE_CA_FILE` | public authorities | the certificates to trust instead, as PEM |
| `MINOBSERVE_CERT_FILE`, `MINOBSERVE_KEY_FILE` | | the [certificate](#client-certificate) of the agent and its key, as PEM |
| `MINOBSERVE_DATA_DIR` | `./data/`, in the image `/data` | the queue, which has to survive restarts. It should be a directory of its own |
| `MINOBSERVE_MAX_DISK_MB` | 256 | how much can wait for the server, at least 16 |
| `MINOBSERVE_LOGS` | | log files, such as `/var/log/*.log,/srv/*/logs/*.log` |
| `MINOBSERVE_JOURNAL` | | the root of the machine whose systemd [journal](#journal-and-syslog) is wanted, such as `/` |
| `MINOBSERVE_STREAM` | `logs` | the log stream |
| `MINOBSERVE_INTERVAL` | 5 | seconds between two looks at the log files |
| `MINOBSERVE_SCRAPE` | | addresses with metrics, such as `http://localhost:9100/metrics` |
| `MINOBSERVE_SYSTEM` | | the root of the machine whose [own metrics](#metrics-of-the-machine) are wanted, such as `/` |
| `MINOBSERVE_SCRAPE_INTERVAL` | 60 | in seconds |
| `MINOBSERVE_LABELS` | | what all records and metrics get, such as `node=a,site=b` |

`MINOBSERVE_LOGS`, `MINOBSERVE_JOURNAL`, `MINOBSERVE_SCRAPE` or `MINOBSERVE_SYSTEM` has to be set.

## Client certificate

With `MINOBSERVE_CERT_FILE` and `MINOBSERVE_KEY_FILE`, the agent shows this certificate to the server,
or rather to a [gateway](../server#client-certificates) in front of it. It then needs no login. The
targets of `MINOBSERVE_SCRAPE` do not get to see the certificate.

A new certificate counts from the next batch on, without a restart, as does a new
`MINOBSERVE_CA_FILE`. If the files are not valid, or the key does not belong to the certificate, the
agent reports it and keeps the last valid ones. If the gateway refuses the certificate, all waits in
the queue.

## Log files

- Each line is a record with the fields `message` and `file`. A line that is a JSON object gives a
  record with its fields instead. The time is when the agent has read the line.
- The agent follows links of root and of its own user. It follows those of others only to files that
  belong to the same user, since they could otherwise make it send any file. If it says that a user
  "made a link to this file of another user", put the real path of the file in `MINOBSERVE_LOGS`.
- Labels of the agent win. If a JSON line has a field of the same name, also with other punctuation or
  capitals, this field gets a `_` at its end.
  A JSON line with about 1000 fields or more stays text in `message`.
- Below a `pods` directory, as in `/var/log/pods/*/*/*.log`, the agent reads the format of
  container runtimes. The records get the time of the line and the fields `namespace`, `pod`,
  `container` and `stream`. Lines that the runtime has split are joined.
- New files are read from their start. So are files that log rotation has made from them, such as
  `app.log.1` or `app.log-20260102`, unless they were read before under their old name.
- Lines longer than 256 KB become several records.
- The files take turns, so one with much to read does not keep the others waiting.
- Each file stays open, so the agent needs a limit of open files (`LimitNOFILE`, `ulimit -Hn`) above
  their number. It raises the soft limit to the hard one by itself.

The queue has the position in each file, in the same entry as the records before it. So a crash
can make the agent send records again, but not skip any.

A record leaves the queue once the server has said that it is saved. Each other reply, such as that
of the login page of a network, only makes the agent try again, with two exceptions:

- After status 413, the agent sends the batch in smaller parts. If a proxy refuses even a single record,
  the agent keeps it and all after it, and says so. The proxy then needs a higher limit: up to 32 MB.
- After status 400 with the JSON body of the server, it looks for the records that the server
  refuses, and sends the others. The refused ones go to files in the directory `refused` of
  `MINOBSERVE_DATA_DIR`, and a message on stderr has the name of the file and the reason. The same
  happens to a single record for which the server itself replies with 413.

On a slow link, the agent gives a batch more time the larger it is, and sends it in smaller parts if
that is not enough. The link has to bring 64 KB, or the largest record if that is more, to the server
within a minute.

So a record that the server will never take does not stop the records after it. The directory can have
1/16 of `MINOBSERVE_MAX_DISK_MB`. After that, the oldest files in it are deleted, with a message.
Files that end with `.json` have one record per line, and those with `.snappy` are remote write
requests, so `curl --data-binary` can send both again.

## Journal and syslog

With `MINOBSERVE_JOURNAL=/`, the agent sends the systemd journal, from the oldest entry that is
there. That includes the messages of the kernel, and what programs send to syslog. The records have
the time of the entry and the fields `message`, `level` (such as `err` or `info`), `program`,
`unit`, `pid`, `host`, and `container` if Docker logs to the journal. As with files, a message that
is a JSON object gives its fields instead.

- The agent runs the `journalctl` of the machine for this, version 236 or later, and has to be root
  or in the group `systemd-journal`.
- The queue has the position in the journal, in the same entry as the records before it. Entries
  that journald deletes before the agent has read them are lost, so `SystemMaxUse` has to be large
  enough for the longest time without space in the queue. A journal in `/run` does not survive a
  reboot.
- Of an entry of more than 16 MB, only a note arrives.

Without systemd, syslog writes files: add `/var/log/messages` or `/var/log/syslog` to
`MINOBSERVE_LOGS`. With both the journal and these files, most messages arrive twice. The agent does
not take syslog messages from the network.

## Metrics

An address of `MINOBSERVE_SCRAPE` can have a login, as in `http://user:password@host/metrics`. Neither
the server nor the messages of the agent get it.

Each target's metrics get the label `instance`. If they have that label already, theirs becomes
`exported_instance`. The metric `up` is 0 if a target did not reply.

## Metrics of the machine

With `MINOBSERVE_SYSTEM=/`, the agent also reads the metrics of the machine, with the names of
[node_exporter](https://github.com/prometheus/node_exporter):

| | |
|---|---|
| CPU | `node_cpu_seconds_total`, `node_load1`, `node_load5`, `node_load15` |
| Memory | `node_memory_*_bytes` for `MemTotal`, `MemFree`, `MemAvailable`, `Buffers`, `Cached`, `SReclaimable`, `SwapTotal`, `SwapFree` |
| File systems | `node_filesystem_*`: `size_bytes`, `free_bytes`, `avail_bytes`, `files`, `files_free`, `readonly` |
| Disks | `node_disk_*_total`: `reads_completed`, `read_bytes`, `writes_completed`, `written_bytes`, `io_time_seconds` |
| Network | `node_network_receive_*_total` and `node_network_transmit_*_total`: `bytes`, `packets`, `errs`, `drop` |
| Start | `node_boot_time_seconds` |

The label `instance` is the name of the machine, unless `MINOBSERVE_LABELS` has one. File systems in
memory, on the network, of FUSE or that are always read-only are left out, and so are the network
interfaces of containers (`veth*`, `cali*`, `lxc*`). A file system that is mounted several times is
there once.

## As a service

The agent is one static program, which `NO_IMAGES=1 ./build.sh` builds without Docker. On the
machine, with the program and the files of [deploy/service](../deploy/service) in one directory:

```sh
install -m 755 minobserve-agent /usr/local/bin/
install -m 600 minobserve-agent.env /etc/         # change it first
# with systemd
install -m 644 minobserve-agent.service /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now minobserve-agent
# with OpenRC
install -m 755 minobserve-agent.openrc /etc/init.d/minobserve-agent
rc-update add minobserve-agent && rc-service minobserve-agent start
```

The queue is in `/var/lib/minobserve-agent`, which has to survive reboots. In the diskless mode of
Alpine it needs a disk of its own. With systemd, the agent runs as root, but can only read files and
write its queue. With OpenRC, it is plain root, and its own messages go to
`/var/log/minobserve-agent.log`.

## In a container

The journal and the metrics of the machine need its files. In Docker, give the agent
`-v /:/host:ro,rslave -e MINOBSERVE_JOURNAL=/host -e MINOBSERVE_SYSTEM=/host`. It needs neither the
network of the host nor more rights. [k8s.yaml](../deploy/k8s.yaml) has the same as comments.
