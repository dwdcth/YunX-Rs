use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use tera::Tera;
use yunx_core::{CoreClient, ImportGate, ShareDetail, ShareFile, register_headless_web_handler};
use yunx_downloadd::{Hooks, MagnetInfo, Manager as NormalManager};
use yunx_host::{apply_host_defaults, default_data_dir, set_default_data_dir_env};
use yunx_pluginsys::Manager as PluginManager;

use crate::auth::AuthManager;
use crate::config::WebConfig;

pub const CRED_EXPORT_FORMAT: &str = "yunx-cred-v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialExportFile {
    pub format: String,
    pub platform: String,
    #[serde(default)]
    pub is_video: bool,
    #[serde(default)]
    pub new_account: bool,
    pub credential: String,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Clone)]
pub struct WebRuntime {
    pub core: CoreClient,
    pub normal_dl: Arc<NormalManager>,
    pub plugins: Arc<Mutex<PluginManager>>,
    pub browser_path: Arc<RwLock<Option<String>>>,
    pub data_dir: PathBuf,
}

impl WebRuntime {
    pub fn init_standalone(data_dir_override: Option<PathBuf>) -> Result<Self, String> {
        if let Some(dir) = data_dir_override {
            // SAFETY: Called once at process startup before spawning background threads.
            unsafe {
                std::env::set_var("YUNX_DESKTOP_DATA_DIR", &dir);
            }
        }
        set_default_data_dir_env();
        let data_dir = default_data_dir();

        let browser_path: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        let bp_cb = browser_path.clone();
        register_headless_web_handler(Arc::new(move |req_json: &str| {
            let custom = bp_cb.read().ok().and_then(|g| g.clone()).map(PathBuf::from);
            Some(yunx_cdp::headless_extract_json(custom, req_json))
        }));

        let gate = ImportGate::new();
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
        )?;
        let plugins = Arc::new(Mutex::new(PluginManager::new(data_dir.clone())));

        let rt = Self {
            core,
            normal_dl,
            plugins,
            browser_path,
            data_dir,
        };
        rt.sync_initial_settings_best_effort();
        Ok(rt)
    }

    pub fn sync_initial_settings_best_effort(&self) {
        if let Ok(s) = self.core.settings_list() {
            self.sync_ignore_ssl(s.ignore_ssl_cert);
        }
        if let Some(bp) = self.core.kv_get("settings.browserPath")
            && let Ok(mut g) = self.browser_path.write()
        {
            *g = if bp.trim().is_empty() { None } else { Some(bp) };
        }
    }

    pub fn sync_ignore_ssl(&self, enabled: bool) {
        yunx_host::set_ignore_ssl_cert(enabled);
        self.normal_dl.set_ignore_ssl(enabled);
        if let Ok(m) = self.plugins.lock() {
            m.set_ignore_ssl(enabled);
        }
    }

    pub fn default_save_dir(&self) -> String {
        if let Ok(s) = self.core.settings_list()
            && let Some(d) = s.download_dir_uri
            && !d.trim().is_empty()
        {
            return d.trim_start_matches("file://").to_string();
        }
        self.normal_dl.default_dir()
    }
}

#[derive(Default)]
pub struct CachedShare {
    pub detail: Option<ShareDetail>,
    pub files: Vec<ShareFile>,
    pub crumbs: Vec<(String, String)>,
    pub raw_url: String,
    pub pwd: String,
    pub save_dir: String,
}

pub struct AppState {
    pub runtime: WebRuntime,
    pub config: WebConfig,
    pub auth: AuthManager,
    pub tera: Tera,
    pub version: String,
    pub share_cache: Mutex<CachedShare>,
    pub last_magnet: Mutex<Option<MagnetInfo>>,
}

impl AppState {
    pub fn new(runtime: WebRuntime, config: WebConfig, tera: Tera) -> Self {
        let auth = AuthManager::new(
            config.password.clone(),
            config.is_loopback(),
            config.no_auth,
        );
        Self {
            runtime,
            config,
            auth,
            tera,
            version: env!("CARGO_PKG_VERSION").to_string(),
            share_cache: Mutex::new(CachedShare::default()),
            last_magnet: Mutex::new(None),
        }
    }
}
