"""Exercise installer configuration and pre-GSP firmware staging in a private namespace."""
import lzma
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SANDBOX_PATH = "/usr/bin:/bin"
PACKS = ("gv100.fw", "gm20x.fw", "gp100.fw", "gp10x.fw", "gp107-acr.fw", "gp107-pmu.fw", "gp107-nvenc.fw")
FIRMWARE = Path("nvidia-rs/580.178.04")
STAGED = Path("target/firmware") / FIRMWARE
RM_OBJECT = Path("nvidia-580.178.04/nvidia/nv-kernel.o_binary")
def pack_contents(name, phase):
    return f"{phase}:{name}".encode() if name.startswith("gp107-") else phase.encode()


HOOKS = r"""
make() { :; }
lsmod() { :; }
mokutil() { return 1; }
mountpoint() { return 1; }
systemctl() {
    case "$*" in
        'show -p ActiveState --value nvidia-persistenced') echo inactive ;;
        *) return 1 ;;
    esac
}
modinfo() { echo fixture; }
sha256sum() {
    # GPU firmware is unavailable in CI. Give the staged/extracted fixture the
    # matching canonical digest and reject other contents, including truncation.
    local digest file pack
    [ "$*" = '--check --status -' ] && read -r digest file || return 1
    case "$digest" in
        c2384e47382b3cd0ea79abdc48c555c1d737574057c04ab0cb317c98057aa5d8) pack=gp107-acr.fw ;;
        a5c3d2106e2391b9ba83e73968d5c8a11792b73313927d07658142893ea4de4a) pack=gp107-pmu.fw ;;
        c51e497a669a31e97a96d69b0901418d6c9a3771f623a5af4281cbf69805eed8) pack=gp107-nvenc.fw ;;
        *) return 1 ;;
    esac
    case "$(cat -- "$file")" in
        "staged:$pack"|"extracted:$pack") return 0 ;;
    esac
    return 1
}
sudo() {
    if [ -n "${LIMIT_PACKS:-}" ] && [ "$1" = install ] && [ "$2" = -m ]; then
        local count
        count=$(find /lib/firmware -type f \( -name '*.fw' -o -name 'gsp_*.bin' \) -printf x | wc -c)
        if [ "${LIMIT_PACKS}" = 6 ]; then
            case "${!#}" in
                /lib/firmware/*|/lib/modules/*)
                    if [ -f /work/module-writes ]; then
                        count=$((count + $(wc -l < /work/module-writes)))
                    fi ;;
                *) count=0 ;;
            esac
        elif [[ "${!#}" != /lib/firmware/* ]]; then
            count=0
        fi
        if [ "$count" -ge "$LIMIT_PACKS" ]; then
            echo 'fixture: No space left on device' >&2
            return 1
        fi
    fi
    case "$1:${!#}" in
        install:/lib/firmware/*)
            if [[ "${4:-}" = */gp107-nvenc.fw ]]; then
                case "${OPTIONAL_COPY:-normal}" in
                    failed) printf 'partial' > "${!#}"; return 1 ;;
                    corrupt) printf 'partial' > "${!#}"; return 0 ;;
                    interrupted) "$@" && kill -TERM "$$"; return 1 ;;
                    interrupted_cleanup) printf 'partial' > "${!#}"; return 1 ;;
                esac
            fi
            "$@" ;;
        mktemp:/lib/firmware/*|mkdir:/lib/firmware/*)
            if [[ "${!#}" == */gp107-nvenc.fw.* ]]; then
                case "${OPTIONAL_COPY:-}" in
                    interrupted_create) "$@" >/dev/null && kill -TERM "$$"; return 1 ;;
                    child_interrupted_create) "$@" >/dev/null || return; return 143 ;;
                esac
            fi
            "$@" ;;
        /usr/bin/python3:.owner.*)
            if [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${3:-}" != remove ]]; then
                case "${OPTIONAL_COPY:-}" in
                    interrupted_create) "$@" && kill -TERM "$$"; return 1 ;;
                    child_interrupted_create) "$@" || return; return 143 ;;
                    collision) mkdir "${@: -2:1}" && printf 'foreign' > "${@: -2:1}/pack" ;;
                    signal_child)
                        { cat /work/staging-signal.py; cat; } | "$@"
                        return ;;
                esac
            elif [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${OPTIONAL_COPY:-}" = cleanup_fails && ! -e /work/cleanup-failed ]]; then
                touch /work/cleanup-failed
                return 1
            elif [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${OPTIONAL_COPY:-}" = marker_recovery ]]; then
                { cat /work/staging-failure.py; cat; } | "$@"
                return
            elif [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${OPTIONAL_COPY:-}" = interrupted_cleanup ]]; then
                { cat /work/staging-signal.py; cat; } | "$@"
                return
            fi
            "$@" ;;
        rm:/lib/firmware/*.owner.*)
            if [[ "${!#}" == */gp107-nvenc.fw.*/* && "${OPTIONAL_COPY:-}" = interrupted_cleanup ]]; then
                "$@" && kill -TERM "$$"
                return
            fi
            "$@" ;;
        mv:/lib/firmware/*|rm:/lib/firmware/*|rmdir:/lib/firmware/*) "$@" ;;
        modprobe:*)
            if [ "$2" = nvidia_rs ]; then
                shift 2
                printf '%s\n' "$@" > /work/modprobe-args
            fi ;;
        tee:/etc/modprobe.d/nvdriver.conf)
            mkdir -p /etc/modprobe.d
            printf '%s\n' "write-modprobe" >> /work/order.log
            tee /work/modprobe.conf /etc/modprobe.d/nvdriver.conf > /dev/null ;;
        tee:/etc/modules-load.d/nvdriver.conf)
            mkdir -p /etc/modules-load.d
            printf '%s\n' "write-autoload" >> /work/order.log
            tee /work/modules-load.conf /etc/modules-load.d/nvdriver.conf > /dev/null ;;
        tee:/etc/systemd/system/nvdriver-devnodes.service) mkdir -p /etc/systemd/system && cat > /etc/systemd/system/nvdriver-devnodes.service ;;
        bash:--list-bound)
            [ "$#" = 3 ] && [ "$2" = tools/bind_dev_nodes.sh ] || return 1
            if [ "${STOCK_WITH_ALIAS:-0}" = 1 ]; then printf 'nvidia-uvm\n'; fi ;;
        bash:nvidia-uvm) NV_RS_BIND_ALLOW_NONHOST_NS=1 "$@" ;;
        umount:*) touch /work/alias-unmounted ;;
        mkdir:*|rm:*)
            printf '%s\n' "$1 ${!#}" >> /work/order.log
            "$@" ;;
        systemctl:*) printf '%s\n' "$*" >>/work/systemctl.log; return 0 ;;
        install:/lib/modules/*)
            if [ "$2" = -m ]; then printf '%s\n' "$4" >> /work/module-writes; fi ;;
        install:*|depmod:*|bash:--bind) return 0 ;;
        *) echo "unexpected sudo command: $*" >&2; return 98 ;;
    esac
}
"""


STAGING_SIGNAL = """
import os
from pathlib import Path
import signal

if os.environ["OPTIONAL_COPY"] == "signal_child":
    mkdir = Path.mkdir
    def mkdir_then_signal(path, *args, **kwargs):
        mkdir(path, *args, **kwargs)
        os.kill(os.getpid(), signal.SIGTERM)
    Path.mkdir = mkdir_then_signal
else:
    unlink = Path.unlink
    def unlink_then_signal(path, *args, **kwargs):
        unlink(path, *args, **kwargs)
        if path.name.startswith(".owner."):
            os.kill(os.getpid(), signal.SIGTERM)
            os.kill(int(os.environ["INSTALLER_PID"]), signal.SIGTERM)
    Path.unlink = unlink_then_signal
"""


STAGING_FAILURE = """
import errno
from pathlib import Path

rmdir = Path.rmdir
touch = Path.touch
failed = Path("/work/cleanup-failed")

def fail_once(path):
    if not failed.exists():
        failed.touch()
        raise OSError(errno.EROFS, "fixture staging rmdir")
    return rmdir(path)

def refuse_marker_recreation(path, *args, **kwargs):
    if path.name.startswith(".owner."):
        raise OSError(errno.EROFS, "fixture owner recreation")
    return touch(path, *args, **kwargs)

Path.rmdir = fail_once
Path.touch = refuse_marker_recreation
"""


class InstallPreGspFirmware(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        bwrap = shutil.which("bwrap")
        if not bwrap:
            raise unittest.SkipTest("requires bubblewrap")
        cls.sandbox = [
            bwrap, "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
            "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
            "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
        ]
        probe = subprocess.run([*cls.sandbox, "/usr/bin/true"], capture_output=True, timeout=15)
        if probe.returncode:
            raise unittest.SkipTest("requires unprivileged user namespaces")

    def exercise(self, staged, extract="1", unit_present=False, stale_autoload=False, *, bulk_fails=False, existing_encoder=False, truncated=(), nonctx=None, nonctx_warning=False, gr_asset="sw_nonctx.bin", compressed_xz=False, xz_checks=None, xz_filters=None, xz_diagnostic=None, **settings):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            (work / "etc").mkdir()
            if unit_present:
                # A unit left behind by an earlier AUTOLOAD=1 install.
                unit = work / "etc/systemd/system/nvdriver-devnodes.service"
                unit.parent.mkdir(parents=True)
                unit.write_text("[Unit]\nDescription=earlier run\n")
            if stale_autoload:
                # The autoload entry an earlier AUTOLOAD=1 install left behind.
                entry = work / "etc/modules-load.d/nvdriver.conf"
                entry.parent.mkdir(parents=True)
                entry.write_text("nvidia_rs\n")
            shutil.copyfile(ROOT / "install.sh", work / "install.sh")
            (work / "hooks.sh").write_text(HOOKS + '\nexport INSTALLER_PID=$$\n')
            (work / "staging-signal.py").write_text(STAGING_SIGNAL)
            (work / "staging-failure.py").write_text(STAGING_FAILURE)
            (work / "boot").mkdir()
            if compressed_xz:
                release = subprocess.check_output(["uname", "-r"], text=True).strip()
                (work / "boot" / f"config-{release}").write_text("CONFIG_FW_LOADER_COMPRESS_XZ=y\nCONFIG_XZ_DEC_X86=y\n")
            if settings.get("STOCK_WITH_ALIAS") == "1":
                (work / "sys/module/nvidia_uvm").mkdir(parents=True)
            if nonctx is not None:
                device = work / "sys/bus/pci/devices/0000:01:00.0"
                device.mkdir(parents=True)
                (device / "vendor").write_text("0x10de\n")
                (device / "device").write_text("0x1cba\n")
                for directory, size in nonctx:
                    gr = work / "firmware" / directory / "nvidia/gp107/gr"
                    gr.mkdir(parents=True)
                    if compressed_xz:
                        check = (xz_checks or {}).get(directory, lzma.CHECK_CRC32)
                        (gr / (gr_asset + ".xz")).write_bytes(
                            lzma.compress(b"x" * size, check=check, filters=xz_filters)
                        )
                    else:
                        (gr / gr_asset).write_bytes(b"x" * size)
            (work / "sys/module/nvidia_rs").mkdir(parents=True)
            (work / "sys/module/nvidia_rs/srcversion").write_text("fixture\n")
            (work / "firmware" / FIRMWARE).mkdir(parents=True)
            if existing_encoder:
                (work / "firmware" / FIRMWARE / "gp107-nvenc.fw").write_bytes(b"installed")
            object_path = Path("nvidia-local/nvidia/nv-kernel.o_binary") if bulk_fails else RM_OBJECT
            obj = work / "src" / object_path
            obj.parent.mkdir(parents=True)
            obj.touch()
            if settings.get("LIMIT_PACKS") in {"5", "6"}:
                gsp = obj.parent.parent / "firmware/gsp_fixture.bin"
                gsp.parent.mkdir()
                gsp.write_bytes(b"required gsp")
            if staged:
                (work / STAGED).mkdir(parents=True, exist_ok=True)
            for name in staged:
                (work / STAGED / name).write_bytes(b"x" if name in truncated else pack_contents(name, "staged"))
            (work / "tools").mkdir()
            # install.sh sources the AD102 boot-firmware stager (#502); it has its own test (test_stage_ad102.py) and
            # stages nothing for the pre-GSP packs checked here
            (work / "tools/stage_ad102_firmware.sh").write_text("stage_ad102_firmware() { :; }\n")
            shutil.copyfile(ROOT / "tools/bind_dev_nodes.sh", work / "tools/bind_dev_nodes.sh")
            (work / "tools/extract_gv100_firmware.py").write_text(f"""
from pathlib import Path
import sys

with Path("extract-args").open("a") as log:
    print(*sys.argv[1:], file=log)
family = sys.argv[-1].removeprefix("--")
stage = Path({str(STAGED)!r})
stage.mkdir(parents=True, exist_ok=True)
if family == "all" and {bulk_fails!r}:
    (stage / "gv100.fw").write_bytes(b"extracted")
    raise PermissionError("reports directory is read-only")
for name in {PACKS!r} if family == "all" else (f"{{family}}.fw",):
    contents = f"extracted:{{name}}" if name.startswith("gp107-") else "extracted"
    (stage / name).write_bytes(contents.encode())
""")
            options = []
            for name, value in {"BIND_DEV_NODES": "0", "CONFIGURE_MODPROBE": "0", **settings}.items():
                if value is not None:
                    options.extend(["--setenv", name, value])
            proc = subprocess.run([
                *self.sandbox, "--dev", "/dev", "--tmpfs", "/tmp",
                "--ro-bind", str(work / "sys"), "/sys",
                "--ro-bind", str(work / "boot"), "/boot",
                "--ro-bind", str(work / "src"), "/usr/src",
                "--bind", str(work / "etc"), "/etc",
                "--bind", str(work / "firmware"), "/usr/lib/firmware",
                "--bind", str(work), "/work", "--chdir", "/work", "--clearenv",
                "--setenv", "PATH", SANDBOX_PATH, "--setenv", "BASH_ENV", "/work/hooks.sh",
                "--setenv", "BUILD_BRIDGES", "0", "--setenv", "CONFIGURE_UDEV", "0",
                "--setenv", "SKIP_VOLTA_FOREVER", "1", "--setenv", "EXTRACT_FIRMWARE", extract,
                "--setenv", "NVDRIVER_POLICY_LOCK", "/work/policy.lock",
                *options,
                "/bin/bash", "/work/install.sh",
            ], capture_output=True, text=True, timeout=15)
            if settings.get("STOCK_WITH_ALIAS") == "1":
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn("could not verify rollback restoration", proc.stderr)
                self.assertFalse((work / "alias-unmounted").exists())
                self.assertFalse((work / "modprobe-args").exists())
                return
            if nonctx is not None:
                self.assertEqual(f"GP107 CUDA needs nvidia/gp107/gr/{gr_asset}" in proc.stderr,
                                 nonctx_warning, proc.stderr)
            if xz_diagnostic is not None:
                self.assertIn(xz_diagnostic, proc.stderr)
            interrupted = settings.get("OPTIONAL_COPY") in {
                "interrupted", "interrupted_create", "interrupted_cleanup",
            }
            if interrupted:
                self.assertIn(proc.returncode, {-15, 143}, proc.stdout + proc.stderr)
                self.assertFalse((work / "modprobe-args").exists())
                self.assertEqual(list((work / "firmware" / FIRMWARE).glob("*.fw.*")), [])
            else:
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            if settings.get("OPTIONAL_COPY") in {"failed", "corrupt", "child_interrupted_create", "signal_child"} or "LIMIT_PACKS" in settings:
                self.assertIn("could not install optional firmware", proc.stderr)
                self.assertEqual(list((work / "firmware" / FIRMWARE).glob("*.fw.*")), [])
            if settings.get("OPTIONAL_COPY") in {"cleanup_fails", "marker_recovery"}:
                self.assertTrue((work / "cleanup-failed").exists())
                self.assertIn("could not clean up firmware staging directory", proc.stderr)
                self.assertEqual(list((work / "firmware" / FIRMWARE).glob("*.fw.*")), [])
            self.assertEqual(list((work / "firmware" / FIRMWARE).glob(".owner.*")), [])
            log = work / "systemctl.log"
            self.last_systemctl = log.read_text().splitlines() if log.exists() else []
            self.last_policy_lock_left = (work / "policy.lock").exists()
            order = work / "order.log"
            self.last_order = order.read_text().splitlines() if order.exists() else []
            etc = work / "etc"
            self.last_etc = {str(path.relative_to(etc)): path.read_text()
                             for path in etc.rglob("*") if path.is_file()}
            args = work / "extract-args"
            installed = {pack.name: pack.read_bytes()
                         for pack in (work / "firmware" / FIRMWARE).glob("*.fw")}
            if settings.get("LIMIT_PACKS") in {"5", "6"}:
                self.assertEqual((work / "firmware/nvidia/580.178.04/gsp_fixture.bin").read_bytes(), b"required gsp")
            if settings.get("LIMIT_PACKS") == "6":
                self.assertEqual((work / "module-writes").read_text().splitlines(), ["kernel-open/nvidia_rs.ko"])
            if settings.get("OPTIONAL_COPY") == "collision":
                self.assertIn("could not install optional firmware", proc.stderr)
                contents = [entry.read_bytes() for entry in (work / "firmware" / FIRMWARE).glob("gp107-nvenc.fw.*/pack")]
                self.assertEqual(contents, [b"foreign"])
            config = work / "modprobe.conf"
            autoload = work / "modules-load.conf"
            return (args.read_text().splitlines() if args.exists() else [], installed,
                    (work / "modprobe-args").read_text().splitlines() if not interrupted else [],
                    config.read_text() if config.exists() else None,
                    autoload.read_text() if autoload.exists() else None)

    def assert_extracts_missing_packs(self, staged, families):
        args, installed, _, _, _ = self.exercise(staged)
        self.assertEqual(args, [
            f"--rm-object /usr/src/{RM_OBJECT} " +
            (f"--{family}" if family.startswith("gp107-") else f"--family {family}")
            for family in families
        ])
        self.assertEqual(installed, {
            name: pack_contents(name, "staged" if name in staged else "extracted") for name in PACKS
        })

    def test_extracts_when_any_pack_is_missing(self):
        for missing in PACKS:
            with self.subTest(missing=missing):
                self.assert_extracts_missing_packs(
                    [name for name in PACKS if name != missing], [Path(missing).stem]
                )

    def test_extracts_maxwell_and_pascal_when_only_volta_is_staged(self):
        self.assert_extracts_missing_packs(["gv100.fw"], ["gm20x", "gp100", "gp10x", "gp107-acr", "gp107-pmu", "gp107-nvenc"])

    def test_extracts_with_no_staging_directory(self):
        self.assert_extracts_missing_packs([], ["all"])

    def test_retries_missing_packs_against_same_object_after_partial_bulk_failure(self):
        args, installed, _, _, _ = self.exercise([], bulk_fails=True)
        prefix = "--rm-object /usr/src/nvidia-local/nvidia/nv-kernel.o_binary "
        self.assertEqual(args, [prefix + selection for selection in (
            "--family all", "--family gm20x", "--family gp100", "--family gp10x",
            "--gp107-acr", "--gp107-pmu", "--gp107-nvenc",
        )])
        self.assertEqual(installed, {name: pack_contents(name, "extracted") for name in PACKS})

    def test_skips_extraction_when_all_packs_are_staged(self):
        args, installed, _, _, _ = self.exercise(PACKS)
        self.assertEqual(args, [])
        self.assertEqual(installed, {name: pack_contents(name, "staged") for name in PACKS})

    def test_extraction_opt_out_still_installs_staged_packs(self):
        args, installed, _, _, _ = self.exercise(["gv100.fw"], extract="0")
        self.assertEqual(args, [])
        self.assertEqual(installed, {"gv100.fw": b"staged"})

    def test_failed_optional_copy_still_loads_driver(self):
        for existing in (False, True):
            with self.subTest(existing=existing):
                _, installed, _, _, _ = self.exercise(
                    ["gp107-nvenc.fw", "gp10x.fw"], extract="0",
                    existing_encoder=existing, OPTIONAL_COPY="failed",
                )
                expected = {"gp10x.fw": b"staged"}
                if existing:
                    expected["gp107-nvenc.fw"] = b"installed"
                self.assertEqual(installed, expected)

    def test_successful_copy_with_invalid_bytes_preserves_installed_pack(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="corrupt",
        )
        expected = {name: pack_contents(name, "staged") for name in PACKS}
        expected["gp107-nvenc.fw"] = b"installed"
        self.assertEqual(installed, expected)

    def test_interrupted_copy_cleans_up_temporary_pack(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="interrupted",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], b"installed")

    def test_required_packs_fit_before_optional_packs(self):
        _, installed, _, _, _ = self.exercise(PACKS, extract="0", LIMIT_PACKS="4")
        self.assertEqual(installed, dict.fromkeys(
            ("gv100.fw", "gm20x.fw", "gp100.fw", "gp10x.fw"), b"staged",
        ))

    def test_required_module_fits_before_optional_packs(self):
        _, installed, _, _, _ = self.exercise(PACKS, extract="0", LIMIT_PACKS="6")
        self.assertEqual(set(installed), set(PACKS[:4]))

    def test_preexisting_staging_directory_is_preserved(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="collision",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], b"installed")

    def test_required_gsp_blob_fits_before_optional_packs(self):
        _, installed, _, _, _ = self.exercise(PACKS, extract="0", LIMIT_PACKS="5")
        self.assertEqual(set(installed), set(PACKS[:4]))

    def test_child_interruption_after_creation_cleans_up_pack(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="child_interrupted_create",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], b"installed")

    def test_interrupted_temporary_creation_cleans_up_pack(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="interrupted_create",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], b"installed")

    def test_signal_during_temporary_creation_preserves_encoder(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="signal_child",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], b"installed")

    def test_signal_during_temporary_cleanup_leaves_no_directory(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="interrupted_cleanup",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], b"installed")

    def test_stock_uvm_with_mounted_alias_aborts_before_detachment(self):
        for unload in ("0", "1"):
            with self.subTest(unload=unload):
                self.exercise(PACKS, STOCK_WITH_ALIAS="1", UNLOAD_STOCK=unload)

    def test_plain_nonctx_requires_complete_rows_within_the_loader_limit(self):
        for size in (0, 1, 9, 32776):
            with self.subTest(size=size):
                self.exercise(PACKS, nonctx=[("", size)], nonctx_warning=True)
        for size in (8, 32768):
            with self.subTest(size=size):
                self.exercise(PACKS, nonctx=[("", size)])

    def test_invalid_nonctx_shadows_a_valid_lower_priority_copy(self):
        self.exercise(PACKS, nonctx=[("updates", 1), ("", 8)], nonctx_warning=True)

    def test_valid_nonctx_shadows_an_invalid_lower_priority_copy(self):
        self.exercise(PACKS, nonctx=[("updates", 8), ("", 1)])

    def test_plain_golden_assets_require_complete_rows_within_loader_limit(self):
        for asset, row in (("sw_ctx.bin", 12), ("sw_bundle_init.bin", 8), ("sw_method_init.bin", 8)):
            for size in (1, row + 1, 4097 * row):
                with self.subTest(asset=asset, size=size):
                    self.exercise(PACKS, nonctx=[("", size)], gr_asset=asset, nonctx_warning=True)
            for size in (row, 4096 * row):
                with self.subTest(asset=asset, size=size):
                    self.exercise(PACKS, nonctx=[("", size)], gr_asset=asset)

    def test_failed_temporary_cleanup_is_reported_and_retried(self):
        _, installed, _, _, _ = self.exercise(PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="cleanup_fails")
        self.assertEqual(installed["gp107-nvenc.fw"], pack_contents("gp107-nvenc.fw", "staged"))

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_compressed_ctx_requires_complete_decoded_rows(self):
        for size in (1, 12, 4096 * 12, 4097 * 12):
            with self.subTest(size=size):
                self.exercise(
                    PACKS, nonctx=[("", size)], gr_asset="sw_ctx.bin",
                    compressed_xz=True, nonctx_warning=size in (1, 4097 * 12),
                )

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_compressed_ctx_warns_for_unsupported_xz_check(self):
        self.exercise(
            PACKS, nonctx=[("", 12)], gr_asset="sw_ctx.bin",
            compressed_xz=True, xz_checks={"": lzma.CHECK_CRC64},
            xz_diagnostic="unsupported XZ integrity check", nonctx_warning=True,
        )

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_compressed_ctx_with_supported_bcj_filter(self):
        self.exercise(
            PACKS, nonctx=[("", 12)], gr_asset="sw_ctx.bin", compressed_xz=True,
            xz_filters=[{"id": lzma.FILTER_X86}, {"id": lzma.FILTER_LZMA2}],
        )

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_compressed_ctx_rejects_delta(self):
        self.exercise(
            PACKS, nonctx=[("", 12)], gr_asset="sw_ctx.bin", compressed_xz=True,
            xz_filters=[{"id": lzma.FILTER_DELTA}, {"id": lzma.FILTER_LZMA2}],
            xz_diagnostic="unsupported XZ filter", nonctx_warning=True,
        )

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_compressed_ctx_retries_after_decoder_rejection(self):
        self.exercise(
            PACKS, nonctx=[("updates", 12), ("", 12)], gr_asset="sw_ctx.bin",
            compressed_xz=True, xz_checks={"updates": lzma.CHECK_CRC64},
            xz_diagnostic="unsupported XZ integrity check",
        )

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_compressed_ctx_does_not_retry_after_parser_rejection(self):
        self.exercise(
            PACKS, nonctx=[("updates", 1), ("", 12)], gr_asset="sw_ctx.bin",
            compressed_xz=True, nonctx_warning=True,
        )

    def test_cleanup_retry_preserves_ownership_when_rmdir_fails(self):
        _, installed, _, _, _ = self.exercise(
            PACKS, extract="0", existing_encoder=True, OPTIONAL_COPY="marker_recovery",
        )
        self.assertEqual(installed["gp107-nvenc.fw"], pack_contents("gp107-nvenc.fw", "staged"))

    def test_truncated_gp107_pack_is_reextracted(self):
        pack = "gp107-nvenc.fw"
        args, installed, _, _, _ = self.exercise(PACKS, truncated=(pack,))
        self.assertEqual(args, [f"--rm-object /usr/src/{RM_OBJECT} --gp107-nvenc"])
        self.assertEqual(installed[pack], pack_contents(pack, "extracted"))

    def test_truncated_gp107_pack_preserves_installed_copy(self):
        pack = "gp107-nvenc.fw"
        args, installed, _, _, _ = self.exercise(
            [pack, "gp10x.fw"], extract="0", existing_encoder=True, truncated=(pack,),
        )
        self.assertEqual(args, [])
        self.assertEqual(installed, {pack: b"installed", "gp10x.fw": b"staged"})

    def test_uvm_sysfs_compat_install_options(self):
        cases = (
            ("standalone defaults", None, None, {}, ["uvm_sysfs_compat=1"]),
            ("side by side", "0", "0", {}, []),
            ("without node binding", "0", "1", {}, []),
            ("without modprobe configuration", "1", "0", {}, []),
            ("keep stock loaded", "1", "1", {"UNLOAD_STOCK": "0"}, []),
            ("explicit override", "1", "1", {"MODPROBE_ARGS": "runtime_engines=1 uvm_sysfs_compat=0"},
             ["uvm_sysfs_compat=1", "uvm_sysfs_compat=0"]),
        )
        for name, bind_nodes, configure_modprobe, settings, expected in cases:
            with self.subTest(name=name):
                _, _, loaded, config, _ = self.exercise(
                    PACKS, BIND_DEV_NODES=bind_nodes, CONFIGURE_MODPROBE=configure_modprobe, **settings,
                )
                self.assertEqual([arg for arg in loaded if arg.startswith("uvm_sysfs_compat=")], expected)
                if configure_modprobe == "0":
                    self.assertIsNone(config)
                else:
                    self.assertIsNotNone(config)
                    directives = [line.split() for line in config.splitlines()]
                    saved = [words[2:] for words in directives if words[:2] == ["options", "nvidia_rs"]]
                    self.assertEqual(saved, [loaded])

    def test_autoload_is_opt_in(self):
        # Boot autoload and the stock blacklist go together: leaving them on by default
        # boots a driver that has no framebuffer yet with nothing behind it.
        _, _, _, config, autoload = self.exercise(
            PACKS, CONFIGURE_MODPROBE="1", BIND_DEV_NODES="1")
        self.assertIsNotNone(config)
        self.assertNotIn("blacklist", config)
        self.assertNotIn("install nvidia", config)
        self.assertIsNone(autoload)
        # Trial mode does not autoload nvidia_rs, so the boot-time binder would wait
        # for a control node nobody creates and fail; it must stay disabled.
        self.assertIn("disable nvdriver-devnodes.service", " ".join(self.last_systemctl))
        self.assertFalse(self.last_policy_lock_left)

        _, _, _, config, autoload = self.exercise(
            PACKS, CONFIGURE_MODPROBE="1", BIND_DEV_NODES="1", AUTOLOAD="1")
        self.assertIn("blacklist nvidia\n", config)
        self.assertIn("install nvidia /bin/false\n", config)
        self.assertEqual(autoload.splitlines()[0], "nvidia_rs")
        self.assertIn("enable nvdriver-devnodes.service", " ".join(self.last_systemctl))

        # A rerun with BIND_DEV_NODES=0 installs nothing, but must still disable the unit
        # an earlier opt-in run enabled: at boot it would wait 60 s for a control node
        # that nothing creates and then delay the services ordered after it.
        self.exercise(PACKS, CONFIGURE_MODPROBE="1", BIND_DEV_NODES="0", unit_present=True)
        self.assertIn("disable nvdriver-devnodes.service", " ".join(self.last_systemctl))
        self.assertFalse(self.last_policy_lock_left)

        # A host that manages module loading itself (CONFIGURE_MODPROBE=0) keeps the
        # binder: nvidia_rs still loads at boot, and only the unit creates the
        # /dev/nvidia* nodes its workloads open.
        self.exercise(PACKS, CONFIGURE_MODPROBE="0", BIND_DEV_NODES="1")
        self.assertIn("enable nvdriver-devnodes.service", " ".join(self.last_systemctl))
        self.assertFalse(self.last_policy_lock_left)

        # Converting a takeover to trial removes the autoload entry before it drops the
        # blacklist: an interrupted conversion then boots with stock still blocked and
        # nothing loading nvidia_rs, which keeps the console. The reverse order would
        # leave nvidia_rs_drm (fbdev=0) able to claim the display ahead of the stock
        # driver that trial mode is supposed to bring back.
        self.exercise(PACKS, CONFIGURE_MODPROBE="1", BIND_DEV_NODES="0", stale_autoload=True)
        self.assertNotIn("modules-load.d/nvdriver.conf", self.last_etc)
        self.assertNotIn("blacklist", self.last_etc["modprobe.d/nvdriver.conf"])
        self.assertLess(self.last_order.index("rm /etc/modules-load.d/nvdriver.conf"),
                        self.last_order.index("write-modprobe"))

        # An all-off rerun writes no configuration file, but the binder reconcile still
        # touches systemd state, so it has to take the same lock an opt-in install does:
        # otherwise its disable can land right after that install enabled the unit.
        self.exercise(PACKS, unit_present=True)
        self.assertIn("disable nvdriver-devnodes.service", " ".join(self.last_systemctl))
        self.assertIn("mkdir /work/policy.lock", self.last_order)
        self.assertFalse(self.last_policy_lock_left)


if __name__ == "__main__":
    unittest.main()
