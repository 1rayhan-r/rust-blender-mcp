// Speed comparison with the Python server (mcp-for-blender), both driving the same Blender.
// Start Blender with both add-ons running, then:
//   BENCH_NAMES='{"exec":"exec","scene":"scene","shot":"look","shotArgs":{"view":"viewport"}}' node docs/bench.mjs rust run
//   BENCH_NAMES='{"exec":"execute_blender_code","scene":"get_scene_info","shot":"look","shotArgs":{"mode":"viewport"}}' node docs/bench.mjs python run
import { spawn } from "node:child_process";
import { performance } from "node:perf_hooks";
const [,, which, phase] = process.argv;
const CFG = {
  rust: { cmd: process.env.RUST_BLENDER_MCP || "rust-blender-mcp", args: ["--exec", "full"], shell: false },
  python: { cmd: "uvx", args: ["mcp-for-blender"], shell: true },
}[which];
function start() {
  const t0 = performance.now();
  const p = spawn(CFG.cmd, CFG.args, { shell: CFG.shell, stdio: ["pipe", "pipe", "ignore"], env: { ...process.env, DISABLE_TELEMETRY: "true", BLENDER_MCP_DISABLE_TELEMETRY: "true", MCP_DISABLE_TELEMETRY: "true", BLENDERMCP_NO_UPDATE_CHECK: "1", PYTHONUTF8: "1" } });
  let buf = ""; const wait = new Map(); let id = 0;
  p.stdout.on("data", (d) => { buf += d; let i; while ((i = buf.indexOf("\n")) >= 0) { const line = buf.slice(0, i); buf = buf.slice(i + 1); try { const m = JSON.parse(line); if (m.id != null && wait.has(m.id)) { wait.get(m.id)(m); wait.delete(m.id); } } catch {} } });
  const req = (method, params) => new Promise((res) => { const n = ++id; wait.set(n, res); p.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: n, method, params }) + "\n"); });
  const note = (method) => p.stdin.write(JSON.stringify({ jsonrpc: "2.0", method }) + "\n");
  return { p, req, note, t0 };
}
async function ready() {
  const s = start();
  await s.req("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "bench", version: "0" } });
  s.note("notifications/initialized");
  const tools = await s.req("tools/list", {});
  s.startup = performance.now() - s.t0; s.tools = tools.result.tools;
  return s;
}
const med = (a) => { const s = [...a].sort((x, y) => x - y); return s[Math.floor(s.length / 2)]; };
const kill = (s) => { try { s.p.stdin.end(); s.p.kill(); } catch {} };
if (phase === "tools") { const s = await ready(); console.log(JSON.stringify(s.tools.map((t) => [t.name, Object.keys(t.inputSchema?.properties || {})]))); kill(s); process.exit(0); }
const N = JSON.parse(process.env.BENCH_NAMES);
const out = {};
// 1. cold start to a usable tool list, 5 runs
const st = []; for (let i = 0; i < 5; i++) { const s = await ready(); st.push(s.startup); kill(s); await new Promise((r) => setTimeout(r, 300)); }
out.startup_ms = med(st); out.startup_all = st.map((x) => Math.round(x));
const s = await ready();
const call = async (name, args) => { const t = performance.now(); const r = await s.req("tools/call", { name, arguments: args }); const dt = performance.now() - t; if (r.error || r.result?.isError) throw new Error(name + ": " + JSON.stringify(r.error || r.result.content).slice(0, 300)); return [dt, r]; };
const timeit = async (label, n, name, args) => { await call(name, typeof args === "function" ? args(-1) : args); const ts = []; const t = performance.now(); for (let i = 0; i < n; i++) ts.push((await call(name, typeof args === "function" ? args(i) : args))[0]); out[label] = { median_ms: med(ts), total_ms: performance.now() - t, n }; };
await timeit("exec_trivial", 200, N.exec, { code: "x = 1 + 1" });
await timeit("scene_info", 50, N.scene, N.sceneArgs || {});
await timeit("build_100", 100, N.exec, (i) => ({ code: "import bpy\nme = bpy.data.meshes.new('B')\nme.from_pydata([(0,0,0),(1,0,0),(1,1,0),(0,1,0)], [], [(0,1,2,3)])\no = bpy.data.objects.new('Bench_" + which + "_' + str(" + i + "), me)\nbpy.context.scene.collection.objects.link(o)" }));
await timeit("viewport", 10, N.shot, N.shotArgs || {});
await call(N.exec, { code: "import bpy\nfor o in [o for o in bpy.data.objects if o.name.startswith('Bench_')]:\n    bpy.data.objects.remove(o)" });
console.log(JSON.stringify(out)); kill(s); process.exit(0);
