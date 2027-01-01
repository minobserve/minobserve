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

    def wait_for_flush(self):
        end = time.time() + 60
        while self.log_size() > 4096:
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


def text(server):
    """Each word is in the same record."""
    words = list(map("".join, itertools.product(LETTERS, repeat=4)))
    fields = {"message": "Hi", "log": "Ho"}
    record = {name: " ".join(word + end for word in words) for name, end in fields.items()}
    check_logs(server, [record], "zzzzho", 1)


TESTS = [empty, days, words, text]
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
