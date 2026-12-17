#!/usr/bin/env bash
#
# Ask YouTube for real answers, and check the shape of what comes back.
#
# ADR 0001 says extraction is expected to need regular dependency updates and
# may fail independently of anything in this repository. Nothing in the test
# suite can see that: the fixtures prove the parser handles the JSON yt-dlp
# used to produce. This runs the probes the CLI already exposes against the
# real thing.
#
# It checks shape and never content. A title is somebody else's to edit, and a
# check that asserted on one would fail the day they did.

set -Eeuo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "${repo_root}"

# Long-lived and unlikely to disappear: one of Google's own developer
# playlists. It is not load-bearing — replace it the day it stops being a fair
# canary. The single-video target comes from the search below instead of being
# fixed here: YouTube challenges well-known static probes from hosted-runner IPs
# even while it serves other public videos from the same address.
readonly PROBE_PLAYLIST="https://www.youtube.com/playlist?list=PLOU2XLYxmsIKpaV8h0AGE05so0fAwwfTw"
readonly PROBE_SEARCH="rick astley never gonna give you up"

# What a fetch has to get hold of before it counts as YouTube serving the
# track rather than offering a taste of it.
#
# The outage this probe exists for served the first mebibyte of every track and
# refused everything past it, which is about a minute of audio — long enough
# that a song sounded like it was playing normally right up until it stopped.
# Every metadata probe passed throughout. Clearing a mebibyte and a half is the
# smallest thing that would have failed.
readonly MUST_REACH=$((1536 * 1024))
# Stay past the old cutoff without accidentally decoding a concert or a
# multi-hour mix. Leave headroom beyond the usual 50 packets per second.
readonly MIN_SECONDS=120 MAX_SECONDS=300 PROBE_PACKETS=30000

# CI supplies the cached, wrapped Nix executable. Local development continues
# to use Cargo unless an operator explicitly selects an installed binary.
if [[ -n "${AUXIDE_BIN:-}" ]]; then
  auxide=("${AUXIDE_BIN}")
else
  auxide=(cargo run --locked --quiet --)
fi
failures=0

fail() {
  printf 'FAIL %s\n' "$*" >&2
  failures=$((failures + 1))
}

# Every probe prints tab-separated `id<TAB>seconds<TAB>title` per track, so one
# check covers all three.
check_track_lines() {
  local what="$1" output="$2" minimum="$3"
  local lines=0 id seconds title

  while IFS=$'\t' read -r id seconds title; do
    [[ -z "${id}" ]] && continue
    lines=$((lines + 1))
    if [[ ! "${id}" =~ ^[A-Za-z0-9_-]{5,}$ ]]; then
      fail "${what}: implausible video id '${id}'"
    fi
    # A silently null duration is how a playlist expansion would degrade, and
    # the queue refuses a track without one.
    if ! is_count "${seconds}" || ((seconds == 0)); then
      fail "${what}: no positive duration for '${id}' (got '${seconds}')"
    fi
    if [[ -z "${title}" ]]; then
      fail "${what}: no title for '${id}'"
    fi
  done <<<"${output}"

  if ((lines < minimum)); then
    fail "${what}: expected at least ${minimum} track(s), got ${lines}"
  else
    printf 'ok   %s (%d track(s))\n' "${what}" "${lines}"
  fi
}

# Counts come from the CLI. Keep them canonical and within Bash's arithmetic range.
is_count() {
  [[ "$1" =~ ^(0|[1-9][0-9]{0,17})$ ]]
}

# `fetched<TAB>total`, where the length may be empty if the origin stated none.
# Return 2 only for a complete track too short to exercise the delivery limit.
check_reach() {
  local what="$1" output="$2" fetched total
  if [[ ! "${output}" =~ ^([0-9]+)$'\t'([0-9]*)$ ]]; then
    fail "${what}: invalid byte counts, got '${output}'"
    return 1
  fi
  IFS=$'\t' read -r fetched total <<<"${output}"

  if ! is_count "${fetched}"; then
    fail "${what}: invalid fetched byte count '${fetched}'"
    return 1
  fi
  if [[ -n "${total}" ]]; then
    if ! is_count "${total}" || ((total == 0 || fetched > total)); then
      fail "${what}: inconsistent byte counts, got '${output}'"
      return 1
    fi
    if ((fetched == total && total < MUST_REACH)); then
      printf 'skip %s (complete track of only %d bytes)\n' "${what}" "${total}"
      return 2
    fi
  fi
  if ((fetched < MUST_REACH)); then
    fail "${what}: got ${fetched} of ${MUST_REACH} required bytes — the track was not fully served up to the probe limit"
    return 1
  fi
  printf 'ok   %s (%d byte(s))\n' "${what}" "${fetched}"
}

# `id<TAB>packets<TAB>frames<TAB>reached_end`, from the actual audio decoder.
check_decode() {
  local output="$1" expected_id="$2" id packets frames reached_end
  if [[ ! "${output}" =~ ^([A-Za-z0-9_-]+)$'\t'([0-9]+)$'\t'([0-9]+)$'\t'(true|false)$ ]]; then
    fail "decode: invalid audio probe result, got '${output}'"
    return
  fi
  IFS=$'\t' read -r id packets frames reached_end <<<"${output}"
  if [[ "${id}" != "${expected_id}" ]] || ! is_count "${packets}" || ! is_count "${frames}"; then
    fail "decode: invalid track or counters, got '${output}'"
    return
  fi
  if ((packets == 0 || packets > PROBE_PACKETS || frames == 0)); then
    fail "decode: expected decoded audio within ${PROBE_PACKETS} packets, got '${output}'"
    return
  fi
  if [[ "${reached_end}" != true ]]; then
    fail "decode: stopped at ${packets} packets without reaching the end of ${id}"
    return
  fi
  printf 'ok   decode (complete track %s, %d packets, %d frames)\n' "${id}" "${packets}" "${frames}"
}

# Only ever writes to stdout. Counting a failure here would be counting it in
# the subshell a command substitution creates, where the increment is discarded
# and every probe could fail while the script still reported success.
#
# Standard error is kept rather than discarded, and shown when the probe fails.
# It carries the reason — what yt-dlp said, or which field would not parse —
# and this whole script exists to report that reason to somebody who was not
# watching. Throwing it away left "the probe exited non-zero" as the entire
# finding.
probe_dir="$(mktemp -d)"
readonly PROBE_STDERR="${probe_dir}/stderr"
trap 'rm -rf "${probe_dir}"' EXIT

run_probe() {
  # Do not mix a failed command's partial output with the retry's result.
  if "${auxide[@]}" --config "${AUXIDE_CONFIG:-config.toml}" "$@" >"${probe_dir}/result" 2>"${PROBE_STDERR}"; then
    cat "${probe_dir}/result"
    return
  fi
  if [[ -z "${AUXIDE_DIAGNOSTIC_CONFIG:-}" ]] ||
    ! grep -Fq 'source resolver process failed: process timed out after' "${PROBE_STDERR}"; then
    return 1
  fi

  # This function runs in a subshell. Keep the failure even if the longer
  # retry returns usable input for the next probe.
  echo "$1 missed the default resolver deadline. Retrying with a longer deadline." >&2
  report_stderr
  echo "$1" >>"${probe_dir}/timeouts"
  if "${auxide[@]}" --config "${AUXIDE_DIAGNOSTIC_CONFIG}" "$@" 2>"${PROBE_STDERR}"; then
    echo "$1 succeeded on the longer retry. The original lookup was slow." >&2
    return 0
  fi
  echo "$1 also failed on the longer retry." >&2
  return 1
}

# What the probe said on its way out, indented so it reads as detail.
report_stderr() {
  if [[ -s "${PROBE_STDERR}" ]]; then
    sed 's/^/     | /' "${PROBE_STDERR}" >&2
  fi
}

echo "==> Searching"
candidates=''
if output="$(run_probe youtube-search "${PROBE_SEARCH}")"; then
  check_track_lines search "${output}" 1
  candidates="${output}"
else
  fail "search: the probe exited non-zero"
  report_stderr
fi

echo "==> Expanding a playlist"
if output="$(run_probe youtube-playlist "${PROBE_PLAYLIST}")"; then
  # The first line is the playlist's own summary rather than a track.
  summary="$(head -n 1 <<<"${output}")"
  if [[ ! "${summary}" =~ playable$ ]]; then
    fail "playlist: no summary line, got '${summary}'"
  fi
  check_track_lines playlist "$(tail -n +2 <<<"${output}")" 2
else
  fail "playlist: the probe exited non-zero"
  report_stderr
fi

fetch_sample() {
  local id seconds counts inspected resolved_id url unresolved=0
  if [[ -z "${candidates}" ]]; then
    echo "skip inspect and fetch (search returned no candidates)"
    return
  fi
  while IFS=$'\t' read -r id seconds _; do
    [[ -n "${id}" ]] || continue
    if ! is_count "${seconds}" || ((seconds < MIN_SECONDS || seconds > MAX_SECONDS)); then
      printf 'skip fetch (%s outside %d–%d seconds)\n' "${id}" "${MIN_SECONDS}" "${MAX_SECONDS}"
      continue
    fi
    # Search listings can contain videos the runner cannot resolve. Keep
    # the error visible and require a successful inspection before fetching.
    # Timeouts, HTTP refusals and rate limits still fail immediately.
    url="https://www.youtube.com/watch?v=${id}"
    if ! inspected="$(run_probe youtube-inspect "${url}")"; then
      if grep -Fxq \
        -e 'Error: source resolver exited unsuccessfully: the video is unavailable or private' \
        -e 'Error: source resolver exited unsuccessfully: YouTube requires sign-in or verification' \
        -e 'Error: source resolver exited unsuccessfully: no supported audio format is available' \
        -e 'Error: source resolver exited unsuccessfully: yt-dlp could not resolve the requested media' \
        "${PROBE_STDERR}"; then
        echo "skip inspect (could not resolve ${id})"
        report_stderr
        unresolved=$((unresolved + 1))
        continue
      fi
      fail "inspect: the probe exited non-zero"
      report_stderr
      return
    fi
    check_track_lines inspect "${inspected}" 1
    IFS=$'\t' read -r resolved_id seconds _ <<<"${inspected}"
    if [[ "${resolved_id}" != "${id}" ]]; then
      fail "inspect: expected video ${id}"
      return
    fi
    # Listing durations are approximate. Check the selected video too.
    if ! is_count "${seconds}" || ((seconds < MIN_SECONDS || seconds > MAX_SECONDS)); then
      echo "skip fetch (${id} outside the duration window after inspection)"
      continue
    fi
    if ! counts="$(run_probe youtube-fetch "${url}")"; then
      fail "fetch: the probe exited non-zero"
      report_stderr
      return
    fi
    if check_reach fetch "${counts}"; then
      reachable="${id}"
      return
    elif (($? != 2)); then
      # A later success must never hide a failed or partial transfer.
      return 0
    fi
  done <<<"${candidates}"
  if ((unresolved > 0)); then
    echo "${unresolved} eligible video(s) could not be resolved during inspection." >&2
  fi
  fail "fetch: no ${MIN_SECONDS}–${MAX_SECONDS} second result could exercise ${MUST_REACH} bytes of delivery"
}

echo "==> Resolving a video and fetching the start of the track"
reachable=''
fetch_sample

echo "==> Decoding a whole track"
if [[ -z "${reachable}" ]]; then
  echo "skip decode (no eligible track passed the delivery check)"
elif output="$(run_probe youtube-probe "https://www.youtube.com/watch?v=${reachable}" --packets "${PROBE_PACKETS}")"; then
  check_decode "${output}" "${reachable}"
else
  fail "decode: the probe exited non-zero"
  report_stderr
fi

if [[ -s "${probe_dir}/timeouts" ]]; then
  fail "deadline: resolver timed out during $(paste -sd, "${probe_dir}/timeouts")"
fi
if ((failures > 0)); then
  echo "==> ${failures} check(s) failed; inspect the metadata, delivery, and decoding results above" >&2
  exit 1
fi
echo "==> Every probe answered"
