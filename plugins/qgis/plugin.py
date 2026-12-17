"""QGIS menu and toolbar wiring for the GeoSquare E14 plugin."""

import os
import sys

from qgis.PyQt.QtGui import QIcon
from qgis.PyQt.QtWidgets import QAction, QMessageBox

ENGINE_MISSING = (
    "The geosquare-engine Python package is not installed in QGIS's Python.\n\n"
    "Install it once, then restart QGIS:\n\n"
    "{python} -m pip install geosquare-engine\n\n"
    "On Windows, run it in the OSGeo4W Shell as: python -m pip install geosquare-engine\n\n"
    "It needs Python 3.11 or newer (QGIS 4.0 or newer)."
)


def _qgis_python():
    if sys.platform == "darwin":
        return "/Applications/QGIS.app/Contents/MacOS/bin/python3"
    return os.path.join(sys.prefix, "bin", "python3")


def _run(name, iface):
    try:
        from . import gid_layer_qgis
    except ImportError as exc:
        if "geosquare_engine" not in str(exc):
            raise
        QMessageBox.warning(
            iface.mainWindow(),
            "GeoSquare E14",
            ENGINE_MISSING.format(python=_qgis_python()),
        )
        return
    getattr(gid_layer_qgis, name)(iface)


class E14QgisPlugin:
    def __init__(self, iface):
        self.iface = iface
        self.menu = "&GeoSquare E14"
        self.toolbar = None
        self.actions = []
        self.icon = QIcon(os.path.join(os.path.dirname(__file__), "icon.png"))

    def initGui(self):
        self.toolbar = self.iface.addToolBar("GeoSquare E14")
        self.toolbar.setObjectName("GeoSquareE14Toolbar")
        self._add_action("Cells from GID field", "add_cells_from_gid")
        self._add_action("Rollup to level", "rollup_to_level")

    def _add_action(self, text, name):
        action = QAction(self.icon, text, self.iface.mainWindow())
        action.triggered.connect(lambda checked=False: _run(name, self.iface))
        self.iface.addPluginToMenu(self.menu, action)
        self.toolbar.addAction(action)
        self.actions.append(action)

    def unload(self):
        for action in self.actions:
            self.iface.removePluginMenu(self.menu, action)
            self.iface.removeToolBarIcon(action)
            if self.toolbar is not None:
                self.toolbar.removeAction(action)
        if self.toolbar is not None:
            self.toolbar.deleteLater()
        self.actions.clear()
        self.toolbar = None
