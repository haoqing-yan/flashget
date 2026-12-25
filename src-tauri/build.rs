fn main() {
    tauri_build::build();
    link_windows_resource_into_tests();
}

/// `tauri_build::build()` embeds the Windows resource (icon + Common
/// Controls v6 manifest) with `rustc-link-arg-bins`, which only reaches the
/// `--bin` target. The unit-test executable is a separate link that does not
/// get it, so on Windows it fails to start with STATUS_ENTRYPOINT_NOT_FOUND
/// (surfaces as exit 127 under a POSIX shell) before a single test runs,
/// because comctl32 v6 entry points are missing. Link the same object into
/// every target so the test executable starts too.
#[cfg(target_os = "windows")]
fn link_windows_resource_into_tests() {
    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        return;
    };
    let resource = std::path::Path::new(&out_dir).join("libresource.a");
    if resource.exists() {
        // Plain `rustc-link-arg` applies to every link: bin, test and bench.
        println!("cargo:rustc-link-arg={}", resource.display());
    }
}

#[cfg(not(target_os = "windows"))]
fn link_windows_resource_into_tests() {}
