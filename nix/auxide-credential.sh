#!/usr/bin/env bash

set -Eeuo pipefail

credential_file="${AUXIDE_CREDENTIAL_FILE:?missing packaged credential path}"
credential_directory="$(dirname -- "${credential_file}")"

usage() {
  cat >&2 <<'EOF'
usage: auxide-credential set|rotate|status

  set     create the host-encrypted Discord token; refuse if one exists
  rotate  atomically replace an existing token after an explicit prompt
  status  check host decryption, token presence and size
EOF
}

validate_credential() {
  # Count every byte, including a final newline, against the service's 4 KiB
  # limit. Reduce decrypted bytes to markers so Bash never stores the token.
  local shape
  shape="$(
    systemd-creds decrypt --name=discord-token "$1" - |
      LC_ALL=C tr '[:graph:]' x |
      LC_ALL=C tr -c x .
  )"
  if ((${#shape} > 4096)) || [[ "${shape}" != *x* ]]; then
    echo "Discord token must be nonblank and at most 4096 bytes." >&2
    exit 1
  fi
}

if ((EUID != 0)); then
  echo "auxide-credential must run as root." >&2
  exit 1
fi

if (($# != 1)); then
  usage
  exit 2
fi

action="$1"

case "${action}" in
status)
  if [[ ! -f "${credential_file}" ]]; then
    echo "Auxide credential is not provisioned." >&2
    exit 1
  fi
  validate_credential "${credential_file}"
  stat --format='%U:%G %a %n' "${credential_file}"
  echo "Auxide credential is present and valid for this host."
  ;;
set | rotate)
  if [[ "${action}" == set && -e "${credential_file}" ]]; then
    echo "Auxide credential already exists; use 'rotate' to replace it explicitly." >&2
    exit 1
  fi
  if [[ "${action}" == rotate && ! -f "${credential_file}" ]]; then
    echo "Auxide credential does not exist; use 'set' first." >&2
    exit 1
  fi

  # A custom parent may be shared. Preserve its existing ownership and mode.
  if [[ ! -d "${credential_directory}" ]]; then
    install -d -m 0700 -o root -g root -- "${credential_directory}"
  fi
  temporary="$(mktemp --tmpdir="${credential_directory}" .discord-token.XXXXXX)"
  cleanup() {
    rm -f -- "${temporary}"
  }
  trap cleanup EXIT

  systemd-ask-password "Auxide Discord bot token" |
    systemd-creds encrypt \
      --with-key=host \
      --name=discord-token \
      - \
      "${temporary}"
  chmod 0600 "${temporary}"
  chown root:root "${temporary}"
  validate_credential "${temporary}"
  mv -T -- "${temporary}" "${credential_file}"
  trap - EXIT
  echo "Auxide credential ${action} completed."
  ;;
*)
  usage
  exit 2
  ;;
esac
