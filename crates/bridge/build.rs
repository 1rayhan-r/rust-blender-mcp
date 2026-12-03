fn main() {
    // macOS needs "-undefined dynamic_lookup" so the module resolves Python's
    // symbols from the Blender that loads it.
    pyo3_build_config::add_extension_module_link_args();
}
