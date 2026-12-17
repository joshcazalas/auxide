#!/usr/bin/env bash

set -Eeuo pipefail

repo_root="$(git rev-parse --show-toplevel)"
test_directory="$(mktemp -d)"
trap 'rm -rf "${test_directory}"' EXIT

cat > "${test_directory}/fake auxide" <<'EOF'
#!/usr/bin/env bash
set -Eeuo pipefail

[[ "$1" == --config ]] || exit 90
config="$2"
shift 2
command="$1"
shift
if [[ "${command}" == "${PROBE_TEST_TIMEOUT:-}" ]]; then
  if [[ "${config}" == "${PROBE_TEST_CONFIG}" ]]; then
    echo 'discard partial output'
    echo 'Error: source resolver process failed: process timed out after 20s: yt-dlp' >&2
    exit 1
  fi
  [[ "${config}" == "${AUXIDE_DIAGNOSTIC_CONFIG}" ]] || exit 90
else
  [[ "${config}" == "${PROBE_TEST_CONFIG}" ]] || exit 90
fi
if [[ "${command}" == "${PROBE_TEST_FAIL}" ]]; then
  echo "simulated ${command} failure" >&2
  exit 23
fi

case "${command}" in
youtube-search)
  printf 'abcdefghijk\t%s\tA playable track\n' "${PROBE_TEST_SECONDS:-210}"
  if [[ -n "${PROBE_TEST_SECOND:-}" ]]; then
    printf 'other_video\t180\tAnother track\n'
  fi
  ;;
youtube-inspect)
  if [[ "$1" == *'=abcdefghijk' && -n "${PROBE_TEST_REFUSAL:-}" ]]; then
    echo "Error: source resolver exited unsuccessfully: ${PROBE_TEST_REFUSAL}" >&2
    exit 1
  fi
  printf '%s\t%s\tA playable track\n' "${PROBE_TEST_INSPECT_ID:-${1##*=}}" "${PROBE_TEST_INSPECT_SECONDS:-210}"
  ;;
youtube-playlist)
  printf 'A playlist: 2 playable\nabcdefghijk\t60\tFirst track\nother_video\t30\tSecond track\n'
  ;;
youtube-fetch)
  case "$1" in
    'https://www.youtube.com/watch?v=abcdefghijk') printf '%s\n' "${PROBE_TEST_FETCH}" ;;
    'https://www.youtube.com/watch?v=other_video') printf '%s\n' "${PROBE_TEST_SECOND}" ;;
    *) exit 91 ;;
  esac
  ;;
youtube-probe)
  [[ $# == 3 && "$1" == "https://www.youtube.com/watch?v=${PROBE_TEST_ID:-abcdefghijk}" && "$2" == --packets && "$3" == 30000 ]] || exit 92
  printf '%s\n' "${PROBE_TEST_DECODE}"
  ;;
*) exit 93 ;;
esac
EOF
chmod +x "${test_directory}/fake auxide"

cases=0
check() {
  local expected="$1" description="$2" output status
  shift 2
  if output="$(env \
    AUXIDE_BIN="${test_directory}/fake auxide" \
    AUXIDE_CONFIG="${test_directory}/config with spaces.toml" \
    AUXIDE_DIAGNOSTIC_CONFIG="${test_directory}/longer deadline.toml" \
    PROBE_TEST_CONFIG="${test_directory}/config with spaces.toml" \
    PROBE_TEST_FAIL='' \
    PROBE_TEST_FETCH=$'2097152\t4194304' \
    PROBE_TEST_DECODE=$'abcdefghijk\t10500\t10080000\ttrue' \
    "$@" "${repo_root}/scripts/source-check.sh" 2>&1)"; then
    status=0
  else
    status=$?
  fi

  if [[ "${expected}" == pass ]]; then
    if ((status != 0)) || [[ "${output}" != *'ok   decode'* || "${output}" == *'FAIL '* ]]; then
      printf 'FAIL %s (exit %d)\n%s\n' "${description}" "${status}" "${output}" >&2
      exit 1
    fi
  elif ((status != 1)) || [[ "${output}" != *"FAIL ${expected}:"* ]]; then
    printf 'FAIL %s: expected %s failure (exit %d)\n%s\n' "${description}" "${expected}" "${status}" "${output}" >&2
    exit 1
  fi
  for assignment in "$@"; do
    if [[ "${assignment}" == PROBE_TEST_TIMEOUT=* ]]; then
      local command="${assignment#*=}"
      if [[ "${output}" != *"FAIL deadline:"* || "${output}" != *'process timed out after 20s'* ]] ||
        [[ "${expected}" == deadline && ( "${output}" != *"${command} succeeded on the longer retry"* ||
          "${output}" != *'ok   decode'* || "${output}" != *'1 check(s) failed'* ) ]] ||
        [[ "${expected}" != deadline && "${output}" != *"${command} also failed on the longer retry"* ]]; then
        printf 'FAIL %s: unexpected deadline diagnostics\n%s\n' "${description}" "${output}" >&2
        exit 1
      fi
    fi
    if [[ "${assignment}" == PROBE_TEST_FAIL=* && "${output}" != *"simulated ${assignment#*=} failure"* ]]; then
      printf 'FAIL %s: command stderr was lost\n%s\n' "${description}" "${output}" >&2
      exit 1
    fi
  done
  cases=$((cases + 1))
}

check pass 'delivered sample and decoded whole song'
check pass 'a restricted listing can be skipped before delivery' \
  PROBE_TEST_REFUSAL='YouTube requires sign-in or verification' PROBE_TEST_SECOND=$'2097152\t4194304' \
  PROBE_TEST_ID=other_video PROBE_TEST_DECODE=$'other_video\t9000\t8640000\ttrue'
check fetch 'no accessible video' PROBE_TEST_REFUSAL='no supported audio format is available'
check pass 'first listing does not resolve but the next one plays' \
  PROBE_TEST_REFUSAL='yt-dlp could not resolve the requested media' PROBE_TEST_SECOND=$'2097152\t4194304' \
  PROBE_TEST_ID=other_video PROBE_TEST_DECODE=$'other_video\t9000\t8640000\ttrue'
check fetch 'unresolved listing alone does not pass' PROBE_TEST_REFUSAL='yt-dlp could not resolve the requested media'
check inspect 'session rate limit without an HTTP status' \
  PROBE_TEST_REFUSAL='YouTube is rate limiting this session' PROBE_TEST_SECOND=$'2097152\t4194304'
check inspect 'transport timeout during inspection' \
  PROBE_TEST_REFUSAL='the source request timed out' PROBE_TEST_SECOND=$'2097152\t4194304'
check inspect 'HTTP refusal during inspection' \
  PROBE_TEST_REFUSAL='YouTube refused the media request (HTTP 403)' PROBE_TEST_SECOND=$'2097152\t4194304'
check fetch 'listing duration understated the actual length' PROBE_TEST_INSPECT_SECONDS=301
check inspect 'inspection returned a different video' PROBE_TEST_INSPECT_ID=wrong_video
check inspect 'rate limiting is not a per-video failure' \
  PROBE_TEST_REFUSAL='YouTube is rate limiting requests (HTTP 429)' PROBE_TEST_SECOND=$'2097152\t4194304'
check pass 'shortest eligible song' PROBE_TEST_SECONDS=120
check pass 'longest eligible song' PROBE_TEST_SECONDS=300
check fetch 'only a short clip' PROBE_TEST_SECONDS=119
check fetch 'only a long mix' PROBE_TEST_SECONDS=301
check search 'malformed duration' PROBE_TEST_SECONDS=08
check search 'oversize duration' PROBE_TEST_SECONDS=18446744073709551615
for seconds in 30 7200; do
  check pass 'skip out-of-range result before downloading it' PROBE_TEST_SECONDS="${seconds}" \
    PROBE_TEST_FETCH=unexpected PROBE_TEST_SECOND=$'2097152\t4194304' \
    PROBE_TEST_ID=other_video PROBE_TEST_DECODE=$'other_video\t9000\t8640000\ttrue'
done
check pass 'unknown content length' PROBE_TEST_FETCH=$'1572864\t'
check fetch 'complete short track alone' PROBE_TEST_FETCH=$'100\t100'
check fetch 'all tracks short' PROBE_TEST_FETCH=$'100\t100' PROBE_TEST_SECOND=$'200\t200'
check fetch 'partial transfer is final' PROBE_TEST_FETCH=$'99\t100' PROBE_TEST_SECOND=$'2097152\t4194304'
check fetch 'partial transfer after short track' PROBE_TEST_FETCH=$'100\t100' PROBE_TEST_SECOND=$'1048576\t4194304'
check pass 'second track meets threshold and decodes' PROBE_TEST_FETCH=$'100\t100' \
  PROBE_TEST_SECOND=$'1572864\t4194304' PROBE_TEST_ID=other_video PROBE_TEST_DECODE=$'other_video\t9000\t8640000\ttrue'
check pass 'exact threshold' PROBE_TEST_FETCH=$'1572864\t1572864'
check decode 'old five-second sample' PROBE_TEST_DECODE=$'abcdefghijk\t250\t240000\tfalse'
check decode 'packet cap reached before EOF' PROBE_TEST_DECODE=$'abcdefghijk\t30000\t28800000\tfalse'

check fetch 'empty advertised short track' PROBE_TEST_FETCH=$'0\t100'
check fetch 'truncated short track' PROBE_TEST_FETCH=$'99\t100'
check fetch 'empty unknown-length track' PROBE_TEST_FETCH=$'0\t'
check fetch 'unknown-length track below threshold' PROBE_TEST_FETCH=$'1572863\t'
check fetch 'known-length track below threshold' PROBE_TEST_FETCH=$'1572863\t4194304'
check fetch 'zero advertised length' PROBE_TEST_FETCH=$'0\t0'
check fetch 'more bytes than advertised' PROBE_TEST_FETCH=$'101\t100'
check fetch 'malformed content length' PROBE_TEST_FETCH=$'2097152\tunknown'
check fetch 'negative fetched bytes' PROBE_TEST_FETCH=$'-1\t100'
check fetch 'noncanonical count' PROBE_TEST_FETCH=$'0100\t100'
check fetch 'counter exceeds arithmetic range' PROBE_TEST_FETCH=$'0\t18446744073709551615'
check fetch 'extra byte-count column' PROBE_TEST_FETCH=$'100\t100\textra'
check fetch 'extra byte-count row' PROBE_TEST_FETCH=$'100\t100\n100\t100'
check fetch 'missing length separator' PROBE_TEST_FETCH='2097152'

check decode 'bytes arrive but no audio frames' PROBE_TEST_DECODE=$'abcdefghijk\t250\t0\ttrue'
check decode 'zero decoded packets' PROBE_TEST_DECODE=$'abcdefghijk\t0\t1\ttrue'
check decode 'premature decode without EOF' PROBE_TEST_DECODE=$'abcdefghijk\t8\t7680\tfalse'
check decode 'packet limit exceeded' PROBE_TEST_DECODE=$'abcdefghijk\t30001\t28800960\ttrue'
check decode 'wrong decoded video' PROBE_TEST_DECODE=$'other_video\t9000\t8640000\ttrue'
check decode 'invalid EOF flag' PROBE_TEST_DECODE=$'abcdefghijk\t250\t240000\tunknown'
check decode 'invalid packet count' PROBE_TEST_DECODE=$'abcdefghijk\ttwo\t240000\ttrue'
check decode 'negative frame count' PROBE_TEST_DECODE=$'abcdefghijk\t250\t-1\ttrue'
check decode 'overflowing frame count' PROBE_TEST_DECODE=$'abcdefghijk\t250\t18446744073709551615\ttrue'
check decode 'missing frame count' PROBE_TEST_DECODE=$'abcdefghijk\t250\t\ttrue'
check decode 'missing EOF flag' PROBE_TEST_DECODE=$'abcdefghijk\t250\t240000'
check decode 'extra decode column' PROBE_TEST_DECODE=$'abcdefghijk\t10500\t10080000\ttrue\textra'
check decode 'extra decode row' PROBE_TEST_DECODE=$'abcdefghijk\t10500\t10080000\ttrue\nextra'

check search 'failed search' PROBE_TEST_FAIL=youtube-search
check inspect 'failed metadata resolution' PROBE_TEST_FAIL=youtube-inspect
check playlist 'failed playlist expansion' PROBE_TEST_FAIL=youtube-playlist
check fetch 'failed media delivery' PROBE_TEST_FAIL=youtube-fetch
check decode 'failed audio parsing/decoding' PROBE_TEST_FAIL=youtube-probe
for probe in search inspect playlist fetch probe; do
  check deadline "slow ${probe} still checks the whole song" PROBE_TEST_TIMEOUT="youtube-${probe}"
done
check search 'both deadlines fail' PROBE_TEST_TIMEOUT=youtube-search PROBE_TEST_FAIL=youtube-search

printf 'Source canary: %d offline cases passed\n' "${cases}"
