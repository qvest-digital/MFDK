#!/bin/sh
# Tests closure.sh. Needs a C compiler, dpkg, and chroot, through sudo
# unless run as root.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

as_root() {
    if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi
}

# A binary linking libm and libfix, a library of no package, which it
# finds at /fix through its run path.
mkdir "$tmp/lib"
echo 'int fix(void) { return 42; }' > "$tmp/fix.c"
cat > "$tmp/main.c" << 'EOF'
#include <math.h>
#include <stdio.h>
int fix(void);
int main(int argc, char** argv) {
    (void)argv;
    printf("%d %.0f\n", fix(), cbrt(8.0 * argc));
    return 0;
}
EOF
cc -shared -fPIC -o "$tmp/lib/libfix.so" "$tmp/fix.c"
cc -o "$tmp/main" "$tmp/main.c" -L"$tmp/lib" -Wl,-rpath,/fix -lfix -lm

# Its closure with libfix left out: libc and libm with their package's
# copyright and SBOM entry, a loader cache and no ld.so.conf. With libfix
# at /fix, the binary runs in the root alone.
root=$tmp/root
LD_LIBRARY_PATH=$tmp/lib "$here/closure.sh" -x "$tmp/lib" "$root" "$tmp/main" > "$tmp/sbom.json"
grep -q '"name":"libc6","version":"[^"]*","purl":"pkg:deb/debian/libc6@' "$tmp/sbom.json" ||
    fail "the SBOM has no libc6: $(cat "$tmp/sbom.json")"
# The release and libc6's source package, by which advisories name it.
grep -qF "\"type\":\"operating-system\",\"name\":\"debian\",\"version\":\"$(cat /etc/debian_version)\"" "$tmp/sbom.json" ||
    fail "the SBOM names no Debian release"
src=$(dpkg-query -W -f '${source:Version}' libc6)
props=$(printf '{"name":"aquasecurity:trivy:%s","value":"%s"},' SrcName glibc \
    SrcVersion "$(dpkg-query -W -f '${source:Upstream-Version}' libc6)" SrcRelease "${src##*-}")
grep -qF "distro=debian-$(cat /etc/debian_version)\",\"properties\":[${props%,}]" "$tmp/sbom.json" ||
    fail "the SBOM names no source package and version for libc6: $(cat "$tmp/sbom.json")"
[ -s "$root/usr/share/doc/libc6/copyright" ] || fail "no copyright of libc6"
[ -s "$root/etc/ld.so.cache" ] || fail "no loader cache"
[ ! -e "$root/etc/ld.so.conf" ] || fail "ld.so.conf is left"
[ ! -e "$root/var" ] || fail "ldconfig's auxiliary cache is left"
if find "$root" -name 'libfix.so' | grep -q .; then fail "libfix.so is copied"; fi
mkdir "$root/fix"
cp "$tmp/lib/libfix.so" "$root/fix/"
cp "$tmp/main" "$root/main"
out=$(as_root chroot "$root" /main)
[ "$out" = "42 2" ] || fail "the binary printed '$out' in the root"

# A library the loader does not resolve fails the script.
if "$here/closure.sh" "$tmp/root2" "$tmp/main" > /dev/null 2> "$tmp/err"; then
    fail "an unresolved library passed"
fi
grep -q 'does not resolve every library' "$tmp/err" || fail "$(cat "$tmp/err")"

# So does a library of no package that is not left out.
if LD_LIBRARY_PATH=$tmp/lib "$here/closure.sh" "$tmp/root3" "$tmp/main" > /dev/null 2> "$tmp/err"; then
    fail "a library of no package passed"
fi
grep -q 'libfix.so is in no Debian package' "$tmp/err" || fail "$(cat "$tmp/err")"

echo "closure.sh: ok"
