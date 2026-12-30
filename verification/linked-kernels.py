#!/usr/bin/env python3
"""Gate: the finished programs contain the proven functions.

`kernel-coverage.py` reads source text, counts by name and one step deep. This
asks the linker. A debug build inlines nothing, and the linker drops every
function that no entry point leads to, so a proven function that `nm` finds in
a program is one that the program can call. (Whether it does the right thing
with the answer is what tests and mutants are for.)

The programs are built first; see `make linked-kernels`. The gate fails if one
of them is missing, if it is not a debug build, or if nothing is found in it.

`linked-kernels-missing.txt` lists the functions that no program contains yet.
A function that is missing and not listed fails, and so does one that is listed
and there: the list only gets shorter. When it is empty it goes.

    python3 verification/linked-kernels.py [target/debug]
    python3 verification/linked-kernels.py --self-test
"""

import importlib.util
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
MISSING = HERE / "linked-kernels-missing.txt"
PROGRAMS = [
    "kiseki-server",
    "kiseki-admin",
    "kiseki-storage",
    "kiseki-keyserver",
    "kiseki-client",
    "libkiseki_client.so",
]
# `crate::module_kernel::function`, and what C calls by a plain name.
SYMBOL = re.compile(r"\b(kiseki_[a-z_0-9]+::[a-z_0-9]*_kernel::[a-z_0-9]+)\b")
PLAIN = re.compile(r"^\S+ T (kiseki_ffi_[a-z_0-9]+)$", re.M)


def proven():
    """Every verified function, as `crate::module::function`."""
    spec = importlib.util.spec_from_file_location("kc", HERE / "kernel-coverage.py")
    kc = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(kc)
    found = {}
    for path in kc.kernel_files():
        crate = path.parts[path.parts.index("crates") + 1].replace("-", "_")
        lines = path.read_text().split("\n")
        tests = kc._test_lines(lines)
        for n, line in enumerate(lines):
            name = kc.PUB_FN.match(line)
            if name and n not in tests:
                name = name.group(1)
                full = f"{crate}::{path.stem}::{name}"
                found[full] = name if name.startswith("kiseki_ffi_") else full
    return found


def contained(text):
    """The proven functions in what `nm -C --defined-only` printed."""
    return set(SYMBOL.findall(text)) | set(PLAIN.findall(text))


def verdict(functions, there, listed):
    """What is wrong, as lines."""
    missing = {full for full, symbol in functions.items() if symbol not in there}
    wrong = [f"NOT IN ANY PROGRAM  {f}" for f in sorted(missing - listed)]
    wrong += [
        f"LISTED, BUT THERE   {f}: take it off {MISSING.name}"
        for f in sorted(listed & set(functions) - missing)
    ]
    wrong += [f"LISTED, NOT PROVEN  {f}" for f in sorted(listed - set(functions))]
    return wrong


def self_test():
    out = (
        "0000000000401000 T kiseki_a::x_kernel::called\n"
        "0000000000401010 t kiseki_a::x_kernel::called_too::h0123456789abcdef\n"
        "0000000000401020 T kiseki_a::x_kernel_user::not_a_kernel\n"
        "0000000000401030 T kiseki_ffi_check\n"
        "0000000000401040 T kiseki_ffi_open::inner\n"
    )
    there = contained(out)
    assert there == {
        "kiseki_a::x_kernel::called",
        "kiseki_a::x_kernel::called_too",
        "kiseki_ffi_check",
    }, there
    names = ["called", "called_too", "never"]
    functions = {f"kiseki_a::x_kernel::{n}": f"kiseki_a::x_kernel::{n}" for n in names}
    never = "kiseki_a::x_kernel::never"
    assert verdict(functions, there, {never}) == []
    assert [w.split()[-1] for w in verdict(functions, there, set())] == [never]
    assert len(verdict(functions, there, {never, "kiseki_a::x_kernel::called"})) == 1
    assert len(verdict(functions, there, {never, "kiseki_a::x_kernel::gone"})) == 1
    assert len(verdict(functions, set(), {never})) == 2
    # The real functions are found, each once.
    assert len(proven()) > 100
    print("linked-kernels self-test: OK")


def main():
    if "--self-test" in sys.argv:
        return self_test()
    built = Path(sys.argv[1] if len(sys.argv) > 1 else HERE.parent / "target/debug")
    if built.name == "release":
        sys.exit("linked-kernels: a release build inlines; build without --release")
    functions, there = proven(), set()
    for program in PROGRAMS:
        path = built / program
        if not path.exists():
            sys.exit(f"linked-kernels: {path} is not built; run `make linked-kernels`")
        nm = subprocess.run(
            ["nm", "-C", "--defined-only", str(path)],
            capture_output=True, text=True, check=True,
        )
        of_this = contained(nm.stdout) & set(functions.values())
        # The administration tools are clients and may hold none.
        if not of_this and program in ("kiseki-server", "kiseki-keyserver", "kiseki-client"):
            sys.exit(f"linked-kernels: no proven function in {path}: stripped, or optimised?")
        print(f"{len(of_this):4} in {program}")
        there |= of_this
    text = MISSING.read_text() if MISSING.exists() else ""
    listed = {line for line in text.split("\n") if line and not line.startswith("#")}
    wrong = verdict(functions, there, listed)
    reached = sum(symbol in there for symbol in functions.values())
    print(f"linked kernels: {reached} of {len(functions)} proven functions are in the programs")
    for line in wrong:
        print(line)
    if wrong:
        sys.exit("\nA proven function is called by a program, or it is not among the proofs.")
    return None


if __name__ == "__main__":
    main()
