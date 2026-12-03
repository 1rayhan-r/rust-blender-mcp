"""Blender MCP (Rust): loader for the native bridge.

Blender can only load add-ons written in Python, so this file exists to hand
control to the Rust module next to it. Everything else lives in bmcp_bridge.
"""

import importlib

import bpy

_bridge = None


class BMCP_PT_status(bpy.types.Panel):
    bl_label = "Blender MCP"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "MCP"

    def draw(self, context):
        text = _bridge.status() if _bridge else "not started"
        self.layout.label(text=text, icon="LINKED")


def register():
    global _bridge
    bpy.utils.register_class(BMCP_PT_status)
    # A background Blender (renders, the extension installer) has no event
    # loop to serve from, and must not hold the native module open: the
    # server injects and drives its own bridge there.
    if not bpy.app.background:
        _bridge = importlib.import_module(".bmcp_bridge", __package__)
        _bridge.start()


def unregister():
    if _bridge is not None:
        _bridge.stop()
    bpy.utils.unregister_class(BMCP_PT_status)
