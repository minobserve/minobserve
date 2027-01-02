"""Checks that no confirmed record is lost when servers keep their log on S3, and each one starts
with an empty disk while others are killed, or frozen and continue later. S3 goes away too.

SERVER_BIN is a build with the feature s3, and MINIO_BIN is MinIO. Takes about a minute.
Arguments: how many seconds, and a seed."""

import base64
import json
import os
import random
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

seconds = int(sys.argv[1]) if len(sys.argv) > 1 else 45
seed = int(sys.argv[2]) if len(sys.argv) > 2 else random.randrange(1000)
choose = random.Random(seed)
work = tempfile.mkdtemp(prefix="minobserve-")
print(f"Seed {seed}, logs in {work}", flush=True)
# so that several can run at once
S3 = PORT = 20000 + seed % 200 * 200
env = {name: value for name, value in os.environ.items() if not name.startswith("AWS_")}
env |= {
    "no_proxy": "127.0.0.1", "NO_PROXY": "127.0.0.1",
    "MINIO_ROOT_USER": "root", "MINIO_ROOT_PASSWORD": "password1",
    "AWS_ACCESS_KEY_ID": "root", "AWS_SECRET_ACCESS_KEY": "password1", "AWS_REGION": "us-east-1",
    "AWS_ENDPOINT_URL": f"http://127.0.0.1:{S3}", "AWS_ALLOW_HTTP": "true",
    "MINOBSERVE_S3_URI": "s3://edge/fleet", "MINOBSERVE_S3_LOG": "1",
    "MINOBSERVE_USER": "u", "MINOBSERVE_PASSWORD": "p", "MINOBSERVE_ADDR": "127.0.0.1",
    "MINOBSERVE_MEMORY_MB": "1", "MINOBSERVE_FLUSH_SECONDS": "3", "MINOBSERVE_SYNC_DELAY_MS": "100",
}
HEADERS = {
    "Authorization": "Basic " + base64.b64encode(b"u:p").decode(),
    "Content-Type": "application/json",
}
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
processes = []


def start(command, name, more=None):
    log = open(f"{work}/{name}.log", "w")
    process = subprocess.Popen(command, env=env | (more or {}), stdout=log, stderr=log)
    processes.append(process)
    return process


def call(port, path, body, timeout):
    url = f"http://127.0.0.1:{port}/{path}"
    data = None if body is None else json.dumps(body).encode()
    with urllib.request.urlopen(urllib.request.Request(url, data, HEADERS), timeout=timeout) as reply:
        return json.load(reply)


def wait_for(what, check):
    end = time.time() + 60
    while time.time() < end:
        try:
            if result := check():
                return result
        except OSError:
            pass
        time.sleep(0.1)
    raise SystemExit(f"waited too long for {what}")


class Server:
    count = 0

    def __init__(self):
        Server.count += 1
        self.port = PORT + Server.count
        disk = f"{work}/disk{Server.count}"
        more = {"MINOBSERVE_PORT": str(self.port), "MINOBSERVE_DATA_DIR": disk}
        begun = time.time()
        self.process = start([os.environ["SERVER_BIN"]], f"server{Server.count}", more)
        wait_for("a server", lambda: call(self.port, "healthz", None, 2))
        self.start_time = time.time() - begun


confirmed, refused, times = [], 0, []
# writers choose any server that has been started, as clients with an old address would
servers, is_over = [], False


def write(writer):
    global refused
    choice, batch = random.Random(seed * 100 + writer), 0
    while not is_over:
        name = f"{writer}-{batch}"
        records = [{"n": f"{name}-{i}", "message": f"request {choice.getrandbits(300):x}"} for i in range(50)]
        while not is_over:
            server = servers[-1] if choice.random() < 0.8 else choice.choice(servers[-3:])
            begun = time.time()
            try:
                call(server.port, "api/o/s/_json", records, 30 if server is servers[-1] else 5)
                times.append(time.time() - begun)
                confirmed.append(name)
                break
            except OSError:
                refused += 1
                time.sleep(0.2)
        batch += 1


def check(server):
    """Reads everything that the server finds, and returns what is missing."""
    known = list(confirmed)
    found, total, end = set(), 0, int(time.time() * 1e6) + 1
    for begin in range(end - 180_000_000, end, 5_000_000):
        body = {"stream": "s", "start": begin, "end": begin + 5_000_000, "size": 100000}
        hits = call(server.port, "api/o/_query", body, 60)["hits"]
        total += len(hits)
        found.update(hit["n"] for hit in hits)
    lost = [f"{name}-{i}" for name in known for i in range(50) if f"{name}-{i}" not in found]
    print(f"  server {Server.count} started in {server.start_time:.1f} s: {len(known) * 50} records "
          f"confirmed, {len(lost)} lost, {total - len(found)} more than once", flush=True)
    if lost:
        raise SystemExit(f"LOST {lost[:5]}")


status = 1
try:
    minio = start([os.environ["MINIO_BIN"], "server", "--address", f"127.0.0.1:{S3}", f"{work}/s3"], "minio")
    wait_for("MinIO", lambda: urllib.request.urlopen(f"http://127.0.0.1:{S3}/minio/health/live", timeout=2))
    # MinIO is alive a moment before it takes requests, and replies with 503 until then
    create = ["curl", "-sf", "--aws-sigv4", "aws:amz:us-east-1:s3", "--user", "root:password1",
              "-X", "PUT", f"http://127.0.0.1:{S3}/edge"]
    wait_for("the bucket", lambda: subprocess.run(create, env=env).returncode == 0)
    servers.append(Server())
    writers = [threading.Thread(target=write, args=(i,), daemon=True) for i in range(4)]
    for writer in writers:
        writer.start()
    events, end = {}, time.time() + seconds
    while time.time() < end:
        time.sleep(choose.uniform(0.5, 4))
        old = servers[-1].process
        event = choose.choice(["overlap", "kill", "freeze", "S3 away"])
        events[event] = events.get(event, 0) + 1
        if event == "S3 away":
            minio.send_signal(signal.SIGSTOP)
            time.sleep(choose.uniform(1, 6))
            minio.send_signal(signal.SIGCONT)
            continue
        if event == "kill":
            old.kill()
        if event == "freeze":
            old.send_signal(signal.SIGSTOP)
            # goes on while the next server runs
            threading.Timer(choose.uniform(0.1, 6), old.send_signal, [signal.SIGCONT]).start()
        servers.append(Server())
        check(servers[-1])
    is_over = True
    for writer in writers:
        writer.join()
    # the frozen ones have to notice that they are not needed any more
    for server in servers[:-1]:
        server.process.wait(timeout=40)
    servers.append(Server())
    check(servers[-1])
    times.sort()
    print(", ".join(f"{count}x {event}" for event, count in sorted(events.items())))
    print(f"{refused} requests refused, a reply took {times[len(times) // 2]:.2f} s (median), "
          f"{times[len(times) * 99 // 100]:.2f} s (99 %)")
    print("OK")
    status = 0
finally:
    for process in processes:
        if process.poll() is None:
            process.kill()
sys.exit(status)
