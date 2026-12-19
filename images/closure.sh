#!/bin/sh
# Copies the shared library closure of ELF files into ROOT, the tree of a
# FROM scratch image: every library the dynamic loader resolves for them
# and the loader itself, each through its symbolic links, the merged-/usr
# links /lib and /lib64 where the host has them, and the copyright file
# of each library's Debian package. It then writes ROOT/etc/ld.so.cache
# over the directories it filled and prints the packages as a CycloneDX
# SBOM fragment.
#
# Libraries under a prefix given with -x are the caller's and are left
# out. Every other library must belong to a Debian package: one that does
# not, or one the loader cannot resolve, fails the script.
#
# usage: closure.sh [-x PREFIX]... ROOT FILE...
set -eu

skip=
while getopts x: opt; do
    case $opt in
        x) skip="$skip $OPTARG" ;;
        *) exit 2 ;;
    esac
done
shift $((OPTIND - 1))
if [ $# -lt 2 ]; then
    echo "usage: $0 [-x PREFIX]... ROOT FILE..." >&2
    exit 2
fi
root=$1
shift
mkdir -p "$root"

# ldd prints "name => path (address)" for a library, "path (address)" for
# the loader and "name => not found" for a library it cannot resolve.
libs=
for f in "$@"; do
    out=$(ldd "$f")
    if printf '%s\n' "$out" | grep -q 'not found'; then
        printf '%s\n' "$out" >&2
        echo "$f: the loader does not resolve every library" >&2
        exit 1
    fi
    libs="$libs
$(printf '%s\n' "$out" | awk '$2 == "=>" && $3 ~ /^\// { print $3 } $1 ~ /^\// { print $1 }')"
done
libs=$(printf '%s\n' "$libs" | sed '/^$/d' | sort -u)

# Copies $1 into the root at its canonical directory, then the file each
# symbolic link on the way names; prints the file at the end.
copy() {
    dir=$(readlink -f "$(dirname "$1")")
    path=$dir/$(basename "$1")
    mkdir -p "$root$dir"
    cp -P --preserve=mode "$path" "$root$path"
    if [ -L "$path" ]; then
        target=$(readlink "$path")
        case $target in
            /*) ;;
            *) target=$dir/$target ;;
        esac
        copy "$target"
    else
        echo "$path"
    fi
}

# The package that owns $1, by its path or, where the package predates
# the merged /usr, by the path without /usr.
owner() {
    out=$(dpkg-query -S "$1" 2>/dev/null) || out=$(dpkg-query -S "${1#/usr}" 2>/dev/null) || return 1
    out=$(printf '%s\n' "$out" | grep -v '^diversion by' | head -n 1)
    out=${out%%: *}
    printf '%s\n' "${out%%, *}"
}

for d in /lib /lib64; do
    if [ -L "$d" ]; then
        cp -P "$d" "$root$d"
    fi
done

files=
for lib in $libs; do
    for prefix in $skip; do
        case $lib in "$prefix"/*) continue 2 ;; esac
    done
    files="$files $(copy "$lib")"
done

packages=
for f in $files; do
    if ! pkg=$(owner "$f"); then
        echo "$f is in no Debian package" >&2
        exit 1
    fi
    packages="$packages
$pkg"
done
packages=$(printf '%s\n' "$packages" | sed '/^$/d' | sort -u)

for pkg in $packages; do
    name=${pkg%%:*}
    copyright=/usr/share/doc/$name/copyright
    if [ ! -e "$copyright" ]; then
        echo "$pkg has no $copyright" >&2
        exit 1
    fi
    mkdir -p "$root/usr/share/doc/$name"
    cp -L "$copyright" "$root/usr/share/doc/$name/copyright"
done

# The loader reads the cache; ldconfig reads ROOT/etc/ld.so.conf, which
# the image does not keep, nor ldconfig's own auxiliary cache.
mkdir -p "$root/etc"
for f in $files; do dirname "$f"; done | sort -u > "$root/etc/ld.so.conf"
ldconfig -r "$root"
rm -f "$root/etc/ld.so.conf"
rm -rf "$root/var/cache/ldconfig"
rmdir -p "$root/var/cache" 2>/dev/null || true

# The fragment names the base's Debian release as its operating system
# and each package's source package, by which Debian publishes its
# security advisories, in the properties trivy reads them from. purl
# versions percent-encode ':' and '+'.
distro=$(cat /etc/debian_version)
for pkg in $packages; do
    dpkg-query -W -f '${Package} ${Version} ${Architecture} ${source:Package} ${source:Version}\n' "$pkg"
done | awk -v distro="$distro" '
    function enc(v) { gsub(/:/, "%3A", v); gsub(/\+/, "%2B", v); return v }
    function prop(k, v) { return sprintf(",{\"name\":\"aquasecurity:trivy:%s\",\"value\":\"%s\"}", k, v) }
    BEGIN {
        printf "{\"bomFormat\":\"CycloneDX\",\"specVersion\":\"1.6\",\"components\":["
        printf "{\"type\":\"operating-system\",\"name\":\"debian\",\"version\":\"%s\"}", distro
    }
    {
        src = $5; epoch = ""
        if (src ~ /:/) { epoch = substr(src, 1, index(src, ":") - 1); src = substr(src, index(src, ":") + 1) }
        n = split(src, part, "-"); release = part[n]; upstream = substr(src, 1, length(src) - length(release) - 1)
        if (n == 1) { upstream = src; release = "" }
        props = prop("SrcName", $4) prop("SrcVersion", upstream)
        if (release != "") props = props prop("SrcRelease", release)
        if (epoch != "") props = props prop("SrcEpoch", epoch)
        printf ",{\"type\":\"library\",\"name\":\"%s\",\"version\":\"%s\",\"purl\":\"pkg:deb/debian/%s@%s?arch=%s&distro=debian-%s\",\"properties\":[%s]}", $1, $2, $1, enc($2), $3, distro, substr(props, 2)
    }
    END { print "]}" }
'
