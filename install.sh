#!/bin/bash
# Build, sign (when Secure Boot needs it), install and reload nvdriver
# (standalone nvidia_rs.ko + nvidia_rs_modeset.ko + nvidia_rs_drm.ko, plus
# optional UVM/modeset bridge modules).
#
# Order matters: build first, so a build failure leaves the running driver
# untouched; unload only once there is something to install; never report
# success while the old modules are still loaded.
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"

# The privileged steps below all call sudo, also when this runs as root.
if ! command -v sudo >/dev/null 2>&1; then
  echo "ERROR: install.sh needs sudo, also when run as root. Install the sudo package first." >&2
  exit 2
fi

# shellcheck source=tools/install_host_helpers.sh
source tools/install_host_helpers.sh

RUNNING_KREL=$(uname -r)
KREL=${KREL:-$RUNNING_KREL}
if [[ "$KREL" != "$RUNNING_KREL" ]]; then
  printf 'KREL=%s does not match running kernel %s. Use make modules_install with KERNEL_UNAME and INSTALL_MOD_PATH to stage for another kernel.\n' "$KREL" "$RUNNING_KREL" >&2
  exit 2
fi
SIGN_FILE=/lib/modules/$KREL/build/scripts/sign-file
MOK_PRIV=${MOK_PRIV:-/var/lib/shim-signed/mok/MOK.priv}
MOK_DER=${MOK_DER:-/var/lib/shim-signed/mok/MOK.der}
INSTALL_DIR=/lib/modules/$KREL/updates/nvdriver
STANDALONE_DESKTOP=${STANDALONE_DESKTOP:-1}
# On hosts where every NVIDIA GPU is a headless 3D controller (PCI class 0x030200,
# e.g. Tesla V100 SXM2/PCIe) with no VGA/display controller (0x030000), default
# LOAD_DESKTOP_KMS=0 unless explicitly overridden so Wayland compositors running
# on an iGPU do not bind libEGL_nvidia to a headless compute card (#994).
if [ -z "${LOAD_DESKTOP_KMS+x}" ]; then
  LOAD_DESKTOP_KMS="$STANDALONE_DESKTOP"
  if [ "$LOAD_DESKTOP_KMS" = "1" ]; then
    nv_gpu_count=0
    nv_vga_count=0
    for d in /sys/bus/pci/devices/*; do
      [ -r "$d/vendor" ] && [ -r "$d/class" ] || continue
      if [ "$(cat "$d/vendor" 2>/dev/null)" = "0x10de" ]; then
        cls="$(cat "$d/class" 2>/dev/null)"
        case "$cls" in
          0x0300*) nv_gpu_count=$((nv_gpu_count + 1)); nv_vga_count=$((nv_vga_count + 1)) ;;
          0x0302*) nv_gpu_count=$((nv_gpu_count + 1)) ;;
        esac
      fi
    done
    if [ "$nv_gpu_count" -gt 0 ] && [ "$nv_vga_count" -eq 0 ]; then
      LOAD_DESKTOP_KMS=0
      echo "note: detected $nv_gpu_count headless NVIDIA 3D controller(s) and no NVIDIA display controller; defaulting LOAD_DESKTOP_KMS=0 (pass LOAD_DESKTOP_KMS=1 to override)"
    fi
  fi
fi
BUILD_BRIDGES=${BUILD_BRIDGES:-1}
BIND_DEV_NODES=${BIND_DEV_NODES:-1}
# Reads `/etc/default/nvdriver-tune` using the same grammar as `nvdriver-tune` CLI and systemd
# `EnvironmentFile`: whole-line `#`/`;` comments only, optional matching quotes, last assignment wins.
# Returns 0 if the saved policy explicitly disables auto-tuning, 1 otherwise.
saved_auto_tune_disabled() {
  local file=/etc/default/nvdriver-tune
  [ -f "$file" ] || return 1
  local line key val disabled=1
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line#"${line%%[![:space:]]*}"}
    line=${line%"${line##*[![:space:]]}"}
    case "$line" in
      ''|'#'*|';'*) continue ;;
    esac
    case "$line" in
      *=*)
        key=${line%%=*}
        val=${line#*=}
        key=${key%"${key##*[![:space:]]}"}
        val=${val#"${val%%[![:space:]]*}"}
        if [ "$key" = "NVDRIVER_AUTO_TUNE" ]; then
          case "$val" in
            \"*\") val=${val#\"}; val=${val%\"} ;;
            \'*\') val=${val#\'}; val=${val%\'} ;;
          esac
          case "$val" in
            0|false|FALSE|no|NO) disabled=0 ;;
            *) disabled=1 ;;
          esac
        fi
        ;;
    esac
  done < "$file"
  return "$disabled"
}

_trim_ws() {
  local s=$1
  s=${s#"${s%%[![:space:]]*}"}
  s=${s%"${s##*[![:space:]]}"}
  printf '%s' "$s"
}

CONFIGURE_MODPROBE=${CONFIGURE_MODPROBE:-1}
CONFIGURE_UDEV=${CONFIGURE_UDEV:-1}
PUBLISH_CHAR_ALIASES=${PUBLISH_CHAR_ALIASES:-$(nvdriver_default_char_aliases "$BIND_DEV_NODES" "$CONFIGURE_MODPROBE")}
AUTO_TUNE_EXPLICIT=0
_auto_tune_env=$(_trim_ws "${AUTO_TUNE:-}")
_nvdriver_auto_tune_env=$(_trim_ws "${NVDRIVER_AUTO_TUNE:-}")
if [ -n "$_auto_tune_env" ]; then
  AUTO_TUNE_EXPLICIT=1
  AUTO_TUNE=$_auto_tune_env
elif [ -n "$_nvdriver_auto_tune_env" ]; then
  AUTO_TUNE_EXPLICIT=1
  case "$_nvdriver_auto_tune_env" in
    \"*\") _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env#\"}; _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env%\"} ;;
    \'*\') _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env#\'}; _nvdriver_auto_tune_env=${_nvdriver_auto_tune_env%\'} ;;
  esac
  case "$_nvdriver_auto_tune_env" in
    0|false|FALSE|no|NO) AUTO_TUNE=0 ;;
    *) AUTO_TUNE=1 ;;
  esac
elif saved_auto_tune_disabled; then
  # Preserve an existing operator opt-out across plain reinstalls unless overridden explicitly.
  AUTO_TUNE=0
else
  AUTO_TUNE=1
fi
# Autoloading at boot and the stock blacklist come as one package, and it is opt-in.
# AUTOLOAD=0 (default) writes module options only: the stock driver keeps loading at
# boot, so a reboot after a failed bring-up comes back with a working desktop instead
# of nvidia_rs_drm with fbdev=0 (no console, no framebuffer) while the blacklist keeps
# stock out and there is no way to see why. AUTOLOAD=1 is for a machine that runs
# nvidia_rs as its only display driver: blacklist stock, point char-major-195-* at
# nvidia_rs, and autoload the modules from modules-load.d.
AUTOLOAD=${AUTOLOAD:-0}
# Keep stock NVIDIA modules loaded by default when the user opted into side-by-side mode
# (BIND_DEV_NODES=0 CONFIGURE_MODPROBE=0) so another GPU retains its stock driver.
if [ -z "${UNLOAD_STOCK+x}" ]; then
  if [ "$BIND_DEV_NODES" = "0" ] && [ "$CONFIGURE_MODPROBE" = "0" ]; then
    UNLOAD_STOCK=0
  else
    UNLOAD_STOCK=1
  fi
fi
EXTRACT_FIRMWARE=${EXTRACT_FIRMWARE:-1}
MODPROBE_ARGS=${MODPROBE_ARGS:-"runtime_engines=1 pci_target=*"}
# Only standalone installs reserve the stock UVM sysfs name. A supplied
# uvm_sysfs_compat option in MODPROBE_ARGS can override the default.
if [ "$CONFIGURE_MODPROBE" = "1" ] && [ "$BIND_DEV_NODES" = "1" ] && [ "$UNLOAD_STOCK" = "1" ]; then
  MODPROBE_ARGS="uvm_sysfs_compat=1 $MODPROBE_ARGS"
fi
nvdriver_parse_modprobe_args "$MODPROBE_ARGS"
INSTALL_VOLTA_FOREVER=${INSTALL_VOLTA_FOREVER:-auto}
SKIP_VOLTA_FOREVER=${SKIP_VOLTA_FOREVER:-0}
VOLTA_FOREVER_VERSION=${VOLTA_FOREVER_VERSION:-0.1.6}
VOLTA_FOREVER_DEFAULT_VERSION=0.1.6
VOLTA_FOREVER_DEFAULT_INSTALLER_SHA256=c71507aada55892087bce2df05621533ba9edf60cd805ac12bc0e6f55c5b52e1

sb_enabled() { mokutil --sb-state 2>/dev/null | grep -q 'SecureBoot enabled'; }
# mokutil exits non-zero when the key IS enrolled; under pipefail a plain pipeline would read as "not enrolled"
mok_enrolled() { local out; out=$(mokutil --test-key "$MOK_DER" 2>/dev/null || true); grep -q 'is already enrolled' <<<"$out"; }

has_volta_gpu() {
  local dev vendor id
  for dev in /sys/bus/pci/devices/*; do
    [ -r "$dev/vendor" ] && [ -r "$dev/device" ] || continue
    vendor=$(<"$dev/vendor")
    [ "$vendor" = "0x10de" ] || continue
    id=$(<"$dev/device")
    case "${id,,}" in
      0x1d81|0x1db1|0x1db2|0x1db3|0x1db4|0x1db5|0x1db6|0x1db7|0x1db8|0x1dba|0x1df0|0x1df2|0x1df5|0x1df6)
        return 0
        ;;
    esac
  done
  return 1
}

install_volta_forever() {
  if [ "$SKIP_VOLTA_FOREVER" = "1" ] || [ "$INSTALL_VOLTA_FOREVER" = "0" ]; then
    return 0
  fi
  if [ "$INSTALL_VOLTA_FOREVER" = "auto" ]; then
    if ! has_volta_gpu; then
      return 0
    fi
  elif [ "$INSTALL_VOLTA_FOREVER" != "1" ]; then
    echo "WARN: unknown INSTALL_VOLTA_FOREVER=$INSTALL_VOLTA_FOREVER (expected auto, 1, or 0); skipping volta-forever." >&2
    return 0
  fi

  local vf_prefix vf_bin vf_url vf_script expected_sha got_sha
  if [ "$(id -u)" = "0" ]; then
    vf_prefix=${VF_PREFIX:-/opt/volta-forever}
    vf_bin=${VF_BIN:-/usr/local/bin}
  else
    vf_prefix=${VF_PREFIX:-${XDG_DATA_HOME:-$HOME/.local/share}/volta-forever}
    vf_bin=${VF_BIN:-$HOME/.local/bin}
  fi

  if [ -x "$vf_bin/vf" ] && [ -f "$vf_prefix/volta-forever-$VOLTA_FOREVER_VERSION-linux-x86_64/VERSION" ]; then
    echo "== volta-forever =="
    echo "volta-forever v$VOLTA_FOREVER_VERSION already installed at $vf_bin/vf (set SKIP_VOLTA_FOREVER=1 to skip)."
    return 0
  fi

  echo "== volta-forever (CUDA 13 compatibility for Volta / V100) =="
  echo "Volta GPU detected; installing pinned volta-forever v$VOLTA_FOREVER_VERSION (set SKIP_VOLTA_FOREVER=1 to opt out)."
  vf_url="https://raw.githubusercontent.com/nbald/volta-forever/v${VOLTA_FOREVER_VERSION}/install.sh"
  vf_script=$(mktemp "${TMPDIR:-/tmp}/nvdriver-vf-install.XXXXXX")

  if command -v curl >/dev/null 2>&1; then
    if ! curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$vf_script" "$vf_url"; then
      rm -f "$vf_script"
      echo "WARN: failed to download volta-forever installer ($vf_url); skipping (nvdriver itself is installed)." >&2
      return 0
    fi
  elif command -v wget >/dev/null 2>&1; then
    if ! wget -q --https-only -O "$vf_script" "$vf_url"; then
      rm -f "$vf_script"
      echo "WARN: failed to download volta-forever installer ($vf_url); skipping (nvdriver itself is installed)." >&2
      return 0
    fi
  else
    rm -f "$vf_script"
    echo "WARN: neither curl nor wget found; skipping volta-forever install." >&2
    return 0
  fi

  expected_sha=${VOLTA_FOREVER_INSTALLER_SHA256:-}
  if [ -z "$expected_sha" ] && [ "$VOLTA_FOREVER_VERSION" = "$VOLTA_FOREVER_DEFAULT_VERSION" ]; then
    expected_sha=$VOLTA_FOREVER_DEFAULT_INSTALLER_SHA256
  fi
  if [ -n "$expected_sha" ]; then
    got_sha=$(sha256sum "$vf_script" | awk '{print $1}')
    if [ "$got_sha" != "$expected_sha" ]; then
      rm -f "$vf_script"
      echo "WARN: volta-forever installer SHA-256 mismatch (got $got_sha, expected $expected_sha); refusing to run it." >&2
      return 0
    fi
  fi

  if ! VF_VERSION="$VOLTA_FOREVER_VERSION" sh "$vf_script"; then
    echo "WARN: volta-forever install did not complete; nvdriver itself is installed and verified." >&2
  fi
  rm -f "$vf_script"
}

echo "== build =="
make modules
KO_FILES=(kernel-open/nvidia_rs.ko kernel-open/nvidia_rs_dma_retention.ko)
HAS_MODESET_KO=0
HAS_DRM_KO=0
for opt_ko in kernel-open/nvidia_rs_modeset.ko kernel-open/nvidia_rs_drm.ko kernel-open/nvidia_rs_peermem.ko; do
  if [ -f "$opt_ko" ]; then
    KO_FILES+=("$opt_ko")
  fi
done
if [ -f kernel-open/nvidia_rs_modeset.ko ]; then HAS_MODESET_KO=1; fi
if [ -f kernel-open/nvidia_rs_drm.ko ]; then HAS_DRM_KO=1; fi
if [ "$BUILD_BRIDGES" = "1" ]; then
  make uvm-bridge
  make modeset-bridge
  KO_FILES+=(
    kernel-open/uvm_bridge/nvidia_rs_uvm_bridge.ko
    kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko
  )
fi
HAS_NVDRIVER_TUNE_BIN=0
if [ "$AUTO_TUNE" = "1" ] && [ -f src/tools/nvdriver-tune/Cargo.toml ] && command -v cargo >/dev/null 2>&1; then
  echo "== build nvdriver-tune =="
  cargo build --release --manifest-path src/tools/nvdriver-tune/Cargo.toml
  if [ -x target/release/nvdriver-tune ]; then
    HAS_NVDRIVER_TUNE_BIN=1
  fi
fi

if sb_enabled; then
  echo "== Secure Boot is enabled: signing =="
  if [ ! -r "$MOK_PRIV" ] && ! sudo test -r "$MOK_PRIV"; then
    echo "ABORT: Secure Boot is on and no MOK private key at $MOK_PRIV." >&2
    echo "       Unsigned modules will not load; the box would come up GPU-less." >&2
    echo "       Create one (e.g. 'sudo update-secureboot-policy --new-key') or set MOK_PRIV/MOK_DER." >&2
    exit 1
  fi
  if ! mok_enrolled; then
    echo "ABORT: $MOK_DER is not enrolled in the firmware; signed modules would still be rejected." >&2
    echo "       Run: sudo mokutil --import $MOK_DER ; reboot ; 'Enroll MOK' in MokManager. Then rerun." >&2
    exit 1
  fi
  for ko in "${KO_FILES[@]}"; do
    sudo "$SIGN_FILE" sha256 "$MOK_PRIV" "$MOK_DER" "$ko"
    modinfo -F signer "$ko" | grep -q . || { echo "ABORT: signing $ko failed" >&2; exit 1; }
  done
fi

if [ "$EXTRACT_FIRMWARE" = "1" ]; then
  source tools/stage_ad102_firmware.sh
  stage_ad102_firmware /sys/bus/pci/devices /usr/src /lib/firmware "$MODPROBE_ARGS"
fi

# Two installs that select opposite AUTOLOAD modes must not interleave their
# policy writes: trial mode removes /etc/modules-load.d/nvdriver.conf, so a
# concurrent opt-in install could leave the stock blacklist in place with
# nothing to autoload at boot. The lock is taken before the unload phase, not
# around the configuration writes: refusing a stale lock after the display
# driver was already stopped and the module files replaced would leave the
# machine without the driver it booted with. It is released before the reload,
# so the wait never covers the current-boot driver state.
POLICY_LOCK=${NVDRIVER_POLICY_LOCK:-/run/lock/nvdriver-policy.lock}
POLICY_LOCK_HELD=0
release_policy_lock() {
  if [ "$POLICY_LOCK_HELD" = "1" ]; then
    POLICY_LOCK_HELD=0
    sudo rm -rf -- "$POLICY_LOCK" 2>/dev/null || true
  fi
}
acquire_policy_lock() {
  local tries=${NVDRIVER_POLICY_LOCK_TRIES:-60}
  # /run/lock is not guaranteed to exist (minimal images, hosts without systemd), and a
  # missing parent would turn every acquire into a full wait that ends in the ERROR path.
  # Use mkdir -p so existing parent directory permissions (e.g. /run/lock) are preserved.
  sudo mkdir -p -- "$(dirname -- "$POLICY_LOCK")" 2>/dev/null || true
  while ! sudo mkdir -- "$POLICY_LOCK" 2>/dev/null; do
    tries=$((tries - 1))
    if [ "$tries" -le 0 ]; then
      echo "ERROR: cannot create $POLICY_LOCK; another install may hold it - remove the directory once no install is running." >&2
      exit 3
    fi
    sleep 1
  done
  POLICY_LOCK_HELD=1
  trap release_policy_lock EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
}
if [ "$CONFIGURE_MODPROBE" = "1" ] || [ "$CONFIGURE_UDEV" = "1" ] || [ "$BIND_DEV_NODES" = "1" ] ||
   [ "$AUTO_TUNE" = "1" ] || [ "$AUTO_TUNE_EXPLICIT" = "1" ] || [ -e /etc/systemd/system/nvdriver-devnodes.service ] ||
   [ -e /etc/systemd/system/nvdriver-tune.service ] || [ -e /etc/default/nvdriver-tune ]; then
  # The binder reconcile below writes systemd state even when every configuration
  # switch is off, so an existing unit puts that run in the same lock domain as an
  # install that enables it: without the lock an all-off rerun could disable the
  # unit right after a concurrent opt-in install enabled it.
  acquire_policy_lock
fi

# Serialize cooperating installers through all policy and teardown steps.
if [ "$CONFIGURE_UDEV" = "1" ]; then
  nvdriver_lock_udev /etc/udev/rules.d
fi
nvdriver_guard_live_persistence "$UNLOAD_STOCK" /sys/module

# In coexistence mode, require permission-only rules before teardown. The
# later legacy configuration block must not repeat this adoption step.
if [ "$CONFIGURE_UDEV" = "1" ] && [ "$PUBLISH_CHAR_ALIASES" = "0" ]; then
  trap 'rc=$?; if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then nvdriver_finish_udev rollback || echo "WARN: policy rollback incomplete" >&2; fi; release_policy_lock; exit "$rc"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  nvdriver_configure_udev 0 /etc/udev/rules.d/70-nvdriver.rules retain
fi

finish_install_policy_on_error() {
  if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then
    nvdriver_finish_udev rollback || echo "WARN: policy rollback incomplete" >&2
  fi
  release_policy_lock
}

rollback_dir=$(mktemp -d) || exit 1
clear_rollback_images() {
  rm -rf -- "$rollback_dir"
}
trap 'clear_rollback_images; finish_install_policy_on_error' EXIT
PERSISTENCED_WAS_ACTIVE=0
# A live GP107 runtime holds a module reference until its verified teardown.
bound=(/sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*)
prepared=()
legacy_unbind_attempts=()
module_unload_attempts=()
stock_unload_attempts=()
stock_unload_images=()
alias_unmount_attempts=()
declare -A alias_bdfs=()
declare -A native_bdfs=()
declare -A saved_drm_cards=()
declare -A saved_minors=()
declare -A saved_vf_counts=()
declare -A stock_images=()
declare -A replacement_images=()
declare -A saved_module_args=()
preparing=
core_removal_pending=0
registered_minor() {
  local bdf=${1##*/} minor
  if grep -Fq '(nvdriver clean-room Rust)' /proc/driver/nvidia/version 2>/dev/null &&
     minor=$(awk '/^Device Minor:[[:space:]]/ { print $3 }' "/proc/driver/nvidia/gpus/$bdf/information" 2>/dev/null) &&
     [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
    printf '%s\n' "$minor"
    return
  fi
  if [ -r /dev/nvidia-rs-rmapi-ctl ] && [ -w /dev/nvidia-rs-rmapi-ctl ]; then
    timeout -k 1 5 python3 tools/nvdriver_gpu_minor.py "$bdf"
  else
    timeout -k 1 5 sudo -- /usr/bin/python3 -I -B "$PWD/tools/nvdriver_gpu_minor.py" "$bdf"
  fi
}
next_gpu_minor() {
  local dev minor
  local -A occupied=()
  for dev in /sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do
    [ -e "$dev" ] || continue
    minor=$(registered_minor "$dev" 2>/dev/null) || return 1
    [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]] || return 1
    occupied[$minor]=1
  done
  minor=0
  while [ -n "${occupied[$minor]:-}" ]; do
    minor=$((minor + 1))
  done
  printf '%s\n' "$minor"
}
is_native_gpu_node() {
  local name=$1 node=/dev/$1 hex_minor
  hex_minor=$(printf '%x' "${name#nvidia}")
  [ -c "$node" ] && [ "$(stat -Lc '%t:%T' "$node" 2>/dev/null)" = "c3:$hex_minor" ]
}
has_drm_card() {
  local card
  for card in "$1"/drm/card[0-9]*; do
    if [[ ${card##*/} =~ ^card[0-9]+$ ]] && [ -r "$card/dev" ]; then
      return 0
    fi
  done
  return 1
}
snapshot_module_args() {
  local module=$1 param value
  saved_module_args[$module]=''
  for param in "/sys/module/$module/parameters/"*; do
    [ -e "$param" ] || continue
    # Keep the sysfs line ending through command substitution so we can
    # distinguish it from a newline in the parameter itself.
    if ! value=$(sudo cat "$param" && printf '.'); then
      echo "could not read $module parameter ${param##*/} for rollback." >&2
      return 1
    fi
    value=${value%.}
    value=${value%$'\n'}
    if [[ "$value" == *$'\n'* || "$value" == *'"'* ]]; then
      echo "could not represent $module parameter ${param##*/} for rollback." >&2
      return 1
    fi
    # insmod joins argv into the kernel's parameter string.
    if [[ "$value" == *[[:space:]]* ]]; then
      value=\"$value\"
    fi
    saved_module_args[$module]+="${param##*/}=$value"$'\n'
  done
}
module_build_id_matches() (
  local image=$1 loaded_note=$2 scratch
  scratch=$(mktemp -d) || return 1
  trap 'rm -rf -- "$scratch"' EXIT
  # An appended signature is verified separately from module policy and the ELF.
  # A malformed signature can prevent loading even under a permissive policy.
  tail -c 28 -- "$image" > "$scratch/module-tail" || return 1
  if printf '~Module signature appended~\n' | cmp -s - "$scratch/module-tail"; then
    echo "Cannot verify rollback image $image: the kernel must validate its appended signature. Leaving the module loaded." >&2
    return 1
  fi
  if ! objcopy --dump-section ".note.gnu.build-id=$scratch/build-id" \
    --dump-section ".gnu.linkonce.this_module=$scratch/this-module" \
    "$image" /dev/null 2>/dev/null || [ ! -s "$scratch/this-module" ]; then
    echo "Cannot verify rollback image $image: no readable .gnu.linkonce.this_module section. Leaving the module loaded." >&2
    return 1
  fi
  if ! LC_ALL=C readelf -WS "$image" |
    awk '/^ *\[ *[0-9]+\] +[^ ]+ +SYMTAB +/ { found = 1 } END { exit !found }'; then
    echo "Cannot verify rollback image $image: no ELF symbol table. Leaving the module loaded." >&2
    return 1
  fi
  [ -s "$scratch/build-id" ] && cmp -s "$loaded_note" "$scratch/build-id"
)
rollback_signature_policy() {
  if grep -qx Y /sys/module/module/parameters/sig_enforce 2>/dev/null ||
     grep -Eq '\[(integrity|confidentiality)\]' /sys/kernel/security/lockdown 2>/dev/null; then
    printf '%s\n' enforced
  elif grep -qx N /sys/module/module/parameters/sig_enforce 2>/dev/null &&
       { grep -Fq '[none]' /sys/kernel/security/lockdown 2>/dev/null ||
         # Only the running kernel can confirm lockdown was compiled out.
         { [ ! -e /sys/kernel/security/lockdown ] &&
           (set -o pipefail; gzip -dc /proc/config.gz 2>/dev/null |
             grep -Fx '# CONFIG_SECURITY_LOCKDOWN_LSM is not set' >/dev/null); }; }; then
    printf '%s\n' permissive
  else
    printf '%s\n' unknown
  fi
}
matching_module_image() {
  local module=$1 image saved loaded_note
  image=$(modinfo -n "$module" 2>/dev/null) || return 1
  [ -f "$image" ] && [ -r "$image" ] || return 1
  # The loaded build ID identifies the ELF, while the signature is appended.
  # Checking the signer name cannot establish the running kernel's trust.
  case "$(rollback_signature_policy)" in
    enforced)
      echo "Cannot verify rollback image $image against the running kernel's module signature policy. Leaving $module loaded." >&2
      return 1 ;;
    unknown)
      echo "Cannot verify rollback image $image: module signature or lockdown policy is unreadable. Leaving $module loaded." >&2
      echo "Make the running kernel's policy readable (including securityfs lockdown status), or use a maintenance boot with $module unloaded." >&2
      return 1 ;;
  esac
  loaded_note="/sys/module/$module/notes/.note.gnu.build-id"
  if [ ! -r "$loaded_note" ]; then
    echo "Cannot verify loaded $module: no readable build ID is available for rollback." >&2
    return 1
  fi
  # Verify the same uncompressed bytes that rollback will give to insmod.
  saved="$rollback_dir/$module.ko"
  case "$image" in
    *.gz) gzip -dc -- "$image" ;;
    *.xz)
      if ! command -v xz >/dev/null; then
        echo "Cannot save rollback image $image: the xz executable is missing." >&2
        return 1
      fi
      xz -dc -- "$image" ;;
    *.zst) zstd -dc -- "$image" ;;
    *) cat -- "$image" ;;
  esac > "$saved" || return 1
  module_build_id_matches "$saved" "$loaded_note" || return 1
  printf '%s\n' "$saved"
}
reload_module() {
  local module=$1 image=$2
  local args=()
  if [ -n "${saved_module_args[$module]:-}" ]; then
    mapfile -t args < <(printf '%s' "${saved_module_args[$module]}")
  fi
  sudo insmod "$image" "${args[@]}"
}
report_saved_gpu_alias() {
  local alias=$1 bdf=$2
  if [ -n "$bdf" ]; then
    echo "Save this command for after a successful retry, once nvidia_rs reports GPU minor ${alias#nvidia} for $bdf and no conflicting stock NVIDIA modules are loaded. Run it in the host mount namespace:" >&2
  else
    echo "Save this command for after a successful retry with no conflicting stock NVIDIA modules loaded. Run it in the host mount namespace:" >&2
  fi
  printf '  sudo bash tools/bind_dev_nodes.sh --bind --only %s\n' "$alias" >&2
}

restore_gpu_binding() {
  local dev=$1 minor=$2 bdf=${1##*/} driver=${1%/*}
  local attempt attempts=5 next_minor actual_minor
  # Legacy PF probe can be rejected while deferred teardown drains.
  for ((attempt=1; attempt<=attempts; attempt++)); do
    if [ -e "$dev" ]; then
      echo "Could not verify the new binding for $bdf. It may be draining." >&2
      return 2
    fi
    if [ -L "/sys/bus/pci/devices/$bdf/driver" ]; then
      echo "Could not restore $bdf: another PCI driver is bound." >&2
      return 1
    fi
    if ! next_minor=$(next_gpu_minor) || [ "$next_minor" != "$minor" ]; then
      echo "Leaving $bdf unbound: its original GPU minor $minor is not the next free minor." >&2
      return 1
    fi
    if printf '%s\n' "$bdf" | sudo tee "$driver/bind" >/dev/null; then
      if [ ! -e "$dev" ]; then
        echo "Could not restore $bdf: PCI bind returned success but the device is no longer bound." >&2
        return 1
      fi
      break
    fi
    if [ -e "$dev" ]; then
      echo "Could not verify the new binding for $bdf. It may be draining." >&2
      return 2
    fi
    if ((attempt < attempts)); then
      sleep 1
    fi
  done
  if ((attempt > attempts)) && [ -e "$dev" ]; then
    echo "Could not verify the new binding for $bdf. It may be draining." >&2
    return 2
  fi
  if ((attempt > attempts)) || [ ! -e "$dev" ]; then
    echo "Could not restore $bdf. Check its driver binding before restarting workloads." >&2
    return 1
  fi
  if ! actual_minor=$(registered_minor "$bdf" 2>/dev/null); then
    echo "PCI bind completed for $bdf, but its RMAPI GPU minor could not be verified." >&2
    echo "Check the kernel log for the registration error before retrying installation." >&2
    echo "After correcting the error, close GPU clients, then unbind and rebind $bdf on nvidia_rs." >&2
    echo "For GP107, write 1 to $dev/prepare_remove and proceed with unbind only if that write succeeds." >&2
    return 1
  fi
  if [ "$actual_minor" != "$minor" ]; then
    echo "PCI bind assigned GPU minor $actual_minor to $bdf, expected $minor. Check the bindings before restarting workloads." >&2
    return 1
  fi
  echo "Rebound device $bdf." >&2
}
restore_prepared_devices() {
  local i dev bdf alias name loaded minor mounted_alias expected_vfs actual_vfs
  local nodes_ok=1 restore_drm=0 have_registered_gpu=0 bind_status unverified_binding=0
  local aliases_to_restore=() devices_to_restore=("${prepared[@]}")
  local -A restore_by_minor=() draining_prepared=()
  if ! loaded=$(lsmod); then
    echo "Could not check which modules remain loaded. Verify driver state before restarting workloads." >&2
    return
  fi
  # The core may already be gone if a signal arrived just after rmmod.
  if [ "$core_removal_pending" = "1" ] && ! grep -q '^nvidia_rs ' <<<"$loaded"; then
    return
  fi
  if [ -n "$preparing" ]; then
    echo "Could not confirm removal preparation for $preparing. It may be draining; retry installation." >&2
    if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
      echo "Keep nvidia-persistenced stopped while removal preparation is unconfirmed." >&2
      echo "Start nvidia-persistenced and verify it is active after a successful retry." >&2
    fi
    nodes_ok=0
  fi
  # The previous core driver is still registered. Reload removed companion
  # modules in dependency order before restoring the prepared devices.
  for ((i=${#module_unload_attempts[@]}-1; i>=0; i--)); do
    name=${module_unload_attempts[i]}
    grep -q "^$name " <<<"$loaded" && continue
    if [ "$name" = nvidia_rs_drm ]; then
      restore_drm=1
    elif ! reload_module "$name" "${replacement_images[$name]}"; then
      echo "Could not reload $name while restoring the old driver." >&2
      nodes_ok=0
    fi
  done
  for dev in "${legacy_unbind_attempts[@]}"; do
    if [ ! -e "$dev" ]; then
      devices_to_restore+=("$dev")
    fi
  done
  for dev in "${devices_to_restore[@]}"; do
    minor=${saved_minors[$dev]:-}
    if [ -z "$minor" ]; then
      echo "Could not restore ${dev##*/}: its original GPU minor is unknown." >&2
      nodes_ok=0
      continue
    fi
    if [ -n "${restore_by_minor[$minor]:-}" ]; then
      echo "Could not establish a unique original GPU for minor $minor. Leaving rollback incomplete." >&2
      restore_by_minor=()
      nodes_ok=0
      break
    fi
    restore_by_minor[$minor]=$dev
  done
  for dev in "${prepared[@]}"; do
    [ ! -e "$dev" ] || draining_prepared[$dev]=1
  done
  # The old driver assigns the lowest free minor on each bind. Restore that
  # order and avoid assigning a missing or failed GPU's minor to another GPU.
  while IFS= read -r minor; do
    [ -n "$minor" ] || continue
    dev=${restore_by_minor[$minor]}
    if [ -e "$dev" ]; then
      # A preparation result applies to one binding, not to a PCI address.
      draining_prepared[$dev]=1
      nodes_ok=0
      continue
    fi
    unset 'draining_prepared[$dev]'
    bind_status=0
    restore_gpu_binding "$dev" "$minor" || bind_status=$?
    if [ "$bind_status" != 0 ]; then
      if [ "$bind_status" = 2 ]; then unverified_binding=1; fi
      nodes_ok=0
      break
    fi
  done < <(printf '%s\n' "${!restore_by_minor[@]}" | sort -n)
  for dev in "${!draining_prepared[@]}"; do
    [ -e "$dev" ] || continue
    echo "Prepared device ${dev##*/} remains bound or has a new binding. Its preparation could not be verified." >&2
    echo "The current binding may still be draining." >&2
    echo "Correct the rollback errors, stop GPU clients, and retry installation before using this device." >&2
    nodes_ok=0
  done
  # Report changes to a PF's VF count without altering surviving VFs.
  for dev in "${!saved_vf_counts[@]}"; do
    expected_vfs=${saved_vf_counts[$dev]}
    if ! actual_vfs=$(cat "$dev/sriov_numvfs" 2>/dev/null) || [ "$actual_vfs" != "$expected_vfs" ]; then
      echo "Incomplete rollback for ${dev##*/}: expected $expected_vfs enabled VFs. Verify its binding and VF configuration." >&2
      nodes_ok=0
    fi
  done
  # Initializing DRM with an empty hardware inventory can publish a fallback
  # device with the same GPU ID the PCI probe will use.
  if [ "$restore_drm" = "1" ]; then
    for dev in "${bound[@]}"; do
      [ -e "$dev" ] || continue
      minor=$(registered_minor "$dev" 2>/dev/null) || continue
      if [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
        have_registered_gpu=1
        break
      fi
    done
    if [ "$unverified_binding" = 1 ] ||
       { [ "${#saved_minors[@]}" -gt 0 ] && [ "$have_registered_gpu" = "0" ]; }; then
      echo "Leaving nvidia_rs_drm unloaded until a GPU binding is restored." >&2
      nodes_ok=0
    elif ! reload_module nvidia_rs_drm "${replacement_images[nvidia_rs_drm]}"; then
      echo "Could not reload nvidia_rs_drm while restoring the old driver." >&2
      nodes_ok=0
    fi
  fi
  # Direct insertion restores the saved module without pulling in another
  # PCI driver through modprobe dependency resolution.
  for ((i=${#stock_unload_attempts[@]}-1; i>=0; i--)); do
    grep -q "^${stock_unload_attempts[i]} " <<<"$loaded" && continue
    if [ -z "${stock_unload_images[i]}" ] ||
       ! reload_module "${stock_unload_attempts[i]}" "${stock_unload_images[i]}"; then
      echo "Could not reload ${stock_unload_attempts[i]} while restoring the old driver." >&2
      nodes_ok=0
    fi
  done
  for alias in "${alias_unmount_attempts[@]}"; do
    bdf=${alias_bdfs[$alias]:-}
    if [ -n "$bdf" ]; then
      dev=/sys/bus/pci/drivers/nvidia_rs/$bdf
      if [ "$dev" = "$preparing" ] || [ -n "${draining_prepared[$dev]:-}" ]; then
        echo "Leaving /dev/$alias unmounted until you verify a usable binding for $bdf." >&2
        report_saved_gpu_alias "$alias" "$bdf"
        nodes_ok=0
        continue
      fi
      if [ "$(registered_minor "$bdf" 2>/dev/null)" != "${alias#nvidia}" ]; then
        echo "Could not restore /dev/$alias: $bdf no longer has its original GPU minor." >&2
        report_saved_gpu_alias "$alias" "$bdf"
        nodes_ok=0
        continue
      fi
    fi
    if ! mounted_alias=$(sudo bash tools/bind_dev_nodes.sh --list-bound --only "$alias"); then
      echo "Could not verify the surviving mount at /dev/$alias. Rollback is incomplete." >&2
      nodes_ok=0
    elif [ -z "$mounted_alias" ]; then
      aliases_to_restore+=("$alias")
    fi
  done
  if [ "${#aliases_to_restore[@]}" -ne 0 ]; then
    if [ "$unverified_binding" = 1 ]; then
      echo "Leaving device aliases unmounted until the PCI binding is verified." >&2
      for alias in "${aliases_to_restore[@]}"; do
        report_saved_gpu_alias "$alias" "${alias_bdfs[$alias]:-}"
      done
    elif ! sudo bash tools/bind_dev_nodes.sh --bind --only "${aliases_to_restore[@]}"; then
      echo "Could not restore the previous /dev/nvidia device aliases." >&2
      nodes_ok=0
      for alias in "${aliases_to_restore[@]}"; do
        bdf=${alias_bdfs[$alias]:-}
        if mounted_alias=$(sudo bash tools/bind_dev_nodes.sh --list-bound --only "$alias") &&
           [ -z "$mounted_alias" ]; then
          report_saved_gpu_alias "$alias" "$bdf"
        fi
      done
    fi
  fi
  for name in "${!native_bdfs[@]}"; do
    bdf=${native_bdfs[$name]}
    if ! is_native_gpu_node "$name" || [ "$(registered_minor "$bdf" 2>/dev/null)" != "${name#nvidia}" ]; then
      echo "Could not verify /dev/$name: $bdf no longer has its original GPU minor or device node." >&2
      nodes_ok=0
    fi
  done
  for dev in "${!saved_drm_cards[@]}"; do
    if ! has_drm_card "$dev"; then
      echo "Could not restore the DRM device for ${dev##*/}. Check the driver's registration log." >&2
      nodes_ok=0
    fi
  done
  if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ] && [ "$nodes_ok" = "1" ]; then
    if ! sudo systemctl start nvidia-persistenced; then
      echo "Could not restart nvidia-persistenced after restoring the device nodes. Check systemctl status nvidia-persistenced." >&2
    fi
  elif [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
    echo "Leaving nvidia-persistenced stopped until the device nodes are restored." >&2
  fi
}
if ! alias_list=$(sudo bash tools/bind_dev_nodes.sh --list-bound); then
  echo "ABORT: could not snapshot the /dev/nvidia device aliases." >&2
  exit 1
fi
aliases=()
if [ -n "$alias_list" ]; then
  mapfile -t aliases <<<"$alias_list"
  if ! sudo bash tools/bind_dev_nodes.sh --check-bind --only "${aliases[@]}"; then
    echo "ABORT: could not verify rollback restoration of the mounted /dev/nvidia aliases." >&2
    exit 1
  fi
fi
declare -A minor_devices=()
for dev in "${bound[@]}"; do
  [ -e "$dev" ] || continue
  if ! minor=$(registered_minor "$dev" 2>/dev/null) || ! [[ "$minor" =~ ^(0|[1-9][0-9]*)$ ]]; then
    echo "ABORT: could not save the original GPU minor for ${dev##*/}." >&2
    exit 1
  fi
  if [ -n "${minor_devices[$minor]:-}" ]; then
    echo "ABORT: multiple bound GPUs claim minor $minor." >&2
    exit 1
  fi
  minor_devices[$minor]=$dev
  saved_minors[$dev]=$minor
  if [ -e "$dev/sriov_numvfs" ]; then
    if ! read -r num_vfs < "$dev/sriov_numvfs" || ! [[ "$num_vfs" =~ ^(0|[1-9][0-9]*)$ ]]; then
      echo "ABORT: could not save the enabled VF count for ${dev##*/}." >&2
      exit 1
    fi
    saved_vf_counts[$dev]=$num_vfs
  fi
  name=nvidia$minor
  if is_native_gpu_node "$name"; then
    native_bdfs[$name]=${dev##*/}
  fi
done
# All bound devices may be detached, leaving a first-free allocator at minor 0.
for ((minor=0; minor<${#saved_minors[@]}; minor++)); do
  if [ -z "${minor_devices[$minor]:-}" ]; then
    echo "ABORT: GPU minor $minor is vacant, so rollback cannot restore the original minor assignments." >&2
    exit 1
  fi
done
for alias in "${aliases[@]}"; do
  case "$alias" in
    nvidia[0-9]*)
      dev=${minor_devices[${alias#nvidia}]:-}
      if [ -z "$dev" ]; then
        echo "ABORT: could not verify the PCI device behind /dev/$alias." >&2
        exit 1
      fi
      alias_bdfs[$alias]=${dev##*/} ;;
  esac
done
stock_companions=(nvidia_drm nvidia_modeset nvidia_uvm)
if [ "$UNLOAD_STOCK" = "1" ]; then
  module_list=$(lsmod)
  for m in "${stock_companions[@]}"; do
    grep -q "^$m " <<<"$module_list" || continue
    if ! image=$(matching_module_image "$m"); then
      if grep -q '^nvidia_rs ' <<<"$module_list"; then
        echo "ABORT: no matching rollback image for loaded $m. Restore its module file or use UNLOAD_STOCK=0." >&2
        exit 1
      fi
      echo "WARN: no matching rollback image for loaded $m. Leaving it loaded; reboot to finish the driver switch." >&2
      continue
    fi
    if ! snapshot_module_args "$m"; then
      if grep -q '^nvidia_rs ' <<<"$module_list"; then
        echo "ABORT: cannot save parameters for loaded $m. Restore access or use UNLOAD_STOCK=0." >&2
        exit 1
      fi
      echo "WARN: cannot save parameters for loaded $m. Leaving it loaded; reboot to finish the driver switch." >&2
      continue
    fi
    stock_images[$m]=$image
  done
fi
replacement_companions=(nvidia_rs_drm nvidia_rs_modeset nvidia_rs_peermem nvidia_rs_modeset_bridge nvidia_rs_uvm_bridge)
module_list=$(lsmod)
for m in "${replacement_companions[@]}"; do
  if grep -q "^$m " <<<"$module_list"; then
    if ! image=$(matching_module_image "$m"); then
      echo "ABORT: no matching rollback image for loaded $m. Restore its indexed module file or unload it before retrying." >&2
      exit 1
    fi
    replacement_images[$m]=$image
    snapshot_module_args "$m" || exit 1
  fi
done
if [ -n "${replacement_images[nvidia_rs_drm]:-}" ]; then
  for dev in "${bound[@]}"; do
    if has_drm_card "$dev"; then
      saved_drm_cards[$dev]=1
    fi
  done
fi
restore_persistence_before_teardown() {
  [ "$PERSISTENCED_WAS_ACTIVE" = 1 ] || return 0
  local state
  if [ "$persistence_stop_returned" = 1 ] &&
     state=$(systemctl show -p ActiveState --value nvidia-persistenced 2>/dev/null); then
    case "$state" in
      active) return 0 ;;
      inactive|failed)
        if ! sudo systemctl start nvidia-persistenced; then
          echo "Could not restart nvidia-persistenced. Check systemctl status nvidia-persistenced." >&2
        fi
        return ;;
    esac
  fi
  echo "nvidia-persistenced was active before installation." >&2
  echo "Wait for any stop job to finish, then check the service and restore it before retrying." >&2
}
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  if ! persistence_state=$(systemctl show -p ActiveState --value nvidia-persistenced); then
    echo "ABORT: cannot read the nvidia-persistenced state before device teardown." >&2
    exit 1
  fi
  case "$persistence_state" in
    inactive|failed) ;;
    active)
      # The shared unit does not identify which driver its clients use.
      if [ "${PERSISTENCE_POLICY:-}" = stock-only ]; then
        if [ "$UNLOAD_STOCK" != 0 ] ||
           [ "$BIND_DEV_NODES" != 0 ] || [ "$CONFIGURE_MODPROBE" != 0 ] ||
           [ "${#aliases[@]}" != 0 ]; then
          echo "ABORT: PERSISTENCE_POLICY=stock-only requires UNLOAD_STOCK=0 BIND_DEV_NODES=0 CONFIGURE_MODPROBE=0 and no nvdriver aliases." >&2
          exit 1
        fi
      elif [ "${PERSISTENCE_POLICY:-}" = stop ] ||
           { [ "$UNLOAD_STOCK" = 1 ] && [ -z "${PERSISTENCE_POLICY:-}" ]; }; then
        persistence_stop_returned=0
        trap 'restore_persistence_before_teardown; clear_rollback_images; finish_install_policy_on_error' EXIT
        PERSISTENCED_WAS_ACTIVE=1
        if sudo timeout -k 5 30 systemctl stop nvidia-persistenced; then
          persistence_stop_returned=1
        fi
        if [ "$persistence_stop_returned" != 1 ] ||
           ! persistence_state=$(systemctl show -p ActiveState --value nvidia-persistenced) ||
           [[ "$persistence_state" != inactive && "$persistence_state" != failed ]]; then
          echo "ABORT: cannot confirm nvidia-persistenced stopped." >&2
          exit 1
        fi
      else
        echo "ABORT: nvidia-persistenced is active. Set PERSISTENCE_POLICY=stop to allow a stop or stock-only if it serves only stock GPUs." >&2
        exit 1
      fi ;;
    *)
      echo "ABORT: nvidia-persistenced is in state '$persistence_state'. Wait for it to settle before retrying." >&2
      exit 1 ;;
  esac
fi
echo "== unload =="
sudo systemctl stop nvdriver-tune.service 2>/dev/null || true
# An interrupted GP107 preparation can still own live DMA. Leave its binding
# intact for a subsequent retry.
trap 'restore_prepared_devices; clear_rollback_images; finish_install_policy_on_error' EXIT
# Drop the aliases before preparing any GPU. Rollback may rebind a prepared
# device, and a surviving bind mount would still pin its old misc node.
for alias in "${aliases[@]}"; do
  alias_unmount_attempts+=("$alias")
  if ! sudo umount "/dev/$alias"; then
    echo "ABORT: could not unmount /dev/$alias." >&2
    exit 1
  fi
done
for dev in "${bound[@]}"; do
  prepare=$dev/prepare_remove
  [ -e "$prepare" ] || continue
  # The driver link identifies the binding. Its PCI device target can survive
  # an unbind and rebind at the same address.
  if ! binding=$(stat -c '%d:%i' -- "$dev"); then
    echo "Could not identify the binding for ${dev##*/}. Retry installation." >&2
    exit 1
  fi
  preparing=$dev
  printf '1\n' | sudo tee "$prepare" >/dev/null || exit 1
  prepared+=("$preparing")
  preparing=
  # Detach this GPU before preparing the next. Rollback can stop rebinding
  # after a failed probe, so later prepared GPUs must already be detached.
  bdf=${dev##*/}
  driver=${dev%/*}
  if ! current_binding=$(stat -c '%d:%i' -- "$dev") || [ "$current_binding" != "$binding" ]; then
    echo "PCI binding changed after removal preparation for $bdf. Retry installation." >&2
    exit 1
  fi
  # Concurrent install, reload or manual rebind is unsupported. A userspace
  # check alone cannot exclude a same-driver rebind before unbind. The
  # driver quiesces the binding it actually detaches, so DMA safety does
  # not depend on having prepared that same binding.
  if ! printf '%s\n' "$bdf" | sudo tee "$driver/unbind" >/dev/null || [ -e "$dev" ]; then
    echo "Could not unbind prepared device $bdf. Rolling back removal preparation." >&2
    exit 1
  fi
done
for dev in "${bound[@]}"; do
  [ -e "$dev" ] || continue
  [ ! -e "$dev/prepare_remove" ] || continue
  legacy_unbind_attempts+=("$dev")
  printf '%s\n' "${dev##*/}" | sudo tee "${dev%/*}/unbind" >/dev/null 2>&1 || true
done
for dev in /sys/bus/pci/drivers/nvidia_rs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do
  [ -e "$dev" ] || continue
  [ -e "$dev/prepare_remove" ] || continue
  echo "A device requiring removal preparation is still bound at $dev. Retry installation." >&2
  exit 1
done
unload_stock_module() {
  local module=$1
  if sudo rmmod "$module" 2>/dev/null; then
    return 0
  fi
  if [ "$CONFIGURE_MODPROBE" = "1" ]; then
    echo "WARN: stock $module is still pinned; modprobe blacklist will keep it out after reboot." >&2
  else
    echo "WARN: stock $module is still pinned; CONFIGURE_MODPROBE=0, so configure a modprobe blacklist separately to keep it out after reboot." >&2
  fi
  return 1
}
if [ "$UNLOAD_STOCK" = "1" ]; then
  # These consumers can hold the nvdriver bridge modules even when stock
  # nvidia is absent. Keep their previous unload order.
  for m in "${stock_companions[@]}"; do
    [ -n "${stock_images[$m]:-}" ] || continue
    stock_unload_attempts+=("$m")
    stock_unload_images+=("${stock_images[$m]}")
    unload_stock_module "$m" || true
  done
else
  echo "Keeping stock NVIDIA modules loaded (UNLOAD_STOCK=0 / side-by-side mode)."
fi
for m in "${replacement_companions[@]}" nvidia_rs; do
  # A short-circuiting grep can give lsmod SIGPIPE under pipefail.
  module_list=$(lsmod)
  if grep -q "^$m " <<<"$module_list"; then
    if [ "$m" = nvidia_rs ]; then
      core_removal_pending=1
      sudo rmmod "$m"
      trap 'clear_rollback_images; finish_install_policy_on_error' EXIT
    else
      if [ -z "${replacement_images[$m]:-}" ]; then
        echo "ABORT: $m loaded after rollback preparation. Retry installation." >&2
        exit 1
      fi
      # Refresh the writable modeset allocation limit after GPU preparation.
      if [ "$m" = nvidia_rs_modeset ]; then
        snapshot_module_args "$m" || exit 1
      fi
      module_unload_attempts+=("$m")
      sudo rmmod "$m"
    fi
  fi
done
module_list=$(lsmod)
if grep -q '^nvidia_rs ' <<<"$module_list"; then
  echo "ABORT: nvidia_rs is still loaded (something holds /dev/nvidia*). Stop GPU users and rerun." >&2
  echo "       sudo fuser -v /dev/nvidia*" >&2
  exit 1
fi
clear_rollback_images
trap release_policy_lock EXIT

# Leave the stock PCI driver loaded until the replacement driver is gone.
if [ "$UNLOAD_STOCK" = "1" ]; then
  module_list=$(lsmod)
  if grep -q '^nvidia ' <<<"$module_list"; then
    unload_stock_module nvidia || true
  fi
fi

if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then
  nvdriver_finish_udev commit
fi

echo "== install =="
# GP107 packs are deterministic outputs of the authenticated 580.178.04
# source object. Check the entire pack, including when no manifest was staged.
firmware_pack_ready() {
  local pack=$1 name=${2:-${1##*/}} digest
  [ -f "$pack" ] && [ -s "$pack" ] || return 1
  case "$name" in
    gp107-acr.fw) digest=c2384e47382b3cd0ea79abdc48c555c1d737574057c04ab0cb317c98057aa5d8 ;;
    gp107-pmu.fw) digest=a5c3d2106e2391b9ba83e73968d5c8a11792b73313927d07658142893ea4de4a ;;
    gp107-nvenc.fw) digest=c51e497a669a31e97a96d69b0901418d6c9a3771f623a5af4281cbf69805eed8 ;;
    *) return 0 ;;
  esac
  printf '%s  %s\n' "$digest" "$pack" | sha256sum --check --status -
}
# Auto-extract packed pre-GSP firmware (GV100 / Maxwell / Pascal) from the local
# 580.178.04 nv-kernel.o_binary when present, so first-open bring-up works out of the box.
if [ "$EXTRACT_FIRMWARE" = "1" ] && [ -f tools/extract_gv100_firmware.py ]; then
  pre_gsp_dir=target/firmware/nvidia-rs/580.178.04
  pre_gsp_families=(gv100 gm20x gp100 gp10x gp104-runtime gp107-acr gp107-pmu gp107-nvenc)
  declare -A tried_objects=()
  for cand in \
    /usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary \
    /usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary \
    /usr/src/nvidia*/nvidia/nv-kernel.o_binary; do
    [ -r "$cand" ] && [ -z "${tried_objects[$cand]:-}" ] || continue
    tried_objects[$cand]=1
    staged=0
    for family in "${pre_gsp_families[@]}"; do
      if firmware_pack_ready "$pre_gsp_dir/$family.fw"; then
        staged=$((staged + 1))
      fi
    done
    [ "$staged" -lt "${#pre_gsp_families[@]}" ] || break
    if [ "$staged" -eq 0 ]; then
      echo "Extracting pre-GSP firmware (all) from $cand ..."
      if python3 tools/extract_gv100_firmware.py --rm-object "$cand" --family all; then
        continue
      elif [ "$?" = 3 ]; then
        # The extractor could not read or authenticate the source object.
        continue
      fi
      echo "WARN: bulk pre-GSP firmware extraction from $cand failed; retrying the missing packs." >&2
    fi
    for family in "${pre_gsp_families[@]}"; do
      firmware_pack_ready "$pre_gsp_dir/$family.fw" && continue
      case "$family" in
        gp107-*) selection=("--$family") ;;
        *) selection=(--family "$family") ;;
      esac
      echo "Extracting pre-GSP firmware ($family) from $cand ..."
      if python3 tools/extract_gv100_firmware.py --rm-object "$cand" "${selection[@]}"; then
        continue
      elif [ "$?" = 3 ]; then
        break
      fi
      echo "WARN: pre-GSP firmware extraction ($family) from $cand failed; continuing." >&2
    done
  done
fi
# Install any extracted ROM/firmware packs (tools/extract_gv100_firmware.py writes
# under target/firmware) so first-open PMU/SEC2 bring-up finds them.
optional_packs=()
if [ -d target/firmware/nvidia-rs ]; then
  for fw in target/firmware/nvidia-rs/*/*.fw; do
    [ -f "$fw" ] && [ -s "$fw" ] || continue
    case "${fw##*/}" in
      gp107-acr.fw|gp107-pmu.fw|gp107-nvenc.fw) optional_packs+=("$fw") ;;
      *)
        dest="/lib/firmware/${fw#target/firmware/}"
        sudo install -d -m 0755 "${dest%/*}"
        sudo install -m 0644 "$fw" "$dest" ;;
    esac
  done
fi
# Copy GSP firmware blobs into /lib/firmware/nvidia/<ver>/ if found under /usr/src/nvidia*
# and not already installed.
for fwdir in /usr/src/nvidia*/firmware; do
  [ -d "$fwdir" ] || continue
  for gsp in "$fwdir"/gsp_*.bin; do
    [ -r "$gsp" ] || continue
    ver=$(basename "$(dirname "$fwdir")" | sed -E 's/^nvidia(-srv)?-//')
    if [ -n "$ver" ] && [ ! -f "/lib/firmware/nvidia/$ver/$(basename "$gsp")" ]; then
      sudo install -d -m 0755 "/lib/firmware/nvidia/$ver"
      sudo install -m 0644 "$gsp" "/lib/firmware/nvidia/$ver/$(basename "$gsp")"
    fi
  done
done
# Warn early when a host has non-580 stock GSP firmware (e.g. 595/620) but lacks the
# 580.178.04 / 580.196.07 GSP-RM image its GPUs load by default (#501): gsp_tu10x.bin on
# Turing and GA100, gsp_ga10x.bin on every later GPU, none before Turing.
# install.sh also runs without the desktop tools. Match nv_rs_gsp_image_present
# in tools/desktop_release.sh, including GA100's 580.178.04-only Booters.
need_tu=0 need_ga=0 ga100=0
for d in /sys/bus/pci/devices/*; do
  [[ -r $d/vendor && -r $d/class && -r $d/device ]] || continue
  [[ $(<"$d/vendor") == 0x10de && $(<"$d/class") == 0x03* ]] || continue
  case $(<"$d/device") in
    0x20[89a-f]?) need_tu=1 ga100=1 ;;
    0x1[ef]??|0x2[01]??) need_tu=1 ;;
    0x2[2-9a-f]??|0x[3-9a-f]???) need_ga=1 ;;
  esac
done
for gsp in gsp_tu10x.bin gsp_ga10x.bin; do
  if [[ $gsp == gsp_tu10x.bin ]]; then
    (( need_tu )) || continue
  else
    (( need_ga )) || continue
  fi
  for store in /lib/firmware/nvidia /lib/firmware/nvdriver; do
    [[ -f $store/580.178.04/$gsp ]] && continue 2
    [[ $gsp == gsp_tu10x.bin && $ga100 == 1 ]] && continue
    [[ -f $store/580.196.07/$gsp ]] && continue 2
  done
  for other_gsp in /lib/firmware/nvidia/*/"$gsp"; do
    [[ -f $other_gsp ]] || continue
    echo "WARN: /lib/firmware/nvidia/580.178.04/$gsp not found (only found $other_gsp)." >&2
    echo "      Do NOT copy a 595/620 blob into 580.178.04/; extract the genuine 580.178.04 $gsp" >&2
    echo "      from NVIDIA-Linux-x86_64-580.178.04.run." >&2
    break
  done
done
# Detect NVIDIA userspace library version mismatch early to prevent black screens on reboot (#1473).
detect_nv_lib_version() {
  local base="$1" soname="$2" lib target cand ver
  # Prefer the active SONAME symlink target (e.g. libcuda.so.1 -> libcuda.so.580.178.04)
  # so coexisting versions resolve to whichever library is actually active.
  for lib in \
    "/usr/lib/x86_64-linux-gnu/$soname" \
    "/usr/lib64/$soname" \
    "/usr/lib/$soname"; do
    [ -e "$lib" ] || continue
    target=$(readlink -f "$lib" 2>/dev/null || true)
    cand=$(basename "${target:-$lib}")
    ver=${cand#*.so.}
    if [[ "$ver" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]]; then
      printf '%s\n' "$ver"
      return 0
    fi
  done
  for lib in \
    /usr/lib/x86_64-linux-gnu/"${base}".so.*.* \
    /usr/lib64/"${base}".so.*.* \
    /usr/lib/"${base}".so.*.*; do
    [ -e "$lib" ] || continue
    cand=$(basename "$lib")
    ver=${cand#*.so.}
    if [[ "$ver" =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]]; then
      printf '%s\n' "$ver"
      return 0
    fi
  done
}
check_userspace_version_mismatch() {
  local cuda_ver="" glx_ver="" ver configured_ver="" major="" any_unsupported=0
  cuda_ver=$(detect_nv_lib_version libcuda libcuda.so.1 || true)
  glx_ver=$(detect_nv_lib_version libGLX_nvidia libGLX_nvidia.so.0 || true)
  if [ -z "$cuda_ver" ] && [ -z "$glx_ver" ]; then
    return 0
  fi
  if [ -n "$cuda_ver" ] && [ -n "$glx_ver" ] && [ "$cuda_ver" != "$glx_ver" ]; then
    echo "WARN: installed NVIDIA userspace libraries disagree: libcuda=$cuda_ver vs libGLX_nvidia=$glx_ver (#1473)." >&2
    echo "      Align both packages to the same supported version (580/615/620/621) before rebooting." >&2
  fi
  if [[ "$MODPROBE_ARGS" =~ driver_version=([^[:space:]]+) ]]; then
    configured_ver="${BASH_REMATCH[1]}"
  fi
  for ver in "$cuda_ver" "$glx_ver"; do
    [ -n "$ver" ] || continue
    major="${ver%%.*}"
    if [ "$major" != "580" ] && [ "$major" != "615" ] && [ "$major" != "620" ] && [ "$major" != "621" ]; then
      any_unsupported=1
      echo "WARN: installed NVIDIA userspace ($ver) is outside supported nvdriver profiles (580/615/620/621, #1473)." >&2
      echo "      Install matching 580.178.04 / 580.196.07 / 620.x userspace and pin it (e.g. apt-mark hold / pacman IgnorePkg)." >&2
    elif [ -n "$configured_ver" ] && [ "$configured_ver" != "auto" ] && [ "$configured_ver" != "$ver" ]; then
      echo "WARN: installed NVIDIA userspace ($ver) does not match configured driver_version=$configured_ver (#1473)." >&2
      echo "      A version mismatch can cause a black screen on reboot. Either pass" >&2
      echo "      MODPROBE_ARGS=\"driver_version=$ver ...\" or align/pin your NVIDIA userspace package." >&2
    fi
  done
  if [ "$any_unsupported" = "0" ]; then
    echo "Detected NVIDIA userspace libraries: libcuda=${cuda_ver:-none} libGLX_nvidia=${glx_ver:-none}"
  fi
}
check_userspace_version_mismatch
# The Linux firmware package supplies GP107's graphics initialization lists.
firmware_config=
for config in "/boot/config-$KREL" "/lib/modules/$KREL/build/.config" /proc/config.gz; do
  if [[ "$config" == /proc/config.gz && "$KREL" != "$RUNNING_KREL" ]]; then
    continue
  fi
  [ -r "$config" ] || continue
  if [[ "$config" == *.gz ]]; then
    firmware_config=$(gzip -dc -- "$config") || continue
  else
    firmware_config=$(<"$config") || continue
  fi
  break
done
firmware_roots=()
firmware_path_param=/sys/module/firmware_class/parameters/path
if [[ "$KREL" == "$RUNNING_KREL" && -r "$firmware_path_param" ]]; then
  # Preserve newlines from the sysfs value until the kernel's path rule is applied.
  if firmware_path=$(cat -- "$firmware_path_param" && printf .); then
    firmware_path=${firmware_path%.}
    firmware_path=${firmware_path%$'\n'}
    if [[ -n "$firmware_path" ]]; then
      firmware_path=${firmware_path%%$'\n'*}
      # The kernel looks up even relative firmware paths from init's root.
      [[ "$firmware_path" = /* ]] || firmware_path="/$firmware_path"
      firmware_roots+=("$firmware_path")
    fi
  else
    echo "WARN: could not read the custom firmware path from $firmware_path_param; using default firmware roots." >&2
  fi
fi
firmware_roots+=("/lib/firmware/updates/$KREL" /lib/firmware/updates "/lib/firmware/$KREL" /lib/firmware)
firmware_path_lookup() {
  # Shell file tests also fail when a parent directory cannot be searched.
  timeout 5s python3 -I - "$1" 2>/dev/null <<'PY'
import os
import sys

try:
    os.stat(sys.argv[1])
except FileNotFoundError:
    sys.exit(0)
except NotADirectoryError:
    sys.exit(2)
sys.exit(1)
PY
}
usable_firmware_file() {
  [ -f "$1" ] && [ -s "$1" ]
}
gr_rows_fit() {
  local size=$1 row_bytes=$2
  # This checks the size bound for 1 to 4096 GP107 graphics records.
  (( size >= row_bytes && size <= 4096 * row_bytes && size % row_bytes == 0 ))
}
zstd_gr_bytes() {
  local path=$1 decoded bytes decoder reader
  decoded=$(
    timeout 5s zstd -dcq -M64MB -- "$path" 2>/dev/null | wc -c
    printf '%s %s\n' "${PIPESTATUS[@]}"
  )
  bytes=${decoded%$'\n'*}
  read -r decoder reader <<<"${decoded##*$'\n'}"
  [[ "$bytes" =~ ^[0-9]+$ && "$decoder" = 0 && "$reader" = 0 ]] || return 1
  printf '%s\n' "$bytes"
}
xz_gr_bytes() {
  local path=$1 decoded decoder reader bytes
  decoded=$({
    LC_ALL=C XZ_DEFAULTS= XZ_OPT= timeout 5s xz -dc --single-stream --memlimit-decompress=64MiB <"$path" |
      wc -c
    printf '%s %s\n' "${PIPESTATUS[@]}"
  } 2>&1)
  read -r decoder reader <<<"${decoded##*$'\n'}"
  decoded=${decoded%$'\n'*}
  bytes=${decoded##*$'\n'}
  case "$decoder" in
    0)
      [[ "$bytes" =~ ^[0-9]+$ && "$reader" = 0 ]] || return 1 ;;
    1)
      # xz uses this exit code for I/O and resource errors as well as corruption.
      case $'\n'"$decoded"$'\n' in
        *$'\nxz: (stdin): Compressed data is corrupt\n'*) return 2 ;;
      esac
      return 1 ;;
    *) return 1 ;;
  esac
  printf '%s\n' "$bytes"
}
zstd_firmware_content_size() {
  local path=$1 header descriptor single_segment size_flag size_bytes offset i size=0
  local -a bytes
  header=$(od -An -v -w18 -N18 -tu1 -- "$path") || return 1
  read -r -a bytes <<<"$header"
  [[ "${bytes[*]:0:4}" == '40 181 47 253' && "${#bytes[@]}" -ge 5 ]] || return 1
  descriptor=${bytes[4]}
  single_segment=$(((descriptor >> 5) & 1))
  size_flag=$((descriptor >> 6))
  (( single_segment || size_flag )) || return 1
  size_bytes=$((1 << size_flag))
  offset=$((5 + (1 - single_segment)))
  # The dictionary-ID flag selects a 0, 1, 2 or 4-byte field.
  if (( descriptor & 3 )); then
    offset=$((offset + (1 << ((descriptor & 3) - 1))))
  fi
  (( ${#bytes[@]} >= offset + size_bytes )) || return 1
  # An unsigned 8-byte size outside Bash's signed range is also too large
  # for the kernel to allocate. Keep all other capacities for the decode check.
  if (( size_bytes == 8 && bytes[offset + 7] >= 128 )); then
    return 1
  fi
  for ((i=offset + size_bytes - 1; i>=offset; i--)); do
    size=$((size * 256 + bytes[i]))
  done
  if (( size_bytes == 2 )); then
    size=$((size + 256))
  fi
  printf '%s\n' "$size"
}
first_xz_stream_listing() {
  # xz --list validates the entire container. Recover the first stream's
  # metadata when trailing bytes prevent listing the original file.
  LC_ALL=C XZ_DEFAULTS= XZ_OPT= timeout 5s python3 -I - "$1" "$2" <<'PYXZ'
import lzma
import signal
import subprocess
import sys
import tempfile

def stop(*_):
    sys.exit(1)

signal.signal(signal.SIGTERM, stop)
limit = 64 * 1024 * 1024
decoder = lzma.LZMADecompressor(format=lzma.FORMAT_XZ, memlimit=limit)
remaining_input = limit
remaining_output = int(sys.argv[2])
with open(sys.argv[1], "rb") as source, tempfile.NamedTemporaryFile(suffix=".xz") as prefix:
    while not decoder.eof:
        if remaining_input == 0:
            sys.exit(1)
        chunk = source.read(min(65536, remaining_input))
        if not chunk:
            # Distinguish a complete read of an incomplete stream from a limit or I/O failure.
            sys.exit(3)
        remaining_input -= len(chunk)
        try:
            remaining_output -= len(decoder.decompress(chunk, max_length=remaining_output))
        except lzma.LZMAError as error:
            # FORMAT_XZ rejects a bad stream signature before checking the payload.
            rejected = str(error) in ("Corrupt input data", "Input format not supported by decoder")
            sys.exit(4 if rejected else 1)
        if remaining_output == 0:
            sys.exit(1)
        prefix.write(chunk[:len(chunk) - len(decoder.unused_data)])
    prefix.flush()
    sys.exit(subprocess.run(["xz", "--robot", "--list", "-vv", "--", prefix.name]).returncode)
PYXZ
}
kernel_xz_firmware_issue() {
  local listing
  listing=$(LC_ALL=C XZ_DEFAULTS= XZ_OPT= timeout 5s xz --robot --list -vv -- "$1" 2>/dev/null) ||
    listing=$(first_xz_stream_listing "$1" "$2" 2>/dev/null) || {
    case $? in
      3) printf '%s\n' 'truncated XZ stream' ;;
      4) printf '%s\n' 'corrupt XZ payload' ;;
      *) printf '%s\n' unknown ;;
    esac
    return
  }
  awk -F '\t' -v bcj="$xz_bcj_filters" '
    $1 == "stream" && $2 == 1 { check = $9 }
    $1 == "block" && $2 == 1 {
      if ($16 ~ /(^| )--delta([= ]|$)/) unsupported = 1
      else if ($16 !~ /^--lzma2(=[^ ]+)?$/) {
        count = split($16, filters, " ")
        if (count != 2 || filters[2] !~ /^--lzma2(=[^ ]+)?$/ ||
            index(bcj, " " filters[1] " ") == 0) unknown = 1
      }
    }
    END {
      if (check == "CRC64" || check == "SHA-256") print "unsupported XZ integrity check"
      else if (unsupported) print "unsupported XZ filter"
      else if (unknown || (check != "None" && check != "CRC32")) print "unknown"
    }' <<<"$listing"
}
xz_bcj_filters=" "
for filter in X86 POWERPC IA64 ARM ARMTHUMB ARM64 SPARC RISCV; do
  if grep -qx "CONFIG_XZ_DEC_$filter=y" <<<"$firmware_config"; then
    xz_bcj_filters+="--${filter,,} "
  fi
done
firmware_suffixes=("")
if grep -qx 'CONFIG_FW_LOADER_COMPRESS_ZSTD=y' <<<"$firmware_config"; then
  firmware_suffixes+=(.zst)
fi
if grep -Eqx 'CONFIG_FW_LOADER_COMPRESS(_XZ)?=y' <<<"$firmware_config" &&
   ! grep -q '^# CONFIG_FW_LOADER_COMPRESS_XZ is not set$' <<<"$firmware_config"; then
  firmware_suffixes+=(.xz)
fi
for dev in /sys/bus/pci/devices/*; do
  [ -r "$dev/vendor" ] && [ -r "$dev/device" ] || continue
  [ "$(<"$dev/vendor")" = "0x10de" ] || continue
  case "$(<"$dev/device")" in
    0x1c[89a-f][0-9a-f]) ;;
    *) continue ;;
  esac
  echo "== check GP107 graphics firmware payload sizes (record contents are validated by the driver) =="
  for asset in sw_nonctx.bin sw_ctx.bin sw_bundle_init.bin sw_method_init.bin; do
    selected=
    plain_rejected=0
    zstd_result=missing
    row_bytes=8
    [[ "$asset" != sw_ctx.bin ]] || row_bytes=12
    limit=$((4096 * row_bytes + 1))
    # The loader searches every root for plain files, then for Zstd, then XZ.
    for suffix in "${firmware_suffixes[@]}"; do
      # request_firmware advances to another suffix only after ENOENT.
      if [ -n "$suffix" ] && (( plain_rejected )); then
        echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. The final uncompressed copy is unusable and the kernel may skip compressed firmware." >&2
        continue 2
      fi
      if [ "$suffix" = .xz ]; then
        case "$zstd_result" in
          rejected)
            echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. The final Zstd copy was rejected, so the kernel will not try XZ." >&2
            continue 2 ;;
          unchecked)
            echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. Could not verify the final Zstd copy or whether the kernel can fall back to XZ." >&2
            continue 2 ;;
        esac
      fi
      for fwroot in "${firmware_roots[@]}"; do
        path="$fwroot/nvidia/gp107/gr/$asset$suffix"
        case "$suffix" in
          "") plain_rejected=0 ;;
          .zst) zstd_result=missing ;;
        esac
        if [ ! -e "$path" ]; then
          lookup=0
          firmware_path_lookup "$path" || lookup=$?
          case "$lookup" in
            0) continue ;;
            2)
              case "$suffix" in
                "") plain_rejected=1 ;;
                .zst) zstd_result=rejected ;;
              esac
              continue ;;
          esac
        fi
        if [ ! -r "$path" ]; then
          echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. Could not verify firmware selection because the installer cannot read $path." >&2
          continue 3
        fi
        if [ -f "$path" ]; then
          if ! size=$(stat -Lc '%s' -- "$path"); then
            echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. Could not verify the size of $path." >&2
            continue 3
          fi
          # The firmware loader uses INT_MAX for the raw read, even when it
          # will decompress the file afterward.
          if (( size > 2147483647 )); then
            echo "WARN: Skipping $path: exceeds the kernel firmware read limit." >&2
            case "$suffix" in
              "") plain_rejected=1 ;;
              .zst) zstd_result=rejected ;;
            esac
            continue
          fi
        fi
        if [ -z "$suffix" ]; then
          if ! usable_firmware_file "$path"; then
            echo "WARN: Skipping $path: empty or not a regular file." >&2
            plain_rejected=1
            continue
          fi
        elif [ "$suffix" = .zst ]; then
          if ! usable_firmware_file "$path" || ! frame_size=$(zstd_firmware_content_size "$path"); then
            echo "WARN: Skipping $path: invalid header or no declared Zstd frame content size." >&2
            zstd_result=rejected
            continue
          fi
          if ! size=$(zstd_gr_bytes "$path"); then
            echo "WARN: the target kernel supports $suffix firmware, but could not check the decoded contents of $path." >&2
            # The kernel retries later roots after a decode error. A userspace
            # decode failure alone cannot establish whether the kernel rejects it.
            zstd_result=unchecked
            continue
          fi
          if (( size > frame_size )); then
            echo "WARN: Skipping $path: decoded payload exceeds the first Zstd frame content size." >&2
            zstd_result=rejected
            continue
          fi
        else
          usable_firmware_file "$path" || continue
        fi
        if [ "$suffix" = .xz ]; then
          xz_issue=$(kernel_xz_firmware_issue "$path" "$limit") || xz_issue=unknown
          case "$xz_issue" in
            unknown)
              echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. Could not verify XZ decoder compatibility for $path." >&2
              continue 3 ;;
            "") ;;
            *)
              echo "WARN: Skipping $path: $xz_issue." >&2
              continue ;;
          esac
          decode=0
          size=$(xz_gr_bytes "$path") || decode=$?
          case "$decode" in
            0) ;;
            2)
              echo "WARN: Skipping $path: corrupt XZ payload." >&2
              continue ;;
            *)
              echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset. The installer could not check the decoded contents of $path." >&2
              continue 3 ;;
          esac
        fi
        selected=$path
        break 2
      done
    done
    if [ -n "$selected" ]; then
      if ! gr_rows_fit "$size" "$row_bytes"; then
        echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset with complete records. Selected file $selected has an invalid payload size." >&2
      fi
    else
      echo "WARN: GP107 CUDA needs nvidia/gp107/gr/$asset in a format supported by the target kernel." >&2
      if [ -z "$firmware_config" ]; then
        echo "WARN: could not verify compressed firmware support for $KREL." >&2
      fi
    fi
  done
  break
done
sudo install -d -m 0755 "$INSTALL_DIR"
for ko in "${KO_FILES[@]}"; do
  sudo install -m 0644 "$ko" "$INSTALL_DIR/"
done
sudo depmod -a "$KREL"

# Module options are the same in both modes; only the file that carries them differs.
nvdriver_modprobe_options() {
  printf 'options nvidia_rs %s\n' "$MODPROBE_ARGS"
  if [ "$LOAD_DESKTOP_KMS" = "1" ] && [ "$HAS_DRM_KO" = "1" ]; then
    echo "options nvidia_rs_drm modeset=1"
  fi
}

if [ "$CONFIGURE_MODPROBE" = "1" ]; then
  echo "== configure modprobe & autoload (AUTOLOAD=$AUTOLOAD) =="
  if [ "$AUTOLOAD" = "1" ]; then
    {
      cat <<'EOF'
# Managed by nvdriver ./install.sh (set CONFIGURE_MODPROBE=0 to opt out)
blacklist nouveau
blacklist nvidia
blacklist nvidia_drm
blacklist nvidia_modeset
blacklist nvidia_uvm
install nvidia /bin/false
install nvidia_drm /bin/false
install nvidia_modeset /bin/false
install nvidia_uvm /bin/false
alias char-major-195-* nvidia_rs
EOF
      nvdriver_modprobe_options
    } | sudo tee /etc/modprobe.d/nvdriver.conf >/dev/null
    {
      echo "nvidia_rs"
      if [ "$LOAD_DESKTOP_KMS" = "1" ]; then
        if [ "$HAS_MODESET_KO" = "1" ]; then
          echo "nvidia_rs_modeset"
        fi
        if [ "$HAS_DRM_KO" = "1" ]; then
          echo "nvidia_rs_drm"
        fi
      fi
      if [ "$BUILD_BRIDGES" = "1" ]; then
        echo "nvidia_rs_uvm_bridge"
        echo "nvidia_rs_modeset_bridge"
      fi
    } | sudo tee /etc/modules-load.d/nvdriver.conf >/dev/null
    echo "note: stock nvidia is blacklisted and nvidia_rs loads at boot via /etc/modules-load.d/nvdriver.conf"
    echo "      if the initramfs contains nvidia or nouveau, rebuild it before rebooting so the blacklist applies early (Step 5 in docs/INSTALL.md)"
  else
    # Options only: no blacklist, no install override, no char-major-195 alias, so the
    # stock driver still loads at boot and takes the card back on a reboot. The autoload
    # entry goes first and the blacklist is dropped after it: an interrupted conversion
    # then boots with stock still blacklisted and nothing loading nvidia_rs, which leaves
    # the console to the firmware driver. The other order would drop the blacklist while
    # nvidia_rs still autoloads, so a reboot could put nvidia_rs_drm (fbdev=0) in front of
    # the stock driver trial mode is meant to bring back. Both files are read back below.
    if [ -e /etc/modules-load.d/nvdriver.conf ]; then
      sudo rm -f /etc/modules-load.d/nvdriver.conf
      echo "note: removed /etc/modules-load.d/nvdriver.conf so the next boot does not autoload nvidia_rs"
    fi
    {
      cat <<'EOF'
# Managed by nvdriver ./install.sh (AUTOLOAD=0: stock nvidia stays loadable on purpose)
EOF
      nvdriver_modprobe_options
    } | sudo tee /etc/modprobe.d/nvdriver.conf >/dev/null
    # A leftover autoload entry or a blacklist means the conversion stopped half-way, so
    # the next boot would not end the trial. Fail now and name the fix instead of leaving
    # a machine that silently ignores the fallback it was promised.
    if [ -e /etc/modules-load.d/nvdriver.conf ] ||
       grep -qE '^[[:space:]]*(blacklist[[:space:]]+nvidia|install[[:space:]]+nvidia[[:space:]])' /etc/modprobe.d/nvdriver.conf; then
      echo "ABORT: the trial configuration is only half applied (an nvdriver autoload entry or a stock nvidia blacklist is still in place). Rerun ./install.sh before rebooting." >&2
      exit 1
    fi
    echo "note: nvidia_rs loads in this run only, and stock nvidia comes back on the next boot; pass AUTOLOAD=1 to blacklist stock and autoload nvidia_rs at boot"
    echo "      this rewrites the live configuration only: if the initramfs still carries an earlier nvdriver blacklist, rebuild it before rebooting (Step 5 in docs/INSTALL.md)"
  fi
fi

if [ "$CONFIGURE_MODPROBE" != "1" ]; then
  echo "note: CONFIGURE_MODPROBE=0 leaves boot-time policy alone: nothing was written to or removed from /etc/modprobe.d or /etc/modules-load.d, so what loads or blacklists NVIDIA modules at boot is still yours to change"
fi

if [ "$CONFIGURE_UDEV" = "1" ] && [ "$PUBLISH_CHAR_ALIASES" != "0" ]; then
  echo "== configure udev permissions (real bind-mounted /dev/nvidia* nodes via systemd) =="
  # The later alias publication needs the same interrupt protection as
  # the early permission-only policy, even after the unload transaction.
  trap 'rc=$?; if [ -n "${NVDRIVER_UDEV_BACKUP:-}" ]; then nvdriver_finish_udev rollback || echo "WARN: policy rollback incomplete" >&2; fi; release_policy_lock; exit "$rc"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  nvdriver_configure_udev "$PUBLISH_CHAR_ALIASES" /etc/udev/rules.d/70-nvdriver.rules retain
  trap release_policy_lock EXIT
  nvdriver_finish_udev commit
fi

if [ "$BIND_DEV_NODES" = "1" ] && command -v systemctl >/dev/null 2>&1; then
  echo "== install boot-time /dev/nvidia* bind-mount service (Docker/CDI compatible) =="
  sudo install -m 0755 tools/bind_dev_nodes.sh /usr/local/sbin/nvdriver-bind-dev-nodes
  sudo tee /etc/systemd/system/nvdriver-devnodes.service >/dev/null <<'EOF'
[Unit]
Description=Bind-mount nvidia_rs character devices onto /dev/nvidia*
After=systemd-modules-load.service systemd-udev-trigger.service
Before=docker.service containerd.service nvidia-cdi-refresh.service nvidia-persistenced.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=/bin/sh -c 'for i in $(seq 1 60); do [ -c /dev/nvidia-rs-rmapi-ctl ] && exit 0; sleep 1; done; exit 1'
ExecStart=/usr/local/sbin/nvdriver-bind-dev-nodes --bind
ExecStop=/usr/local/sbin/nvdriver-bind-dev-nodes --unbind

[Install]
WantedBy=multi-user.target
EOF
  sudo systemctl daemon-reload 2>/dev/null || true

  # If NVIDIA Container Toolkit's nvidia-cdi-refresh.service is present, ensure the
  # generated CDI spec includes a read-only /dev/char bind mount so NVML inside
  # containers can resolve misc-major nvidia_rs nodes (#159).
  if systemctl list-unit-files nvidia-cdi-refresh.service 2>/dev/null | grep -q nvidia-cdi-refresh; then
    if ! python3 -c 'import yaml' >/dev/null 2>&1; then
      echo "WARN: NVIDIA CDI integration requires PyYAML for python3. Install it and restart nvidia-cdi-refresh.service." >&2
    fi
    sudo install -m 0755 tools/patch_cdi.py /usr/local/sbin/nvdriver-cdi-patch
    sudo install -d -m 0755 /etc/systemd/system/nvidia-cdi-refresh.service.d
    sudo tee /etc/systemd/system/nvidia-cdi-refresh.service.d/10-nvdriver-dev-char.conf >/dev/null <<'EOF'
[Unit]
After=nvdriver-devnodes.service
[Service]
ExecStartPost=-/usr/local/sbin/nvdriver-cdi-patch /var/run/cdi/nvidia.yaml
EOF
    sudo systemctl daemon-reload 2>/dev/null || true
  fi
fi

# Whether the boot-time binder is armed follows one question: is nvidia_rs
# expected to load at boot? It is under AUTOLOAD=1, and it is on a host that
# manages module loading itself (CONFIGURE_MODPROBE=0), where disabling the
# binder would leave a driver that loads but no /dev/nvidia* nodes for the
# workloads that rely on them. Trial mode loads nvidia_rs for this boot only, so
# nothing would create the control node: the unit would wait 60 s, fail, and
# delay docker, containerd, CDI refresh and nvidia-persistenced that order
# themselves after it. This check runs outside the block above on purpose, so a
# rerun with BIND_DEV_NODES=0 disables a unit an earlier run installed.
if command -v systemctl >/dev/null 2>&1 && [ -e /etc/systemd/system/nvdriver-devnodes.service ]; then
  if [ "$BIND_DEV_NODES" = "1" ] && { [ "$AUTOLOAD" = "1" ] || [ "$CONFIGURE_MODPROBE" = "0" ]; }; then
    sudo systemctl enable nvdriver-devnodes.service 2>/dev/null || true
  else
    sudo systemctl disable nvdriver-devnodes.service 2>/dev/null || true
    if [ "$BIND_DEV_NODES" != "1" ]; then
      echo "note: nvdriver-devnodes.service is disabled (BIND_DEV_NODES=0: no /dev/nvidia* bind mounts at boot)"
    else
      echo "note: nvdriver-devnodes.service is installed but not enabled (AUTOLOAD=0: nvidia_rs does not autoload at boot)"
    fi
  fi
fi

if [ "$HAS_NVDRIVER_TUNE_BIN" = "1" ] && command -v systemctl >/dev/null 2>&1; then
  echo "== install automatic per-GPU calibrator & fault ratchet (nvdriver-tune.service) =="
  sudo install -m 0755 target/release/nvdriver-tune /usr/local/sbin/nvdriver-tune
  sudo tee /etc/systemd/system/nvdriver-tune.service >/dev/null <<'EOF'
[Unit]
Description=Per-GPU silicon calibrator, profile applier, and fault ratchet for nvidia_rs
ConditionPathIsDirectory=/sys/module/nvidia_rs/parameters
After=systemd-modules-load.service systemd-udev-trigger.service nvdriver-devnodes.service

[Service]
Type=simple
Nice=19
IOSchedulingClass=idle
EnvironmentFile=-/etc/default/nvdriver-tune
ExecStart=/usr/local/sbin/nvdriver-tune watch
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
  sudo systemctl daemon-reload 2>/dev/null || true
fi
if [ "$AUTO_TUNE_EXPLICIT" = "1" ] || [ -e /etc/systemd/system/nvdriver-tune.service ] || [ -e /etc/default/nvdriver-tune ]; then
  # Under the policy lock, refresh inherited AUTO_TUNE from the saved policy when neither
  # AUTO_TUNE nor NVDRIVER_AUTO_TUNE was explicitly supplied, so a concurrent run's decision wins.
  if [ "$AUTO_TUNE_EXPLICIT" = "0" ] && [ -f /etc/default/nvdriver-tune ]; then
    if saved_auto_tune_disabled; then
      AUTO_TUNE=0
    else
      AUTO_TUNE=1
    fi
  fi
  # Always persist an explicit opt-out (even on a first install with no unit yet) so a later
  # plain reinstall preserves the operator's choice.
  if [ "$AUTO_TUNE_EXPLICIT" = "1" ] || [ ! -f /etc/default/nvdriver-tune ]; then
    sudo mkdir -p /etc/default
    if [ "$AUTO_TUNE" = "1" ]; then
      printf 'NVDRIVER_AUTO_TUNE=1\n' | sudo tee /etc/default/nvdriver-tune >/dev/null
    else
      printf 'NVDRIVER_AUTO_TUNE=0\n' | sudo tee /etc/default/nvdriver-tune >/dev/null
    fi
  fi
  if command -v systemctl >/dev/null 2>&1 && { [ -e /etc/systemd/system/nvdriver-tune.service ] || systemctl is-active --quiet nvdriver-tune.service 2>/dev/null; }; then
    if [ "$AUTO_TUNE" = "1" ] && { [ "$AUTOLOAD" = "1" ] || [ "$CONFIGURE_MODPROBE" = "0" ]; }; then
      sudo systemctl enable nvdriver-tune.service 2>/dev/null || true
    else
      if [ "$AUTO_TUNE" != "1" ]; then
        sudo systemctl stop nvdriver-tune.service 2>/dev/null || true
        if systemctl is-active --quiet nvdriver-tune.service 2>/dev/null; then
          echo "ABORT: failed to stop running nvdriver-tune.service under AUTO_TUNE=0; stop it before continuing." >&2
          exit 1
        fi
      fi
      if [ -e /etc/systemd/system/nvdriver-tune.service ]; then
        if sudo systemctl disable nvdriver-tune.service 2>/dev/null &&
           ! systemctl is-enabled --quiet nvdriver-tune.service 2>/dev/null; then
          if [ "$AUTO_TUNE" != "1" ]; then
            echo "note: nvdriver-tune.service is stopped and disabled (AUTO_TUNE=0)"
          else
            echo "note: nvdriver-tune.service is installed but not enabled (AUTOLOAD=0: trial boot)"
          fi
        elif [ "$AUTO_TUNE" != "1" ]; then
          echo "ABORT: failed to disable existing nvdriver-tune.service under AUTO_TUNE=0; stop and remove it before continuing." >&2
          exit 1
        else
          echo "WARN: failed to disable nvdriver-tune.service; check 'systemctl is-enabled nvdriver-tune.service'." >&2
        fi
      fi
    fi
  fi
fi

release_policy_lock

# Publish optional packs after the required firmware and module writes.
if [ "${#optional_packs[@]}" -ne 0 ]; then
  staged_dir=
  staged_owner=
  staged_identity=
  staged_pack_dir() {
    sudo /usr/bin/python3 - "$1" "$staged_identity" "$staged_dir" "$staged_owner" <<'PY_STAGE'
from pathlib import Path
import signal
import sys

operation, recorded_identity, path, owner_name = sys.argv[1:]
directory = Path(path)
owner = directory.parent / owner_name
signals = {signal.SIGHUP, signal.SIGINT, signal.SIGTERM}
# Keep the directory and its ownership record together across signals.
signal.pthread_sigmask(signal.SIG_BLOCK, signals)
def directory_identity():
    info = directory.lstat()
    return f"{info.st_dev}:{info.st_ino}"


if operation == "remove":
    marked = owner.is_symlink()
    expected_identity = str(owner.readlink()) if marked else recorded_identity
    if expected_identity:
        try:
            identity = directory_identity()
        except FileNotFoundError:
            pass  # A previous cleanup removed the directory but left the marker.
        else:
            if expected_identity != identity or not directory.is_dir() or directory.is_symlink():
                raise RuntimeError("firmware staging directory was replaced")
            if marked:
                (directory / "pack").unlink(missing_ok=True)
            # A failed marker write precedes the pack copy. Remove only an empty directory.
            directory.rmdir()
        if marked:
            owner.unlink()
    sys.exit(0)
try:
    directory.mkdir(mode=0o755)
except FileExistsError:
    sys.exit(1)
identity = directory_identity()
# Return proof of exclusive creation even if the destination cannot take the marker.
print(identity, flush=True)
try:
    directory.chmod(0o755)
    # Create the marker atomically, without a separate write to its contents.
    owner.symlink_to(identity)
except OSError:
    directory.rmdir()
    raise
sys.exit(bool(signal.sigpending() & signals))
PY_STAGE
  }
  clear_staged_pack() {
    if [ -n "$staged_dir" ] &&
       { [ -n "$staged_identity" ] || [ -L "${staged_dir%/*}/$staged_owner" ]; }; then
      if ! staged_pack_dir remove; then
        echo "WARN: could not clean up firmware staging directory $staged_dir." >&2
        return 1
      fi
    fi
    staged_dir=
    staged_owner=
    staged_identity=
  }
  trap 'clear_staged_pack || true' EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  for fw in "${optional_packs[@]}"; do
    if ! firmware_pack_ready "$fw"; then
      echo "WARN: ignoring invalid staged GP107 firmware $fw." >&2
      continue
    fi
    dest="/lib/firmware/${fw#target/firmware/}"
    # Choose the path before creating an exclusive staging directory on the
    # destination filesystem so signal cleanup can find it.
    if sudo install -d -m 0755 "${dest%/*}" &&
       staging_name=$(mktemp --dry-run -- "$dest.XXXXXXXXXXXXXXXXXXXXXXXX"); then
      staged_dir=${staging_name::-12}
      staged_owner=".owner.${staging_name: -12}"
      if staged_identity=$(staged_pack_dir create) &&
         sudo install -m 0644 "$fw" "$staged_dir/pack" &&
         firmware_pack_ready "$staged_dir/pack" "${fw##*/}" &&
         sudo mv -fT -- "$staged_dir/pack" "$dest"; then
        clear_staged_pack || clear_staged_pack || break
        continue
      fi
    fi
    echo "WARN: could not install optional firmware $dest; its GPU feature may be unavailable." >&2
    clear_staged_pack || clear_staged_pack || break
  done
  if [ -z "$staged_dir" ]; then
    trap - EXIT HUP INT TERM
  fi
fi

echo "== reload =="
# shellcheck disable=SC2086
sudo modprobe nvidia_rs "${nvdriver_modprobe_args[@]}"
if [ "$LOAD_DESKTOP_KMS" = "1" ]; then
  if [ "$HAS_MODESET_KO" = "1" ]; then
    sudo modprobe nvidia_rs_modeset
  fi
  if [ "$HAS_DRM_KO" = "1" ]; then
    sudo modprobe nvidia_rs_drm modeset=1
  fi
fi
if [ "$BUILD_BRIDGES" = "1" ]; then
  sudo modprobe nvidia_rs_uvm_bridge || true
  sudo modprobe nvidia_rs_modeset_bridge || true
fi
if [ "$BIND_DEV_NODES" = "1" ]; then
  if [ -d /sys/module/nvidia ] && [ ! -L /sys/module/nvidia ]; then
    # bind_dev_nodes.sh refuses to cover the stock driver's nodes; failing here under set -e would skip
    # the verify step after the host configuration above has already been written.
    if [ "$AUTOLOAD" = "1" ]; then
      echo "WARN: stock nvidia is still loaded; /dev/nvidia* not bound now; nvdriver-devnodes.service binds them on the next boot, once the blacklist keeps stock nvidia out." >&2
    elif [ "$CONFIGURE_MODPROBE" = "0" ]; then
      echo "WARN: stock nvidia is still loaded; /dev/nvidia* not bound now; nvdriver-devnodes.service binds them at boot once the module loading you manage yourself keeps stock nvidia out." >&2
    else
      echo "WARN: stock nvidia is still loaded; /dev/nvidia* not bound now, and nvdriver-devnodes.service is not enabled (AUTOLOAD=0 does not autoload nvidia_rs at boot)." >&2
      echo "      Rerun with AUTOLOAD=1 to take over at boot, or with BIND_DEV_NODES=0 CONFIGURE_MODPROBE=0 on a host that keeps stock nvidia for another GPU." >&2
    fi
  else
    sudo bash tools/bind_dev_nodes.sh --bind
  fi
fi

echo "== verify =="
loaded=$(modinfo -n nvidia_rs)
built_src=$(modinfo -F srcversion kernel-open/nvidia_rs.ko)
loaded_src=$(cat /sys/module/nvidia_rs/srcversion 2>/dev/null || true)
echo "module file: $loaded"
echo "built srcversion: $built_src, loaded: $loaded_src"
[ -n "$loaded_src" ] && [ "$built_src" = "$loaded_src" ] || {
  echo "ABORT: loaded nvidia_rs srcversion differs from freshly built module" >&2
  exit 1
}
# Only report successful binding when the explicit single-device target
# really belongs to nvdriver. Existing wildcard/legacy modes are unchanged.
if [ "$UNLOAD_STOCK" = "0" ]; then
  target=$(nvdriver_effective_pci_target "${nvdriver_modprobe_args[@]}")
  if [[ "$target" =~ ^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-1][0-9a-fA-F]\.[0-7]$ ]]; then
    nvdriver_verify_target /sys/bus/pci "$target" || {
      echo "ABORT: selected PCI device $target is not bound to nvidia_rs; module identity alone is not GPU verification." >&2
      exit 1
    }
  fi
fi
echo "nvdriver installed and verified."
if [ "$PERSISTENCED_WAS_ACTIVE" = "1" ]; then
  sudo systemctl start nvidia-persistenced 2>/dev/null || echo "WARN: nvidia-persistenced did not restart; check 'systemctl status nvidia-persistenced'." >&2
fi
if [ -e /etc/systemd/system/nvdriver-tune.service ] && command -v systemctl >/dev/null 2>&1; then
  # Re-check the persisted operator policy under the policy lock so an earlier opted-in
  # install cannot start nvdriver-tune after a later AUTO_TUNE=0 / NVDRIVER_AUTO_TUNE=0 run,
  # and match the AUTOLOAD=1 || CONFIGURE_MODPROBE=0 enable gate so AUTOLOAD=0 trial installs
  # never start calibration right away.
  acquire_policy_lock
  if [ "$AUTO_TUNE" = "1" ] && { [ "$AUTOLOAD" = "1" ] || [ "$CONFIGURE_MODPROBE" = "0" ]; } && ! saved_auto_tune_disabled && [ -e /etc/systemd/system/nvdriver-tune.service ]; then
    sudo systemctl start nvdriver-tune.service 2>/dev/null || true
  fi
  release_policy_lock
fi

install_volta_forever
