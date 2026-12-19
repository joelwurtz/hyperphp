#!/usr/bin/env bash
# Builds a static hyperphp for Linux: PHP built by static-php-cli (spc), linked into a musl binary
# with mimalloc. The binary loads no library at run time: dist/hyperphp-linux-<arch>, or
# dist/hyperphp-zts-linux-<arch> with PHP_ZTS=1. `./build-static.sh test` runs the tests on it.
#
#   PHP_VERSION     PHP version, major.minor (8.5)
#   PHP_EXTENSIONS  extensions, comma separated (the list below)
#   PHP_ZTS=1       thread safe PHP: the binary has the `threads` mode
#   SPC_VERSION     version of spc
set -euo pipefail
cd "$(dirname "$0")"

PHP_VERSION=${PHP_VERSION:-8.5}
PHP_EXTENSIONS=${PHP_EXTENSIONS:-bcmath,ctype,curl,dom,fileinfo,filter,iconv,intl,mbstring,openssl,pcntl,pdo,pdo_mysql,pdo_pgsql,phar,posix,session,simplexml,sockets,sodium,tokenizer,xml,xmlreader,xmlwriter,zip,zlib}
PHP_ZTS=${PHP_ZTS:-0}
SPC_VERSION=${SPC_VERSION:-3.0.1}

arch=$(uname -m)
spc_dir=$PWD/target/spc
# A musl target for this machine, without the CPU features of the build machine.
export SPC_TARGET=$arch-linux-musl
spc_args=("$PHP_EXTENSIONS" --with-packages=mimalloc)
build_args=(--dl-with-php="$PHP_VERSION")
build_features=()
test_features=()
# ext-php-rs bakes in the PHP it was built with: one target directory per kind of PHP.
target_dir=target/static-nts
name=hyperphp-linux-$arch
if [ "$PHP_ZTS" = 1 ]; then
  build_args+=(--enable-zts)
  build_features=(--features threads)
  test_features=(--features hyperphp/threads,hyperphp-tower/threads,hyperphp-sapi/threads)
  target_dir=target/static-zts
  name=hyperphp-zts-linux-$arch
fi

# spc writes its cache and its logs in the current directory: run it in its own.
spc=$spc_dir/spc-$SPC_VERSION
mkdir -p "$spc_dir" dist
if [ ! -x "$spc" ]; then
  curl -fsSL -o "$spc.part" "https://dl.static-php.dev/v3/spc-bin/$SPC_VERSION/spc-linux-$arch"
  chmod +x "$spc.part"
  mv "$spc.part" "$spc"
fi

(
  cd "$spc_dir"
  "$spc" doctor --auto-fix --no-interaction
  "$spc" build:php-embed "${spc_args[@]}" "${build_args[@]}" --no-interaction
)

# The libraries of PHP and its extensions, mimalloc first: it replaces the malloc of musl. PHP
# built by Zig calls `__builtin_cpu_supports`, which compiler-rt provides.
libs=$(cd "$spc_dir" && "$spc" spc-config "${spc_args[@]}" --libs --absolute-libs --no-interaction | tail -n 1)
zig_dir=$spc_dir/pkgroot/$arch-linux/zig
cpu_model=$zig_dir/lib/$arch-linux-musl/libclang_rt.cpu_model.a

# Zig links the binary as it built PHP: with its musl, and its libc++ for the C++ of ICU
# (`-lstdc++`), instead of those of the system. Its musl replaces the one of Rust. It also builds
# the C of the crates (hyperphp-sapi, aws-lc-sys), which has no other compiler for musl. cc-rs
# passes the Rust target (`--target=x86_64-unknown-linux-musl`), which Zig does not know: drop it.
linker=$spc_dir/linker-$arch
cat > "$linker" <<EOF
#!/bin/sh
for arg; do
  shift
  case \$arg in --target=*) ;; *) set -- "\$@" "\$arg" ;; esac
done
exec "$zig_dir/zig" cc -target $SPC_TARGET "\$@"
EOF
chmod +x "$linker"
archiver=$spc_dir/ar-$arch
printf '#!/bin/sh\nexec "%s" ar "$@"\n' "$zig_dir/zig" > "$archiver"
chmod +x "$archiver"
target=$arch-unknown-linux-musl
target_env=$(echo "$target" | tr 'a-z-' 'A-Z_')
target_cc=$(echo "$target" | tr '-' '_')

musl_cargo() {
  env PHP_CONFIG="$spc_dir/buildroot/bin/php-config" \
    HYPERPHP_PHP_LIBS="$libs $cpu_model" \
    CARGO_TARGET_DIR="$target_dir" \
    "CARGO_TARGET_${target_env}_LINKER=$linker" \
    "CC_${target_cc}=$linker" \
    "AR_${target_cc}=$archiver" \
    "CARGO_TARGET_${target_env}_RUSTFLAGS=-C link-self-contained=no" \
    cargo "$@" --release --target "$target"
}

if [ "${1:-}" = test ]; then
  musl_cargo test "${test_features[@]}"
  exit
fi

musl_cargo build -p hyperphp "${build_features[@]}"
cp "$target_dir/$target/release/hyperphp" "dist/$name"
echo "dist/$name"
