#!/usr/bin/env bash

set -Eeuo pipefail

if (( $# < 1 || $# > 2 )); then
  echo "usage: $0 OCI_ARCHIVE [RELEASE_TAG]" >&2
  exit 2
fi

release_tag="${2:-}"
source_directory=.
archive="docker-archive:$1"
if [[ -n "${release_tag}" ]]; then
  source_directory="$(dirname -- "$1")"
  expected_image="ghcr.io/${GITHUB_REPOSITORY:-joshcazalas/auxide}:${release_tag}"
  # Select the embedded tag explicitly. Skopeo rejects a mismatched archive.
  archive+=":${expected_image}"
fi

test_directory="$(mktemp -d)"
test_name="auxide-ci-${test_directory##*.}"
test_image="auxide-ci:$(basename "${test_directory}")"
compose=(docker compose -p "${test_name,,}" -f "${test_directory}/compose.yaml" -f "${test_directory}/offline.yaml")
cleanup() {
  if [[ -f "${test_directory}/offline.yaml" ]]; then
    "${compose[@]}" down --timeout 5 --remove-orphans >/dev/null 2>&1 || true
  fi
  docker rm --force "${test_name}" >/dev/null 2>&1 || true
  docker image rm "${test_image}" >/dev/null 2>&1 || true
  rm -rf "${test_directory}"
}
trap cleanup EXIT

# Import under a disposable tag without replacing an existing Auxide tag.
cat > "${test_directory}/policy.json" <<'JSON'
{"default":[{"type":"reject"}],"transports":{"docker-archive":{"":[{"type":"insecureAcceptAnything"}]}}}
JSON
skopeo --policy "${test_directory}/policy.json" copy "${archive}" "docker-daemon:${test_image}"
configuration="$(docker image inspect "${test_image}")"
jq -e '.[0].Config | .User == "65532:65532" and .Cmd == ["--config", "/run/auxide/config.toml", "run"]' <<< "${configuration}" >/dev/null
entrypoint="$(jq -er '.[0].Config.Entrypoint | select(length == 1) | .[0]' <<< "${configuration}")"
read -r marker interpreter _ < "${entrypoint}"
if [[ "${marker}" != '#!' ]]; then
  interpreter="${marker#\#!}"
fi
[[ "${interpreter}" == /nix/store/*/bin/bash ]]

container=(docker run --rm --name "${test_name}" --network none --read-only --cap-drop ALL --security-opt no-new-privileges)
if [[ -n "${release_tag}" ]]; then
  version="$(timeout 30 "${container[@]}" "${test_image}" --version)"
  if [[ "${version}" != "auxide ${release_tag#v}" ]]; then
    echo "Archive reports '${version}', expected ${release_tag}." >&2
    exit 1
  fi
fi
# shellcheck disable=SC2016 # These variables belong to the container's shell.
timeout 30 "${container[@]}" --entrypoint "${interpreter}" "${test_image}" -c '[[ "$EUID" == 65532 && -r "$SSL_CERT_FILE" ]]'
timeout 30 "${container[@]}" "${test_image}" --help > "${test_directory}/help"
[[ "$(cat "${test_directory}/help")" == *check-config* ]]

config="${test_directory}/config.toml"
printf '[discord]\ntoken_file = "/run/auxide/absent-token"\n' > "${config}"
chmod 644 "${config}"
timeout 30 "${container[@]}" --mount "type=bind,src=${config},dst=/run/auxide/config.toml,readonly" \
  "${test_image}" --config /run/auxide/config.toml check-config

expect_failure() {
  local expected="$1"
  shift
  local status=0
  timeout 30 "${container[@]}" "$@" \
    > "${test_directory}/output" 2>&1 || status=$?
  if [[ "${status}" != 1 || "$(cat "${test_directory}/output")" != *"${expected}"* ]]; then
    cat "${test_directory}/output" >&2
    echo "Expected configuration failure '${expected}', got exit ${status}." >&2
    exit 1
  fi
}

expect_failure 'failed to load /run/auxide/config.toml' "${test_image}"
chmod 000 "${config}"
expect_failure 'Permission denied' --mount "type=bind,src=${config},dst=/run/auxide/config.toml,readonly" \
  "${test_image}" --config /run/auxide/config.toml check-config
chmod 644 "${config}"
printf '[invalid\n' > "${config}"
expect_failure 'failed to load /run/auxide/config.toml' --mount "type=bind,src=${config},dst=/run/auxide/config.toml,readonly" \
  "${test_image}" --config /run/auxide/config.toml check-config

echo "Container startup, user, certificates, and configuration checks passed."

# Exercise the same setup as a new install. The bot shares the provider's
# loopback interface, so neither service needs external network access.
cp "${source_directory}/compose.yaml" "${test_directory}/"
cp "${source_directory}/config.example.toml" "${config}"
mkdir -m 700 "${test_directory}/secrets"
printf 'test-only-fake\n' > "${test_directory}/secrets/discord.token"
chmod 644 "${config}" "${test_directory}/secrets/discord.token"
if [[ -n "${release_tag}" ]]; then
  # Check the download's defaults before overriding them for offline use.
  if ! AUXIDE_IMAGE='' docker compose -f "${test_directory}/compose.yaml" config --format json |
    jq -e --arg image "${expected_image}" '
      .services.auxide.image == $image and .services.provider.image == $image
    ' >/dev/null; then
    echo "Both Compose services must default to ${expected_image}." >&2
    exit 1
  fi
  echo "Verified the release archive, binary version and Compose references for ${release_tag}."
fi
export AUXIDE_IMAGE="${test_image}"
cat > "${test_directory}/offline.yaml" <<'YAML'
services:
  provider:
    network_mode: none
YAML
# Check the effective network settings before starting the real bot. It
# must share the provider's isolated loopback even if compose.yaml changes.
"${compose[@]}" config --format json | jq -e '
  .services.provider.network_mode == "none" and
  .services.auxide.network_mode == "service:provider"
' >/dev/null
timeout 60 "${compose[@]}" run --rm --pull never auxide check-config
timeout 30 "${compose[@]}" run --rm --pull never --entrypoint /bin/node auxide -e "
  const token = require('fs').readFileSync('/run/credentials/auxide.service/discord-token', 'utf8');
  if (token.trim() !== 'test-only-fake') process.exit(1);
  fetch('http://127.0.0.1:4416/ping').then(r => process.exit(r.ok ? 0 : 1));
"
"${compose[@]}" exec -T provider /bin/node -e "
  const fs = require('fs');
  if (fs.existsSync('/run/credentials/auxide.service/discord-token') ||
      fs.existsSync('/run/auxide/config.toml')) process.exit(1);
"
echo "Compose configuration, provider health, and token isolation checks passed."

expect_startup_failure() {
  local expected="$1" status=0 output="${test_directory}/startup"
  # No command override. Exercise the packaged entrypoint and default run
  # command with the same configuration and mounts as a new installation.
  timeout 30 "${compose[@]}" run --rm --pull never auxide >"${output}" 2>&1 || status=$?
  if grep -Fq 'test-only-fake' "${output}"; then
    echo "Bot startup disclosed the test credential." >&2
    exit 1
  fi
  if [[ "${status}" != 1 ]] || ! grep -Fq "${expected}" "${output}"; then
    echo "Expected startup to report '${expected}', got exit ${status}." >&2
    exit 1
  fi
}

expect_startup_failure 'failed to identify the Discord application behind this token'
: > "${test_directory}/secrets/discord.token"
expect_startup_failure 'secret file /run/credentials/auxide.service/discord-token is empty'
echo "Packaged startup read the mounted credential and reached application lookup offline."
