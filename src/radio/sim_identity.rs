/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 */

use super::sim_auth::{card_applications, Application, UIM_GET_CARD_STATUS};
use crate::utils::{
    error::Error,
    qmi::{QmiClient, SERVICE_UIM},
};

const UIM_READ_TRANSPARENT: u16 = 0x0020;

const SESSION_NONPROVISIONING_SLOT_1: u8 = 4;
const SESSION_CARD_SLOT_1: u8 = 6;
const CARD_SLOTS: u8 = 2;

const APP_TYPE_SIM: u8 = 1;
const APP_TYPE_USIM: u8 = 2;

const MF: u16 = 0x3f00;
const DF_GSM: u16 = 0x7f20;
const ADF: u16 = 0x7fff;
const EF_ICCID: u16 = 0x2fe2;
const EF_IMSI: u16 = 0x6f07;

fn read_transparent(
    uim: &QmiClient,
    session: u8,
    aid: &[u8],
    path: &[u16],
    file: u16,
) -> Result<Vec<u8>, Error> {
    let mut session = vec![session, u8::try_from(aid.len())?];
    session.extend_from_slice(aid);
    let path: Vec<u8> = path.iter().flat_map(|id| id.to_le_bytes()).collect();
    let mut file = file.to_le_bytes().to_vec();
    file.push(u8::try_from(path.len())?);
    file.extend_from_slice(&path);
    let reply =
        uim.request(UIM_READ_TRANSPARENT, &[(0x01, &session), (0x02, &file), (0x03, &[0; 4])])?;
    match reply.get(&0x11).map(Vec::as_slice) {
        Some([low, high, data @ ..]) => data
            .get(..u16::from_le_bytes([*low, *high]) as usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| Error::new("Truncated SIM file")),
        _ => Err(Error::new("SIM file without content")),
    }
}

fn swapped_digits(data: &[u8]) -> String {
    let digits: String = data.iter().map(|b| format!("{:X}{:X}", b & 0x0f, b >> 4)).collect();
    digits.trim_end_matches('F').to_string()
}

fn parse_imsi(data: &[u8]) -> Result<String, Error> {
    let [len, rest @ ..] = data else {
        return Err(Error::new("Empty IMSI file"));
    };
    /* The first digit is the identity type and the parity */
    let digits = swapped_digits(rest.get(..*len as usize).unwrap_or_default());
    match digits.get(1..) {
        Some(imsi)
            if (6..=15).contains(&imsi.len()) && imsi.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Ok(imsi.to_string())
        }
        _ => Err(Error::new("Invalid IMSI file")),
    }
}

/* The IMSI of the SIM with this ICCID, in any card slot. */
pub(crate) fn read_imsi(iccid: &str) -> Result<String, Error> {
    let uim = QmiClient::open(SERVICE_UIM)?;
    let slot = (0..CARD_SLOTS)
        .find(|slot| {
            read_transparent(&uim, SESSION_CARD_SLOT_1 + slot, &[], &[MF], EF_ICCID)
                .is_ok_and(|data| swapped_digits(&data).eq_ignore_ascii_case(iccid))
        })
        .ok_or_else(|| Error::new("The modem does not reach the secondary SIM"))?;

    let status = uim.request(UIM_GET_CARD_STATUS, &[])?;
    let applications = card_applications(status.get(&0x10).ok_or(Error::noneopt())?)?;
    let find = |kind: u8| applications.iter().find(|app| app.slot == slot && app.kind == kind);
    let (aid, directory) = match (find(APP_TYPE_USIM), find(APP_TYPE_SIM)) {
        (Some(Application { aid, .. }), _) => (aid.as_slice(), ADF),
        (None, Some(Application { aid, .. })) => (aid.as_slice(), DF_GSM),
        _ => return Err(Error::new("The secondary SIM has no usable application")),
    };
    let session = SESSION_NONPROVISIONING_SLOT_1 + slot;
    parse_imsi(&read_transparent(&uim, session, aid, &[MF, directory], EF_IMSI)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_iccid() {
        let data = [0x98, 0x10, 0x32, 0x54, 0x76, 0x98, 0x10, 0x32, 0x54, 0xf6];
        assert_eq!(swapped_digits(&data), "8901234567890123456");
    }

    #[test]
    fn decodes_the_imsi() {
        /* 15 digits, then 14 */
        let odd = [8, 0x09, 0x10, 0x10, 0x21, 0x43, 0x65, 0x87, 0x09];
        assert_eq!(parse_imsi(&odd).unwrap(), "001011234567890");
        let even = [8, 0x01, 0x10, 0x10, 0x21, 0x43, 0x65, 0x87, 0xf9];
        assert_eq!(parse_imsi(&even).unwrap(), "00101123456789");
    }

    #[test]
    fn rejects_blank_files() {
        assert!(parse_imsi(&[]).is_err());
        assert!(parse_imsi(&[0xff; 9]).is_err());
        assert!(parse_imsi(&[0; 9]).is_err());
    }
}
