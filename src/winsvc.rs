//! Windows service entry point (`ubique daemon --service`).

use crate::config::{Config, Mode};
use std::ffi::OsString;
use std::time::Duration;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

const NAME: &str = "ubique";

define_windows_service!(ffi_service_main, service_main);

pub fn run(config_path: Option<std::path::PathBuf>) -> Result<(), String> {
    CONFIG_PATH.set(config_path).ok();
    service_dispatcher::start(NAME, ffi_service_main).map_err(|e| e.to_string())
}

static CONFIG_PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = run_service() {
        crate::info!("service failed: {e}");
    }
}

fn run_service() -> Result<(), String> {
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let handler = move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = service_control_handler::register(NAME, handler).map_err(|e| e.to_string())?;
    let status = |state, accept| ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    };
    handle
        .set_service_status(status(
            ServiceState::Running,
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        ))
        .map_err(|e| e.to_string())?;
    let mode = Mode::System;
    let path = CONFIG_PATH.get().cloned().flatten();
    let (cfg, _) = Config::load(path.as_deref(), mode)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let result = rt.block_on(crate::daemon::run(cfg, mode, async move {
        let _ = stop_rx.changed().await;
    }));
    handle
        .set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty()))
        .map_err(|e| e.to_string())?;
    result
}
