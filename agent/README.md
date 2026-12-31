# minobserve-agent

Sends log files and Prometheus metrics to [minobserve-server](../server). All of it first goes to a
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
| `MINOBSERVE_DATA_DIR` | `./data/`, in the image `/data` | the queue, which has to survive restarts |
| `MINOBSERVE_MAX_DISK_MB` | 256 | how much can wait for the server, at least 16 |
| `MINOBSERVE_LOGS` | | log files, such as `/var/log/*.log,/srv/*/logs/*.log` |
| `MINOBSERVE_STREAM` | `logs` | the log stream |
| `MINOBSERVE_INTERVAL` | 5 | seconds between two looks at the log files |
| `MINOBSERVE_SCRAPE` | | addresses with metrics, such as `http://localhost:9100/metrics` |
| `MINOBSERVE_SCRAPE_INTERVAL` | 60 | in seconds |
| `MINOBSERVE_LABELS` | | what all records and metrics get, such as `node=a,site=b` |

`MINOBSERVE_LOGS` or `MINOBSERVE_SCRAPE` has to be set.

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
- Below a `pods` directory, as in `/var/log/pods/*/*/*.log`, the agent reads the format of
  container runtimes. The records get the time of the line and the fields `namespace`, `pod`,
  `container` and `stream`. Lines that the runtime has split are joined.
- If a field of a line has the name of a label, it gets an underscore at its end.
- New files are read from their start. So are files that log rotation has made from them, such as
  `app.log.1` or `app.log-20260102`, unless they were read before under their old name.
- Lines longer than 256 KB become several records.

The queue has the position in each file, in the same entry as the records before it. So a crash
can make the agent send records again, but not skip any.

A record leaves the queue once the server has said that it is saved. Each other reply, such as that
of the login page of a network, only makes the agent try again.

## Metrics

Each target's metrics get the label `instance`. If they have that label already, theirs becomes
`exported_instance`. The metric `up` is 0 if a target did not reply.
