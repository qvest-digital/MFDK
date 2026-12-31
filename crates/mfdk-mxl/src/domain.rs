//! A process's handle on its MXL domain: the libmxl instance, stale-flow
//! collection, and the flows it creates or opens.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr, c_char};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::{fmt, fs, ptr};

use mxl_sys::{
    Libmxl, MXL_ERR_FLOW_NOT_FOUND, MXL_ERR_INVALID_ARG, MXL_STATUS_OK,
    mxlContinuousFlowConfigInfo, mxlFlowConfigInfo, mxlFlowReader, mxlFlowWriter, mxlInstance,
    mxlStatus,
};

use crate::ask::Asker;
use crate::flow::{Essence, FlowDef, Format, Mismatch, check_input, differing_fields, grain_size};
use crate::read::Reader;
use crate::write::{GrainWriter, SampleWriter};

/// Why the domain or one of the process's own flows cannot be used. Each
/// names the exit code the process ends with; the library never exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// libmxl made no instance on the domain directory.
    Instance { domain: String },
    /// The flow exists with another definition, held by another process.
    Definition { flow: String, fields: Vec<String> },
    /// The process already holds a writer for the flow, through this
    /// `Domain` or another on the same directory.
    SecondWriter { flow: String },
    /// Another process committed to one of the process's own flows after
    /// the process's first commit on it: a second producer of the flow id.
    /// The runtime finds it at the flow's head; `Domain` never returns it.
    ForeignWriter { flow: String },
    /// The flow's files do not hold what a write reaches: no grain slot, a
    /// slot shorter than a grain, or a ring file of another length than
    /// its samples.
    Layout { flow: String, mismatch: Mismatch },
    /// The staging allocation hook gave no buffer of a grain's size.
    Staging { flow: String },
    /// A libmxl call failed.
    Mxl {
        call: &'static str,
        status: mxlStatus,
    },
}

impl Error {
    /// 78 for a flow this instance cannot run with, 70 for a second writer
    /// of a flow in the process, 73 `foreign_writer` for another process's
    /// commit to it, 1 for anything else.
    ///
    /// ```
    /// use mfdk_mxl::domain::Error;
    /// let e = Error::ForeignWriter { flow: "f".into() };
    /// assert_eq!(e.exit_code(), 73);
    /// assert_eq!(e.to_string(), "foreign_writer: another process committed to flow f");
    /// ```
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::Definition { .. } | Error::Layout { .. } => 78,
            Error::SecondWriter { .. } => 70,
            Error::ForeignWriter { .. } => 73,
            Error::Instance { .. } | Error::Staging { .. } | Error::Mxl { .. } => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Instance { domain } => write!(f, "no MXL instance on {domain}"),
            Error::Definition { flow, fields } => write!(
                f,
                "flow {flow} exists with another definition: {}",
                fields.join(", ")
            ),
            Error::SecondWriter { flow } => write!(f, "a second writer for flow {flow}"),
            Error::ForeignWriter { flow } => {
                write!(
                    f,
                    "foreign_writer: another process committed to flow {flow}"
                )
            }
            Error::Layout { flow, mismatch } => write!(f, "flow {flow}: {mismatch}"),
            Error::Staging { flow } => write!(
                f,
                "flow {flow}: the staging allocation hook gave no buffer of a grain's size"
            ),
            Error::Mxl { call, status } => write!(f, "{call} failed with status {status}"),
        }
    }
}

impl std::error::Error for Error {}

/// Why an input's flow cannot be read: the input is `Absent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Absent {
    /// The domain holds no such flow.
    NotFound,
    /// The flow was created again, and a reader of what it was before still
    /// lives on this [`Domain`].
    Replaced,
    /// The flow cannot serve the input.
    Mismatch(Mismatch),
    /// A libmxl call failed.
    Mxl {
        call: &'static str,
        status: mxlStatus,
    },
}

pub(crate) fn check(call: &'static str, status: mxlStatus) -> Result<(), Error> {
    match status {
        MXL_STATUS_OK => Ok(()),
        status => Err(Error::Mxl { call, status }),
    }
}

/// The flows the process writes, by domain directory and lower-case flow
/// id: one writer per flow in the process, whichever `Domain` opens it.
static WRITING: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());

/// libmxl's layout of a flow at the pinned revision, each file mapped
/// whole: slot `i` of a discrete flow is the file `grains/data.<i>` of the
/// flow's directory, a header of this many bytes and then the payload; an
/// audio flow's file `channels` holds one ring per channel.
const GRAIN_HEADER: u64 = 8192;

/// The bytes of an audio sample, 32-bit float.
const SAMPLE_BYTES: u64 = 4;

/// The libmxl instance on one domain directory. Writers and readers borrow
/// it; dropping it destroys the instance.
pub struct Domain<'l> {
    pub(crate) libmxl: &'l Libmxl,
    pub(crate) instance: mxlInstance,
    path: PathBuf,
    /// The data file and the count of the live readers of each flow.
    readers: Mutex<BTreeMap<String, (u64, usize)>>,
    asker: Mutex<Asker>,
}

// SAFETY: a libmxl instance guards its reader and writer maps with its own
// mutex, so it may be used from any thread; the rest is immutable or behind
// a mutex, and `Send`.
unsafe impl Send for Domain<'_> {}
// SAFETY: as for Send.
unsafe impl Sync for Domain<'_> {}

impl<'l> Domain<'l> {
    /// Creates a libmxl instance on the domain directory `path`.
    pub fn open(libmxl: &'l Libmxl, path: &Path) -> Result<Self, Error> {
        let domain = path.display().to_string();
        let instance_error = || Error::Instance {
            domain: domain.clone(),
        };
        let path = path.canonicalize().map_err(|_| instance_error())?;
        let c = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| instance_error())?;
        // SAFETY: both arguments are NUL-terminated strings that outlive the
        // call, which copies them.
        let instance = unsafe { libmxl.mxlCreateInstance(c.as_ptr(), c"".as_ptr()) };
        if instance.is_null() {
            return Err(Error::Instance { domain });
        }
        Ok(Domain {
            libmxl,
            instance,
            path,
            readers: Mutex::default(),
            asker: Mutex::default(),
        })
    }

    /// Deletes every flow of the domain that no process writes and that
    /// this process's uid may open, such as the member flows a crashed
    /// replica of this pod left. libmxl opens each flow's data file with
    /// `O_NOATIME`, which fails on another uid's file without
    /// `CAP_FOWNER`, and counts a flow it cannot open as held: the flows of
    /// other uids stay for their owners.
    pub fn collect_stale(&self) -> Result<(), Error> {
        // SAFETY: the instance is live for the life of self.
        check("mxlGarbageCollectFlows", unsafe {
            self.libmxl.mxlGarbageCollectFlows(self.instance)
        })
    }

    /// Creates the flow `def` names for writing video or data grains, after
    /// [`Domain::collect_stale`]. A flow that still exists has a live
    /// writer in another process. With the same definition it is taken
    /// over: opened as a second writer, which writes it from its first
    /// commit. With another it is refused as [`Error::Definition`].
    /// Releasing the last writer of a flow deletes it.
    pub fn grain_writer(&self, def: &FlowDef) -> Result<GrainWriter<'_, 'l>, Error> {
        let declared = match def.essence {
            Essence::Audio { .. } => {
                return Err(Error::Mxl {
                    call: "grain_writer",
                    status: MXL_ERR_INVALID_ARG,
                });
            }
            Essence::Data { max_bytes } => Some(max_bytes),
            Essence::Video { .. } => None,
        };
        let json = def.to_json();
        let (raw, config) = self.create(&def.id, &json)?;
        // The flow's definition is `json`, or one that differs from it only
        // in the lateness tags, which a grain's size does not depend on.
        let Some(slot) = grain_size(&config, &json) else {
            self.writer_released(&def.id, raw);
            return Err(Error::Mxl {
                call: "grain_writer",
                status: MXL_ERR_INVALID_ARG,
            });
        };
        self.check_layout(&def.id, raw, &config, Some(slot))?;
        Ok(GrainWriter::new(
            self,
            raw,
            def.id.clone(),
            config,
            declared.map_or(slot, |max| max.min(slot)),
            declared.is_some(),
        ))
    }

    /// As [`Domain::grain_writer`], for audio samples.
    pub fn sample_writer(&self, def: &FlowDef) -> Result<SampleWriter<'_, 'l>, Error> {
        if !matches!(def.essence, Essence::Audio { .. }) {
            return Err(Error::Mxl {
                call: "sample_writer",
                status: MXL_ERR_INVALID_ARG,
            });
        }
        let (raw, config) = self.create(&def.id, &def.to_json())?;
        self.check_layout(&def.id, raw, &config, None)?;
        Ok(SampleWriter::new(self, raw, def.id.clone(), config))
    }

    fn key(&self, id: &str) -> (PathBuf, String) {
        (self.path.clone(), id.to_ascii_lowercase())
    }

    fn create(&self, id: &str, json: &str) -> Result<(mxlFlowWriter, mxlFlowConfigInfo), Error> {
        let mut writing = WRITING.lock().unwrap();
        let key = self.key(id);
        if writing.contains(&key) {
            return Err(Error::SecondWriter { flow: id.into() });
        }
        let c = CString::new(json).expect("JSON holds no NUL");
        let mut raw: mxlFlowWriter = ptr::null_mut();
        let mut config = mxlFlowConfigInfo::default();
        let mut created = false;
        // SAFETY: the instance is live, `c` is NUL-terminated and outlives
        // the call, and the three out-pointers are valid and writable.
        check("mxlCreateFlowWriter", unsafe {
            self.libmxl.mxlCreateFlowWriter(
                self.instance,
                c.as_ptr(),
                ptr::null(),
                &mut raw,
                &mut config,
                &mut created,
            )
        })?;
        if !created {
            let fields = self
                .flow_def(id)
                .map(|theirs| differing_fields(json, &theirs));
            match fields {
                Ok(fields) if fields.is_empty() => {}
                fields => {
                    self.release_writer(raw);
                    return Err(Error::Definition {
                        flow: id.into(),
                        fields: fields?,
                    });
                }
            }
        }
        writing.insert(key);
        Ok((raw, config))
    }

    /// The definition the flow `id` was created from. A flow no directory
    /// listing names is not found at once, and is asked for by name on a
    /// thread of its own, since a mount may hold such a lookup for seconds
    /// and bring the flow only then: a later call finds it.
    pub fn flow_def(&self, id: &str) -> Result<String, Error> {
        if self.data_inode(id) == 0 {
            if !id.is_empty() {
                let mut asker = self.asker.lock().unwrap_or_else(PoisonError::into_inner);
                asker.ask(self.flow_path(id));
            }
            return Err(Error::Mxl {
                call: "mxlGetFlowDef",
                status: MXL_ERR_FLOW_NOT_FOUND,
            });
        }
        self.get_flow_def(id).map_err(|status| Error::Mxl {
            call: "mxlGetFlowDef",
            status,
        })
    }

    fn get_flow_def(&self, id: &str) -> Result<String, mxlStatus> {
        let c = CString::new(id).map_err(|_| MXL_ERR_INVALID_ARG)?;
        let mut size = 0usize;
        // SAFETY: a null buffer with a size of 0 asks for the size only.
        let status = unsafe {
            self.libmxl
                .mxlGetFlowDef(self.instance, c.as_ptr(), ptr::null_mut(), &mut size)
        };
        // INVALID_ARG with a size is the answer to the probe.
        if status != MXL_STATUS_OK && (status != MXL_ERR_INVALID_ARG || size == 0) {
            return Err(status);
        }
        let mut buffer = vec![0u8; size];
        // SAFETY: `buffer` holds `size` writable bytes.
        let status = unsafe {
            self.libmxl.mxlGetFlowDef(
                self.instance,
                c.as_ptr(),
                buffer.as_mut_ptr().cast::<c_char>(),
                &mut size,
            )
        };
        if status != MXL_STATUS_OK {
            return Err(status);
        }
        buffer.truncate(size.saturating_sub(1));
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    }

    pub(crate) fn release_writer(&self, raw: mxlFlowWriter) {
        // SAFETY: `raw` came from mxlCreateFlowWriter on this instance and
        // is released once.
        unsafe { self.libmxl.mxlReleaseFlowWriter(self.instance, raw) };
    }

    pub(crate) fn writer_released(&self, id: &str, raw: mxlFlowWriter) {
        self.release_writer(raw);
        WRITING.lock().unwrap().remove(&self.key(id));
    }

    /// [`Domain::files_hold`] for a writer, released when they do not.
    fn check_layout(
        &self,
        id: &str,
        raw: mxlFlowWriter,
        config: &mxlFlowConfigInfo,
        slot: Option<u32>,
    ) -> Result<(), Error> {
        self.files_hold(id, config, slot).map_err(|mismatch| {
            self.writer_released(id, raw);
            Error::Layout {
                flow: id.into(),
                mismatch,
            }
        })
    }

    /// The inode of flow `id`'s data file, 0 when there is none: a flow
    /// deleted and created again has another. Each name is taken from a
    /// directory listing, never looked up, so an absent flow costs no lookup
    /// a mount may hold until the name appears. A mount that brings a flow
    /// only once it is looked up is asked by [`Asker`].
    pub fn data_inode(&self, id: &str) -> u64 {
        use std::os::unix::fs::DirEntryExt;
        let listed = |dir: &Path, name: &OsStr| {
            std::fs::read_dir(dir)
                .ok()?
                .flatten()
                .find(|entry| entry.file_name() == name)
        };
        let flow = self.flow_path(id);
        let (Some(dir), Some(name)) = (flow.parent(), flow.file_name()) else {
            return 0;
        };
        listed(dir, name)
            .and_then(|_| listed(&flow, OsStr::new("data")))
            .map_or(0, |data| data.ino())
    }

    /// Releases `raw`, a reader of the flow `id`.
    pub(crate) fn reader_released(&self, id: &str, raw: mxlFlowReader) {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: `raw` came from mxlCreateFlowReader on this instance and
        // is released once.
        unsafe { self.libmxl.mxlReleaseFlowReader(self.instance, raw) };
        if let Some((_, live)) = readers.get_mut(id) {
            *live -= 1;
            if *live == 0 {
                readers.remove(id);
            }
        }
    }

    /// Opens a reader on the flow `id` for an input of `format` read at
    /// `rate`, the domain's for a discrete input and the input's own sample
    /// rate for a continuous one, and checks the flow against the input.
    ///
    /// The instance holds one reader per flow id and returns it again for as
    /// long as one lives, also once the flow was created again. So with a
    /// reader of the flow's old data file alive none is opened:
    /// [`Absent::Replaced`], until each of them is dropped.
    pub fn reader(
        &self,
        id: &str,
        format: Format,
        rate: mfdk_time::Rate,
    ) -> Result<Reader<'_, 'l>, Absent> {
        let c = CString::new(id).map_err(|_| Absent::NotFound)?;
        let mut raw: mxlFlowReader = ptr::null_mut();
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let inode = self.data_inode(id);
        if inode == 0 {
            return Err(Absent::NotFound);
        }
        if readers.get(id).is_some_and(|(held, _)| *held != inode) {
            return Err(Absent::Replaced);
        }
        // SAFETY: the instance is live, `c` is NUL-terminated and outlives
        // the call, and `raw` is a valid out-pointer.
        let status = unsafe {
            self.libmxl
                .mxlCreateFlowReader(self.instance, c.as_ptr(), ptr::null(), &mut raw)
        };
        match status {
            MXL_STATUS_OK => {}
            MXL_ERR_FLOW_NOT_FOUND => return Err(Absent::NotFound),
            status => {
                return Err(Absent::Mxl {
                    call: "mxlCreateFlowReader",
                    status,
                });
            }
        }
        readers.entry(id.into()).or_insert((inode, 0)).1 += 1;
        drop(readers);
        let mut reader = Reader::new(self, raw, format, id.into());
        // Created again while it opened, it may be of either data file.
        if self.data_inode(id) != inode {
            return Err(Absent::Replaced);
        }
        let config = reader.config().map_err(|status| Absent::Mxl {
            call: "mxlFlowReaderGetConfigInfo",
            status,
        })?;
        check_input(&config, format, rate).map_err(Absent::Mismatch)?;
        let slot = if format.discrete() {
            // SAFETY: both variants of the union are plain integers, so any
            // bytes are a valid value; a discrete flow's hold the discrete
            // one.
            reader.ring = u64::from(unsafe { config.__bindgen_anon_1.discrete }.grainCount);
            let def = self.get_flow_def(id).map_err(|status| Absent::Mxl {
                call: "mxlGetFlowDef",
                status,
            })?;
            Some(grain_size(&config, &def).ok_or_else(|| {
                Absent::Mismatch(Mismatch {
                    field: "grain_size",
                    expected: "a size".into(),
                    found: "none".into(),
                })
            })?)
        } else {
            reader.ring = u64::from(continuous(&config).bufferLength);
            None
        };
        self.files_hold(id, &config, slot)
            .map_err(Absent::Mismatch)?;
        reader.slot = slot.unwrap_or(0);
        Ok(reader)
    }

    /// The directory libmxl keeps flow `id` in.
    pub fn flow_path(&self, id: &str) -> PathBuf {
        self.path
            .join(format!("{}.mxl-flow", id.to_ascii_lowercase()))
    }

    /// The bytes of the files that hold flow `id`, its ring's among them.
    pub fn flow_bytes(&self, id: &str) -> u64 {
        fn bytes(dir: PathBuf) -> u64 {
            let entries = fs::read_dir(dir).into_iter().flatten().flatten();
            entries
                .map(|e| match e.metadata() {
                    Ok(m) if m.is_dir() => bytes(e.path()),
                    Ok(m) => m.len(),
                    Err(_) => 0,
                })
                .sum()
        }
        bytes(self.flow_path(id))
    }

    /// Whether the files libmxl maps for the flow `id`, which another
    /// process may have made, hold every byte a read or write reaches: a
    /// discrete flow, whose `slot` is its payload bytes, has a grain slot,
    /// libmxl taking an index's slot modulo their count, and each slot's
    /// file holds the header and the payload; an audio flow's file is
    /// every channel's ring of 32-bit samples, at most `u32::MAX` samples
    /// in all. libmxl multiplies the channel count by the ring's length in
    /// 32 bits and takes the sample size as the file's length over that
    /// product.
    fn files_hold(
        &self,
        id: &str,
        config: &mxlFlowConfigInfo,
        slot: Option<u32>,
    ) -> Result<(), Mismatch> {
        let flow = self.flow_path(id);
        let len = |file: PathBuf| fs::metadata(file).map_or(0, |m| m.len());
        let mismatch = |field, expected: String, found: String| Mismatch {
            field,
            expected,
            found,
        };
        let Some(size) = slot else {
            let ring = continuous(config);
            let Some(bytes) = ring
                .channelCount
                .checked_mul(ring.bufferLength)
                .and_then(|samples| u64::from(samples).checked_mul(SAMPLE_BYTES))
            else {
                let found = format!("{} x {}", ring.channelCount, ring.bufferLength);
                return Err(mismatch(
                    "ring_size",
                    format!("at most {} samples", u32::MAX),
                    found,
                ));
            };
            let file = len(flow.join("channels"));
            return if file == bytes {
                Ok(())
            } else {
                Err(mismatch("ring_size", bytes.to_string(), file.to_string()))
            };
        };
        // SAFETY: both variants of the union are plain integers, so any bytes
        // are a valid value; a discrete flow's hold the discrete one.
        let slots = unsafe { config.__bindgen_anon_1.discrete }.grainCount;
        if slots == 0 {
            return Err(Mismatch {
                field: "grain_count",
                expected: "at least 1".into(),
                found: "0".into(),
            });
        }
        for i in 0..slots {
            let file = len(flow.join(format!("grains/data.{i}")));
            if file < GRAIN_HEADER + u64::from(size) {
                let found = file.saturating_sub(GRAIN_HEADER);
                return Err(mismatch("grain_size", size.to_string(), found.to_string()));
            }
        }
        Ok(())
    }
}

/// The ring geometry of an audio flow's `config`.
pub(crate) fn continuous(config: &mxlFlowConfigInfo) -> mxlContinuousFlowConfigInfo {
    // SAFETY: both variants of the union are plain integers, so any bytes
    // are a valid value; an audio flow's hold the continuous one.
    unsafe { config.__bindgen_anon_1.continuous }
}

impl Drop for Domain<'_> {
    fn drop(&mut self) {
        // SAFETY: every writer and reader borrowed self and is gone; the
        // instance is destroyed once.
        unsafe { self.libmxl.mxlDestroyInstance(self.instance) };
    }
}
