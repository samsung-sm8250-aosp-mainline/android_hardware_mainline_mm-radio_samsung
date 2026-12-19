/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use android_hardware_radio_sim::aidl::android::hardware::radio::sim::IccIo::IccIo;
use android_hardware_radio_sim::aidl::android::hardware::radio::sim::IccIoResult::IccIoResult;

fn to_iccio(command: i32, file_id: i32, path: &str, p1: i32, p2: i32) -> IccIo {
    IccIo { command, fileId: file_id, path: path.to_string(), p1, p2, ..Default::default() }
}

fn to_iccio_result(sw1: i32, sw2: i32, payload: &str) -> IccIoResult {
    IccIoResult { sw1, sw2, simResponse: payload.to_string() }
}

pub(crate) fn get_default_sim_io(input: &IccIo) -> IccIoResult {
    let icc_profile: Vec<(IccIo, IccIoResult)> = vec![
        (
            to_iccio(0xc0, 0x2fe2, "3F00", 0x0, 0x0),
            to_iccio_result(144, 0, "0000000a2fe204000fa0aa01020000"),
        ),
        (to_iccio(0xb0, 0x2fe2, "3F00", 0x0, 0x0), to_iccio_result(144, 0, "")), /* ICCID Bytes Swapped */
    ];

    for (icc_io, icc_io_result) in icc_profile {
        if icc_io.command == input.command
            && icc_io.fileId == input.fileId
            && icc_io.path == input.path
            && icc_io.p1 == input.p1
            && icc_io.p2 == input.p2
        {
            let mut result = icc_io_result;
            let len = std::cmp::min(input.p3 as usize * 2, result.simResponse.len());
            result.simResponse = result.simResponse.as_str()[..len].to_string();
            return result;
        }
    }

    to_iccio_result(106, 130, "")
}

pub(crate) const EF_MSISDN: i32 = 0x6f40;
const MSISDN_RECORD_LEN: usize = 28;

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn truncate(input: &IccIo, mut result: IccIoResult) -> IccIoResult {
    if input.p3 > 0 {
        let len = std::cmp::min(input.p3 as usize * 2, result.simResponse.len());
        result.simResponse.truncate(len);
    }
    result
}

pub(crate) fn get_msisdn_sim_io(input: &IccIo, number: &str) -> Option<IccIoResult> {
    if input.fileId != EF_MSISDN {
        return None;
    }
    match input.command {
        /* Answer even without a number yet. */
        0xc0 => {
            let descriptor: [u8; 15] = [
                0x00, 0x00, 0x00, MSISDN_RECORD_LEN as u8, 0x6f, 0x40, 0x04, 0x00, 0x0f, 0xaa,
                0x01, 0x01, 0x02, 0x01, MSISDN_RECORD_LEN as u8,
            ];
            Some(truncate(input, to_iccio_result(144, 0, &to_hex(&descriptor))))
        }
        0xb2 if input.p2 == 4 => {
            if input.p1 != 1 {
                return Some(to_iccio_result(0x6a, 0x83, ""));
            }
            let number = number.trim();
            let (ton_npi, digits) = if let Some(rest) = number.strip_prefix('+') {
                (0x91, rest)
            } else if let Some(rest) = number.strip_prefix("00") {
                (0x91, rest)
            } else {
                (0x81, number)
            };
            let digits: Vec<u8> =
                digits.bytes().filter(|b| b.is_ascii_digit()).map(|b| b - b'0').collect();
            if digits.is_empty() || digits.len() > 20 {
                return None;
            }
            let mut record = [0xffu8; MSISDN_RECORD_LEN];
            let footer = MSISDN_RECORD_LEN - 14;
            record[footer] = (1 + digits.len().div_ceil(2)) as u8;
            record[footer + 1] = ton_npi;
            for (i, pair) in digits.chunks(2).enumerate() {
                let high = pair.get(1).copied().unwrap_or(0x0f);
                record[footer + 2 + i] = (high << 4) | pair[0];
            }
            Some(truncate(input, to_iccio_result(144, 0, &to_hex(&record))))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io(command: i32, p1: i32, p2: i32, p3: i32) -> IccIo {
        IccIo { command, fileId: EF_MSISDN, p1, p2, p3, ..Default::default() }
    }

    #[test]
    fn msisdn_descriptor_and_record() {
        let descriptor = get_msisdn_sim_io(&io(0xc0, 0, 0, 15), "+213555123456").unwrap();
        assert_eq!(descriptor.simResponse, "0000001c6f4004000faa010102011c");

        let record = get_msisdn_sim_io(&io(0xb2, 1, 4, 28), "+213555123456").unwrap();
        assert_eq!(record.simResponse.len(), 56);
        /* footer: BCD length 7, TON/NPI 0x91, swapped-nibble BCD */
        assert_eq!(&record.simResponse[28..44], "0791125355214365");
        assert_eq!(&record.simResponse[52..], "ffff");
    }

    #[test]
    fn msisdn_rejects_empty_and_other_records() {
        assert!(get_msisdn_sim_io(&io(0xb2, 1, 4, 28), "").is_none());
        assert!(get_msisdn_sim_io(&io(0xc0, 0, 0, 15), "").is_some());
        let other = get_msisdn_sim_io(&io(0xb2, 2, 4, 28), "+213555123456").unwrap();
        assert_eq!((other.sw1, other.sw2), (0x6a, 0x83));
    }
}
