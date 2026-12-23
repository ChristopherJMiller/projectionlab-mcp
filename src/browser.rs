use crate::procs;
use anyhow::{Context, Result};
use backoff::{backoff::Backoff, ExponentialBackoffBuilder};
use serde_json::Value;
use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thirtyfour::common::capabilities::desiredcapabilities::PageLoadStrategy;
use thirtyfour::common::capabilities::firefox::FirefoxPreferences;
use thirtyfour::prelude::*;
use tokio::process::{Child, Command};
use tracing::{info, warn};

const PROJECTIONLAB_URL: &str = "https://app.projectionlab.com";
const PLUGINS_SETTINGS_PATH: &str = "/settings/plugins";
const LOGIN_WAIT_TIMEOUT_SECS: u64 = 300; // 5 minutes for user to log in
/// GeckoDriver itself gives up on Firefox after 60s; this is a backstop.
const FIREFOX_LAUNCH_TIMEOUT: Duration = Duration::from_secs(75);
/// How long to wait for a previous server to finish shutting down.
const PROFILE_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Ask ProjectionLab's `appDataSaving` store to persist pending changes and
/// wait until nothing is left unsaved.
const FLUSH_PENDING_SAVES_JS: &str = r#"
    const callback = arguments[arguments.length - 1];
    (async () => {
        const sleep = ms => new Promise(r => setTimeout(r, ms));
        const app = document.querySelector('#app');
        const pinia = app && app.__vue_app__ && app.__vue_app__.config.globalProperties.$pinia;
        const saving = pinia && pinia._s.get('appDataSaving');
        if (!saving) return { skipped: "appDataSaving store not found" };
        const started = Date.now();
        // Edits mark documents dirty via watchers; let them run first. Settings
        // saves are debounced (~30s), so push any pending settings change now.
        await sleep(100);
        if (typeof saving.flushDeferredSettingsChange === 'function') saving.flushDeferredSettingsChange();
        await sleep(50);
        while (saving.hasUnsavedChanges) {
            if (saving.saveError) throw new Error('ProjectionLab failed to save: ' + saving.saveError);
            await saving.savePendingChanges();
            if (!saving.hasUnsavedChanges) break;
            if (Date.now() - started > 30000) {
                throw new Error('Timed out waiting for ProjectionLab to save (pending: ' + Object.keys(saving.dirtyDocuments || {}).join(', ') + ')');
            }
            await sleep(250);
        }
        if (saving.saveError) throw new Error('ProjectionLab failed to save: ' + saving.saveError);
        return { saved: true, ms: Date.now() - started };
    })().then(r => callback(r), e => callback({"__error": (e && e.message) || String(e)}));
"#;

/// How long the app may take to load the user's data.
const APP_LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a login page must stay up before we believe it. A logged-in user
/// passes through `/login` and `/login/loading` while their data loads.
const LOGGED_OUT_AFTER: Duration = Duration::from_secs(8);

/// Where the app is, and whether the user's data is loaded. Reading before then
/// returns an empty export, and `restorePlans` with one would delete every plan.
const APP_PROBE_JS: &str = r#"
    const app = document.querySelector('#app');
    const gp = app && app.__vue_app__ && app.__vue_app__.config.globalProperties;
    const stores = gp && gp.$pinia && gp.$pinia._s;
    const loading = stores && stores.get('appDataLoading');
    return {
        path: location.pathname,
        loaded: !!window.projectionlabPluginAPI && !!(stores && stores.get('plan')) && !(loading && loading.loadingProfileData),
    };
"#;

#[derive(Debug, PartialEq)]
enum AppState {
    Loading,
    LoginPage,
    Ready,
}

fn app_state(probe: &Value) -> AppState {
    let path = probe.get("path").and_then(Value::as_str).unwrap_or("/");
    let on_login = ["/login", "/auth", "/signin"].iter().any(|p| path.starts_with(p));
    if on_login && path != "/login/loading" {
        AppState::LoginPage
    } else if !on_login && path != "/" && probe.get("loaded") == Some(&Value::Bool(true)) {
        AppState::Ready
    } else {
        AppState::Loading
    }
}

/// Returns the path to the persistent Firefox profile directory.
/// Session cookies and login state survive between launches.
fn profile_dir() -> PathBuf {
    let dir = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("projectionlab-mcp")
        .join("firefox-profile");
    std::fs::create_dir_all(&dir).ok();
    dir
}

/// Exclusive ownership of the Firefox profile. The OS releases it when the
/// process dies, however it dies, so while we hold it any other Firefox on the
/// profile is a leftover.
struct ProfileLock {
    _file: File,
}

impl ProfileLock {
    async fn acquire(path: &Path, timeout: Duration) -> Result<Self> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if started.elapsed() < timeout => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(TryLockError::WouldBlock) => {
                    let pid = std::fs::read_to_string(path).unwrap_or_default();
                    anyhow::bail!(
                        "The ProjectionLab browser profile is in use by another projectionlab-mcp process (PID {}). Close that session, then try again.",
                        pid.trim()
                    );
                }
                Err(TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("Failed to lock {}", path.display()))
                }
            }
        }
        // Only for the error message above; the lock itself is what counts.
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(Self { _file: file })
    }
}

/// Manages the Firefox browser session for interacting with ProjectionLab
pub struct BrowserSession {
    driver: Option<WebDriver>,
    api_key: Option<String>,
    geckodriver_process: Option<Child>,
    geckodriver_url: String,
    profile: PathBuf,
    /// Last path navigated to (for skipping redundant navigations)
    last_navigated_path: Option<String>,
    /// Declared last so it is released only after everything else is dropped.
    _profile_lock: ProfileLock,
}

impl BrowserSession {
    /// Creates a new browser session.
    ///
    /// Strategy:
    /// 1. Launch headless Firefox with persistent profile
    /// 2. Navigate to ProjectionLab — if the saved session is valid, we're logged in
    /// 3. If login is needed, quit headless, relaunch visible for manual login, then quit and relaunch headless
    pub async fn new() -> Result<Self> {
        let profile = profile_dir();
        info!("Using Firefox profile: {}", profile.display());

        let lock_path = profile.with_file_name("server.lock");
        let profile_lock = ProfileLock::acquire(&lock_path, PROFILE_LOCK_TIMEOUT).await?;
        procs::reclaim_profile(&profile).await?;

        let (geckodriver_process, geckodriver_url) = Self::start_geckodriver().await?;
        // Built before Firefox launches so that any failure from here on, or
        // cancellation, goes through this session's cleanup.
        let mut session = Self {
            driver: None,
            api_key: None,
            geckodriver_process: Some(geckodriver_process),
            geckodriver_url,
            profile,
            last_navigated_path: None,
            _profile_lock: profile_lock,
        };
        match session.connect().await {
            Ok(()) => Ok(session),
            Err(e) => {
                session.shutdown().await;
                Err(e)
            }
        }
    }

    async fn connect(&mut self) -> Result<()> {
        let session = self;

        // Step 1: Try headless first
        info!("Launching headless Firefox...");
        session.driver = Some(session.launch_firefox(true).await?);

        // Step 2: Check if we're already logged in
        session.driver()?.goto(PROJECTIONLAB_URL).await?;
        if session.wait_for_app().await? {
            info!("Session still valid, staying headless");
            session.read_api_key().await?;
        } else {
            // Step 3: Need manual login — switch to visible browser
            info!("Not logged in, launching visible browser for login...");
            session.quit_firefox().await;
            session.driver = Some(session.launch_firefox(false).await?);
            session.driver()?.goto(PROJECTIONLAB_URL).await?;

            info!("Please log in to ProjectionLab in the browser window.");
            session.wait_for_login().await?;
            session.read_api_key().await?;

            info!("Switching back to headless...");
            session.quit_firefox().await;
            session.driver = Some(session.launch_firefox(true).await?);
            session.driver()?.goto(PROJECTIONLAB_URL).await?;
            anyhow::ensure!(session.wait_for_app().await?, "Logged in, but the session was not kept");
        }

        info!("Ready for API calls (headless)");
        Ok(())
    }

    async fn quit_firefox(&mut self) {
        if let Some(driver) = self.driver.take() {
            let _ = driver.quit().await;
        }
    }

    /// Read the Plugin API key from the settings page, then return home.
    async fn read_api_key(&mut self) -> Result<()> {
        self.navigate_to(PLUGINS_SETTINGS_PATH).await?;
        let started = std::time::Instant::now();
        let key = loop {
            match self.extract_api_key().await {
                Ok(key) => break key,
                Err(e) if started.elapsed() > Duration::from_secs(20) => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        };
        self.api_key = Some(key);
        info!("API key retrieved successfully!");
        self.navigate_to_home().await
    }

    /// Wait until the app has loaded the user's data. Returns false if it
    /// settles on a login page instead.
    async fn wait_for_app(&self) -> Result<bool> {
        let started = std::time::Instant::now();
        let mut on_login_since = None;
        loop {
            // Scripts can fail while a page is being replaced; keep polling.
            let state = match self.execute_js(APP_PROBE_JS).await {
                Ok(probe) => app_state(&probe),
                Err(_) => AppState::Loading,
            };
            match state {
                AppState::Ready => return Ok(true),
                AppState::LoginPage => {
                    let since = on_login_since.get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() > LOGGED_OUT_AFTER {
                        return Ok(false);
                    }
                }
                AppState::Loading => on_login_since = None,
            }
            anyhow::ensure!(
                started.elapsed() < APP_LOAD_TIMEOUT,
                "ProjectionLab did not finish loading within {}s",
                APP_LOAD_TIMEOUT.as_secs()
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Launch a Firefox instance (headless or visible)
    async fn launch_firefox(&self, headless: bool) -> Result<WebDriver> {
        let profile_path = self.profile.to_str().context("Non-UTF8 profile path")?;
        let mut caps = DesiredCapabilities::firefox();
        caps.add_arg("-profile")?;
        caps.add_arg(profile_path)?;
        if headless {
            caps.add_arg("-headless")?;
        }

        // ProjectionLab's offline service worker keeps every release it has cached
        // (12K files in one profile), which stalled page loads and fetches for 30s.
        let mut prefs = FirefoxPreferences::new();
        prefs.set("dom.serviceWorkers.enabled", false)?;
        caps.set_preferences(prefs)?;
        // wait_for_app checks readiness, so there is no need to wait for `load`.
        caps.set_page_load_strategy(PageLoadStrategy::Eager)?;

        let launch = WebDriver::new(&self.geckodriver_url, caps);
        let driver = tokio::time::timeout(FIREFOX_LAUNCH_TIMEOUT, launch)
            .await
            .context("Timed out launching Firefox")?
            .context("Failed to launch Firefox through GeckoDriver")?;
        // Scenario comparisons and Monte Carlo runs exceed WebDriver's 30s default.
        driver
            .set_script_timeout(Duration::from_secs(600))
            .await
            .context("Failed to set script timeout")?;

        Ok(driver)
    }

    /// Start our own GeckoDriver on a free port. An instance already running
    /// elsewhere is never reused: it may be a leftover bound to another Firefox.
    async fn start_geckodriver() -> Result<(Child, String)> {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .context("Failed to find a free port for GeckoDriver")?
            .port();
        info!("Starting GeckoDriver on port {}...", port);

        let mut command = Command::new("geckodriver");
        // Have the kernel stop it if we are SIGKILLed; nothing else would.
        // SAFETY: prctl is async-signal-safe and touches no shared state.
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut child = command
            .args(["--port", &port.to_string()])
            .stdin(std::process::Stdio::null()) // Keep it off the MCP transport
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Failed to start GeckoDriver. Is it installed?")?;

        for _ in 0..50 {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("GeckoDriver exited during startup ({status})");
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                info!("GeckoDriver is ready (PID: {:?})", child.id());
                return Ok((child, format!("http://127.0.0.1:{port}")));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("GeckoDriver started but didn't become ready in time")
    }

    /// Get a reference to the WebDriver, or error if shutdown was called.
    fn driver(&self) -> Result<&WebDriver> {
        self.driver
            .as_ref()
            .context("Browser session has been shut down")
    }

    /// Waits for the user to log in by periodically checking the page without navigating away
    async fn wait_for_login(&self) -> Result<()> {
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(LOGIN_WAIT_TIMEOUT_SECS);

        // Track consecutive failures
        let mut consecutive_failures = 0;
        const MAX_FAILURES: u32 = 3;

        // Configure exponential backoff for retries
        let mut backoff = ExponentialBackoffBuilder::new()
            .with_initial_interval(Duration::from_millis(500))
            .with_max_interval(Duration::from_secs(5))
            .with_multiplier(2.0)
            .with_max_elapsed_time(None) // We handle timeout separately
            .build();

        loop {
            // Check if login timeout has been reached
            if start.elapsed() > timeout {
                anyhow::bail!("Login timeout: User did not log in within {} seconds", LOGIN_WAIT_TIMEOUT_SECS);
            }

            match self.execute_js(APP_PROBE_JS).await {
                Ok(probe) => {
                    // Reset failure counter on success
                    consecutive_failures = 0;
                    backoff.reset();

                    if app_state(&probe) == AppState::Ready {
                        info!("Login detected!");
                        return Ok(());
                    }

                    // Not logged in yet, wait before checking again
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(e) => {
                    consecutive_failures += 1;
                    warn!(
                        "Error checking the page (attempt {}/{}): {}",
                        consecutive_failures, MAX_FAILURES, e
                    );

                    if consecutive_failures >= MAX_FAILURES {
                        anyhow::bail!(
                            "Failed to check the page {} times consecutively. Browser may have crashed or become unresponsive.",
                            MAX_FAILURES
                        );
                    }

                    // Use exponential backoff before retrying
                    if let Some(wait_duration) = backoff.next_backoff() {
                        tokio::time::sleep(wait_duration).await;
                    }
                }
            }
        }
    }

    /// Extracts the API key from the plugins settings page
    async fn extract_api_key(&self) -> Result<String> {
        // Try multiple selectors to find the API key
        // This will need to be adjusted based on the actual DOM structure
        let selectors = vec![
            "input[type='text'][readonly]", // Common pattern for API key inputs
            "input[name='apiKey']",
            "input[id='apiKey']",
            "code", // API keys are often displayed in <code> tags
        ];

        for selector in selectors {
            if let Ok(element) = self.driver()?.find(By::Css(selector)).await {
                if let Ok(value) = element.text().await {
                    if !value.is_empty() && value.len() > 10 {
                        return Ok(value);
                    }
                }

                // Try to get value attribute for inputs
                if let Ok(Some(v)) = element.attr("value").await {
                    if v.len() > 10 {
                        return Ok(v);
                    }
                }
            }
        }

        // If we can't find it with selectors, try executing JavaScript
        let script = r#"
            // Try to find API key in various ways
            const inputs = document.querySelectorAll('input[readonly], input[type="text"]');
            for (const input of inputs) {
                if (input.value && input.value.length > 10) {
                    return input.value;
                }
            }

            // Check code elements
            const codes = document.querySelectorAll('code');
            for (const code of codes) {
                if (code.textContent && code.textContent.length > 10) {
                    return code.textContent;
                }
            }

            return null;
        "#;

        let result = self.driver()?.execute(script, vec![]).await?;

        // Get the JSON value from the script result
        let value = result.json();
        if let Some(api_key_str) = value.as_str() {
            return Ok(api_key_str.to_string());
        }

        anyhow::bail!("Could not find API key on plugins settings page. Please ensure you're on the correct page.")
    }

    /// Returns the cached API key
    pub fn api_key(&self) -> Result<&str> {
        self.api_key
            .as_deref()
            .context("API key not initialized")
    }

    /// Executes a ProjectionLab Plugin API call via JavaScript.
    ///
    /// Most methods take positional arguments followed by an options object
    /// (`{ key }`), e.g. `exportData({ key })`, `restorePlans(plans, { key })`.
    pub async fn call_plugin_api(&self, method: &str, args: Vec<Value>) -> Result<Value> {
        self.call_plugin_api_with_options(method, args, serde_json::Map::new())
            .await
    }

    /// Call a Plugin API method whose trailing options object carries more than
    /// the key, e.g. `updateAccount(id, data, { key, force })`.
    pub async fn call_plugin_api_with_options(
        &self,
        method: &str,
        mut args: Vec<Value>,
        mut options: serde_json::Map<String, Value>,
    ) -> Result<Value> {
        options.insert("key".into(), Value::String(self.api_key()?.to_string()));
        args.push(Value::Object(options));
        self.invoke_plugin_api(method, args).await
    }

    /// Call a Plugin API method that takes a single parameter object which
    /// must itself contain the key, e.g. `updateAccountValues({ accountId, values, key })`.
    pub async fn call_plugin_api_single_object(
        &self,
        method: &str,
        mut params: serde_json::Map<String, Value>,
    ) -> Result<Value> {
        params.insert("key".into(), Value::String(self.api_key()?.to_string()));
        self.invoke_plugin_api(method, vec![Value::Object(params)])
            .await
    }

    async fn invoke_plugin_api(&self, method: &str, args: Vec<Value>) -> Result<Value> {
        // The arguments are embedded as a JSON *string* and parsed with the
        // page's own `window.JSON`. WebDriver runs scripts in a sandbox whose
        // object literals have a different Object.prototype, and ProjectionLab
        // V5 rejects anything that isn't a plain object of the page's realm
        // ("Account values must be an object", "Failed to admit plan document").
        let args_json = serde_json::to_string(&serde_json::to_string(&args)?)?;
        let method_json = serde_json::to_string(method)?;

        // Promise.resolve().then(...) handles both async methods and synchronous
        // ones (e.g. validateApiKey, which returns undefined or throws).
        // The callback is injected as the last argument by WebDriver.
        let script = format!(
            r#"
            const callback = arguments[arguments.length - 1];
            const method = {method};
            const started = Date.now();
            (function attempt() {{
                const api = window.projectionlabPluginAPI;
                if (!api) {{
                    // The app exposes the API shortly after load; wait briefly.
                    if (Date.now() - started < 20000) {{
                        setTimeout(attempt, 100);
                        return;
                    }}
                    callback({{"__error": "window.projectionlabPluginAPI is not available. Are plugins enabled in ProjectionLab settings?"}});
                    return;
                }}
                if (typeof api[method] !== 'function') {{
                    callback({{"__error": "Plugin API method not found: " + method + ". Available: " + Object.keys(api).join(', ')}});
                    return;
                }}
                const args = window.JSON.parse({args});
                Promise.resolve()
                    .then(() => api[method](...args))
                    .then(result => callback(result === undefined ? null : result))
                    .catch(err => callback({{"__error": (err && err.message) || String(err)}}));
            }})();
            "#,
            method = method_json,
            args = args_json
        );

        info!("Executing plugin API call: {}", method);

        let result = self.driver()?.execute_async(&script, vec![]).await
            .context(format!("Failed to execute plugin API method: {}", method))?;

        let value = result.json().clone();

        // Check if the result is an error object from our catch handler
        if let Some(err_msg) = value.get("__error").and_then(|e| e.as_str()) {
            anyhow::bail!("Plugin API error in {}: {}", method, err_msg);
        }

        Ok(value)
    }

    /// Wait until ProjectionLab has saved all pending changes to its backend.
    ///
    /// Plugin API writes update the app's in-memory state immediately but the
    /// app persists them asynchronously. Without this, closing the browser (or
    /// a crash) right after a write can silently lose it.
    pub async fn flush_pending_saves(&self) -> Result<Value> {
        self.execute_js_async(FLUSH_PENDING_SAVES_JS)
            .await
            .context("ProjectionLab did not confirm the save")
    }

    /// Navigate the browser to a path within ProjectionLab (e.g., "/plan/abc123").
    /// Skips navigation if already on the same path.
    pub async fn navigate_to(&mut self, path: &str) -> Result<()> {
        if self.last_navigated_path.as_deref() == Some(path) {
            info!("Already on path: {}, skipping navigation", path);
            return Ok(());
        }
        info!("Navigating to: {}", path);
        // Route inside the app: a full page load is slow and drops app state.
        let script = format!(
            r#"
            const callback = arguments[arguments.length - 1];
            const router = document.querySelector('#app').__vue_app__.config.globalProperties.$router;
            router.push({}).then(() => setTimeout(() => callback(null), 500), e => callback({{"__error": String(e)}}));
            "#,
            serde_json::to_string(path)?
        );
        self.execute_js_async(&script).await?;
        self.last_navigated_path = Some(path.to_string());
        Ok(())
    }

    /// Navigate back to the ProjectionLab home page.
    /// This ensures plugin API calls (exportData, etc.) run in a consistent context
    /// rather than on a plan-specific page which may alter the response.
    pub async fn navigate_to_home(&mut self) -> Result<()> {
        self.navigate_to("/").await
    }

    /// Execute arbitrary JavaScript in the browser and return the result as JSON
    pub async fn execute_js(&self, script: &str) -> Result<Value> {
        info!("Executing JS ({} chars)", script.len());
        let result = self.driver()?.execute(script, vec![]).await
            .context("Failed to execute JavaScript")?;
        Ok(result.json().clone())
    }

    /// Execute async JavaScript (with Promise support) and return the result
    pub async fn execute_js_async(&self, script: &str) -> Result<Value> {
        info!("Executing async JS ({} chars)", script.len());
        let result = self.driver()?.execute_async(script, vec![]).await
            .context("Failed to execute async JavaScript")?;
        let value = result.json().clone();
        if let Some(err_msg) = value.get("__error").and_then(|e| e.as_str()) {
            anyhow::bail!("JavaScript error: {}", err_msg);
        }
        Ok(value)
    }

    /// Wait for a DOM element matching the CSS selector to appear, with timeout
    pub async fn wait_for_element(&self, selector: &str, timeout_secs: u64) -> Result<()> {
        info!("Waiting for element: {} (timeout: {}s)", selector, timeout_secs);
        let script = format!(
            r#"
            const callback = arguments[arguments.length - 1];
            const timeout = {timeout} * 1000;
            const start = Date.now();
            const check = () => {{
                if (document.querySelector("{selector}")) {{
                    callback({{"found": true}});
                }} else if (Date.now() - start > timeout) {{
                    callback({{"__error": "Timeout waiting for element: {selector}"}});
                }} else {{
                    setTimeout(check, 250);
                }}
            }};
            check();
            "#,
            timeout = timeout_secs,
            selector = selector,
        );
        self.driver()?.execute_async(&script, vec![]).await
            .context(format!("Failed waiting for element: {}", selector))?;
        Ok(())
    }

    /// Gracefully shut down: quit the WebDriver session (closes Firefox), then kill GeckoDriver.
    pub async fn shutdown(&mut self) {
        info!("Shutting down browser session...");

        // Don't lose edits ProjectionLab hasn't persisted yet.
        if self.driver.is_some() && self.api_key.is_some() {
            match self.flush_pending_saves().await {
                Ok(v) => info!("Pending saves flushed: {}", v),
                Err(e) => warn!("Could not confirm pending saves before shutdown: {:#}", e),
            }
        }

        // Quit the WebDriver session — this closes the Firefox window
        if let Some(driver) = self.driver.take() {
            if let Err(e) = driver.quit().await {
                warn!("Error quitting WebDriver session: {}", e);
            } else {
                info!("Firefox closed");
            }
        }

        // Covers a Firefox that ignored the quit or never finished launching.
        if let Err(e) = procs::reclaim_profile(&self.profile).await {
            warn!("{:#}", e);
        }

        if let Some(mut child) = self.geckodriver_process.take() {
            match child.kill().await {
                Ok(()) => info!("GeckoDriver stopped"),
                Err(e) => warn!("Error killing GeckoDriver: {}", e),
            }
        }
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        // Dropped without shutdown() (e.g. startup was cancelled). GeckoDriver
        // is killed on drop, but that alone would leave its Firefox running.
        if self.geckodriver_process.is_some() {
            procs::terminate_profile_users(&self.profile);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_is_ready_only_after_data_loads() {
        let state = |path: &str, loaded: bool| app_state(&serde_json::json!({"path": path, "loaded": loaded}));
        // The sequence a logged-in user goes through at startup.
        assert_eq!(state("/", false), AppState::Loading);
        assert_eq!(state("/login", false), AppState::LoginPage);
        assert_eq!(state("/login/loading", false), AppState::Loading);
        assert_eq!(state("/login/loading", true), AppState::Loading);
        assert_eq!(state("/home", false), AppState::Loading);
        assert_eq!(state("/home", true), AppState::Ready);
        // Logged out.
        assert_eq!(state("/login/sign-up", true), AppState::LoginPage);
        assert_eq!(app_state(&Value::Null), AppState::Loading);
    }

    #[tokio::test]
    async fn profile_lock_is_exclusive_and_released_on_drop() {
        let path = std::env::temp_dir().join(format!("projectionlab-mcp-lock-{}", std::process::id()));
        let first = ProfileLock::acquire(&path, Duration::ZERO).await.unwrap();
        let e = ProfileLock::acquire(&path, Duration::ZERO).await.err().unwrap().to_string();
        assert!(e.contains(&std::process::id().to_string()), "{e}");
        drop(first);
        ProfileLock::acquire(&path, Duration::ZERO).await.unwrap();
        std::fs::remove_file(&path).unwrap();
    }
}
