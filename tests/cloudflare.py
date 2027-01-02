"""Runs deploy/cloudflare locally with "wrangler dev", and MinIO in place of R2. An agent sends log
lines through the Worker while the container is killed, its settings change, and MinIO is away.

BIN is the directory in which build.sh has put both programs, the server with the feature s3. MINIO_BIN is MinIO. WRANGLER
is its command, by default "npx wrangler" in deploy/cloudflare. Needs docker. Takes about a minute."""

import base64
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
work = tempfile.mkdtemp(prefix="minobserve-")
print(f"Logs in {work}", flush=True)
PORT, S3 = 8791, 9301
HOST = subprocess.check_output(
    ["docker", "network", "inspect", "bridge", "-f", "{{(index .IPAM.Config 0).Gateway}}"], text=True
).strip()
env = {name: value for name, value in os.environ.items() if not name.startswith("AWS_")}
env |= {
    "no_proxy": f"127.0.0.1,localhost,{HOST}", "NO_PROXY": f"127.0.0.1,localhost,{HOST}",
    "WRANGLER_SEND_METRICS": "false",
    "MINIO_ROOT_USER": "root", "MINIO_ROOT_PASSWORD": "password1",
}
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
processes = []


def start(command, name, cwd=work, more=None):
    log = open(f"{work}/{name}.log", "w")
    # a group of its own, since wrangler starts further programs
    process = subprocess.Popen(command, env=env | (more or {}), cwd=cwd, stdout=log, stderr=log,
                               start_new_session=True)
    processes.append(process)
    return process


def call(path, login=None, body=None, timeout=90):
    headers = {"Content-Type": "application/json"}
    if login:
        headers["Authorization"] = "Basic " + base64.b64encode(login.encode()).decode()
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{PORT}/{path}", data, headers)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as reply:
            return reply.status, reply.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def wait_for(what, check, seconds=90):
    end = time.time() + seconds
    while time.time() < end:
        try:
            if result := check():
                return result
        except OSError:
            pass
        time.sleep(0.5)
    raise SystemExit(f"waited too long for {what}")


def containers():
    """The containers of the server, without the one for the network that belongs to each."""
    names = subprocess.check_output(["docker", "ps", "--format", "{{.Names}}"], text=True).split()
    return [name for name in names if "-minobserve-Server-" in name and not name.endswith("-proxy")]


def set_memory(memory):
    """In the settings of the Worker, since wrangler does not notice changes of secrets."""
    more = f'"INSTANCE": "lite", "MINOBSERVE_MEMORY_MB": "{memory}"'
    with open(f"{app}/wrangler.jsonc", "w") as file:
        file.write(config.replace('"INSTANCE": "lite"', more))


def set_secrets():
    secrets = {
        "MINOBSERVE_USER": "admin", "MINOBSERVE_PASSWORD": "secret",
        "MINOBSERVE_FLUSH_SECONDS": "5", "MINOBSERVE_SYNC_DELAY_MS": "200",
        "AWS_ACCESS_KEY_ID": "root", "AWS_SECRET_ACCESS_KEY": "password1", "AWS_REGION": "us-east-1",
        "AWS_ENDPOINT_URL": f"http://{HOST}:{S3}", "AWS_ALLOW_HTTP": "true",
    }
    with open(f"{app}/.dev.vars", "w") as file:
        file.write("".join(f'{name}="{value}"\n' for name, value in secrets.items()))
        file.write('MINOBSERVE_CLUSTERS="# all of them\nberlin-3:berlin-secret\nparis:paris-secret"\n')


written, is_over = 0, False


def write_lines():
    global written
    with open(f"{work}/app.log", "w") as file:
        while not is_over:
            for _ in range(20):
                file.write(f"line {written} of the test\n")
                written += 1
            file.flush()
            time.sleep(0.1)


def found():
    seen, total, end = set(), 0, int(time.time() * 1e6) + 1
    for begin in range(end - 240_000_000, end, 10_000_000):
        body = {"stream": "logs", "start": begin, "end": begin + 10_000_000, "size": 100000}
        status, reply = call("api/default/_query", "admin:secret", body)
        if status != 200:
            return set(), 0
        hits = json.loads(reply)["hits"]
        assert all(hit["cluster"] == "berlin-3" for hit in hits)
        total += len(hits)
        seen.update(int(hit["message"].split()[1]) for hit in hits)
    return seen, total


def query(call, seconds=90):
    """The reply to a query. Only a 503 may come before it, if the Worker lost its connection to the
    container, as after a kill. Any other failure is one of the server."""
    end = time.time() + seconds
    while True:
        status, reply = call("api/default/prometheus/api/v1/query?query=up", "admin:secret")
        if status == 200:
            return json.loads(reply)
        assert status == 503 and time.time() < end, (status, reply)
        print("the query has to wait:", reply.decode(), flush=True)
        time.sleep(0.5)


def test_query():
    def ask(*replies, seconds=90):
        rest = iter(replies)

        def call(*_):
            if isinstance(reply := next(rest), Exception):
                raise reply
            return reply

        try:
            return query(call, seconds)
        except (AssertionError, ValueError, OSError) as error:
            return type(error)

    good, away = (200, b'{"data": 1}'), (503, b"a test of the test")
    assert ask(away, good) == {"data": 1}
    assert ask((200, b""), good) is json.JSONDecodeError
    assert ask((400, b"{}"), good) is AssertionError
    assert ask(ConnectionResetError(), good) is ConnectionResetError
    assert ask(away, good, seconds=0) is AssertionError


test_query()
status = 1
try:
    if containers():
        raise SystemExit("A container of another run is there")
    app = f"{work}/app"
    shutil.copytree(f"{root}/deploy/cloudflare", app, ignore=shutil.ignore_patterns("node_modules", ".*"))
    if os.path.exists(f"{root}/deploy/cloudflare/node_modules"):
        os.symlink(f"{root}/deploy/cloudflare/node_modules", f"{app}/node_modules")
    os.makedirs(f"{work}/image/data")
    shutil.copy(os.environ["BIN"] + "/minobserve-server", f"{work}/image")
    shutil.copytree(os.environ["BIN"] + "/licenses-server", f"{work}/image/licenses-server")
    with open(f"{app}/wrangler.jsonc") as file:
        config = file.read()
    config = config.replace("../../target/x86_64-unknown-linux-musl/release", "../image")
    config = config.replace("../../server/Dockerfile", os.path.relpath(f"{root}/server/Dockerfile", app))
    set_memory(1)
    set_secrets()

    minio = start([os.environ["MINIO_BIN"], "server", "--address", f"0.0.0.0:{S3}", f"{work}/s3"], "minio")
    wait_for("MinIO", lambda: urllib.request.urlopen(f"http://127.0.0.1:{S3}/minio/health/live", timeout=2))
    # MinIO is alive a moment before it takes requests, and replies with 503 until then
    create = ["curl", "-sf", "--aws-sigv4", "aws:amz:us-east-1:s3", "--user", "root:password1",
              "-X", "PUT", f"http://127.0.0.1:{S3}/minobserve"]
    wait_for("the bucket", lambda: subprocess.run(create, env=env).returncode == 0)
    wrangler = os.environ.get("WRANGLER", "npx wrangler").split()
    start([*wrangler, "dev", "--port", str(PORT)], "wrangler", app)
    wait_for("wrangler", lambda: call("nothing")[0] == 404)
    assert call("api/organizations")[0] == 401
    assert not containers(), "a request without a login has started the container"

    writer = threading.Thread(target=write_lines)
    writer.start()
    start([os.environ["BIN"] + "/minobserve-agent"], "agent", more={
        "MINOBSERVE_URL": f"http://127.0.0.1:{PORT}", "MINOBSERVE_USER": "berlin-3",
        "MINOBSERVE_PASSWORD": "berlin-secret", "MINOBSERVE_DATA_DIR": f"{work}/queue",
        "MINOBSERVE_LOGS": f"{work}/app.log", "MINOBSERVE_INTERVAL": "1",
        "MINOBSERVE_SCRAPE": f"http://127.0.0.1:{S3}/minio/v2/metrics/cluster", "MINOBSERVE_SCRAPE_INTERVAL": "2",
    })
    wait_for("the container", containers)
    time.sleep(6)
    assert call("api/organizations", "berlin-3:berlin-secret")[0] == 403
    assert call("api/organizations", "admin:secret")[0] == 200
    assert b"minobserve" in call("web/")[1]
    for probe in ("healthz", "writez"):
        assert call(probe)[0] == 200, probe

    for round in range(3):
        old = containers()
        subprocess.run(["docker", "kill", *old], check=True, stdout=subprocess.DEVNULL)
        begun = time.time()
        wait_for("another container", lambda: call("api/organizations", "admin:secret")[0] == 200)
        print(f"after a kill, a reply took {time.time() - begun:.1f} s", flush=True)
        time.sleep(4)

    def memory():
        names = containers()
        if len(names) != 1:
            return None
        settings = subprocess.run(["docker", "inspect", "-f", "{{.Config.Env}}", names[0]],
                                  capture_output=True, text=True).stdout
        found = re.search(r"MINOBSERVE_MEMORY_MB=(\d+)", settings)
        return found and found[1]

    assert memory() == "1", memory()
    set_memory(2)
    wait_for("the new settings", lambda: call("api/organizations", "admin:secret") and memory() == "2")
    print("the container has the new settings", flush=True)

    minio.send_signal(signal.SIGSTOP)
    time.sleep(8)
    minio.send_signal(signal.SIGCONT)
    time.sleep(3)
    is_over = True
    writer.join()
    wait_for("all lines", lambda: len(found()[0]) >= written or None, 60)
    subprocess.run(["docker", "kill", *containers()], check=True, stdout=subprocess.DEVNULL)
    seen, total = wait_for("all lines after a kill", lambda: (r := found())[0] and r)
    print(f"{written} lines written, {len(set(range(written)) - seen)} lost, {total - len(seen)} more than once")
    reply = query(call)
    assert reply["data"]["result"][0]["metric"]["cluster"] == "berlin-3", reply
    if seen == set(range(written)):
        print("OK")
        status = 0
finally:
    is_over = True
    # the directory is gone after a run in CI
    for name in ["wrangler", "agent"] if status else []:
        if os.path.exists(f"{work}/{name}.log"):
            with open(f"{work}/{name}.log", errors="replace") as file:
                print(f"--- the end of {name}.log", *file.read().splitlines()[-60:], sep="\n", flush=True)
    for process in reversed(processes):
        try:
            os.killpg(process.pid, signal.SIGTERM)
            process.wait(timeout=15)
        except (ProcessLookupError, subprocess.TimeoutExpired):
            pass
    names = subprocess.check_output(["docker", "ps", "-a", "--format", "{{.Names}}"], text=True).split()
    if left := [name for name in names if "-minobserve-Server-" in name]:
        subprocess.run(["docker", "rm", "-f", *left], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
sys.exit(status)
