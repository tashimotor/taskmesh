#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

INSTALL=0
for arg in "$@"; do
  case "${arg}" in
    --install)
      INSTALL=1
      ;;
    *)
      echo "usage: $0 [--install]" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

SIGN_ID="${TASKTWINE_SIGN_IDENTITY:--}"
BIN_PATH="target/release/tasktwine"

cargo build --release --bin tasktwine

PLIST_OUTPUT="$(otool -s __TEXT __info_plist "${BIN_PATH}")"
if [[ "${PLIST_OUTPUT}" != *"(__TEXT,__info_plist)"* ]]; then
  echo "error: missing __TEXT,__info_plist section in ${BIN_PATH}" >&2
  exit 1
fi

codesign --force --sign "${SIGN_ID}" --identifier io.github.tashimotor.tasktwine "${BIN_PATH}"
codesign --verify --strict "${BIN_PATH}"

if [[ "${INSTALL}" -eq 1 ]]; then
  INSTALL_DIR="${HOME}/.local/bin"
  mkdir -p "${INSTALL_DIR}"
  install -m 0755 "${BIN_PATH}" "${INSTALL_DIR}/tasktwine"
  echo "Installed ${INSTALL_DIR}/tasktwine"
fi
