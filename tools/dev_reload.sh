#!/bin/sh
# Replaces the loaded nvidia_rs with a fresh build, without a reboot.
#
#   NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh [path/to/nvidia_rs.ko] [extra module parameters...]
#
# NV_RS_DEV_RELOAD_BDF is required and names the only GPU this script may unbind; it also becomes
# pci_target. Serialize this script with PCI bind/unbind and hotplug because driver unregister
# can detach devices bound after the final inventory check. Extra parameters are passed to insmod
# as given (for example dyndbg=+p, which needs CONFIG_DYNAMIC_DEBUG).
#
# Needs development mode (tools/dev_mode.sh on): any process holding a node pins the module.
# The runtime thread keeps a module reference while a GPU is bound, so the script first
# unbinds the GPU from nvidia_rs (the driver's own remove/teardown path) and then rmmods.
# Only pci_target and runtime_engines are defaulted (modprobe.d is not read); pass overrides as
# arguments, with or without a leading module path. An enabled UVM sysfs alias is carried over.
# A wedged GSP-RM makes unbind/rmmod wait forever; the script then reports it and leaves
# the stuck command behind.
# Exit 3 specifically reports failed udev settling after replacement and alias restoration.
# Exit 4 comes from tools/dev_health.sh post: the module loaded but /dev/nvidiactl or /dev/nvidia0
# does not exist (no 70-nvdriver.rules / nvdriver-devnodes.service). Bind the nodes and rerun the
# health check; no reload retry is needed.
set -u
cd "$(dirname "$0")/.." || exit 2
# Opt-in: the reload unbinds a GPU from nvidia_rs, so it must be told which single device it may touch.
# On a multi-GPU or data-center host this script never runs unless that is set deliberately.
NV_RS_DEV_RELOAD_BDF=${NV_RS_DEV_RELOAD_BDF:-}
case "$NV_RS_DEV_RELOAD_BDF" in
[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
*) echo "refusing: set NV_RS_DEV_RELOAD_BDF=<lowercase domain:bus:dev.fn> (the one GPU this reload may unbind)" >&2; exit 2 ;;
esac
[ -d "/sys/bus/pci/devices/$NV_RS_DEV_RELOAD_BDF" ] || { echo "refusing: PCI device $NV_RS_DEV_RELOAD_BDF does not exist" >&2; exit 2; }
check_binding_scope() {
    for bound in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ -e "$bound" ] || continue
        [ "${bound##*/}" = "$1" ] && continue
        if [ -n "$1" ]; then
            echo "refusing: nvidia_rs is also bound to ${bound##*/}; only $1 is allowed" >&2
        else
            echo "refusing: nvidia_rs is also bound to ${bound##*/}; module removal requires no PCI bindings" >&2
        fi
        return 1
    done
    return 0
}
check_binding_scope "$NV_RS_DEV_RELOAD_BDF" || exit 2
selected_device="/sys/bus/pci/drivers/nvidia_rs/$NV_RS_DEV_RELOAD_BDF"
read_selected_binding() {
    if [ -e "$selected_device" ]; then
        # The driver symlink is recreated on bind. The PCI device it points to
        # can survive an unbind and rebind, so stat the link itself.
        stat -c '%d:%i' -- "$selected_device"
    else
        printf 'unbound\n'
    fi
}
initial_binding=$(read_selected_binding) || exit 2
selected_binding_matches() {
    current_binding=$(read_selected_binding) && [ "$current_binding" = "$initial_binding" ]
}
KO=kernel-open/nvidia_rs.ko
# A leading name=value is a module parameter, not the module path.
case "${1:-}" in ""|*=*) ;; *) KO=$1; shift ;; esac
KO_DIR=$(dirname "$KO")
MODESET_KO="$KO_DIR/nvidia_rs_modeset.ko"
DRM_KO="$KO_DIR/nvidia_rs_drm.ko"
set -- "pci_target=$NV_RS_DEV_RELOAD_BDF" runtime_engines=1 "$@"
STAMP=$(date '+%Y-%m-%d %H:%M:%S')

[ -f "$KO" ] || { echo "missing $KO (make CONFIG_DEBUG_INFO_BTF_MODULES= modules)"; exit 2; }

RELOAD_MODESET=0
RELOAD_DRM=0
MODESET_ARGS=""
DRM_ARGS=""

read_bool_param() {
    if [ -r "$1" ]; then
        case "$(cat "$1" 2>/dev/null)" in
            Y|y|1) echo 1 ;;
            N|n|0) echo 0 ;;
        esac
    fi
}

v=$(read_bool_param /sys/module/nvidia_rs/parameters/uvm_sysfs_compat)
[ "$v" != 1 ] || set -- uvm_sysfs_compat=1 "$@"

if [ -e /sys/module/nvidia_rs_modeset ]; then
    [ -f "$MODESET_KO" ] || { echo "missing $MODESET_KO (needed to reload loaded nvidia_rs_modeset)"; exit 2; }
    RELOAD_MODESET=1
    for p in virtual_display modeset_sysfs_compat; do
        v=$(read_bool_param "/sys/module/nvidia_rs_modeset/parameters/$p")
        [ -n "$v" ] && MODESET_ARGS="$MODESET_ARGS $p=$v"
    done
    for p in virtual_heads max_alloc_mb; do
        param="/sys/module/nvidia_rs_modeset/parameters/$p"
        if [ -r "$param" ]; then
            v=$(cat "$param" 2>/dev/null)
            case "$v" in ''|*[!0-9]*) ;; *) MODESET_ARGS="$MODESET_ARGS $p=$v" ;; esac
        fi
    done
fi

if [ -e /sys/module/nvidia_rs_drm ]; then
    [ -f "$DRM_KO" ] || { echo "missing $DRM_KO (needed to reload loaded nvidia_rs_drm)"; exit 2; }
    RELOAD_DRM=1
    for p in modeset fbdev compat_drm_name; do
        v=$(read_bool_param "/sys/module/nvidia_rs_drm/parameters/$p")
        [ -n "$v" ] && DRM_ARGS="$DRM_ARGS $p=$v"
    done
fi

sh tools/dev_health.sh pre || { echo "health check failed: no reload attempted"; exit 1; }

holders() {
    for p in /proc/[0-9]*; do
        if sudo ls -l "$p/fd" 2>/dev/null | grep -Eq 'nvidia-rs|/dev/nvidia(ctl|[0-9]|-uvm|-modeset)'; then
            echo "  ${p#/proc/} $(cat "$p/comm" 2>/dev/null)"
        fi
    done
}

rmmod_wait() {
    mod="$1"
    sudo rmmod "$mod" &
    RMMOD=$!
    i=0
    while kill -0 "$RMMOD" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$RMMOD" 2>/dev/null; then
        echo "rmmod $mod has not returned after 60 s."
        sudo journalctl -k --no-pager --since "$STAMP" | tail -20
        return 124
    fi
    wait "$RMMOD" || {
        echo "rmmod $mod failed"
        sudo journalctl -k --no-pager --since "$STAMP" | tail -20
        return 1
    }
    [ -e "/sys/module/$mod" ] && { echo "$mod is still loaded"; return 1; }
    return 0
}

apply_saved_aliases() (
    mode=$1
    set -f
    # The helper only emits validated basenames; keep splitting local to this subshell.
    # shellcheck disable=SC2086
    set -- $SAVED_ALIASES
    sudo bash tools/bind_dev_nodes.sh "$mode" --only "$@"
)

restore_scope_aliases() {
    [ -n "$SAVED_ALIASES" ] || return 0
    if [ "$1" = still-bound ] && [ "$initial_binding" != unbound ] && selected_binding_matches &&
        apply_saved_aliases --bind; then
        return 0
    fi
    echo "After verifying the original device nodes are available again, restore the saved aliases:" >&2
    (
        set -f
        # The snapshot contains only validated alias names.
        printf '  sudo bash tools/bind_dev_nodes.sh --bind --only'
        # shellcheck disable=SC2086
        printf ' %s' $SAVED_ALIASES
        printf '\n'
    ) >&2
}

stop_persistence() {
    command -v systemctl >/dev/null 2>&1 || return 0
    load_state=$(systemctl show -p LoadState --value nvidia-persistenced) || return 1
    case "$load_state" in
        loaded|masked|not-found) ;;
        *) return 1 ;;
    esac
    # Removing or masking a unit file does not stop an already active daemon.
    activity=$(systemctl show -p ActiveState --value nvidia-persistenced) || return 1
    case "$activity" in
        inactive|failed) return 0 ;;
        active) [ "$load_state" = loaded ] || return 1 ;;
        *) return 1 ;;
    esac
    # A timed-out stop job may still be running. Never race it with teardown or restart.
    if ! sudo timeout --kill-after=5s 30s systemctl stop nvidia-persistenced; then
        echo "nvidia-persistenced was active before reload. A retry cannot recover that state." >&2
        echo "Wait for the stop job to finish, then restore and verify the service before retrying." >&2
        return 1
    fi
    PERSISTED=1
}

restore_persistence() {
    [ "$PERSISTED" -ne 0 ] || return 0
    PERSISTED=0
    # A daemon start can open GPU nodes, so recheck passive host safety first.
    if ! sh tools/dev_health.sh pre; then
        echo "unsafe host during persistence restoration; not restarting nvidia-persistenced" >&2
        return 1
    fi
    # The pre-load check allows a missing core. Restoration requires a live one.
    if ! core_state=$(cat /sys/module/nvidia_rs/initstate 2>/dev/null) ||
       [ "$core_state" != live ]; then
        echo "nvidia_rs is not live; not restarting nvidia-persistenced" >&2
        return 1
    fi
    # Bound the client wait. A timed-out systemd job may still be active;
    # fail closed without probing GPU nodes or retrying the start.
    sudo timeout --kill-after=5s 30s systemctl start nvidia-persistenced 2>/dev/null
    start_rc=$?
    if [ "$start_rc" -eq 124 ] || [ "$start_rc" -eq 137 ]; then
        echo "persistence start timed out; systemd job may still be running; not probing GPU" >&2
        return 1
    fi
    if [ "$start_rc" -ne 0 ] ||
       ! systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
        echo "failed to restore nvidia-persistenced" >&2
        return 1
    fi
}

report_draining_gpu() {
    echo "GP107 $NV_RS_DEV_RELOAD_BDF may still be draining. Clear the reported blocker and retry reload to detach and rebind the GPU." >&2
    if [ "$PERSISTED" -ne 0 ]; then
        echo "Restore nvidia-persistenced after the driver and device nodes are usable again." >&2
    fi
}

report_reload_recovery() {
    alias_state=$1
    pending=${2:-}
    if [ -n "$pending" ]; then
        echo "Confirm removal of $pending has finished before using the saved recovery settings." >&2
    fi
    if [ "$RELOAD_MODESET" -ne 0 ] && { [ -n "$pending" ] || [ ! -e /sys/module/nvidia_rs_modeset ]; }; then
        echo "Use modeset and DRM companion images that match the still-loaded core." >&2
        printf 'Saved modeset arguments%s\n' "$MODESET_ARGS" >&2
        alias_state=display-removed
    fi
    if [ "$RELOAD_DRM" -ne 0 ] && { [ -n "$pending" ] || [ ! -e /sys/module/nvidia_rs_drm ]; }; then
        if [ "$alias_state" != display-removed ]; then
            echo "Use DRM companion images that match the still-loaded core." >&2
        fi
        echo "Restore any missing modeset companion before DRM." >&2
        printf 'Saved DRM arguments%s\n' "$DRM_ARGS" >&2
    fi
    restore_scope_aliases "$alias_state"
    if [ "$GP107_PREPARED" -ne 0 ]; then
        report_draining_gpu
    elif [ "$PERSISTED" -ne 0 ]; then
        echo "Restore nvidia-persistenced after verifying the GPU binding, display modules and device nodes." >&2
    fi
}

restart_old_persistence() {
    if [ "$GP107_PREPARED" -ne 0 ]; then
        report_draining_gpu
    else
        # Not draining: restart through the guarded restore_persistence path.
        restore_persistence || :
    fi
}

PERSISTED=0
GP107_PREPARED=0
SAVED_ALIASES=
if [ -e /sys/module/nvidia_rs ]; then
    SAVED_ALIASES=$(sudo bash tools/bind_dev_nodes.sh --list-bound) || {
        echo "cannot snapshot device aliases; no reload attempted" >&2
        exit 1
    }
    stop_persistence || {
        echo "cannot safely stop nvidia-persistenced; aborting before device teardown" >&2
        exit 1
    }
    H=$(holders)
    if [ -n "$H" ]; then
        echo "these processes hold nvidia_rs nodes; close them first:"
        echo "$H"
        # Nothing was torn down yet: put the service back through the guarded restore path.
        restore_persistence || :
        exit 1
    fi
    if ! selected_binding_matches; then
        echo "refusing: PCI binding changed for $NV_RS_DEV_RELOAD_BDF" >&2
        restart_old_persistence
        exit 1
    fi
    prepare="$selected_device/prepare_remove"
    if [ "$initial_binding" != unbound ] && [ -e "$prepare" ]; then
        if ! printf '1\n' | sudo tee "$prepare" >/dev/null; then
            echo "prepare_remove could not confirm GP107 retirement; aborting before alias or PCI unbind." >&2
            report_draining_gpu
            exit 1
        fi
        GP107_PREPARED=1
    fi
    # The standard-path aliases keep the old inodes across a reload; drop them now and rebind after insmod.
    if ! apply_saved_aliases --unbind; then
        echo "failed to unbind /dev/nvidia* node aliases; aborting reload" >&2
        if [ -n "$SAVED_ALIASES" ]; then
            apply_saved_aliases --bind || echo "failed to restore saved aliases after unbind failure" >&2
        fi
        restart_old_persistence
        exit 1
    fi
    if [ "$RELOAD_DRM" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_drm || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            # A timed-out worker may still unregister devices; do not race it.
            if [ "$rmmod_rc" -eq 124 ]; then
                report_reload_recovery manual nvidia_rs_drm
                exit 1
            fi
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restart_old_persistence
            exit 1
        fi
    fi
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_modeset || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            if [ "$rmmod_rc" -eq 124 ]; then
                report_reload_recovery manual nvidia_rs_modeset
                exit 1
            fi
            if [ "$RELOAD_DRM" -ne 0 ] && [ -e /sys/module/nvidia_rs_modeset ]; then
                # shellcheck disable=SC2086
                sudo insmod "$DRM_KO" $DRM_ARGS || echo "failed to restore $DRM_KO after nvidia_rs_modeset rmmod failure" >&2
            fi
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restart_old_persistence
            exit 1
        fi
    fi
    # Bindings can change while the display modules are being removed.
    if ! check_binding_scope "$NV_RS_DEV_RELOAD_BDF"; then
        report_reload_recovery still-bound
        exit 1
    fi
    if ! selected_binding_matches; then
        echo "refusing: PCI binding changed for $NV_RS_DEV_RELOAD_BDF" >&2
        report_reload_recovery still-bound
        exit 1
    fi
    if [ "$initial_binding" != unbound ]; then
        printf '%s\n' "$NV_RS_DEV_RELOAD_BDF" | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null &
        UNBIND=$!
        i=0
        while kill -0 "$UNBIND" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
        if kill -0 "$UNBIND" 2>/dev/null; then
            echo "unbind of $NV_RS_DEV_RELOAD_BDF has not returned after 60 s; not attempting rmmod or insmod."
            echo "Before retrying, confirm the outstanding PCI unbind has finished." >&2
            report_reload_recovery manual
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
        if ! wait "$UNBIND" || [ -e "$selected_device" ]; then
            echo "unbind of $NV_RS_DEV_RELOAD_BDF failed; not attempting rmmod or insmod." >&2
            report_reload_recovery manual
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
    fi
    if ! check_binding_scope ""; then
        report_reload_recovery detached
        exit 1
    fi
    rmmod_wait nvidia_rs || exit 1
fi

sudo insmod "$KO" "$@" || { echo "insmod failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
# Once the replacement core is loaded, every later exit restores the original
# persistence-service intent, even if display, alias or health checks fail.
restore_persistence_on_exit() {
    reload_rc=$?
    trap - 0
    restore_persistence || { [ "$reload_rc" -ne 0 ] || reload_rc=1; }
    exit "$reload_rc"
}
trap restore_persistence_on_exit 0
if [ "$RELOAD_MODESET" -ne 0 ]; then
    # shellcheck disable=SC2086
    sudo insmod "$MODESET_KO" $MODESET_ARGS || { echo "insmod $MODESET_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    # shellcheck disable=SC2086
    sudo insmod "$DRM_KO" $DRM_ARGS || { echo "insmod $DRM_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
UDEV_FAILED=0
if ! sudo udevadm settle; then
    echo "udev settle failed" >&2
    UDEV_FAILED=1
fi
# Restore requested aliases before reporting a settle failure.
if [ -n "$SAVED_ALIASES" ]; then
    apply_saved_aliases --bind || { echo "failed to rebind /dev/nvidia* node aliases" >&2; exit 1; }
fi
sudo journalctl -k --no-pager --since "$STAMP" -g 'nvidia_rs' | grep -v 'TRACE' | tail -40
if [ -e /dev/nvidia-modeset ]; then
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm /dev/nvidia-modeset 2>&1
else
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm 2>&1
fi
# Restore before probing; a failed/timed-out probe must not reopen GPU nodes.
restore_persistence || exit 1
trap - 0
[ "$UDEV_FAILED" -eq 0 ] || exit 3
sh tools/dev_health.sh post
