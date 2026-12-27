#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

usage() {
  echo "usage: $0 [--install] [--cli-only | --gui-only] [--app-dir <DIR>]" >&2
}

INSTALL=0
MODE="default"
APP_DIR=""
APP_DIR_EXPLICIT=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install)
      INSTALL=1
      shift
      ;;
    --cli-only)
      if [[ "${MODE}" == "gui-only" ]]; then
        echo "error: --cli-only and --gui-only are mutually exclusive" >&2
        usage
        exit 1
      fi
      MODE="cli-only"
      shift
      ;;
    --gui-only)
      if [[ "${MODE}" == "cli-only" ]]; then
        echo "error: --cli-only and --gui-only are mutually exclusive" >&2
        usage
        exit 1
      fi
      MODE="gui-only"
      shift
      ;;
    --app-dir)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --app-dir requires a directory argument" >&2
        usage
        exit 1
      fi
      APP_DIR="$2"
      APP_DIR_EXPLICIT=1
      shift 2
      ;;
    --app-dir=*)
      APP_DIR="${1#--app-dir=}"
      if [[ -z "${APP_DIR}" ]]; then
        echo "error: --app-dir requires a non-empty directory argument" >&2
        usage
        exit 1
      fi
      APP_DIR_EXPLICIT=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage
      exit 1
      ;;
  esac
done

CALLER_PWD="$(pwd)"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

SIGN_ID="${TASKTWINE_SIGN_IDENTITY:--}"
SIGN_IDENTIFIER="io.github.tashimotor.tasktwine"
CLI_BIN="target/release/tasktwine"
GUI_BIN="target/release/tasktwine-gui"
GUI_INFO_PLIST="crates/tasktwine-gui/resources/Info.plist"
GUI_ICON="crates/tasktwine-gui/resources/AppIcon.icns"
APP_BUNDLE="target/release/TaskTwine.app"

validate_embedded_plist() {
  local bin_path="$1"
  local plist_output
  plist_output="$(otool -s __TEXT __info_plist "${bin_path}")"
  if [[ "${plist_output}" != *"(__TEXT,__info_plist)"* ]]; then
    echo "error: missing __TEXT,__info_plist section in ${bin_path}" >&2
    exit 1
  fi
}

warn_if_adhoc() {
  if [[ "${SIGN_ID}" == "-" ]]; then
    echo "warning: signing ad-hoc (-); rebuilds change the signature and macOS Keychain keeps separate ACLs per binary unless TASKTWINE_SIGN_IDENTITY is set (or security.token_store = \"file\")" >&2
  fi
}

resolve_app_dir() {
  if [[ "${APP_DIR_EXPLICIT}" -eq 1 ]]; then
    local requested_dir="${APP_DIR}"
    if [[ "${requested_dir}" != /* ]]; then
      requested_dir="${CALLER_PWD}/${requested_dir}"
    fi
    mkdir -p -- "${requested_dir}"
    (cd -- "${requested_dir}" && pwd)
  elif [[ -w "/Applications" ]]; then
    echo "/Applications"
  else
    mkdir -p -- "${HOME}/Applications"
    (cd -- "${HOME}/Applications" && pwd)
  fi
}

if [[ "${MODE}" == "cli-only" ]]; then
  warn_if_adhoc
  cargo build --release -p tasktwine-cli
  validate_embedded_plist "${CLI_BIN}"
  codesign --force --sign "${SIGN_ID}" --identifier "${SIGN_IDENTIFIER}" "${CLI_BIN}"
  codesign --verify --strict "${CLI_BIN}"
  echo "Built ${CLI_BIN}"

  if [[ "${INSTALL}" -eq 1 ]]; then
    INSTALL_DIR="${HOME}/.local/bin"
    mkdir -p "${INSTALL_DIR}"
    rm -f "${INSTALL_DIR}/tasktwine"
    install -m 0755 "${CLI_BIN}" "${INSTALL_DIR}/tasktwine"
    echo "Installed ${INSTALL_DIR}/tasktwine"
  fi
  exit 0
fi

# Default and --gui-only modes build and sign the self-contained TaskTwine.app bundle.
if [[ ! -f "${GUI_INFO_PLIST}" ]]; then
  echo "error: missing bundle Info.plist at ${GUI_INFO_PLIST}" >&2
  exit 1
fi
if [[ ! -f "${GUI_ICON}" ]]; then
  echo "error: missing app icon at ${GUI_ICON}" >&2
  exit 1
fi
if ! plutil_out="$(plutil -lint "${GUI_INFO_PLIST}" 2>&1)"; then
  echo "error: invalid bundle Info.plist at ${GUI_INFO_PLIST}: ${plutil_out}" >&2
  exit 1
fi
warn_if_adhoc

cargo build --release -p tasktwine-cli -p tasktwine-gui
validate_embedded_plist "${CLI_BIN}"

rm -rf "${APP_BUNDLE}"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources"
install -m 0644 "${GUI_INFO_PLIST}" "${APP_BUNDLE}/Contents/Info.plist"
install -m 0644 "${GUI_ICON}" "${APP_BUNDLE}/Contents/Resources/AppIcon.icns"
install -m 0755 "${GUI_BIN}" "${APP_BUNDLE}/Contents/MacOS/tasktwine-gui"
install -m 0755 "${CLI_BIN}" "${APP_BUNDLE}/Contents/MacOS/tasktwine"

if [[ "${APP_BUNDLE}/Contents/MacOS/tasktwine-gui" -ef "${APP_BUNDLE}/Contents/MacOS/tasktwine" ]]; then
  echo "error: bundle executables collide on the filesystem" >&2
  exit 1
fi

# Sign the nested CLI/daemon binary first so the enclosing bundle seals its final signature.
codesign --force --sign "${SIGN_ID}" --identifier "${SIGN_IDENTIFIER}" "${APP_BUNDLE}/Contents/MacOS/tasktwine"
codesign --force --sign "${SIGN_ID}" --identifier "${SIGN_IDENTIFIER}" "${APP_BUNDLE}"
codesign --verify --strict --deep "${APP_BUNDLE}"
echo "Built ${APP_BUNDLE}"

if [[ "${INSTALL}" -eq 1 ]]; then
  TARGET_APP_DIR="$(resolve_app_dir)"
  TARGET_APP="${TARGET_APP_DIR}/TaskTwine.app"
  STAGING_APP="${TARGET_APP_DIR}/.TaskTwine.app.staging.$$"
  BACKUP_APP="${TARGET_APP_DIR}/.TaskTwine.app.backup.$$"

  cleanup_install() {
    if [[ -n "${BACKUP_APP}" && ( -e "${BACKUP_APP}" || -L "${BACKUP_APP}" ) && ! -e "${TARGET_APP}" && ! -L "${TARGET_APP}" ]]; then
      mv -- "${BACKUP_APP}" "${TARGET_APP}" || true
    fi
    if [[ -n "${STAGING_APP}" ]]; then
      rm -rf -- "${STAGING_APP}"
    fi
  }

  rm -rf -- "${STAGING_APP}" "${BACKUP_APP}"
  trap 'cleanup_install' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  ditto "${APP_BUNDLE}" "${STAGING_APP}"
  if [[ -e "${TARGET_APP}" || -L "${TARGET_APP}" ]]; then
    mv -- "${TARGET_APP}" "${BACKUP_APP}"
  fi
  mv -- "${STAGING_APP}" "${TARGET_APP}"
  if [[ -e "${BACKUP_APP}" || -L "${BACKUP_APP}" ]]; then
    rm -rf -- "${BACKUP_APP}"
  fi
  BACKUP_APP=""
  trap - EXIT INT TERM
  echo "Installed ${TARGET_APP}"

  if [[ "${MODE}" == "default" ]]; then
    CLI_INSTALL_DIR="${HOME}/.local/bin"
    mkdir -p "${CLI_INSTALL_DIR}"
    ln -sfn "${TARGET_APP}/Contents/MacOS/tasktwine" "${CLI_INSTALL_DIR}/tasktwine"
    echo "Installed ${CLI_INSTALL_DIR}/tasktwine -> ${TARGET_APP}/Contents/MacOS/tasktwine"
  fi
fi
