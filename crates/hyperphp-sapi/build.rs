fn main() {
    // ext-php-rs links no PHP: link the `libphp` of `PHP_CONFIG` (or `php-config` on `PATH`). PHP
    // only builds a `libphp` with `--enable-embed`. With `static-php`, the binary links PHP itself.
    #[cfg(not(feature = "static-php"))]
    {
        use std::{env, path::PathBuf};

        println!("cargo:rerun-if-env-changed=PHP_CONFIG");
        let php_config = env::var_os("PHP_CONFIG").map_or_else(|| PathBuf::from("php-config"), PathBuf::from);
        let lib_dir = ext_php_rs_build::embed_lib_dir(&php_config).expect("failed to find the library of PHP");
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-lib=php");
    }
}
