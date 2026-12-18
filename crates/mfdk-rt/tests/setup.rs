//! The RT set-up against the kernel it runs on. A step granted here is
//! checked to have taken effect; one refused is checked against the limit
//! or capability that refused it. Each refusal path also runs with the
//! limit lowered and the capability dropped, in a child process of this
//! test binary, so it runs whatever this host grants.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::ffi::CString;
use std::path::Path;
use std::process::Command;
use std::{env, fs, mem, ptr, thread};

use mfdk_rt::setup::{self, Process, Report, Step, Thread};
use mfdk_rt::{fault, fpenv};

/// Set in the child process a test runs itself in.
const CHILD: &str = "MFDK_SETUP_TEST_CHILD";

/// Runs test `name` again in a child process with `CHILD` set, and asserts
/// it passed; false in the child itself.
fn parent(name: &str) -> bool {
    if env::var_os(CHILD).is_some() {
        return false;
    }
    let out = Command::new(env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{name} in a child: {text}");
    assert!(text.contains("1 passed"), "{name} did not run: {text}");
    true
}

fn lower(resource: libc::__rlimit_resource_t, to: libc::rlim_t) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid pointer for both calls.
    unsafe {
        assert_eq!(libc::getrlimit(resource, &mut limit), 0);
        limit.rlim_cur = to.min(limit.rlim_cur);
        assert_eq!(libc::setrlimit(resource, &limit), 0);
    }
}

fn limit(resource: libc::__rlimit_resource_t) -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid out-pointer for the call.
    assert_eq!(unsafe { libc::getrlimit(resource, &mut limit) }, 0);
    limit.rlim_cur
}

/// A hex mask of the calling thread's `/proc` status, such as `CapEff`.
fn status_mask(key: &str) -> u64 {
    let status = fs::read_to_string("/proc/thread-self/status").unwrap();
    let hex = status
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
        .unwrap();
    u64::from_str_radix(hex.trim(), 16).unwrap()
}

/// Effective capability `cap` of the calling thread, which the threads it
/// spawns inherit.
fn has_cap(cap: u32) -> bool {
    status_mask("CapEff") & 1 << cap != 0
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Drops capability `cap`, below 32, from the calling thread's effective
/// set, which needs no privilege.
fn drop_cap(cap: u32) {
    let mut header = CapHeader {
        version: 0x2008_0522,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    // SAFETY: capget writes two CapData, version 3's layout, to `data`, and
    // capset reads the header and both back.
    unsafe {
        assert_eq!(
            libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()),
            0
        );
        data[0].effective &= !(1 << cap);
        assert_eq!(
            libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()),
            0
        );
    }
    assert!(!has_cap(cap));
}

/// The calling thread's nice value.
fn nice() -> i32 {
    // SAFETY: getpriority reads only integers; Linux keeps nice per thread.
    unsafe {
        libc::getpriority(
            libc::PRIO_PROCESS,
            libc::id_t::try_from(setup::thread_id()).unwrap(),
        )
    }
}

fn step<'r>(r: &'r Report, name: &str) -> &'r Step {
    &r.steps.iter().find(|(n, _)| *n == name).unwrap().1
}

/// The calling thread's CPUs.
fn affinity() -> Vec<usize> {
    // SAFETY: `set` is a valid cpu_set_t of the size passed.
    let mut set = unsafe { mem::zeroed::<libc::cpu_set_t>() };
    // SAFETY: as above; pid 0 names the calling thread.
    assert_eq!(
        unsafe { libc::sched_getaffinity(0, mem::size_of::<libc::cpu_set_t>(), &mut set) },
        0
    );
    let max = 8 * mem::size_of::<libc::cpu_set_t>();
    // SAFETY: every index is below the set's size in bits.
    (0..max)
        .filter(|&c| unsafe { libc::CPU_ISSET(c, &set) })
        .collect()
}

fn policy() -> i32 {
    // SAFETY: sched_getscheduler on pid 0 names the calling thread.
    unsafe { libc::sched_getscheduler(0) }
}

/// A thread's set-up asking for SCHED_FIFO 49, and its nice value after.
fn fifo_thread() -> (Report, i32) {
    thread::spawn(|| {
        let mut r = Report::default();
        setup::thread(
            &Thread {
                denormal: false,
                cpu: None,
                priority: Some(49),
            },
            &mut r,
        );
        let held = matches!(step(&r, "fifo"), Step::Active(_));
        assert_eq!(policy() == libc::SCHED_FIFO, held, "{r}");
        (r, nice())
    })
    .join()
    .unwrap()
}

// SCHED_FIFO 49 is held wherever the RT priority limit or CAP_SYS_NICE
// admits it, and the thread then runs it. CI raises the limit.
#[test]
fn fifo_is_held_where_the_kernel_grants_it() {
    let (r, _) = fifo_thread();
    let granted = has_cap(23) || limit(libc::RLIMIT_RTPRIO) >= 49;
    assert_eq!(matches!(step(&r, "fifo"), Step::Active(_)), granted, "{r}");
    assert_eq!(r.fifo_held(), granted);
}

// Below the limit and without CAP_SYS_NICE, FIFO is refused, the report
// names both, and the thread stays SCHED_OTHER, at nice -20 where the nice
// limit admits it. CI raises that limit.
#[test]
fn fifo_refused_names_the_limit() {
    if parent("fifo_refused_names_the_limit") {
        return;
    }
    drop_cap(23);
    lower(libc::RLIMIT_RTPRIO, 0);
    let before = nice();
    let (r, after) = fifo_thread();
    let Step::Degraded(why) = step(&r, "fifo") else {
        panic!("{r}");
    };
    assert!(why.contains("no CAP_SYS_NICE and RLIMIT_RTPRIO 0"), "{why}");
    assert!(!r.fifo_held());
    if limit(libc::RLIMIT_NICE) >= 40 {
        assert!(why.ends_with("; SCHED_OTHER nice -20"), "{why}");
        assert_eq!(after, -20);
    } else {
        assert!(why.ends_with("; SCHED_OTHER, nice -20 refused"), "{why}");
        assert_eq!(after, before);
    }
}

fn process(hard_rt: usize, domain: &Path) -> (Report, Option<setup::Cpus>) {
    process_listing(hard_rt, domain, &[])
}

fn process_listing(
    hard_rt: usize,
    domain: &Path,
    memory_fs: &[u64],
) -> (Report, Option<setup::Cpus>) {
    setup::process(&Process {
        capabilities: false,
        priority: 49,
        hard_rt,
        domain,
        memory_fs,
    })
}

fn locked_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let kib = status
        .lines()
        .find_map(|l| l.strip_prefix("VmLck:"))
        .unwrap();
    kib.trim().trim_end_matches(" kB").parse().unwrap()
}

// The memory lock holds where the memlock limit or CAP_IPC_LOCK admits
// it, and the locked bytes are those reported. CI lifts the limit.
#[test]
fn memory_is_locked_where_permitted() {
    if parent("memory_is_locked_where_permitted") {
        return;
    }
    let permitted = has_cap(14) || limit(libc::RLIMIT_MEMLOCK) == libc::RLIM_INFINITY;
    let (mut r, _) = process(0, Path::new("/dev/shm"));
    setup::lock(&mut r);
    match step(&r, "mlock") {
        Step::Active(why) => {
            assert!(permitted, "locked without the permission: {why}");
            assert!(locked_kib() > 0);
            assert_eq!(why, &format!("{} KiB locked", locked_kib()));
        }
        other => assert!(!permitted, "{other:?}"),
    }
}

// With the memlock limit lowered and without CAP_IPC_LOCK, the lock is
// refused and the report names the limit; nothing is locked.
#[test]
fn a_memory_lock_refused_names_the_limit() {
    if parent("a_memory_lock_refused_names_the_limit") {
        return;
    }
    drop_cap(14);
    lower(libc::RLIMIT_MEMLOCK, 64 * 1024);
    let (mut r, _) = process(0, Path::new("/dev/shm"));
    setup::lock(&mut r);
    let Step::Degraded(why) = step(&r, "mlock") else {
        panic!("{r}");
    };
    assert!(why.contains("RLIMIT_MEMLOCK 65536 bytes"), "{why}");
    assert_eq!(locked_kib(), 0);
    assert!(matches!(step(&r, "limits"), Step::Degraded(w) if w.contains("CAP_IPC_LOCK")));
}

// The process steps lock nothing: the lock comes once the buffers it is
// to hold exist, and holds a buffer prefaulted and mapped before it. It
// holds nothing mapped after it, as an input's flow is: a lock of every
// later mapping would count an upstream's ring into this process's
// locked memory.
#[test]
fn the_memory_lock_holds_what_was_built_before_it() {
    if parent("the_memory_lock_holds_what_was_built_before_it") {
        return;
    }
    let (mut r, _) = process(0, Path::new("/dev/shm"));
    assert!(r.steps.iter().all(|(name, _)| *name != "mlock"), "{r}");
    assert_eq!(locked_kib(), 0);
    let mut built = vec![0u8; 8 << 20];
    setup::prefault(&mut built);
    setup::lock(&mut r);
    if let Step::Active(_) = step(&r, "mlock") {
        assert!(locked_kib() >= 8 << 10, "{} KiB", locked_kib());
        let held = locked_kib();
        let mut later = vec![0u8; 8 << 20];
        setup::prefault(&mut later);
        assert_eq!(locked_kib(), held, "a later mapping was locked");
        later[0] = 1;
    }
    built[0] = 1;
}

// A buffer made after the memory lock, as an input's held slot is, is
// locked on its own where the limit admits it.
#[test]
fn a_buffer_made_after_the_lock_is_locked_on_its_own() {
    if parent("a_buffer_made_after_the_lock_is_locked_on_its_own") {
        return;
    }
    let permitted = has_cap(14) || limit(libc::RLIMIT_MEMLOCK) == libc::RLIM_INFINITY;
    let mut r = Report::default();
    setup::lock(&mut r);
    let before = locked_kib();
    let mut slot = vec![0u8; 8 << 20];
    let locked = setup::prefault_and_lock(&mut slot);
    assert!(locked || !permitted, "{r}");
    if locked {
        assert!(locked_kib() >= before + (8 << 10), "{} KiB", locked_kib());
    }
    slot[0] = 1;
}

// Prefault maps every page of a buffer and keeps its bytes.
#[test]
fn prefault_maps_every_page_and_keeps_its_bytes() {
    // SAFETY: getauxval reads the auxiliary vector the kernel gave the
    // process.
    let page = unsafe { libc::getauxval(libc::AT_PAGESZ) } as usize;
    let len = 64 * page;
    // SAFETY: an anonymous private mapping with no address hint; the
    // result is checked before use.
    let map = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    let resident = || {
        let mut v = vec![0u8; 64];
        // SAFETY: `map` is the page-aligned mapping of `len` bytes, and `v`
        // holds a byte per page of it.
        assert_eq!(unsafe { libc::mincore(map, len, v.as_mut_ptr()) }, 0);
        v.iter().filter(|b| *b & 1 == 1).count()
    };
    assert_eq!(resident(), 0);
    // SAFETY: the mapping is `len` writable bytes, used through this slice
    // alone until it is unmapped.
    let buf = unsafe { std::slice::from_raw_parts_mut(map.cast::<u8>(), len) };
    buf[page] = 7;
    setup::prefault(buf);
    assert_eq!(resident(), 64);
    assert_eq!((buf[page], buf[0]), (7, 0));
    // SAFETY: the mapping made above, unmapped once.
    assert_eq!(unsafe { libc::munmap(map, len) }, 0);
}

// Prefault reaches every page a buffer spans where it does not start on
// a page, the last one included, which a byte every page from its first
// misses: a 1080p v210 grain of 1350 pages at a heap offset spans 1351.
#[test]
fn prefault_maps_the_last_page_of_a_buffer_off_a_page() {
    // SAFETY: getauxval reads the auxiliary vector the kernel gave the
    // process.
    let page = unsafe { libc::getauxval(libc::AT_PAGESZ) } as usize;
    let len = 5 * page;
    // SAFETY: an anonymous private mapping with no address hint; the
    // result is checked before use.
    let map = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: the mapping is `len` writable bytes, used through this slice
    // alone until it is unmapped.
    let buf = unsafe { std::slice::from_raw_parts_mut(map.cast::<u8>(), len) };
    setup::prefault(&mut buf[16..16 + 4 * page]);
    let mut v = vec![0u8; 5];
    // SAFETY: `map` is the page-aligned mapping of `len` bytes, and `v`
    // holds a byte per page of it.
    assert_eq!(unsafe { libc::mincore(map, len, v.as_mut_ptr()) }, 0);
    assert!(v.iter().all(|b| b & 1 == 1), "resident pages {v:?}");
    // SAFETY: the mapping made above, unmapped once.
    assert_eq!(unsafe { libc::munmap(map, len) }, 0);
}

// A thread's set-up locks its stack where the memory lock admits it,
// which maps all of it; where it is refused, the step names the limit.
#[test]
fn a_thread_locks_its_stack() {
    if parent("a_thread_locks_its_stack") {
        return;
    }
    let unlimited = has_cap(14) || limit(libc::RLIMIT_MEMLOCK) == libc::RLIM_INFINITY;
    let before = locked_kib();
    thread::spawn(move || {
        let mut r = Report::default();
        setup::thread(
            &Thread {
                denormal: false,
                cpu: None,
                priority: None,
            },
            &mut r,
        );
        match step(&r, "stack lock") {
            Step::Active(kib) => {
                let kib: u64 = kib.trim_end_matches(" KiB").parse().unwrap();
                assert!(kib > 0 && locked_kib() >= before + kib, "{r}");
            }
            Step::Degraded(why) => {
                assert!(!unlimited, "{why}");
                assert!(why.contains("RLIMIT_MEMLOCK"), "{why}");
            }
            Step::Off(why) => panic!("{why}"),
        }
    })
    .join()
    .unwrap();
}

// A request and limit of every allowed CPU pin where no smaller quota
// says otherwise: the hard-rt CPU leaves the calling thread's set, which
// the later threads inherit. Pinning a thread to one CPU needs no
// privilege.
#[test]
fn cpus_are_planned_and_threads_pinned() {
    if parent("cpus_are_planned_and_threads_pinned") {
        return;
    }
    let allowed = affinity();
    let millis = (allowed.len() * 1000).to_string();
    // SAFETY: the child process runs this test alone, on one thread.
    unsafe {
        env::set_var("MFDK_CPU_REQUEST", &millis);
        env::set_var("MFDK_CPU_LIMIT", &millis);
    }
    let (r, cpus) = process(1, Path::new("/dev/shm"));
    match cpus {
        Some(cpus) if allowed.len() > 1 => {
            assert_eq!(affinity(), cpus.non_rt, "{r}");
            assert!(!cpus.non_rt.contains(&cpus.rt[0]));
            assert!(matches!(step(&r, "isolation"), Step::Active(_)));
        }
        Some(_) => assert!(matches!(step(&r, "cpus"), Step::Degraded(_))),
        None => {
            assert!(
                matches!(step(&r, "cpus"), Step::Off(w) if w.contains("quota")),
                "{r}"
            );
            assert_eq!(affinity(), allowed);
        }
    }
    let cpu = *allowed.last().unwrap();
    let (r, now) = thread::spawn(move || {
        let mut r = Report::default();
        setup::thread(
            &Thread {
                denormal: false,
                cpu: Some(cpu),
                priority: None,
            },
            &mut r,
        );
        (r, affinity())
    })
    .join()
    .unwrap();
    assert_eq!(step(&r, "pin"), &Step::Active(format!("cpu {cpu}")));
    assert_eq!(now, [cpu]);
}

// A thread that computes content runs under the denormal mode after its
// set-up, with its timer slack at 1 ns and every signal blocked but the
// fault signals, which a fault record's handler takes: a blocked hardware
// fault would kill with the default action instead.
#[test]
fn a_content_thread_takes_the_denormal_mode() {
    let (r, mode, slack, blocked) = thread::spawn(|| {
        assert!(!fpenv::is_set());
        assert_eq!(status_mask("SigBlk"), 0);
        // One the thread was started with blocked is unblocked too.
        // SAFETY: `bus` is initialised by sigemptyset before any other
        // call reads it.
        unsafe {
            let mut bus = mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut bus);
            libc::sigaddset(&mut bus, libc::SIGBUS);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, &bus, ptr::null_mut()),
                0
            );
        }
        let mut r = Report::default();
        setup::thread(
            &Thread {
                denormal: true,
                cpu: None,
                priority: None,
            },
            &mut r,
        );
        // SAFETY: PR_GET_TIMERSLACK takes no further argument.
        let slack = unsafe { libc::prctl(libc::PR_GET_TIMERSLACK) };
        (r, fpenv::is_set(), slack, status_mask("SigBlk"))
    })
    .join()
    .unwrap();
    assert_eq!(step(&r, "denormal"), &Step::Active("flush to zero".into()));
    assert!(mode);
    assert_eq!(slack, 1);
    assert_eq!(
        step(&r, "signals"),
        &Step::Active("all but the fault signals blocked".into())
    );
    // Every standard signal but the two no thread can block and the five
    // a fault raises.
    for sig in 1..=31 {
        let unblocked =
            [libc::SIGKILL, libc::SIGSTOP].contains(&sig) || fault::SIGNALS.contains(&sig);
        let is_blocked = blocked & 1 << (sig - 1) != 0;
        assert_eq!(is_blocked, !unblocked, "signal {sig} in {blocked:#x}");
    }
    assert!(!r.steps.iter().any(|(n, _)| *n == "fifo" || *n == "pin"));
}

/// The type of the file system `dir` lies on.
fn fs_type(dir: &Path) -> u64 {
    let path = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: an all-zero statfs is a valid out-value.
    let mut fs = unsafe { mem::zeroed::<libc::statfs>() };
    // SAFETY: `path` is NUL-terminated and `fs` a valid out-pointer.
    assert_eq!(unsafe { libc::statfs(path.as_ptr(), &mut fs) }, 0);
    u64::try_from(fs.f_type).unwrap()
}

// The domain counts as memory-backed on tmpfs, and on another file system
// only when its type is listed.
#[test]
fn a_domain_on_disk_is_reported() {
    if parent("a_domain_on_disk_is_reported") {
        return;
    }
    let (r, _) = process(0, Path::new("/dev/shm"));
    assert_eq!(step(&r, "domain"), &Step::Active("tmpfs".into()));
    let disk = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (r, _) = process(0, disk);
    assert!(matches!(step(&r, "domain"), Step::Degraded(w) if w.contains("not held in memory")));
    let t = fs_type(disk);
    let (r, _) = process_listing(0, disk, &[t]);
    assert_eq!(
        step(&r, "domain"),
        &Step::Active(format!("file system {t:#x}, listed as held in memory"))
    );
}

unsafe extern "C" {
    /// glibc 2.18 and later.
    fn pthread_getattr_default_np(attr: *mut libc::pthread_attr_t) -> libc::c_int;
}

/// The stack size threads take by default.
fn default_stack() -> usize {
    // SAFETY: `attr` is filled by pthread_getattr_default_np before
    // pthread_attr_getstacksize reads it, and destroyed after.
    unsafe {
        let mut attr = mem::zeroed::<libc::pthread_attr_t>();
        assert_eq!(pthread_getattr_default_np(&mut attr), 0);
        let mut size = 0;
        assert_eq!(libc::pthread_attr_getstacksize(&attr, &mut size), 0);
        libc::pthread_attr_destroy(&mut attr);
        size
    }
}

/// The calling thread's NUMA policy.
fn mempolicy() -> Option<libc::c_int> {
    let mut mode: libc::c_int = -1;
    // SAFETY: get_mempolicy writes the mode to `mode` and, with a null
    // mask and no flags, nothing else.
    let status = unsafe {
        libc::syscall(
            libc::SYS_get_mempolicy,
            &mut mode,
            ptr::null_mut::<libc::c_ulong>(),
            0,
            ptr::null_mut::<libc::c_void>(),
            0,
        )
    };
    (status == 0).then_some(mode)
}

// The process steps that report active took effect: the default thread
// stack, the dumpable flag even where it was cleared, and the local NUMA
// policy.
#[test]
fn the_process_steps_take_effect() {
    if parent("the_process_steps_take_effect") {
        return;
    }
    // SAFETY: prctl with PR_SET_DUMPABLE reads only its integer argument.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) }, 0);
    assert_ne!(default_stack(), 512 * 1024);
    let (r, _) = process(0, Path::new("/dev/shm"));
    assert_eq!(step(&r, "stack"), &Step::Active("512 KiB".into()));
    assert_eq!(default_stack(), 512 * 1024);
    assert_eq!(step(&r, "dumpable"), &Step::Active("dumpable".into()));
    // SAFETY: PR_GET_DUMPABLE takes no further argument.
    assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE) }, 1);
    // MPOL_LOCAL is 4; a seccomp profile may refuse the call.
    match step(&r, "numa") {
        Step::Active(_) => assert_eq!(mempolicy(), Some(4), "{r}"),
        other => assert_ne!(mempolicy(), Some(4), "{other:?}"),
    }
}

// A thread's minor faults count the pages it touches first.
#[test]
fn a_thread_counts_its_faults() {
    thread::spawn(|| {
        let tid = setup::thread_id();
        // SAFETY: getauxval reads the auxiliary vector the kernel gave
        // the process.
        let page = unsafe { libc::getauxval(libc::AT_PAGESZ) } as usize;
        let pages = 2048;
        let len = page * pages;
        // SAFETY: an anonymous private mapping with no address hint; the
        // result is checked before use.
        let map = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        // Transparent huge pages, set to always, would back the mapping
        // with a few huge pages and fault once per huge page: every page
        // of the mapping faults alone only without them. A kernel built
        // without them refuses the advice with EINVAL.
        // SAFETY: `map` is the mapping of `len` bytes made above.
        if unsafe { libc::madvise(map, len, libc::MADV_NOHUGEPAGE) } != 0 {
            let e = std::io::Error::last_os_error();
            assert_eq!(e.raw_os_error(), Some(libc::EINVAL), "{e}");
        }
        let before = setup::counters(tid).unwrap();
        for i in 0..pages {
            // SAFETY: page i lies within the mapping, which is writable.
            unsafe { map.cast::<u8>().add(i * page).write_volatile(1) };
        }
        let after = setup::counters(tid).unwrap();
        // SAFETY: the mapping made above, unmapped once.
        assert_eq!(unsafe { libc::munmap(map, len) }, 0);
        assert!(
            after.minor_faults >= before.minor_faults + pages as u64,
            "{before:?} {after:?}"
        );
    })
    .join()
    .unwrap();
}
