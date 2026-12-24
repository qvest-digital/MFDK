//! The describe layer: what a C function's `describe` declares through the
//! `mfdk_d_*` calls, its field tables, and the one declaration of the
//! process that [`crate::function::CFn`] reads.
//!
//! ```text
//! mfdk_function --describe--> Describer --finish--> Decl --set--> CURRENT
//!                                                    |
//!                     CFn's types and Component read it, as a Rust
//!                     function's derives and describe would answer
//! ```

use std::collections::BTreeSet;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use mfdk::AsValue;
use mfdk::{
    Describe, Domain, Exec, Expr, Fill, Geometry, Identity, In, Interlace, Mode, Nmos, Out,
    Profile, Rate, Rational, Role, StateClass,
};
use mfdk_describe::codec::Error;
use mfdk_describe::declare::{self, ApplyMode, Command, Effect, Late, Lock, Quantise, Timing};
use mfdk_describe::describe::Ui;
use mfdk_describe::vocab::{Change, Field, IntKind, Type};
use serde_json::{Map, Value, json};

use crate::bindings::*;

/// The declaration the C function in this process made: one, as one
/// runtime runs per process.
static CURRENT: RwLock<Option<Arc<Decl>>> = RwLock::new(None);

/// The current declaration. Panics without one: every caller runs while a
/// runtime or `mfdk_describe_json` holds it.
pub fn current() -> Arc<Decl> {
    let current = CURRENT.read().unwrap_or_else(PoisonError::into_inner);
    current.clone().expect("a C function is declared")
}

pub fn set_current(decl: Option<Arc<Decl>>) {
    *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = decl;
}

/// `s` with a `'static` lifetime, as the Rust declaration types take
/// names: each distinct string is kept once for the process.
pub fn intern(s: &str) -> &'static str {
    static STRINGS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let mut strings = STRINGS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(kept) = strings.get(s) {
        return kept;
    }
    let kept: &'static str = Box::leak(s.to_owned().into_boxed_str());
    strings.insert(kept);
    kept
}

/// The text of a C string the caller passed, kept.
///
/// # Safety
/// `p` is NULL or a NUL-terminated string.
pub unsafe fn text(p: *const c_char, what: &str) -> Result<&'static str, String> {
    if p.is_null() {
        return Err(format!("{what} is NULL"));
    }
    // SAFETY: the caller passes a NUL-terminated string.
    let bytes = unsafe { CStr::from_ptr(p) };
    let s = bytes.to_str().map_err(|_| format!("{what} is not UTF-8"))?;
    Ok(intern(s))
}

/// The optional text of a C string: `None` for NULL.
///
/// # Safety
/// As [`text`].
unsafe fn opt_text(p: *const c_char, what: &str) -> Result<Option<&'static str>, String> {
    // SAFETY: as the caller's.
    (!p.is_null()).then(|| unsafe { text(p, what) }).transpose()
}

/// `n` items at `p`, NULL with `n` 0 for none.
///
/// # Safety
/// `p` points to `n` items, or `n` is 0.
unsafe fn items<'a, T>(p: *const T, n: u32, what: &str) -> Result<&'a [T], String> {
    match (p.is_null(), n) {
        (_, 0) => Ok(&[]),
        (true, _) => Err(format!("{what} is NULL with {n} items")),
        // SAFETY: the caller passes `n` items at `p`.
        (false, n) => Ok(unsafe { std::slice::from_raw_parts(p, n as usize) }),
    }
}

/// A copy of the caller's struct at `p`: the bytes its `struct_size`
/// covers, the members beyond them zero, as the header's growth rule
/// says. The struct starts with `struct_size`.
///
/// # Safety
/// `p` is NULL or points to `struct_size` readable bytes.
pub unsafe fn read<T: Copy>(p: *const T) -> Option<T> {
    if p.is_null() {
        return None;
    }
    // SAFETY: every struct of the header starts with a u32 struct_size.
    let size = unsafe { p.cast::<u32>().read_unaligned() } as usize;
    if size < size_of::<u32>() {
        return None;
    }
    // SAFETY: the header's structs hold integers, bools, pointers and
    // optional function pointers, for each of which zero is a value.
    let mut out: T = unsafe { std::mem::zeroed() };
    let n = size.min(size_of::<T>());
    // SAFETY: the caller's struct has `size` readable bytes, `out` has
    // size_of::<T>(), and n is at most both.
    unsafe { std::ptr::copy_nonoverlapping(p.cast::<u8>(), (&raw mut out).cast::<u8>(), n) };
    Some(out)
}

/// Writes `value` into the caller's struct at `p`, the members its
/// `struct_size` covers, and leaves `struct_size` as the caller set it.
///
/// # Safety
/// `p` points to a struct of the header whose `struct_size` bytes are
/// writable.
pub unsafe fn write<T: Copy>(p: *mut T, value: T) -> bool {
    if p.is_null() {
        return false;
    }
    // SAFETY: every struct of the header starts with a u32 struct_size.
    let size = unsafe { p.cast::<u32>().read_unaligned() } as usize;
    if size < size_of::<u32>() {
        return false;
    }
    let n = size.min(size_of::<T>()) - size_of::<u32>();
    // SAFETY: both hold at least `n` bytes past the struct_size member.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&raw const value).cast::<u8>().add(size_of::<u32>()),
            p.cast::<u8>().add(size_of::<u32>()),
            n,
        );
    }
    true
}

/// A newtype for what C hands over: the function table and its `user`
/// pointer, which the callbacks receive on the threads their tags name.
#[derive(Clone, Copy)]
pub struct Table(pub mfdk_function);

// SAFETY: the table is a set of function pointers and the author's `user`
// pointer; the header's thread tags say where each callback runs, and the
// author's code keeps to them.
unsafe impl Send for Table {}
// SAFETY: as Send.
unsafe impl Sync for Table {}

/// The declaration of a C function, read from its `describe`.
pub struct Decl {
    pub table: Table,
    pub name: &'static str,
    pub compute_version: u32,
    pub describe: Describe,
    pub config: CStruct,
    pub state: CStruct,
    pub state_version: u32,
    pub commands: Vec<CCommand>,
    pub inputs: Vec<&'static str>,
    pub outputs: Vec<&'static str>,
    /// Each input's and output's kind, by port.
    pub input_kinds: Vec<mfdk_kind>,
    pub output_kinds: Vec<mfdk_kind>,
    /// The signal state's bytes.
    pub signal: usize,
    pub domains: Vec<&'static str>,
}

/// A command of the declaration.
pub struct CCommand {
    pub type_id: u32,
    pub decl: Command,
    pub args: CStruct,
}

/// A C struct a field table describes.
#[derive(Debug, Clone)]
pub struct CStruct {
    pub size: usize,
    pub fields: Vec<CField>,
}

#[derive(Debug, Clone)]
pub struct CField {
    pub field: Field,
    pub offset: usize,
    pub ty: CType,
}

#[derive(Debug, Clone)]
pub enum CType {
    Bool,
    Int(IntKind),
    Idx,
    Rational,
    Struct(CStruct),
}

impl CType {
    /// The bytes the member takes: its extent for a nested struct.
    fn size(&self) -> usize {
        match self {
            CType::Bool => 1,
            CType::Int(IntKind::U8 | IntKind::I8) => 1,
            CType::Int(IntKind::U16 | IntKind::I16) => 2,
            CType::Int(IntKind::U32 | IntKind::I32) => 4,
            CType::Int(IntKind::U64 | IntKind::I64) | CType::Idx => 8,
            CType::Rational => 16,
            CType::Struct(s) => s.size,
        }
    }

    /// The value a member takes without a declared default.
    fn zero(&self) -> Value {
        match self {
            CType::Bool => false.into(),
            CType::Int(_) | CType::Idx => 0.into(),
            CType::Rational => json!({"numerator": 0, "denominator": 1}),
            CType::Struct(s) => Value::Object(
                s.fields
                    .iter()
                    .map(|f| {
                        let v = f.field.default.clone().unwrap_or_else(|| f.ty.zero());
                        (f.field.name.clone(), v)
                    })
                    .collect(),
            ),
        }
    }
}

impl CStruct {
    /// The vocabulary type of the struct.
    pub fn ty(&self) -> Type {
        Type::Struct {
            fields: self.fields.iter().map(|f| f.field.clone()).collect(),
        }
    }

    /// The value of the struct at `base`, every field present.
    ///
    /// # Safety
    /// `base` points to `self.size` readable bytes.
    pub unsafe fn read(&self, base: *const u8) -> Value {
        let mut members = Map::new();
        for f in &self.fields {
            // SAFETY: the declaration keeps every member within the
            // struct's size, so p and the bytes after it are readable.
            let p = unsafe { base.add(f.offset) };
            // SAFETY: as above, for each member's size.
            let value = unsafe {
                match &f.ty {
                    CType::Bool => (p.read() != 0).into(),
                    CType::Int(kind) => int_at(*kind, p),
                    CType::Idx => p.cast::<u64>().read_unaligned().into(),
                    CType::Rational => json!({
                        "numerator": p.cast::<i64>().read_unaligned(),
                        "denominator": p.add(8).cast::<i64>().read_unaligned(),
                    }),
                    CType::Struct(s) => s.read(p),
                }
            };
            members.insert(f.field.name.clone(), value);
        }
        Value::Object(members)
    }

    /// Writes `value`, a value of the struct with every field present such
    /// as the codec decodes, into the struct at `base`.
    ///
    /// # Safety
    /// `base` points to `self.size` writable bytes.
    pub unsafe fn write(&self, base: *mut u8, value: &Value) -> Result<(), Error> {
        let members = declare::object(value)?;
        for f in &self.fields {
            let name = f.field.name.as_str();
            // SAFETY: as in read.
            let p = unsafe { base.add(f.offset) };
            // SAFETY: the member lies within the struct.
            unsafe {
                match &f.ty {
                    CType::Bool => p.write(u8::from(declare::field::<bool>(members, name)?)),
                    CType::Int(kind) => write_int(*kind, p, members, name)?,
                    CType::Idx => p
                        .cast::<u64>()
                        .write_unaligned(declare::field::<mfdk::Idx>(members, name)?.0),
                    CType::Rational => {
                        let r = declare::field::<Rational>(members, name)?;
                        p.cast::<i64>().write_unaligned(r.numerator);
                        p.add(8).cast::<i64>().write_unaligned(r.denominator);
                    }
                    CType::Struct(s) => match members.get(name) {
                        Some(v) => s.write(p, v)?,
                        // The codec's error for a missing member.
                        None => return Err(declare::field::<bool>(members, name).unwrap_err()),
                    },
                }
            }
        }
        Ok(())
    }
}

/// # Safety
/// `p` points to the integer's bytes.
unsafe fn int_at(kind: IntKind, p: *const u8) -> Value {
    // SAFETY: as the caller's.
    unsafe {
        match kind {
            IntKind::U8 => p.read().into(),
            IntKind::I8 => p.cast::<i8>().read().into(),
            IntKind::U16 => p.cast::<u16>().read_unaligned().into(),
            IntKind::I16 => p.cast::<i16>().read_unaligned().into(),
            IntKind::U32 => p.cast::<u32>().read_unaligned().into(),
            IntKind::I32 => p.cast::<i32>().read_unaligned().into(),
            IntKind::U64 => p.cast::<u64>().read_unaligned().into(),
            IntKind::I64 => p.cast::<i64>().read_unaligned().into(),
        }
    }
}

/// # Safety
/// `p` points to the integer's bytes, writable.
unsafe fn write_int(
    kind: IntKind,
    p: *mut u8,
    members: &Map<String, Value>,
    name: &str,
) -> Result<(), Error> {
    use declare::field;
    // SAFETY: as the caller's.
    unsafe {
        match kind {
            IntKind::U8 => p.write(field::<u8>(members, name)?),
            IntKind::I8 => p.cast::<i8>().write(field::<i8>(members, name)?),
            IntKind::U16 => p
                .cast::<u16>()
                .write_unaligned(field::<u16>(members, name)?),
            IntKind::I16 => p
                .cast::<i16>()
                .write_unaligned(field::<i16>(members, name)?),
            IntKind::U32 => p
                .cast::<u32>()
                .write_unaligned(field::<u32>(members, name)?),
            IntKind::I32 => p
                .cast::<i32>()
                .write_unaligned(field::<i32>(members, name)?),
            IntKind::U64 => p
                .cast::<u64>()
                .write_unaligned(field::<u64>(members, name)?),
            IntKind::I64 => p
                .cast::<i64>()
                .write_unaligned(field::<i64>(members, name)?),
        }
    }
    Ok(())
}

/// Which declaration a field table belongs to, which decides what a
/// field without a default takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Of {
    /// Required to have a default; the vocabulary refuses one without.
    Parameters,
    /// The type's zero, written as the default.
    State,
    /// Required in a command.
    Args,
}

/// The struct `n` fields at `p` describe, of `size` bytes.
///
/// # Safety
/// `p` points to `n` field tables, each as the header declares.
pub unsafe fn fields(
    p: *const mfdk_field,
    n: u32,
    size: usize,
    of: Of,
    at: &str,
) -> Result<CStruct, String> {
    if p.is_null() && n != 0 {
        return Err(format!("{at} is NULL with {n} fields"));
    }
    let mut out = Vec::new();
    // Each table is struct_size bytes long, which is the array's stride:
    // a caller built against an older header has shorter tables.
    let mut raw = p.cast::<u8>();
    for i in 0..n {
        // SAFETY: the caller passes n tables, each starting with its size.
        let f = unsafe { read(raw.cast::<mfdk_field>()) }
            .ok_or_else(|| format!("{at}/{i}: struct_size"))?;
        // SAFETY: the next table starts struct_size bytes on.
        raw = unsafe { raw.add(f.struct_size as usize) };
        // SAFETY: the field's strings are NUL-terminated or NULL.
        let name = unsafe { text(f.name, &format!("{at}/{i}/name"))? };
        let at = format!("{at}/{name}");
        let ty = match f.type_ {
            MFDK_T_BOOL => CType::Bool,
            MFDK_T_U8 => CType::Int(IntKind::U8),
            MFDK_T_U16 => CType::Int(IntKind::U16),
            MFDK_T_U32 => CType::Int(IntKind::U32),
            MFDK_T_U64 => CType::Int(IntKind::U64),
            MFDK_T_I8 => CType::Int(IntKind::I8),
            MFDK_T_I16 => CType::Int(IntKind::I16),
            MFDK_T_I32 => CType::Int(IntKind::I32),
            MFDK_T_I64 => CType::Int(IntKind::I64),
            MFDK_T_IDX => CType::Idx,
            MFDK_T_RATIONAL => CType::Rational,
            // SAFETY: the nested table is as the caller's.
            MFDK_T_STRUCT => CType::Struct(unsafe { nested(f.fields, f.nfields, of, &at)? }),
            other => return Err(format!("{at}: no type {other}")),
        };
        if f.offset.checked_add(ty.size()).is_none_or(|end| end > size) {
            return Err(format!(
                "{at}: offset {} past the struct's {size} bytes",
                f.offset
            ));
        }
        let mut vt = match &ty {
            CType::Bool => Type::Bool,
            CType::Int(kind) if f.has_range => Type::int_in(*kind, f.range_min..=f.range_max),
            CType::Int(kind) => Type::int(*kind),
            CType::Idx => Type::Idx,
            CType::Rational => Type::Rational,
            CType::Struct(s) => Type::Named {
                // SAFETY: as the field's other strings.
                name: unsafe { text(f.type_name, &format!("{at}/type_name"))? }.to_owned(),
                ty: Box::new(s.ty()),
            },
        };
        if f.has_range && !matches!(ty, CType::Int(_)) {
            return Err(format!("{at}: a range on a type other than an integer"));
        }
        let mut field = Field::new(name, Type::Bool);
        // SAFETY: as the field's other strings.
        field.default = match unsafe { opt_text(f.default_json, &format!("{at}/default_json"))? } {
            Some(json) => {
                Some(default_of(&ty, json).map_err(|e| format!("{at}/default_json: {e}"))?)
            }
            None if of == Of::State => Some(ty.zero()),
            None => None,
        };
        field.change = match f.change {
            0 => None,
            MFDK_CHANGE_ROLL => Some(Change::Roll),
            MFDK_CHANGE_KEY => Some(Change::Key),
            MFDK_CHANGE_BREAKING => Some(Change::Breaking),
            other => return Err(format!("{at}: no change class {other}")),
        };
        // SAFETY: as the field's other strings.
        field.doc = unsafe { opt_text(f.doc, &format!("{at}/doc"))? }.map(str::to_owned);
        field.view_skip = f.view_skip;
        field.provisional = f.provisional;
        // SAFETY: `rates` holds `nrates` rationals.
        let rates = unsafe { items(f.rates, f.nrates, &format!("{at}/rates"))? };
        if !rates.is_empty() {
            field.rates = Some(
                rates
                    .iter()
                    .map(|r| Rational::new(r.numerator, r.denominator).to_value())
                    .collect(),
            );
        }
        std::mem::swap(&mut field.ty, &mut vt);
        out.push(CField {
            field,
            offset: f.offset,
            ty,
        });
    }
    Ok(CStruct { size, fields: out })
}

/// A nested struct's table: its size is the extent of its members.
///
/// # Safety
/// As [`fields`].
unsafe fn nested(p: *const mfdk_field, n: u32, of: Of, at: &str) -> Result<CStruct, String> {
    // SAFETY: as the caller's; usize::MAX bounds nothing, and the extent
    // computed below is what the outer struct checks.
    let mut s = unsafe { fields(p, n, usize::MAX, of, at)? };
    s.size = s
        .fields
        .iter()
        .map(|f| f.offset + f.ty.size())
        .max()
        .unwrap_or(0);
    Ok(s)
}

/// A default written as JSON, a rational also as `"n/d"`.
fn default_of(ty: &CType, json: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(match (ty, &value) {
        (CType::Rational, Value::String(s)) => declare::default_value::<Rational, _>(s.as_str()),
        _ => value,
    })
}

/// The builder behind `mfdk_describer`: what the `mfdk_d_*` calls of one
/// `describe` declared, and the first refusal among them.
#[derive(Default)]
pub struct Describer {
    pub name: Option<(&'static str, u32)>,
    pub describe: Describe,
    pub config: Option<CStruct>,
    pub state: Option<(u32, CStruct)>,
    pub commands: Vec<CCommand>,
    pub inputs: Vec<&'static str>,
    pub outputs: Vec<&'static str>,
    /// Each input's and output's kind, by port.
    pub input_kinds: Vec<mfdk_kind>,
    pub output_kinds: Vec<mfdk_kind>,
    /// The signal state's bytes.
    pub signal: usize,
    /// Whether a joiner is handed the signal state.
    pub unbounded: bool,
    /// The state's bound, if declared.
    pub state_max: Option<u64>,
    pub domains: Vec<&'static str>,
    /// The domains last declared MFDK_EXEC_SOFT_RT_PULL.
    pub pull: Vec<&'static str>,
    /// The first port declared MFDK_FILL_CONSTANT.
    pub constant: Option<String>,
    pub error: Option<String>,
}

impl Describer {
    /// Runs one `mfdk_d_*` call: its refusal is kept for the reason the
    /// declaration fails with.
    pub fn call(&mut self, f: impl FnOnce(&mut Self) -> Result<(), String>) -> mfdk_status {
        match f(self) {
            Ok(()) => MFDK_OK as mfdk_status,
            Err(e) => {
                self.error.get_or_insert(e);
                MFDK_ERR_ARG
            }
        }
    }
}

/// The declaration of the function whose table is `table`: its
/// `describe` called once.
pub fn declare(table: mfdk_function) -> Result<Decl, String> {
    let describe = table.describe.ok_or("the function has no describe")?;
    if table.process.or(table.process_pull).is_none()
        || table.reduce.is_none()
        || table.derive.is_none()
    {
        return Err("the function needs describe, reduce, derive and process".into());
    }
    let mut d = Describer::default();
    // SAFETY: the C function's describe takes its user pointer and the
    // describer, which outlives the call.
    let status = unsafe { describe(table.user, (&raw mut d).cast::<mfdk_describer>()) };
    if let Some(e) = d.error {
        return Err(e);
    }
    if status != MFDK_OK as mfdk_status {
        return Err(format!("describe returned {status}"));
    }
    if table.process_pull.is_some() && d.domains.iter().any(|n| !d.pull.contains(n)) {
        return Err("process_pull runs a soft-rt pull domain only".into());
    }
    if let (Some(port), None) = (&d.constant, table.constant) {
        return Err(format!(
            "{port} fills with MFDK_FILL_CONSTANT, and the function has no constant to give \
             its content"
        ));
    }
    let (name, compute_version) = d.name.ok_or("describe calls mfdk_d_function")?;
    let (state_version, state) = d.state.ok_or("describe calls mfdk_d_state")?;
    let bound = d
        .state_max
        .unwrap_or(mfdk_describe::codec::DEFAULT_MAX_STATE_BYTES);
    if d.signal as u64 > bound {
        return Err(format!(
            "a signal state of {} bytes is larger than the state's bound of {bound}",
            d.signal
        ));
    }
    if d.unbounded {
        d.describe.signal_state_max_bytes(d.signal as u64);
    }
    Ok(Decl {
        table: Table(table),
        name,
        compute_version,
        describe: d.describe,
        config: d.config.unwrap_or(CStruct {
            size: 0,
            fields: Vec::new(),
        }),
        state,
        state_version,
        commands: d.commands,
        inputs: d.inputs,
        outputs: d.outputs,
        input_kinds: d.input_kinds,
        output_kinds: d.output_kinds,
        signal: d.signal,
        domains: d.domains,
    })
}

// ---- the mfdk_d_* calls --------------------------------------------------

/// The describer behind `d`.
///
/// # Safety
/// `d` is the describer the library passed to `describe`.
unsafe fn describer<'a>(d: *mut mfdk_describer) -> Option<&'a mut Describer> {
    // SAFETY: as the caller's.
    unsafe { d.cast::<Describer>().as_mut() }
}

macro_rules! describe_call {
    ($d:expr, |$b:ident| $body:expr) => {{
        // SAFETY: `d` is the describer passed to describe.
        match unsafe { describer($d) } {
            Some(b) => crate::guard(move || b.call(|$b| $body)),
            None => MFDK_ERR_ARG,
        }
    }};
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_function(
    d: *mut mfdk_describer,
    name: *const c_char,
    compute_version: u32,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: a NUL-terminated string or NULL.
        let name = unsafe { text(name, "the function name")? };
        b.name = Some((name, compute_version));
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_nmos(d: *mut mfdk_describer, interfaces: u32) -> mfdk_status {
    describe_call!(d, |b| {
        if interfaces & !(MFDK_NMOS_IS04 | MFDK_NMOS_IS05 | MFDK_NMOS_IS12) != 0 {
            return Err(format!("no NMOS interfaces {interfaces:#x}"));
        }
        b.describe.nmos(Nmos {
            is04: interfaces & MFDK_NMOS_IS04 != 0,
            is05: interfaces & MFDK_NMOS_IS05 != 0,
            is12: interfaces & MFDK_NMOS_IS12 != 0,
        });
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_nmos_worker(
    d: *mut mfdk_describer,
    role: *const c_char,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's string.
        let role = unsafe { text(role, "the worker's role")? };
        b.describe.nmos_worker(role);
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_profile(
    d: *mut mfdk_describer,
    profile: *const mfdk_profile_desc,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's struct.
        let p = unsafe { read(profile) }.ok_or("the profile is NULL")?;
        let (s, l, w) = (
            p.modes & MFDK_MODE_SINGLETON != 0,
            p.modes & MFDK_MODE_LOCKSTEP != 0,
            p.modes & MFDK_MODE_TWO_PLUS_WITNESS != 0,
        );
        let mut profile = match (s, l, w) {
            (_, false, false) => Profile::singleton(),
            (false, true, false) => Profile::lockstep(),
            (false, true, true) => Profile::lockstep().witness(),
            (true, true, false) => Profile::per_booking(Mode::Lockstep),
            (true, true, true) => Profile::per_booking(Mode::Lockstep).witness(),
            (true, false, true) => Profile::per_booking(Mode::TwoPlusWitness),
            (false, false, true) => return Err("2 + W alone is no profile".into()),
        };
        if p.modes & !(MFDK_MODE_SINGLETON | MFDK_MODE_LOCKSTEP | MFDK_MODE_TWO_PLUS_WITNESS) != 0 {
            return Err(format!("no modes {:#x}", p.modes));
        }
        profile = match p.default_mode {
            0 => profile,
            MFDK_MODE_SINGLETON => profile.default(Mode::Singleton),
            MFDK_MODE_LOCKSTEP => profile.default(Mode::Lockstep),
            MFDK_MODE_TWO_PLUS_WITNESS => profile.default(Mode::TwoPlusWitness),
            other => return Err(format!("no default mode {other:#x}")),
        };
        if p.persistent {
            profile = profile.persistent();
        }
        b.describe.profile(profile);
        let replicas = (p.replicas_default, p.replicas_min, p.replicas_max);
        if replicas != (0, 0, 0) {
            b.describe.replicas(replicas.0, replicas.1..=replicas.2);
        }
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_domain(
    d: *mut mfdk_describer,
    domain: *const mfdk_domain_desc,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's struct, with its strings.
        let (x, name, param) = unsafe {
            let x = read(domain).ok_or("the domain is NULL")?;
            (
                x,
                text(x.name, "the domain name")?,
                opt_text(x.rate_param, "rate_param")?,
            )
        };
        let decl = b.describe.domain(Domain::new(name));
        match param {
            Some(p) => {
                decl.rate(Rate::Param(p));
            }
            None if x.rate.denominator != 0 => {
                decl.rate(Rate::lit(x.rate.numerator, x.rate.denominator));
            }
            None => {}
        }
        if x.block != 0 {
            decl.block(x.block);
        }
        match x.exec {
            MFDK_EXEC_DEFAULT => None,
            MFDK_EXEC_HARD_RT => Some(Exec::HardRt),
            MFDK_EXEC_SOFT_RT_PULL => Some(Exec::SoftRtPull),
            MFDK_EXEC_CONTROL => Some(Exec::Control),
            other => return Err(format!("no execution class {other}")),
        }
        .map(|e| decl.execution(e));
        b.pull.retain(|&n| n != name);
        if x.exec == MFDK_EXEC_SOFT_RT_PULL {
            b.pull.push(name);
        }
        if x.depth != 0 {
            decl.depth(u8::try_from(x.depth).map_err(|_| "depth is 1 or 2")?);
        }
        if x.compute_us != 0 {
            decl.compute_us(x.compute_us);
        }
        if x.params_pool_max_bytes != 0 {
            return Err("params_pool_max_bytes is reserved and has to be 0".into());
        }
        if !b.domains.contains(&name) {
            b.domains.push(name);
        }
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_domain_ahead_ms(
    d: *mut mfdk_describer,
    domain: *const c_char,
    max_ms: u32,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's string.
        let name = unsafe { text(domain, "the domain name")? };
        if !b.domains.contains(&name) {
            return Err(format!(
                "no domain {name}: declare it with mfdk_d_domain first"
            ));
        }
        b.describe.domain(Domain::new(name)).ahead_ms(max_ms);
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_ui(
    d: *mut mfdk_describer,
    dir: *const c_char,
    csp: *const c_char,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's strings.
        let (dir, csp) = unsafe { (text(dir, "the UI directory")?, opt_text(csp, "the csp")?) };
        b.describe.ui(Ui::dir(dir), csp);
        Ok(())
    })
}

fn fill(f: mfdk_fill) -> Result<Option<Fill>, String> {
    Ok(match f {
        MFDK_FILL_DEFAULT => None,
        MFDK_FILL_NONE => Some(Fill::None),
        MFDK_FILL_REPEAT => Some(Fill::Repeat),
        MFDK_FILL_BLACK => Some(Fill::Black),
        MFDK_FILL_EMPTY => Some(Fill::Empty),
        MFDK_FILL_SILENCE => Some(Fill::Silence),
        MFDK_FILL_CONSTANT => Some(Fill::Constant),
        other => return Err(format!("no fill {other}")),
    })
}

/// The header's code of `f`.
pub fn fill_code(f: Fill) -> mfdk_fill {
    match f {
        Fill::None => MFDK_FILL_NONE,
        Fill::Repeat => MFDK_FILL_REPEAT,
        Fill::Black => MFDK_FILL_BLACK,
        Fill::Empty => MFDK_FILL_EMPTY,
        Fill::Silence => MFDK_FILL_SILENCE,
        Fill::Constant => MFDK_FILL_CONSTANT,
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_input(
    d: *mut mfdk_describer,
    input: *const mfdk_input_desc,
    out: *mut mfdk_port,
) -> mfdk_status {
    describe_call!(d, |b| {
        if out.is_null() {
            return Err("the port out is NULL".into());
        }
        // SAFETY: NULL or the caller's struct, with its strings and list.
        let (x, name, formats) = unsafe {
            let x = read(input).ok_or("the input is NULL")?;
            let name = text(x.name, "the input name")?;
            let formats = items(x.formats, x.nformats, "formats")?
                .iter()
                .map(|f| text(*f, "a format"))
                .collect::<Result<Vec<_>, _>>()?;
            (x, name, formats)
        };
        let decl = match x.kind {
            MFDK_KIND_VIDEO => b.describe.input(In::<mfdk::Video>::new(name)),
            MFDK_KIND_DATA => b.describe.input(In::<mfdk::Data>::new(name)),
            MFDK_KIND_AUDIO => b.describe.input(In::<mfdk::Audio>::new(name)),
            MFDK_KIND_EVENT => b.describe.input(In::<mfdk::Event>::new(name)),
            other => return Err(format!("input {name}: no kind {other}")),
        };
        if x.ncap_formats != 0 || x.max_width != 0 || x.max_height != 0 || x.channels != 0 {
            let subset = if x.ncap_formats == 0 {
                formats.clone()
            } else {
                // SAFETY: the caller supplies ncap_formats pointers to strings.
                unsafe {
                    items(x.cap_formats, x.ncap_formats, "cap_formats")?
                        .iter()
                        .map(|f| text(*f, "a cap format"))
                        .collect::<Result<Vec<_>, _>>()?
                }
            };
            let mut caps = match x.kind {
                MFDK_KIND_VIDEO => mfdk::Caps::video(subset),
                MFDK_KIND_AUDIO => mfdk::Caps::audio(subset),
                _ => return Err("caps require audio or video".into()),
            };
            if x.max_width != 0 || x.max_height != 0 {
                caps = caps.frame(x.max_width, x.max_height);
            }
            if x.channels != 0 {
                caps = caps.channels(x.channels);
            }
            decl.caps(caps);
        }
        if !formats.is_empty() {
            decl.formats(formats);
        }
        if let Some(f) = fill(x.fill)? {
            decl.fill(f);
        }
        if x.fill == MFDK_FILL_CONSTANT {
            b.constant.get_or_insert(format!("input {name}"));
        }
        // SAFETY: the caller supplies nullable strings for the declaration.
        let (group, role) = unsafe { (opt_text(x.group, "group")?, opt_text(x.role, "role")?) };
        if let Some(group) = group {
            decl.group(group);
        }
        if let Some(role) = role {
            decl.role(role);
        }
        if x.nmos {
            decl.nmos_receiver();
        }
        // SAFETY: out is not NULL and the caller's.
        unsafe { out.write(b.inputs.len() as mfdk_port) };
        b.inputs.push(name);
        b.input_kinds.push(x.kind);
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_output(
    d: *mut mfdk_describer,
    output: *const mfdk_output_desc,
    out: *mut mfdk_port,
) -> mfdk_status {
    describe_call!(d, |b| {
        if out.is_null() {
            return Err("the port out is NULL".into());
        }
        // SAFETY: NULL or the caller's struct, with its strings and list.
        let (x, name, domain, format, anc, geometry) = unsafe {
            let x = read(output).ok_or("the output is NULL")?;
            let name = text(x.name, "the output name")?;
            let anc: Vec<(u8, u8)> = items(x.anc, x.nanc, "anc")?
                .iter()
                .map(|a| (a.did, a.sdid))
                .collect();
            let expr = |lit: u32, param: *const c_char, what| -> Result<Option<Expr>, String> {
                Ok(match opt_text(param, what)? {
                    Some(p) => Some(Expr::Param(p)),
                    None => (lit != 0).then_some(Expr::Lit(lit)),
                })
            };
            let follow = opt_text(x.follow, "follow")?;
            let w = expr(x.width, x.width_param, "width_param")?;
            let h = expr(x.height, x.height_param, "height_param")?;
            let channels = match x.kind {
                MFDK_KIND_AUDIO => expr(x.channels, x.channels_param, "channels_param")?,
                _ => None,
            };
            let geometry = match (follow, w, h, channels) {
                (Some(src), None, None, None) => Some(Geometry::follow(In::new(src))),
                (None, Some(w), Some(h), None) => Some(Geometry::video(w, h)),
                (None, None, None, Some(c)) => Some(Geometry::audio(c)),
                (None, None, None, None) => None,
                _ => {
                    return Err(format!(
                        "output {name}: a geometry is width and height, follow, or channels"
                    ));
                }
            };
            let interlace = match x.interlace {
                MFDK_PROGRESSIVE => None,
                MFDK_TFF => Some(Interlace::Tff),
                MFDK_BFF => Some(Interlace::Bff),
                other => return Err(format!("output {name}: no interlace {other}")),
            };
            let geometry = geometry.map(|g| interlace.map_or(g.clone(), |i| g.interlace(i)));
            (
                x,
                name,
                opt_text(x.domain, "domain")?,
                opt_text(x.format, "format")?,
                anc,
                geometry,
            )
        };
        let decl = match x.kind {
            MFDK_KIND_VIDEO => b.describe.output(Out::<mfdk::Video>::new(name)),
            MFDK_KIND_DATA => b.describe.output(Out::<mfdk::Data>::new(name)),
            MFDK_KIND_AUDIO => b.describe.output(Out::<mfdk::Audio>::new(name)),
            MFDK_KIND_EVENT => b.describe.output(Out::<mfdk::Event>::new(name)),
            other => return Err(format!("output {name}: no kind {other}")),
        };
        if let Some(domain) = domain {
            decl.domain(Domain::new(domain));
        }
        if let Some(format) = format {
            decl.format(format);
        }
        match x.identity {
            0 => {}
            MFDK_L2 => {
                decl.identity(Identity::L2);
            }
            MFDK_L3 => {
                decl.identity(Identity::L3);
            }
            other => return Err(format!("output {name}: no identity {other}")),
        }
        if x.max_bytes != 0 {
            decl.max_bytes(x.max_bytes);
        }
        if !anc.is_empty() {
            decl.anc(&anc);
        }
        if let Some(f) = fill(x.fill)? {
            decl.fill(f);
        }
        if x.fill == MFDK_FILL_CONSTANT {
            b.constant.get_or_insert(format!("output {name}"));
        }
        if let Some(g) = geometry {
            decl.geometry(g);
        }
        if x.kind == MFDK_KIND_EVENT && (x.capacity != 0 || x.max_event_bytes != 0) {
            decl.capacity(x.capacity, x.max_event_bytes);
        }
        // SAFETY: the caller supplies nullable strings for the declaration.
        let (group, role) = unsafe { (opt_text(x.group, "group")?, opt_text(x.role, "role")?) };
        if let Some(group) = group {
            decl.group(group);
        }
        if let Some(role) = role {
            decl.role(role);
        }
        if x.nmos {
            decl.nmos_sender();
        }
        // SAFETY: out is not NULL and the caller's.
        unsafe { out.write(b.outputs.len() as mfdk_port) };
        b.outputs.push(name);
        b.output_kinds.push(x.kind);
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_parameters(
    d: *mut mfdk_describer,
    p: *const mfdk_field,
    n: u32,
    size: usize,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: n field tables at p.
        b.config = Some(unsafe { fields(p, n, size, Of::Parameters, "/parameters")? });
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_state(
    d: *mut mfdk_describer,
    version: u32,
    p: *const mfdk_field,
    n: u32,
    size: usize,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: n field tables at p.
        let s = unsafe { fields(p, n, size, Of::State, "/state")? };
        b.state = Some((version, s));
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_state_max_bytes(
    d: *mut mfdk_describer,
    max_bytes: u64,
) -> mfdk_status {
    describe_call!(d, |b| {
        b.describe.state_max_bytes(max_bytes);
        b.state_max = Some(max_bytes);
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_state_class(
    d: *mut mfdk_describer,
    class_: mfdk_state_class,
) -> mfdk_status {
    describe_call!(d, |b| {
        let class = match class_ {
            MFDK_STATE_STATELESS => StateClass::Stateless,
            MFDK_STATE_UNBOUNDED => StateClass::Unbounded,
            other => return Err(format!("no state class {other}")),
        };
        b.describe.state_class(class);
        b.unbounded = class == StateClass::Unbounded;
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_signal_state(d: *mut mfdk_describer, size: usize) -> mfdk_status {
    describe_call!(d, |b| {
        b.signal = size;
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_command(
    d: *mut mfdk_describer,
    command: *const mfdk_command_desc,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's struct, with its strings and lists.
        let (x, name, args, keys, affects, doc) = unsafe {
            let x = read(command).ok_or("the command is NULL")?;
            let name = text(x.name, "the command name")?;
            let at = format!("/commands/{name}/args");
            let args = fields(x.args, x.nargs, x.args_size, Of::Args, &at)?;
            let strings = |p: *const *const c_char, n, what: &str| -> Result<Vec<String>, String> {
                items(p, n, what)?
                    .iter()
                    .map(|s| text(*s, what).map(str::to_owned))
                    .collect()
            };
            let keys = strings(x.keys, x.nkeys, "keys")?;
            let affects = if x.affects.is_null() {
                None
            } else {
                Some(strings(x.affects, x.naffects, "affects")?)
            };
            (x, name, args, keys, affects, opt_text(x.doc, "doc")?)
        };
        if b.commands.iter().any(|c| c.type_id == x.type_id) {
            return Err(format!("command {name}: type_id {} is taken", x.type_id));
        }
        if x.modes & !(MFDK_APPLY_IMMEDIATE | MFDK_APPLY_ABSOLUTE | MFDK_APPLY_RELATIVE) != 0 {
            return Err(format!(
                "command {name}: modes {:#x} has bits other than MFDK_APPLY_IMMEDIATE, \
                 MFDK_APPLY_ABSOLUTE and MFDK_APPLY_RELATIVE",
                x.modes
            ));
        }
        let mut timing = Timing::default();
        if x.modes != 0 {
            timing.modes = [
                (MFDK_APPLY_IMMEDIATE, ApplyMode::Immediate),
                (MFDK_APPLY_ABSOLUTE, ApplyMode::Absolute),
                (MFDK_APPLY_RELATIVE, ApplyMode::Relative),
            ]
            .into_iter()
            .filter(|(bit, _)| x.modes & bit != 0)
            .map(|(_, m)| m)
            .collect();
        }
        if x.max_ahead_ms != 0 {
            timing.max_ahead_ms = x.max_ahead_ms;
        }
        timing.late = match x.late {
            MFDK_LATE_EARLIEST => Late::Earliest,
            MFDK_LATE_REJECT => Late::Reject,
            other => return Err(format!("command {name}: no late {other}")),
        };
        let lock = match x.lock {
            MFDK_LOCK_NONE => Lock::None,
            MFDK_LOCK_SCHEDULED => Lock::Scheduled,
            other => return Err(format!("command {name}: no lock {other}")),
        };
        let role = match x.role {
            MFDK_ROLE_OPERATOR => Role::Operator,
            MFDK_ROLE_VIEWER => Role::Viewer,
            MFDK_ROLE_ADMIN => Role::Admin,
            other => return Err(format!("command {name}: no role {other}")),
        };
        b.commands.push(CCommand {
            type_id: x.type_id,
            decl: Command {
                name: name.to_owned(),
                args: args.fields.iter().map(|f| f.field.clone()).collect(),
                keys,
                affects,
                effect: Effect::Set,
                quantise: Quantise::Tick,
                timing,
                lock,
                role,
                ui: None,
                doc: doc.map(str::to_owned),
            },
            args,
        });
        Ok(())
    })
}

/// The pointer C passes as `user`, for a closure that needs it as data.
pub fn user(decl: &Decl) -> *mut c_void {
    decl.table.0.user
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_device(
    d: *mut mfdk_describer,
    device: *const mfdk_device_desc,
) -> mfdk_status {
    describe_call!(d, |b| {
        // SAFETY: NULL or the caller's struct.
        let Some(dev) = (unsafe { read(device) }) else {
            return Err("no device".into());
        };
        // SAFETY: NUL-terminated strings or NULL.
        let resource = unsafe { text(dev.resource, "the device resource")? };
        let mut device = mfdk::Device::new(resource, dev.count);
        if dev.memory_mib != 0 {
            return Err("memory_mib is reserved and has to be 0".into());
        }
        let backend = match dev.backend {
            MFDK_BACKEND_NONE => None,
            MFDK_BACKEND_ACCELERATOR => Some(mfdk::Backend::Accelerator {
                // SAFETY: NUL-terminated strings or NULL.
                kind: unsafe { text(dev.kind, "the accelerator kind")? }.into(),
                // SAFETY: as above.
                arch: mfdk::Arch::lit(unsafe { text(dev.arch, "the accelerator arch")? }),
            }),
            MFDK_BACKEND_BITSTREAM => Some(mfdk::Backend::Bitstream {
                // SAFETY: a NUL-terminated string or NULL.
                digest: unsafe { text(dev.digest, "the bitstream digest")? }.into(),
            }),
            other => return Err(format!("no backend {other}")),
        };
        if let Some(backend) = backend {
            device = device.backend(backend);
        }
        b.describe.device(device);
        Ok(())
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_d_extension(
    d: *mut mfdk_describer,
    ext: *const mfdk_ext_v1,
) -> mfdk_status {
    // SAFETY: NULL or the caller's struct, which outlives the process.
    let Some(table) = (unsafe { read(ext) }) else {
        return MFDK_ERR_ARG;
    };
    if table.abi_major != MFDK_ABI_MAJOR || table.abi_minor > MFDK_ABI_MINOR {
        return MFDK_ERR_ABI;
    }
    describe_call!(d, |b| {
        // SAFETY: a NUL-terminated string or NULL.
        let name = unsafe { text(table.name, "the extension name")? };
        let mut e = mfdk::Extension::new(name).hooks(crate::ext::hooks(ext, table));
        if table.flags & MFDK_EXT_CONTENT_AFFECTING == 0 {
            e = e.not_content_affecting();
        }
        // SAFETY: a NUL-terminated string or NULL.
        if let Some(version) = unsafe { opt_text(table.version, "the extension version")? } {
            e = e.version(version);
        }
        b.describe.extension(e);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // An input's fill reads back as the code it was declared with.
    #[test]
    fn every_fill_code_round_trips() {
        for code in MFDK_FILL_NONE..=MFDK_FILL_CONSTANT {
            let f = fill(code).unwrap().unwrap();
            assert_eq!(fill_code(f), code, "{f:?}");
        }
        assert_eq!(fill(MFDK_FILL_DEFAULT), Ok(None));
        assert!(fill(MFDK_FILL_CONSTANT + 1).is_err());
    }
}
