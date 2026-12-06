// Derived from helix helix-loader/build.rs (commit ffcec2ede), by the helix contributors, MPL-2.0.

fn main() {
    // The grammars are built for the target reedi-highlight is built for.
    println!(
        "cargo:rustc-env=BUILD_TARGET={}",
        std::env::var("TARGET").expect("cargo sets TARGET for build scripts")
    );
}
