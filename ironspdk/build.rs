use ironspdk_sys::build_utils;
use std::env;

fn main() {
    if env::var_os("DOCS_RS").is_none() {
        build_utils::emit_preamble();
        build_utils::emit_rest();
    }

    println!("cargo::rerun-if-changed=src/");
    println!("cargo::rerun-if-env-changed=DOCS_RS");
}
