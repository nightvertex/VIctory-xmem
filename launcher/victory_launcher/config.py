"""Application constants and installation path helpers for Xmemlauncher."""

from __future__ import annotations

import os
from pathlib import Path

APP_ID = "io.github.tim_van_oudheusden.Xmemlauncher"
LEGACY_APP_ID = "io.github.tim_van_oudheusden.VictoryLauncher"
APP_NAME = "Xmemlauncher"
PREFIX = "/io/github/tim_van_oudheusden/Xmemlauncher"
VERSION = "0.3.2"

# Installed layout puts package under <prefix>/share/xmemlauncher/
_HERE = Path(__file__).resolve().parent
PKGDATADIR = Path(os.environ.get("LAUNCHER_DATA_DIR", str(_HERE.parent)))
GRESOURCE_PATH = PKGDATADIR / "xmemlauncher.gresource"
SCHEMADIR = PKGDATADIR / "schemas"
