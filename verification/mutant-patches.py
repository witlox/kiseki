#!/usr/bin/env python3
"""Every planted bug in verification/mutants/ still fits the code.

A patch that no longer applies proves nothing: nobody can run it, and the test
that it stood for may have lost its teeth since.

  mutant-patches.py                 the gate: every patch applies (git apply --check)
  mutant-patches.py --remake BASE   write those that don't apply anew, by a three-way merge
                                    from BASE, a commit where they did. What cannot be merged
                                    is listed: plant that bug by hand, or remove the patch if
                                    the code it was in is gone.

A patch that was written anew counts only after its test was seen to fail with it.
"""
import concurrent.futures
import difflib
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
MUTANTS = ROOT / "verification" / "mutants"


def git(*args, cwd=ROOT):
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True)


def stale():
    patches = sorted(MUTANTS.glob("*.patch"))
    if not patches:
        sys.exit("mutant-patches: no patches found, nothing was checked")
    with concurrent.futures.ThreadPoolExecutor() as pool:
        fits = pool.map(lambda p: git("apply", "--check", str(p)).returncode == 0, patches)
        return len(patches), [p for p, fit in zip(patches, fits) if not fit]


def remade(patch, base):
    """The same change to today's code, or None."""
    text = patch.read_text()
    out = ""
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
        tmp = pathlib.Path(tmp)
        files = re.findall(r"^\+\+\+ b/(\S+)", text, re.M)
        for file in files:
            (tmp / file).parent.mkdir(parents=True, exist_ok=True)
            (tmp / file).write_text(git("show", f"{base}:{file}").stdout)
        before = {file: (tmp / file).read_text() for file in files}
        inside = tmp.relative_to(ROOT)
        if git("apply", f"--directory={inside}", "--unsafe-paths", str(patch)).returncode:
            return None
        for file in files:
            now = (ROOT / file).read_text()
            old, new, cur = tmp / "old", tmp / "new", tmp / "cur"
            old.write_text(before[file])
            new.write_text((tmp / file).read_text())
            cur.write_text(now)
            merged = git("merge-file", "-p", str(cur), str(old), str(new))
            if merged.returncode or merged.stdout == now:
                return None
            out += "".join(
                difflib.unified_diff(
                    now.splitlines(True), merged.stdout.splitlines(True), f"a/{file}", f"b/{file}"
                )
            )
    head = text[: re.search(r"^(diff --git|--- )", text, re.M).start()]
    return head + out


def main():
    total, old = stale()
    if sys.argv[1:2] == ["--remake"]:
        for patch in old:
            new = remade(patch, sys.argv[2])
            if new:
                patch.write_text(new)
            print("remade " if new else "BY HAND", patch.stem)
        return
    for patch in old:
        print(f"does not apply: {patch.relative_to(ROOT)}")
    if old:
        sys.exit(f"mutant-patches: {len(old)} of {total} no longer fit the code; see --remake")
    print(f"mutant-patches: all {total} apply")


if __name__ == "__main__":
    main()
