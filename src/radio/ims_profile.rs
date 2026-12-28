/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 */

use crate::utils::{
    error::Error,
    qmi::{QmiClient, Tlvs, SERVICE_WDS},
};

const WDS_CREATE_PROFILE: u16 = 0x0027;
const WDS_MODIFY_PROFILE: u16 = 0x0028;
const WDS_GET_PROFILE_LIST: u16 = 0x002a;
const WDS_GET_PROFILE_SETTINGS: u16 = 0x002b;

const PROFILE_TYPE_3GPP: u8 = 0;
const PROFILE_NAME: &[u8] = b"mm-radio-ims";

const TLV_PROFILE: u8 = 0x01;
const TLV_NAME: u8 = 0x10;
const TLV_PDP_TYPE: u8 = 0x11;
const TLV_APN: u8 = 0x14;
const TLV_USER: u8 = 0x1b;
const TLV_PASSWORD: u8 = 0x1c;
const TLV_AUTH: u8 = 0x1d;
const TLV_PCSCF_USING_PCO: u8 = 0x1f;

pub(crate) const PDP_IPV4: u8 = 0;
pub(crate) const PDP_IPV6: u8 = 2;
pub(crate) const PDP_IPV4V6: u8 = 3;

pub(crate) const AUTH_PAP: u8 = 1;
pub(crate) const AUTH_CHAP: u8 = 2;

pub(crate) struct ImsProfile {
    pub apn: String,
    pub pdp_type: u8,
    pub user: String,
    pub password: String,
    pub auth: u8,
}

impl ImsProfile {
    fn settings(&self) -> [(u8, Vec<u8>); 7] {
        [
            (TLV_NAME, PROFILE_NAME.to_vec()),
            (TLV_PDP_TYPE, vec![self.pdp_type]),
            (TLV_APN, self.apn.clone().into_bytes()),
            (TLV_USER, self.user.clone().into_bytes()),
            (TLV_PASSWORD, self.password.clone().into_bytes()),
            (TLV_AUTH, vec![self.auth]),
            (TLV_PCSCF_USING_PCO, vec![1]),
        ]
    }

    fn matches(&self, current: &Tlvs) -> bool {
        self.settings().iter().all(|(id, value)| match current.get(id) {
            Some(stored) => stored == value,
            None => value.is_empty(),
        })
    }

    pub(crate) fn prepare(&self) -> Result<i32, Error> {
        let wds = QmiClient::open(SERVICE_WDS)?;
        let list = wds.request(WDS_GET_PROFILE_LIST, &[(TLV_NAME, &[PROFILE_TYPE_3GPP])])?;
        let existing = list.get(&TLV_PROFILE).and_then(|list| find_profile(list));

        let settings = self.settings();
        let mut request: Vec<(u8, &[u8])> =
            settings.iter().map(|(id, value)| (*id, value.as_slice())).collect();

        let Some(index) = existing else {
            request.insert(0, (TLV_PROFILE, &[PROFILE_TYPE_3GPP]));
            let created = wds.request(WDS_CREATE_PROFILE, &request)?;
            return match created.get(&TLV_PROFILE).map(Vec::as_slice) {
                Some([_, index]) => Ok(i32::from(*index)),
                _ => Err(Error::new("The modem created no profile")),
            };
        };

        let identifier = [PROFILE_TYPE_3GPP, index];
        let current = wds.request(WDS_GET_PROFILE_SETTINGS, &[(TLV_PROFILE, &identifier)])?;
        if !self.matches(&current) {
            request.insert(0, (TLV_PROFILE, &identifier));
            wds.request(WDS_MODIFY_PROFILE, &request)?;
        }
        Ok(i32::from(index))
    }
}

fn find_profile(list: &[u8]) -> Option<u8> {
    let (_, mut list) = list.split_first()?;
    while let [kind, index, len, rest @ ..] = list {
        let name = rest.get(..*len as usize)?;
        if *kind == PROFILE_TYPE_3GPP && name == PROFILE_NAME {
            return Some(*index);
        }
        list = &rest[*len as usize..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(names: &[&[u8]]) -> Vec<u8> {
        let mut list = vec![names.len() as u8];
        for (index, name) in names.iter().enumerate() {
            list.extend([PROFILE_TYPE_3GPP, index as u8 + 1, name.len() as u8]);
            list.extend_from_slice(name);
        }
        list
    }

    #[test]
    fn finds_only_its_own_profile() {
        assert_eq!(find_profile(&list(&[b"lte_internet", b"", PROFILE_NAME])), Some(3));
        assert_eq!(find_profile(&list(&[b"lte_internet", b"ims"])), None);
        assert_eq!(find_profile(&[]), None);
        assert_eq!(find_profile(&[1, 0, 1, 40, b'x']), None);
    }

    #[test]
    fn detects_changed_settings() {
        let profile = |apn: &str| ImsProfile {
            apn: apn.to_string(),
            pdp_type: PDP_IPV4V6,
            user: String::new(),
            password: String::new(),
            auth: 0,
        };
        let mut stored: Tlvs = profile("ims").settings().into_iter().collect();
        assert!(profile("ims").matches(&stored));
        assert!(!profile("ims.example").matches(&stored));
        stored.remove(&TLV_USER);
        assert!(profile("ims").matches(&stored));
        stored.insert(TLV_PCSCF_USING_PCO, vec![0]);
        assert!(!profile("ims").matches(&stored));
    }
}
