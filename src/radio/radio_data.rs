/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::mm_zbus::mm_bearer_proxy::BearerProxy;
use crate::mm_zbus::mm_modem_proxy::ModemProxy;
use crate::utils::error::Error;
use crate::utils::iradio::{
    declare_async_iradio, entry_check, not_implemented, okay, shared, sharedmut,
};
use android_hardware_radio::aidl::android::hardware::radio::AccessNetwork::AccessNetwork;
use android_hardware_radio::aidl::android::hardware::radio::RadioIndicationType::RadioIndicationType;
use android_hardware_radio_data::aidl::android::hardware::radio::data::DataRequestReason::DataRequestReason as DRR;
use android_hardware_radio_data::aidl::android::hardware::radio::data::{
    ApnAuthType::*, DataCallFailCause::*, DataProfileInfo::*, DataThrottlingAction::*,
    IRadioData::*, IRadioDataIndication::*, IRadioDataResponse::*, KeepaliveRequest::*,
    LinkAddress::*, PdpProtocolType::*, SetupDataCallResult::*, SliceInfo::*,
    TrafficDescriptor::*,
};
use crate::utils::binder_async::block_on;
use tokio::sync::RwLock;
use binder::{BinderFeatures, Strong};
use log::info;
use std::collections::HashMap;
use std::sync::Arc;
use zbus::export::async_trait::async_trait;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

mod rtnetlink {
    use log::warn;
    use std::ffi::CString;
    use std::mem::{size_of, zeroed};
    use std::net::IpAddr;

    const NLMSG_ERROR: u16 = 2;
    const NLMSG_DONE: u16 = 3;
    const NLM_F_REQUEST: u16 = 0x01;
    const NLM_F_MULTI: u16 = 0x02;
    const NLM_F_ACK: u16 = 0x04;
    const NLM_F_ROOT: u16 = 0x100;
    const NLM_F_MATCH: u16 = 0x200;
    const NLM_F_DUMP: u16 = NLM_F_ROOT | NLM_F_MATCH;
    const NLM_F_REPLACE: u16 = 0x100;
    const NLM_F_CREATE: u16 = 0x400;

    const RTM_NEWLINK: u16 = 16;
    const RTM_NEWADDR: u16 = 20;
    const RTM_DELADDR: u16 = 21;
    const RTM_GETADDR: u16 = 22;

    const IFLA_MTU: u16 = 4;
    const IFA_ADDRESS: u16 = 1;
    const IFA_LOCAL: u16 = 2;
    const RT_SCOPE_UNIVERSE: u8 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NlMsgHdr {
        nlmsg_len: u32,
        nlmsg_type: u16,
        nlmsg_flags: u16,
        nlmsg_seq: u32,
        nlmsg_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct IfInfoMsg {
        ifi_family: u8,
        _pad: u8,
        ifi_type: u16,
        ifi_index: i32,
        ifi_flags: u32,
        ifi_change: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct IfAddrMsg {
        ifa_family: u8,
        ifa_prefixlen: u8,
        ifa_flags: u8,
        ifa_scope: u8,
        ifa_index: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RtAttr {
        rta_len: u16,
        rta_type: u16,
    }

    struct NlSocket(libc::c_int);

    impl NlSocket {
        fn open() -> Result<Self, i32> {
            let fd = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    libc::NETLINK_ROUTE,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(-1));
            }
            let mut sa: libc::sockaddr_nl = unsafe { zeroed() };
            sa.nl_family = libc::AF_NETLINK as u16;
            let rc = unsafe {
                libc::bind(
                    fd,
                    &sa as *const libc::sockaddr_nl as *const libc::sockaddr,
                    size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                unsafe { libc::close(fd) };
                return Err(err);
            }
            Ok(Self(fd))
        }
    }

    impl Drop for NlSocket {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }

    fn align4(n: usize) -> usize {
        (n + 3) & !3
    }

    fn push_bytes<T: Copy>(buf: &mut Vec<u8>, val: &T) {
        let ptr = val as *const T as *const u8;
        let slice = unsafe { std::slice::from_raw_parts(ptr, size_of::<T>()) };
        buf.extend_from_slice(slice);
    }

    fn push_rta(buf: &mut Vec<u8>, rta_type: u16, payload: &[u8]) {
        let len = size_of::<RtAttr>() + payload.len();
        let hdr = RtAttr {
            rta_len: len as u16,
            rta_type,
        };
        push_bytes(buf, &hdr);
        buf.extend_from_slice(payload);
        let pad = align4(len) - len;
        buf.resize(buf.len() + pad, 0);
    }

    fn finalize_len(buf: &mut [u8]) {
        let len = (buf.len() as u32).to_ne_bytes();
        buf[0..4].copy_from_slice(&len);
    }

    fn send_and_ack(sock: &NlSocket, msg: &[u8]) -> Result<(), i32> {
        let n = unsafe { libc::send(sock.0, msg.as_ptr() as *const libc::c_void, msg.len(), 0) };
        if n < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(-1));
        }
        let mut resp = [0u8; 4096];
        let r = unsafe { libc::recv(sock.0, resp.as_mut_ptr() as *mut libc::c_void, resp.len(), 0) };
        if r < size_of::<NlMsgHdr>() as isize {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(-1));
        }
        let hdr: NlMsgHdr = unsafe { std::ptr::read_unaligned(resp.as_ptr() as *const NlMsgHdr) };
        if hdr.nlmsg_type == NLMSG_ERROR && (r as usize) >= size_of::<NlMsgHdr>() + 4 {
            let err = i32::from_ne_bytes([
                resp[size_of::<NlMsgHdr>()],
                resp[size_of::<NlMsgHdr>() + 1],
                resp[size_of::<NlMsgHdr>() + 2],
                resp[size_of::<NlMsgHdr>() + 3],
            ]);
            if err != 0 {
                return Err(-err);
            }
        }
        Ok(())
    }

    fn if_index(ifname: &str) -> Option<u32> {
        let cname = CString::new(ifname).ok()?;
        let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
        if idx == 0 { None } else { Some(idx) }
    }

    pub fn set_link_up(ifname: &str, up: bool) {
        let Some(idx) = if_index(ifname) else {
            warn!("rtnetlink: interface {} not found", ifname);
            return;
        };
        let Ok(sock) = NlSocket::open() else {
            warn!("rtnetlink: failed to open NETLINK_ROUTE socket");
            return;
        };
        let mut buf = Vec::with_capacity(64);
        push_bytes(
            &mut buf,
            &NlMsgHdr {
                nlmsg_len: 0,
                nlmsg_type: RTM_NEWLINK,
                nlmsg_flags: NLM_F_REQUEST | NLM_F_ACK,
                nlmsg_seq: 1,
                nlmsg_pid: 0,
            },
        );
        push_bytes(
            &mut buf,
            &IfInfoMsg {
                ifi_family: libc::AF_UNSPEC as u8,
                _pad: 0,
                ifi_type: 0,
                ifi_index: idx as i32,
                ifi_flags: if up { libc::IFF_UP as u32 } else { 0 },
                ifi_change: libc::IFF_UP as u32,
            },
        );
        finalize_len(&mut buf);
        if let Err(e) = send_and_ack(&sock, &buf) {
            warn!("rtnetlink: set {} {} failed: errno {}", ifname, if up { "up" } else { "down" }, e);
        }
    }

    pub fn set_link_mtu(ifname: &str, mtu: u32) {
        let Some(idx) = if_index(ifname) else {
            return;
        };
        let Ok(sock) = NlSocket::open() else {
            return;
        };
        let mut buf = Vec::with_capacity(64);
        push_bytes(
            &mut buf,
            &NlMsgHdr {
                nlmsg_len: 0,
                nlmsg_type: RTM_NEWLINK,
                nlmsg_flags: NLM_F_REQUEST | NLM_F_ACK,
                nlmsg_seq: 2,
                nlmsg_pid: 0,
            },
        );
        push_bytes(
            &mut buf,
            &IfInfoMsg {
                ifi_family: libc::AF_UNSPEC as u8,
                _pad: 0,
                ifi_type: 0,
                ifi_index: idx as i32,
                ifi_flags: 0,
                ifi_change: 0,
            },
        );
        push_rta(&mut buf, IFLA_MTU, &mtu.to_ne_bytes());
        finalize_len(&mut buf);
        if let Err(e) = send_and_ack(&sock, &buf) {
            warn!("rtnetlink: set {} mtu {} failed: errno {}", ifname, mtu, e);
        }
    }

    pub fn flush_global_addrs(ifname: &str) {
        let Some(idx) = if_index(ifname) else {
            return;
        };
        let Ok(sock) = NlSocket::open() else {
            return;
        };
        let mut req = Vec::with_capacity(32);
        push_bytes(
            &mut req,
            &NlMsgHdr {
                nlmsg_len: 0,
                nlmsg_type: RTM_GETADDR,
                nlmsg_flags: NLM_F_REQUEST | NLM_F_DUMP,
                nlmsg_seq: 3,
                nlmsg_pid: 0,
            },
        );
        push_bytes(
            &mut req,
            &IfAddrMsg {
                ifa_family: libc::AF_UNSPEC as u8,
                ifa_prefixlen: 0,
                ifa_flags: 0,
                ifa_scope: 0,
                ifa_index: 0,
            },
        );
        finalize_len(&mut req);
        let n = unsafe { libc::send(sock.0, req.as_ptr() as *const libc::c_void, req.len(), 0) };
        if n < 0 {
            return;
        }

        let mut to_delete: Vec<(u8, u8, Vec<u8>)> = Vec::new();
        let mut resp = vec![0u8; 16384];
        loop {
            let r = unsafe { libc::recv(sock.0, resp.as_mut_ptr() as *mut libc::c_void, resp.len(), 0) };
            if r <= 0 {
                break;
            }
            let total = r as usize;
            let mut offset = 0usize;
            let mut done = false;
            while offset + size_of::<NlMsgHdr>() <= total {
                let hdr: NlMsgHdr = unsafe {
                    std::ptr::read_unaligned(resp.as_ptr().add(offset) as *const NlMsgHdr)
                };
                let msg_len = hdr.nlmsg_len as usize;
                if msg_len < size_of::<NlMsgHdr>() || offset + msg_len > total {
                    done = true;
                    break;
                }
                if hdr.nlmsg_type == NLMSG_DONE || hdr.nlmsg_type == NLMSG_ERROR {
                    done = true;
                    break;
                }
                if hdr.nlmsg_type == RTM_NEWADDR && msg_len >= size_of::<NlMsgHdr>() + size_of::<IfAddrMsg>() {
                    let ifa: IfAddrMsg = unsafe {
                        std::ptr::read_unaligned(
                            resp.as_ptr().add(offset + size_of::<NlMsgHdr>()) as *const IfAddrMsg,
                        )
                    };
                    if ifa.ifa_index == idx && ifa.ifa_scope == RT_SCOPE_UNIVERSE {
                        let mut attr_off = offset + size_of::<NlMsgHdr>() + align4(size_of::<IfAddrMsg>());
                        let msg_end = offset + msg_len;
                        let mut local_addr: Option<Vec<u8>> = None;
                        let mut peer_addr: Option<Vec<u8>> = None;
                        while attr_off + size_of::<RtAttr>() <= msg_end {
                            let rta: RtAttr = unsafe {
                                std::ptr::read_unaligned(resp.as_ptr().add(attr_off) as *const RtAttr)
                            };
                            let rta_len = rta.rta_len as usize;
                            if rta_len < size_of::<RtAttr>() || attr_off + rta_len > msg_end {
                                break;
                            }
                            let payload = &resp[attr_off + size_of::<RtAttr>()..attr_off + rta_len];
                            if rta.rta_type == IFA_LOCAL {
                                local_addr = Some(payload.to_vec());
                            } else if rta.rta_type == IFA_ADDRESS {
                                peer_addr = Some(payload.to_vec());
                            }
                            attr_off += align4(rta_len);
                        }
                        if let Some(addr) = local_addr.or(peer_addr) {
                            to_delete.push((ifa.ifa_family, ifa.ifa_prefixlen, addr));
                        }
                    }
                }
                if (hdr.nlmsg_flags & NLM_F_MULTI) == 0 {
                    done = true;
                }
                offset += align4(msg_len);
            }
            if done {
                break;
            }
        }

        for (family, prefixlen, addr) in to_delete {
            let mut del = Vec::with_capacity(64);
            push_bytes(
                &mut del,
                &NlMsgHdr {
                    nlmsg_len: 0,
                    nlmsg_type: RTM_DELADDR,
                    nlmsg_flags: NLM_F_REQUEST | NLM_F_ACK,
                    nlmsg_seq: 4,
                    nlmsg_pid: 0,
                },
            );
            push_bytes(
                &mut del,
                &IfAddrMsg {
                    ifa_family: family,
                    ifa_prefixlen: prefixlen,
                    ifa_flags: 0,
                    ifa_scope: RT_SCOPE_UNIVERSE,
                    ifa_index: idx,
                },
            );
            push_rta(&mut del, IFA_LOCAL, &addr);
            push_rta(&mut del, IFA_ADDRESS, &addr);
            finalize_len(&mut del);
            let _ = send_and_ack(&sock, &del);
        }
    }

    pub fn replace_addr(ifname: &str, cidr: &str) {
        let Some(idx) = if_index(ifname) else {
            return;
        };
        let Some((ip_str, prefix_str)) = cidr.split_once('/') else {
            warn!("rtnetlink: invalid CIDR '{}'", cidr);
            return;
        };
        let (Ok(ip), Ok(prefixlen)) = (ip_str.parse::<IpAddr>(), prefix_str.parse::<u8>()) else {
            warn!("rtnetlink: failed to parse CIDR '{}'", cidr);
            return;
        };
        let Ok(sock) = NlSocket::open() else {
            return;
        };
        let (family, bytes): (u8, Vec<u8>) = match ip {
            IpAddr::V4(v4) => (libc::AF_INET as u8, v4.octets().to_vec()),
            IpAddr::V6(v6) => (libc::AF_INET6 as u8, v6.octets().to_vec()),
        };
        let mut buf = Vec::with_capacity(80);
        push_bytes(
            &mut buf,
            &NlMsgHdr {
                nlmsg_len: 0,
                nlmsg_type: RTM_NEWADDR,
                nlmsg_flags: NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
                nlmsg_seq: 5,
                nlmsg_pid: 0,
            },
        );
        push_bytes(
            &mut buf,
            &IfAddrMsg {
                ifa_family: family,
                ifa_prefixlen: prefixlen,
                ifa_flags: 0,
                ifa_scope: RT_SCOPE_UNIVERSE,
                ifa_index: idx,
            },
        );
        push_rta(&mut buf, IFA_LOCAL, &bytes);
        push_rta(&mut buf, IFA_ADDRESS, &bytes);
        finalize_len(&mut buf);
        if let Err(e) = send_and_ack(&sock, &buf) {
            warn!("rtnetlink: addr replace {} dev {} failed: errno {}", cidr, ifname, e);
        }
    }
}

fn configure_interface(ifname: &str, mtu: i32, addresses: &[(String, i32)]) {
    let mtu_val = mtu.max(1280) as u32;
    // rmnet mux devices reject an MTU above their max in the same request
    // that brings the link up, and then the link stays down.
    rtnetlink::set_link_up(ifname, true);
    rtnetlink::set_link_mtu(ifname, mtu_val);
    rtnetlink::flush_global_addrs(ifname);
    for (cidr, _) in addresses {
        rtnetlink::replace_addr(ifname, cidr);
    }
}

fn teardown_interface(ifname: &str) {
    rtnetlink::flush_global_addrs(ifname);
    rtnetlink::set_link_up(ifname, false);
}

struct ActiveBearer {
    cid: i32,
    bearer_path: OwnedObjectPath,
    ifname: String,
    pdp_type: PdpProtocolType,
    addresses: Vec<(String, i32)>, // (cidr, properties)
    dnses: Vec<String>,
    gateways: Vec<String>,
    mtu_v4: i32,
    mtu_v6: i32,
    dnn: Option<String>,
}

impl ActiveBearer {
    fn to_result(&self) -> SetupDataCallResult {
        SetupDataCallResult {
            cause: DataCallFailCause::NONE,
            suggestedRetryTime: -1,
            cid: self.cid,
            active: DATA_CONNECTION_STATUS_ACTIVE,
            r#type: self.pdp_type,
            ifname: self.ifname.clone(),
            addresses: self
                .addresses
                .iter()
                .map(|(addr, props)| LinkAddress {
                    address: addr.clone(),
                    addressProperties: *props,
                    deprecationTime: -1,
                    expirationTime: -1,
                })
                .collect(),
            dnses: self.dnses.clone(),
            gateways: self.gateways.clone(),
            mtuV4: self.mtu_v4,
            mtuV6: self.mtu_v6,
            trafficDescriptors: match &self.dnn {
                Some(d) => vec![TrafficDescriptor { dnn: Some(d.clone()), osAppId: None }],
                None => vec![],
            },
            ..Default::default()
        }
    }
}

fn val_str(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key).and_then(|v| String::try_from(v.clone()).ok()).filter(|s| !s.is_empty())
}

fn val_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    map.get(key).and_then(|v| u32::try_from(v.clone()).ok())
}

#[derive(Default)]
pub struct RadioDataShared {
    modem_bound: bool,
    response: Option<binder::Strong<dyn IRadioDataResponse>>,
    indication: Option<binder::Strong<dyn IRadioDataIndication>>,

    modem_proxy: Option<ModemProxy<'static>>,
    active_bearers: HashMap<i32, ActiveBearer>,
    next_cid: i32,
}

#[derive(Default)]
pub struct RadioData {
    pub shared: Arc<RwLock<RadioDataShared>>,
}

impl RadioDataShared {
    pub(crate) fn bind(
        shared_in: &Arc<RwLock<RadioDataShared>>,
        modem_proxy: &ModemProxy<'static>,
    ) -> Result<(), Error> {
        {
            let mut shared = block_on(shared_in.write());
            shared.modem_proxy = Some(modem_proxy.clone());
            shared.modem_bound = true;
            shared.active_bearers.clear();
            if shared.next_cid <= 0 {
                shared.next_cid = 1;
            }
        }
        Self::notify_framework(shared_in)?;
        Ok(())
    }

    pub(crate) fn unbind(shared_in: &Arc<RwLock<RadioDataShared>>) -> Result<(), Error> {
        {
            let mut shared = block_on(shared_in.write());
            for bearer in shared.active_bearers.values() {
                teardown_interface(&bearer.ifname);
            }
            shared.modem_proxy = None;
            shared.modem_bound = false;
            shared.active_bearers.clear();
        }
        Self::notify_framework(shared_in)?;
        Ok(())
    }

    fn is_initialized(&self) -> bool {
        self.response.is_some() && self.indication.is_some() && self.modem_bound
    }

    fn current_call_list(&self) -> Vec<SetupDataCallResult> {
        self.active_bearers.values().map(ActiveBearer::to_result).collect()
    }

    fn notify_framework(shared_in: &Arc<RwLock<RadioDataShared>>) -> Result<(), Error> {
        let shared = block_on(shared_in.read());
        if !shared.is_initialized() {
            return Ok(());
        }
        let ind = shared.indication.as_ref().ok_or(Error::noneopt())?;
        let list = shared.current_call_list();
        ind.dataCallListChanged(RadioIndicationType::UNSOLICITED, &list)?;
        Ok(())
    }
}

#[async_trait]
impl IRadioDataAsyncServer for RadioData {
    async fn allocatePduSessionId(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, allocatePduSessionIdResponse, 0)
    }
    async fn cancelHandover(&self, serial: i32, _call_id: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, cancelHandoverResponse)
    }
    async fn deactivateDataCall(&self, serial: i32, cid: i32, _reason: DRR) -> binder::Result<()> {
        entry_check!(&self, serial, deactivateDataCallResponse);
        info!("deactivateDataCall: cid={}", cid);
        let (mp, removed) = {
            let mut shared = sharedmut!(&self);
            (shared.modem_proxy.clone(), shared.active_bearers.remove(&cid))
        };
        if let (Some(mp), Some(bearer)) = (mp, removed) {
            teardown_interface(&bearer.ifname);
            if let Ok(bp) = BearerProxy::builder(mp.inner().connection())
                .path(bearer.bearer_path.clone())
                .build()
                .await
            {
                let _ = bp.disconnect().await;
            }
            let _ = mp.delete_bearer(&bearer.bearer_path.as_ref()).await;
        }
        {
            let shared = shared!(&self);
            if let Some(ind) = &shared.indication {
                let list = shared.current_call_list();
                let _ = ind.dataCallListChanged(RadioIndicationType::UNSOLICITED, &list);
            }
        }
        okay!(&self, serial, deactivateDataCallResponse)
    }
    async fn getDataCallList(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getDataCallListResponse, &[]);
        let list = {
            let shared = shared!(&self);
            shared.current_call_list()
        };
        okay!(&self, serial, getDataCallListResponse, &list)
    }
    async fn getSlicingConfig(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getSlicingConfigResponse, &Default::default())
    }
    async fn releasePduSessionId(&self, serial: i32, _id: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, releasePduSessionIdResponse)
    }
    async fn responseAcknowledgement(&self) -> binder::Result<()> {
        Ok(())
    }
    async fn setDataAllowed(&self, serial: i32, allow: bool) -> binder::Result<()> {
        entry_check!(&self, serial, setDataAllowedResponse);
        info!("setDataAllowed: {}", allow);
        okay!(&self, serial, setDataAllowedResponse)
    }
    async fn setDataProfile(
        &self,
        serial: i32,
        profiles: &[DataProfileInfo],
    ) -> binder::Result<()> {
        entry_check!(&self, serial, setDataProfileResponse);
        info!("setDataProfile: {} profiles", profiles.len());
        okay!(&self, serial, setDataProfileResponse)
    }

    async fn setDataThrottling(
        &self,
        serial: i32,
        _data_throttling_action: DataThrottlingAction,
        _completion_duration_millis: i64,
    ) -> binder::Result<()> {
        entry_check!(&self, serial, setDataThrottlingResponse);
        okay!(&self, serial, setDataThrottlingResponse)
    }

    async fn setInitialAttachApn(
        &self,
        serial: i32,
        data_profile_info: Option<&DataProfileInfo>,
    ) -> binder::Result<()> {
        entry_check!(&self, serial, setInitialAttachApnResponse);
        info!("setInitialAttachApn: {:?}", data_profile_info.map(|p| &p.apn));
        okay!(&self, serial, setInitialAttachApnResponse)
    }

    async fn setupDataCall(
        &self,
        serial: i32,
        _access_network: AccessNetwork,
        data_profile_info: &DataProfileInfo,
        roaming_allowed: bool,
        _reason: DRR,
        _addresses: &[LinkAddress],
        _dnses: &[String],
        _pdu_session_id: i32,
        _slice_info: Option<&SliceInfo>,
        _match_all_rule_allowed: bool,
    ) -> binder::Result<()> {
        entry_check!(&self, serial, setupDataCallResponse, &Default::default());
        info!(
            "setupDataCall: apn='{}' protocol={:?} roaming={}",
            data_profile_info.apn, data_profile_info.protocol, roaming_allowed
        );

        let mp = {
            let shared = shared!(&self);
            shared.modem_proxy.clone()
        };
        let Some(mp) = mp else {
            let fail = SetupDataCallResult {
                cause: DataCallFailCause::ERROR_UNSPECIFIED,
                suggestedRetryTime: 5000,
                cid: -1,
                ..Default::default()
            };
            return okay!(&self, serial, setupDataCallResponse, &fail);
        };

        // MMBearerIpFamily: IPV4=1, IPV6=2, IPV4V6=3
        let ip_type: u32 = match data_profile_info.protocol {
            PdpProtocolType::IPV6 => 2,
            PdpProtocolType::IPV4V6 => 3,
            _ => 1,
        };
        let mut props: HashMap<&str, Value<'_>> = HashMap::new();
        props.insert("apn", Value::from(data_profile_info.apn.as_str()));
        props.insert("ip-type", Value::from(ip_type));
        props.insert("allow-roaming", Value::from(roaming_allowed));
        if !data_profile_info.user.is_empty() {
            props.insert("user", Value::from(data_profile_info.user.as_str()));
            props.insert("password", Value::from(data_profile_info.password.as_str()));
            // MMBearerAllowedAuth: NONE=2, PAP=4, CHAP=8
            let auth: u32 = match data_profile_info.authType {
                ApnAuthType::PAP_NO_CHAP => 4,
                ApnAuthType::NO_PAP_CHAP => 8,
                ApnAuthType::PAP_CHAP => 12,
                _ => 2,
            };
            props.insert("allowed-auth", Value::from(auth));
        }

        let bearer_path = match mp.create_bearer(props).await {
            Ok(p) => p,
            Err(e) => {
                error!("setupDataCall: create_bearer failed: {}", e);
                let fail = SetupDataCallResult {
                    cause: DataCallFailCause::ERROR_UNSPECIFIED,
                    suggestedRetryTime: 5000,
                    cid: -1,
                    ..Default::default()
                };
                return okay!(&self, serial, setupDataCallResponse, &fail);
            }
        };

        let bp = match BearerProxy::builder(mp.inner().connection())
            .path(bearer_path.clone())
            .build()
            .await
        {
            Ok(bp) => bp,
            Err(e) => {
                error!("setupDataCall: BearerProxy build failed: {}", e);
                let _ = mp.delete_bearer(&bearer_path.as_ref()).await;
                let fail = SetupDataCallResult {
                    cause: DataCallFailCause::ERROR_UNSPECIFIED,
                    suggestedRetryTime: 5000,
                    cid: -1,
                    ..Default::default()
                };
                return okay!(&self, serial, setupDataCallResponse, &fail);
            }
        };

        if let Err(e) = bp.connect().await {
            error!("setupDataCall: bearer.connect() failed: {}", e);
            let _ = mp.delete_bearer(&bearer_path.as_ref()).await;
            let fail = SetupDataCallResult {
                cause: DataCallFailCause::ERROR_UNSPECIFIED,
                suggestedRetryTime: 5000,
                cid: -1,
                ..Default::default()
            };
            return okay!(&self, serial, setupDataCallResponse, &fail);
        }

        let ifname = bp.interface().await.unwrap_or_else(|_| "wwan0".to_string());
        let ip4 = bp.ip4_config().await.unwrap_or_default();
        let ip6 = bp.ip6_config().await.unwrap_or_default();

        let mut addresses = Vec::new();
        let mut dnses = Vec::new();
        let mut gateways = Vec::new();
        let mut has_v4 = false;
        let mut has_v6 = false;
        let mut mtu_v4 = 1500i32;
        let mut mtu_v6 = 1500i32;

        if let Some(addr) = val_str(&ip4, "address") {
            let prefix = val_u32(&ip4, "prefix").unwrap_or(32);
            addresses.push((format!("{}/{}", addr, prefix), 0));
            has_v4 = true;
            if let Some(gw) = val_str(&ip4, "gateway") {
                gateways.push(gw);
            }
            for k in ["dns1", "dns2", "dns3"] {
                if let Some(d) = val_str(&ip4, k) {
                    dnses.push(d);
                }
            }
            if let Some(m) = val_u32(&ip4, "mtu") {
                mtu_v4 = m as i32;
            }
        }
        if let Some(addr) = val_str(&ip6, "address") {
            let prefix = val_u32(&ip6, "prefix").unwrap_or(64);
            addresses.push((format!("{}/{}", addr, prefix), 0));
            has_v6 = true;
            if let Some(gw) = val_str(&ip6, "gateway") {
                gateways.push(gw);
            }
            for k in ["dns1", "dns2", "dns3"] {
                if let Some(d) = val_str(&ip6, k) {
                    dnses.push(d);
                }
            }
            if let Some(m) = val_u32(&ip6, "mtu") {
                mtu_v6 = m as i32;
            }
        }

        let pdp_type = match (has_v4, has_v6) {
            (true, true) => PdpProtocolType::IPV4V6,
            (false, true) => PdpProtocolType::IPV6,
            _ => PdpProtocolType::IP,
        };
        configure_interface(&ifname, mtu_v4.min(mtu_v6), &addresses);
        let dnn = data_profile_info
            .trafficDescriptor
            .dnn
            .clone()
            .or_else(|| Some(data_profile_info.apn.clone()));

        let (result, list) = {
            let mut shared = sharedmut!(&self);
            let cid = shared.next_cid.max(1);
            shared.next_cid = cid + 1;
            let active = ActiveBearer {
                cid,
                bearer_path,
                ifname,
                pdp_type,
                addresses,
                dnses,
                gateways,
                mtu_v4,
                mtu_v6,
                dnn,
            };
            let result = active.to_result();
            shared.active_bearers.insert(cid, active);
            let list = shared.current_call_list();
            (result, list)
        };

        info!(
            "setupDataCall: CONNECTED cid={} ifname={} addrs={:?} gw={:?} dns={:?} mtu={}",
            result.cid, result.ifname, result.addresses, result.gateways, result.dnses, result.mtuV4
        );
        {
            let shared = shared!(&self);
            if let Some(ind) = &shared.indication {
                let _ = ind.dataCallListChanged(RadioIndicationType::UNSOLICITED, &list);
            }
        }
        okay!(&self, serial, setupDataCallResponse, &result)
    }

    async fn startHandover(&self, serial: i32, _call_id: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, startHandoverResponse)
    }

    async fn startKeepalive(
        &self,
        serial: i32,
        _keepalive: &KeepaliveRequest,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, startKeepaliveResponse, &Default::default())
    }

    async fn stopKeepalive(&self, serial: i32, _session_handle: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, stopKeepaliveResponse)
    }

    async fn setResponseFunctions(
        &self,
        radio_response: &binder::Strong<dyn IRadioDataResponse>,
        radio_indication: &binder::Strong<dyn IRadioDataIndication>,
    ) -> binder::Result<()> {
        info!("RadioData: setResponseFunctions");

        {
            let mut shared = sharedmut!(&self);
            shared.response = Some(radio_response.clone());
            shared.indication = Some(radio_indication.clone());
        }

        RadioDataShared::notify_framework(&self.shared)?;

        Ok(())
    }
}

declare_async_iradio!(RadioData, IRadioData, BnRadioData);
