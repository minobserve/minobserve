# Changelog

All that matters for users, the newest first. Fixes of vulnerabilities are marked with **Security** and
have an [advisory](https://github.com/minobserve/minobserve/security/advisories).

## 0.1.0, not released yet

The first release: an agent that sends log files, the systemd journal and metrics, and a server with a
UI that keeps and searches them. Both keep all that they have confirmed through crashes, power loss and
full disks. Records can arrive twice.

Before you use it:

- Give each agent a login of its own, or a client certificate, since the main login can read everything.
  The password of a cluster or gateway needs at least 12 characters.
- The server has no TLS. Put a proxy with HTTPS in front of it if others can reach the network.
- At the disk limit, the oldest records go, whoever they are from. `MINOBSERVE_CLUSTER_MB_PER_DAY` limits
  each cluster, and is off by default.
- There is no way to delete a single record before its time.
