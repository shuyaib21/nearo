"""Adds "Send with Nearo" to the Files app's right-click menu.

Needs python3-nautilus. The list of phones comes from the status file Nearo
keeps up to date, so opening the menu doesn't start or wait for anything.
"""

import json
import os
import subprocess

from gi.repository import GObject, Nautilus


def connected_devices():
    cache = os.environ.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache")
    try:
        with open(os.path.join(cache, "nearo", "status.json"), encoding="utf-8") as file:
            status = json.load(file)
        with open("/proc/%d/comm" % status["pid"], encoding="utf-8") as file:
            if file.read().strip() != "nearo":
                return []
        return [(d["id"], d["name"]) for d in status["devices"] if d["connected"]]
    except (OSError, ValueError, KeyError, TypeError):
        return []


class NearoMenu(GObject.GObject, Nautilus.MenuProvider):
    def get_file_items(self, *arguments):
        files = arguments[-1]
        paths = [file.get_location().get_path() for file in files if not file.is_directory()]
        if not paths or len(paths) != len(files) or None in paths:
            return []
        items = []
        for device, name in connected_devices():
            item = Nautilus.MenuItem(name="Nearo::Send" + device, label="Send to " + name, icon="nearo")
            item.connect("activate", self.send, device, paths)
            items.append(item)
        return items

    def get_background_items(self, *arguments):
        return []

    def send(self, _item, device, paths):
        subprocess.Popen(["nearo", "--send", "--device", device, *paths], start_new_session=True)
