#!/bin/sh
# Fails when a linked binary, or a shared library it loads, can take a
# libm function that is not exact from anywhere but the mfdk-libm
# archive. A transcendental function of the system's libm.so.6 or
# libmvec.so.1 picks its code by the CPU it loads on, so its bits differ
# between nodes. In the binary and in each shared library it loads, but
# the C library's own and libmfdk.so, the check refuses:
# - an import of such a function, or of a vector function (_ZGV*), and
#   loading libmvec.so.1;
# - a definition of a function of the archive that is not the archive's,
#   such as glibc's static libm.a: its size differs, or it is an IFUNC;
# - a shared library that exports a function of the archive, since its
#   own calls can bind to a definition loaded before it. Linking the
#   archive with -Wl,--exclude-libs,libmfdk_libm.a keeps it local.
# It reads symbol tables, so the definitions of a stripped binary go
# unseen, and it reads only what the binary loads at start, not what it
# opens later with dlopen. A binary whose libraries ldd resolves none of
# is refused.
#   libm-check.sh <binary> [libm.so.6] [libmfdk_libm.a]
set -eu
export LC_ALL=C

binary=$1
libm=${2:-$(${CC:-cc} -print-file-name=libm.so.6)}
archive=${3:-$(dirname "$0")/../lib/libmfdk_libm.a}

# The functions whose result is the exact, correctly rounded one.
exact='ceil copysign fabs fdim floor fma fmax fmin fmod frexp ilogb ldexp
llrint llround logb lrint lround modf nearbyint nextafter remainder
remquo rint round roundeven scalbln scalbn sqrt trunc'

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for f in $exact; do printf '%s\n%sf\n' "$f" "$f"; done | sort -u > "$tmp/exact"
nm -D --defined-only "$libm" > "$tmp/libm.nm"
awk '{ sub(/@.*/, "", $3); print $3 }' "$tmp/libm.nm" | sort -u > "$tmp/libm"
comm -23 "$tmp/libm" "$tmp/exact" > "$tmp/inexact"
# The archive's libm functions, each with its size.
nm -S --defined-only "$archive" > "$tmp/archive.nm"
awk 'NF == 4 && $3 == "T" { print $4, $2 }' "$tmp/archive.nm" | sort -u > "$tmp/sized"
join "$tmp/sized" "$tmp/libm" > "$tmp/ours"

# The binary, then each shared library it loads.
# A static binary loads nothing, and ldd says so with an error.
ldd "$binary" > "$tmp/ldd" 2>/dev/null || true
{
    echo "$binary"
    awk '$2 == "=>" && $3 ~ /^\// { print $3 }' "$tmp/ldd"
} > "$tmp/objects"
# A binary that needs libraries ldd resolved none of, such as one built
# for another architecture, would pass with its libraries unread.
if [ "$(wc -l < "$tmp/objects")" -eq 1 ] && readelf -d "$binary" | grep -q '(NEEDED)'; then
    echo "cannot resolve the libraries of $binary" >&2
    exit 1
fi

failed=0
refuse() { echo "$1" >&2; failed=1; }
while read -r object; do
    case $(basename "$object") in
    ld-linux*|libc.so.6|libm.so.6|libmfdk.so.*) continue ;;
    libmvec.so.*) refuse "$binary loads $object"; continue ;;
    esac
    # A static binary has no dynamic symbols.
    nm -D --undefined-only "$object" > "$tmp/used.nm" 2>/dev/null || true
    awk '{ sub(/@.*/, "", $2); print $2 }' "$tmp/used.nm" | sort -u > "$tmp/used"
    found=$(comm -12 "$tmp/inexact" "$tmp/used")
    [ -z "$found" ] || refuse "$object takes these from $libm: $(echo $found)"
    found=$(grep '^_ZGV' "$tmp/used" || true)
    [ -z "$found" ] || refuse "$object takes vector functions: $(echo $found)"
    # Definitions: the full symbol table where there is one.
    nm -S --defined-only "$object" > "$tmp/defs.nm" 2>/dev/null || true
    [ -s "$tmp/defs.nm" ] || nm -D -S --defined-only "$object" > "$tmp/defs.nm"
    awk 'NF == 4 { print $4, $2, $3 }' "$tmp/defs.nm" | sort -u > "$tmp/defs"
    found=$(join "$tmp/ours" "$tmp/defs" | awk '$2 != $3 || $4 == "i" { print $1 }')
    [ -z "$found" ] || refuse "$object defines these, not from the archive: $(echo $found)"
    if [ "$object" != "$binary" ]; then
        nm -D --defined-only "$object" |
            awk '{ sub(/@.*/, "", $3); print $3 }' | sort -u > "$tmp/exported"
        found=$(cut -d' ' -f1 "$tmp/ours" | comm -12 - "$tmp/exported")
        [ -z "$found" ] || refuse "$object exports these of the archive: $(echo $found)"
    fi
done < "$tmp/objects"
exit $failed
