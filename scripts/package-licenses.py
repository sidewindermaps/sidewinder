"""Run from the workspace root after cargo build. Include build dependencies too."""
import json
from pathlib import Path
import shutil
import subprocess
import sys


def package(out, target):
    metadata = subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked", "--offline",
        "--filter-platform", target,
    ])
    out.mkdir(parents=True, exist_ok=True)
    for name in ("LICENSE", "NOTICE", "LICENSE-COMMERCIAL.md"):
        shutil.copyfile(name, out / name)
    shutil.copytree("LICENSES", out / "LICENSES")
    for crate in json.loads(metadata)["packages"]:
        if not crate["source"]:
            continue
        root = Path(crate["manifest_path"]).parent
        dest = out / "LICENSES" / f'{crate["name"]}-{crate["version"]}'
        dest.mkdir()
        for path in root.iterdir():
            if path.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")):
                if path.is_dir():
                    shutil.copytree(path, dest / path.name)
                else:
                    shutil.copyfile(path, dest / path.name)
        if not any(p.name.upper().startswith(("LICENSE", "LICENCE", "COPYING")) for p in dest.iterdir()):
            raise SystemExit(f"Review missing license text for {dest.name}")


if __name__ == "__main__":
    package(Path(sys.argv[1]), sys.argv[2])
