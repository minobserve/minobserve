"""Agents with client certificates send through nginx or HAProxy, with the files of deploy/gateway.
The certificate of an agent is renewed and broken meanwhile, and strangers try to get in.

Usage: gateway.py nginx|haproxy. BIN is a directory with both programs. Needs docker and openssl.
Takes about half a minute. Both can run at the same time."""

import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
kind = sys.argv[1]
IMAGE = {"nginx": "nginx:1.29-alpine", "haproxy": "haproxy:3.2-alpine"}[kind]
SERVER, GATEWAY = {"nginx": (5091, 5491), "haproxy": (5092, 5492)}[kind]
work = tempfile.mkdtemp(prefix=f"minobserve-{kind}-")
print(f"Logs in {work}", flush=True)
certs = f"{work}/certs"
os.mkdir(certs)
env = {name: value for name, value in os.environ.items() if "proxy" not in name.lower()}
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
processes = []


def openssl(*arguments):
    subprocess.run(["openssl", *arguments], check=True, cwd=certs, stderr=subprocess.DEVNULL)


def authority(name):
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "2",
            "-subj", f"/CN={name}", "-keyout", f"{name}.key", "-out", f"{name}.pem")


def certificate(file, subject, ca, names="DNS:localhost"):
    openssl("req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-subj", subject,
            "-keyout", f"{file}.key", "-out", f"{file}.csr")
    with open(f"{certs}/{file}.ext", "w") as out:
        out.write(f"subjectAltName={names}\n")
    openssl("x509", "-req", "-in", f"{file}.csr", "-CA", f"{ca}.pem", "-CAkey", f"{ca}.key", "-days", "2",
            "-extfile", f"{file}.ext", "-out", f"{file}.pem")


def documented():
    """The commands of server/README.md that revoke a certificate."""
    with open(f"{root}/server/README.md") as file:
        commands = file.read().split("### A lost device")[1].split("```sh\n")[1].split("```")[0]
    setup, commands = commands.split("revoke -revoke")
    revoke, renew = commands.splitlines()
    return setup, "revoke -revoke" + revoke, renew


def run(*commands):
    subprocess.run(["bash", "-e", "-c", "\n".join(commands)], check=True, cwd=certs, stderr=subprocess.DEVNULL)


def start(name, more):
    log = open(f"{work}/{name}.log", "w")
    process = subprocess.Popen([os.environ["BIN"] + f"/minobserve-{name.split('-')[0]}"], env=env | more,
                               stdout=log, stderr=log)
    processes.append(process)
    return process


def call(path, body=None, login="admin:secret", headers={}):
    headers = {"Content-Type": "application/json", **headers,
               "Authorization": "Basic " + base64.b64encode(login.encode()).decode()}
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{SERVER}/{path}", data, headers)
    try:
        with urllib.request.urlopen(request, timeout=10) as reply:
            return reply.status, reply.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def curl(*arguments):
    """The status of a request to the gateway, or 000 if there is no reply."""
    command = ["curl", "-s", "-o", "/dev/null", "-w", "%{http_code}", "--cacert", f"{certs}/server-ca.pem",
               "-H", "Content-Type: application/json", *arguments]
    return subprocess.run(command, env=env, capture_output=True, text=True).stdout


def wait_for(what, check, seconds=45):
    end = time.time() + seconds
    while time.time() < end:
        try:
            if result := check():
                return result
        except OSError:
            pass
        time.sleep(0.2)
    raise SystemExit(f"waited too long for {what}")


def found(stream="logs"):
    body = {"stream": stream, "start": 0, "end": int(time.time() * 1e6) + 1, "size": 100000}
    status, reply = call("api/default/_query", body)
    return json.loads(reply)["hits"] if status == 200 else []


def use(file, *parts):
    """Gives the agent this certificate, in the way of a program that writes two files."""
    for part in parts or ("pem", "key"):
        shutil.copy(f"{certs}/{file}.{part}", f"{work}/agent.{part}")


def log_has(text):
    with open(f"{work}/agent.log") as file:
        return text in file.read()


lines = 0


def write(count=50):
    global lines
    with open(f"{work}/app.log", "a") as file:
        for _ in range(count):
            file.write(f"line {lines}\n")
            lines += 1


def arrived(cluster):
    """All lines up to now, where the newest are from this cluster."""
    hits = {hit["message"]: hit["cluster"] for hit in found()}
    return len(hits) == lines and hits[f"line {lines - 1}"] == cluster


container = f"minobserve-{kind}-{os.getpid()}"
try:
    authority("server-ca")
    authority("clusters-ca")
    authority("strangers-ca")
    certificate("server", "/CN=localhost", "server-ca")
    certificate("berlin-3", "/O=edge/CN=berlin-3", "clusters-ca")
    certificate("paris", "/O=edge/CN=paris", "clusters-ca")
    certificate("tricky", "/CN=tricky/O=x,CN=berlin-3", "clusters-ca")
    certificate("no-name", "/O=edge", "clusters-ca")
    certificate("stranger", "/CN=berlin-3", "strangers-ca")
    with open(f"{certs}/server-with-key.pem", "w") as out:
        for part in ("pem", "key"):
            with open(f"{certs}/server.{part}") as file:
                out.write(file.read())
    setup, revoke, renew = documented()
    run(setup, renew)
    # the programs in the containers have other users
    for file in os.listdir(certs):
        os.chmod(f"{certs}/{file}", 0o644)
    os.chmod(work, 0o755)

    start("server", {"MINOBSERVE_USER": "admin", "MINOBSERVE_PASSWORD": "secret", "MINOBSERVE_PORT": str(SERVER),
                     "MINOBSERVE_DATA_DIR": f"{work}/data", "MINOBSERVE_GATEWAY_PASSWORD": "gateway-secret"})
    config = f"{root}/deploy/gateway/" + {"nginx": "nginx.conf.template", "haproxy": "haproxy.cfg"}[kind]
    with open(config) as file:
        text = file.read()
    # both run at the same time in the network of this machine
    port = {"nginx": ("listen 443", f"listen {GATEWAY}"), "haproxy": ("bind :443", f"bind :{GATEWAY}")}[kind]
    crl = {"nginx": ("# ssl_crl", "ssl_crl"), "haproxy": ("verify required", "verify required crl-file /certs/crl.pem")}[kind]
    assert port[0] in text and text.count(crl[0]) == 1 and "/certs/crl.pem" in text
    text = text.replace(*crl)
    os.mkdir(f"{work}/config")
    with open(f"{work}/config/{os.path.basename(config).replace('nginx.conf', 'default.conf')}", "w") as file:
        file.write(text.replace(*port))
    target = {"nginx": "/etc/nginx/templates", "haproxy": "/usr/local/etc/haproxy"}[kind]
    login = base64.b64encode(b"gateway:gateway-secret").decode()
    log = open(f"{work}/gateway.log", "w")
    processes.append(subprocess.Popen(
        ["docker", "run", "--rm", "--name", container, "--network", "host", "-e", f"GATEWAY_LOGIN={login}",
         "-e", f"SERVER=127.0.0.1:{SERVER}", "-v", f"{certs}:/certs:ro", "-v", f"{work}/config:{target}:ro", IMAGE],
        stdout=log, stderr=log))
    uri = f"https://localhost:{GATEWAY}/api/default/tries/_json"

    def with_cert(file, *more):
        return curl("--cert", f"{certs}/{file}.pem", "--key", f"{certs}/{file}.key", "-d", '[{"n":1}]', *more, uri)

    wait_for("the gateway", lambda: with_cert("paris") == "200", 90)

    # strangers, and clusters that want to be another one
    assert curl("-d", "[{}]", uri) in ("000", "400"), "without a certificate"
    assert with_cert("stranger") in ("000", "400"), "with a certificate of another authority"
    assert with_cert("no-name") == "401"
    assert with_cert("paris", "-H", "X-Mo-Cluster: berlin-3", "-H", "x-mo-cluster: rome") == "200"
    assert with_cert("paris", "-u", "admin:secret") == "200"
    status = with_cert("tricky")
    assert status in ("200", "401"), status
    clusters = [hit.get("cluster") for hit in found("tries")]
    assert set(clusters) <= {"paris", "tricky"} and clusters.count("paris") == 3, clusters
    query = f"https://localhost:{GATEWAY}/api/default/streams"
    pair = ("--cert", f"{certs}/paris.pem", "--key", f"{certs}/paris.key")
    assert curl(*pair, query) == "403"
    header = {"X-Mo-Cluster": "berlin-3"}
    assert call("api/default/tries/_json", [{}], "gateway:wrong", header)[0] == 401
    print("nobody passes for another cluster", flush=True)

    use("berlin-3")
    write()
    agent = start("agent", {
        "MINOBSERVE_URL": f"https://localhost:{GATEWAY}", "MINOBSERVE_CA_FILE": f"{certs}/server-ca.pem",
        "MINOBSERVE_CERT_FILE": f"{work}/agent.pem", "MINOBSERVE_KEY_FILE": f"{work}/agent.key",
        "MINOBSERVE_DATA_DIR": f"{work}/queue", "MINOBSERVE_LOGS": f"{work}/app.log", "MINOBSERVE_INTERVAL": "1",
        "MINOBSERVE_SCRAPE": f"http://127.0.0.1:{SERVER}/metrics", "MINOBSERVE_SCRAPE_INTERVAL": "2",
    })
    wait_for("the first lines", lambda: arrived("berlin-3"))

    # the new certificate is there before its key
    use("paris", "pem")
    write()
    wait_for("lines with the old certificate", lambda: arrived("berlin-3"))
    assert log_has("The certificates stay as they were")
    use("paris", "key")
    write()
    wait_for("lines with the new certificate", lambda: arrived("paris"))

    use("stranger")
    write()
    wait_for("a refusal", lambda: log_has("Records cannot be sent"))
    assert len({hit["message"] for hit in found()}) == lines - 50
    use("berlin-3")
    wait_for("lines after the refusal", lambda: arrived("berlin-3"))
    assert agent.poll() is None
    reply = json.loads(call("api/default/prometheus/api/v1/query?query=up")[1])
    names = {result["metric"]["cluster"] for result in reply["data"]["result"]}
    assert names and names <= {"berlin-3", "paris"}, names

    # a lost device
    functions = [line for line in setup.splitlines() if line.startswith("revoke()")]
    run(*functions, revoke, renew)
    os.chmod(f"{certs}/crl.pem", 0o644)
    signal = {"nginx": "HUP", "haproxy": "USR2"}[kind]
    subprocess.run(["docker", "kill", "-s", signal, container], check=True, stdout=subprocess.DEVNULL)
    wait_for("the revocation", lambda: with_cert("berlin-3") in ("000", "400"))
    assert with_cert("paris") == "200"
    print("a revoked certificate is refused", flush=True)
    total = len(found())
    print(f"{lines} lines written, 0 lost, {total - lines} more than once")
    print("OK")
finally:
    subprocess.run(["docker", "stop", "-t", "1", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for process in processes:
        process.terminate()
        process.wait(timeout=15)
