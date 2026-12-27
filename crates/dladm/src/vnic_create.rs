// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `dladm_vnic_create` in the form the running platform has.
//!
//! illumos 18183 replaced its 15 arguments with 6 and kept the symbol
//! name and version, so neither the linker nor `dlsym` can tell the two
//! apart. The CTF data in `libdladm.so.1` records the argument count and
//! the layout of `dladm_vnic_attr_t`.

use std::ffi::{CStr, CString};
use std::io::{Error, ErrorKind, Result};
use std::mem::offset_of;
use std::sync::{Mutex, OnceLock, PoisonError};

use libc::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

use crate::sys::{
    datalink_id_t, dladm_arg_list, dladm_errlist_t, dladm_handle_t,
    dladm_vnic_attr_t,
};

const LIBRARY: &CStr = c"libdladm.so.1";
const SYMBOL: &CStr = c"dladm_vnic_create";
const ATTR: &CStr = c"dladm_vnic_attr_t";

/// `VLAN_ID_UNTAGGED` from `sys/vlan.h`, which the attr form takes for no
/// VLAN. The older form takes 0, which is priority tagging in the attr.
pub const VLAN_ID_UNTAGGED: u16 = u16::MAX;

type FromArgs = unsafe extern "C" fn(
    handle: dladm_handle_t,
    vnic: *const c_char,
    linkid: datalink_id_t,
    mac_addr_type: c_int,
    mac_addr: *mut u8,
    mac_len: c_uint,
    mac_slot: *mut c_int,
    mac_prefix_len: c_uint,
    vid: u16,
    vrid: u32,
    af: c_int,
    vnic_id_out: *mut datalink_id_t,
    proplist: *mut dladm_arg_list,
    errs: *mut dladm_errlist_t,
    flags: u32,
) -> c_int;

type FromAttr = unsafe extern "C" fn(
    handle: dladm_handle_t,
    vnic: *const c_char,
    attr: *mut dladm_vnic_attr_t,
    proplist: *mut dladm_arg_list,
    errs: *mut dladm_errlist_t,
    flags: u32,
) -> c_int;

#[derive(Clone, Copy, Debug)]
pub enum VnicCreate {
    Args(FromArgs),
    Attr(FromAttr),
}

impl VnicCreate {
    /// The platform's function. An error means its form is not known here.
    pub fn find() -> Result<Self> {
        static FOUND: OnceLock<std::result::Result<VnicCreate, String>> =
            OnceLock::new();
        FOUND
            .get_or_init(Self::look_up)
            .clone()
            .map_err(|e| Error::new(ErrorKind::Unsupported, e))
    }

    fn look_up() -> std::result::Result<Self, String> {
        let (addr, path) = locate()?;
        let ctf = Ctf::open(&path)?;
        ctf.check_attr(&ATTR_FIELDS, size_of::<dladm_vnic_attr_t>())?;
        let argc = ctf.argument_count(SYMBOL)?;
        Self::from_argc(addr, argc)
            .ok_or_else(|| format!("dladm_vnic_create has {argc} arguments"))
    }

    fn from_argc(addr: *mut c_void, argc: c_uint) -> Option<Self> {
        match argc {
            // SAFETY: `addr` is the address of `dladm_vnic_create`, and
            // the argument count says it has this form.
            15 => Some(Self::Args(unsafe {
                std::mem::transmute::<*mut c_void, FromArgs>(addr)
            })),
            // SAFETY: as above.
            6 => Some(Self::Attr(unsafe {
                std::mem::transmute::<*mut c_void, FromAttr>(addr)
            })),
            _ => None,
        }
    }

    /// Create the VNIC `attr` describes and set its `va_vnic_id`.
    ///
    /// # Safety
    ///
    /// `handle` must be open, `name` NUL terminated, `props` null or a
    /// list from `dladm_parse_link_props`, and `errs` an initialized list.
    pub unsafe fn call(
        self,
        handle: dladm_handle_t,
        name: &CStr,
        attr: &mut dladm_vnic_attr_t,
        props: *mut dladm_arg_list,
        errs: &mut dladm_errlist_t,
        flags: u32,
    ) -> c_int {
        match self {
            // SAFETY: the caller vouches for the pointers it passed, and
            // the rest point into `attr`, whose address buffer is
            // MAXMACADDRLEN bytes.
            Self::Args(f) => unsafe {
                f(
                    handle,
                    name.as_ptr(),
                    attr.va_link_id,
                    attr.va_mac_addr_type,
                    attr.va_mac_addr.as_mut_ptr(),
                    attr.va_mac_len,
                    &mut attr.va_mac_slot,
                    attr.va_mac_prefix_len,
                    match attr.va_vid {
                        VLAN_ID_UNTAGGED => 0,
                        vid => vid,
                    },
                    attr.va_vrid,
                    attr.va_af,
                    &mut attr.va_vnic_id,
                    props,
                    errs,
                    flags,
                )
            },
            // SAFETY: as above, and `look_up` checked the layout.
            Self::Attr(f) => unsafe {
                f(handle, name.as_ptr(), attr, props, errs, flags)
            },
        }
    }
}

/// Every field this crate reads or sets, with its byte offset here.
const ATTR_FIELDS: [(&CStr, usize); 11] = [
    (c"va_vnic_id", offset_of!(dladm_vnic_attr_t, va_vnic_id)),
    (c"va_link_id", offset_of!(dladm_vnic_attr_t, va_link_id)),
    (
        c"va_mac_addr_type",
        offset_of!(dladm_vnic_attr_t, va_mac_addr_type),
    ),
    (c"va_mac_len", offset_of!(dladm_vnic_attr_t, va_mac_len)),
    (c"va_mac_addr", offset_of!(dladm_vnic_attr_t, va_mac_addr)),
    (c"va_mac_slot", offset_of!(dladm_vnic_attr_t, va_mac_slot)),
    (
        c"va_mac_prefix_len",
        offset_of!(dladm_vnic_attr_t, va_mac_prefix_len),
    ),
    (c"va_vid", offset_of!(dladm_vnic_attr_t, va_vid)),
    (c"va_force", offset_of!(dladm_vnic_attr_t, va_force)),
    (c"va_vrid", offset_of!(dladm_vnic_attr_t, va_vrid)),
    (c"va_af", offset_of!(dladm_vnic_attr_t, va_af)),
];

/// The address of `dladm_vnic_create` and the path of its library.
///
/// The address of a linked symbol would not do: in an executable it can be
/// that of the executable's own PLT entry.
fn locate() -> std::result::Result<(*mut c_void, CString), String> {
    // SAFETY: the name is NUL terminated. The handle is never closed, so
    // the function stays mapped.
    let lib = unsafe { libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_LAZY) };
    if lib.is_null() {
        return Err("cannot open libdladm.so.1".to_string());
    }
    // SAFETY: `lib` is an open handle and the name NUL terminated.
    let addr = unsafe { libc::dlsym(lib, SYMBOL.as_ptr()) };
    if addr.is_null() {
        return Err("libdladm.so.1 has no dladm_vnic_create".to_string());
    }
    // SAFETY: all-zero is a valid `Dl_info`.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a live local, and `dladdr` takes any address.
    let found = unsafe { libc::dladdr(addr, &mut info) };
    if found == 0 || info.dli_fname.is_null() {
        return Err("cannot find the path of libdladm.so.1".to_string());
    }
    // SAFETY: `dli_fname` is the NUL-terminated path of a loaded object.
    let path = unsafe { CStr::from_ptr(info.dli_fname) }.to_owned();
    Ok((addr, path))
}

/// An open CTF container.
struct Ctf(*mut c_void);

impl Ctf {
    fn open(path: &CStr) -> std::result::Result<Self, String> {
        // Two threads must not make libctf's first open of compressed
        // data at once.
        static OPEN: Mutex<()> = Mutex::new(());
        let _guard = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let mut err: c_int = 0;
        // SAFETY: `path` is NUL terminated and `err` a live local.
        let raw = unsafe { ctf_open(path.as_ptr(), &mut err) };
        if raw.is_null() {
            return Err(format!(
                "no CTF data in {} (ctf error {err})",
                path.to_string_lossy()
            ));
        }
        Ok(Self(raw))
    }

    fn argument_count(
        &self,
        name: &CStr,
    ) -> std::result::Result<c_uint, String> {
        let mut wanted = Wanted { name, argc: None };
        // SAFETY: the container is open, and `wanted` outlives the call,
        // which is the only user of the pointer.
        unsafe {
            ctf_function_iter(
                self.0,
                note_argc,
                std::ptr::from_mut(&mut wanted).cast(),
            )
        };
        wanted.argc.ok_or_else(|| {
            format!("no CTF data for {}", name.to_string_lossy())
        })
    }

    /// Check that each of `fields` is where this crate has it and that
    /// the platform's struct fits in `room` bytes.
    fn check_attr(
        &self,
        fields: &[(&CStr, usize)],
        room: usize,
    ) -> std::result::Result<(), String> {
        // SAFETY: the container is open and the name NUL terminated.
        let id = unsafe { ctf_lookup_by_name(self.0, ATTR.as_ptr()) };
        if id == CTF_ERR {
            return Err("no CTF data for dladm_vnic_attr_t".to_string());
        }
        // SAFETY: `id` is a type of this open container.
        let size = unsafe { ctf_type_size(self.0, id) };
        if !usize::try_from(size).is_ok_and(|size| size <= room) {
            return Err(format!("dladm_vnic_attr_t is {size} bytes"));
        }
        for (field, offset) in fields {
            let mut member = ctf_membinfo_t {
                ctm_type: 0,
                ctm_offset: 0,
            };
            // SAFETY: as above, and `member` is a live local.
            let rc = unsafe {
                ctf_member_info(self.0, id, field.as_ptr(), &mut member)
            };
            // The offset is in bits.
            if c_long::from(rc) == CTF_ERR
                || usize::try_from(member.ctm_offset).ok() != Some(offset * 8)
            {
                return Err(format!(
                    "dladm_vnic_attr_t does not have {} at byte {offset}",
                    field.to_string_lossy()
                ));
            }
        }
        Ok(())
    }
}

impl Drop for Ctf {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `ctf_open` and is closed once.
        unsafe { ctf_close(self.0) }
    }
}

struct Wanted<'a> {
    name: &'a CStr,
    argc: Option<c_uint>,
}

/// Keep the argument count of the wanted function and end the iteration.
unsafe extern "C" fn note_argc(
    name: *const c_char,
    _symidx: c_ulong,
    info: *mut ctf_funcinfo_t,
    arg: *mut c_void,
) -> c_int {
    if name.is_null() || info.is_null() {
        return 0;
    }
    // SAFETY: `arg` is the `Wanted` that `argument_count` passed.
    let wanted = unsafe { &mut *arg.cast::<Wanted<'_>>() };
    // SAFETY: libctf passes a NUL-terminated symbol name.
    if unsafe { CStr::from_ptr(name) } != wanted.name {
        return 0;
    }
    // SAFETY: `info` is valid during the callback.
    wanted.argc = Some(unsafe { (*info).ctc_argc });
    1
}

/// From `sys/ctf_api.h`.
#[allow(dead_code)]
#[repr(C)]
struct ctf_funcinfo_t {
    ctc_return: c_long,
    ctc_argc: c_uint,
    ctc_flags: c_uint,
}

#[allow(dead_code)]
#[repr(C)]
struct ctf_membinfo_t {
    ctm_type: c_long,
    ctm_offset: c_ulong,
}

const CTF_ERR: c_long = -1;

#[link(name = "ctf")]
extern "C" {
    fn ctf_open(path: *const c_char, err: *mut c_int) -> *mut c_void;
    fn ctf_close(ctf: *mut c_void);
    fn ctf_function_iter(
        ctf: *mut c_void,
        func: unsafe extern "C" fn(
            *const c_char,
            c_ulong,
            *mut ctf_funcinfo_t,
            *mut c_void,
        ) -> c_int,
        arg: *mut c_void,
    ) -> c_int;
    fn ctf_lookup_by_name(ctf: *mut c_void, name: *const c_char) -> c_long;
    fn ctf_type_size(ctf: *mut c_void, id: c_long) -> isize;
    fn ctf_member_info(
        ctf: *mut c_void,
        id: c_long,
        name: *const c_char,
        info: *mut ctf_membinfo_t,
    ) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_platform_has_a_known_form() {
        VnicCreate::find().unwrap();
    }

    #[test]
    fn only_the_two_known_argument_counts_are_accepted() {
        let (addr, _) = locate().unwrap();
        let of = |argc| VnicCreate::from_argc(addr, argc);
        assert!(matches!(of(15), Some(VnicCreate::Args(_))));
        assert!(matches!(of(6), Some(VnicCreate::Attr(_))));
        for argc in [0, 5, 7, 14, 16] {
            assert!(of(argc).is_none());
        }
    }

    #[test]
    fn another_layout_is_an_error() {
        let ctf = Ctf::open(&locate().unwrap().1).unwrap();
        let room = size_of::<dladm_vnic_attr_t>();
        ctf.check_attr(&ATTR_FIELDS, room).unwrap();
        for i in 0..ATTR_FIELDS.len() {
            let mut moved = ATTR_FIELDS;
            moved[i].1 += 4;
            assert!(ctf.check_attr(&moved, room).is_err());
        }
        assert!(ctf.check_attr(&[(c"va_gone", 0)], room).is_err());
        assert!(ctf.check_attr(&ATTR_FIELDS, 64).is_err());
    }

    #[test]
    fn missing_ctf_data_is_an_error() {
        assert!(Ctf::open(c"/nonexistent").is_err());
        let ctf = Ctf::open(&locate().unwrap().1).unwrap();
        assert!(ctf.argument_count(c"no_such_function").is_err());
    }

    extern "C" fn record(
        _: dladm_handle_t,
        _: *const c_char,
        linkid: datalink_id_t,
        _: c_int,
        _: *mut u8,
        mac_len: c_uint,
        _: *mut c_int,
        _: c_uint,
        vid: u16,
        _: u32,
        _: c_int,
        id_out: *mut datalink_id_t,
        _: *mut dladm_arg_list,
        _: *mut dladm_errlist_t,
        _: u32,
    ) -> c_int {
        assert_eq!((linkid, mac_len), (7, 6));
        // SAFETY: `call` passes a pointer into the test's attr.
        unsafe { *id_out = 100 + u32::from(vid) };
        0
    }

    /// The older form takes 0, not `VLAN_ID_UNTAGGED`, for no VLAN.
    #[test]
    fn the_argument_form_gets_the_attr_fields() {
        for (vid, sent) in [(VLAN_ID_UNTAGGED, 0), (23, 23)] {
            let mut attr = Box::new(dladm_vnic_attr_t::zeroed());
            attr.va_link_id = 7;
            attr.va_mac_len = 6;
            attr.va_vid = vid;
            let mut errs = dladm_errlist_t {
                el_count: 0,
                el_alloc: 0,
                el_errs: std::ptr::null_mut(),
            };
            // SAFETY: `record` uses only the id pointer.
            let rc = unsafe {
                VnicCreate::Args(record).call(
                    std::ptr::null_mut(),
                    c"net0",
                    &mut attr,
                    std::ptr::null_mut(),
                    &mut errs,
                    0,
                )
            };
            assert_eq!((rc, attr.va_vnic_id), (0, 100 + sent));
        }
    }
}
