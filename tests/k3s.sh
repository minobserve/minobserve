#!/usr/bin/env bash
# Runs deploy/k8s.yaml on k3s. Pods write logs while the kubelet rotates them, and while agent and
# server get killed and run out of disk. Then each line has to be at the server.
# Usage: tests/k3s.sh [tag]   (needs docker, python3, and the images of build.sh)
set -euo pipefail
cd "$(dirname "$0")/.."

NODE=minobserve-k3s
PODS=5
LINES=700
base=$(sed -n 's/^FROM //p' agent/Dockerfile)
BASE=${base%@*}
docker image inspect "$base" >/dev/null 2>&1 || docker pull -q "$base"
docker tag "$base" "$BASE"
tag=${1:-latest}

trap 'docker rm -fv "$NODE" >/dev/null 2>&1 || true' EXIT
node() { docker exec "$NODE" "$@"; }
load() { docker save "$@" | docker exec -i "$NODE" ctr images import - >/dev/null; }
fill_disk() { node sh -c "dd if=/dev/zero of=$1/filler bs=1M; dd if=/dev/zero of=$1/filler2 bs=512" >/dev/null 2>&1 || true; }
free_disk() { node rm -f "$1/filler" "$1/filler2"; }
kill_all() {
    echo "kill -9 $1"
    node sh -c "kill -9 \$(pidof $1)"
}

# The full disks are these two tmpfs mounts.
docker run -d --name "$NODE" --privileged --tmpfs /run --tmpfs /var/run ${K3S_DOCKER_ARGS:-} \
    --tmpfs /server:size=300m,uid=10001,gid=10001 --tmpfs /var/lib/minobserve-agent:size=50m \
    rancher/k3s:v1.33.6-k3s1 server --disable-helm-controller \
    --disable coredns,traefik,servicelb,metrics-server,local-storage \
    --kubelet-arg=container-log-max-size=20Ki --kubelet-arg=container-log-max-files=20 \
    '--kubelet-arg=eviction-hard=nodefs.available<1%,imagefs.available<1%' >/dev/null
timeout 90 bash -c "until docker exec $NODE kubectl get nodes 2>/dev/null | grep -qw Ready; do sleep 1; done"
docker image inspect rancher/mirrored-pause:3.6 >/dev/null 2>&1 || docker pull -q rancher/mirrored-pause:3.6
load rancher/mirrored-pause:3.6 "minobserve-agent:$tag" "minobserve-server:$tag" "$BASE"

# without the parts of k3s that need other images: a fixed volume, and an address in place of DNS
sed -e "s/persistentVolumeClaim: { claimName: data }/hostPath: { path: \/server }/" \
    -e "s/image: \(minobserve-.*\)/image: docker.io\/library\/\1:$tag/" \
    -e "s/^  ports: \[{ port: 5080 }\]/  clusterIP: 10.43.0.80\n  ports: [{ port: 5080 }]/" \
    -e "s/change-me/secret-of-the-test/" \
    -e "s/minobserve-server:5080/10.43.0.80:5080/" deploy/k8s.yaml |
    docker exec -i "$NODE" kubectl apply -f - >/dev/null
node kubectl -n minobserve rollout status statefulset/minobserve-server --timeout=90s
node kubectl create deployment writer --replicas=$PODS --image="$BASE" -- \
    sh -c "i=0; while [ \$i -lt $LINES ]; do i=\$((i+1)); echo \"number \$i of the lines of a pod\"; sleep 0.1; done; sleep 9999" >/dev/null

# Prints how many pods have sent all lines, and how many lines arrived more than once.
arrived() {
    # from the node, since the network policy keeps others out
    python3 - "$NODE" "$LINES" <<'PY'
import base64, collections, json, subprocess, sys, time
node, lines = sys.argv[1], int(sys.argv[2])
now = int(time.time() * 1e6)
body = {"stream": "logs", "search": "container=alpine", "start": now - 3600 * 10**6, "end": now, "size": 100000}
login = base64.b64encode(b"admin:secret-of-the-test").decode()
reply = subprocess.check_output([
    "docker", "exec", node, "wget", "-qO-", "-T", "10", "--header", f"Authorization: Basic {login}",
    "--header", "Content-Type: application/json", "--post-data", json.dumps(body),
    "http://10.43.0.80:5080/api/default/_query",
])
seen = collections.defaultdict(collections.Counter)
for hit in json.loads(reply)["hits"]:
    seen[hit["pod"]][int(hit["message"].split()[1])] += 1
complete = sum(all(pod[n] for n in range(1, lines + 1)) for pod in seen.values())
print(complete, sum(sum(pod.values()) - len(pod) for pod in seen.values()))
PY
}

sleep 15
kill_all minobserve-server
kill_all minobserve-agent
sleep 10
echo "fill the disks of server and agent"
fill_disk /server
fill_disk /var/lib/minobserve-agent
sleep 10
kill_all minobserve-server
kill_all minobserve-agent
sleep 3
free_disk /server
free_disk /var/lib/minobserve-agent

for ((i = 0; i < 50; i++)); do
    sleep 3
    result=$(arrived 2>/dev/null) || continue
    [ "${result% *}" != "$PODS" ] || break
done
node kubectl get pods -A
node sh -c "ls /var/log/pods/default_writer*/alpine/"
# a pod that is no agent cannot even connect
if node kubectl exec deployment/writer -- wget -qO- -T 3 http://10.43.0.80:5080/healthz 2>/dev/null; then
    echo "the network policy does not work"; exit 1
fi
echo "${result% *} of $PODS pods have all $LINES lines at the server, ${result#* } lines arrived twice"
[ "${result% *}" = "$PODS" ] && echo OK || { echo FAILED; exit 1; }
