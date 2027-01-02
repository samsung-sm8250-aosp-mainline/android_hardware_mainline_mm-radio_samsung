/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 */

use crate::utils::{
    error::Error,
    qmi::{QmiClient, SERVICE_UIM},
};

pub(crate) const UIM_GET_CARD_STATUS: u16 = 0x002f;
const UIM_AUTHENTICATE: u16 = 0x0034;
const UIM_SEND_APDU: u16 = 0x003b;
const UIM_LOGICAL_CHANNEL: u16 = 0x003f;
const UIM_OPEN_LOGICAL_CHANNEL: u16 = 0x0042;

const AUTH_CONTEXT_EAP_SIM: i32 = 128;
const AUTH_CONTEXT_EAP_AKA: i32 = 129;

const SESSION_PRIMARY_GW: u8 = 0;
/* The application state and four personalization fields */
const APPLICATION_STATE_LEN: usize = 5;
const MAX_APDU_EXCHANGES: usize = 8;

#[derive(Debug, PartialEq)]
pub(crate) struct IccResponse {
    pub sw1: u8,
    pub sw2: u8,
    pub data: Vec<u8>,
}

pub(crate) struct Application {
    pub slot: u8,
    pub index: u8,
    pub kind: u8,
    pub aid: Vec<u8>,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        if len > self.0.len() {
            return Err(Error::new("Truncated card status"));
        }
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
}

pub(crate) fn card_applications(status: &[u8]) -> Result<Vec<Application>, Error> {
    let mut reader = Reader(status);
    let mut applications = Vec::new();
    reader.take(8)?;
    for slot in 0..reader.u8()? {
        reader.take(5)?;
        for index in 0..reader.u8()? {
            let kind = reader.u8()?;
            reader.take(APPLICATION_STATE_LEN)?;
            let aid_len = reader.u8()?;
            let aid = reader.take(aid_len as usize)?.to_vec();
            reader.take(7)?;
            applications.push(Application { slot, index, kind, aid });
        }
    }
    Ok(applications)
}

fn primary_application(status: &[u8]) -> Result<Application, Error> {
    let applications = card_applications(status)?;
    applications
        .into_iter()
        .find(|app| status[..2] == [app.index, app.slot] && !app.aid.is_empty())
        .ok_or_else(|| Error::new("No primary SIM application"))
}

fn authenticate_session(
    uim: &QmiClient,
    context: u8,
    challenge: &[u8],
) -> Result<IccResponse, Error> {
    let mut request = vec![context];
    request.extend_from_slice(&u16::try_from(challenge.len())?.to_le_bytes());
    request.extend_from_slice(challenge);
    let reply =
        uim.request(UIM_AUTHENTICATE, &[(0x01, &[SESSION_PRIMARY_GW, 0]), (0x02, &request)])?;
    let Some([sw1, sw2]) = reply.get(&0x10).map(Vec::as_slice) else {
        return Err(Error::new("SIM authentication reply without a status word"));
    };
    let data = match reply.get(&0x11).map(Vec::as_slice) {
        Some([low, high, data @ ..]) => {
            data.get(..u16::from_le_bytes([*low, *high]) as usize).unwrap_or_default().to_vec()
        }
        _ => Vec::new(),
    };
    Ok(IccResponse { sw1: *sw1, sw2: *sw2, data })
}

fn send_apdu(uim: &QmiClient, slot: u8, channel: u8, apdu: &[u8]) -> Result<Vec<u8>, Error> {
    let mut request = u16::try_from(apdu.len())?.to_le_bytes().to_vec();
    request.extend_from_slice(apdu);
    let reply =
        uim.request(UIM_SEND_APDU, &[(0x01, &[slot]), (0x02, &request), (0x10, &[channel])])?;
    match reply.get(&0x10).map(Vec::as_slice) {
        Some([low, high, data @ ..]) => data
            .get(..u16::from_le_bytes([*low, *high]) as usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| Error::new("Truncated APDU response")),
        _ => Err(Error::new("Empty APDU response")),
    }
}

fn channel_class(channel: u8) -> u8 {
    if channel < 4 {
        channel
    } else {
        0x40 | (channel - 4)
    }
}

fn exchange_apdu<F>(mut apdu: Vec<u8>, class: u8, mut send: F) -> Result<IccResponse, Error>
where
    F: FnMut(&[u8]) -> Result<Vec<u8>, Error>,
{
    let mut data = Vec::new();
    for _ in 0..MAX_APDU_EXCHANGES {
        let response = send(&apdu)?;
        let [body @ .., sw1, sw2] = response.as_slice() else {
            return Err(Error::new("APDU response without a status word"));
        };
        data.extend_from_slice(body);
        match sw1 {
            0x61 | 0x9f => apdu = vec![class, 0xc0, 0x00, 0x00, *sw2],
            0x6c if apdu.len() == 5 => apdu[4] = *sw2,
            0x6c => apdu.push(*sw2),
            _ => return Ok(IccResponse { sw1: *sw1, sw2: *sw2, data }),
        }
    }
    Err(Error::new("The SIM never completed the APDU"))
}

fn authenticate_channel(uim: &QmiClient, p2: u8, challenge: &[u8]) -> Result<IccResponse, Error> {
    let status = uim.request(UIM_GET_CARD_STATUS, &[])?;
    let status = status.get(&0x10).ok_or(Error::noneopt())?;
    let Application { slot, aid, .. } = primary_application(status)?;
    let slot = slot + 1;

    let mut aid_tlv = vec![u8::try_from(aid.len())?];
    aid_tlv.extend_from_slice(&aid);
    let opened = uim.request(UIM_OPEN_LOGICAL_CHANNEL, &[(0x01, &[slot]), (0x10, &aid_tlv)])?;
    let Some([channel]) = opened.get(&0x10).map(Vec::as_slice) else {
        return Err(Error::new("The modem opened no logical channel"));
    };

    let class = channel_class(*channel);
    let mut apdu = vec![class, 0x88, 0x00, p2, u8::try_from(challenge.len())?];
    apdu.extend_from_slice(challenge);
    let result = exchange_apdu(apdu, class, |apdu| send_apdu(uim, slot, *channel, apdu));
    if let Err(e) = uim.request(UIM_LOGICAL_CHANNEL, &[(0x01, &[slot]), (0x11, &[*channel])]) {
        e.log();
    }
    result
}

fn is_final(response: &IccResponse) -> bool {
    response.sw1 == 0x98 || (response.sw1 == 0x90 && !response.data.is_empty())
}

pub(crate) fn authenticate(auth_context: i32, challenge: &[u8]) -> Result<IccResponse, Error> {
    let (p2, qmi_context) = match auth_context {
        AUTH_CONTEXT_EAP_SIM => (0x80, 2),
        AUTH_CONTEXT_EAP_AKA => (0x81, 3),
        _ => return Err(Error::new("Unsupported SIM authentication context")),
    };
    let uim = QmiClient::open(SERVICE_UIM)?;
    match authenticate_session(&uim, qmi_context, challenge) {
        Ok(response) if is_final(&response) => return Ok(response),
        Ok(response) => log::warn!(
            "SIM authentication returned {:02x}{:02x}, trying a logical channel",
            response.sw1,
            response.sw2
        ),
        Err(e) => e.log(),
    }
    authenticate_channel(&uim, p2, challenge)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card_status() -> Vec<u8> {
        let mut status = vec![1, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2];
        status.extend([0, 0, 0, 0, 0, 0]);
        status.extend([1, 2, 3, 10, 0, 2]);
        for (kind, aid) in [(4u8, [0xa0u8, 4]), (2, [0xa0, 2])] {
            status.extend([kind, 7, 11, 0, 0, 0, 2]);
            status.extend(aid);
            status.extend([0, 2, 3, 10, 2, 3, 10]);
        }
        status
    }

    #[test]
    fn finds_the_primary_application() {
        let app = primary_application(&card_status()).unwrap();
        assert_eq!((app.slot, app.kind, app.aid), (1, 2, vec![0xa0, 2]));
    }

    #[test]
    fn rejects_missing_and_truncated_cards() {
        let absent = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2, 2, 0, 0, 0, 3, 0, 2, 0, 0, 0, 3, 0,
        ];
        assert!(primary_application(&absent).is_err());
        let status = card_status();
        for len in 0..status.len() {
            assert!(primary_application(&status[..len]).is_err());
        }
    }

    #[test]
    fn follows_get_response() {
        let mut sent = Vec::new();
        let mut replies = vec![vec![0xdb, 1, 2, 0x90, 0], vec![0x61, 3]];
        let response = exchange_apdu(vec![1, 0x88, 0, 0x81, 0], 1, |apdu| {
            sent.push(apdu.to_vec());
            Ok(replies.pop().unwrap())
        })
        .unwrap();
        assert_eq!(response, IccResponse { sw1: 0x90, sw2: 0, data: vec![0xdb, 1, 2] });
        assert_eq!(sent[1], [1, 0xc0, 0, 0, 3]);
    }

    #[test]
    fn stops_an_endless_exchange() {
        assert!(exchange_apdu(vec![0; 5], 0, |_| Ok(vec![0x61, 0x10])).is_err());
    }

    #[test]
    fn encodes_logical_channels() {
        assert_eq!([1, 3, 4, 19].map(channel_class), [0x01, 0x03, 0x40, 0x4f]);
    }
}
