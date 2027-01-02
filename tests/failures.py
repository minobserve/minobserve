#!/usr/bin/env python3
"""Runs the agent and the server through crashes, power loss, full disks and log rotation, and
then checks that each log line and each scrape has arrived.

Usage: tests/failures.py DIR [seconds] [seed]
DIR has the programs minobserve-agent and minobserve-server. Needs root, for its own file systems.
"""

import base64
import fcntl
import http.server
import json
import os
import random
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from collections import Counter
from unittest import mock

BIN = os.path.abspath(sys.argv[1])
SECONDS = int(sys.argv[2]) if len(sys.argv) > 2 else 60
SEED = int(sys.argv[3]) if len(sys.argv) > 3 else random.randrange(10**6)
# below those that Linux gives to outgoing connections
PORT, METRICS_PORT = 20000 + os.getpid() % 10000, 10000 + os.getpid() % 10000
URL = f"http://127.0.0.1:{PORT}"
# The agent has this login, and claims to be another cluster.
CLUSTER = "edge-1"
LOGIN = "Basic " + base64.b64encode(b"u:p").decode()
FILES = 3
# No line may be deleted before the agent could read it, however long it was not running.
KEEP = 50
# EXT4_IOC_SHUTDOWN, and its flag to drop all that was not synced
SHUTDOWN, NO_FLUSH = 0x8004587D, 2

random.seed(SEED)
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
work = tempfile.mkdtemp(prefix="minobserve-")
start_time = time.time()


def call(path, body=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Authorization": LOGIN, "Content-Type": "application/json"}
    request = urllib.request.Request(URL + "/api/default/" + path, data, headers)
    return json.load(urllib.request.urlopen(request, timeout=60))


def run(*command):
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL)


class Program:
    """A program with its data on a file system of its own."""

    def __init__(self, name, megabytes, env):
        self.name, self.process = name, None
        self.dir, self.image = f"{work}/{name}", f"{work}/{name}.img"
        self.env = {**env, "MINOBSERVE_DATA_DIR": self.dir + "/data"}
        self.log = open(f"{work}/{name}.log", "ab")
        self.stops, self.full_since, self.full_until = [], None, 0
        run("truncate", "-s", f"{megabytes}M", self.image)
        run("mkfs.ext4", "-q", self.image)
        os.mkdir(self.dir)
        self.mount()

    def mount(self):
        run("mount", "-o", "loop", self.image, self.dir)

    def start(self):
        program = [f"{BIN}/minobserve-{self.name}"]
        self.process = subprocess.Popen(program, env=self.env, stdout=self.log, stderr=self.log)

    def kill(self):
        self.process.kill()
        self.process.wait()
        now = time.time()
        # what it had only in its memory: the last scrape, or all since its disk was full, which
        # it writes with the next scrape after there is room
        is_full = self.full_since and now < self.full_until + 1.5
        self.stops.append((self.full_since if is_full else now - 1.5, now))

    def cut_power(self):
        fd = os.open(self.dir, os.O_RDONLY)
        fcntl.ioctl(fd, SHUTDOWN, struct.pack("I", NO_FLUSH))
        os.close(fd)
        self.kill()
        run("umount", self.dir)
        self.mount()
        # it stays shut down while a program with a copy of all mounts runs, such as a browser
        while not self.is_usable():
            run("umount", self.dir)
            time.sleep(1)
            self.mount()

    def is_usable(self):
        try:
            os.listdir(self.dir)
            os.utime(self.dir)
            return True
        except OSError:
            return False

    def fill_disk(self):
        # with little time since it was full before, what waited then is still only in the memory
        if time.time() > self.full_until + 1.5:
            self.full_since = time.time() - 1.5
        self.full_until = float("inf")
        for size in (1 << 20, 4096, 1):
            try:
                with open(self.dir + "/filler", "ab", buffering=0) as filler:
                    while filler.write(b"x" * size):
                        pass
            except OSError:
                continue

    def free_disk(self):
        if os.path.exists(self.dir + "/filler"):
            os.remove(self.dir + "/filler")
            # otherwise it is back after a power cut
            fd = os.open(self.dir, os.O_RDONLY)
            os.fsync(fd)
            os.close(fd)
        self.full_until = time.time()


class Metrics(http.server.BaseHTTPRequestHandler):
    """Its counter grows with each scrape, so that a lost one shows."""

    served = []

    def do_GET(self):
        self.served.append(time.time())
        body = f"# TYPE scrapes counter\nscrapes {len(self.served)}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


written = [0] * FILES
is_writing = True


def write_logs():
    """Writes numbered lines, and renames the files from time to time."""
    chance = random.Random(SEED)
    files = [open(f"{work}/logs/f{i}.log", "a") for i in range(FILES)]
    while is_writing:
        for i in range(FILES):
            for _ in range(chance.randrange(40)):
                files[i].write(f"file{i} n{written[i]} {chance.getrandbits(320):x}\n")
                written[i] += 1
            files[i].flush()
            if chance.random() < 0.01:
                path = f"{work}/logs/f{i}.log"
                for n in range(KEEP - 1, 0, -1):
                    if os.path.exists(f"{path}.{n}"):
                        os.rename(f"{path}.{n}", f"{path}.{n + 1}")
                os.rename(path, path + ".1")
                files[i].close()
                files[i] = open(path, "a")
        time.sleep(0.02)


def seen_lines():
    seen = Counter()
    end = int(time.time() * 1e6) + 1
    start, length = int(start_time * 1e6), 2_000_000
    # in stretches, since one search returns a limited number of records
    while start < end:
        body = {"stream": "logs", "start": start, "end": start + length, "size": 100_000}
        hits = call("_query", body)["hits"]
        if len(hits) == 100_000:
            # the agent has just sent much of what waited
            length //= 2
            assert length > 0
            continue
        for hit in hits:
            assert hit["cluster"] == CLUSTER and hit["cluster_"] == "other", hit
            file, n, _ = hit["message"].split()
            seen[int(file[4:]), int(n[1:])] += 1
        start += length
        length = 2_000_000
    return seen


def seen_scrapes():
    span = int(time.time() - start_time) + 10
    end = int(time.time())
    query = f"query=scrapes&start={end - span}&end={end}&step=0.25"
    result = call("prometheus/api/v1/query_range?" + query)["data"]["result"]
    for series in result:
        labels = series["metric"]
        assert labels["cluster"] == CLUSTER and labels["exported_cluster"] == "other", labels
    return {int(float(value)) for series in result for _, value in series["values"]}


def missing():
    seen = seen_lines()
    lost = [(i, n) for i in range(FILES) for n in range(written[i]) if not seen[i, n]]
    return seen, lost


def missing_scrapes(until):
    """Of those before this time, without what only the memory of the agent had when it stopped."""
    expected = {
        n for n, at in enumerate(Metrics.served, 1)
        if at < until and not any(a < at < b + 0.1 for a, b in agent.stops)
    }
    return sorted(expected - seen_scrapes())


def wait_for_all(look):
    """Looks until nothing is missing. A look counts only if the server gave each of its replies."""
    deadline, found = time.time() + 60, None
    while time.time() < deadline and (found is None or found[1] or found[2]):
        time.sleep(2)
        found = None
        try:
            found = look()
        except OSError as error:
            print("The server does not reply:", error)
    assert found is not None, "the server does not reply"
    return found


def test_wait_for_all():
    def wait(*replies):
        """What it returns, and how often it looked. The last reply stays."""
        now, looks = 0, 0

        def sleep(seconds):
            nonlocal now
            now += seconds

        def look():
            nonlocal looks
            looks += 1
            if isinstance(reply := replies[min(looks, len(replies)) - 1], Exception):
                raise reply
            return reply

        # its own clock, so that a busy machine changes nothing
        with mock.patch.multiple(time, time=lambda: now, sleep=sleep), mock.patch("builtins.print"):
            try:
                return wait_for_all(look), looks
            except AssertionError:
                return None, looks

    away, no_line, no_scrape, good = OSError(), ({}, [1], []), ({}, [], [1]), ({}, [], [])
    assert wait(away, no_line, no_scrape, good) == (good, 4)
    # what an earlier look found does not count
    assert wait(no_line, away, good) == (good, 3)
    assert wait(no_line, away) == (None, 30)
    assert wait(no_scrape) == (no_scrape, 30)


test_wait_for_all()
os.mkdir(work + "/logs")
with open(work + "/clusters", "w") as clusters:
    clusters.write(f"{CLUSTER}:cluster-secret\n")
server = Program("server", 400, {
    "MINOBSERVE_PORT": str(PORT), "MINOBSERVE_ADDR": "127.0.0.1", "MINOBSERVE_MEMORY_MB": "1",
    "MINOBSERVE_FLUSH_SECONDS": "5", "MINOBSERVE_CLUSTERS_FILE": work + "/clusters",
    "MINOBSERVE_USER": "u", "MINOBSERVE_PASSWORD": "p",
})
agent = Program("agent", 48, {
    "MINOBSERVE_URL": URL, "MINOBSERVE_LOGS": work + "/logs/*.log", "MINOBSERVE_INTERVAL": "1",
    "MINOBSERVE_SCRAPE": f"http://127.0.0.1:{METRICS_PORT}/metrics",
    "MINOBSERVE_SCRAPE_INTERVAL": "1", "MINOBSERVE_LABELS": "cluster=other",
    "MINOBSERVE_USER": CLUSTER, "MINOBSERVE_PASSWORD": "cluster-secret",
})
metrics = http.server.ThreadingHTTPServer(("127.0.0.1", METRICS_PORT), Metrics)
threading.Thread(target=metrics.serve_forever, daemon=True).start()
writer = threading.Thread(target=write_logs)
status, events = 1, Counter()
print(f"Seed {SEED}, logs in {work}")
try:
    server.start()
    agent.start()
    writer.start()
    while time.time() < start_time + SECONDS:
        time.sleep(random.uniform(0.2, 2))
        program = random.choice([agent, server])
        event = random.choice(["kill", "power", "full", "full and kill", "away"])
        events[f"{program.name} {event}"] += 1
        if event == "kill":
            program.kill()
        elif event == "power":
            program.cut_power()
        elif event == "away":
            program.kill()
            time.sleep(random.uniform(1, 4))
        else:
            program.fill_disk()
            time.sleep(random.uniform(1, 4))
            if "kill" in event:
                program.kill()
                # it may not be able to start on a full disk
                program.start()
                time.sleep(1)
                program.kill()
            program.free_disk()
        if program.process.poll() is not None:
            program.start()
    is_writing = False
    writer.join()
    print(", ".join(f"{count}x {event}" for event, count in sorted(events.items())))
    end = time.time()

    def look():
        for program in (agent, server):
            if program.process.poll() is not None:
                program.start()
        # scrapes wait behind the lines in the queue, so they can be later
        return *missing(), missing_scrapes(end)

    seen, lost, lost_scrapes = wait_for_all(look)
    twice = sum(seen.values()) - len(seen)
    print(f"{sum(written)} lines written, {len(lost)} lost, {twice} more than once")
    print(f"{len(Metrics.served)} scrapes served, {len(lost_scrapes)} lost", lost_scrapes[:9])
    for program in (agent, server):
        with open(f"/proc/{program.process.pid}/status") as file:
            memory = [line.split()[1] for line in file if line.startswith("VmHWM")]
        print(f"The {program.name} has used up to {int(memory[0]) >> 10} MB of memory")
    status = 1 if lost or lost_scrapes else 0
    print("FAILED" if status else "OK")
finally:
    is_writing = False
    for program in (agent, server):
        if status:
            with open(program.log.name, errors="replace") as file:
                print(f"--- the end of {program.name}.log", *file.read().splitlines()[-30:], sep="\n")
        if program.process and program.process.poll() is None:
            program.kill()
        run("umount", program.dir)
        os.remove(program.image)
sys.exit(status)
