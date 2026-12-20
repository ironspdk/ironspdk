use ironspdk_sys::build_utils;

fn main() {
    build_utils::emit_preamble();
    build_utils::emit_rest();

    println!("cargo::rerun-if-changed=src/");
}
