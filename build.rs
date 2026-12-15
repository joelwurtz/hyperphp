fn main() {
    // Without `static-php`, ext-php-rs links the `libphp` of `PHP_CONFIG` (or `php-config` on
    // `PATH`), which must be built with `--enable-embed`.
    #[cfg(feature = "static-php")]
    {
        let php = ext_php_rs_build::PhpBinaryBuild::new()
            .extension("ctype")
            .extension("mbstring")
            .extension("tokenizer")
            .extension("filter")
            .extension("session")
            .configure_arg("--disable-mbregex")
            .build()
            .expect("failed to build PHP");
        println!("cargo:rustc-env=HYPERPHP_PHP_VERSION={}", php.version);
    }
}
