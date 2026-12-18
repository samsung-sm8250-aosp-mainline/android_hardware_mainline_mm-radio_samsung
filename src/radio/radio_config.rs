/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::utils::{
    iradio::{
        declare_async_iradio, entry_check, invalid_arg, not_implemented, okay, resp, resp_ok,
        shared, sharedmut,
    },
    sysprop::is_dsds,
};
use android_hardware_radio::aidl::android::hardware::radio::RadioIndicationType::*;
use android_hardware_radio_config::aidl::android::hardware::radio::config::{
    IRadioConfig::*, IRadioConfigIndication::*, IRadioConfigResponse::*, PhoneCapability::*,
    SimPortInfo::*, SimSlotStatus::*, SlotPortMapping::*,
};
use android_hardware_radio_sim::aidl::android::hardware::radio::sim::CardStatus::{
    STATE_ABSENT, STATE_PRESENT,
};
use tokio::sync::RwLock;
use binder::{BinderFeatures, Strong};
use log::info;
use std::sync::Arc;
use zbus::export::async_trait::async_trait;

#[derive(Default)]
pub struct RadioConfigShared {
    /* modem_bound is used here only for unification of macros. Should be always true! */
    pub modem_bound: bool,
    response: Option<binder::Strong<dyn IRadioConfigResponse>>,
    indication: Option<binder::Strong<dyn IRadioConfigIndication>>,

    slot_status: Vec<SimSlotStatus>,
    slot_iccids: [Option<String>; 2],
    slot_mapping: Vec<SlotPortMapping>,
}

#[derive(Clone, Default)]
pub struct RadioConfig {
    shared: Arc<RwLock<RadioConfigShared>>,
}

impl RadioConfig {
    pub(crate) fn set_card(&self, slot_index: usize, iccid: Option<String>, definitive: bool) {
        let mut shared = crate::utils::binder_async::block_on(self.shared.write());
        if iccid.is_none() && !definitive {
            /* Modem reprobe/unbind is transient: keep the last known card
             * present instead of flapping to ABSENT, which Android treats
             * as physical SIM removal. A later definitive bind with no
             * card still clears it. */
            if shared.slot_iccids.get(slot_index).is_some_and(|i| i.is_some()) {
                return;
            }
        }
        if let Some(stored) = shared.slot_iccids.get_mut(slot_index) {
            *stored = iccid.clone();
        }
        if let Some(slot) = shared.slot_status.get_mut(slot_index) {
            slot.cardState = if iccid.is_some() { STATE_PRESENT } else { STATE_ABSENT };
            slot.portInfo[0].iccId = iccid.unwrap_or_default();
            let indication = shared.indication.clone();
            let slots = shared.slot_status.clone();
            drop(shared);
            if let Some(ind) = indication {
                let _ = ind.simSlotsStatusChanged(RadioIndicationType::UNSOLICITED, &slots);
            }
        }
    }
}

#[async_trait]
impl IRadioConfigAsyncServer for RadioConfig {
    async fn getSimSlotsStatus(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getSimSlotsStatusResponse, Default::default());
        let slot_status = shared!(&self).slot_status.clone();
        okay!(&self, serial, getSimSlotsStatusResponse, &slot_status)
    }
    async fn setSimSlotsMapping(
        &self,
        serial: i32,
        smap: &[SlotPortMapping],
    ) -> binder::Result<()> {
        entry_check!(&self, serial, setSimSlotsMappingResponse);
        sharedmut!(&self).slot_mapping = smap.to_vec();
        okay!(&self, serial, setSimSlotsMappingResponse)
    }
    async fn getHalDeviceCapabilities(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getHalDeviceCapabilitiesResponse, false);
        resp!(&self).getHalDeviceCapabilitiesResponse(&resp_ok(serial), true)
    }
    async fn getNumOfLiveModems(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getNumOfLiveModemsResponse, 0);
        resp!(&self).getNumOfLiveModemsResponse(&resp_ok(serial), if is_dsds() { 2 } else { 1 })
    }
    async fn getPhoneCapability(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getPhoneCapabilityResponse, &Default::default());
        let pc = PhoneCapability {
            isInternetLingeringSupported: false,
            maxActiveData: 1,
            maxActiveInternetData: 1,
            maxActiveVoice: 1,
            logicalModemIds: if is_dsds() { vec![0, 1] } else { vec![0] },
        };
        resp!(&self).getPhoneCapabilityResponse(&resp_ok(serial), &pc)
    }
    async fn getSimultaneousCallingSupport(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getSimultaneousCallingSupportResponse, &[])
    }
    async fn setNumOfLiveModems(&self, serial: i32, _num_of_live_modems: i8) -> binder::Result<()> {
        not_implemented!(&self, serial, setNumOfLiveModemsResponse)
    }
    async fn setPreferredDataModem(&self, serial: i32, modem_id: i8) -> binder::Result<()> {
        if modem_id < 0 {
            return invalid_arg!(&self, serial, setPreferredDataModemResponse);
        }
        entry_check!(&self, serial, setPreferredDataModemResponse);
        info!("setPreferredDataModem: modem = {}", modem_id);
        okay!(&self, serial, setPreferredDataModemResponse)
    }
    async fn setResponseFunctions(
        &self,
        radio_response: &binder::Strong<dyn IRadioConfigResponse>,
        radio_indication: &binder::Strong<dyn IRadioConfigIndication>,
    ) -> binder::Result<()> {
        info!("RadioConfig::setResponseFunctions");
        let mut shared = sharedmut!(&self);
        shared.response = Some(radio_response.clone());
        shared.indication = Some(radio_indication.clone());
        shared.modem_bound = true; /* for compatibility */
        let mut slots = vec![SimSlotStatus {
            cardState: STATE_PRESENT,
            portInfo: vec![SimPortInfo {
                iccId: shared.slot_iccids[0].clone().unwrap_or_default(),
                logicalSlotId: 0,
                portActive: true,
            }],
            ..Default::default()
        }];
        if is_dsds() {
            slots.push(SimSlotStatus {
                cardState: if shared.slot_iccids[1].is_some() { STATE_PRESENT } else { STATE_ABSENT },
                portInfo: vec![SimPortInfo {
                    iccId: shared.slot_iccids[1].clone().unwrap_or_default(),
                    logicalSlotId: 1,
                    portActive: true,
                }],
                ..Default::default()
            });
        }
        shared.slot_status = slots;
        radio_indication
            .simSlotsStatusChanged(RadioIndicationType::UNSOLICITED, &shared.slot_status)?;

        Ok(())
    }
}

declare_async_iradio!(RadioConfig, IRadioConfig, BnRadioConfig);
