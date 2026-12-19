//! A C extension's hooks as the runtime calls them, and the registry calls
//! its `contribute` makes.
use std::ffi::{CString, c_void};
use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use mfdk::ext::{Absent, Hooks, Registry, Staging, StagingAlloc};

use crate::Buf;
use crate::bindings::*;

/// A C extension's table.
struct CExt(mfdk_ext_v1);

// SAFETY: the header has the runtime call an extension's hooks one at a
// time, from any thread, and its table and user pointer outlive the
// process.
unsafe impl Sync for CExt {}
// SAFETY: as above.
unsafe impl Send for CExt {}

/// The hooks of the table at `at`, one per table for the process.
pub fn hooks(at: *const mfdk_ext_v1, table: mfdk_ext_v1) -> &'static dyn Hooks {
    static TABLES: Mutex<Vec<(usize, &'static CExt)>> = Mutex::new(Vec::new());
    let mut tables = TABLES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, h)) = tables.iter().find(|(a, _)| *a == at as usize) {
        return *h;
    }
    let h: &'static CExt = Box::leak(Box::new(CExt(table)));
    tables.push((at as usize, h));
    h
}

/// What a hook left in its reason buffer, or its status.
fn reason(buf: &Buf, status: mfdk_status) -> String {
    if buf.0.is_empty() {
        format!("status {status}")
    } else {
        String::from_utf8_lossy(&buf.0).into_owned()
    }
}

impl CExt {
    /// Calls a hook that answers with a status and a reason.
    fn ask(&self, call: impl FnOnce(*mut mfdk_buf) -> mfdk_status) -> Result<(), String> {
        let mut buf = Buf::default();
        match call((&raw mut buf).cast()) {
            s if s == MFDK_OK as mfdk_status => Ok(()),
            s => Err(reason(&buf, s)),
        }
    }
}

impl Hooks for CExt {
    fn configure(&self, section: &str) -> Result<(), String> {
        let Some(f) = self.0.configure else {
            return Ok(());
        };
        let json = CString::new(section).map_err(|e| e.to_string())?;
        // SAFETY: the extension's hook, with its user pointer, a string and
        // a buffer that outlive the call.
        self.ask(|buf| unsafe { f(self.0.user, json.as_ptr(), buf) })
    }

    fn provision(&self) -> Result<(), Absent> {
        let Some(f) = self.0.provision else {
            return Ok(());
        };
        let mut buf = Buf::default();
        // SAFETY: the extension's hook, with its user pointer and a buffer
        // that outlives the call.
        let status = unsafe { f(self.0.user, (&raw mut buf).cast()) };
        match status {
            s if s == MFDK_OK as mfdk_status => Ok(()),
            s if s == MFDK_ABSENT_LATER as mfdk_status => Err(Absent::MayAppear(reason(&buf, s))),
            s => Err(Absent::Unmet(reason(&buf, s))),
        }
    }

    fn contribute(&self, registry: &mut Registry) {
        let Some(f) = self.0.contribute else {
            return;
        };
        let mut r: &mut Registry = registry;
        // SAFETY: the extension's hook, with its user pointer and the
        // handle the mfdk_reg_* calls cast back while it runs.
        unsafe { f(self.0.user, (&raw mut r).cast()) };
    }

    fn start(&self) -> Result<(), String> {
        let Some(f) = self.0.start else {
            return Ok(());
        };
        // SAFETY: the extension's hook, with its user pointer and a buffer
        // that outlives the call.
        self.ask(|buf| unsafe { f(self.0.user, buf) })
    }

    fn drain(&self, reason: &str, budget: Duration) {
        let (Some(f), Ok(reason)) = (self.0.drain, CString::new(reason)) else {
            return;
        };
        let ns = u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the extension's hook, with its user pointer and a string
        // that outlives the call.
        unsafe { f(self.0.user, reason.as_ptr(), ns) };
    }

    fn stop(&self) {
        if let Some(f) = self.0.stop {
            // SAFETY: the extension's hook with its user pointer.
            unsafe { f(self.0.user) };
        }
    }
}

/// The registry behind the handle `contribute` received.
///
/// # Safety
/// `r` is that handle, while `contribute` runs.
unsafe fn registry<'x, 'r>(r: *mut mfdk_registry) -> Option<&'x mut Registry<'r>> {
    // SAFETY: as the caller's: r points to contribute's `&mut Registry`.
    unsafe { r.cast::<&'x mut Registry<'r>>().as_mut() }.map(|r| &mut **r)
}

type Alloc = unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void;
type Release = unsafe extern "C" fn(*mut c_void, *mut c_void, usize);

/// A C staging allocation hook.
struct CStaging {
    alloc: Alloc,
    release: Release,
    user: *mut c_void,
}

// SAFETY: the header has the hook hand out memory from any thread, and its
// user pointer outlive the process.
unsafe impl Sync for CStaging {}

/// A staging buffer a C hook gave.
struct CBuf {
    p: *mut u8,
    len: usize,
    release: Release,
    user: *mut c_void,
}

// SAFETY: the buffer is the hook's to hand to one writer, which alone
// uses it until it drops it.
unsafe impl Send for CBuf {}

impl Deref for CBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: the hook gave `len` bytes at `p`, held until the drop.
        unsafe { std::slice::from_raw_parts(self.p, self.len) }
    }
}

impl DerefMut for CBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in deref, and the buffer is this writer's alone.
        unsafe { std::slice::from_raw_parts_mut(self.p, self.len) }
    }
}

impl Drop for CBuf {
    fn drop(&mut self) {
        // SAFETY: the hook's own memory, given back once.
        unsafe { (self.release)(self.user, self.p.cast(), self.len) };
    }
}

impl StagingAlloc for CStaging {
    fn alloc(&self, len: usize) -> Option<Staging> {
        // SAFETY: the hook with its user pointer.
        let p = unsafe { (self.alloc)(self.user, len) }.cast::<u8>();
        (!p.is_null()).then(|| {
            Box::new(CBuf {
                p,
                len,
                release: self.release,
                user: self.user,
            }) as Staging
        })
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_reg_staging(
    r: *mut mfdk_registry,
    alloc: Option<Alloc>,
    release: Option<Release>,
    user: *mut c_void,
) -> mfdk_status {
    // SAFETY: NULL or the handle contribute received.
    let (Some(r), Some(alloc), Some(release)) = (unsafe { registry(r) }, alloc, release) else {
        return MFDK_ERR_ARG;
    };
    let hook: &'static CStaging = Box::leak(Box::new(CStaging {
        alloc,
        release,
        user,
    }));
    let had = r.staging_alloc().is_some();
    r.staging(hook);
    if had {
        MFDK_ERR_STATE
    } else {
        MFDK_OK as mfdk_status
    }
}
