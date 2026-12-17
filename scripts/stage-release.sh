#!/usr/bin/env bash

set -Eeuo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 RELEASE_TAG ARTIFACT_DIRECTORY" >&2
  exit 2
fi

release_tag="$1"
artifact_directory="$2"

if [[ ! -d "${artifact_directory}" ]]; then
  echo "Artifact directory does not exist: ${artifact_directory}" >&2
  exit 1
fi

if [[ ! -f "${artifact_directory}/SHA256SUMS" ]]; then
  echo "Release checksum manifest is missing: ${artifact_directory}/SHA256SUMS" >&2
  exit 1
fi

echo "==> Verifying the release bundle before publication"
# Hash the exact files that will be uploaded. Checking only the entries in
# SHA256SUMS would allow additional files to bypass verification.
mapfile -d '' names < <(
  find "${artifact_directory}" -maxdepth 1 -type f ! -name SHA256SUMS -printf '%f\0' | LC_ALL=C sort -z
)
(
  cd "${artifact_directory}"
  if [[ ! -f manifest.json || -L manifest.json || -L SHA256SUMS ]] ||
    ! sha256sum -- "${names[@]}" | cmp -s - SHA256SUMS; then
    echo "Release assets do not match SHA256SUMS." >&2
    exit 1
  fi
  if ! jq -e --arg tag "${release_tag}" --arg sha "${GITHUB_SHA}" \
    '.release == $tag and .source.commit == $sha' manifest.json >/dev/null; then
    echo "Release manifest does not match the requested tag and commit." >&2
    exit 1
  fi
)

assets=("${artifact_directory}/SHA256SUMS")
for name in "${names[@]}"; do
  assets+=("${artifact_directory}/${name}")
done

# Re-running just the failed job can reuse an old plan after a newer release.
latest="$(gh release view --json tagName --jq .tagName)"
if [[ "${latest}" != "${PREVIOUS_TAG}" ]]; then
  echo "A newer release exists. Run the whole workflow again." >&2
  exit 1
fi
if git show-ref --verify --quiet "refs/tags/${release_tag}"; then
  echo "Tag ${release_tag} already exists. Refusing to overwrite the release image." >&2
  exit 1
fi

if state="$(gh release view "${release_tag}" --json isDraft,targetCommitish)"; then
  if ! jq -e --arg sha "${GITHUB_SHA}" '.isDraft and .targetCommitish == $sha' <<<"${state}" >/dev/null; then
    echo "Release ${release_tag} is published or belongs to another commit. Retry the original run." >&2
    exit 1
  fi

  gh release upload "${release_tag}" "${assets[@]}" --clobber
else
  gh release create "${release_tag}" \
    "${assets[@]}" \
    --draft \
    --target "${GITHUB_SHA}" \
    --title "${release_tag}" \
    --notes-file "${artifact_directory}/RELEASE_NOTES.md"
fi
