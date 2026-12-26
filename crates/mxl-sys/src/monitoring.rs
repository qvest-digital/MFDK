//! Bindings to libmxl-monitoring, loaded at run time.
//!
//! They cover the functions that record a flow's reads and writes and judge
//! two snapshots of it for BCP-008, at the release `bom/bom.yaml` pins.
//! `domain-runtime/monitoring_bindings.sh` generates them.

use std::error::Error;
use std::ffi::OsStr;
use std::ptr;

include!("monitoring_bindings.rs");

impl LibmxlMonitoring {
    /// Opens libmxl-monitoring at `path` and checks that it lays a snapshot
    /// out as these bindings do.
    ///
    /// The library has no version call. This finds a missing function and a
    /// snapshot of another version or size. It does not find a change that
    /// keeps both, such as other enum values, or another layout of a struct
    /// the caller fills; [`LIBMXL_MONITORING_PATH`] names one release.
    ///
    /// # Safety
    ///
    /// `path` names a libmxl-monitoring. Its initialisers, and those of the
    /// libmxl it loads, run here.
    pub unsafe fn open(path: impl AsRef<OsStr>) -> Result<Self, Box<dyn Error + Send + Sync>> {
        // SAFETY: the caller's contract.
        let lib = unsafe { Self::new(path) }?;
        let mut context = ptr::null_mut();
        // SAFETY: null options are the defaults, and `context` outlives the call.
        let status = unsafe { lib.mxlMonitoringCreate(ptr::null(), &mut context) };
        if status != super::MXL_STATUS_OK {
            return Err(format!("mxlMonitoringCreate: status {status}").into());
        }
        let mut flow = ptr::null_mut();
        // The library writes its own snapshot size, whatever the caller's,
        // so a larger one needs room.
        let mut room = [(); 8].map(|()| mxlMonitoringFlowSnapshot::default());
        let mut count = 1;
        // SAFETY: the context was created above, the name is a C string, and
        // `room` holds more than the one snapshot `count` asks for.
        let status = unsafe {
            let role = MXL_MONITORING_ROLE_READER;
            match lib.mxlMonitoringAddFlow(context, c"open".as_ptr(), role, &mut flow) {
                super::MXL_STATUS_OK => {
                    lib.mxlMonitoringSnapshot(context, room.as_mut_ptr(), &mut count)
                }
                failed => failed,
            }
        };
        // SAFETY: the context was created above and is not used again.
        unsafe { lib.mxlMonitoringDestroy(context) };
        if status != super::MXL_STATUS_OK {
            return Err(format!("no snapshot of a new flow: status {status}").into());
        }
        let got = (room[0].version, room[0].size as usize);
        let want = (SNAPSHOT_VERSION, size_of::<mxlMonitoringFlowSnapshot>());
        if got != want {
            return Err(format!(
                "its snapshot is version {} of {} bytes, the bindings' is version {} of {}",
                got.0, got.1, want.0, want.1
            )
            .into());
        }
        Ok(lib)
    }
}

/// The snapshot version of the pinned release's header, which names it in a
/// comment only.
const SNAPSHOT_VERSION: u32 = 2;
