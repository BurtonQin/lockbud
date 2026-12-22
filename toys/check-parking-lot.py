#!/usr/bin/env python3
"""Compile both parking_lot generations and require typed detector reports."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("driver", type=Path, help="built lockbud compiler wrapper")
args = parser.parse_args()
root = Path(__file__).resolve().parent.parent
driver = args.driver.resolve(strict=True)
toolchain = tomllib.loads((root / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
cargo = os.environ.get("CARGO", "cargo")
sysroot = subprocess.check_output(["rustup", "run", toolchain, "rustc", "--print", "sysroot"], text=True).strip()
env = os.environ.copy()
for variable in ("LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH"):
    env[variable] = str(Path(sysroot) / "lib") + os.pathsep + env.get(variable, "")
env.update(RUSTC_WRAPPER=str(driver), LOCKBUD_LOG="lockbud::callbacks=debug")
expected = {
    "mutex": ('"DoubleLock"', "ParkingLotMutex(i32)"),
    "rwlock": ('"DoubleLock"', "ParkingLotRead(i32)", "ParkingLotWrite(i32)"),
    "condvar": ('"CondvarDeadlock"', "parking_lot::Condvar::wait", "parking_lot::Condvar::notify", "ParkingLotMutex(i32)"),
    "clean": (),
    "callback_clean": (),
    "callback_locked": ('"DoubleLock"', "ParkingLotMutex(i32)"),
    "closure_locked": ('"DoubleLock"', "ParkingLotMutex(i32)"),
    "collection_locked": ('"DoubleLock"', "ParkingLotMutex(i32)"),
    "slot_locked": ('"DoubleLock"', "ParkingLotMutex(i32)"),
    "returned_slot_locked": ('"DoubleLock"', "ParkingLotMutex(i32)"),
}
with tempfile.TemporaryDirectory(prefix="lockbud-parking-lot-") as target:
    env["CARGO_TARGET_DIR"] = target
    for generation in ("012", "013"):
        manifest = root / "toys" / f"parking-lot-{generation}" / "Cargo.toml"
        for case, needles in expected.items():
            env["LOCKBUD_FLAGS"] = f"-k deadlock -l {case}"
            result = subprocess.run(
                [cargo, f"+{toolchain}", "build", "--locked", "--manifest-path", str(manifest), "--bin", case],
                env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            )
            log = result.stdout
            try:
                assert result.returncode == 0, f"compiler exited {result.returncode}"
                assert "Detecting deadlock" in log, "wrapper did not analyze this fixture"
                if needles:
                    assert f"crate {case} contains bugs:" in log, "missing fixture report"
                for needle in needles:
                    assert needle in log, f"missing report marker {needle}"
                if not needles:
                    for kind in ("DoubleLock", "ConflictLock", "CondvarDeadlock"):
                        assert f'"{kind}"' not in log, f"unexpected {kind} report"
            except AssertionError as error:
                raise SystemExit(f"parking_lot {generation}, {case}: {error}\n{log}") from error
            print(f"parking_lot {generation}, {case}: passed", flush=True)
