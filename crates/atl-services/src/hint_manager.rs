// SPDX-License-Identifier: AGPL-3.0-or-later
//! HintManagerService on a host without ADPF. The client waits for this binder even when the Power HAL rejects hints.

use atl_aidl::aidl::android::os::IHintManager::HintManagerClientData::HintManagerClientData;
use atl_aidl::aidl::android::os::IHintManager::IHintManagerClient::IHintManagerClient;
use atl_aidl::aidl::android::os::IHintManager::SessionCreationReturn::SessionCreationReturn;
use atl_aidl::aidl::android::os::IHintManager::{BnHintManager, IHintManager};
use atl_aidl::aidl::android::os::SessionCreationConfig::SessionCreationConfig;
use atl_aidl::power::aidl::android::hardware::power::{
    ChannelConfig::ChannelConfig, SessionConfig::SessionConfig, SessionTag::SessionTag,
};
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong};

const INTERFACE: &str = "IHintManager";
/// HintManagerService JNI uses -1 when the HAL cannot supply an ADPF update interval.
const UNSUPPORTED_RATE_NANOS: i64 = -1;
/// HintManagerService's MAX_GRAPHICS_PIPELINE_THREADS_COUNT and DEFAULT_MAX_CPU_HEADROOM_THREADS_COUNT.
const MAX_GRAPHICS_PIPELINE_THREADS: i32 = 5;
const MAX_CPU_HEADROOM_THREADS: i32 = 5;

struct HintManagerService;

impl Interface for HintManagerService {}

impl IHintManager for HintManagerService {
    fn r#registerClient(
        &self,
        _client: Option<&Strong<dyn IHintManagerClient>>,
    ) -> binder::Result<Option<HintManagerClientData>> {
        atl_diag::answered(INTERFACE, "registerClient (no ADPF)");
        self.r#getClientData()
    }

    fn r#getClientData(&self) -> binder::Result<Option<HintManagerClientData>> {
        Ok(Some(HintManagerClientData {
            powerHalVersion: 0,
            maxGraphicsPipelineThreads: MAX_GRAPHICS_PIPELINE_THREADS,
            maxCpuHeadroomThreads: MAX_CPU_HEADROOM_THREADS,
            preferredRateNanos: UNSUPPORTED_RATE_NANOS,
            supportInfo: Some(Default::default()),
        }))
    }

    fn r#createHintSessionWithConfig(
        &self,
        _token: Option<&SpIBinder>,
        _tag: SessionTag,
        _creation_config: Option<&SessionCreationConfig>,
        _config: &mut Option<SessionConfig>,
    ) -> binder::Result<Option<SessionCreationReturn>> {
        atl_diag::answered(INTERFACE, "createHintSessionWithConfig (no ADPF)");
        Err(Status::new_exception_str(
            ExceptionCode::UNSUPPORTED_OPERATION,
            Some("PowerHintSessions are not supported!"),
        ))
    }

    fn r#getSessionChannel(
        &self,
        _token: Option<&SpIBinder>,
    ) -> binder::Result<Option<ChannelConfig>> {
        // HintManagerService returns null before inspecting the token when the HAL is below V5.
        Ok(None)
    }

    fn r#closeSessionChannel(&self) -> binder::Result<()> {
        Ok(())
    }
}

/// The performance_hint binder, for addService.
pub fn new_binder() -> SpIBinder {
    BnHintManager::new_binder(HintManagerService, BinderFeatures::default()).as_binder()
}
