use std::path::Path;

fn main() {
    println!("cargo:rerun-if-env-changed=GEOS_LIB_DIR");
    // geos-sys links `geos_c` from GEOS_LIB_DIR. When that directory holds the static archives built by
    // tools/build-geos.sh, the C++ core library and the C++ runtime it needs must be linked too.
    let static_dir = std::env::var("GEOS_LIB_DIR").ok().filter(|dir| Path::new(dir).join("libgeos.a").exists());
    match static_dir {
        Some(dir) => {
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=static=geos_c");
            println!("cargo:rustc-link-lib=static=geos");
            let cxx = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") { "c++" } else { "stdc++" };
            println!("cargo:rustc-link-lib=dylib={cxx}");
        }
        None => println!(
            "cargo:warning=using the system GEOS: some repaired polygons may differ from Planetiler; \
             see tools/build-geos.sh"
        ),
    }
}
