"""Exercise installer configuration and pre-GSP firmware staging in a private namespace."""
import gzip
import lzma
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SANDBOX_PATH = "/usr/bin:/bin"
SANDBOX_ZSTD = shutil.which("zstd", path=SANDBOX_PATH)
PACKS = ("gv100.fw", "gm20x.fw", "gp100.fw", "gp10x.fw", "gp104-runtime.fw", "gp107-acr.fw", "gp107-pmu.fw", "gp107-nvenc.fw")
FIRMWARE = Path("nvidia-rs/580.178.04")
STAGED = Path("target/firmware") / FIRMWARE
RM_OBJECT = Path("nvidia-580.178.04/nvidia/nv-kernel.o_binary")
def pack_contents(name, phase):
    return f"{phase}:{name}".encode() if name.startswith("gp107-") else phase.encode()


HOOKS = r"""
make() { :; }
lsmod() {
    if [ "${MISSING_ROLLBACK_IMAGE:-0}" = 1 ]; then
        echo "nvidia_rs_drm 1 0"
    fi
}
mokutil() { return 1; }
mountpoint() { return 1; }
systemctl() { return 1; }
modinfo() { echo fixture; }
timeout() {
    if [[ $* == "5s xz -dc "* ]]; then
        # xz_gr_bytes passes the input on stdin and keeps its pathname local.
        printf '%s\n' "$path" >> /work/xz-decodes
        if [[ "$path" == "${TIMEOUT_XZ_PATH:-}" ]]; then return 124; fi
    fi
    command timeout "$@"
}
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
    # The module and firmware trees share one filesystem. Each fixture file
    # consumes one block, including optional packs copied into staging.
    if [[ -n "${INSTALL_BLOCKS:-}" && $1 == install && $2 == -m ]]; then
        case "${!#}" in
            /lib/firmware/*|/lib/modules/*)
                (( INSTALL_BLOCKS > 0 )) || return 1
                INSTALL_BLOCKS=$((INSTALL_BLOCKS - 1))
                printf 'installed %s\n' "${4##*/}" >> /work/order.log ;;
        esac
    fi
    case "$1:${!#}" in
        install:/lib/firmware/*|mv:/lib/firmware/*|mktemp:/lib/firmware/*|/usr/bin/python3:*) "$@" ;;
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
        mkdir:*|rm:*)
            printf '%s\n' "$1 ${!#}" >> /work/order.log
            "$@" ;;
        systemctl:*) printf '%s\n' "$*" >>/work/systemctl.log; return 0 ;;
        bash:--list-bound)
            if [ -d /sys/module/nvidia_uvm ]; then echo nvidia-uvm; fi ;;
        bash:nvidia-uvm) "$@" ;;
        install:*|depmod:*|bash:--bind) return 0 ;;
        *) echo "unexpected sudo command: $*" >&2; return 98 ;;
    esac
}
"""


class RollbackPolicy(unittest.TestCase):
    def test_confirm_running_kernel_without_lockdown(self):
        source = (ROOT / "install.sh").read_text()
        policy = source[source.index("rollback_signature_policy()"):source.index("matching_module_image()")]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sig = root / "sig_enforce"
            lockdown = root / "lockdown"
            config = root / "config.gz"
            policy = policy.replace("/sys/module/module/parameters/sig_enforce", shlex.quote(str(sig)))
            policy = policy.replace("/sys/kernel/security/lockdown", shlex.quote(str(lockdown)))
            policy = policy.replace("/proc/config.gz", shlex.quote(str(config)))

            def check(expected):
                result = subprocess.check_output(
                    ["bash", "-c", policy + "\nrollback_signature_policy"], text=True
                )
                self.assertEqual(result.strip(), expected)

            sig.write_text("N\n")
            check("unknown")
            config.write_bytes(gzip.compress(b"CONFIG_SECURITY_LOCKDOWN_LSM=y\n"))
            check("unknown")
            config.write_bytes(gzip.compress(b"# CONFIG_SECURITY_LOCKDOWN_LSM is not set\n"))
            check("permissive")
            lockdown.write_text("unrecognized\n")
            check("unknown")
            lockdown.write_text("none [integrity] confidentiality\n")
            check("enforced")
            lockdown.unlink()
            sig.write_text("Y\n")
            check("enforced")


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
        probe = subprocess.run([*cls.sandbox, "/usr/bin/true"], check=False, capture_output=True, timeout=15)
        if probe.returncode:
            raise unittest.SkipTest("requires unprivileged user namespaces")

    def exercise(self, staged, extract="1", unit_present=False, stale_autoload=False, *,
                 gp107_sw_ctx=None, stock_uvm=False, **settings):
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
            (work / "hooks.sh").write_text(HOOKS)
            (work / "sys/module/nvidia_rs").mkdir(parents=True)
            (work / "sys/module/nvidia_rs/srcversion").write_text("fixture\n")
            (work / "firmware").mkdir()
            (work / "boot").mkdir()
            if gp107_sw_ctx:
                release = subprocess.check_output(["uname", "-r"], text=True).strip()
                config = "CONFIG_FW_LOADER_COMPRESS_XZ=y\n"
                if any(suffix == ".zst" for _, suffix in gp107_sw_ctx):
                    config += "CONFIG_FW_LOADER_COMPRESS_ZSTD=y\n"
                (work / "boot" / f"config-{release}").write_text(config)
                device = work / "sys/bus/pci/devices/0000:01:00.0"
                device.mkdir(parents=True)
                (device / "vendor").write_text("0x10de\n")
                (device / "device").write_text("0x1cba\n")
                for (directory, suffix), payload in gp107_sw_ctx.items():
                    firmware = work / "firmware" / directory / f"nvidia/gp107/gr/sw_ctx.bin{suffix}"
                    firmware.parent.mkdir(parents=True, exist_ok=True)
                    firmware.write_bytes(payload)
            obj = work / "src" / RM_OBJECT
            obj.parent.mkdir(parents=True)
            obj.touch()
            if staged:
                (work / STAGED).mkdir(parents=True, exist_ok=True)
            for name in staged:
                (work / STAGED / name).write_bytes(pack_contents(name, "staged"))
            (work / "tools").mkdir()
            shutil.copyfile(ROOT / "tools/install_host_helpers.sh", work / "tools/install_host_helpers.sh")
            # install.sh sources the AD102 boot-firmware stager (#502); it has its own test (test_stage_ad102.py) and
            # stages nothing for the pre-GSP packs checked here
            (work / "tools/stage_ad102_firmware.sh").write_text("stage_ad102_firmware() { :; }\n")
            (work / "tools/extract_gv100_firmware.py").write_text(f"""
from pathlib import Path
import sys

with Path("extract-args").open("a") as log:
    print(*sys.argv[1:], file=log)
family = sys.argv[-1].removeprefix("--")
stage = Path({str(STAGED)!r})
stage.mkdir(parents=True, exist_ok=True)
for name in {PACKS!r} if family == "all" else (f"{{family}}.fw",):
    (stage / name).write_bytes(f"extracted:{{name}}".encode() if name.startswith("gp107-") else b"extracted")
""")
            options = []
            if stock_uvm:
                (work / "sys/module/nvidia_uvm").mkdir()
                shutil.copyfile(ROOT / "tools/bind_dev_nodes.sh", work / "tools/bind_dev_nodes.sh")
                options.extend(["--symlink", "/dev/null", "/dev/nvidia-rs-uvm"])
            for name, value in {"BIND_DEV_NODES": "0", "CONFIGURE_MODPROBE": "0", **settings}.items():
                if value is not None:
                    options.extend(["--setenv", name, value])
            proc = subprocess.run([
                *self.sandbox, "--tmpfs", "/tmp", "--dev", "/dev", "--ro-bind", str(work / "sys"), "/sys",
                "--ro-bind", str(work / "src"), "/usr/src",
                "--bind", str(work / "etc"), "/etc",
                "--ro-bind", str(work / "boot"), "/boot",
                "--bind", str(work / "firmware"), "/usr/lib/firmware",
                "--bind", str(work), "/work", "--chdir", "/work", "--clearenv",
                "--setenv", "PATH", SANDBOX_PATH, "--setenv", "BASH_ENV", "/work/hooks.sh",
                "--setenv", "BUILD_BRIDGES", "0", "--setenv", "CONFIGURE_UDEV", "0",
                "--setenv", "SKIP_VOLTA_FOREVER", "1", "--setenv", "EXTRACT_FIRMWARE", extract,
                "--setenv", "NVDRIVER_POLICY_LOCK", "/work/policy.lock",
                *options,
                "/bin/bash", "/work/install.sh",
            ], check=False, capture_output=True, text=True, timeout=15)
            decodes = work / "xz-decodes"
            self.last_xz_decodes = decodes.read_text().splitlines() if decodes.exists() else []
            self.last_stderr = proc.stderr
            log = work / "systemctl.log"
            self.last_systemctl = log.read_text().splitlines() if log.exists() else []
            if stock_uvm or settings.get("MISSING_ROLLBACK_IMAGE") == "1":
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                return proc.stderr
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.last_policy_lock_left = (work / "policy.lock").exists()
            order = work / "order.log"
            self.last_order = order.read_text().splitlines() if order.exists() else []
            etc = work / "etc"
            self.last_etc = {str(path.relative_to(etc)): path.read_text()
                             for path in etc.rglob("*") if path.is_file()}
            args = work / "extract-args"
            installed = {pack.name: pack.read_bytes()
                         for pack in (work / "firmware" / FIRMWARE).glob("*.fw")}
            config = work / "modprobe.conf"
            autoload = work / "modules-load.conf"
            return (args.read_text().splitlines() if args.exists() else [], installed,
                    (work / "modprobe-args").read_text().splitlines(),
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
        self.assert_extracts_missing_packs(["gv100.fw"], ["gm20x", "gp100", "gp10x", "gp104-runtime", "gp107-acr", "gp107-pmu", "gp107-nvenc"])

    def test_extracts_with_no_staging_directory(self):
        self.assert_extracts_missing_packs([], ["all"])

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_gp107_xz_timeout_stops_root_search(self):
        valid = lzma.compress(bytes(12), check=lzma.CHECK_CRC32)
        updates = "/lib/firmware/updates/nvidia/gp107/gr/sw_ctx.bin.xz"
        self.exercise(PACKS, gp107_sw_ctx={("updates", ".xz"): valid, ("", ".xz"): valid},
                      TIMEOUT_XZ_PATH=updates)
        self.assertIn(f"could not check the decoded contents of {updates}", self.last_stderr)
        self.assertEqual(self.last_xz_decodes, [updates])

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_gp107_xz_bad_footer_uses_the_next_firmware_root(self):
        valid = lzma.compress(bytes(12), check=lzma.CHECK_CRC32)
        corrupt = valid[:-1] + bytes([valid[-1] ^ 1])
        self.exercise(PACKS, gp107_sw_ctx={("updates", ".xz"): corrupt, ("", ".xz"): valid})
        self.assertIn("corrupt XZ payload", self.last_stderr)
        self.assertNotIn("needs nvidia/gp107/gr/sw_ctx.bin", self.last_stderr)

    @unittest.skipUnless(shutil.which("xz", path=SANDBOX_PATH), "requires xz in sandbox")
    def test_gp107_later_plain_file_precedes_both_xz_copies(self):
        # Only the final plain copy has one complete 12-byte sw_ctx row.
        partial = lzma.compress(bytes(13), check=lzma.CHECK_CRC32)
        self.exercise(PACKS, gp107_sw_ctx={
            ("updates", ""): b"", ("", ""): bytes(12),
            ("updates", ".xz"): partial, ("", ".xz"): partial,
        })
        self.assertIn("sw_ctx.bin: empty or not a regular file", self.last_stderr)
        self.assertNotIn("needs nvidia/gp107/gr/sw_ctx.bin", self.last_stderr)

    @unittest.skipUnless(SANDBOX_ZSTD and shutil.which("xz", path=SANDBOX_PATH), "requires zstd and xz in sandbox")
    def test_gp107_later_zstd_file_precedes_xz_fallback(self):
        valid = subprocess.check_output([SANDBOX_ZSTD, "-cq", "--stream-size=12"], input=bytes(12), timeout=5)
        for later_zstd in (True, False):
            with self.subTest(later_zstd=later_zstd):
                # Only the fallback case should find a complete row in XZ.
                xz = lzma.compress(bytes(13 if later_zstd else 12), check=lzma.CHECK_CRC32)
                copies = {("updates", ".zst"): b"invalid", ("", ".xz"): xz}
                if later_zstd:
                    copies["", ".zst"] = valid
                self.exercise(PACKS, gp107_sw_ctx=copies)
                self.assertIn("sw_ctx.bin.zst: invalid header", self.last_stderr)
                self.assertNotIn("needs nvidia/gp107/gr/sw_ctx.bin", self.last_stderr)

    def test_required_modules_fit_before_optional_firmware(self):
        required = {name for name in PACKS if not name.startswith("gp107-")}
        modules = ("nvidia_rs.ko", "nvidia_rs_dma_retention.ko")
        _, installed, _, _, _ = self.exercise(PACKS, INSTALL_BLOCKS=str(len(required) + len(modules)))
        self.assertEqual(set(installed), required)
        for module in modules:
            self.assertIn(f"installed {module}", self.last_order)
        for name in set(PACKS) - required:
            self.assertIn(f"could not install optional firmware /lib/firmware/{FIRMWARE}/{name}",
                          self.last_stderr)

    def test_skips_extraction_when_all_packs_are_staged(self):
        args, installed, _, _, _ = self.exercise(PACKS)
        self.assertEqual(args, [])
        self.assertEqual(installed, {name: pack_contents(name, "staged") for name in PACKS})

    def test_extraction_opt_out_still_installs_staged_packs(self):
        args, installed, _, _, _ = self.exercise(["gv100.fw"], extract="0")
        self.assertEqual(args, [])
        self.assertEqual(installed, {"gv100.fw": b"staged"})

    def test_missing_rollback_image_does_not_stop_running_tuner(self):
        error = self.exercise(PACKS, MISSING_ROLLBACK_IMAGE="1")
        self.assertIn("no matching rollback image for loaded nvidia_rs_drm", error)
        self.assertNotIn("systemctl stop nvdriver-tune.service", self.last_systemctl)

        self.exercise(PACKS)
        self.assertIn("systemctl stop nvdriver-tune.service", self.last_systemctl)

    def test_existing_uvm_alias_rejects_loaded_nvidia_uvm(self):
        for unload in ("0", "1"):
            with self.subTest(unload=unload):
                error = self.exercise(PACKS, stock_uvm=True, UNLOAD_STOCK=unload)
                self.assertIn("stock NVIDIA kernel module (nvidia/nvidia_uvm/nvidia_drm) is loaded", error)
                self.assertIn("could not verify rollback restoration", error)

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
