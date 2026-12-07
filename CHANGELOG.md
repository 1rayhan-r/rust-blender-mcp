# Changelog

## Unreleased

### New

- `scene` has inventory columns: `matrix` (world matrix), `props` (custom properties), `light` (type, power in W or W/m² for suns, colour, temperature, size or angle), `cam` (type, lens and field of view or ortho scale, sensor, shift, clipping), `tris` (evaluated triangles) and `inst` (what the object instances and how many). They also come back as structured data. `instances=true` lists the evaluated instance occurrences instead (collection, Geometry Nodes, vertex/face and particle instances, nested ones flattened) with instancer, prototype, world matrix, instanced collection and persistent id, paged with `limit` and `offset`.
- `measure action=check profile=heavy` reports what makes a scene heavy to render: the top objects by evaluated triangles including the instances they place, totals, texture memory per image, identical meshes that are not shared (with the memory dedupe recovers), duplicate images and material copies, coincident duplicate objects, render subdivision above `max_subdiv`, heavy objects hidden in the viewport that still render, render-only modifiers, and an estimated render memory. Text and structured data.
- `file action=dedupe` merges identical datablocks into one shared datablock and remaps their users: meshes with the same geometry, UVs, normals, smoothing, attributes and material slots (independent of vertex order); images of the same file or packed data with the same colour space; and numbered material copies (`Wood.001`) whose settings and node tree match the original. It reports what merges and the memory saved; `dry_run=true` only plans, `kinds` limits it to meshes, images or materials. One undo step.
- `object action=delete` takes `dry_run` (list what would go and every reference to it: children, modifiers, Geometry Nodes inputs, constraints, instanced collections, drivers, scene cameras, depth-of-field focus, particles, curve bevel/taper), `include_children`, and `mode=unlink` to take objects out of every collection while keeping them and their data, so references stay valid. A real delete reports the references it cleared.
- `object action=proxy` makes objects light in the viewport only: `options.display` (bounds or wire) or `options.decimate` (a viewport-only Decimate modifier); `options.clear=true` restores them.
- `object action=collection` has the modes `create` (under `parent`), `rename`, `reparent` and `flags`; `options.hide_render`, `hide_viewport` and `hide_select` set the collection's flags with any mode.

## 0.3.0

### Breaking

- 27 tools became 21. `docs` and `mesh_get` are `inspect` actions (`action=docs`, `action=mesh`); `check` is a `measure` action (`action=check`); `export` and `import` are `file` actions; `mesh_set` is `mesh_edit` with `op=set_geometry` (the object is `objects[0]`). Batch steps that still name the old tools keep working. Clients, prompts and allowlists that name the old tools must be updated.
- `exec` counts as a changing call whatever its `read_only` flag says: a `--read-only` server refuses it. The flag only skips the undo step and the diff; it never limited what a script could do.
- `object action=parent` without `parent` is an error; give `""` or `"none"` to clear a parent.
- `render action=image` only serves a job that succeeded, and `render start` and `assets import` refuse to run over `--connect`, where the server and Blender do not share a disk.

### New

- `batch`: up to 200 calls of the scene tools in one round trip. Every step is parsed and checked (read-only mode, exec policy, script syntax) before any runs. Atomic by default: one undo step, rolled back as a whole if a step fails, with `dry_run` and `expected_revision` (a scene revision counter that `scene` and `file` report).
- `look`: diagnostic shadings (`clay`, `face_orientation`, `material_id`, `uv_checker`), `labels`, `crop`, `clip`, and `view=compare` for the difference between two images.
- `render action=start|status|cancel|image`: background renders from a checkpoint, with a cropped preview of the result.
- `render action=settings` reads what a render would use (engine and every engine installed, device, frame range, resolution, region, output, sampling, denoising, light paths, colour management, passes) and warns about conflicts such as GPU without a compute device. `action=configure` sets typed fields (engine, device, resolution, percentage, camera, samples, denoise, adaptive_threshold, time_limit, max_bounces, film_transparent, region, view_transform, exposure, frames, output) and any scene path in `settings`, validated with the valid choices on error, as one undo step. It returns each property with its old and new value, what the engine cannot take, warnings (a Cycles option while EEVEE is active, a value Blender clamped) and the effective result. Both can be steps of a `batch`.
- `measure`: batched ray casts with hit material, `islands`, `nearest`, `camera_pick`, `surface_sample`, `section` and a `placement` audit. `measure action=check` has a `scene` profile: missing assets and libraries, colour spaces, visibility mismatches, orphans.
- `object`: `scatter` (seeded, reproducible copies over surfaces, avoiding exclusion footprints), `drape`, custom properties, `shared_policy` for shared mesh data, `yaw_only`, curves from points, granular visibility and collections. `modifier list` shows Geometry Nodes inputs by name.
- `material` patches safely, maps textures, replaces and lists textures; `uv` adds planar, transform, transfer and audit. `mesh_edit` works on parts of a mesh (extrude, inset, bevel, sharp, material by face), keeps custom normals and separates meshes.
- `stage`: local HDRI, two-point perspective, depth of field, clip, shift and colour management; named viewpoints saved in the .blend.
- `scene` manages view layers. `file`: `deps`, `relink`, `purge`, `validate` (header, size, SHA-256 and an optional cold reopen in a fresh Blender), atomic saves and verified checkpoints. `file action=export` can read the written file back (`verify_reimport`) and returns a receipt with size and SHA-256; `action=import` appends or links chosen objects and collections from a .blend.
- Remote bridge: start Blender with `BMCP_TCP_LISTEN` and connect with `--connect host:port --token ...` (or `BMCP_CONNECT`, `BMCP_TOKEN`). `--tcp-listen` makes the Blenders the server launches listen too.
- `session launch` takes `factory_startup`; `session list` shows the bridge version, mode, capabilities and exec policy. Tool replies carry structured content.

### Faster

- Mutating calls in large scenes: the scene snapshot tracks full detail up to 2000 objects and names, types, transforms and visibility up to 20000 (18 ms instead of 37 ms at 5000 objects).
- Tool schemas are 17% smaller (variant docs folded into one enum, no `default: null`, numeric formats or nullable types) and the server speaks for 21 tools instead of 27.

### Fixed

- TCP bridge: a peer that has not sent the token can send at most 64 KiB, must finish the handshake in 10 s, takes one of 32 handshake slots, and learns nothing about the Blender on a wrong token. Replies to a peer that stops reading time out after 30 s instead of freezing Blender. A reply over the size limit comes back as an error instead of dropping the connection.
- Guarded exec refuses `operator.attrgetter`, numpy file readers, `ctypeslib`, class-pattern attribute reads and `bpy.ops` file saves, and `os.path` offers only string functions. It limits what a script can be talked into; it is not a sandbox.
- A panic inside a change now rolls it back like any other failure. The instance file that holds the token is private to the user on Unix. The bridge only runs blocking renders; `nodes get` no longer turns node use on.
- Background renders: a checkpoint is deleted when the worker cannot start, output is always PNG, an animation reports its first frame, and a failed job no longer shows an older image. `preview_size=0` returns text only.
- A material slot index out of range, a remesh on a scaled object, a bevel with absurd segments and an unusable bake output are refused or corrected before they hang Blender. Linked duplicates are edited once, `animate clear` removes data animation, and a fake user no longer makes data look shared.
- `export` and `mesh_edit` descriptions match what they do.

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
