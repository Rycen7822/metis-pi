fn main() {
    println!("cargo:rerun-if-changed=src/fleet/fleet_engine.c");
    println!("cargo:rerun-if-changed=src/fleet/fleet_engine.h");
    println!("cargo:rerun-if-changed=src/fleet/fleet_kernels_impl.h");

    // Compile with baseline x86-64 so the packaged binary never SIGILLs on older CPUs;
    // hot SIMD kernels dispatch at runtime via CPUID + GCC target attributes.
    cc::Build::new()
        .file("src/fleet/fleet_engine.c")
        .include("src/fleet")
        .opt_level(3)
        .flag("-march=x86-64")
        .flag("-fno-math-errno")
        .flag("-funroll-loops")
        .compile("fleet_engine");

    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=pthread");
}
