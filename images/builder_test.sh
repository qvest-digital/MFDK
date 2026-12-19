#!/bin/sh
# The builder's test, run in the builder with the repository as the
# working directory and the privilege to register binfmt_misc. It checks
# that the builder's mfdk names this commit and scaffolds a function with
# golden rows for both triples and no target directory, that passes
# mfdk check, and again once
# moved to another directory with its target directory; the timecode
# example's golden rows for both triples, the other arch's built for its
# triple and run under qemu-user against its sysroot; and builds the C
# timecode generator for both triples against each sysroot's
# libmfdk.so, whose descriptors must be the same bytes.
set -eu

case $(uname -m) in
    x86_64) other=aarch64 ;;
    aarch64) other=x86_64 ;;
esac

# qemu-user for the other arch, registered with the kernel unless it is.
# binfmt_misc is the host kernel's, so this changes the host: fine on a
# runner that lives for one job, not on a shared one.
binfmt=/proc/sys/fs/binfmt_misc
if [ ! -e "$binfmt/qemu-$other" ]; then
    [ -e "$binfmt/register" ] || mount -t binfmt_misc binfmt_misc "$binfmt"
    cat "/usr/lib/binfmt.d/qemu-$other.conf" > "$binfmt/register"
fi

git config --global --add safe.directory "$PWD"

# The mfdk CLI pins what it scaffolds at the commit the builder was built
# from; a scaffold on this checkout blesses its golden rows for both
# triples and passes mfdk check unedited, both triples built.
grep -qa "$(git rev-parse HEAD)" "$(command -v mfdk)"
scaffold=$(mktemp -d)
(
    cd "$scaffold"
    git config --global user.name builder
    git config --global user.email builder@example.com
    mfdk new demo --arch all --mfdk-path "$OLDPWD"
    [ ! -e demo/target ] || { echo "mfdk new left demo/target" >&2; exit 1; }
    cd demo
    mfdk check
    cd ..
    mv demo moved
    cd moved
    mfdk check
)
rm -rf "$scaffold"
cargo run -q --locked -p mfdk-cli -- bless --dry-run --arch all --base origin/main \
    --manifest-path examples/timecode/Cargo.toml

out=target/builder-c
for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
    cmake -S crates/mfdk-c/tests/c -B "$out/$t" -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_TOOLCHAIN_FILE="/opt/mfdk/cmake/$t.cmake"
    cmake --build "$out/$t" --target run_tcgen
    "$out/$t/run_tcgen" --mfdk-describe > "$out/$t.json"
done
cmp "$out/x86_64-unknown-linux-gnu.json" "$out/aarch64-unknown-linux-gnu.json"
echo "builder: ok"
