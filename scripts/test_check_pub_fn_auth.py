#!/usr/bin/env python3
"""Self-test for check_pub_fn_auth.py: it must pass on a clean fixture and
fail on each violation it exists to catch. Run: python3 scripts/test_check_pub_fn_auth.py
"""

import pathlib
import shutil
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
SCRIPT = HERE / "check_pub_fn_auth.py"

DEPLOYED = "CCDMRUZ2JSP7LKGKE7MGOTLKM26IMX6OYJBD7XQHZPKFZMXKOZ32OZ7A"
STRAY = "CDPSQANQMGKE4XRVRZHE57HBWKRJ6KKWAUJ6TBVMZYJ47GZTIOO2KLT4"

README = f"""# fixture

## Deployed addresses (Testnet)

| Contract | Address |
|---|---|
| Compliance | `{DEPLOYED}` |

## Tech stack
"""

LIB_OK = """#![no_std]
impl C {
    pub fn __constructor(env: Env, admin: Address) {
        env.storage().instance().set(&K, &admin);
    }

    /// Admin-only.
    pub fn pause(env: Env) {
        Self::require_admin(&env);
    }

    /// Permissionless. Read-only.
    pub fn is_paused(env: Env) -> bool {
        false
    }
}

#[cfg(test)]
mod test {
    impl Mock {
        pub fn init(env: Env) {}
    }
}
"""

LIB_CFG_TEST_ABOVE_IMPL = LIB_OK.replace(
    "#![no_std]\n", "#![no_std]\n#[cfg(test)]\nextern crate std;\n"
).replace("    /// Permissionless. Read-only.\n    pub fn is_paused", "    pub fn is_paused")

LIB_UNGATED = LIB_OK.replace(
    "    /// Permissionless. Read-only.\n    pub fn is_paused",
    "    pub fn is_paused",
)


def run_fixture(lib, readme=README, extra=None):
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        (root / "scripts").mkdir()
        shutil.copy(SCRIPT, root / "scripts" / SCRIPT.name)
        src = root / "contracts" / "c" / "src"
        src.mkdir(parents=True)
        (src / "lib.rs").write_text(lib)
        (root / "README.md").write_text(readme)
        snap = root / "contracts" / "c" / "test_snapshots"
        snap.mkdir()
        (snap / "t.1.json").write_text(f'{{"id": "{STRAY}"}}')
        for rel, text in (extra or {}).items():
            (root / rel).write_text(text)
        subprocess.run(["git", "init", "-q"], cwd=root, check=True)
        subprocess.run(["git", "add", "-A"], cwd=root, check=True)
        res = subprocess.run(
            [sys.executable, "-I", str(root / "scripts" / SCRIPT.name)],
            cwd=root, capture_output=True, text=True,
        )
        return res.returncode, res.stderr


def main():
    cases = [
        ("clean fixture passes (constructor, test mocks, snapshots exempt)", run_fixture(LIB_OK), 0, None),
        ("ungated pub fn fails", run_fixture(LIB_UNGATED), 1, "pub fn is_paused"),
        ("ungated pub fn below a non-module #[cfg(test)] still fails", run_fixture(LIB_CFG_TEST_ABOVE_IMPL), 1, "pub fn is_paused"),
        ("stray contract id in a tracked file fails", run_fixture(LIB_OK, extra={"notes.md": STRAY}), 1, STRAY),
        ("missing deployed-addresses heading fails", run_fixture(LIB_OK, readme="# fixture\n"), 1, "missing 'Deployed Addresses'"),
    ]
    failed = 0
    for name, (code, err), want_code, want_text in cases:
        ok = code == want_code and (want_text is None or want_text in err)
        print(f"{'PASS' if ok else 'FAIL'}: {name}")
        if not ok:
            failed += 1
            print(f"  exit={code} stderr={err!r}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
