//! Loads libmxl-monitoring: the domain runtime's, in a test that needs
//! `MFDK_DOMAIN_RUNTIME` set to its prefix (`.../opt/mxl`), and stand-ins
//! the C compiler builds.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, process, ptr};

use mxl_sys::monitoring::*;
use mxl_sys::{MXL_DATA_FORMAT_VIDEO, MXL_ERR_OUT_OF_RANGE_TOO_LATE, MXL_STATUS_OK, mxlRational};

/// The functions a stand-in only has to export.
const UNUSED: [&str; 12] = [
    "SetFlowTarget",
    "SetFlowFormat",
    "SetFlowTiming",
    "RecordAccess",
    "RecordRead",
    "RecordReadContent",
    "RecordSkipped",
    "RecordWrite",
    "RecordWriteOutcome",
    "RecordWriteContent",
    "Bcp008GetStatuses",
    "Bcp008GetCounters",
];

/// Opens a stand-in whose snapshots say `version` and `size` and which
/// exports `unused` besides, and returns the error, if any.
fn stand_in(name: &str, version: u32, size: usize, unused: &[&str]) -> Option<String> {
    let dir = env::temp_dir().join(format!("mxl-monitoring-{name}-{}", process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (source, library) = (dir.join("lib.c"), dir.join("lib.so"));
    let mut c = format!(
        "#include <stddef.h>\n\
         int mxlMonitoringCreate(void *c, void **m) {{ *m = 0; return 0; }}\n\
         int mxlMonitoringDestroy(void *m) {{ return 0; }}\n\
         int mxlMonitoringAddFlow(void *m, char *i, int r, void **f) {{ *f = 0; return 0; }}\n\
         int mxlMonitoringSnapshot(void *m, unsigned *s, size_t *n) \
         {{ s[0] = {version}; s[1] = {size}; return 0; }}\n"
    );
    for f in unused {
        c += &format!("int mxlMonitoring{f}(void) {{ return 0; }}\n");
    }
    fs::write(&source, c).unwrap();
    let cc = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .args([&library, &source])
        .status()
        .expect("cc runs");
    assert!(cc.success());
    // SAFETY: the stand-in has no initialisers.
    let error = unsafe { LibmxlMonitoring::open(&library) }.err();
    fs::remove_dir_all(&dir).unwrap();
    error.map(|e| e.to_string())
}

#[test]
fn another_snapshot_layout_is_refused() {
    let size = size_of::<mxlMonitoringFlowSnapshot>();
    assert_eq!(stand_in("same", 2, size, &UNUSED), None);
    let version = stand_in("version", 3, size, &UNUSED).expect("version 3 is refused");
    assert!(version.contains("version 3"), "{version}");
    let longer = stand_in("size", 2, size + 8, &UNUSED).expect("a longer snapshot is refused");
    assert!(longer.contains(&format!("{} bytes", size + 8)), "{longer}");
}

#[test]
fn a_library_that_is_missing_or_lacks_a_function_is_refused() {
    // SAFETY: nothing is there to initialise.
    let missing = unsafe { LibmxlMonitoring::open("/nonexistent/libmxl-monitoring.so") };
    assert!(missing.is_err());
    let size = size_of::<mxlMonitoringFlowSnapshot>();
    let renamed =
        stand_in("renamed", 2, size, &UNUSED[1..]).expect("a missing function is refused");
    assert!(renamed.contains("mxlMonitoringSetFlowTarget"), "{renamed}");
}

// One grain read and three lost: the counts and BCP-008's judgement of them
// cross the binding, which also proves the layouts of the structs passed in.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_recorded_loss_reaches_the_snapshot_and_the_status() {
    let prefix = PathBuf::from(
        env::var_os("MFDK_DOMAIN_RUNTIME").expect("MFDK_DOMAIN_RUNTIME names the runtime's prefix"),
    );
    let path = prefix.join(
        Path::new(LIBMXL_MONITORING_PATH)
            .strip_prefix("/opt/mxl")
            .unwrap(),
    );
    // SAFETY: the path names the domain runtime's libmxl-monitoring. Every
    // pointer below is to a live local or a handle of the context, which is
    // destroyed last.
    unsafe {
        let lib = LibmxlMonitoring::open(path).expect("libmxl-monitoring loads");
        let mut context = ptr::null_mut();
        assert_eq!(
            lib.mxlMonitoringCreate(ptr::null(), &mut context),
            MXL_STATUS_OK
        );
        let mut flow = ptr::null_mut();
        let role = MXL_MONITORING_ROLE_READER;
        let added = lib.mxlMonitoringAddFlow(context, c"in".as_ptr(), role, &mut flow);
        assert_eq!(added, MXL_STATUS_OK);
        let format = mxlMonitoringFlowFormat {
            version: 1,
            size: size_of::<mxlMonitoringFlowFormat>() as _,
            format: MXL_DATA_FORMAT_VIDEO as _,
            unit: MXL_MONITORING_UNIT_GRAIN,
            rate: mxlRational {
                numerator: 50,
                denominator: 1,
            },
            ..Default::default()
        };
        assert_eq!(lib.mxlMonitoringSetFlowFormat(flow, &format), MXL_STATUS_OK);
        lib.mxlMonitoringRecordAccess(flow, MXL_MONITORING_ACCESS_OPEN, MXL_STATUS_OK);

        let snapshot = || {
            let (mut s, mut count) = (mxlMonitoringFlowSnapshot::default(), 1);
            assert_eq!(
                lib.mxlMonitoringSnapshot(context, &mut s, &mut count),
                MXL_STATUS_OK
            );
            s
        };
        let judge = |before: &_, after: &_| {
            let mut statuses = mxlMonitoringBcp008Statuses {
                version: 1,
                size: size_of::<mxlMonitoringBcp008Statuses>() as _,
                ..Default::default()
            };
            let status = lib.mxlMonitoringBcp008GetStatuses(before, after, &mut statuses);
            assert_eq!(status, MXL_STATUS_OK);
            statuses.connection.status
        };
        let start = snapshot();
        lib.mxlMonitoringRecordRead(flow, MXL_STATUS_OK, 100, 1);
        let read = snapshot();
        assert_eq!(judge(&start, &read), MXL_MONITORING_BCP008_HEALTHY);
        lib.mxlMonitoringRecordRead(flow, MXL_ERR_OUT_OF_RANGE_TOO_LATE, 101, 1);
        lib.mxlMonitoringRecordSkipped(flow, 3);
        let lost = snapshot();
        assert_eq!((read.skipped, lost.skipped), (0, 3));
        assert_eq!(judge(&read, &lost), MXL_MONITORING_BCP008_UNHEALTHY);
        lib.mxlMonitoringDestroy(context);
    }
}
