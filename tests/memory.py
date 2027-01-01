#!/usr/bin/env python3
"""Sends the server small requests whose records need much memory, and checks how much it uses,
also when it reads them again from its log after a crash.

Usage: tests/memory.py DIR [name...]
DIR has the program minobserve-server.
"""

import base64
import gzip
import http.client
import itertools
import json
import os
import subprocess
import sys
import tempfile
import threading
import time

BIN = os.path.abspath(sys.argv[1])
# far below the 1 GiB that deploy/k8s.yaml gives the server
MAX_MB = 200
DAY = 86_400_000_000
LETTERS = "abcdefghijklmnopqrstuvwxyz0123456789"


def login(user, password):
    return "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()


MAIN, CLUSTER, OTHER = login("u", "p" * 12), login("c1", "a" * 12), login("c2", "b" * 12)


def fail(message):
    # a thread ends without a word otherwise
    print(f"{threading.current_thread().name}: {message}", flush=True)
    raise SystemExit


class Server:
    def __init__(self, port):
        self.port, self.dir, self.peak = port, tempfile.mkdtemp(prefix="minobserve-"), 0
        self.env = {
            "MINOBSERVE_USER": "u",
            "MINOBSERVE_PASSWORD": "p" * 12,
            "MINOBSERVE_CLUSTERS": f"c1:{'a' * 12}\nc2:{'b' * 12}",
            "MINOBSERVE_ADDR": "127.0.0.1",
            "MINOBSERVE_PORT": str(port),
            "MINOBSERVE_DATA_DIR": self.dir + "/data",
        }
        self.start()

    def start(self):
        out = open(self.dir + "/out", "a")
        self.process = subprocess.Popen([BIN + "/minobserve-server"], env=self.env, stdout=out, stderr=out)
        end = time.time() + 30
        while time.time() < end:
            try:
                if self.call("GET", "/healthz")[0] == 200:
                    return
            except OSError:
                self.check()
                time.sleep(0.1)
        fail("The server does not answer")

    def check(self):
        """Fails if the server stopped or needs too much."""
        status = open(f"/proc/{self.process.pid}/status").read()
        peaks = [int(line.split()[1]) >> 10 for line in status.splitlines() if line.startswith("VmHWM")]
        if self.process.poll() is not None or not peaks:
            fail(f"The server stopped: {open(self.dir + '/out').read()[-1000:]}")
        self.peak = max(self.peak, peaks[0])
        if self.peak > MAX_MB:
            self.process.kill()
            fail(f"The server needs {self.peak} MB")

    def call(self, method, path, body=None, auth=MAIN, encoding=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        headers = {"Authorization": auth, "Content-Type": "application/json"}
        if encoding:
            headers["Content-Encoding"] = encoding
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def write(self, records, stream="s", auth=CLUSTER):
        body = records if isinstance(records, bytes) else json.dumps(records).encode()
        path = f"/api/default/{stream}/_json"
        return self.call("POST", path, gzip.compress(body, 1), auth, "gzip")[0]

    def count(self, search, stream="s"):
        query = {"stream": stream, "search": search, "start": 0, "end": 2**62}
        for more in [{"size": 1000}, {"step": 2**30}]:
            status, body = self.call("POST", "/api/default/_query", json.dumps(query | more))
            assert status == 200, body
        return sum(count for _, _, count in json.loads(body)["counts"])

    def log_size(self):
        files = os.scandir(self.dir + "/data/wal")
        return sum(file.stat().st_size for file in files)

    def wait_for_flush(self, left=4096):
        end = time.time() + 30
        while self.log_size() > left:
            self.check()
            if time.time() > end:
                fail(f"The log still has {self.log_size()} bytes")
            time.sleep(0.1)
        self.check()

    def crash(self):
        self.check()
        self.process.kill()
        self.process.wait()
        self.start()


def check_logs(server, records, search, expected):
    """Once with a flush soon after the write, and once with a crash before it."""
    for stream, crash in [("s", False), ("t", True)]:
        status = server.write(records, stream)
        if status != 200:
            fail(f"The status of a write is {status}")
        if crash:
            server.crash()
        server.wait_for_flush()
        found = server.count(search, stream)
        if found != expected:
            fail(f"{found} records instead of {expected}")
    server.check()


def empty(server):
    """Each record takes a place in each of the columns."""
    first = json.dumps({f"f{n}": n for n in range(200)})
    check_logs(server, f"[{first}{',{}' * 1_200_000}]".encode(), "f7=7", 1)


def days(server):
    """Each record is in a time slot of its own."""
    fields = "".join(f',"{a}{b}":1' for a, b in itertools.product(LETTERS[:10], LETTERS[:19]))
    records = ",".join(f'{{"_timestamp":{10**15 + DAY * n}{fields}}}' for n in range(22_000))
    check_logs(server, f"[{records}]".encode(), "aa=1", 22_000)


def words(server):
    """Each word is in only one record."""
    words = map("".join, itertools.product(LETTERS, repeat=4))
    lines = [" ".join(itertools.islice(words, 15_000)) for _ in range(100)]
    check_logs(server, [{"log": line} for line in lines], "aaaa", 1)


def streams(server):
    """Each stream and each name of a field is new."""
    statuses = []

    def write(first):
        for n in range(first, 800, 4):
            record = {f"{n}-{field}-{'x' * 200}": 1 for field in range(1000)}
            statuses.append(server.write([record], f"s{n}"))

    threads = [threading.Thread(target=write, args=[first]) for first in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    if set(statuses) - {200, 429, 503} or 429 not in statuses:
        fail(f"The statuses of the writes are {set(statuses)}")
    server.crash()
    status = server.write([{"log": "mine"}], "mine", OTHER)
    if status != 200:
        fail(f"The status of a write of another cluster is {status}")
    server.wait_for_flush(1 << 20)
    server.crash()


def number(value):
    """A number in the format of Protocol Buffers and snappy."""
    data = b""
    while value > 127:
        data, value = data + bytes([value & 127 | 128]), value >> 7
    return data + bytes([value])


def field(tag, data):
    return number(tag << 3 | 2) + number(len(data)) + data


def snappy(data):
    parts = [data[start : start + 65536] for start in range(0, len(data), 65536)]
    literals = [b"\xf4" + (len(part) - 1).to_bytes(2, "little") + part for part in parts]
    return number(len(data)) + b"".join(literals)


def descriptions(server):
    """Requests without samples, with long descriptions and with very many."""

    def write(auth, pairs):
        body = b"".join(field(3, field(2, name) + field(4, text)) for name, text in pairs)
        path = "/api/default/prometheus/api/v1/write"
        status = server.call("POST", path, snappy(body), auth)[0]
        if status not in (204, 503):
            fail(f"The status of a write is {status}")

    write(OTHER, [(b"up", b"mine")])
    for n in range(8):
        write(CLUSTER, [(b"long%d_%d" % (n, m), b"x" * 3_000_000) for m in range(5)])
        write(CLUSTER, [(b"many%d_%d" % (n, m), b"%d" % m) for m in range(100_000)])
    write(CLUSTER, [(b"up", b"not mine")])
    server.crash()
    # the server waits for so much before a flush
    server.wait_for_flush(16 << 20)
    if b'"mine"' not in server.call("GET", "/api/default/prometheus/api/v1/metadata")[1]:
        fail("The description of another cluster is gone")


def text(server):
    """Each word is in the same record."""
    words = list(map("".join, itertools.product(LETTERS, repeat=4)))
    fields = {"message": "Hi", "log": "Ho"}
    record = {name: " ".join(word + end for word in words) for name, end in fields.items()}
    check_logs(server, [record], "zzzzho", 1)


TESTS = [empty, days, words, text, streams, descriptions]
names = sys.argv[2:]


def run(index, test):
    server = Server(21000 + os.getpid() % 9000 + index)
    try:
        test(server)
    finally:
        server.process.kill()
    print(f"{test.__name__}: at most {server.peak} MB", flush=True)
    passed.append(test)


passed = []
tests = [test for test in TESTS if not names or test.__name__ in names]
threads = [threading.Thread(target=run, args=pair, name=pair[1].__name__) for pair in enumerate(tests)]
for thread in threads:
    thread.start()
for thread in threads:
    thread.join()
sys.exit(len(passed) < len(tests))
