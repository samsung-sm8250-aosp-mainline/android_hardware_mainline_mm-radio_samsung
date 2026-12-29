/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 */

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU16, Ordering};

use super::error::Error;

pub(crate) const SERVICE_WDS: u32 = 0x01;
pub(crate) const SERVICE_NAS: u32 = 0x03;
pub(crate) const SERVICE_WMS: u32 = 0x05;
pub(crate) const SERVICE_UIM: u32 = 0x0b;

const TLV_RESULT: u8 = 0x02;
const OPEN_TIMEOUT_MS: i32 = 2000;
const REQUEST_TIMEOUT_MS: i32 = 8000;
const MAX_REPLY_LEN: usize = 4096;

pub(crate) type Tlvs = HashMap<u8, Vec<u8>>;

extern "C" {
    fn mm_radio_qmi_open(service: u32, timeout_ms: i32) -> i32;
    fn mm_radio_qmi_request(
        fd: i32,
        transaction: u16,
        message: u16,
        tlvs: *const u8,
        tlvs_len: usize,
        reply: *mut u8,
        reply_len: usize,
        timeout_ms: i32,
    ) -> i32;
}

pub(crate) struct QmiClient {
    fd: OwnedFd,
    service: u32,
    transaction: AtomicU16,
}

impl QmiClient {
    pub(crate) fn open(service: u32) -> Result<Self, Error> {
        // SAFETY: The call takes no pointers.
        let fd = unsafe { mm_radio_qmi_open(service, OPEN_TIMEOUT_MS) };
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(-fd).into());
        }
        // SAFETY: A non-negative result is a new descriptor owned by the caller.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { fd, service, transaction: AtomicU16::new(1) })
    }

    pub(crate) fn request(&self, message: u16, tlvs: &[(u8, &[u8])]) -> Result<Tlvs, Error> {
        let mut body = Vec::new();
        for (id, value) in tlvs {
            body.push(*id);
            body.extend_from_slice(&u16::try_from(value.len())?.to_le_bytes());
            body.extend_from_slice(value);
        }
        let mut reply = vec![0u8; MAX_REPLY_LEN];
        // SAFETY: Both buffers outlive the call and are passed with their lengths.
        let size = unsafe {
            mm_radio_qmi_request(
                self.fd.as_raw_fd(),
                self.transaction.fetch_add(1, Ordering::Relaxed),
                message,
                body.as_ptr(),
                body.len(),
                reply.as_mut_ptr(),
                reply.len(),
                REQUEST_TIMEOUT_MS,
            )
        };
        if size < 0 {
            return Err(io::Error::from_raw_os_error(-size).into());
        }
        reply.truncate(size as usize);
        let tlvs = parse_tlvs(&reply)?;
        match tlvs.get(&TLV_RESULT).map(Vec::as_slice) {
            Some([0, 0, ..]) => Ok(tlvs),
            Some([_, _, low, high]) => Err(Error::new(&format!(
                "QMI service {:#x} message {:#x} failed with error {:#x}",
                self.service,
                message,
                u16::from_le_bytes([*low, *high])
            ))),
            _ => Err(Error::new("QMI reply without a result")),
        }
    }
}

fn parse_tlvs(mut data: &[u8]) -> Result<Tlvs, Error> {
    let mut tlvs = Tlvs::new();
    while let [id, low, high, rest @ ..] = data {
        let len = u16::from_le_bytes([*low, *high]) as usize;
        let value = rest.get(..len).ok_or_else(|| Error::new("Truncated QMI reply"))?;
        tlvs.insert(*id, value.to_vec());
        data = &rest[len..];
    }
    Ok(tlvs)
}

pub(crate) async fn run<T, F>(task: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Error> + Send + 'static,
{
    tokio::task::spawn_blocking(task).await?
}
