/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::{
    mm_zbus::{mm_modem_proxy::ModemProxy, mm_sim_proxy::SimProxy},
    utils::{
        error::Error,
        iradio::{
            declare_async_iradio, def, entry_check, invalid_arg, not_implemented, okay, resp_err,
            shared, sharedmut,
        },
        qmi,
    },
};
use android_hardware_radio::aidl::android::hardware::radio::{
    RadioError::RadioError, RadioIndicationType::RadioIndicationType,
};
use android_hardware_radio_config::aidl::android::hardware::radio::config::SlotPortMapping::SlotPortMapping;
use android_hardware_radio_sim::aidl::android::hardware::radio::sim::{
    AppStatus::*, CardPowerState::*, CardStatus::*, CarrierRestrictions::*,
    CdmaSubscriptionSource::*, IRadioSim::*, IRadioSimIndication::*, IRadioSimResponse::*,
    IccIo::*, IccIoResult::*, ImsiEncryptionInfo::*, PersoSubstate::*, PhonebookRecordInfo::*,
    PinState::*, SelectUiccSub::*, SimApdu::*, SimLockMultiSimPolicy::*, SimRefreshResult::*,
};

use crate::utils::binder_async::{block_on, spawn};
use futures::StreamExt;
use tokio::{sync::RwLock, task::AbortHandle, time::sleep};
use base64::prelude::{Engine, BASE64_STANDARD};
use binder::{BinderFeatures, Strong};
use log::info;
use std::{sync::Arc, time::Duration};
use zbus::export::async_trait::async_trait;

use super::{fake_icc_profile, radio_config::RadioConfig, sim_auth, sim_identity};

const SECONDARY_IMSI_ATTEMPTS: usize = 10;
const SECONDARY_IMSI_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct RadioSimShared {
    modem_bound: bool,
    slot_index: i32,
    response: Option<binder::Strong<dyn IRadioSimResponse>>,
    indication: Option<binder::Strong<dyn IRadioSimIndication>>,

    modem_proxy: Option<ModemProxy<'static>>,
    sim_proxy: Option<SimProxy<'static>>,
    secondary_iccid: Option<String>,
    secondary_imsi: Option<String>,
    /* ICCID and IMSI of the last SIM in this slot. A switch of the primary
     * slot turns the other slot off, so they cannot be read again then. */
    last_identity: Option<(String, String)>,
    secondary_watch: Option<AbortHandle>,

    uiccapp_enabled: bool,
    card_power_state: CardPowerState,
    channel: i32,
}

#[derive(Default)]
pub struct RadioSim {
    pub shared: Arc<RwLock<RadioSimShared>>,
}

impl RadioSim {
    pub fn new(slot_index: usize) -> Self {
        Self {
            shared: Arc::new(RwLock::new(RadioSimShared {
                slot_index: slot_index as i32,
                ..Default::default()
            })),
        }
    }
}

struct SecondaryCard {
    sim_proxy: Option<SimProxy<'static>>,
    iccid: Option<String>,
    definitive_absent: bool,
}

impl SecondaryCard {
    fn missing(definitive_absent: bool) -> Self {
        Self { sim_proxy: None, iccid: None, definitive_absent }
    }

    async fn read(modem: &ModemProxy<'static>, slot: usize) -> Self {
        let Ok(slots) = modem.sim_slots().await else {
            return Self::missing(false);
        };
        let Some(path) = slots.get(slot) else {
            return Self::missing(false);
        };
        if path.as_str() == "/" {
            return Self::missing(slots.len() == 2 && slots.iter().any(|p| p.as_str() != "/"));
        }
        if modem.sim().await.is_ok_and(|primary| primary == *path) {
            return Self::missing(false);
        }
        let Ok(sim) =
            SimProxy::builder(modem.inner().connection()).path(path.clone()).build().await
        else {
            return Self::missing(false);
        };
        let iccid = sim.sim_identifier().await.ok().filter(|id| !id.is_empty());
        Self { sim_proxy: Some(sim), iccid, definitive_absent: false }
    }
}

impl RadioSimShared {
    pub(crate) fn bind(
        shared_in: &Arc<RwLock<RadioSimShared>>,
        modem_proxy: &ModemProxy<'static>,
    ) -> Result<Option<String>, Error> {
        /* Setup shared structure */
        let was_secondary = {
            let mut shared = block_on(shared_in.write());
            shared.modem_bound = true;
            shared.modem_proxy = Some(modem_proxy.clone());
            shared.secondary_imsi = None;
            let was_secondary = shared.secondary_iccid.take().is_some();
            let conn = modem_proxy.inner().connection();
            let sim_path = block_on(modem_proxy.sim());
            if let Ok(sim_path) = sim_path {
                if sim_path.as_str() != "/" {
                    shared.sim_proxy =
                        Some(block_on(SimProxy::builder(conn).path(sim_path).build())?);
                }
            }
            was_secondary
        };
        let iccid = {
            let shared = block_on(shared_in.read());
            shared.notify_framework()?;
            if was_secondary {
                shared.notify_msisdn_refresh()?;
            }
            shared.sim_proxy.clone()
        };
        let iccid = iccid.and_then(|sim| {
            block_on(sim.sim_identifier()).ok().filter(|id| !id.is_empty())
        });
        Ok(iccid)
    }

    pub(crate) fn bind_secondary(
        shared_in: &Arc<RwLock<RadioSimShared>>,
        modem: &ModemProxy<'static>,
        config: &RadioConfig,
    ) -> Result<Option<String>, Error> {
        let slot = block_on(shared_in.read()).slot_index as usize;
        let card = block_on(SecondaryCard::read(modem, slot));
        let mut shared = block_on(shared_in.write());
        shared.modem_bound = true;
        shared.modem_proxy = None;
        shared.set_secondary(card);
        shared.notify_framework()?;
        let watch = Self::watch_secondary(shared_in.clone(), modem.clone(), config.clone());
        let watch = spawn(async move { watch.await.unwrap_or_else(|e| e.log()) });
        shared.secondary_watch = Some(watch.abort_handle());
        Ok(shared.secondary_iccid.clone())
    }

    fn is_secondary(&self) -> bool {
        self.modem_bound && self.modem_proxy.is_none()
    }

    fn set_secondary(&mut self, card: SecondaryCard) {
        self.sim_proxy = card.sim_proxy;
        /* Slot status can be incomplete while the modem is still
         * being discovered; only a definitive empty slot clears the
         * last known secondary card. */
        if (card.iccid.is_none() && !card.definitive_absent) || card.iccid == self.secondary_iccid {
            return;
        }
        self.secondary_imsi = self
            .last_identity
            .as_ref()
            .filter(|(iccid, _)| Some(iccid) == card.iccid.as_ref())
            .map(|(_, imsi)| imsi.clone());
        self.secondary_iccid = card.iccid;
    }

    /* Keeps the secondary card up to date until the slot is unbound.
     * Android only adds a SIM that is ready, and a ready SIM has an IMSI.
     * ModemManager does not read it from a secondary slot. */
    async fn watch_secondary(
        shared_in: Arc<RwLock<RadioSimShared>>,
        modem: ModemProxy<'static>,
        config: RadioConfig,
    ) -> Result<(), Error> {
        let slot = shared_in.read().await.slot_index as usize;
        let mut slots = modem.receive_sim_slots_changed().await;
        /* The first item is the current value */
        while slots.next().await.is_some() {
            let card = SecondaryCard::read(&modem, slot).await;
            let (iccid, known) = {
                let mut shared = shared_in.write().await;
                if !shared.is_secondary() {
                    return Ok(());
                }
                let before = (shared.secondary_iccid.clone(), shared.sim_proxy.is_some());
                shared.set_secondary(card);
                let after = (shared.secondary_iccid.clone(), shared.sim_proxy.is_some());
                if after != before {
                    info!("The card in the secondary slot changed");
                    config.set_card(slot, after.0.clone(), true);
                    shared.notify_framework()?;
                }
                (after.0, shared.secondary_imsi.is_some())
            };
            let Some(iccid) = iccid.filter(|_| !known) else {
                continue;
            };
            let Some(imsi) = Self::read_secondary_imsi(&iccid).await else {
                continue;
            };
            let mut shared = shared_in.write().await;
            if shared.is_secondary() && shared.secondary_iccid.as_ref() == Some(&iccid) {
                shared.last_identity = Some((iccid, imsi.clone()));
                shared.secondary_imsi = Some(imsi);
                shared.notify_framework()?;
            }
        }
        Ok(())
    }

    /* The modem can still be starting the card */
    async fn read_secondary_imsi(iccid: &str) -> Option<String> {
        for attempt in 0..SECONDARY_IMSI_ATTEMPTS {
            if attempt > 0 {
                sleep(SECONDARY_IMSI_INTERVAL).await;
            }
            let iccid = iccid.to_string();
            match qmi::run(move || sim_identity::read_imsi(&iccid)).await {
                Ok(imsi) => return Some(imsi),
                Err(e) => e.log(),
            }
        }
        None
    }

    pub(crate) fn unbind(shared_in: &Arc<RwLock<RadioSimShared>>) -> Result<(), Error> {
        {
            let mut shared = block_on(shared_in.write());
            shared.modem_proxy = None;
            shared.sim_proxy = None;
            shared.modem_bound = false;
            if let Some(watch) = shared.secondary_watch.take() {
                watch.abort();
            }
            /* Keep secondary_iccid across reprobe: clearing it here
             * flaps the slot to ABSENT and Android reports the SIM as
             * removed. bind_secondary clears it on a definitive
             * empty slot. */
        }
        let shared = block_on(shared_in.read());
        if shared.secondary_iccid.is_none() {
            shared.notify_framework()?;
        }
        Ok(())
    }

    fn is_initialized(&self) -> bool {
        self.response.is_some() && self.indication.is_some() && self.modem_bound
    }

    fn notify_framework(&self) -> Result<(), Error> {
        if !self.is_initialized() {
            return Ok(());
        }
        let ind = self.indication.as_ref().ok_or(Error::noneopt())?;
        ind.simStatusChanged(RadioIndicationType::UNSOLICITED)?;
        ind.subscriptionStatusChanged(RadioIndicationType::UNSOLICITED, true)?;
        Ok(())
    }

    /* READY->READY does not refetch SIM records; file-update does. */
    fn notify_msisdn_refresh(&self) -> Result<(), Error> {
        if !self.is_initialized() {
            return Ok(());
        }
        let ind = self.indication.as_ref().ok_or(Error::noneopt())?;
        ind.simRefresh(
            RadioIndicationType::UNSOLICITED,
            &SimRefreshResult {
                r#type: TYPE_SIM_FILE_UPDATE,
                efId: fake_icc_profile::EF_MSISDN,
                aid: String::new(),
            },
        )?;
        Ok(())
    }
}

#[async_trait]
impl IRadioSimAsyncServer for RadioSim {
    async fn areUiccApplicationsEnabled(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, areUiccApplicationsEnabledResponse, false);
        okay!(&self, serial, areUiccApplicationsEnabledResponse, shared!(&self).uiccapp_enabled)
    }
    async fn changeIccPin2ForApp(
        &self,
        serial: i32,
        _old_pin2: &str,
        _new_pin2: &str,
        _aid: &str,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, changeIccPin2ForAppResponse, 0)
    }
    async fn changeIccPinForApp(
        &self,
        serial: i32,
        _old_pin: &str,
        _new_pin: &str,
        _aid: &str,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, changeIccPinForAppResponse, 0)
    }
    async fn enableUiccApplications(&self, serial: i32, enable: bool) -> binder::Result<()> {
        entry_check!(&self, serial, enableUiccApplicationsResponse);
        sharedmut!(&self).uiccapp_enabled = enable;
        okay!(&self, serial, enableUiccApplicationsResponse)
    }
    async fn getAllowedCarriers(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getAllowedCarriersResponse, &def(), def())
    }
    async fn getCdmaSubscription(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getCdmaSubscriptionResponse, "", def(), def(), def(), def())
    }
    async fn getCdmaSubscriptionSource(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getCdmaSubscriptionSourceResponse, def());
        okay!(&self, serial, getCdmaSubscriptionSourceResponse, CdmaSubscriptionSource::RUIM_SIM)
    }
    async fn getFacilityLockForApp(
        &self,
        serial: i32,
        _facility: &str,
        _password: &str,
        _service_class: i32,
        _app_id: &str,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, getFacilityLockForAppResponse, 0)
    }
    async fn getIccCardStatus(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getIccCardStatusResponse, &def());

        let cs: Result<CardStatus, Error> = async {
            let shared = shared!(&self);
            let slot_map = SlotPortMapping { physicalSlotId: shared.slot_index, portId: 0 };
            /* There is no SIM object for an empty slot, nor for a known
             * secondary card whose slot could not be read yet */
            let Some(sim_proxy) = shared.sim_proxy.as_ref() else {
                if shared.secondary_iccid.is_some() {
                    return Err(Error::new("The secondary SIM is not available yet"));
                }
                return Ok(CardStatus {
                    cardState: STATE_ABSENT,
                    universalPinState: PinState::UNKNOWN,
                    gsmUmtsSubscriptionAppIndex: -1,
                    cdmaSubscriptionAppIndex: -1,
                    imsSubscriptionAppIndex: -1,
                    slotMap: slot_map,
                    ..Default::default()
                });
            };
            let unlock_req = if let Some(mp) = &shared.modem_proxy {
                mp.unlock_required().await.unwrap_or(1)
            } else {
                1
            };
            // MMModemLock: 1 = NONE, 2 = SIM_PIN, 3 = SIM_PIN2, 4 = SIM_PUK
            let (app_state, pin1_state) = match unlock_req {
                2 => (APP_STATE_PIN, PinState::ENABLED_NOT_VERIFIED),
                4 => (APP_STATE_PUK, PinState::ENABLED_BLOCKED),
                _ => {
                    let imsi = match &shared.secondary_imsi {
                        Some(imsi) => imsi.clone(),
                        None => sim_proxy.imsi().await.unwrap_or_default(),
                    };
                    if imsi.is_empty() {
                        (APP_STATE_DETECTED, PinState::ENABLED_VERIFIED)
                    } else {
                        (APP_STATE_READY, PinState::ENABLED_VERIFIED)
                    }
                }
            };
            let active = sim_proxy.active().await.unwrap_or(false)
                || shared.secondary_iccid.is_some();
            Ok(CardStatus {
                cardState: if active { STATE_PRESENT } else { STATE_ABSENT },
                universalPinState: PinState::UNKNOWN,
                applications: if active && shared.card_power_state == CardPowerState::POWER_UP {
                    vec![AppStatus {
                        appType: APP_TYPE_USIM,
                        appState: app_state,
                        pin1: pin1_state,
                        pin2: PinState::UNKNOWN,
                        ..Default::default()
                    }]
                } else {
                    vec![]
                },
                gsmUmtsSubscriptionAppIndex: if active { 0 } else { -1 },
                cdmaSubscriptionAppIndex: -1,
                imsSubscriptionAppIndex: -1,
                iccid: sim_proxy.sim_identifier().await?.to_string(),
                eid: sim_proxy.eid().await?,
                slotMap: slot_map,
                ..Default::default()
            })
        }.await;
        match cs {
            Ok(cs) => okay!(&self, serial, getIccCardStatusResponse, &cs),
            Err(e) => {
                e.log();
                resp_err!(&self, serial, RadioError::INTERNAL_ERR, getIccCardStatusResponse, &def())
            }
        }
    }
    async fn getImsiForApp(&self, serial: i32, _aid: &str) -> binder::Result<()> {
        entry_check!(&self, serial, getImsiForAppResponse, "");
        let identity: Result<(String, String), Error> = async {
            let shared = shared!(&self);
            let sim_proxy = shared.sim_proxy.as_ref().ok_or(Error::noneopt())?;
            let imsi = match &shared.secondary_imsi {
                Some(imsi) => imsi.clone(),
                None => sim_proxy.imsi().await?,
            };
            Ok((sim_proxy.sim_identifier().await.unwrap_or_default(), imsi))
        }
        .await;
        match identity {
            Ok((iccid, imsi)) => {
                if !iccid.is_empty() && !imsi.is_empty() {
                    sharedmut!(&self).last_identity = Some((iccid, imsi.clone()));
                }
                okay!(&self, serial, getImsiForAppResponse, imsi.as_str())
            }
            Err(e) => {
                e.log();
                resp_err!(&self, serial, RadioError::INTERNAL_ERR, getImsiForAppResponse, "")
            }
        }
    }
    async fn getSimPhonebookCapacity(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getSimPhonebookCapacityResponse, &def())
    }
    async fn getSimPhonebookRecords(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getSimPhonebookRecordsResponse)
    }
    async fn iccCloseLogicalChannel(&self, serial: i32, channel_id: i32) -> binder::Result<()> {
        if channel_id <= 0 {
            return invalid_arg!(&self, serial, iccCloseLogicalChannelResponse);
        }
        entry_check!(&self, serial, iccCloseLogicalChannelResponse);
        okay!(&self, serial, iccCloseLogicalChannelResponse)
    }

    async fn iccIoForApp(&self, serial: i32, icc_io: &IccIo) -> binder::Result<()> {
        entry_check!(&self, serial, iccIoForAppResponse, &def());
        /* Primary only: secondary must not report active SIM's number. */
        let modem_proxy = {
            let shared = shared!(&self);
            shared.modem_proxy.clone()
        };
        let mut icc_resp = None;
        if icc_io.fileId == fake_icc_profile::EF_MSISDN {
            if let Some(modem_proxy) = modem_proxy {
                let number = modem_proxy
                    .own_numbers()
                    .await
                    .ok()
                    .and_then(|numbers| {
                        numbers.into_iter().find(|number| !number.trim().is_empty())
                    })
                    .unwrap_or_default();
                icc_resp = fake_icc_profile::get_msisdn_sim_io(icc_io, &number);
            }
        }
        let icc_resp =
            icc_resp.unwrap_or_else(|| fake_icc_profile::get_default_sim_io(icc_io));
        info!(
            "ICC IO: command={:#x} file={:#x} sw={:#x}/{:#x}",
            icc_io.command, icc_io.fileId, icc_resp.sw1, icc_resp.sw2
        );
        okay!(&self, serial, iccIoForAppResponse, &icc_resp)
    }
    async fn iccOpenLogicalChannel(&self, serial: i32, _aid: &str, _p2: i32) -> binder::Result<()> {
        entry_check!(&self, serial, iccOpenLogicalChannelResponse, 0, &[]);
        sharedmut!(&self).channel += 1;
        okay!(&self, serial, iccOpenLogicalChannelResponse, shared!(&self).channel, &[])
    }
    async fn iccTransmitApduBasicChannel(
        &self,
        serial: i32,
        _message: &SimApdu,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, iccTransmitApduBasicChannelResponse, &def())
    }
    async fn iccTransmitApduLogicalChannel(
        &self,
        serial: i32,
        _message: &SimApdu,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, iccTransmitApduLogicalChannelResponse, &def())
    }
    async fn reportStkServiceIsRunning(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, reportStkServiceIsRunningResponse);
        okay!(&self, serial, reportStkServiceIsRunningResponse)
    }
    async fn requestIccSimAuthentication(
        &self,
        serial: i32,
        auth_context: i32,
        auth_data: &str,
        _aid: &str,
    ) -> binder::Result<()> {
        entry_check!(&self, serial, requestIccSimAuthenticationResponse, &def());
        /* The modem would answer with the primary SIM */
        if shared!(&self).is_secondary() {
            return resp_err!(
                &self,
                serial,
                RadioError::REQUEST_NOT_SUPPORTED,
                requestIccSimAuthenticationResponse,
                &def()
            );
        }
        let Ok(challenge) = BASE64_STANDARD.decode(auth_data) else {
            return invalid_arg!(&self, serial, requestIccSimAuthenticationResponse, &def());
        };
        match qmi::run(move || sim_auth::authenticate(auth_context, &challenge)).await {
            Ok(response) => {
                let result = IccIoResult {
                    sw1: response.sw1.into(),
                    sw2: response.sw2.into(),
                    simResponse: BASE64_STANDARD.encode(&response.data),
                };
                okay!(&self, serial, requestIccSimAuthenticationResponse, &result)
            }
            Err(e) => {
                e.log();
                resp_err!(
                    &self,
                    serial,
                    RadioError::GENERIC_FAILURE,
                    requestIccSimAuthenticationResponse,
                    &def()
                )
            }
        }
    }
    async fn responseAcknowledgement(&self) -> binder::Result<()> {
        Ok(())
    }
    async fn sendEnvelope(&self, serial: i32, _contents: &str) -> binder::Result<()> {
        not_implemented!(&self, serial, sendEnvelopeResponse, "")
    }
    async fn sendEnvelopeWithStatus(&self, serial: i32, _contents: &str) -> binder::Result<()> {
        not_implemented!(&self, serial, sendEnvelopeWithStatusResponse, &def())
    }
    async fn sendTerminalResponseToSim(&self, serial: i32, _contents: &str) -> binder::Result<()> {
        not_implemented!(&self, serial, sendTerminalResponseToSimResponse)
    }
    async fn setAllowedCarriers(
        &self,
        serial: i32,
        _carriers: &CarrierRestrictions,
        _multi_sim_policy: SimLockMultiSimPolicy,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, setAllowedCarriersResponse)
    }
    async fn setCarrierInfoForImsiEncryption(
        &self,
        serial: i32,
        _imsi_encryption_info: &ImsiEncryptionInfo,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, setCarrierInfoForImsiEncryptionResponse)
    }
    async fn setCdmaSubscriptionSource(
        &self,
        serial: i32,
        _cdma_sub: CdmaSubscriptionSource,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, setCdmaSubscriptionSourceResponse)
    }
    async fn setFacilityLockForApp(
        &self,
        serial: i32,
        _facility: &str,
        _lock_state: bool,
        _password: &str,
        _service_class: i32,
        _app_id: &str,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, setFacilityLockForAppResponse, 0)
    }
    async fn setSimCardPower(&self, serial: i32, power_up: CardPowerState) -> binder::Result<()> {
        entry_check!(&self, serial, setSimCardPowerResponse);
        sharedmut!(&self).card_power_state = power_up;
        okay!(&self, serial, setSimCardPowerResponse)
    }
    async fn setUiccSubscription(
        &self,
        serial: i32,
        _uicc_sub: &SelectUiccSub,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, setUiccSubscriptionResponse)
    }
    async fn supplyIccPin2ForApp(
        &self,
        serial: i32,
        _pin2: &str,
        _aid: &str,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, supplyIccPin2ForAppResponse, 0)
    }
    async fn supplyIccPinForApp(&self, serial: i32, pin: &str, _aid: &str) -> binder::Result<()> {
        entry_check!(&self, serial, supplyIccPinForAppResponse, -1);
        let (sim_proxy, modem_proxy) = {
            let shared = shared!(&self);
            (shared.sim_proxy.clone(), shared.modem_proxy.clone())
        };
        let Some(sim_proxy) = sim_proxy else {
            return resp_err!(&self, serial, RadioError::SIM_ABSENT, supplyIccPinForAppResponse, -1);
        };
        match sim_proxy.send_pin(pin).await {
            Ok(()) => {
                if let Some(mp) = modem_proxy {
                    spawn(async move {
                        let _ = mp.enable(true).await;
                    });
                }
                {
                    let shared = shared!(&self);
                    let _ = shared.notify_framework();
                }
                okay!(&self, serial, supplyIccPinForAppResponse, -1)
            }
            Err(_) => {
                let retries = if let Some(mp) = modem_proxy {
                    mp.unlock_retries().await.ok().and_then(|m| m.get(&2).copied()).unwrap_or(0)
                        as i32
                } else {
                    0
                };
                resp_err!(
                    &self,
                    serial,
                    RadioError::PASSWORD_INCORRECT,
                    supplyIccPinForAppResponse,
                    retries
                )
            }
        }
    }
    async fn supplyIccPuk2ForApp(
        &self,
        serial: i32,
        _puk2: &str,
        _pin2: &str,
        _aid: &str,
    ) -> binder::Result<()> {
        resp_err!(&self, serial, RadioError::PASSWORD_INCORRECT, supplyIccPuk2ForAppResponse, 0)
    }
    async fn supplyIccPukForApp(
        &self,
        serial: i32,
        puk: &str,
        pin: &str,
        _aid: &str,
    ) -> binder::Result<()> {
        entry_check!(&self, serial, supplyIccPukForAppResponse, -1);
        let (sim_proxy, modem_proxy) = {
            let shared = shared!(&self);
            (shared.sim_proxy.clone(), shared.modem_proxy.clone())
        };
        let Some(sim_proxy) = sim_proxy else {
            return resp_err!(&self, serial, RadioError::SIM_ABSENT, supplyIccPukForAppResponse, -1);
        };
        match sim_proxy.send_puk(puk, pin).await {
            Ok(()) => {
                if let Some(mp) = modem_proxy {
                    spawn(async move {
                        let _ = mp.enable(true).await;
                    });
                }
                {
                    let shared = shared!(&self);
                    let _ = shared.notify_framework();
                }
                okay!(&self, serial, supplyIccPukForAppResponse, -1)
            }
            Err(_) => {
                let retries = if let Some(mp) = modem_proxy {
                    mp.unlock_retries().await.ok().and_then(|m| m.get(&4).copied()).unwrap_or(0)
                        as i32
                } else {
                    0
                };
                resp_err!(
                    &self,
                    serial,
                    RadioError::PASSWORD_INCORRECT,
                    supplyIccPukForAppResponse,
                    retries
                )
            }
        }
    }
    async fn supplySimDepersonalization(
        &self,
        serial: i32,
        _perso_type: PersoSubstate,
        _control_key: &str,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, supplySimDepersonalizationResponse, def(), def())
    }
    async fn updateSimPhonebookRecords(
        &self,
        serial: i32,
        _record_info: &PhonebookRecordInfo,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, updateSimPhonebookRecordsResponse, 0)
    }
    async fn setResponseFunctions(
        &self,
        radio_response: &binder::Strong<dyn IRadioSimResponse>,
        radio_indication: &binder::Strong<dyn IRadioSimIndication>,
    ) -> binder::Result<()> {
        info!("RadioSim::setResponseFunctions");

        let mut shared = sharedmut!(&self);
        shared.response = Some(radio_response.clone());
        shared.indication = Some(radio_indication.clone());
        shared.uiccapp_enabled = true;
        shared.card_power_state = CardPowerState::POWER_UP;
        shared.notify_framework()?;

        Ok(())
    }
    async fn iccCloseLogicalChannelWithSessionInfo(
        &self,
        serial: i32,
        _session_info: &android_hardware_radio_sim::aidl::android::hardware::radio::sim::SessionInfo::SessionInfo,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, iccCloseLogicalChannelWithSessionInfoResponse)
    }
}

declare_async_iradio!(RadioSim, IRadioSim, BnRadioSim);
