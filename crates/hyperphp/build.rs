fn main() {
    // PHP inside the binary: build php-src as a static library and link it.
    #[cfg(feature = "static-php")]
    ext_php_rs_build::PhpBinaryBuild::new()
        .extension("ctype")
        .extension("mbstring")
        .extension("tokenizer")
        .extension("filter")
        .extension("session")
        .configure_arg("--disable-mbregex")
        .build()
        .expect("failed to build PHP");
}
