//! The process and thread set-up for RT: each step runs, degrades or is
//! off, says why, and never stops the start; the caller decides what a
//! degraded step costs.
//!
//! [`process`] runs on the main thread before any other thread exists.
//! [`lock`] runs there once the lane is built and [`prefault`] wrote its
//! buffers, so the memory lock holds what the build mapped. [`thread`]
//! runs first on each of these threads:
//!
//! | thread | denormal mode | CPU | policy |
//! |---|---|---|---|
//! | hard-rt tick | yes | its own | SCHED_FIFO at its rank's priority |
//! | soft-rt clock | no | non-RT set | SCHED_FIFO at the band's lowest with `rt.mode: capabilities`, else SCHED_OTHER |
//! | pull function, reducer, replay | yes | non-RT set | SCHED_OTHER |
//!
//! The other threads, the contact exchange's among them, run at
//! SCHED_OTHER on the non-RT set without it.

// Set-up runs at start, before any RT thread, and formats its report.
#![allow(clippy::disallowed_macros, clippy::disallowed_methods)]

use std::ffi::CStr;
use std::path::Path;
use std::{env, fmt, fs, io, mem, ptr};

use crate::host::{Class, run_fifo};
use crate::{fault, fpenv};

/// What became of one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The step took effect.
    Active(String),
    /// The step was refused, and the thread or process runs without it.
    Degraded(String),
    /// The step does not apply here.
    Off(String),
}

/// The steps of the process and of its threads, in the order they ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub steps: Vec<(&'static str, Step)>,
}

impl Report {
    fn push(&mut self, name: &'static str, step: Step) {
        self.steps.push((name, step));
    }

    /// The degraded steps: `rt.strict` refuses the start on any.
    pub fn degraded(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.steps.iter().filter_map(|(name, step)| match step {
            Step::Degraded(why) => Some((*name, why.as_str())),
            _ => None,
        })
    }

    /// False when a thread asked for SCHED_FIFO and runs without it: under
    /// `rt.require: fifo` the function is not ready then.
    pub fn fifo_held(&self) -> bool {
        !self
            .steps
            .iter()
            .any(|(name, step)| *name == "fifo" && matches!(step, Step::Degraded(_)))
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, step) in &self.steps {
            let (state, why) = match step {
                Step::Active(why) => ("active", why),
                Step::Degraded(why) => ("degraded", why),
                Step::Off(why) => ("off", why),
            };
            writeln!(f, "{name}: {state}: {why}")?;
        }
        Ok(())
    }
}

/// What the process set-up needs to know.
#[derive(Debug, Clone)]
pub struct Process<'a> {
    /// `rt.mode: capabilities`: raise the binary's permitted
    /// CAP_SYS_NICE and CAP_IPC_LOCK to effective.
    pub capabilities: bool,
    /// The highest SCHED_FIFO priority a thread will ask for.
    pub priority: i32,
    /// The hard-rt domains, each needing a CPU of its own.
    pub hard_rt: usize,
    /// The MXL domain directory.
    pub domain: &'a Path,
    /// Further file system types, as `statfs` gives them in `f_type`,
    /// that hold their files in memory. tmpfs, ramfs and hugetlbfs count
    /// without being listed.
    pub memory_fs: &'a [u64],
}

/// The CPUs of the process: one per hard-rt domain, by rank, when the
/// CPUs are exclusive, and the rest for every other thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cpus {
    pub rt: Vec<usize>,
    pub non_rt: Vec<usize>,
}

const STACK: usize = 512 * 1024;
const CAP_IPC_LOCK: u32 = 14;
const CAP_SYS_NICE: u32 = 23;
const MPOL_LOCAL: libc::c_int = 4;
/// linux/magic.h; the libc crate leaves it out on some arches.
const RAMFS_MAGIC: libc::c_long = 0x8584_58f6;

unsafe extern "C" {
    /// glibc 2.18 and later.
    fn pthread_setattr_default_np(attr: *const libc::pthread_attr_t) -> libc::c_int;
}

/// Runs the process steps on the calling thread, which has to be the only
/// one, and returns their report and the CPUs to pin threads to. The
/// memory lock is [`lock`]'s, once the buffers it is to hold exist.
pub fn process(p: &Process<'_>) -> (Report, Option<Cpus>) {
    let mut r = Report::default();
    r.push("stack", stack());
    r.push("limits", limits(p.capabilities, p.priority));
    // SAFETY: prctl with PR_SET_DUMPABLE reads only its integer argument.
    r.push(
        "dumpable",
        match unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1) } {
            0 => Step::Active("dumpable".into()),
            _ => Step::Degraded(format!("prctl: {}", io::Error::last_os_error())),
        },
    );
    // SAFETY: set_mempolicy with MPOL_LOCAL takes no node mask.
    r.push(
        "numa",
        match unsafe { libc::syscall(libc::SYS_set_mempolicy, MPOL_LOCAL, ptr::null::<u64>(), 0) } {
            0 => Step::Active("local".into()),
            _ => Step::Degraded(format!(
                "{}: memory is placed on first touch",
                io::Error::last_os_error()
            )),
        },
    );
    let (cpus_step, cpus) = match allowed() {
        Ok(allowed) => plan(
            &allowed,
            env::var("MFDK_CPU_REQUEST").ok().as_deref(),
            env::var("MFDK_CPU_LIMIT").ok().as_deref(),
            quota(),
            siblings,
            p.hard_rt,
        ),
        Err(e) => (Step::Degraded(format!("sched_getaffinity: {e}")), None),
    };
    r.push("cpus", cpus_step);
    r.push(
        "isolation",
        match &cpus {
            None => Step::Off("not pinned".into()),
            Some(c) => match pin(&c.non_rt) {
                Ok(()) => Step::Active(format!("non-RT threads on {}", list(&c.non_rt))),
                Err(e) => Step::Degraded(format!("sched_setaffinity: {e}")),
            },
        },
    );
    r.push("swap", swap());
    r.push("domain", memory_backed(p.domain, p.memory_fs));
    (r, cpus)
}

/// Locks every page the process maps, after [`process`] and once the
/// lane is built and prefaulted, so it holds what the build mapped, and
/// adds the step to `r`. A later mapping of a thread's own, its stack, is
/// locked by [`thread`].
pub fn lock(r: &mut Report) {
    r.push("mlock", mlock());
}

/// Writes every page `buf` spans once, keeping its bytes, so its first
/// use on an RT thread takes no page fault: a page of a fresh allocation
/// is mapped only when first written. The buffer need not start on a
/// page: a byte every page from its first, and its last byte, reach every
/// page it spans.
pub fn prefault(buf: &mut [u8]) {
    let last = buf.len().checked_sub(1);
    for i in (0..buf.len()).step_by(fault::page_size()).chain(last) {
        let byte = buf.as_mut_ptr().wrapping_add(i);
        // SAFETY: `byte` lies within `buf`, which is valid for reads and
        // writes; the volatile pair keeps the write in place.
        unsafe { byte.write_volatile(byte.read_volatile()) };
    }
}

/// Prefaults `buf` and locks the pages it spans: a buffer allocated
/// after [`lock`], which holds only what was mapped before it. False
/// where the lock is refused, as under the memlock limit.
pub fn prefault_and_lock(buf: &mut [u8]) -> bool {
    prefault(buf);
    // SAFETY: mlock reads no memory; the range is `buf`'s, which the
    // kernel rounds out to the pages it spans.
    buf.is_empty() || unsafe { libc::mlock(buf.as_ptr().cast(), buf.len()) } == 0
}

/// What a thread asks of [`thread`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thread {
    /// It runs `reduce`, `derive` or `process`.
    pub denormal: bool,
    /// The CPU it alone runs on.
    pub cpu: Option<usize>,
    /// Its SCHED_FIFO priority.
    pub priority: Option<i32>,
}

/// Runs the thread steps on the calling thread and adds them to `r`.
/// The thread's stack is locked once it is pinned, which maps all of it
/// on its CPU's node, so a deep call on RT takes no page fault.
pub fn thread(t: &Thread, r: &mut Report) {
    if t.denormal {
        r.push(
            "denormal",
            if fpenv::set() {
                Step::Active("flush to zero".into())
            } else {
                Step::Degraded("reads back unset".into())
            },
        );
    }
    // SAFETY: prctl with PR_SET_TIMERSLACK reads only its integer argument.
    r.push(
        "slack",
        match unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong) } {
            0 => Step::Active("1 ns".into()),
            _ => Step::Degraded(format!("prctl: {}", io::Error::last_os_error())),
        },
    );
    if let Some(cpu) = t.cpu {
        r.push(
            "pin",
            match pin(&[cpu]) {
                Ok(()) => Step::Active(format!("cpu {cpu}")),
                Err(e) => Step::Degraded(format!("cpu {cpu}: {e}")),
            },
        );
    }
    r.push("stack lock", stack_lock());
    if let Some(priority) = t.priority {
        r.push(
            "fifo",
            match run_fifo(priority) {
                Class::Fifo(p) => Step::Active(format!("SCHED_FIFO {p}")),
                Class::Other { errno } => Step::Degraded(refused(priority, errno)),
            },
        );
    }
    // The asynchronous signals only: the kernel forces a hardware fault
    // the thread blocks to its default action, past the fault record's
    // handler.
    // SAFETY: `set` is a valid sigset_t that sigfillset initialises before
    // sigdelset and pthread_sigmask read it, and no old set is asked for.
    let blocked = unsafe {
        let mut set = mem::zeroed::<libc::sigset_t>();
        libc::sigfillset(&mut set);
        for sig in fault::SIGNALS {
            libc::sigdelset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &set, ptr::null_mut())
    };
    r.push(
        "signals",
        match blocked {
            0 => Step::Active("all but the fault signals blocked".into()),
            errno => Step::Degraded(format!(
                "pthread_sigmask: {}",
                io::Error::from_raw_os_error(errno)
            )),
        },
    );
}

/// A thread's faults and context switches since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub minor_faults: u64,
    pub major_faults: u64,
    pub voluntary_switches: u64,
    pub involuntary_switches: u64,
}

/// The kernel's id of the calling thread, for [`counters`].
pub fn thread_id() -> libc::pid_t {
    // SAFETY: gettid has no arguments and cannot fail.
    unsafe { libc::gettid() }
}

/// The counters of thread `tid` of this process.
pub fn counters(tid: libc::pid_t) -> io::Result<Counters> {
    let task = format!("/proc/self/task/{tid}");
    let stat = fs::read_to_string(format!("{task}/stat"))?;
    let status = fs::read_to_string(format!("{task}/status"))?;
    parse_counters(&stat, &status)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unexpected stat or status"))
}

fn parse_counters(stat: &str, status: &str) -> Option<Counters> {
    // The command name, in parentheses, may hold spaces: fields count from
    // after its closing one. minflt is field 10, majflt 12.
    let after = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    let field = |n: usize| fields.get(n.checked_sub(3)?)?.parse().ok();
    Some(Counters {
        minor_faults: field(10)?,
        major_faults: field(12)?,
        voluntary_switches: status_field(status, "voluntary_ctxt_switches")?,
        involuntary_switches: status_field(status, "nonvoluntary_ctxt_switches")?,
    })
}

fn status_field(status: &str, key: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn stack() -> Step {
    // SAFETY: `attr` is initialised by pthread_attr_init before the other
    // calls read it and destroyed after; pthread_setattr_default_np copies
    // it.
    let status = unsafe {
        let mut attr = mem::zeroed::<libc::pthread_attr_t>();
        let mut status = libc::pthread_attr_init(&mut attr);
        if status == 0 {
            status = libc::pthread_attr_setstacksize(&mut attr, STACK);
        }
        if status == 0 {
            status = pthread_setattr_default_np(&attr);
        }
        libc::pthread_attr_destroy(&mut attr);
        status
    };
    match status {
        0 => Step::Active(format!("{} KiB", STACK / 1024)),
        errno => Step::Degraded(format!("{}", io::Error::from_raw_os_error(errno))),
    }
}

/// Effective capability `cap` of the calling thread.
fn has_cap(cap: u32) -> bool {
    let status = fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    caps(&status, "CapEff").is_some_and(|set| set & 1 << cap != 0)
}

fn caps(status: &str, key: &str) -> Option<u64> {
    let hex = status
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    u64::from_str_radix(hex.trim(), 16).ok()
}

fn rlimit(resource: libc::__rlimit_resource_t) -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid out-pointer for the call.
    match unsafe { libc::getrlimit(resource, &mut limit) } {
        0 => limit.rlim_cur,
        _ => 0,
    }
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

const CAP_V3: u32 = 0x2008_0522;

/// Adds the permitted ones of CAP_SYS_NICE and CAP_IPC_LOCK to the
/// effective set of the calling thread.
fn raise() -> io::Result<()> {
    let mut header = CapHeader {
        version: CAP_V3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    // SAFETY: capget writes two CapData, version 3's layout, to `data`.
    if unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let wanted = 1 << CAP_SYS_NICE | 1 << CAP_IPC_LOCK;
    data[0].effective |= data[0].permitted & wanted;
    // SAFETY: capset reads the header and two CapData from valid memory.
    if unsafe { libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn limits(capabilities: bool, priority: i32) -> Step {
    let raised = if capabilities { raise().err() } else { None };
    let rtprio = rlimit(libc::RLIMIT_RTPRIO);
    let memlock = rlimit(libc::RLIMIT_MEMLOCK);
    let nice = rlimit(libc::RLIMIT_NICE);
    let fifo = has_cap(CAP_SYS_NICE) || rtprio >= libc::rlim_t::try_from(priority).unwrap_or(0);
    let lock = has_cap(CAP_IPC_LOCK) || memlock == libc::RLIM_INFINITY;
    // RLIMIT_NICE n admits nice values down to 20 - n.
    let fallback = if has_cap(CAP_SYS_NICE) || nice >= 40 {
        "the fallback nice -20 permitted".to_string()
    } else {
        format!("the fallback nice -20 refused by RLIMIT_NICE {nice}")
    };
    let mut missing = Vec::new();
    if !fifo {
        missing.push(format!(
            "no CAP_SYS_NICE and RLIMIT_RTPRIO {rtprio} below {priority}"
        ));
    }
    if !lock {
        missing.push(format!(
            "no CAP_IPC_LOCK and RLIMIT_MEMLOCK {memlock} bytes"
        ));
    }
    if let Some(e) = raised {
        missing.push(format!("capset: {e}"));
    }
    if missing.is_empty() {
        Step::Active(format!(
            "SCHED_FIFO {priority} and the memory lock permitted; {fallback}"
        ))
    } else {
        Step::Degraded(format!("{}; {fallback}", missing.join("; ")))
    }
}

/// Why the kernel refused SCHED_FIFO at `priority`, and the fallback.
fn refused(priority: i32, errno: i32) -> String {
    let rtprio = rlimit(libc::RLIMIT_RTPRIO);
    let cause = if errno != libc::EPERM {
        format!("{}", io::Error::from_raw_os_error(errno))
    } else if !has_cap(CAP_SYS_NICE) && rtprio < libc::rlim_t::try_from(priority).unwrap_or(0) {
        format!("no CAP_SYS_NICE and RLIMIT_RTPRIO {rtprio}")
    } else {
        let v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
        let runtime = [
            cgroup_file("cpu.rt_runtime_us"),
            Some("/sys/fs/cgroup/cpu/cpu.rt_runtime_us".into()),
        ]
        .into_iter()
        .flatten()
        .find_map(|p| fs::read_to_string(p).ok())
        .map_or("absent".into(), |s| s.trim().to_string());
        format!(
            "refused with the permission held: kernel {}, cgroup v{}, cpu.rt_runtime_us {runtime}",
            kernel(),
            if v2 { 2 } else { 1 }
        )
    };
    // SAFETY: setpriority reads only integers; Linux keeps nice per
    // thread, and the id names the calling one.
    let nice = unsafe {
        libc::setpriority(
            libc::PRIO_PROCESS,
            libc::id_t::try_from(thread_id()).unwrap_or(0),
            -20,
        )
    };
    let fallback = if nice == 0 {
        "SCHED_OTHER nice -20"
    } else {
        "SCHED_OTHER, nice -20 refused"
    };
    format!("SCHED_FIFO {priority}: {cause}; {fallback}")
}

fn kernel() -> String {
    // SAFETY: `u` is a valid out-pointer; uname NUL-terminates its fields.
    unsafe {
        let mut u = mem::zeroed::<libc::utsname>();
        if libc::uname(&mut u) != 0 {
            return "unknown".into();
        }
        CStr::from_ptr(u.release.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// A file of this process's cgroup v2 directory.
fn cgroup_file(name: &str) -> Option<String> {
    let own = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = own.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(format!(
        "/sys/fs/cgroup{}/{name}",
        path.trim_end_matches('/')
    ))
}

/// The cgroup's CPU quota in millicores; `None` when unlimited.
fn quota() -> Option<u64> {
    let max = fs::read_to_string(cgroup_file("cpu.max")?).ok()?;
    parse_quota(&max)
}

fn parse_quota(max: &str) -> Option<u64> {
    let mut fields = max.split_whitespace();
    let quota: u64 = fields.next()?.parse().ok()?;
    let period: u64 = fields.next()?.parse().ok()?;
    quota.checked_mul(1000)?.checked_div(period)
}

/// The CPUs the calling thread may run on.
fn allowed() -> io::Result<Vec<usize>> {
    // SAFETY: `set` is a valid cpu_set_t of the size passed.
    let mut set = unsafe { mem::zeroed::<libc::cpu_set_t>() };
    // SAFETY: as above; pid 0 names the calling thread.
    if unsafe { libc::sched_getaffinity(0, mem::size_of::<libc::cpu_set_t>(), &mut set) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let max = 8 * mem::size_of::<libc::cpu_set_t>();
    // SAFETY: every index is below the set's size in bits.
    Ok((0..max)
        .filter(|&c| unsafe { libc::CPU_ISSET(c, &set) })
        .collect())
}

/// Pins the calling thread to `cpus`.
fn pin(cpus: &[usize]) -> io::Result<()> {
    let max = 8 * mem::size_of::<libc::cpu_set_t>();
    if cpus.iter().any(|&c| c >= max) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: an all-zero cpu_set_t is the empty set.
    let mut set = unsafe { mem::zeroed::<libc::cpu_set_t>() };
    for &c in cpus {
        // SAFETY: `c` is below the set's size in bits, checked above.
        unsafe { libc::CPU_SET(c, &mut set) };
    }
    // SAFETY: `set` is a valid cpu_set_t of the size passed; pid 0 names
    // the calling thread.
    match unsafe { libc::sched_setaffinity(0, mem::size_of::<libc::cpu_set_t>(), &set) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The SMT siblings of `cpu`, itself included.
fn siblings(cpu: usize) -> Vec<usize> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| parse_list(&s))
        .unwrap_or_else(|| vec![cpu])
}

/// A kernel CPU list such as `0-3,8,10-11`.
fn parse_list(s: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.parse().ok()?, b.parse().ok()?);
        cpus.extend(a..=b);
    }
    Some(cpus)
}

fn list(cpus: &[usize]) -> String {
    let names: Vec<String> = cpus.iter().map(usize::to_string).collect();
    names.join(",")
}

/// The NUMA node of `cpu`, if the kernel names one.
fn node(cpu: usize) -> Option<String> {
    fs::read_dir(format!("/sys/devices/system/cpu/cpu{cpu}"))
        .ok()?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .find(|n| {
            n.strip_prefix("node")
                .is_some_and(|d| d.parse::<u32>().is_ok())
        })
}

/// The CPU plan: exclusive CPUs are the static CPU manager's signature, a
/// whole-number request equal to the limit and to the allowed set, with
/// no other quota.
/// Each hard-rt domain, by rank, takes the highest CPU whose SMT siblings
/// are all allowed and free, else the highest free one; its siblings stay
/// idle. Every other thread runs on what is left.
fn plan(
    allowed: &[usize],
    request: Option<&str>,
    limit: Option<&str>,
    quota: Option<u64>,
    siblings: impl Fn(usize) -> Vec<usize>,
    hard_rt: usize,
) -> (Step, Option<Cpus>) {
    if hard_rt == 0 {
        return (Step::Off("no hard-rt domain".into()), None);
    }
    let n = u64::try_from(allowed.len()).unwrap_or(u64::MAX);
    let millis = |m: Option<&str>| m.and_then(|m| m.parse::<u64>().ok());
    let whole = millis(request).filter(|m| m % 1000 == 0).map(|m| m / 1000);
    let why = match whole {
        None => Some(format!(
            "request {} is no whole number of CPUs",
            request.unwrap_or("unset")
        )),
        Some(_) if millis(limit) != millis(request) => Some(format!(
            "limit {} is not the request",
            limit.unwrap_or("unset")
        )),
        Some(cpus) if cpus != n => Some(format!("request {cpus} CPUs, {n} allowed")),
        Some(_) => quota
            .filter(|&q| Some(q) != n.checked_mul(1000))
            .map(|q| format!("quota {q}m below {n} CPUs")),
    };
    if let Some(why) = why {
        return (Step::Off(format!("auto, not pinned: {why}")), None);
    }
    let mut free: Vec<usize> = allowed.to_vec();
    let mut rt = Vec::with_capacity(hard_rt);
    let mut idle = Vec::new();
    let mut shared = false;
    for _ in 0..hard_rt {
        let whole_core = free
            .iter()
            .rev()
            .copied()
            .find(|&c| siblings(c).iter().all(|s| free.contains(s)));
        let Some(cpu) = whole_core.or_else(|| free.last().copied()) else {
            return (
                Step::Degraded(format!("{hard_rt} hard-rt domains, {n} CPUs")),
                None,
            );
        };
        shared |= whole_core.is_none();
        rt.push(cpu);
        for s in siblings(cpu) {
            if let Some(i) = free.iter().position(|&f| f == s) {
                free.remove(i);
                if s != cpu {
                    idle.push(s);
                }
            }
        }
    }
    let mut notes = Vec::new();
    if shared {
        notes.push("an RT CPU shares its core".to_string());
    }
    let non_rt = if !free.is_empty() {
        free
    } else if !idle.is_empty() {
        notes.push("the RT siblings run the non-RT threads".into());
        idle
    } else {
        notes.push("no CPU left for the non-RT threads".into());
        allowed.to_vec()
    };
    let placed: Vec<String> = rt
        .iter()
        .map(|&c| match node(c) {
            Some(node) => format!("{c} ({node})"),
            None => c.to_string(),
        })
        .collect();
    let what = format!("RT CPUs {}", placed.join(", "));
    let step = if notes.is_empty() {
        Step::Active(what)
    } else {
        Step::Degraded(format!("{what}; {}", notes.join("; ")))
    };
    (step, Some(Cpus { rt, non_rt }))
}

fn swap() -> Step {
    let max = cgroup_file("memory.swap.max").and_then(|p| fs::read_to_string(p).ok());
    swap_state(max.as_deref(), fs::read_to_string("/proc/swaps"))
}

/// The swap step from the cgroup's `memory.swap.max` and `/proc/swaps`.
fn swap_state(max: Option<&str>, swaps: io::Result<String>) -> Step {
    if max.is_some_and(|m| m.trim() == "0") {
        return Step::Active("off for this cgroup".into());
    }
    match swaps {
        Ok(swaps) => match swaps
            .lines()
            .skip(1)
            .filter(|l| !l.trim().is_empty())
            .count()
        {
            0 => Step::Active("off".into()),
            n => Step::Degraded(format!("{n} swap areas on")),
        },
        Err(e) => Step::Degraded(format!("/proc/swaps: {e}")),
    }
}

/// Whether `dir` lies on a file system held in memory: tmpfs, ramfs,
/// hugetlbfs, or one of the types `listed`.
fn memory_backed(dir: &Path, listed: &[u64]) -> Step {
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return Step::Degraded("the path holds a NUL".into());
    };
    // SAFETY: `path` is NUL-terminated and `fs` a valid out-pointer.
    let mut fs = unsafe { mem::zeroed::<libc::statfs>() };
    // SAFETY: as above.
    if unsafe { libc::statfs(path.as_ptr(), &mut fs) } != 0 {
        return Step::Degraded(format!("{}: {}", dir.display(), io::Error::last_os_error()));
    }
    fs_type(fs.f_type, listed)
}

/// The domain step for a file system of type `f_type`.
fn fs_type(f_type: libc::c_long, listed: &[u64]) -> Step {
    match f_type {
        libc::TMPFS_MAGIC => Step::Active("tmpfs".into()),
        RAMFS_MAGIC => Step::Active("ramfs".into()),
        libc::HUGETLBFS_MAGIC => Step::Active("hugetlbfs".into()),
        t if u64::try_from(t).is_ok_and(|t| listed.contains(&t)) => {
            Step::Active(format!("file system {t:#x}, listed as held in memory"))
        }
        t => Step::Degraded(format!("file system {t:#x} is not held in memory")),
    }
}

/// Locks the calling thread's stack, a mapping made after [`lock`].
fn stack_lock() -> Step {
    let mut addr = ptr::null_mut::<libc::c_void>();
    let mut size = 0usize;
    // SAFETY: `attr` is initialised by pthread_getattr_np before
    // pthread_attr_getstack reads it, and destroyed once; `addr` and `size`
    // are valid out-pointers.
    let status = unsafe {
        let mut attr = mem::zeroed::<libc::pthread_attr_t>();
        let mut status = libc::pthread_getattr_np(libc::pthread_self(), &mut attr);
        if status == 0 {
            status = libc::pthread_attr_getstack(&attr, &mut addr, &mut size);
            libc::pthread_attr_destroy(&mut attr);
        }
        status
    };
    if status != 0 {
        return Step::Degraded(format!(
            "pthread_getattr_np: {}",
            io::Error::from_raw_os_error(status)
        ));
    }
    // SAFETY: mlock takes the range of the thread's own stack mapping,
    // which outlives the call.
    match unsafe { libc::mlock(addr, size) } {
        0 => Step::Active(format!("{} KiB", size / 1024)),
        _ => Step::Degraded(format!(
            "{}: RLIMIT_MEMLOCK {} bytes",
            io::Error::last_os_error(),
            rlimit(libc::RLIMIT_MEMLOCK)
        )),
    }
}

fn mlock() -> Step {
    // SAFETY: mlockall takes only flags.
    if unsafe { libc::mlockall(libc::MCL_CURRENT) } != 0 {
        let e = io::Error::last_os_error();
        let limit = rlimit(libc::RLIMIT_MEMLOCK);
        return Step::Degraded(format!("{e}: RLIMIT_MEMLOCK {limit} bytes"));
    }
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    match status_field(&status, "VmLck") {
        Some(kib) => Step::Active(format!("{kib} KiB locked")),
        None => Step::Active("locked".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smt(c: usize) -> Vec<usize> {
        // CPUs c and c + 4 share a core, of 8.
        vec![c % 4, c % 4 + 4]
    }

    fn cpus(step: &(Step, Option<Cpus>)) -> Option<(Vec<usize>, Vec<usize>)> {
        step.1.as_ref().map(|c| (c.rt.clone(), c.non_rt.clone()))
    }

    // Exclusive only with a whole request equal to the limit and to the
    // allowed set, and no other quota; otherwise nothing is pinned, and the
    // report says why. A request without a limit that happens to match
    // the allowed set is a shared pool, not exclusive CPUs.
    #[test]
    fn cpus_are_pinned_only_when_exclusive() {
        let all: Vec<usize> = (0..8).collect();
        let solo = |c: usize| vec![c];
        for (request, limit, quota, pinned) in [
            (Some("8000"), Some("8000"), None, true),
            (Some("8000"), Some("8000"), Some(8000), true),
            (Some("8000"), Some("8000"), Some(4000), false),
            (Some("8000"), None, None, false),
            (Some("8000"), Some("16000"), None, false),
            (Some("7500"), Some("7500"), None, false),
            (Some("4000"), Some("4000"), None, false),
            (None, None, None, false),
        ] {
            let p = plan(&all, request, limit, quota, solo, 1);
            assert_eq!(
                p.1.is_some(),
                pinned,
                "{request:?} {limit:?} {quota:?}: {:?}",
                p.0
            );
            if !pinned {
                assert!(matches!(&p.0, Step::Off(why) if why.starts_with("auto, not pinned")));
            }
        }
        assert_eq!(
            plan(&all, Some("8000"), Some("8000"), None, solo, 0).0,
            Step::Off("no hard-rt domain".into())
        );
    }

    // Each domain takes the highest whole core; its sibling stays idle and
    // out of the non-RT set.
    #[test]
    fn a_hard_rt_domain_takes_a_whole_core() {
        let all: Vec<usize> = (0..8).collect();
        let p = plan(&all, Some("8000"), Some("8000"), None, smt, 2);
        assert!(matches!(p.0, Step::Active(_)), "{:?}", p.0);
        assert_eq!(cpus(&p), Some((vec![7, 6], vec![0, 1, 4, 5])));
    }

    // A core with a sibling outside the allowed set is skipped; without any
    // whole core the RT CPU shares one, reported degraded.
    #[test]
    fn a_core_with_a_foreign_sibling_is_skipped() {
        let p = plan(&[0, 1, 4, 7], Some("4000"), Some("4000"), None, smt, 1);
        assert_eq!(cpus(&p), Some((vec![4], vec![1, 7])));
        let p = plan(&[0, 1, 2, 3], Some("4000"), Some("4000"), None, smt, 1);
        assert_eq!(cpus(&p), Some((vec![3], vec![0, 1, 2])));
        assert!(matches!(&p.0, Step::Degraded(w) if w.contains("shares its core")));
    }

    // With every free CPU taken by RT, the siblings run the non-RT threads;
    // with one CPU, everything shares it.
    #[test]
    fn the_non_rt_set_falls_back_to_the_siblings() {
        let p = plan(&[3, 7], Some("2000"), Some("2000"), None, smt, 1);
        assert_eq!(cpus(&p), Some((vec![7], vec![3])));
        assert!(matches!(&p.0, Step::Degraded(w) if w.contains("siblings run")));
        let p = plan(&[5], Some("1000"), Some("1000"), None, |c| vec![c], 1);
        assert_eq!(cpus(&p), Some((vec![5], vec![5])));
        assert!(matches!(&p.0, Step::Degraded(w) if w.contains("no CPU left")));
        let p = plan(&[5], Some("1000"), Some("1000"), None, |c| vec![c], 2);
        assert!(p.1.is_none() && matches!(p.0, Step::Degraded(_)));
    }

    #[test]
    fn kernel_lists_and_quotas_parse() {
        assert_eq!(
            parse_list("0-3,8,10-11\n"),
            Some(vec![0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(parse_list("x"), None);
        assert_eq!(parse_quota("max 100000\n"), None);
        assert_eq!(parse_quota("400000 100000\n"), Some(4000));
        assert_eq!(parse_quota("150000 100000"), Some(1500));
    }

    // Swap off for the cgroup, or no swap area, is active; a swap area
    // on, or an unreadable list, degrades the step.
    #[test]
    fn swap_is_read_from_the_cgroup_then_the_node() {
        let areas = "Filename\tType\tSize\tUsed\tPriority\n/swap file 8388604 0 -2\n";
        let none = || Ok("Filename\tType\tSize\tUsed\tPriority\n".to_string());
        assert_eq!(
            swap_state(Some("0\n"), Ok(areas.into())),
            Step::Active("off for this cgroup".into())
        );
        assert_eq!(
            swap_state(Some("max\n"), none()),
            Step::Active("off".into())
        );
        assert_eq!(
            swap_state(Some("max\n"), Ok(areas.into())),
            Step::Degraded("1 swap areas on".into())
        );
        assert_eq!(
            swap_state(None, Ok(format!("{areas}/dev/sdb partition 1 0 -3\n"))),
            Step::Degraded("2 swap areas on".into())
        );
        assert!(matches!(
            swap_state(None, Err(io::Error::from(io::ErrorKind::NotFound))),
            Step::Degraded(w) if w.starts_with("/proc/swaps")
        ));
    }

    // The built-in memory file systems count unlisted; another type counts
    // only when listed.
    #[test]
    fn a_listed_file_system_type_counts_as_memory() {
        let other: libc::c_long = 0x1234_5678;
        assert_eq!(
            fs_type(libc::TMPFS_MAGIC, &[]),
            Step::Active("tmpfs".into())
        );
        assert_eq!(fs_type(RAMFS_MAGIC, &[]), Step::Active("ramfs".into()));
        assert_eq!(
            fs_type(libc::HUGETLBFS_MAGIC, &[]),
            Step::Active("hugetlbfs".into())
        );
        assert_eq!(
            fs_type(other, &[0x1234_5678]),
            Step::Active("file system 0x12345678, listed as held in memory".into())
        );
        for listed in [&[][..], &[0x1234_5679]] {
            assert_eq!(
                fs_type(other, listed),
                Step::Degraded("file system 0x12345678 is not held in memory".into())
            );
        }
    }

    #[test]
    fn counters_parse_past_a_command_with_spaces() {
        let stat = "42 (a b) c) S 1 42 42 0 -1 4194560 17 0 3 0 5 6 0 0 20 0 1 0 9";
        let status = "Name:\tx\nvoluntary_ctxt_switches:\t11\nnonvoluntary_ctxt_switches:\t2\n";
        assert_eq!(
            parse_counters(stat, status),
            Some(Counters {
                minor_faults: 17,
                major_faults: 3,
                voluntary_switches: 11,
                involuntary_switches: 2,
            })
        );
        assert_eq!(parse_counters("42 (x) S", status), None);
    }

    // The strict check sees each degraded step; FIFO counts as held until
    // a thread's FIFO step degrades.
    #[test]
    fn the_report_names_degraded_steps_and_fifo() {
        let mut r = Report::default();
        r.push("stack", Step::Active("512 KiB".into()));
        r.push("cpus", Step::Off("auto".into()));
        assert_eq!(r.degraded().count(), 0);
        assert!(r.fifo_held());
        r.push("fifo", Step::Degraded("EPERM".into()));
        assert_eq!(r.degraded().collect::<Vec<_>>(), [("fifo", "EPERM")]);
        assert!(!r.fifo_held());
        assert_eq!(r.to_string().lines().last(), Some("fifo: degraded: EPERM"));
    }
}
