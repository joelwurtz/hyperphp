use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=PHP_CONFIG");
    println!("cargo:rerun-if-changed=src/hyperphp.c");
    let php_config = env::var_os("PHP_CONFIG").map_or_else(|| PathBuf::from("php-config"), PathBuf::from);

    // The parts of the SAPI that need the macros of PHP, against the headers ext-php-rs uses.
    let includes = Command::new(&php_config)
        .arg("--includes")
        .output()
        .expect("failed to run php-config");
    let includes = String::from_utf8(includes.stdout).expect("php-config gave no UTF-8");
    let mut build = cc::Build::new();
    for include in includes.split_whitespace() {
        build.include(include.trim_start_matches("-I"));
    }
    build
        .file("src/hyperphp.c")
        .flag_if_supported("-Wno-unused-parameter")
        // `zend_try` saves and restores around `setjmp`: PHP builds with it too.
        .flag_if_supported("-Wno-clobbered")
        .compile("hyperphp");

    // ext-php-rs links no PHP: link the `libphp` of `php-config`. PHP only builds a `libphp` with
    // `--enable-embed`. With `static-php`, the binary links PHP itself.
    #[cfg(not(feature = "static-php"))]
    {
        let lib_dir = ext_php_rs_build::embed_lib_dir(&php_config).expect("failed to find the library of PHP");
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-lib=php");
    }
}
