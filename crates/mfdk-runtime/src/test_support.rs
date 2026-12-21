use mfdk_rt::fault::Record;
use mxl_sys::Libmxl;
use std::{env, fs, path::PathBuf};
pub fn fault_record(dir: &std::path::Path) -> &'static Record {
    let (record, _) = Record::open(&dir.join("fault")).unwrap();
    Box::leak(Box::new(record))
}
pub fn libmxl() -> Libmxl {
    let runtime = env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix");
    // SAFETY: the path names libmxl, whose initialisers need nothing
    // from the caller.
    unsafe { Libmxl::new(PathBuf::from(runtime).join("lib/libmxl.so.1")) }.unwrap()
}

/// A domain directory of the test's own, removed when dropped.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(group: &str, name: &str) -> Self {
        let id = std::process::id();
        let dir = PathBuf::from(format!("/dev/shm/mfdk-{group}-{id}-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
