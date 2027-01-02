/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    mm_zbus::mm_modem_proxy::ModemProxy,
    radio::{
        radio_data::{RadioData, RadioDataShared},
        radio_messaging::{RadioMessaging, RadioMessagingShared},
        radio_modem::{RadioModem, RadioModemShared},
        radio_network::{RadioNetwork, RadioNetworkShared},
        radio_sim::{RadioSim, RadioSimShared},
        radio_voice::{RadioVoice, RadioVoiceShared},
    },
    utils::{error::Error, sysprop::is_dsds},
};
use android_hardware_radio_data::aidl::android::hardware::radio::data::IRadioData::*;
use android_hardware_radio_messaging::aidl::android::hardware::radio::messaging::IRadioMessaging::*;
use android_hardware_radio_modem::aidl::android::hardware::radio::modem::IRadioModem::*;
use android_hardware_radio_network::aidl::android::hardware::radio::network::IRadioNetwork::*;
use android_hardware_radio_sim::aidl::android::hardware::radio::sim::IRadioSim::*;
use android_hardware_radio_voice::aidl::android::hardware::radio::voice::IRadioVoice::*;

use crate::utils::binder_async::{block_on, spawn};
use futures::StreamExt;
use tokio::sync::RwLock;

use futures::{select, FutureExt};
use log::info;
use zbus::{fdo::ObjectManagerProxy, Connection};

macro_rules! add_binder_service {
    ($inst: expr, $obj:ident, $name: expr) => {{
        let service = $obj::new_native_binder($inst);
        let service_name = $obj::get_descriptor().to_string() + format!("/{}", $name).as_str();
        binder::add_service(&service_name, service.as_binder())
            .map_err(|e| {
                Error::new(
                    format!("Failed to add service {} to binder: {:?}", service_name, e).as_str(),
                )
            })
            .map(|_| service)
    }};
}

pub(crate) use add_binder_service;

struct FrontendBinding {
    radio_data_shared: Arc<RwLock<RadioDataShared>>,
    radio_messaging_shared: Arc<RwLock<RadioMessagingShared>>,
    radio_modem_shared: Arc<RwLock<RadioModemShared>>,
    radio_network_shared: Arc<RwLock<RadioNetworkShared>>,
    radio_sim_shared: Arc<RwLock<RadioSimShared>>,
    radio_voice_shared: Arc<RwLock<RadioVoiceShared>>,

    modem_path: RefCell<Option<String>>,
    secondary_modem_path: RefCell<Option<String>>,
}

pub struct RadioHalManager {
    pub(crate) config: crate::radio::radio_config::RadioConfig,
    frontends: Mutex<BTreeMap<String /*slot*/, FrontendBinding>>,
}

pub(crate) fn create_radio_hal_manager() -> Result<Arc<RadioHalManager>, Error> {
    let rhm = Arc::new(RadioHalManager {
        config: Default::default(),
        frontends: Mutex::new(BTreeMap::new()),
    });

    Ok(rhm)
}

pub(crate) struct Callbacks {
    pub modem_added:
        fn(connection: &Connection, rhm: &RadioHalManager, path: &str) -> Result<(), Error>,
    pub modem_removed: fn(rhm: &RadioHalManager, path: &str) -> Result<(), Error>,
}

pub(crate) fn register_frontend_element(rhm: &RadioHalManager, name: &str) -> Result<(), Error> {
    let slot_index = name
        .strip_prefix("slot")
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.saturating_sub(1))
        .unwrap_or(0);
    let rd = RadioData::default();
    let rm: RadioMessaging = Default::default();
    let rmdm = RadioModem::new(slot_index);
    let rn: RadioNetwork = Default::default();
    let rs = RadioSim::new(slot_index);
    let rv: RadioVoice = Default::default();

    let feb = FrontendBinding {
        radio_data_shared: rd.shared.clone(),
        radio_messaging_shared: rm.shared.clone(),
        radio_modem_shared: rmdm.shared.clone(),
        radio_network_shared: rn.shared.clone(),
        radio_sim_shared: rs.shared.clone(),
        radio_voice_shared: rv.shared.clone(),

        modem_path: RefCell::new(None),
        secondary_modem_path: RefCell::new(None),
    };

    add_binder_service!(rd, RadioData, name)?;
    add_binder_service!(rm, RadioMessaging, name)?;
    add_binder_service!(rmdm, RadioModem, name)?;
    add_binder_service!(rn, RadioNetwork, name)?;
    add_binder_service!(rs, RadioSim, name)?;
    add_binder_service!(rv, RadioVoice, name)?;

    rhm.frontends.lock().map_err(|_| Error::poisoned())?.insert(name.to_string(), feb);

    Ok(())
}

pub(crate) fn bind_modems(rhm: &Arc<RadioHalManager>) -> Result<(), Error> {
    let cbks = Callbacks {
        modem_added: |connection, rhm, path: &str| -> Result<(), Error> {
            info!("Adding modem: {}", path);
            let modem_proxy = {
                let builder = ModemProxy::builder(connection);
                block_on(builder.path(path.to_string()).build())?
            };
            /* Multi SIM Single Standby: the modem serves the primary SIM
             * slot; bind it to that slot's frontend so identities stay on
             * their physical slots across SIM switches. */
            let primary_slot = block_on(async {
                let reported = modem_proxy.primary_sim_slot().await.unwrap_or(0);
                if let (Ok(primary), Ok(slots)) = (modem_proxy.sim().await, modem_proxy.sim_slots().await) {
                    if primary.as_str() != "/" {
                        if let Some(index) = slots.iter().position(|path| path == &primary) {
                            return index as u32 + 1;
                        }
                    }
                }
                reported
            });
            let frontends = rhm.frontends.lock().map_err(|_| Error::poisoned())?;
            let wanted = format!("slot{}", primary_slot.max(1));
            let slot = frontends
                .iter()
                .find(|(name, feb)| {
                    **name == wanted
                        && feb.modem_path.borrow().is_none()
                        && feb.secondary_modem_path.borrow().is_none()
                })
                .or_else(|| {
                    frontends.iter().find(|(_, feb)| {
                        feb.modem_path.borrow().is_none()
                            && feb.secondary_modem_path.borrow().is_none()
                    })
                });

            let (slot, feb) =
                slot.ok_or(Error::new(format!("No free slot for modem: {path}").as_str()))?;
            let slot = slot.clone();
            let slot_index = slot
                .strip_prefix("slot")
                .and_then(|n| n.parse::<usize>().ok())
                .map(|n| n.saturating_sub(1))
                .unwrap_or(0);

            feb.modem_path.swap(&RefCell::new(Some(path.to_string())));

            RadioDataShared::bind(&feb.radio_data_shared, &modem_proxy)?;
            RadioMessagingShared::bind(&feb.radio_messaging_shared, &modem_proxy)?;
            RadioModemShared::bind(&feb.radio_modem_shared, &modem_proxy)?;
            RadioNetworkShared::bind(&feb.radio_network_shared, &modem_proxy)?;
            let iccid = RadioSimShared::bind(&feb.radio_sim_shared, &modem_proxy)?;
            RadioVoiceShared::bind(&feb.radio_voice_shared, &modem_proxy)?;
            rhm.config.bind_data_slot(slot_index, modem_proxy.clone());
            rhm.config.set_card(slot_index, iccid, true);
            info!("Modem \"{}\" bound to slot \"{}\"", path, slot);

            let sim_slots_cnt = block_on(modem_proxy.sim_slots()).map(|v| v.len()).unwrap_or(0);
            if is_dsds() || sim_slots_cnt >= 2 {
                let other = if slot == "slot1" { "slot2" } else { "slot1" };
                if let Some(feb2) = frontends.get(other) {
                    if feb2.modem_path.borrow().is_none() {
                        feb2.secondary_modem_path.swap(&RefCell::new(Some(path.to_string())));
                        RadioModemShared::bind_secondary(&feb2.radio_modem_shared, &modem_proxy)?;
                        let iccid = RadioSimShared::bind_secondary(&feb2.radio_sim_shared, &modem_proxy, &rhm.config)?;
                        rhm.config.set_card(1 - slot_index.min(1), iccid, true);
                        info!("Modem \"{}\" bound as secondary identity to slot \"{}\"", path, other);
                    }
                }
            }
            Ok(())
        },
        modem_removed: |rhm, path| -> Result<(), Error> {
            info!("Removing modem \"{}\"", path);
            let frontends = rhm.frontends.lock().map_err(|_| Error::poisoned())?;

            for (sec_slot, sec_feb) in frontends.iter() {
                let is_sec = sec_feb
                    .secondary_modem_path
                    .borrow()
                    .as_deref()
                    .map(|fp| fp == path)
                    .unwrap_or(false);
                if is_sec {
                    RadioModemShared::unbind(&sec_feb.radio_modem_shared)?;
                    RadioSimShared::unbind(&sec_feb.radio_sim_shared)?;
                    let sec_index = sec_slot
                        .strip_prefix("slot")
                        .and_then(|n| n.parse::<usize>().ok())
                        .map(|n| n.saturating_sub(1))
                        .unwrap_or(1);
                    rhm.config.set_card(sec_index, None, false);
                    sec_feb.secondary_modem_path.swap(&RefCell::new(None));
                    info!(
                        "Modem \"{}\" unbound secondary identity from slot \"{}\"",
                        path, sec_slot
                    );
                }
            }

            let feb = frontends.iter().find(|(_, feb)| {
                if let Some(fp) = feb.modem_path.borrow().as_deref() {
                    fp == path
                } else {
                    false
                }
            });

            let (slot, feb) =
                feb.ok_or(Error::new(format!("Modem \"{path}\" was not bound").as_str()))?;

            rhm.config.unbind_data_slot(path);
            RadioDataShared::unbind(&feb.radio_data_shared)?;
            RadioMessagingShared::unbind(&feb.radio_messaging_shared)?;
            RadioModemShared::unbind(&feb.radio_modem_shared)?;
            RadioNetworkShared::unbind(&feb.radio_network_shared)?;
            RadioSimShared::unbind(&feb.radio_sim_shared)?;
            RadioVoiceShared::unbind(&feb.radio_voice_shared)?;

            feb.modem_path.swap(&RefCell::new(None));
            info!("Modem \"{}\" unbound from slot \"{}\"", path, slot);
            Ok(())
        },
    };
    spawn_object_manager(rhm, cbks)?;
    Ok(())
}

fn is_modem(path: &str) -> bool {
    path.strip_prefix("/org/freedesktop/ModemManager1/Modem/")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
}

fn spawn_object_manager(rhmarg: &Arc<RadioHalManager>, cbks: Callbacks) -> Result<(), Error> {
    let rhm = rhmarg.clone();

    spawn(async move {
        loop {
            let mut bound = Vec::<String>::new();
            let result: Result<(), Error> = async {
                let connection = zbus::Connection::system().await?;
                let omproxy = ObjectManagerProxy::builder(&connection)
                    .destination("org.freedesktop.ModemManager1")
                    .path("/org/freedesktop/ModemManager1")
                    .build()
                    .await?;
                let mut added = omproxy.receive_interfaces_added().await?;
                let mut removed = omproxy.receive_interfaces_removed().await?;
                loop {
                    let objects = omproxy.get_managed_objects().await?;
                    let mut paths: Vec<String> = objects.keys()
                        .filter(|path| is_modem(path.as_str()))
                        .map(|path| path.to_string())
                        .collect();
                    paths.sort();
                    for path in &bound {
                        if !paths.contains(path) {
                            (cbks.modem_removed)(&rhm, path)?;
                        }
                    }
                    bound.retain(|path| paths.contains(path));
                    for path in paths {
                        if bound.contains(&path) {
                            continue;
                        }
                        if let Err(err) = (cbks.modem_added)(&connection, &rhm, &path) {
                            let _ = (cbks.modem_removed)(&rhm, &path);
                            return Err(err);
                        }
                        bound.push(path);
                    }
                    loop {
                        let changed = select! {
                            e = added.next().fuse() => {
                                let e = e.ok_or(Error::noneopt())?;
                                is_modem(e.args()?.object_path.as_str())
                            },
                            e = removed.next().fuse() => {
                                let e = e.ok_or(Error::noneopt())?;
                                let args = e.args()?;
                                let path = args.object_path.as_str();
                                // A reprobe can reuse the path before the next snapshot.
                                if args.interfaces.iter().any(|i| i.as_str() == "org.freedesktop.ModemManager1.Modem") {
                                    if let Some(index) = bound.iter().position(|p| p == path) {
                                        (cbks.modem_removed)(&rhm, path)?;
                                        bound.remove(index);
                                    }
                                }
                                is_modem(path)
                            },
                        };
                        if changed {
                            break;
                        }
                    }
                }
            }.await;
            for path in bound {
                if let Err(err) = (cbks.modem_removed)(&rhm, &path) {
                    err.log();
                }
            }
            if let Err(err) = result {
                err.log();
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });

    Ok(())
}
