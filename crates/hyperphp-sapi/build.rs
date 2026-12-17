use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=PHP_CONFIG");
    println!("cargo:rerun-if-env-changed=HYPERPHP_PHP_LIBS");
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
        if lib_dir.join("libphp.so").exists() || lib_dir.join("libphp.dylib").exists() {
            println!("cargo:rustc-link-lib=php");
        } else {
            // `--enable-embed=static`: the libraries PHP depends on come with it. `php-config`
            // only knows those of PHP itself, not those of its extensions: static-php-cli gives
            // them all (`spc spc-config --libs`), through `HYPERPHP_PHP_LIBS`.
            println!("cargo:rustc-link-lib=static:-bundle=php");
            let libs = env::var("HYPERPHP_PHP_LIBS").unwrap_or_else(|_| {
                let libs = Command::new(&php_config)
                    .arg("--libs")
                    .output()
                    .expect("failed to run php-config");
                String::from_utf8(libs.stdout).expect("php-config gave no UTF-8")
            });
            link_libs(&libs);
        }
    }
}

/// Links the `-L`, `-l` and `lib*.a` arguments of a linker command line, except PHP itself.
#[cfg(not(feature = "static-php"))]
fn link_libs(libs: &str) {
    for arg in libs.split_whitespace() {
        if let Some(dir) = arg.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(name) = arg.strip_prefix("-l") {
            if name != "php" {
                println!("cargo:rustc-link-lib={name}");
            }
        } else if let Some(name) = static_lib_name(std::path::Path::new(arg))
            && name != "php"
        {
            let dir = std::path::Path::new(arg).parent().expect("a library has a directory");
            println!("cargo:rustc-link-search=native={}", dir.display());
            println!("cargo:rustc-link-lib=static:-bundle={name}");
        }
    }
}

/// `foo` for `/path/libfoo.a`.
#[cfg(not(feature = "static-php"))]
fn static_lib_name(path: &std::path::Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_prefix("lib")?.strip_suffix(".a")
}
