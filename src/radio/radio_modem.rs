/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::{
    mm_zbus::{consts::*, mm_modem_proxy::ModemProxy, mm_sim_proxy::SimProxy},
    utils::{
        error::Error,
        iradio::{
            declare_async_iradio, def, entry_check, not_implemented, okay, shared, sharedmut,
        },
        sysprop,
    },
};
use android_hardware_radio::aidl::android::hardware::radio::{
    RadioAccessFamily::*, RadioIndicationType::*, RadioTechnology::*,
};
use android_hardware_radio_modem::aidl::android::hardware::radio::modem::{
    DeviceStateType::*, HardwareConfig::*, HardwareConfigModem::*, HardwareConfigSim::*,
    IRadioModem::*, IRadioModemIndication::*, IRadioModemResponse::*, NvItem::*, NvWriteItem::*,
    RadioCapability::*, RadioState::*, ResetNvType::*,
};
use crate::utils::binder_async::{block_on, spawn};
use futures::StreamExt;
use tokio::sync::RwLock;
use binder::{BinderFeatures, Strong};
use futures::{select, FutureExt};
use log::info;
use std::sync::Arc;
use zbus::export::async_trait::async_trait;

#[derive(Default)]
pub struct RadioModemShared {
    modem_bound: bool,
    secondary_slot: bool,
    slot_index: usize,
    response: Option<binder::Strong<dyn IRadioModemResponse>>,
    indication: Option<binder::Strong<dyn IRadioModemIndication>>,

    modem_proxy: Option<ModemProxy<'static>>,
    sim_proxy: Option<SimProxy<'static>>,

    radio_capability: RadioCapability,
    desired_power_on: bool,
    ril_connected_sent: bool,
}

#[derive(Default)]
pub struct RadioModem {
    pub shared: Arc<RwLock<RadioModemShared>>,
}

impl RadioModem {
    pub fn new(slot_index: usize) -> Self {
        Self {
            shared: Arc::new(RwLock::new(RadioModemShared { slot_index, ..Default::default() })),
        }
    }

    async fn resolve_imei(&self) -> (String, String) {
        let (secondary, mp) = {
            let shared = shared!(&self);
            (shared.secondary_slot, shared.modem_proxy.clone())
        };
        let svn = sysprop::get_prop("vendor.r8q.modem.imeisv")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "01".to_string());
        let imei = if secondary {
            sysprop::get_prop("vendor.r8q.modem.imei2").unwrap_or_default()
        } else if let Some(mp) = mp {
            let mm_imei = mp.equipment_identifier().await.unwrap_or_default();
            if !mm_imei.is_empty() {
                mm_imei
            } else {
                sysprop::get_prop("vendor.r8q.modem.imei1").unwrap_or_default()
            }
        } else {
            sysprop::get_prop("vendor.r8q.modem.imei1").unwrap_or_default()
        };
        (imei, svn)
    }
}

impl RadioModemShared {
    pub(crate) fn bind(
        shared_in: &Arc<RwLock<RadioModemShared>>,
        modem_proxy: &ModemProxy<'static>,
    ) -> Result<(), Error> {
        /* Setup shared structure */
        {
            let mut shared = block_on(shared_in.write());
            shared.modem_proxy = Some(modem_proxy.clone());
            let conn = modem_proxy.inner().connection();
            let sim_path = block_on(modem_proxy.sim());
            if let Ok(sim_path) = sim_path {
                if sim_path.as_str() != "/" {
                    shared.sim_proxy =
                        Some(block_on(SimProxy::builder(conn).path(sim_path).build())?);
                }
            }
            shared.secondary_slot = false;
            shared.modem_bound = true;
        }
        /* Register listeners */
        let shared = shared_in.clone();
        spawn(async move {
            let result: Result<(), Error> = async {
                let mm_modem_c =
                    shared.read().await.modem_proxy.as_ref().ok_or(Error::noneopt())?.clone();
                let mut st_prop = mm_modem_c.receive_state_changed().await;
                let mut unlock_prop = mm_modem_c.receive_unlock_required_changed().await;
                loop {
                    select! {
                        e = st_prop.next().fuse() => {
                            let state = e.ok_or(Error::noneopt())?.get().await?;
                            info!("Signal: {}", state);
                            shared.read().await.notify_radio_state().await?;
                            if state == mm_modem_state::DISABLED && shared.read().await.desired_power_on {
                                let unlock_req = mm_modem_c.unlock_required().await.unwrap_or(1);
                                if !matches!(unlock_req, 2 | 4) {
                                    info!("RadioModem: modem unlocked & disabled with desired_power_on=true, enabling");
                                    let mp = mm_modem_c.clone();
                                    spawn(async move { let _ = mp.enable(true).await; });
                                }
                            }
                        },
                        e = unlock_prop.next().fuse() => {
                            let unlock_req = e.ok_or(Error::noneopt())?.get().await?;
                            if !matches!(unlock_req, 2 | 4) && shared.read().await.desired_power_on {
                                let state = mm_modem_c.state().await.unwrap_or(0);
                                if state == mm_modem_state::DISABLED {
                                    info!("RadioModem: unlock_required={} with desired_power_on=true, enabling", unlock_req);
                                    let mp = mm_modem_c.clone();
                                    spawn(async move { let _ = mp.enable(true).await; });
                                }
                            }
                        },
                        complete => break,
                    };
                }

                info!("Exit");
            
                Ok(())
            }.await;
            result.unwrap_or_else(|e| e.log());
        });
        /* Notify the framework */
        let auto_enable = {
            let mut shared = block_on(shared_in.write());
            block_on(shared.notify_framework())?;
            shared.desired_power_on
        };
        /* If Android already requested radio ON (e.g. before SIM PIN unlock caused a reprobe),
         * automatically enable the newly bound unlocked modem. */
        if auto_enable {
            let mp = modem_proxy.clone();
            let shared_c = shared_in.clone();
            spawn(async move {
                let unlock_req = mp.unlock_required().await.unwrap_or(1);
                let state = mp.state().await.unwrap_or(0);
                let still_desired = shared_c.read().await.desired_power_on;
                if still_desired && !matches!(unlock_req, 2 | 4) && state < mm_modem_state::ENABLED {
                    info!("RadioModem::bind: auto-enabling unlocked modem (desired_power_on=true)");
                    let _ = mp.enable(true).await;
                }
            });
        }
        Ok(())
    }

    pub(crate) fn bind_secondary(
        shared_in: &Arc<RwLock<RadioModemShared>>,
        modem_proxy: &ModemProxy<'static>,
    ) -> Result<(), Error> {
        let mut shared = block_on(shared_in.write());
        shared.modem_proxy = Some(modem_proxy.clone());
        shared.sim_proxy = None;
        shared.secondary_slot = true;
        shared.modem_bound = true;
        block_on(shared.notify_framework())?;
        Ok(())
    }

    pub(crate) fn unbind(shared_in: &Arc<RwLock<RadioModemShared>>) -> Result<(), Error> {
        let mut shared = block_on(shared_in.write());
        shared.modem_bound = false;
        shared.secondary_slot = false;
        shared.modem_proxy = None;
        shared.sim_proxy = None;
        Ok(())
    }

    pub fn is_initialized(&self) -> bool {
        self.response.is_some() && self.indication.is_some() && self.modem_proxy.is_some()
    }

    async fn notify_radio_state(&self) -> Result<(), Error> {
        if !self.is_initialized() {
            return Ok(());
        }
        let ind = self.indication.as_ref().ok_or(Error::noneopt())?;
        if self.secondary_slot {
            ind.radioStateChanged(RadioIndicationType::UNSOLICITED, RadioState::OFF)?;
            return Ok(());
        }
        let state = self.modem_proxy.as_ref().ok_or(Error::noneopt())?.state().await?;
        let enabled = state >= mm_modem_state::ENABLED;
        ind.radioStateChanged(
            RadioIndicationType::UNSOLICITED,
            if enabled { RadioState::ON } else { RadioState::OFF },
        )?;
        Ok(())
    }

    pub(crate) async fn notify_framework(&mut self) -> Result<(), Error> {
        if !self.is_initialized() {
            return Ok(());
        }
        let ind = self.indication.as_ref().ok_or(Error::noneopt())?;
        ind.radioCapabilityIndication(RadioIndicationType::UNSOLICITED, &self.radio_capability)?;
        // Only send rilConnected once per setResponseFunctions; re-sending it on modem reprobe
        // makes Android's RIL issue a spurious setRadioPower(false) that races with auto-enable.
        if !self.ril_connected_sent {
            ind.rilConnected(RadioIndicationType::UNSOLICITED)?;
            self.ril_connected_sent = true;
        }
        self.notify_radio_state().await?;
        Ok(())
    }
}

#[async_trait]
impl IRadioModemAsyncServer for RadioModem {
    async fn enableModem(&self, serial: i32, _on: bool) -> binder::Result<()> {
        not_implemented!(&self, serial, enableModemResponse)
    }
    async fn getBasebandVersion(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getBasebandVersionResponse, "");
        let mp = shared!(&self).modem_proxy.clone();
        let rev = if let Some(mp) = mp {
            mp.revision().await.unwrap_or_default()
        } else {
            String::new()
        };
        let rev = rev
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches('-');
        let rev = if rev.is_empty() { "unknown" } else { rev };
        okay!(&self, serial, getBasebandVersionResponse, rev)
    }
    async fn getDeviceIdentity(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getDeviceIdentityResponse, "", "", "", "");
        let (imei, svn) = self.resolve_imei().await;
        okay!(&self, serial, getDeviceIdentityResponse, imei.as_str(), svn.as_str(), "", "")
    }

    async fn getHardwareConfig(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getHardwareConfigResponse, def());
        let hc = vec![
            HardwareConfig {
                r#type: TYPE_MODEM,
                uuid: "MODEM-UUID".to_string(),
                state: STATE_ENABLED,
                modem: vec![HardwareConfigModem {
                    maxDataCalls: 1,
                    maxStandby: 1,
                    maxVoiceCalls: 1,
                    rilModel: 0,
                    rat: RadioTechnology(
                        RadioAccessFamily::GSM.0
                            | RadioAccessFamily::GPRS.0
                            | RadioAccessFamily::EDGE.0
                            | RadioAccessFamily::UMTS.0
                            | RadioAccessFamily::HSDPA.0
                            | RadioAccessFamily::HSUPA.0
                            | RadioAccessFamily::HSPA.0
                            | RadioAccessFamily::HSPAP.0
                            | RadioAccessFamily::LTE.0
                            | RadioAccessFamily::NR.0,
                    ),
                }],
                ..Default::default()
            },
            HardwareConfig {
                r#type: TYPE_SIM,
                uuid: "SIM-UUID".to_string(),
                state: STATE_ENABLED,
                sim: vec![HardwareConfigSim { modemUuid: "MODEM-UUID".to_string() }],
                ..Default::default()
            },
        ];
        okay!(&self, serial, getHardwareConfigResponse, &hc)
    }

    async fn getModemActivityInfo(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getModemActivityInfoResponse, &def())
    }
    async fn getModemStackStatus(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getModemStackStatusResponse, def());
        okay!(&self, serial, getModemStackStatusResponse, true)
    }
    async fn getRadioCapability(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getRadioCapabilityResponse, &def());
        let rc = shared!(&self).radio_capability.clone();
        okay!(&self, serial, getRadioCapabilityResponse, &rc)
    }
    async fn nvReadItem(&self, serial: i32, _: NvItem) -> binder::Result<()> {
        not_implemented!(&self, serial, nvReadItemResponse, "")
    }
    async fn nvResetConfig(&self, serial: i32, _: ResetNvType) -> binder::Result<()> {
        not_implemented!(&self, serial, nvResetConfigResponse)
    }
    async fn nvWriteCdmaPrl(&self, serial: i32, _: &[u8]) -> binder::Result<()> {
        not_implemented!(&self, serial, nvWriteCdmaPrlResponse)
    }
    async fn nvWriteItem(&self, serial: i32, _: &NvWriteItem) -> binder::Result<()> {
        not_implemented!(&self, serial, nvWriteItemResponse)
    }

    async fn requestShutdown(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, requestShutdownResponse)
    }

    async fn responseAcknowledgement(&self) -> binder::Result<()> {
        Ok(())
    }

    async fn sendDeviceState(
        &self,
        serial: i32,
        _: DeviceStateType,
        _: bool,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, sendDeviceStateResponse)
    }

    async fn setRadioCapability(&self, serial: i32, rc: &RadioCapability) -> binder::Result<()> {
        entry_check!(&self, serial, setRadioCapabilityResponse, &def());
        sharedmut!(&self).radio_capability = RadioCapability {
            session: rc.session,
            phase: rc.phase,
            raf: rc.raf,
            logicalModemUuid: rc.logicalModemUuid.clone(),
            status: rc.status,
        };
        let shared = shared!(&self);
        okay!(&self, serial, setRadioCapabilityResponse, &shared.radio_capability)
    }

    async fn setRadioPower(
        &self,
        serial: i32,
        power_on: bool,
        _for_emergency_call: bool,
        _preferred_for_emergency_call: bool,
    ) -> binder::Result<()> {
        // Record desired power state even if modem is momentarily unbound during SIM PIN reprobe
        let is_secondary = {
            let mut shared = sharedmut!(&self);
            shared.desired_power_on = power_on;
            shared.secondary_slot
        };
        entry_check!(&self, serial, setRadioPowerResponse);
        info!("RadioModem: setRadioPower: {}", power_on);
        if is_secondary {
            if power_on {
                // Multi SIM Single Standby: powering the secondary slot on
                // makes it the primary SIM. ModemManager reprobes the modem
                // and the HAL rebinds it to this slot.
                let (mp, slot) = {
                    let shared = shared!(&self);
                    (shared.modem_proxy.clone(), shared.slot_index)
                };
                if let Some(mp) = mp {
                    spawn(async move {
                        // Android powers up both logical radios at boot. A missing
                        // SIM is represented by the root object path.
                        let Ok(slots) = mp.sim_slots().await else {
                            return;
                        };
                        let Some(target) = slots.get(slot) else {
                            return;
                        };
                        if target.as_str() == "/" {
                            return;
                        }

                        info!("RadioModem: switching primary SIM to slot {}", slot + 1);
                        if let Err(e) = mp.set_primary_sim_slot((slot + 1) as u32).await {
                            info!("RadioModem: SIM switch failed: {:?}", e);
                        }
                    });
                }
            }
            return okay!(&self, serial, setRadioPowerResponse);
        }

        let shared = self.shared.clone();
        spawn(async move {
            let result: Result<(), Error> = async {
                let shared = shared.read().await;
                let mp = shared.modem_proxy.clone().ok_or(Error::noneopt())?;
                // Don't enable a PIN/PUK-locked modem; supplyIccPinForApp enables it after unlock.
                // MMModemLock: 2 = SIM_PIN, 4 = SIM_PUK (3 = SIM_PIN2 does not block registration).
                if power_on && matches!(mp.unlock_required().await.unwrap_or(1), 2 | 4) {
                    info!("setRadioPower(true) deferred: SIM is locked");
                    return Ok(());
                }
                mp.enable(power_on).await?;
                Ok(())
            }.await;
            result.unwrap_or_else(|e| e.log());
        });

        okay!(&self, serial, setRadioPowerResponse)
    }

    async fn setResponseFunctions(
        &self,
        radio_response: &binder::Strong<dyn IRadioModemResponse>,
        radio_indication: &binder::Strong<dyn IRadioModemIndication>,
    ) -> binder::Result<()> {
        info!("RadioModem: setResponseFunctions");

        let mut shared = sharedmut!(&self);
        shared.response = Some(radio_response.clone());
        shared.indication = Some(radio_indication.clone());
        shared.ril_connected_sent = false;

        shared.radio_capability = RadioCapability {
            logicalModemUuid: format!("com.mm-radio.lm{}", shared.slot_index),
            phase: PHASE_CONFIGURED,
            raf: RadioAccessFamily::GSM.0
                | RadioAccessFamily::GPRS.0
                | RadioAccessFamily::EDGE.0
                | RadioAccessFamily::UMTS.0
                | RadioAccessFamily::HSDPA.0
                | RadioAccessFamily::HSUPA.0
                | RadioAccessFamily::HSPA.0
                | RadioAccessFamily::HSPAP.0
                | RadioAccessFamily::LTE.0
                | RadioAccessFamily::NR.0,
            status: STATUS_SUCCESS,
            session: 0,
        };

        shared.notify_framework().await?;

        Ok(())
    }

    async fn getImei(&self, serial: i32) -> binder::Result<()> {
        use android_hardware_radio_modem::aidl::android::hardware::radio::modem::ImeiInfo::{
            ImeiInfo, ImeiType::ImeiType,
        };
        entry_check!(&self, serial, getImeiResponse, None);
        let secondary = shared!(&self).secondary_slot;
        let (imei, svn) = self.resolve_imei().await;
        let imei_type = if secondary { ImeiType::SECONDARY } else { ImeiType::PRIMARY };
        let info = ImeiInfo { r#type: imei_type, imei, svn };
        okay!(&self, serial, getImeiResponse, Some(&info))
    }
}

declare_async_iradio!(RadioModem, IRadioModem, BnRadioModem);
