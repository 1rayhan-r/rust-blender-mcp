"""Blender MCP (Rust): loader for the native bridge.

Blender can only load add-ons written in Python, so this file exists to hand
control to the Rust module next to it. Everything else lives in bmcp_bridge.
"""

import importlib
import os

import bpy

_bridge = None


class BMCP_OT_copy_pid(bpy.types.Operator):
    bl_idname = "bmcp.copy_pid"
    bl_label = "Copy PID"
    bl_description = "Copy this Blender process ID for session selection or --pid"

    def execute(self, context):
        context.window_manager.clipboard = str(os.getpid())
        self.report({"INFO"}, "Copied Blender PID")
        return {"FINISHED"}


class BMCP_PT_status(bpy.types.Panel):
    bl_label = "Rust Blender MCP"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "MCP"

    def draw(self, context):
        layout = self.layout
        people = _bridge.connection_count() if _bridge else None
        status = layout.box()
        title = status.row()
        title.alert = people is None
        if people is None:
            title.label(text="Bridge stopped", icon="ERROR")
            status.label(text="Re-enable the extension to retry.")
        elif people == 0:
            title.label(text="Ready to connect", icon="UNLINKED")
            status.label(text="Start your MCP client.")
        else:
            title.label(text="Connected", icon="LINKED")
            clients = "client" if people == 1 else "clients"
            status.label(text=f"{people} MCP {clients}")

        details = status.column(align=True)
        details.label(text=f"Blender PID  {os.getpid()}")
        if _bridge:
            details.label(text=f"Bridge  {_bridge.__version__}")

        actions = layout.column(align=True)
        actions.operator("bmcp.copy_pid", icon="COPYDOWN")
        guide = actions.operator("wm.url_open", text="Setup Guide", icon="HELP")
        guide.url = "https://github.com/EL4CTEO/rust-blender-mcp#install"


_classes = (BMCP_OT_copy_pid, BMCP_PT_status)


def register():
    global _bridge
    for cls in _classes:
        bpy.utils.register_class(cls)
    # A background Blender (renders, the extension installer) has no event
    # loop to serve from, and must not hold the native module open: the
    # server injects and drives its own bridge there.
    if not bpy.app.background:
        _bridge = importlib.import_module(".bmcp_bridge", __package__)
        _bridge.start()


def unregister():
    global _bridge
    if _bridge is not None:
        _bridge.stop()
        _bridge = None
    for cls in reversed(_classes):
        bpy.utils.unregister_class(cls)
