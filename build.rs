use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let lib = pkg_config::Config::new()
        .atleast_version("0.20")
        .probe("libraw_r")
        .expect(
            "libraw_r non trovato tramite pkg-config. \
             Installa i prerequisiti: sudo apt install -y libraw-dev libclang-dev pkg-config",
        );

    let mut builder = bindgen::Builder::default()
        .header_contents("wrapper.h", "#include <libraw/libraw.h>\n")
        .allowlist_function("libraw_init")
        .allowlist_function("libraw_open_file")
        .allowlist_function("libraw_open_wfile")
        .allowlist_function("libraw_unpack_thumb")
        .allowlist_function("libraw_dcraw_make_mem_thumb")
        .allowlist_function("libraw_unpack")
        .allowlist_function("libraw_dcraw_process")
        .allowlist_function("libraw_dcraw_make_mem_image")
        .allowlist_function("libraw_dcraw_clear_mem")
        .allowlist_function("libraw_close")
        .allowlist_type("libraw_processed_image_t")
        .allowlist_type("LibRaw_image_formats")
        .rustified_enum("LibRaw_image_formats")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));

    for include_path in &lib.include_paths {
        builder = builder.clang_arg(format!("-I{}", include_path.display()));
    }

    let bindings = builder
        .generate()
        .expect("Impossibile generare i binding FFI per libraw_r");

    let out_path = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR non impostato"));
    bindings
        .write_to_file(out_path.join("libraw_bindings.rs"))
        .expect("Impossibile scrivere libraw_bindings.rs");

    #[cfg(target_os = "windows")]
    {
        let ico_path = std::path::Path::new("packaging/io.github.newtonh725.Iris.ico");
        println!("cargo:rerun-if-changed={}", ico_path.display());
        if ico_path.exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("packaging/io.github.newtonh725.Iris.ico");
            res.set("ProductName", "Iris");
            res.set("FileDescription", "Iris RAW Photo Viewer & Culling Tool");
            res.set("CompanyName", "NewtonH725");
            res.set("LegalCopyright", "GPL-3.0");
            res.compile()
                .expect("Impossibile compilare le risorse Windows (icona/metadati)");
        }
    }
}
