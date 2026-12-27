// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What `dladm create-vnic -t`, `rename-link -z`, `set-linkprop -t` and
//! `delete-vnic -t` do, without a fork of `dladm` for each one.
//!
//! Every link made here is active only: it has no persistent
//! configuration and does not come back after a reboot.

use std::ffi::{CStr, CString};
use std::io::{Error, ErrorKind, Result};

use libc::{c_char, c_int, c_uint};

use crate::vnic_create::{VnicCreate, VLAN_ID_UNTAGGED};
use crate::{status, sys, Handle, ETHERADDRL};

/// `MAXLINKNAMELEN` from `sys/param.h`, with the NUL.
const MAXLINKNAMELEN: usize = 32;
/// `VNIC_MAC_ADDR_TYPE_FIXED` and `_AUTO` from `sys/vnic.h`.
const VNIC_MAC_ADDR_TYPE_FIXED: c_int = 0;
const VNIC_MAC_ADDR_TYPE_AUTO: c_int = 3;
/// The prefix `dladm create-vnic` gives an automatic address.
const AUTO_MAC_PREFIX: [u8; 3] = [0x02, 0x08, 0x20];

/// A link's id and its `DATALINK_CLASS_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    pub link_id: u32,
    pub class: i32,
}

/// One VNIC to create.
#[derive(Clone, Copy, Debug)]
pub struct VnicSpec<'a> {
    pub name: &'a str,
    /// The link id of the link the VNIC sits on.
    pub over: u32,
    /// `None` asks the kernel for an address, as `dladm` does without
    /// `-m`.
    pub mac: Option<[u8; ETHERADDRL]>,
    /// 0 for no VLAN.
    pub vlan: u16,
    /// Link properties in `dladm -p` form: `name=value[,name=value]`.
    pub props: &'a str,
}

/// libdladm truncates a longer name instead of refusing it, so two
/// names could reach the same link.
fn link_name(name: &str) -> Result<CString> {
    if name.is_empty() || name.len() >= MAXLINKNAMELEN {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("bad datalink name {name:?}"),
        ));
    }
    cstring(name)
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| {
        Error::new(ErrorKind::InvalidInput, format!("{s:?} contains a NUL"))
    })
}

fn vnic_attr(spec: &VnicSpec<'_>) -> Box<sys::dladm_vnic_attr_t> {
    let mut attr = Box::new(sys::dladm_vnic_attr_t::zeroed());
    attr.va_link_id = spec.over;
    attr.va_mac_len = ETHERADDRL as c_uint;
    match spec.mac {
        Some(mac) => {
            attr.va_mac_addr_type = VNIC_MAC_ADDR_TYPE_FIXED;
            attr.va_mac_addr[..ETHERADDRL].copy_from_slice(&mac);
        }
        None => {
            attr.va_mac_addr_type = VNIC_MAC_ADDR_TYPE_AUTO;
            attr.va_mac_addr[..AUTO_MAC_PREFIX.len()]
                .copy_from_slice(&AUTO_MAC_PREFIX);
            attr.va_mac_prefix_len = AUTO_MAC_PREFIX.len() as c_uint;
        }
    }
    // dladm passes -1: neither address type uses a factory slot.
    attr.va_mac_slot = -1;
    attr.va_vid = match spec.vlan {
        0 => VLAN_ID_UNTAGGED,
        vid => vid,
    };
    attr.va_af = libc::AF_UNSPEC;
    attr
}

struct PropList(*mut sys::dladm_arg_list);

impl PropList {
    fn parse(props: &str) -> Result<Self> {
        if props.is_empty() {
            return Ok(Self(std::ptr::null_mut()));
        }
        let mut text: Vec<c_char> = cstring(props)?
            .into_bytes_with_nul()
            .into_iter()
            .map(|b| b as c_char)
            .collect();
        let mut list = std::ptr::null_mut();
        // SAFETY: `text` is a writable, NUL-terminated buffer and `list`
        // a valid out-pointer. The parser copies the text it keeps.
        let rc = unsafe {
            sys::dladm_parse_link_props(text.as_mut_ptr(), &mut list, 0)
        };
        status(rc, "dladm_parse_link_props")?;
        Ok(Self(list))
    }
}

impl Drop for PropList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the list came from dladm_parse_link_props and is
            // freed once.
            unsafe { sys::dladm_free_props(self.0) }
        }
    }
}

struct ErrList(sys::dladm_errlist_t);

impl ErrList {
    fn new() -> Self {
        let mut list = sys::dladm_errlist_t {
            el_count: 0,
            el_alloc: 0,
            el_errs: std::ptr::null_mut(),
        };
        // SAFETY: `list` is a valid, writable errlist.
        unsafe { sys::dladm_errlist_init(&mut list) };
        Self(list)
    }

    fn text(&self) -> String {
        if self.0.el_errs.is_null() {
            return String::new();
        }
        (0..self.0.el_count as usize)
            .filter_map(|i| {
                // SAFETY: libdladm keeps `el_count` entries in
                // `el_errs`, each null or a string it allocated.
                let p = unsafe { *self.0.el_errs.add(i) };
                (!p.is_null()).then(|| {
                    // SAFETY: `p` is a NUL-terminated string.
                    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
                })
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl Drop for ErrList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized by dladm_errlist_init and
        // only libdladm wrote to it.
        unsafe { sys::dladm_errlist_reset(&mut self.0) }
    }
}

impl Handle {
    /// Look up a link by name, in `zone` or in the caller's zone.
    /// `Ok(None)` means there is no such link.
    pub fn link(
        &self,
        zone: Option<&str>,
        name: &str,
    ) -> Result<Option<LinkInfo>> {
        let name_c = link_name(name)?;
        let zone_c = zone.map(cstring).transpose()?;
        let mut link_id = 0;
        let mut class: c_int = 0;
        // SAFETY: the handle is open, the strings are NUL terminated,
        // a null zone name means the caller's zone, and the non-null
        // out-pointers point at live locals.
        let rc = unsafe {
            sys::dladm_zname2info(
                self.raw,
                zone_c.as_ref().map_or(std::ptr::null(), |z| z.as_ptr()),
                name_c.as_ptr(),
                &mut link_id,
                std::ptr::null_mut(),
                &mut class,
                std::ptr::null_mut(),
            )
        };
        if rc == sys::DLADM_STATUS_NOTFOUND {
            return Ok(None);
        }
        status(rc, "dladm_zname2info")
            .map_err(|e| Error::new(e.kind(), format!("{name}: {e}")))?;
        Ok(Some(LinkInfo { link_id, class }))
    }

    /// Create an active VNIC and return its link id. libdladm removes
    /// the VNIC again when one of `props` fails.
    pub fn create_vnic(&self, spec: &VnicSpec<'_>) -> Result<u32> {
        let name_c = link_name(spec.name)?;
        let props = PropList::parse(spec.props)?;
        let mut errs = ErrList::new();
        let mut attr = vnic_attr(spec);
        // SAFETY: the handle is open, the name NUL terminated, `props`
        // null or a parsed list, and `errs` an initialized list.
        let rc = unsafe {
            VnicCreate::find()?.call(
                self.raw,
                &name_c,
                &mut attr,
                props.0,
                &mut errs.0,
                // A link made without the second flag outlives the zone it
                // is given to: at halt it lands in the global zone.
                sys::DLADM_OPT_ACTIVE | sys::DLADM_OPT_TRANSIENT,
            )
        };
        status(rc, "dladm_vnic_create").map_err(|e| {
            let detail = errs.text();
            if detail.is_empty() {
                e
            } else {
                Error::new(e.kind(), format!("{e} ({detail})"))
            }
        })?;
        Ok(attr.va_vnic_id)
    }

    /// Give the link to `zone`. It is removed when the zone halts, and
    /// cannot be deleted before that unless it is [taken
    /// back](Self::take_back).
    pub fn give_to_zone(&self, link_id: u32, zone: &str) -> Result<()> {
        self.set_prop(link_id, "zone", &[zone], sys::DLADM_OPT_TRANSIENT)
    }

    /// Return the link to the global zone.
    pub fn take_back(&self, link_id: u32) -> Result<()> {
        self.set_prop(link_id, "zone", &["global"], 0)
    }

    /// Rename a link that belongs to `zone`.
    pub fn rename_link(&self, zone: &str, from: &str, to: &str) -> Result<()> {
        let zone_c = cstring(zone)?;
        let from_c = link_name(from)?;
        let to_c = link_name(to)?;
        // SAFETY: the handle is open and the strings NUL terminated.
        let rc = unsafe {
            sys::dladm_rename_link(
                self.raw,
                zone_c.as_ptr(),
                from_c.as_ptr(),
                to_c.as_ptr(),
            )
        };
        status(rc, "dladm_rename_link")
    }

    /// Set one property of an active link.
    pub fn set_linkprop(
        &self,
        link_id: u32,
        name: &str,
        values: &[&str],
    ) -> Result<()> {
        self.set_prop(link_id, name, values, 0)
    }

    fn set_prop(
        &self,
        link_id: u32,
        name: &str,
        values: &[&str],
        flags: u32,
    ) -> Result<()> {
        let name_c = cstring(name)?;
        // libdladm writes into a value (the `/` of a CIDR becomes a
        // NUL) and may copy DLADM_PROP_VAL_MAX bytes from it. A DHCP
        // client id can be longer than that.
        let mut bufs = Vec::with_capacity(values.len());
        for v in values {
            if v.is_empty() || v.contains('\0') {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("bad value for link property {name}: {v:?}"),
                ));
            }
            let mut buf = v.as_bytes().to_vec();
            buf.resize(sys::DLADM_PROP_VAL_MAX.max(v.len() + 1), 0);
            bufs.push(buf);
        }
        let mut ptrs: Vec<*mut c_char> =
            bufs.iter_mut().map(|b| b.as_mut_ptr().cast()).collect();
        // SAFETY: `name_c` is NUL terminated; each value is a writable
        // NUL-terminated buffer of DLADM_PROP_VAL_MAX bytes or more; all
        // outlive the call. `ptrs` holds exactly the count passed.
        let rc = unsafe {
            sys::dladm_set_linkprop(
                self.raw,
                link_id,
                name_c.as_ptr(),
                ptrs.as_mut_ptr(),
                ptrs.len() as c_uint,
                sys::DLADM_OPT_ACTIVE | flags,
            )
        };
        status(rc, "dladm_set_linkprop")
            .map_err(|e| Error::new(e.kind(), format!("{name}: {e}")))
    }

    /// Delete an active VNIC.
    pub fn delete_vnic(&self, link_id: u32) -> Result<()> {
        // SAFETY: the handle is open; the call takes no pointers.
        let rc = unsafe {
            sys::dladm_vnic_delete(self.raw, link_id, sys::DLADM_OPT_ACTIVE)
        };
        status(rc, "dladm_vnic_delete")
    }

    /// The MAC address of the VNIC with this link id.
    pub fn vnic_mac(&self, link_id: u32) -> Result<[u8; ETHERADDRL]> {
        let mut attr = Box::new(sys::dladm_vnic_attr_t::zeroed());
        // SAFETY: `attr` is the whole struct the call fills.
        let rc = unsafe {
            sys::dladm_vnic_info(
                self.raw,
                link_id,
                &mut *attr,
                sys::DLADM_OPT_ACTIVE,
            )
        };
        status(rc, "dladm_vnic_info")?;
        if (attr.va_mac_len as usize) < ETHERADDRL {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("MAC address is {} bytes", attr.va_mac_len),
            ));
        }
        let mut mac = [0u8; ETHERADDRL];
        mac.copy_from_slice(&attr.va_mac_addr[..ETHERADDRL]);
        Ok(mac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(mac: Option<[u8; ETHERADDRL]>, vlan: u16) -> VnicSpec<'static> {
        VnicSpec {
            name: "net0",
            over: 7,
            mac,
            vlan,
            props: "",
        }
    }

    #[test]
    fn no_vlan_is_untagged_and_not_priority_tagged() {
        assert_eq!(vnic_attr(&spec(None, 0)).va_vid, 0xffff);
        assert_eq!(vnic_attr(&spec(None, 23)).va_vid, 23);
    }

    #[test]
    fn a_given_address_is_fixed_and_a_missing_one_automatic() {
        let mac = [2, 8, 0x20, 1, 2, 3];
        let fixed = vnic_attr(&spec(Some(mac), 0));
        assert_eq!(fixed.va_link_id, 7);
        assert_eq!(fixed.va_mac_addr_type, VNIC_MAC_ADDR_TYPE_FIXED);
        assert_eq!(fixed.va_mac_addr[..ETHERADDRL], mac);
        assert_eq!((fixed.va_mac_prefix_len, fixed.va_mac_slot), (0, -1));

        let auto = vnic_attr(&spec(None, 0));
        assert_eq!(auto.va_mac_addr_type, VNIC_MAC_ADDR_TYPE_AUTO);
        assert_eq!(auto.va_mac_addr[..3], AUTO_MAC_PREFIX);
        assert_eq!((auto.va_mac_prefix_len, auto.va_mac_len), (3, 6));
    }
}
