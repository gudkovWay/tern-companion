#!/usr/bin/env bash
set -euo pipefail
umask 077
cd -- "$(dirname -- "$0")/.."
unset TERN_COMPANION_TOKEN TERN_PAIRING_TOKEN TERN_COMPANION_PAIRING_CODE
if [[ $# == 1 && $1 == --stop ]]; then exec python3 scripts/local.py --stop; fi
for arg in "$@"; do
  case "$arg" in
    --pair|--rotate-token) ;;
    *) echo 'Usage: start-local.sh [--pair] [--rotate-token] | --stop' >&2; exit 2 ;;
  esac
done
exec "${GUARDED_RUN:-$HOME/.config/worktrunk/projects/guarded-run}" --need 2G --wait 60 --runtime 0 -- \
  python3 scripts/local.py "$@"
