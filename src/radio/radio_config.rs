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
use crate::mm_zbus::consts::mm_modem_state;
use crate::mm_zbus::mm_modem_proxy::ModemProxy;
use tokio::sync::{watch, Mutex, RwLock};
use binder::{BinderFeatures, Strong};
use log::info;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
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

#[derive(Clone)]
pub struct RadioConfig {
    shared: Arc<RwLock<RadioConfigShared>>,
    binding: watch::Sender<Option<(usize, ModemProxy<'static>)>>,
    switching: Arc<Mutex<()>>,
    desired_slot: watch::Sender<Option<usize>>,
    restore_pending: Arc<AtomicBool>,
}

impl Default for RadioConfig {
    fn default() -> Self {
        Self {
            shared: Default::default(),
            binding: watch::channel(None).0,
            switching: Default::default(),
            desired_slot: watch::channel(None).0,
            restore_pending: Default::default(),
        }
    }
}

impl RadioConfig {
    pub(crate) fn bind_data_slot(&self, slot: usize, modem: ModemProxy<'static>) {
        self.binding.send_replace(Some((slot, modem)));
        /* Reprobe makes ModemManager pick its default primary slot and
         * Android does not repeat setPreferredDataModem: restore it. */
        let desired = *self.desired_slot.borrow();
        if let Some(desired) = desired {
            if desired != slot
                && !self.restore_pending.swap(true, Ordering::SeqCst)
            {
                let config = self.clone();
                crate::utils::binder_async::spawn(async move {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        config.select_data_slot(desired),
                    )
                    .await;
                    config.restore_pending.store(false, Ordering::SeqCst);
                });
            }
        }
    }

    pub(crate) fn unbind_data_slot(&self, path: &str) {
        self.binding.send_if_modified(|binding| {
            if binding.as_ref().is_some_and(|(_, mp)| mp.inner().path().as_str() == path) {
                *binding = None;
                return true;
            }
            false
        });
    }

    fn wants_slot(&self, slot: usize) -> bool {
        *self.desired_slot.borrow() == Some(slot)
    }

    async fn select_data_slot(&self, slot: usize) -> bool {
        use futures::FutureExt;

        let mut desired = self.desired_slot.subscribe();
        if *desired.borrow() != Some(slot) {
            return false;
        }
        futures::select_biased! {
            _ = desired.changed().fuse() => false,
            selected = self.switch_data_slot(slot).fuse() => selected,
        }
    }

    async fn switch_data_slot(&self, slot: usize) -> bool {
        let _guard = self.switching.lock().await;
        let mut binding = self.binding.subscribe();
        let mut attempts = 0;
        loop {
            let current = {
                let Ok(state) = binding.wait_for(|state| state.is_some()).await else {
                    return false;
                };
                (*state).clone()
            };
            let Some((active, modem)) = current else {
                continue;
            };
            if !self.wants_slot(slot) {
                return false;
            }
            if active == slot {
                let state = modem.state().await;
                if binding.has_changed().unwrap_or(true) {
                    continue;
                }
                return self.wants_slot(slot) && state.is_ok_and(|s| s > mm_modem_state::FAILED);
            }
            if attempts >= 2 {
                return false;
            }
            let modem_path = modem.inner().path().to_string();
            let slots = match modem.sim_slots().await {
                Ok(slots) => slots,
                Err(_) => {
                    /* Modem went away mid-check: wait for the next
                     * binding instead of failing the switch. */
                    if binding.borrow().as_ref().is_some_and(|(index, mp)| {
                        *index == active && mp.inner().path().as_str() == modem_path
                    }) {
                        return false;
                    }
                    continue;
                }
            };
            /* Rebound meanwhile? Re-evaluate from scratch. */
            if !binding.borrow().as_ref().is_some_and(|(index, mp)| {
                *index == active && mp.inner().path().as_str() == modem_path
            }) {
                continue;
            }
            if !self.wants_slot(slot) || !slots.get(slot).is_some_and(|path| path.as_str() != "/") {
                return false;
            }
            attempts += 1;
            if let Err(e) = modem.set_primary_sim_slot((slot + 1) as u32).await {
                log::warn!("Failed to select data slot {}: {:?}", slot + 1, e);
                if binding.borrow().as_ref().is_some_and(|(index, mp)| {
                    *index == active && mp.inner().path().as_str() == modem_path
                }) {
                    return false;
                }
                continue;
            }
            if binding.changed().await.is_err() {
                return false;
            }
        }
    }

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
        entry_check!(&self, serial, setPreferredDataModemResponse);
        if modem_id < 0 || modem_id > 1 || (modem_id == 1 && !is_dsds()) {
            return invalid_arg!(&self, serial, setPreferredDataModemResponse);
        }
        self.desired_slot.send_if_modified(|desired| {
            let next = Some(modem_id as usize);
            if *desired == next {
                return false;
            }
            *desired = next;
            true
        });
        let config = self.clone();
        let response = resp!(&self).clone();
        crate::utils::binder_async::spawn(async move {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                config.select_data_slot(modem_id as usize),
            )
            .await;
            let error = if matches!(result, Ok(true)) {
                RadioError::NONE
            } else {
                RadioError::RADIO_NOT_AVAILABLE
            };
            if let Err(e) = response.setPreferredDataModemResponse(&respond(serial, error)) {
                log::warn!("Failed to report data slot selection: {:?}", e);
            }
        });
        Ok(())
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
            cardState: if shared.slot_iccids[0].is_some() { STATE_PRESENT } else { STATE_ABSENT },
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
