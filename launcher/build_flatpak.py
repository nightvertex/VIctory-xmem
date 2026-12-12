#!/usr/bin/env python3
"""Build and install Xmemlauncher into a Flatpak or local prefix.

Compiles Blueprint templates to GtkBuilder XML, bundles GResources, compiles
and validates GSettings schemas, installs SVG icons, desktop entry, AppStream
MetaInfo (validated with `desktop-file-validate` and `appstreamcli`), Python
package files, and the executable launcher script.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

APP_ID = "io.github.tim_van_oudheusden.Xmemlauncher"
PREFIX_PATH = "/io/github/tim_van_oudheusden/Xmemlauncher"
VERSION = "0.3.2"


def _render(src: Path, dst: Path) -> None:
    text = src.read_text(encoding="utf-8")
    rendered = (
        text.replace("@APP_ID@", APP_ID)
        .replace("@PREFIX_PATH@", PREFIX_PATH)
        .replace("@VERSION@", VERSION)
    )
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_text(rendered, encoding="utf-8")


def _run(cmd: list[str], *, cwd: Path | None = None) -> None:
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=cwd, check=True)


def build_and_install(source_root: Path, prefix: Path, *, validate: bool = True) -> None:
    data_dir = source_root / "data"
    pkg_src = source_root / "victory_launcher"

    bindir = prefix / "bin"
    datadir = prefix / "share"
    pkgdatadir = datadir / "xmemlauncher"
    apps_dir = datadir / "applications"
    metainfo_dir = datadir / "metainfo"
    schemas_dir = datadir / "glib-2.0" / "schemas"
    scalable_icons = datadir / "icons" / "hicolor" / "scalable" / "apps"
    symbolic_icons = datadir / "icons" / "hicolor" / "symbolic" / "apps"

    for directory in (
        bindir,
        pkgdatadir,
        apps_dir,
        metainfo_dir,
        schemas_dir,
        scalable_icons,
        symbolic_icons,
    ):
        directory.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="xmemlauncher-build-") as tmp:
        stage = Path(tmp)
        ui_src_stage = stage / "blp"
        ui_out_stage = stage / "ui"
        ui_src_stage.mkdir(parents=True)
        ui_out_stage.mkdir(parents=True)

        # 1. Compile Blueprint templates -> .ui
        blp_inputs: list[Path] = []
        for blp_txt in sorted((data_dir / "ui").glob("*.blp.txt")):
            blp_name = blp_txt.name[: -len(".txt")]
            dst_blp = ui_src_stage / blp_name
            _render(blp_txt, dst_blp)
            blp_inputs.append(dst_blp)

        _run(
            [
                "blueprint-compiler",
                "batch-compile",
                "--minify",
                str(ui_out_stage),
                str(ui_src_stage),
                *[str(p) for p in blp_inputs],
            ]
        )

        # 2. CSS, MetaInfo, Desktop, GSchema, GResource
        _render(data_dir / "ui" / "style.css.txt", ui_out_stage / "style.css")

        metainfo_staged = stage / f"{APP_ID}.metainfo.xml"
        _render(data_dir / "metainfo.xml.txt", metainfo_staged)
        shutil.copy2(metainfo_staged, metainfo_dir / f"{APP_ID}.metainfo.xml")

        desktop_staged = stage / f"{APP_ID}.desktop"
        _render(data_dir / "desktop.txt", desktop_staged)
        shutil.copy2(desktop_staged, apps_dir / f"{APP_ID}.desktop")

        schema_staged = stage / f"{APP_ID}.gschema.xml"
        _render(data_dir / "gschema.xml.txt", schema_staged)
        shutil.copy2(schema_staged, schemas_dir / f"{APP_ID}.gschema.xml")

        gresource_xml = stage / "xmemlauncher.gresource.xml"
        _render(data_dir / "gresource.xml.txt", gresource_xml)
        _run(
            [
                "glib-compile-resources",
                f"--sourcedir={stage}",
                f"--target={pkgdatadir / 'xmemlauncher.gresource'}",
                str(gresource_xml),
            ]
        )

        # 3. Compile GSettings schema (both installed dir and validation check)
        _run(["glib-compile-schemas", "--strict", str(schemas_dir)])

        # 4. Install icons
        _render(data_dir / "icons" / "app-icon.svg.txt", scalable_icons / f"{APP_ID}.svg")
        _render(
            data_dir / "icons" / "app-icon-symbolic.svg.txt",
            symbolic_icons / f"{APP_ID}-symbolic.svg",
        )

        # 5. Validate desktop & metainfo when tools are available
        if validate:
            if shutil.which("desktop-file-validate"):
                _run(["desktop-file-validate", str(apps_dir / f"{APP_ID}.desktop")])
            if shutil.which("appstreamcli"):
                _run(
                    [
                        "appstreamcli",
                        "validate",
                        "--no-net",
                        "--explain",
                        str(metainfo_dir / f"{APP_ID}.metainfo.xml"),
                    ]
                )

    # 6. Install Python package
    dst_pkg = pkgdatadir / "victory_launcher"
    if dst_pkg.exists():
        shutil.rmtree(dst_pkg)
    shutil.copytree(
        pkg_src,
        dst_pkg,
        ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "*.pyo"),
    )

    # 7. Install executable launcher entrypoint
    launcher_bin = bindir / "xmemlauncher"
    launcher_bin.write_text(
        f"""#!/usr/bin/env python3
import os
import sys

PKGDATADIR = {str(pkgdatadir)!r}
os.environ.setdefault("LAUNCHER_DATA_DIR", PKGDATADIR)
if PKGDATADIR not in sys.path:
    sys.path.insert(0, PKGDATADIR)

from victory_launcher.application import main

sys.exit(main())
""",
        encoding="utf-8",
    )
    os.chmod(launcher_bin, 0o755)
    print(f"Installed Xmemlauncher into {prefix}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="Build and install Xmemlauncher")
    parser.add_argument("--prefix", type=Path, default=Path("/app"))
    parser.add_argument("--no-validate", action="store_true")
    args = parser.parse_args()
    build_and_install(Path(__file__).resolve().parent, args.prefix, validate=not args.no_validate)


if __name__ == "__main__":
    main()
