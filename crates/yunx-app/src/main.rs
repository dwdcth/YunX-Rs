mod app;
mod bus;
mod theme;
mod views;

use std::sync::{Arc, Mutex, RwLock};

use cpui_desktop::{Acquired, SingleInstance};
use yunx_core::{CoreClient, ImportGate, register_headless_web_handler};
use yunx_downloadd::{Hooks, Manager as NormalManager};
use yunx_host::{
    apply_host_defaults, default_data_dir, set_default_data_dir_env,
};
use yunx_host::legacy_import::arm_import_gate_if_needed;
use yunx_pluginsys::Manager as PluginManager;

use crate::app::{APP_ID, YunxApp};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("serve") {
        if let Err(e) = yunx_web::run_cli_serve(&args[2..]) {
            eprintln!("[yunx serve] error: {e}");
            std::process::exit(1);
        }
        return;
    }

    set_default_data_dir_env();

    let single = match SingleInstance::acquire(APP_ID) {
        Ok(Acquired::Held(inst)) => Some(inst),
        Ok(Acquired::Forwarded) => return,
        Err(e) => {
            eprintln!("[yunx] single-instance warning: {e}");
            None
        }
    };

    let data_dir = default_data_dir();
    let browser_path_shared: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));

    // Wire the pure-Rust core's headless browser callback to system Chromium CDP (--headless=new).
    // Never re-enter the core command channel from inside this callback.
    let bp_cb = browser_path_shared.clone();
    register_headless_web_handler(Arc::new(move |req_json: &str| {
        let custom = bp_cb
            .read()
            .ok()
            .and_then(|g| g.clone())
            .map(std::path::PathBuf::from);
        Some(yunx_cdp::headless_extract_json(custom, req_json))
    }));

    let gate = ImportGate::new();
    arm_import_gate_if_needed(&gate);

    let core = CoreClient::new(gate);
    core.set_on_first_open(apply_host_defaults);

    let c_kv = core.clone();
    let c_call = core.clone();
    let normal_dl = NormalManager::init(
        data_dir.clone(),
        Hooks {
            kv_get: Some(Arc::new(move |k| c_kv.kv_get(k))),
            call: Some(Arc::new(move |req| {
                c_call.call_raw(req).map_err(|e| e.to_string())
            })),
        },
    )
    .expect("init yunx-downloadd");

    let plugins = Arc::new(Mutex::new(PluginManager::new(data_dir)));

    let yunx_app = YunxApp::new(core, normal_dl, plugins, browser_path_shared, single);
    let options = YunxApp::main_window_options();
    if let Err(e) = cpui::run(options, yunx_app) {
        eprintln!("[yunx] fatal error: {e}");
        std::process::exit(1);
    }
}
