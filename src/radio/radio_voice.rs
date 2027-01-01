/*
 * mm-radio HAL (https://github.com/GloDroid/mm-radio)
 *
 * SPDX-License-Identifier: GPL-3.0-only
 * Copyright (C) 2023 The GloDroid Project
 */

use crate::{
    mm_zbus::{
        consts::*, mm_call_proxy::CallProxy, mm_modem_proxy::ModemProxy, mm_ussd_proxy::UssdProxy,
        mm_voice_proxy::VoiceProxy,
    },
    utils::{
        error::Error,
        iradio::{
            declare_async_iradio, def, entry_check, ind, not_implemented, okay, resp_err, shared, sharedmut,
        },
    },
};
use android_hardware_radio::aidl::android::hardware::radio::RadioIndicationType::*;
use android_hardware_radio_voice::aidl::android::hardware::radio::voice::{
    Call as VoiceCall, CallForwardInfo::*, Dial::*, EmergencyCallRouting::*, IRadioVoice::*,
    IRadioVoiceIndication::*, IRadioVoiceResponse::*, LastCallFailCause::*,
    LastCallFailCauseInfo::*, TtyMode::*, UssdModeType::*,
};

use crate::utils::binder_async::{block_on, spawn};
use tokio::sync::{mpsc::Sender, RwLock};
use binder::{BinderFeatures, Strong};
use futures::{select, FutureExt, StreamExt};
use log::info;
use std::{collections::HashMap, sync::Arc};
use zbus::{export::async_trait::async_trait, Connection};

struct Call {
    index: i32,
    proxy: CallProxy<'static>,
    stop_monitoring: Sender<()>,
}

impl Drop for Call {
    fn drop(&mut self) {
        let stop = self.stop_monitoring.clone();
        spawn(async move {
            stop.send(()).await.unwrap_or_default();
        });
    }
}

#[derive(Default)]
pub struct RadioVoiceShared {
    modem_bound: bool,
    response: Option<binder::Strong<dyn IRadioVoiceResponse>>,
    indication: Option<binder::Strong<dyn IRadioVoiceIndication>>,

    modem_proxy: Option<ModemProxy<'static>>,
    ussd_proxy: Option<UssdProxy<'static>>,
    voice_proxy: Option<VoiceProxy<'static>>,

    generation: u64,
    listener: Option<tokio::task::JoinHandle<()>>,
    calls: HashMap<String, Call>,
}

#[derive(Default)]
pub struct RadioVoice {
    pub shared: Arc<RwLock<RadioVoiceShared>>,
}

impl Call {
    async fn new(
        shared_in: &Arc<RwLock<RadioVoiceShared>>,
        path: &str,
        conn: Connection,
        index: i32,
        generation: u64,
    ) -> Result<Self, Error> {
        let (stop_monitoring, stop_monitoring_rx) = tokio::sync::mpsc::channel(1);

        let proxy = CallProxy::builder(&conn).path(path.to_string()).build().await?;
        let call = Call { index, proxy, stop_monitoring };

        let call_state = call.proxy.state().await?;
        if call_state == mm_call_state::TERMINATED {
            return Err(Error::new("Call is terminated"));
        }

        let mm_call_c = call.proxy.clone();
        let shared = shared_in.clone();
        let path = path.to_string();
        spawn(async move {
            let result: Result<(), Error> = async {
                let mut call_state = mm_call_c.receive_state_changed().await;
                let mut stop = stop_monitoring_rx;
                {
                    let shared = shared.read().await;
                    if shared.generation != generation {
                        return Ok(());
                    }
                    shared.notify_call_state_changed();
                }
                info!("Call monitoring started");
                loop {
                    select! {
                        state = call_state.next().fuse() => {
                            let new_state = state.ok_or(Error::noneopt())?.get().await?;
                            info!("Call state: {}", new_state);
                            let mut shared = shared.write().await;
                            if shared.generation != generation {
                                break;
                            }
                            shared.notify_call_state_changed();
                            if new_state == mm_call_state::TERMINATED {
                                shared.calls.remove(path.as_str());
                                break;
                            }
                        },
                        _ = stop.recv().fuse() => break,
                        complete => break,
                    };
                }
            
                Ok(())
            }.await;
            result.unwrap_or_else(|e| e.log());
            info!("Call monitoring stopped");
        });

        Ok(call)
    }

    async fn call_state_mm_to_aidl(&self) -> Option<i32> {
        let mm_state = self.proxy.state().await.ok()?;

        use {mm_call_state::*, VoiceCall::*};
        match mm_state {
            ACTIVE => Some(STATE_ACTIVE),
            DIALING => Some(STATE_DIALING),
            RINGING_IN => Some(STATE_INCOMING),
            RINGING_OUT => Some(STATE_ALERTING),
            HELD => Some(STATE_HOLDING),
            WAITING => Some(STATE_WAITING),
            _ => None,
        }
    }
}

fn next_call_index(used: impl Iterator<Item = i32> + Clone) -> Option<i32> {
    (1..=19).find(|index| !used.clone().any(|current| current == *index))
}

impl RadioVoiceShared {
    fn reset_calls(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
        if !self.calls.is_empty() {
            self.calls.clear();
            self.notify_call_state_changed();
        }
    }

    pub(crate) fn bind(
        shared_in: &Arc<RwLock<RadioVoiceShared>>,
        modem_proxy: &ModemProxy<'static>,
    ) -> Result<(), Error> {
        let conn = modem_proxy.inner().connection();
        let path = modem_proxy.inner().path().to_string();
        let ussd = block_on(UssdProxy::builder(conn).path(path.clone()).build())?;
        let voice = block_on(VoiceProxy::builder(conn).path(path).build())?;
        let mut state = block_on(shared_in.write());
        state.reset_calls();
        state.modem_proxy = Some(modem_proxy.clone());
        state.ussd_proxy = Some(ussd);
        state.voice_proxy = Some(voice.clone());
        state.modem_bound = true;
        let generation = state.generation;
        let shared = shared_in.clone();
        state.listener = Some(spawn(async move {
            let result: Result<(), Error> = async {
                let mut call_added = voice.receive_call_added().await?;
                let mut call_deleted = voice.receive_call_deleted().await?;
                // Voice may appear after the data and SIM interfaces.
                match voice.list_calls().await {
                    Ok(calls) => {
                        for call in calls {
                            Self::add_call(&shared, call.to_string(), generation)
                                .await
                                .unwrap_or_else(|e| e.log());
                        }
                    }
                    Err(e) => log::warn!("Initial call list unavailable: {}", e),
                }
                loop {
                    select! {
                        event = call_added.next().fuse() => {
                            let event = event.ok_or(Error::noneopt())?;
                            let path = event.args()?.call_path().to_string();
                            Self::add_call(&shared, path, generation).await.unwrap_or_else(|e| e.log());
                        },
                        event = call_deleted.next().fuse() => {
                            let event = event.ok_or(Error::noneopt())?;
                            let path = event.args()?.call_path().to_string();
                            let mut state = shared.write().await;
                            if state.generation != generation {
                                break;
                            }
                            if state.calls.remove(&path).is_some() {
                                state.notify_call_state_changed();
                            }
                        },
                        complete => break,
                    }
                }
            
                Ok(())
            }.await;
            result.unwrap_or_else(|e| e.log());
        }));
        Ok(())
    }

    pub(crate) fn unbind(shared_in: &Arc<RwLock<RadioVoiceShared>>) -> Result<(), Error> {
        let mut shared = block_on(shared_in.write());
        shared.reset_calls();
        shared.modem_bound = false;
        shared.modem_proxy = None;
        shared.ussd_proxy = None;
        shared.voice_proxy = None;
        Ok(())
    }

    async fn add_call(
        shared_in: &Arc<RwLock<RadioVoiceShared>>,
        path: String,
        generation: u64,
    ) -> Result<(), Error> {
        let mut shared = shared_in.write().await;
        if shared.generation != generation || !shared.modem_bound {
            return Err(Error::new("Voice modem changed"));
        }
        if shared.calls.contains_key(&path) {
            info!("Call already exists");
            return Ok(());
        }
        let conn = shared.modem_proxy.as_ref().ok_or(Error::noneopt())?.inner().connection().clone();
        let index = next_call_index(shared.calls.values().map(|call| call.index))
            .ok_or(Error::new("No free call index"))?;
        let call = Call::new(shared_in, &path, conn, index, generation).await?;
        shared.calls.insert(path.clone(), call);
        info!("Call added: {:?}", path);
        Ok(())
    }

    fn notify_call_state_changed(&self) -> Option<()> {
        let indication = self.indication.as_ref()?;
        indication.callStateChanged(RadioIndicationType::UNSOLICITED).ok()
    }

    async fn find_call(&self, mm_state: i32) -> Option<&Call> {
        for c in self.calls.values() {
            if c.proxy.state().await.ok() == Some(mm_state) {
                return Some(c);
            }
        }
        None
    }
}

#[async_trait]
impl IRadioVoiceAsyncServer for RadioVoice {
    async fn acceptCall(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, acceptCallResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            if let Some(call) = shared.find_call(mm_call_state::RINGING_IN).await {
                call.proxy.accept().await?;
            } else if shared.find_call(mm_call_state::WAITING).await.is_some() {
                shared.voice_proxy.as_ref().ok_or(Error::noneopt())?.hold_and_accept().await?;
            } else {
                return Err(Error::new("No incoming call"));
            }
        
                Ok(())
            }.await;
        if let Err(e) = result {
            e.log();
            return resp_err!(&self, serial, RadioError::MODEM_ERR, acceptCallResponse);
        }
        okay!(&self, serial, acceptCallResponse)
    }
    async fn cancelPendingUssd(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, cancelPendingUssdResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let ussd_proxy = shared.ussd_proxy.as_ref().ok_or(Error::noneopt())?;
            ussd_proxy.cancel().await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, cancelPendingUssdResponse)
    }
    async fn conference(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, conferenceResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let call = shared.find_call(mm_call_state::HELD).await;
            if let Some(call) = call {
                call.proxy.join_multiparty().await?;
            }
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, conferenceResponse)
    }
    async fn dial(&self, serial: i32, dial_info: &Dial) -> binder::Result<()> {
        entry_check!(&self, serial, dialResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let voice_proxy = shared.voice_proxy.as_ref().ok_or(Error::noneopt())?;
            let mut call_props = HashMap::new();
            call_props.insert("number", dial_info.address.clone().into());
            let generation = shared.generation;
            let path = voice_proxy.create_call(call_props).await?;
            drop(shared);

            RadioVoiceShared::add_call(&self.shared, path.to_string(), generation).await?;

            let shared = shared!(&self);
            if shared.generation != generation {
                return Err(Error::new("Voice modem changed"));
            }
            shared.calls.get(&path.to_string()).ok_or(Error::noneopt())?.proxy.start().await?;

            info!("Dialing: {:?}", path);
        
                Ok(())
            }.await;
        if let Err(e) = result {
            e.log();
            return resp_err!(&self, serial, RadioError::MODEM_ERR, dialResponse);
        }
        okay!(&self, serial, dialResponse)
    }
    async fn emergencyDial(
        &self,
        serial: i32,
        _dial_info: &Dial,
        _categories: i32,
        _urns: &[String],
        _routing: EmergencyCallRouting,
        _has_known_user_intent_emergency: bool,
        _is_testing: bool,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, emergencyDialResponse)
    }
    async fn exitEmergencyCallbackMode(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, exitEmergencyCallbackModeResponse)
    }
    async fn explicitCallTransfer(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, explicitCallTransferResponse);
        let result: Result<(), Error> = async {
            shared!(&self).voice_proxy.as_ref().ok_or(Error::noneopt())?.transfer().await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, explicitCallTransferResponse)
    }
    async fn getCallForwardStatus(
        &self,
        serial: i32,
        _call_info: &CallForwardInfo,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, getCallForwardStatusResponse, def())
    }
    async fn getCallWaiting(&self, serial: i32, _service_class: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getCallWaitingResponse, false, 0);
        let waiting: Result<bool, Error> = async {
            Ok(shared!(&self)
                .voice_proxy
                .as_ref()
                .ok_or(Error::noneopt())?
                .call_waiting_query()
                .await?)
        }.await;
        match waiting {
            Ok(waiting) => okay!(&self, serial, getCallWaitingResponse, waiting, 0),
            Err(e) => {
                e.log();
                resp_err!(&self, serial, RadioError::INTERNAL_ERR, getCallWaitingResponse, false, 0)
            }
        }
    }
    async fn getClip(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getClipResponse, def())
    }
    async fn getClir(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getClirResponse, def(), def())
    }
    async fn getCurrentCalls(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getCurrentCallsResponse, def());
        let mut calls = Vec::new();

        let result: Result<(), Error> = async {
            for call in shared!(&self).calls.values() {
                let proxy = &call.proxy;

                let call_state = call.call_state_mm_to_aidl().await;
                if call_state.is_none() {
                    continue;
                }

                let vcall = VoiceCall::Call {
                    state: call_state.ok_or(Error::noneopt())?,
                    index: call.index,
                    isMpty: proxy.multiparty().await?,
                    isMT: proxy.direction().await? == mm_call_direction::INCOMING,
                    isVoice: true,
                    number: proxy.number().await?,
                    numberPresentation: VoiceCall::PRESENTATION_ALLOWED,
                    namePresentation: VoiceCall::PRESENTATION_ALLOWED,
                    ..Default::default()
                };
                calls.push(vcall);
            }
        
                Ok(())
            }.await;
        if let Err(e) = result {
            e.log();
            return resp_err!(&self, serial, RadioError::MODEM_ERR, getCurrentCallsResponse, def());
        }

        calls.sort_by_key(|call| call.index);
        okay!(&self, serial, getCurrentCallsResponse, &calls)
    }
    async fn getLastCallFailCause(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, getLastCallFailCauseResponse, &def());
        let lcfc = LastCallFailCauseInfo {
            causeCode: LastCallFailCause::OUT_OF_SERVICE,
            vendorCause: "Out of service".to_string(),
        };

        okay!(&self, serial, getLastCallFailCauseResponse, &lcfc)
    }
    async fn getMute(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getMuteResponse, def())
    }
    async fn getPreferredVoicePrivacy(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getPreferredVoicePrivacyResponse, def())
    }
    async fn getTtyMode(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, getTtyModeResponse, def())
    }
    async fn handleStkCallSetupRequestFromSim(
        &self,
        serial: i32,
        _accept: bool,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, handleStkCallSetupRequestFromSimResponse)
    }
    async fn hangup(&self, serial: i32, gsm_index: i32) -> binder::Result<()> {
        entry_check!(&self, serial, hangupConnectionResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let call = shared.calls.values().find(|call| call.index == gsm_index)
                .ok_or(Error::noneopt())?;
            call.proxy.hangup().await?;
        
                Ok(())
            }.await;
        if let Err(e) = result {
            e.log();
            return resp_err!(&self, serial, RadioError::MODEM_ERR, hangupConnectionResponse);
        }
        okay!(&self, serial, hangupConnectionResponse)
    }
    async fn hangupForegroundResumeBackground(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, hangupForegroundResumeBackgroundResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            shared.voice_proxy.as_ref().ok_or(Error::noneopt())?.hangup_and_accept().await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, hangupForegroundResumeBackgroundResponse)
    }
    async fn hangupWaitingOrBackground(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, hangupWaitingOrBackgroundResponse);
        let result: Result<(), Error> = async {
            shared!(&self).voice_proxy.as_ref().ok_or(Error::noneopt())?.hangup_all().await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, hangupWaitingOrBackgroundResponse)
    }
    async fn isVoNrEnabled(&self, serial: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, isVoNrEnabledResponse, def())
    }
    async fn rejectCall(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, rejectCallResponse);
        /* "Send UDUB (user determined user busy) to ringing or waiting call answer)" */
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let call = shared.find_call(mm_call_state::RINGING_IN).await;
            if let Some(call) = call {
                call.proxy.hangup().await?;
            }
            let call = shared.find_call(mm_call_state::WAITING).await;
            if let Some(call) = call {
                call.proxy.hangup().await?;
            }
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, rejectCallResponse)
    }
    async fn responseAcknowledgement(&self) -> binder::Result<()> {
        Ok(())
    }
    async fn sendBurstDtmf(
        &self,
        serial: i32,
        _dtmf: &str,
        _on: i32,
        _off: i32,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, sendBurstDtmfResponse)
    }
    async fn sendCdmaFeatureCode(&self, serial: i32, _feature_code: &str) -> binder::Result<()> {
        not_implemented!(&self, serial, sendCdmaFeatureCodeResponse)
    }
    async fn sendDtmf(&self, serial: i32, s: &str) -> binder::Result<()> {
        entry_check!(&self, serial, sendDtmfResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            shared
                .find_call(mm_call_state::ACTIVE)
                .await
                .ok_or(Error::noneopt())?
                .proxy
                .send_dtmf(s)
                .await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, sendDtmfResponse)
    }
    async fn sendUssd(&self, serial: i32, ussd: &str) -> binder::Result<()> {
        entry_check!(&self, serial, sendUssdResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let ussd_proxy = shared.ussd_proxy.as_ref().ok_or(Error::noneopt())?;
            let state = ussd_proxy.state().await?;
            let response = if state == mm_modem_3gpp_ussd_session_state::USER_RESPONSE {
                info!("Respond ussd: {}", ussd);
                ussd_proxy.respond(ussd).await?
            } else {
                info!("Initiate ussd: {}", ussd);
                ussd_proxy.initiate(ussd).await?
            };
            // Wait 100ms for the state to change
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let mode_type = match ussd_proxy.state().await? {
                mm_modem_3gpp_ussd_session_state::IDLE => UssdModeType::NOTIFY,
                mm_modem_3gpp_ussd_session_state::USER_RESPONSE => UssdModeType::REQUEST,
                _ => UssdModeType::LOCAL_CLIENT,
            };
            drop(shared);

            info!("sendUssd state: {:?} response: {}", state, response);
            ind!(&self).onUssd(RadioIndicationType::UNSOLICITED, mode_type, &response)?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, sendUssdResponse)
    }
    async fn separateConnection(&self, serial: i32, gsm_index: i32) -> binder::Result<()> {
        entry_check!(&self, serial, separateConnectionResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let call = shared.calls.values().find(|call| call.index == gsm_index)
                .ok_or(Error::noneopt())?;
            call.proxy.leave_multiparty().await?;
        
                Ok(())
            }.await;
        if let Err(e) = result {
            e.log();
            return resp_err!(&self, serial, RadioError::MODEM_ERR, separateConnectionResponse);
        }
        okay!(&self, serial, separateConnectionResponse)
    }
    async fn setCallForward(
        &self,
        serial: i32,
        _call_info: &CallForwardInfo,
    ) -> binder::Result<()> {
        not_implemented!(&self, serial, setCallForwardResponse)
    }
    async fn setCallWaiting(
        &self,
        serial: i32,
        enable: bool,
        _svc_class: i32,
    ) -> binder::Result<()> {
        entry_check!(&self, serial, setCallWaitingResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let vp = shared.voice_proxy.as_ref().ok_or(Error::noneopt())?;
            vp.call_waiting_setup(enable).await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, setCallWaitingResponse)
    }
    async fn setClir(&self, serial: i32, _status: i32) -> binder::Result<()> {
        not_implemented!(&self, serial, setClirResponse)
    }
    async fn setMute(&self, serial: i32, _enable: bool) -> binder::Result<()> {
        not_implemented!(&self, serial, setMuteResponse)
    }
    async fn setPreferredVoicePrivacy(&self, serial: i32, _enable: bool) -> binder::Result<()> {
        not_implemented!(&self, serial, setPreferredVoicePrivacyResponse)
    }
    async fn setTtyMode(&self, serial: i32, _mode: TtyMode) -> binder::Result<()> {
        not_implemented!(&self, serial, setTtyModeResponse)
    }
    async fn setVoNrEnabled(&self, serial: i32, _enable: bool) -> binder::Result<()> {
        not_implemented!(&self, serial, setVoNrEnabledResponse)
    }
    async fn startDtmf(&self, serial: i32, s: &str) -> binder::Result<()> {
        entry_check!(&self, serial, startDtmfResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let call = shared.find_call(mm_call_state::ACTIVE).await.ok_or(Error::noneopt())?;
            call.proxy.send_dtmf(s).await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, startDtmfResponse)
    }
    async fn stopDtmf(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, stopDtmfResponse);
        okay!(&self, serial, stopDtmfResponse)
    }
    async fn switchWaitingOrHoldingAndActive(&self, serial: i32) -> binder::Result<()> {
        entry_check!(&self, serial, switchWaitingOrHoldingAndActiveResponse);
        let result: Result<(), Error> = async {
            let shared = shared!(&self);
            let vp = shared.voice_proxy.as_ref().ok_or(Error::noneopt())?;
            vp.hold_and_accept().await?;
        
                Ok(())
            }.await;
        result?;
        okay!(&self, serial, switchWaitingOrHoldingAndActiveResponse)
    }

    async fn setResponseFunctions(
        &self,
        radio_response: &binder::Strong<dyn IRadioVoiceResponse>,
        radio_indication: &binder::Strong<dyn IRadioVoiceIndication>,
    ) -> binder::Result<()> {
        info!("RadioVoice: setResponseFunctions");

        let mut shared = sharedmut!(&self);
        shared.response = Some(radio_response.clone());
        shared.indication = Some(radio_indication.clone());

        Ok(())
    }
}

declare_async_iradio!(RadioVoice, IRadioVoice, BnRadioVoice);
