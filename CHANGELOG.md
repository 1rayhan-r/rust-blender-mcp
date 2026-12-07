# Changelog

## Unreleased

- New `batch` tool: up to 200 calls of the scene tools in one round trip. Every step is parsed and checked (read-only mode, exec policy, script syntax) before any runs. Atomic by default: one undo step, rolled back as a whole if a step fails, with the rollback verified against a scene snapshot. `atomic=false` runs each step as its own call; `dry_run` only validates. Replies carry per-step results as structured content.
- Scene revision: a counter that goes up with every change made through the bridge and with every file opened or started. `scene` and `file` show it; `batch` takes `expected_revision` and refuses to run on a scene that changed since.
- Tool replies forward their structured data as MCP structured content.
- `session` list, use and launch show the bridge version, interactive or headless mode, the bridge's capabilities and the server's exec policy, as text and structured content.
- `look` has diagnostic shadings: `clay`, `face_orientation` (front blue, back red), `material_id` (a flat colour per material, with the legend in the structured result) and `uv_checker` (a UV grid, naming meshes without UVs). `wireframe` now also works through the scene camera. Every temporary material, image and setting is removed or restored after the capture.
- `look labels=true` marks each target's centre and name on the picture and returns the 2D positions per view. `crop` zooms into part of the frame at full detail without moving the camera. `clip` overrides the camera's clipping range for one look.
- `look view=compare` shows two images side by side with an amplified difference heatmap and returns MAE, RMSE, max_diff and the share of changed pixels.
- `scene` manages view layers with `view_layer_action`: list them with their material override and per-collection exclude, holdout and indirect-only flags; create, activate or delete one; set a material override or collection flags. Only `list` is read-only.
- `stage` saves named viewpoints in the .blend with `viewpoint_action`: the scene camera's pose, lens, sensor, shift, clipping, depth of field, render resolution and colour management. `load` restores all of them in one call. `list` and `delete` manage them.
- `file` takes `atomic=true` on `save_as` and `save_copy`. The file is written to a temporary path, checked for a .blend header and a non-zero size, and renamed into place. A failed save leaves an existing file untouched.
- `file action=validate` reports a .blend's size, header and SHA-256 without changing anything. With `cold_reopen=true` it opens the file in a separate factory-default background Blender, with auto-run scripts off. It then reports object counts, the active camera, the render engine and missing images.
- Structured data from the bridge is returned to MCP clients as `structuredContent` by every tool.

## 0.2.3

- Render previews work with output formats such as BMP and OpenEXR. Preview encoding restores the scene's output settings.
- Render replies include structured canvas, crop, preview dimensions and frame metadata. Still renders report the resolved file path and size when the bridge observes a new or updated output.
- Render calls restore the original frame and subframe. An animation that stops early reports how many frames finished.

## 0.2.2

- The MCP sidebar in Blender shows the bridge status, client count, version and process ID. Copy the PID or open the setup guide from the panel.
- The extension ZIP passes Blender's manifest validator, which rejected the previous tagline.
- Baked textures return preview images on Blender 4.2.
- Object-name globs work in exports. A failed export restores the active object and selection.
- Preview sheets decode one tile at a time and compose at preview scale. Animation renders stream frame ranges and restore the output path once. Wildcard matching avoids recursive backtracking.
- Cancelling a request keeps the connection usable and targets the correct Blender job. Closing a session waits for the owned headless process to exit, and `--pid` keeps the server on the selected instance.
- Invalid script timeouts return an argument error. A successful rollback in headless mode preserves the previous unsaved-changes state.
- File commands report Blender operator failures and the CLI returns a failing exit status when a raw call fails.

## 0.2.1

Faster, measured with `docs/bench.mjs`.

- A call no longer waits for Blender's event loop between requests: reading the scene went from 5.7 ms to 0.3 ms, a line of Python from 6.7 ms to 2.6 ms.
- The bridge stays responsive for ten minutes after the last call instead of slowing down after two seconds.
- `look` draws its solid, wireframe and x-ray views offscreen when Blender has a window: four views of a 250-object scene went from 2.0 s to 0.18 s. These views now follow viewport visibility.
- Images leave Blender as JPEG and are passed through without re-encoding.
- `look` targets accept globs.
- `install` no longer refuses to run after a Blender that was killed; `launch` connects when the extension is already installed.
- `BMCP_PROFILE=1` in Blender's environment adds a timing line to every reply.

## 0.2.0

First public release.

- 26 tools: scene, inspect, set, docs, look, measure, check, object, modifier, material, nodes, mesh_get, mesh_set, mesh_edit, uv, bake, animate, stage, render, assets, export, import, file, undo, exec, session.
- Prompts (`game_asset`, `product_render`, `print_ready`, `review_scene`) and resources (`blender://scene`, `blender://file`, `blender://instances`).
- Windows, Linux and macOS.
- Install with npm or cargo; the server fetches the Blender bridge of its version when it is not shipped next to it.
