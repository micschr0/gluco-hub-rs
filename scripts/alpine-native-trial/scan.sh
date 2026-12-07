#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "$RUNNER_TEMP/native-trial-scan.XXXXXX")
trap 'rm -r -- "$work"' EXIT
results="$RUNNER_TEMP/native-trial-evidence"
policy="$PWD/.grype.yaml"
cd "$work"

download() {
    curl --proto '=https' --tlsv1.2 -fsSL --retry 2 --max-time 120 "$1/$2" -o "$2"
}

# Verify the publisher's signed checksum file before extracting a tool.
install_tool() {
    local tool=$1 version=$2 asset checksums url
    asset="${tool}_${version}_linux_${ARCH}.tar.gz"
    checksums="${tool}_${version}_checksums.txt"
    url="https://github.com/anchore/$tool/releases/download/v$version"
    download "$url" "$checksums"
    local identity=(
        --certificate-identity "https://github.com/anchore/$tool/.github/workflows/release.yaml@refs/heads/main"
        --certificate-oidc-issuer https://token.actions.githubusercontent.com
    )
    if [[ $tool == grype ]]; then
        download "$url" "$checksums.pem"
        download "$url" "$checksums.sig"
        base64 --decode "$checksums.pem" > certificate.pem
        cosign verify-blob "${identity[@]}" --certificate certificate.pem --signature "$checksums.sig" "$checksums"
    else
        download "$url" "$checksums.sigstore.json"
        cosign verify-blob "${identity[@]}" --bundle "$checksums.sigstore.json" "$checksums"
    fi
    download "$url" "$asset"
    awk -v asset="$asset" '$2 == asset { print; count++ } END { exit count != 1 }' \
        "$checksums" > selected-checksum.txt
    sha256sum --strict --check selected-checksum.txt
    cat selected-checksum.txt >> "$results/scanner-assets.sha256"
    tar -xzf "$asset" "$tool"
}

# Match the release workflow's Grype version and policy.
install_tool grype 0.110.0
install_tool syft 1.57.2
export GRYPE_CHECK_FOR_APP_UPDATE=false SYFT_CHECK_FOR_APP_UPDATE=false
export GRYPE_DB_CACHE_DIR="$work/db" GRYPE_DB_AUTO_UPDATE=false
./grype version | tee "$results/grype-version.txt"
./syft version | tee "$results/syft-version.txt"

# Both native lanes and both images use these exact DB bytes. Do not ignore
# Grype's freshness check: if this trial is delayed, re-pin before approval.
db='vulnerability-db_v6.1.10_2026-12-06T00:22:39Z_1796538004.tar.zst'
printf '%s  %s\n' '0a1374c49ff7d19ba620501b73b6316fcac293a89651ed2dd2bd01dcf15c7e3c' "$db" \
    > "$results/grype-db.sha256"
download https://grype.anchore.io/databases/v6 "$db"
sha256sum --strict --check "$results/grype-db.sha256"
./grype db import "$db"
./grype db status -o json | tee "$results/grype-db.json"

failed=0
for variant in debian alpine; do
    archive="$RUNNER_TEMP/native-trial-$variant.tar"
    report="$results/$variant"
    if [[ ! -s $archive ]]; then
        printf '%s: image unavailable; scan not run\n' "$variant" | tee -a "$GITHUB_STEP_SUMMARY"
        failed=1
        continue
    fi
    if ! ./syft "docker-archive:$archive" -o "syft-json=$report/sbom.json" ||
        ! jq -e --arg distro "$variant" '.distro.id == $distro
              and any(.artifacts[]; .name == "aws-lc-sys" and .version == "0.47.0")
              and any(.artifacts[]; .name == "reqwest" and .version == "0.13.5")
              and any(.artifacts[]; .name == "rumqttc" and .version == "0.25.1")' "$report/sbom.json" >/dev/null; then
        printf '%s: SBOM generation or locked TLS inventory check failed\n' "$variant" | tee -a "$GITHUB_STEP_SUMMARY"
        failed=1
    fi
    # Scan the exact Docker archive, as release scans the image directly.
    code=0
    SECONDS=0
    ./grype "docker-archive:$archive" --config "$policy" --fail-on critical -o json \
        > "$report/grype.json" || code=$?
    printf '%s: Grype critical gate exit=%d scan_seconds=%d\n' "$variant" "$code" "$SECONDS" \
        | tee -a "$GITHUB_STEP_SUMMARY"
    if ((code != 0)); then failed=1; fi
done
exit "$failed"
