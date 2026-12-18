/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::utils::error::Error;

pub(crate) struct Timestamp {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    quarters: i8,
}

impl Timestamp {
    pub(crate) fn from_mm_format(timestamp: &str) -> Result<Timestamp, Error> {
        Self::parse(timestamp.trim())
    }

    fn days_in_month(year: u16, month: u8) -> u8 {
        match month {
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    fn parse(timestamp: &str) -> Result<Self, Error> {
        if !timestamp.is_ascii() || timestamp.len() < 19 {
            return Err(Error::new("Invalid SMS timestamp"));
        }
        let year = timestamp[0..4].parse::<u16>()?;
        let month = timestamp[5..7].parse::<u8>()?;
        let day = timestamp[8..10].parse::<u8>()?;
        let hour = timestamp[11..13].parse::<u8>()?;
        let minute = timestamp[14..16].parse::<u8>()?;
        let second = timestamp[17..19].parse::<u8>()?;
        if !(1..=12).contains(&month) || day == 0 || day > Self::days_in_month(year, month)
            || hour > 23 || minute > 59 || second > 59 {
            return Err(Error::new("Invalid SMS date"));
        }
        let zone = &timestamp[19..];
        let zone = zone.strip_prefix('.').map_or(zone, |s| s.trim_start_matches(|c: char| c.is_ascii_digit()));
        let quarters = match zone.as_bytes() {
            b"" | b"Z" => 0,
            [b'+' | b'-', ..] => {
                let digits = zone[1..].replace(':', "");
                if !matches!(digits.len(), 2 | 4) || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Error::new("Invalid SMS timezone"));
                }
                let h = digits[..2].parse::<i8>()?;
                let m = if digits.len() == 4 { digits[2..].parse::<i8>()? } else { 0 };
                if h > 14 || m > 59 || m % 15 != 0 {
                    return Err(Error::new("Invalid SMS offset"));
                }
                (h * 4 + m / 15) * if zone.starts_with('-') { -1 } else { 1 }
            }
            _ => return Err(Error::new("Invalid SMS timezone")),
        };
        Ok(Timestamp { year, month, day, hour, minute, second, quarters })
    }

    pub(crate) fn to_pdu(&self) -> String {
        let year = format!("{:02}", self.year % 100);
        let month = format!("{:02}", self.month);
        let day = format!("{:02}", self.day);
        let hour = format!("{:02}", self.hour);
        let minute = format!("{:02}", self.minute);
        let second = format!("{:02}", self.second);
        let q = self.quarters.unsigned_abs();
        let tz = (q % 10) << 4 | q / 10 | if self.quarters < 0 { 8 } else { 0 };
        format!(
            "{}{}{}{}{}{}{}",
            year.chars().rev().collect::<String>(),
            month.chars().rev().collect::<String>(),
            day.chars().rev().collect::<String>(),
            hour.chars().rev().collect::<String>(),
            minute.chars().rev().collect::<String>(),
            second.chars().rev().collect::<String>(),
            format!("{tz:02X}")
        )
    }
}

#[test]
fn test_decode_timestamp() {
    let timestamp = Timestamp::from_mm_format("2023-01-17T00:33:51+02").unwrap();
    assert_eq!(timestamp.year, 2023);
    assert_eq!(timestamp.month, 1);
    assert_eq!(timestamp.day, 17);
    assert_eq!(timestamp.hour, 0);
    assert_eq!(timestamp.minute, 33);
    assert_eq!(timestamp.second, 51);
    assert_eq!(timestamp.to_pdu(), "32107100331580");
    for (suffix, expected) in [("Z", "00"), ("", "00"), ("+03", "21"), ("-03:30", "49"), (".123+0530", "22")] {
        let value = format!("2023-01-17T00:33:51{suffix}");
        assert_eq!(&Timestamp::parse(&value).unwrap().to_pdu()[12..], expected);
    }
    for bad in ["", "short", "2023-01-17T00:33:51+", "2023-01-17T00:33:5é"] {
        assert!(Timestamp::from_mm_format(bad).is_err());
    }
}

#[test]
fn test_utc_sms_timestamps() {
    for (input, expected) in [
        ("2026-12-18T03:06:08Z", "62218130608000"),
        ("2026-12-18T03:08:03Z", "62218130803000"),
    ] {
        assert_eq!(Timestamp::from_mm_format(input).unwrap().to_pdu(), expected);
    }
}
