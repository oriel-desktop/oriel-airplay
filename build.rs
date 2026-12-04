//! Builds `vendor/playfair`, the part of FairPlay that AirPlay cannot go
//! without. It stays C: much of `hand_garble.c` depends on how C promotes
//! integers, and nothing but the receivers it has to agree with could
//! tell if a rewrite had one of those wrong.

fn main() {
    let files = [
        "hand_garble.c",
        "modified_md5.c",
        "omg_hax.c",
        "playfair.c",
        "sap_hash.c",
    ];
    let mut build = cc::Build::new();
    for file in files {
        build.file(format!("vendor/playfair/{file}"));
        println!("cargo:rerun-if-changed=vendor/playfair/{file}");
    }
    build.warnings(false).flag("-w").compile("playfair");
    println!("cargo:rustc-link-lib=m");
}
