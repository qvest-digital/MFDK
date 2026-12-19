//! What `mfdk_build_info` reports of the libmxl a process runs: the file
//! it mapped, as `/proc/self/maps` names it, its sha256, and the key of
//! the domain runtime it came from.

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The file a mapping in `maps`, the text of `/proc/<pid>/maps`, names
/// whose file name starts with `prefix`, such as `libmxl.so`.
pub fn mapped(maps: &str, prefix: &str) -> Option<PathBuf> {
    maps.lines()
        .filter_map(|line| {
            // address perms offset dev inode pathname; the pathname may
            // hold spaces. A deleted file's ends in " (deleted)", a path
            // that names no file, so its hash is unknown.
            let mut fields = line.splitn(6, ' ');
            let path = fields.nth(5)?.trim_start();
            path.starts_with('/').then_some(path)
        })
        .map(Path::new)
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
        })
        .map(Path::to_path_buf)
}

/// The sha256 of the file at `path`, in lower-case hex.
pub fn sha256(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The domain runtime key beside the libmxl at `lib`, `<prefix>/lib/...`:
/// the file `<prefix>/share/mfdk/domain-runtime-key`, trimmed.
pub fn domain_runtime_key(lib: &Path) -> Option<String> {
    let prefix = lib.parent()?.parent()?;
    let key = std::fs::read_to_string(prefix.join("share/mfdk/domain-runtime-key")).ok()?;
    Some(key.trim().to_owned()).filter(|k| !k.is_empty())
}

/// The libmxl this process mapped, as `(sha256, domain runtime key)`,
/// each empty when it cannot be read.
pub fn libmxl() -> (String, String) {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let Some(lib) = mapped(&maps, "libmxl.so") else {
        return Default::default();
    };
    (
        sha256(&lib).unwrap_or_default(),
        domain_runtime_key(&lib).unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAPS: &str = "\
55d0c0a00000-55d0c0a20000 r--p 00000000 fd:01 1234   /usr/bin/fn
7f1c2a000000-7f1c2a021000 rw-p 00000000 00:00 0
7f1c2b000000-7f1c2b100000 r-xp 00010000 fd:01 99     /opt/mxl/lib/libmxl.so.1.1.0
7f1c2c000000-7f1c2c100000 r-xp 00000000 fd:01 98     /opt/my dir/libmxl-fabrics.so.1
7ffd5e000000-7ffd5e021000 rw-p 00000000 00:00 0      [stack]
";

    #[test]
    fn the_mapped_libmxl_is_found_by_its_file_name() {
        assert_eq!(
            mapped(MAPS, "libmxl.so"),
            Some(PathBuf::from("/opt/mxl/lib/libmxl.so.1.1.0"))
        );
        assert_eq!(
            mapped(MAPS, "libmxl-fabrics"),
            Some(PathBuf::from("/opt/my dir/libmxl-fabrics.so.1")),
            "a path with a space"
        );
        assert_eq!(mapped(MAPS, "libc.so"), None);
        assert_eq!(mapped("", "libmxl.so"), None);
    }

    #[test]
    fn the_key_sits_beside_the_library() {
        let dir = std::env::temp_dir().join(format!("mfdk-obs-key-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::create_dir_all(dir.join("share/mfdk")).unwrap();
        let lib = dir.join("lib/libmxl.so.1");
        std::fs::write(&lib, b"abc").unwrap();
        assert_eq!(domain_runtime_key(&lib), None);
        std::fs::write(
            dir.join("share/mfdk/domain-runtime-key"),
            "dr-8f3f1096-0123456789ab\n",
        )
        .unwrap();
        assert_eq!(
            domain_runtime_key(&lib).as_deref(),
            Some("dr-8f3f1096-0123456789ab")
        );
        assert_eq!(
            sha256(&lib).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
