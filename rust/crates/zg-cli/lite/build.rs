//! Emit the rpath entries and stage `libzvec_c_api` for the lite `zg` binary,
//! mirroring the full CLI's build script.
fn main() {
    zvec_rust_build::configure();
}
