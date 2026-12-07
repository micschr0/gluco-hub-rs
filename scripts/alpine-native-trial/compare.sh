#!/usr/bin/env bash
set -euo pipefail

variant=$1
case "$variant" in
    debian) dockerfile=Dockerfile ;;
    alpine) dockerfile=scripts/alpine-native-trial/Dockerfile ;;
    *) exit 2 ;;
esac
image=gluco-hub-trial:$variant
results="$RUNNER_TEMP/native-trial-evidence/$variant"
work=$(mktemp -d "$RUNNER_TEMP/native-trial.XXXXXX")
network=native-trial
containers=()
fixture_pid=
cleanup() {
    if [[ -n $fixture_pid ]]; then
        kill "$fixture_pid" 2>/dev/null || true
        wait "$fixture_pid" 2>/dev/null || true
    fi
    if ((${#containers[@]})); then
        docker rm -f "${containers[@]}" >/dev/null 2>&1 || true
    fi
    docker network rm "$network" >/dev/null 2>&1 || true
    rm -r -- "$work"
}
trap cleanup EXIT
mkdir -p "$results"

mqtt_evidence() {
    # The disclaimer is plain text. Match structured events from the MQTT
    # poll loop; a generic TLS failure is not proof of an unknown issuer.
    jq -Rse --arg ca "$1" '
        [split("\n")[] | fromjson? | objects | select(.target == "gluco_hub::sinks::mqtt::sink")] as $events
        | any($events[]; .level == "INFO" and .fields.message == "mqtt connected") as $connected
        | if $ca == "right" then $connected
          else ($connected | not) and any($events[];
              .level == "WARN" and .fields.message == "mqtt connection error; will retry"
              and .fields.error_code == "MQTT002"
              and (.fields.error | strings | endswith("invalid peer certificate: UnknownIssuer")))
          end
    ' "$2" >/dev/null
}

build=(docker buildx build --builder default --load --progress=plain
       --platform "linux/$ARCH" --file "$dockerfile"
       --build-arg "GLUCO_HUB_GIT_SHA=$SOURCE_SHA")
SECONDS=0
"${build[@]}" --target build --tag "${image}-build" .
compile_seconds=$SECONDS
builder=$(docker create "${image}-build")
containers+=("$builder")
docker cp "$builder:/src/target/release/gluco-hub" "$work/original"
docker run --rm --pull=never --network none --cap-drop ALL --security-opt no-new-privileges \
    --entrypoint rustc "${image}-build" -vV | tee "$results/rustc.txt"
grep -qx 'release: 1.100.1' "$results/rustc.txt"
case "$ARCH" in
    amd64) host=x86_64; machine='Advanced Micro Devices X86-64' ;;
    arm64) host=aarch64; machine=AArch64 ;;
esac
case "$variant" in
    debian) libc=gnu ;;
    alpine) libc=musl ;;
esac
grep -qx "host: $host-unknown-linux-$libc" "$results/rustc.txt"

SECONDS=0
"${build[@]}" --tag "$image" .
pack_seconds=$SECONDS
test "$(docker image inspect -f '{{.Os}}/{{.Architecture}}' "$image")" = "linux/$ARCH"
runtime=$(docker create "$image")
containers+=("$runtime")
binary=/usr/local/bin/gluco-hub
docker cp "$runtime:$binary" "$work/packed"
docker cp "$runtime:/etc/ssl/certs/ca-certificates.crt" "$work/system-ca.pem"
grep -q '^-----BEGIN CERTIFICATE-----$' "$work/system-ca.pem"
(cd "$work" && sha256sum original packed system-ca.pem) | tee "$results/sha256.txt"
cmp "$work/original" "$work/packed"
LC_ALL=C readelf -hW -lW -dW -SW "$work/packed" > "$results/elf.txt"
grep -Eq "Machine:[[:space:]]+$machine$" "$results/elf.txt"
grep -Eq '[[:space:]]\.dep-v0[[:space:]]' "$results/elf.txt"
if grep -Eq 'NEEDED.*lib(ssl|crypto)\.so' "$results/elf.txt"; then
    echo 'Unexpected OpenSSL dependency' >&2
    exit 1
fi
loader=$(sed -n 's/.*Requesting program interpreter: \([^]]*\)].*/\1/p' "$results/elf.txt")
case "$variant:$loader" in
    debian:/lib64/ld-linux-x86-64.so.2|debian:/lib/ld-linux-aarch64.so.1|alpine:/lib/ld-musl-*.so.1)
        docker run --rm --pull=never --network none --cap-drop ALL --security-opt no-new-privileges \
            --entrypoint "$loader" "$image" --list "$binary" | tee "$results/loader.txt"
        ;;
    alpine:)
        if grep -q '(NEEDED)' "$results/elf.txt"; then
            echo 'ELF has NEEDED libraries but no interpreter' >&2
            exit 1
        fi
        printf 'Static ELF: no interpreter or NEEDED libraries\n' > "$results/loader.txt"
        ;;
    *) printf 'Unexpected interpreter: %s\n' "$loader" >&2; exit 1 ;;
esac

docker save --output "$RUNNER_TEMP/native-trial-$variant.tar" "$image"
archive_bytes=$(gzip -n -6 -c "$RUNNER_TEMP/native-trial-$variant.tar" | wc -c)
{
    printf 'image=%s\n' "$(docker image inspect -f '{{.Id}}' "$image")"
    printf 'compile_seconds=%d package_seconds=%d docker_save_gzip_bytes=%d\n' \
        "$compile_seconds" "$pack_seconds" "$archive_bytes"
} | tee "$results/metrics.txt"

SECONDS=0
docker network create --internal "$network" >/dev/null
test "$(docker network inspect -f '{{.Internal}}' "$network")" = true
gateway=$(docker network inspect -f '{{(index .IPAM.Config 0).Gateway}}' "$network")
fixture="$work/broker"
mkdir -m 755 "$fixture"

# Both clients get the same endpoints; only the installed test trust root changes.
for root in right wrong; do
    openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=Trial $root CA" \
        -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' \
        -keyout "$work/$root.key" -out "$work/$root.pem" 2>> "$work/openssl.log"
    cat "$work/system-ca.pem" "$work/$root.pem" > "$work/$root-bundle.pem"
done
openssl req -new -newkey rsa:2048 -nodes -subj /CN=trial-mqtt \
    -keyout "$fixture/server.key" -out "$work/server.csr" 2>> "$work/openssl.log"
cat > "$work/server.ext" <<EOF
basicConstraints=critical,CA:FALSE
extendedKeyUsage=serverAuth
subjectAltName=DNS:trial-mqtt,IP:$gateway
EOF
openssl x509 -req -in "$work/server.csr" -CA "$work/right.pem" -CAkey "$work/right.key" \
    -CAcreateserial -days 2 -extfile "$work/server.ext" -out "$fixture/server.pem"
chmod 644 "$fixture/server.key" "$work/"*-bundle.pem
cat > "$fixture/mosquitto.conf" <<'EOF'
listener 8883
allow_anonymous true
persistence false
log_dest stdout
certfile /fixtures/server.pem
keyfile /fixtures/server.key
EOF
# Use the fixture already pulled by the lane, with a private TLS listener.
containers+=(trial-mqtt)
docker run -d --pull=never --name trial-mqtt --network "$network" --user 1883:1883 \
    --cap-drop ALL --security-opt no-new-privileges \
    --mount "type=bind,src=$fixture,dst=/fixtures,readonly" \
    --entrypoint /usr/sbin/mosquitto "$MQTT_FIXTURE" -c /fixtures/mosquitto.conf

python3 scripts/alpine-native-trial/https-fixture.py "$gateway" "$fixture" > "$results/https-server.txt" 2>&1 &
fixture_pid=$!
for _ in {1..30}; do
    if grep -q '^port=' "$results/https-server.txt"; then break; fi
    sleep 1
done
port=$(sed -n 's/^port=//p' "$results/https-server.txt")
test -n "$port"
url="https://$gateway:$port"

for root in right wrong; do
    options=(--pull=never --network "$network" --cap-drop ALL --security-opt no-new-privileges
             --mount "type=bind,src=$work/$root-bundle.pem,dst=/etc/ssl/certs/ca-certificates.crt,readonly")
    # ns-dryrun reports a coarse transport status. The server also records the
    # client's Unknown CA alert to distinguish rejection from network failure.
    before=$(grep -c '^client rejected CA$' "$results/https-server.txt" || true)
    exit_code=0
    containers+=("trial-https-$root")
    timeout 40 docker run --name "trial-https-$root" "${options[@]}" -e RUST_LOG=error \
        -e "GLUCO_HUB__SINK__NIGHTSCOUT__BASE_URL=$url" \
        -e GLUCO_HUB__SINK__NIGHTSCOUT__API_SECRET=fixture-only "$image" ns-dryrun \
        > "$results/https-$root.jsonl" 2> "$results/https-$root.stderr" || exit_code=$?
    if [[ $root == right ]]; then
        test "$exit_code" = 0
        jq -e --arg url "$url" '.base_url == $url and .last_entry_date_ms == 1700000000123' \
            "$results/https-right.jsonl" >/dev/null
    else
        test "$exit_code" = 3
        for _ in {1..5}; do
            rejected=$(grep -c '^client rejected CA$' "$results/https-server.txt" || true)
            if ((rejected > before)); then break; fi
            sleep 1
        done
        ((rejected > before))
    fi

    name="trial-hub-$root"
    containers+=("$name")
    docker run -d --name "$name" "${options[@]}" -e RUST_LOG=info \
        -e GLUCO_HUB__HTTP__BIND=0.0.0.0:8080 -e GLUCO_HUB__STATE__DIR=/app/state \
        -e GLUCO_HUB__SINK__MQTT__BROKER_HOST=trial-mqtt \
        -e GLUCO_HUB__SINK__MQTT__BROKER_PORT=8883 -e GLUCO_HUB__SINK__MQTT__TLS=true \
        -e GLUCO_HUB__SINK__MQTT__CLIENT_ID=native-trial \
        -e GLUCO_HUB__SINK__MQTT__TOPIC_PREFIX=native-trial "$image"
    ip=$(docker inspect -f '{{(index .NetworkSettings.Networks "native-trial").IPAddress}}' "$name")
    test -n "$ip"
    health="$results/health-$root.json"
    service_log="$results/service-$root.log"
    for _ in {1..30}; do
        docker logs "$name" > "$service_log" 2>&1
        if curl -fsS --noproxy '*' --max-time 2 "http://$ip:8080/healthz" > "$health" &&
            mqtt_evidence "$root" "$service_log"; then
            break
        fi
        sleep 1
    done
    jq -e '.status == "ok" and (.version | length > 0)' "$health" >/dev/null
    docker top "$name" -eo uid,pid,comm | tee "$results/process-$root.txt"
    awk 'NR > 1 && $1 == 65532 && $3 == "gluco-hub" { found=1 } END { exit !found }' \
        "$results/process-$root.txt"
    docker diff "$name" | tee "$results/filesystem-$root.txt"
    grep -qx 'A /app/state/dlq' "$results/filesystem-$root.txt"
    docker kill --signal TERM "$name" >/dev/null
    test "$(timeout 15 docker wait "$name")" = 0
    docker logs "$name" > "$service_log" 2>&1
    if ! mqtt_evidence "$root" "$service_log"; then
        printf 'Missing or contradictory MQTT evidence for %s CA in %s\n' "$root" "$service_log" >&2
        exit 1
    fi
done
docker logs trial-mqtt > "$results/broker.log" 2>&1
{
    printf '%s %s source %s: native smoke PASS\n' "$variant" "$ARCH" "$SOURCE_SHA"
    printf 'Health, nonroot DLQ write, DNS, HTTPS and MQTT trusted/rejected CA, SIGTERM exit 0; smoke_seconds=%d\n' "$SECONDS"
    cat "$results/metrics.txt"
} | tee "$results/smoke.txt" >> "$GITHUB_STEP_SUMMARY"
