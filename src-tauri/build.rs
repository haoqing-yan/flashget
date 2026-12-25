fn main() {
    tauri_build::build();
    link_windows_resource_into_tests();
}

/// `tauri_build::build()` embeds the Windows resource (icon + Common
/// Controls v6 manifest) via `embed_resource::compile`, which for a crate
/// with a bin target emits only `rustc-link-arg-bins`. The unit-test
/// executable is a separate link that does not receive it, so on Windows it
/// fails to start with STATUS_ENTRYPOINT_NOT_FOUND (surfaces as exit 127
/// under a POSIX shell) before a single test runs, because comctl32 v6 entry
/// points are missing. Link the same compiled resource into every target.
#[cfg(target_os = "windows")]
fn link_windows_resource_into_tests() {
    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        return;
    };
    let out_dir = std::path::Path::new(&out_dir);
    // GNU toolchains name the compiled resource libresource.a; MSVC names
    // it resource.lib. Pick whichever this toolchain produced.
    let resource = ["resource.lib", "libresource.a"]
        .iter()
        .map(|name| out_dir.join(name))
        .find(|path| path.exists());
    if let Some(resource) = resource {
        // Plain `rustc-link-arg` applies to every link: bin, test and bench.
        println!("cargo:rustc-link-arg={}", resource.display());
    }
}

#[cfg(not(target_os = "windows"))]
fn link_windows_resource_into_tests() {}
