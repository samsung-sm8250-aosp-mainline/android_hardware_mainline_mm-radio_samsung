/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 */

use std::ffi::{c_char, c_int, CString};

extern "C" {
    fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
}

pub(crate) fn get_prop(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    let mut buf = [0u8; 92]; // PROP_VALUE_MAX
    let len = unsafe { __system_property_get(cname.as_ptr(), buf.as_mut_ptr() as *mut c_char) };
    if len <= 0 {
        return None;
    }
    let len = (len as usize).min(buf.len());
    std::str::from_utf8(&buf[..len]).ok().map(|s| s.to_string())
}

pub(crate) fn is_dsds() -> bool {
    match get_prop("vendor.r8q.modem.simslotcount").as_deref() {
        Some("2") => true,
        Some("1") => false,
        _ => matches!(get_prop("persist.radio.multisim.config").as_deref(), Some("dsds")),
    }
}
