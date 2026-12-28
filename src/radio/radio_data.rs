/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::mm_zbus::mm_bearer_proxy::BearerProxy;
use crate::mm_zbus::mm_modem_proxy::ModemProxy;
use crate::radio::ims_profile::{self, ImsProfile};
use crate::utils::error::Error;
use crate::utils::qmi;
use crate::utils::iradio::{
    declare_async_iradio, entry_check, not_implemented, okay, shared, sharedmut,
};
use android_hardware_radio::aidl::android::hardware::radio::AccessNetwork::AccessNetwork;
use android_hardware_radio::aidl::android::hardware::radio::RadioError::RadioError;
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
use log::{error, info, warn};
use std::collections::HashMap;
use std::sync::Arc;
use zbus::export::async_trait::async_trait;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

extern "C" {
    fn mm_radio_link(
        name: *const std::ffi::c_char,
        mtu: i32,
        ips: *const *const std::ffi::c_char,
        prefixes: *const i32,
        count: usize,
    ) -> i32;
}

const APN_TYPE_IMS: i32 = 1 << 6;

fn update_link(ifname: &str, mtu: i32, addresses: &[(String, i32)]) -> std::io::Result<i32> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};

    let invalid = || Error::from(ErrorKind::InvalidInput);
    let name = CString::new(ifname).map_err(|_| invalid())?;
    let mut ips = Vec::new();
    let mut prefixes = Vec::new();
    for (cidr, _) in addresses {
        let (ip, prefix) = cidr.split_once('/').ok_or_else(invalid)?;
        ips.push(CString::new(ip).map_err(|_| invalid())?);
        prefixes.push(prefix.parse::<i32>().map_err(|_| invalid())?);
    }
    let pointers: Vec<_> = ips.iter().map(|ip| ip.as_ptr()).collect();
    // The synchronous call borrows both arrays and their backing strings.
    let ret = unsafe {
        mm_radio_link(name.as_ptr(), mtu, pointers.as_ptr(), prefixes.as_ptr(), ips.len())
    };
    if ret < 0 {
        return Err(Error::from_raw_os_error(-ret));
    }
    Ok(ret)
}

fn configure_interface(ifname: &str, mtu: i32, addresses: &[(String, i32)]) -> Option<i32> {
    if addresses.is_empty() {
        warn!("No IP address for {}", ifname);
        return None;
    }
    match update_link(ifname, mtu.max(1280), addresses) {
        Ok(applied) => Some(applied),
        Err(e) => {
            warn!("Cannot configure {}: {}", ifname, e);
            None
        }
    }
}

fn teardown_interface(ifname: &str) {
    if let Err(e) = update_link(ifname, 0, &[]) {
        warn!("Cannot tear down {}: {}", ifname, e);
    }
}

struct ActiveBearer {
    cid: i32,
    bearer_path: OwnedObjectPath,
    ifname: String,
    pdp_type: PdpProtocolType,
    addresses: Vec<(String, i32)>, // (cidr, properties)
    dnses: Vec<String>,
    gateways: Vec<String>,
    pcscf: Vec<String>,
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
            pcscf: self.pcscf.clone(),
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

fn val_strs(map: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
    map.get(key).and_then(|v| Vec::<String>::try_from(v.clone()).ok()).unwrap_or_default()
}

async fn prepare_ims_profile(info: &DataProfileInfo) -> Option<i32> {
    if info.supportedApnTypesBitmap & APN_TYPE_IMS == 0 || info.apn.is_empty() {
        return None;
    }
    let profile = ImsProfile {
        apn: info.apn.clone(),
        pdp_type: match info.protocol {
            PdpProtocolType::IPV6 => ims_profile::PDP_IPV6,
            PdpProtocolType::IPV4V6 => ims_profile::PDP_IPV4V6,
            _ => ims_profile::PDP_IPV4,
        },
        user: info.user.clone(),
        password: info.password.clone(),
        auth: match info.authType {
            ApnAuthType::PAP_NO_CHAP => ims_profile::AUTH_PAP,
            ApnAuthType::NO_PAP_CHAP => ims_profile::AUTH_CHAP,
            ApnAuthType::PAP_CHAP => ims_profile::AUTH_PAP | ims_profile::AUTH_CHAP,
            _ => 0,
        },
    };
    match qmi::run(move || profile.prepare()).await {
        Ok(id) => Some(id),
        Err(e) => {
            e.log();
            None
        }
    }
}

#[derive(Default)]
pub struct RadioDataShared {
    modem_bound: bool,
    response: Option<binder::Strong<dyn IRadioDataResponse>>,
    indication: Option<binder::Strong<dyn IRadioDataIndication>>,

    modem_proxy: Option<ModemProxy<'static>>,
    active_bearers: HashMap<i32, ActiveBearer>,
    next_cid: i32,
    data_disallowed: bool,
    generation: u64,
}

#[derive(Default)]
pub struct RadioData {
    pub shared: Arc<RwLock<RadioDataShared>>,
}

impl RadioDataShared {
    fn remove_bearer(&mut self, cid: i32) -> Option<ActiveBearer> {
        let bearer = self.active_bearers.remove(&cid)?;
        if !self.active_bearers.values().any(|b| b.ifname == bearer.ifname) {
            teardown_interface(&bearer.ifname);
        }
        Some(bearer)
    }

    fn invalidate_bearers(&mut self) -> Vec<ActiveBearer> {
        self.generation = self.generation.wrapping_add(1);
        let mut interfaces = std::collections::HashSet::new();
        for bearer in self.active_bearers.values() {
            if interfaces.insert(&bearer.ifname) {
                teardown_interface(&bearer.ifname);
            }
        }
        self.active_bearers.drain().map(|(_, bearer)| bearer).collect()
    }

    fn accepts_setup(&self, generation: u64) -> bool {
        self.modem_bound && !self.data_disallowed && self.generation == generation
    }

    pub(crate) fn bind(
        shared_in: &Arc<RwLock<RadioDataShared>>,
        modem_proxy: &ModemProxy<'static>,
    ) -> Result<(), Error> {
        {
            let mut shared = block_on(shared_in.write());
            shared.invalidate_bearers();
            shared.modem_proxy = Some(modem_proxy.clone());
            shared.modem_bound = true;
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
            shared.invalidate_bearers();
            shared.modem_proxy = None;
            shared.modem_bound = false;
        }
        Self::notify_framework(shared_in)?;
        Ok(())
    }

    fn is_initialized(&self) -> bool {
        self.response.is_some() && self.indication.is_some() && self.modem_bound
    }

    async fn disconnect_bearers(
        modem_proxy: &Option<ModemProxy<'static>>,
        bearers: Vec<ActiveBearer>,
    ) {
        for bearer in bearers {
            if let Some(mp) = modem_proxy {
                if let Ok(bp) = BearerProxy::builder(mp.inner().connection())
                    .path(bearer.bearer_path.clone())
                    .build()
                    .await
                {
                    let _ = bp.disconnect().await;
                }
                let _ = mp.delete_bearer(&bearer.bearer_path.as_ref()).await;
            }
        }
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
        /* No entry_check: after a SIM switch the bearer is already
         * gone; teardown must not fail on the secondary frontend. */
        if shared!(&self).response.is_none() {
            return Err(binder::Status::from(binder::StatusCode::NO_INIT));
        }
        info!("deactivateDataCall: cid={}", cid);
        let (mp, removed) = {
            let mut shared = sharedmut!(&self);
            let removed = shared.remove_bearer(cid);
            (shared.modem_proxy.clone(), removed)
        };
        if let (Some(mp), Some(bearer)) = (mp, removed) {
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
        /* No entry_check: desired state, also called on the
         * secondary frontend and during reprobe. Dropping it there
         * lost setDataAllowed(true) after a SIM switch. */
        let (mp, bearers) = {
            let mut shared = sharedmut!(&self);
            if shared.response.is_none() {
                return Err(binder::Status::from(binder::StatusCode::NO_INIT));
            }
            shared.data_disallowed = !allow;
            let bearers = if allow {
                Vec::new()
            } else {
                shared.invalidate_bearers()
            };
            (shared.modem_proxy.clone(), bearers)
        };
        if !bearers.is_empty() {
            info!("setDataAllowed(false): tearing down {} bearer(s)", bearers.len());
            RadioDataShared::disconnect_bearers(&mp, bearers).await;
            let shared = shared!(&self);
            if let Some(ind) = &shared.indication {
                let list = shared.current_call_list();
                let _ = ind.dataCallListChanged(RadioIndicationType::UNSOLICITED, &list);
            }
        }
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
        /* No entry_check: its default result (cause NONE, cid 0) is
         * not retried by Android. Report a retryable failure. */
        let (mp, generation) = {
            let shared = shared!(&self);
            if shared.response.is_none() {
                return Err(binder::Status::from(binder::StatusCode::NO_INIT));
            }
            if shared.data_disallowed {
                let fail = SetupDataCallResult {
                    cause: DataCallFailCause::ERROR_UNSPECIFIED,
                    suggestedRetryTime: -1,
                    cid: -1,
                    ..Default::default()
                };
                drop(shared);
                return crate::utils::iradio::resp_err!(
                    &self, serial, RadioError::INVALID_STATE,
                    setupDataCallResponse, &fail
                );
            }
            if !shared.modem_bound || shared.modem_proxy.is_none() {
                let fail = SetupDataCallResult {
                    cause: DataCallFailCause::ERROR_UNSPECIFIED,
                    suggestedRetryTime: 5000,
                    cid: -1,
                    ..Default::default()
                };
                drop(shared);
                return okay!(&self, serial, setupDataCallResponse, &fail);
            }
            (shared.modem_proxy.clone(), shared.generation)
        };
        info!(
            "setupDataCall: apn='{}' protocol={:?} roaming={}",
            data_profile_info.apn, data_profile_info.protocol, roaming_allowed
        );

        let Some(mp) = mp else {
            let fail = SetupDataCallResult {
                cause: DataCallFailCause::ERROR_UNSPECIFIED,
                suggestedRetryTime: 5000,
                cid: -1,
                ..Default::default()
            };
            return okay!(&self, serial, setupDataCallResponse, &fail);
        };

        // MMBearerIpFamily is a bitmask: IPV4=1<<0, IPV6=1<<1, IPV4V6=1<<2
        let ip_type: u32 = match data_profile_info.protocol {
            PdpProtocolType::IPV6 => 2,
            PdpProtocolType::IPV4V6 => 4,
            _ => 1,
        };
        let mut props: HashMap<&str, Value<'_>> = HashMap::new();
        if !data_profile_info.apn.is_empty() {
            props.insert("apn", Value::from(data_profile_info.apn.as_str()));
        }
        props.insert("ip-type", Value::from(ip_type));
        props.insert("allow-roaming", Value::from(roaming_allowed));
        if !data_profile_info.user.is_empty() {
            props.insert("user", Value::from(data_profile_info.user.as_str()));
        }
        if !data_profile_info.password.is_empty() {
            props.insert("password", Value::from(data_profile_info.password.as_str()));
        }
        // MMBearerAllowedAuth is a bitmask: NONE=1<<0, PAP=1<<1, CHAP=1<<2.
        // The old values (PAP=4, CHAP=8) asked for CHAP/MS-CHAP instead.
        let auth: u32 = match data_profile_info.authType {
            ApnAuthType::PAP_NO_CHAP => 2,
            ApnAuthType::NO_PAP_CHAP => 4,
            ApnAuthType::PAP_CHAP => 6,
            _ => 1,
        };
        props.insert("allowed-auth", Value::from(auth));
        if let Some(id) = prepare_ims_profile(data_profile_info).await {
            info!("setupDataCall: using IMS profile {}", id);
            props.insert("profile-id", Value::from(id));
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
        let mut pcscf = val_strs(&ip6, "pcscf");
        pcscf.extend(val_strs(&ip4, "pcscf"));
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
        let dnn = data_profile_info
            .trafficDescriptor
            .dnn
            .clone()
            .or_else(|| Some(data_profile_info.apn.clone()));

        let inserted = {
            let mut shared = sharedmut!(&self);
            /* Binding may have moved to the other SIM while
             * create_bearer/connect were in flight. */
            let applied = shared.accepts_setup(generation)
                .then(|| configure_interface(&ifname, mtu_v4.min(mtu_v6), &addresses))
                .flatten();
            if let Some(mtu) = applied {
                mtu_v4 = mtu_v4.min(mtu);
                mtu_v6 = mtu_v6.min(mtu);
                let cid = shared.next_cid.max(1);
                shared.next_cid = cid + 1;
                let active = ActiveBearer {
                    cid,
                    bearer_path: bearer_path.clone(),
                    ifname: ifname.clone(),
                    pdp_type,
                    addresses: addresses.clone(),
                    dnses: dnses.clone(),
                    gateways: gateways.clone(),
                    pcscf: pcscf.clone(),
                    mtu_v4,
                    mtu_v6,
                    dnn: dnn.clone(),
                };
                let result = active.to_result();
                shared.active_bearers.insert(cid, active);
                let list = shared.current_call_list();
                Some((result, list))
            } else {
                None
            }
        };
        let Some((result, list)) = inserted else {
            warn!("setupDataCall: setup failed or binding changed, dropping bearer");
            let bearer = ActiveBearer {
                cid: -1,
                bearer_path,
                ifname,
                pdp_type,
                addresses,
                dnses,
                gateways,
                pcscf,
                mtu_v4,
                mtu_v6,
                dnn,
            };
            RadioDataShared::disconnect_bearers(&Some(mp), vec![bearer]).await;
            let fail = SetupDataCallResult {
                cause: DataCallFailCause::ERROR_UNSPECIFIED,
                suggestedRetryTime: 5000,
                cid: -1,
                ..Default::default()
            };
            return okay!(&self, serial, setupDataCallResponse, &fail);
        };

        info!(
            "setupDataCall: CONNECTED cid={} ifname={} addrs={:?} gw={:?} dns={:?} pcscf={:?} mtu={}",
            result.cid,
            result.ifname,
            result.addresses,
            result.gateways,
            result.dnses,
            result.pcscf,
            result.mtuV4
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
