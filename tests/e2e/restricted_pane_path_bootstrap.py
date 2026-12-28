"""Start the usual e2e backend with a fixture-owned shell search path."""

import os
import runpy
import shutil
from pathlib import Path


def main() -> None:
    path = Path(os.environ["PATH"].split(os.pathsep, 1)[0])
    if not path.is_absolute() or shutil.which("sh", path=str(path)) != str(path / "sh"):
        raise RuntimeError("the restricted worker PATH must provide sh")
    if shutil.which("zsh", path=str(path)) is not None:
        raise RuntimeError("the restricted worker PATH must omit zsh")
    os.environ["PATH"] = str(path)
    os.environ["SHELL"] = str(path / "sh")
    runpy.run_path(str(Path(__file__).with_name("readiness_bootstrap.py")), run_name="__main__")


if __name__ == "__main__":
    main()
