use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex as SyncMutex, Weak};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chromiumoxide::cdp::browser_protocol::page::EventLoadEventFired;
use chromiumoxide::cdp::browser_protocol::target::CloseTargetParams;
use chromiumoxide::detection::{DetectionOptions, default_executable};
use chromiumoxide::error::CdpError;
use chromiumoxide::handler::HandlerConfig;
use chromiumoxide::{Browser as CdpBrowser, Page};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde::Deserialize;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use url::{Position, Url};

use crate::api::Challenge;
use crate::search::{TIMEOUT, format_deadline};
use crate::socks::Forwarder;

pub const CDP_PORT: u16 = 7269;
pub const TABS: usize = 4;
const STARTING: &str = "Chrome is still starting; search again in a few seconds";
const STOPPING: &str = "the browser is stopping";
const LOST_CHROME: &str = "lost the connection to Chrome";
const POLL: Duration = Duration::from_millis(50);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const XVFB_START: Duration = Duration::from_secs(30);
const CHROME_START: Duration = Duration::from_secs(30);
const SNAPSHOT: &str = r#"({status: performance.getEntriesByType('navigation')[0]?.responseStatus ?? 0, html: document.documentElement?.outerHTML ?? "", url: location.href})"#;
// Chrome appends this to TMPDIR, and sun_path holds 108 bytes including the NUL.
const CHROME_TMP_SUFFIX: &str = "/org.chromium.Chromium.XXXXXX/SingletonSocket";

#[derive(Clone)]
pub struct BrowserSettings {
    pub cdp_port: u16,
    pub root: PathBuf,
}

impl BrowserSettings {
    pub fn fixed() -> Self {
        Self {
            cdp_port: CDP_PORT,
            root: PathBuf::from(format!("/dev/shm/scour-{}", unsafe { libc::geteuid() })),
        }
    }
}

#[derive(Deserialize)]
pub struct Rendered {
    pub status: u16,
    pub html: String,
    pub url: String,
}

pub struct Browser {
    settings: BrowserSettings,
    idle: Duration,
    proxy: Option<Url>,
    state: Arc<Mutex<State>>,
    challenges: Arc<SyncMutex<Challenges>>,
    tabs: Arc<Semaphore>,
    starts: SyncMutex<Option<JoinSet<()>>>,
    // Drop the browser state before the root lock, so a new daemon cannot clean under a teardown.
    root: Arc<File>,
}

enum State {
    Idle,
    Running(Session),
    Stopped,
}

struct Session {
    _challenges: ChallengeGuard,
    // Dropping this aborts the supervisor and the CDP handler.
    _supervisor: JoinSet<()>,
    cdp: Arc<CdpBrowser>,
    last_used: Instant,
    _chrome: Group,
    _forwarder: Option<Forwarder>,
    _dir: RunDir,
    _xvfb: Group,
    _display: DisplayLock,
}

#[derive(Default)]
struct Challenges {
    session: Weak<CdpBrowser>,
    port: u16,
    open: Vec<Held>,
}

struct Held {
    page: OpenPage,
    until: Instant,
    row: Challenge,
}

struct ChallengeGuard(Arc<SyncMutex<Challenges>>);

impl Drop for ChallengeGuard {
    fn drop(&mut self) {
        let mut challenges = self.0.lock().expect("browser challenges");
        challenges.open.clear();
        challenges.session = Weak::new();
    }
}

impl Browser {
    pub fn open(
        settings: BrowserSettings,
        idle: Duration,
        proxy: Option<Url>,
    ) -> Result<Self, String> {
        let root = open_root(&settings.root)?;
        Ok(Self {
            settings,
            idle,
            proxy,
            state: Arc::new(Mutex::new(State::Idle)),
            challenges: Arc::default(),
            tabs: Arc::new(Semaphore::new(TABS)),
            starts: SyncMutex::new(Some(JoinSet::new())),
            root: Arc::new(root),
        })
    }

    pub async fn open_tab(&self, deadline: Instant) -> Result<Tab, OpenTabError> {
        let mut retried = false;
        let mut started = None;
        loop {
            let mut state = timeout_at(deadline, self.state.clone().lock_owned())
                .await
                .map_err(|_| STARTING)?;
            if Instant::now() >= deadline {
                return Err(STARTING.into());
            }
            if let Some(cdp) = &started
                && !matches!(&*state, State::Running(session) if Arc::ptr_eq(&session.cdp, cdp))
            {
                return Err(match &*state {
                    State::Stopped => STOPPING,
                    _ => LOST_CHROME,
                }
                .into());
            }
            if let State::Running(session) = &mut *state
                && session.chrome_exited()
            {
                let ended = timeout_at(deadline, end(state, State::Idle)).await;
                if started.is_some() {
                    return Err(LOST_CHROME.into());
                }
                ended.map_err(|_| STARTING)?;
                continue;
            }
            let cdp = match &mut *state {
                State::Running(session) => {
                    session.last_used = Instant::now();
                    session.cdp.clone()
                }
                State::Idle => {
                    let started_session = self.start(state)?;
                    started = Some(
                        timeout_at(deadline, started_session)
                            .await
                            .map_err(|_| STARTING)?
                            .map_err(|_| STOPPING)?
                            .map_err(OpenTabError::Message)?,
                    );
                    continue;
                }
                State::Stopped => return Err(STOPPING.into()),
            };
            drop(state);

            let waiting_since = Instant::now();
            let permit = timeout_at(deadline, self.tabs.clone().acquire_owned())
                .await
                .map_err(|_| {
                    let seconds =
                        rounded_seconds(deadline.saturating_duration_since(waiting_since));
                    OpenTabError::Message(format!(
                        "all {TABS} browser tabs stayed busy for {seconds} s"
                    ))
                })?
                .expect("the tab semaphore stays open");
            let now = Instant::now();
            let page_deadline = deadline.min(now + TIMEOUT);
            let page_timeout = page_deadline.saturating_duration_since(now);
            let timed_out = || OpenTabError::PageTimeout(page_timeout);
            if now >= page_deadline {
                return Err(timed_out());
            }

            let opening_cdp = cdp.clone();
            let proxied = self.proxy.is_some();
            let state = Arc::downgrade(&self.state);
            let root = self.root.clone();
            // new_page gives us the target ID only after initialization. Keep the task
            // and its permit alive past the query deadline so it can close a late target.
            let opening = tokio::spawn(async move {
                let _root = root;
                let page = match timeout(TIMEOUT, opening_cdp.new_page("about:blank")).await {
                    Err(_) | Ok(Err(CdpError::Timeout)) => {
                        // Without the target ID, only ending this session can remove a late target.
                        let session_cdp = Arc::downgrade(&opening_cdp);
                        drop(permit);
                        drop(opening_cdp);
                        if let Some(state) = state.upgrade() {
                            let state = state.lock_owned().await;
                            if matches!(&*state, State::Running(session) if Weak::ptr_eq(&session_cdp, &Arc::downgrade(&session.cdp)))
                            {
                                end(state, State::Idle).await;
                            }
                        }
                        return Err(CdpError::Timeout);
                    }
                    Ok(result) => result?,
                };
                Ok(Tab {
                    open: Some(OpenPage {
                        page,
                        cdp: opening_cdp,
                        permit,
                    }),
                    deadline,
                    page_deadline,
                    page_timeout,
                    proxied,
                })
            });
            match timeout_at(page_deadline, opening).await {
                Ok(Ok(Ok(tab))) if Instant::now() < page_deadline => return Ok(tab),
                Err(_) | Ok(Ok(Ok(_) | Err(CdpError::Timeout))) => return Err(timed_out()),
                Ok(Err(_)) => return Err(LOST_CHROME.into()),
                Ok(Ok(Err(_))) if started.is_some() || retried => return Err(LOST_CHROME.into()),
                Ok(Ok(Err(_))) => {
                    // Chrome can close CDP before try_wait sees its exit.
                    let state = timeout_at(deadline, self.state.clone().lock_owned())
                        .await
                        .map_err(|_| STARTING)?;
                    if matches!(&*state, State::Running(session) if Arc::ptr_eq(&session.cdp, &cdp))
                    {
                        timeout_at(deadline, end(state, State::Idle))
                            .await
                            .map_err(|_| STARTING)?;
                    }
                    retried = true;
                }
            }
        }
    }

    fn start(
        &self,
        mut state: OwnedMutexGuard<State>,
    ) -> Result<oneshot::Receiver<Result<Arc<CdpBrowser>, String>>, OpenTabError> {
        let mut starts = self.starts.lock().expect("browser starts");
        let starts = starts.as_mut().ok_or(STOPPING)?;
        while starts.try_join_next().is_some() {}
        let settings = self.settings.clone();
        let weak_state = Arc::downgrade(&self.state);
        let challenges = self.challenges.clone();
        let idle = self.idle;
        let proxy = self.proxy.clone();
        let root = self.root.clone();
        let (send, receive) = oneshot::channel();
        starts.spawn(async move {
            let _root = root;
            let result = Session::start(&settings, weak_state, challenges, idle, proxy.as_ref())
                .await
                .map(|session| {
                    let cdp = session.cdp.clone();
                    *state = State::Running(session);
                    cdp
                });
            drop(state);
            let _ = send.send(result);
        });
        Ok(receive)
    }

    pub fn hold(
        &self,
        mut tab: Tab,
        engine: &'static str,
        kind: &'static str,
        href: &str,
        rest: Option<(Instant, DateTime<Utc>)>,
        solved: impl Fn(&Rendered) -> bool + Send + 'static,
    ) {
        let Some((until, ready_at)) = rest else {
            return;
        };
        let Ok(url) = Url::parse(href) else { return };
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return;
        }
        let page = tab.open.as_ref().expect("open tab");
        let mut challenges = self.challenges.lock().expect("browser challenges");
        if !Weak::ptr_eq(&challenges.session, &Arc::downgrade(&page.cdp)) {
            return;
        }
        if challenges.open.iter().any(|held| held.row.engine == engine) {
            return;
        }

        let watched_page = page.page.clone();
        let id = page.page.target_id().inner().clone();
        let address = format!("127.0.0.1:{}", challenges.port);
        let row = Challenge {
            live_url: format!(
                "http://{address}/devtools/inspector.html?ws={address}/devtools/page/{id}"
            ),
            id: id.clone(),
            engine: engine.to_owned(),
            kind: kind.to_owned(),
            page_url: format!(
                "{}://{}",
                url.scheme(),
                &url[Position::BeforeHost..Position::AfterPath]
            ),
            expires_at: format_deadline(ready_at),
        };
        challenges.open.push(Held {
            page: tab.open.take().expect("open tab"),
            until,
            row,
        });
        tokio::spawn(watch(
            Arc::downgrade(&self.challenges),
            Arc::downgrade(&self.state),
            id,
            watched_page,
            solved,
        ));
    }

    pub fn move_challenge(&self, engine: &str, rest: Option<(Instant, DateTime<Utc>)>) {
        let Some((until, ready_at)) = rest else {
            return;
        };
        let mut challenges = self.challenges.lock().expect("browser challenges");
        if let Some(held) = challenges
            .open
            .iter_mut()
            .find(|held| held.row.engine == engine)
        {
            held.until = until;
            held.row.expires_at = format_deadline(ready_at);
        }
    }

    pub fn challenges(&self) -> Vec<Challenge> {
        self.challenges
            .lock()
            .expect("browser challenges")
            .open
            .iter()
            .map(|held| held.row.clone())
            .collect()
    }

    pub async fn stop(&self) {
        let starts = self.starts.lock().expect("browser starts").take();
        if let Some(mut starts) = starts {
            starts.shutdown().await;
        }
        end(self.state.clone().lock_owned().await, State::Stopped).await;
    }
}

async fn watch(
    list: Weak<SyncMutex<Challenges>>,
    state: Weak<Mutex<State>>,
    id: String,
    page: Page,
    solved: impl Fn(&Rendered) -> bool,
) {
    let mut loads = page.event_listener::<EventLoadEventFired>().await.ok();
    let mut rendered = None;
    let done = loop {
        let Some(loads) = &mut loads else { break false };
        let until = {
            let Some(list) = list.upgrade() else { return };
            let mut challenges = list.lock().expect("browser challenges");
            // A watch from an ended session cannot remove a target from a new session.
            let Some(index) = challenges.open.iter().position(|held| held.row.id == id) else {
                return;
            };
            let until = challenges.open[index].until;
            if Instant::now() >= until {
                challenges.open.remove(index).page.close();
                return;
            }
            until
        };
        // Check that the challenge is still open after evaluating, then call solved outside its lock.
        if rendered.take().is_some_and(|page| solved(&page)) {
            break true;
        }
        tokio::select! {
            biased;
            _ = sleep_until(until) => {}
            load = loads.next() => {
                if load.is_none() {
                    break false;
                }
                if let Ok(Ok(snapshot)) = timeout(TIMEOUT, page.evaluate(SNAPSHOT)).await {
                    rendered = snapshot.into_value().ok();
                }
            }
        }
    };

    let Some(list) = list.upgrade() else { return };
    let held = {
        let mut challenges = list.lock().expect("browser challenges");
        challenges
            .open
            .iter()
            .position(|held| held.row.id == id)
            .map(|index| challenges.open.remove(index))
    };
    if done && let Some(held) = held {
        // Holding the page keeps the session busy until the idle timer has restarted.
        if let Some(state) = state.upgrade()
            && let State::Running(session) = &mut *state.lock().await
            && Arc::ptr_eq(&session.cdp, &held.page.cdp)
        {
            session.last_used = Instant::now();
        }
        held.page.close();
    }
}

pub enum OpenTabError {
    PageTimeout(Duration),
    Message(String),
}

impl OpenTabError {
    pub fn message(self, url: &Url) -> String {
        match self {
            Self::PageTimeout(wait) => page_timeout_error(url, wait),
            Self::Message(message) => message,
        }
    }
}

impl From<&str> for OpenTabError {
    fn from(message: &str) -> Self {
        Self::Message(message.into())
    }
}

pub struct Tab {
    open: Option<OpenPage>,
    deadline: Instant,
    page_deadline: Instant,
    page_timeout: Duration,
    proxied: bool,
}

struct OpenPage {
    page: Page,
    cdp: Arc<CdpBrowser>,
    permit: OwnedSemaphorePermit,
}

impl OpenPage {
    fn close(self) -> JoinHandle<Result<(), CdpError>> {
        tokio::spawn(async move {
            let OpenPage {
                page,
                cdp,
                permit: _permit,
            } = self;
            // The browser session can acknowledge the close while Chrome tears down the page.
            cdp.execute(CloseTargetParams::new(page.target_id().clone()))
                .await?;
            Ok(())
        })
    }
}

impl Tab {
    pub async fn render(&mut self, url: &Url) -> Result<Rendered, String> {
        let host = url.host_str().unwrap_or("the engine");
        let slow = || page_timeout_error(url, self.page_timeout);
        let cdp_error = |err| match err {
            CdpError::Timeout => slow(),
            _ => LOST_CHROME.into(),
        };
        let page = &self.open.as_ref().expect("open tab").page;
        timeout_at(self.page_deadline, async {
            if Instant::now() >= self.page_deadline {
                return Err(slow());
            }
            page.goto(url.as_str()).await.map_err(|err| match err {
                CdpError::ChromeMessage(text) => connect_error(&text, host, self.proxied),
                _ => cdp_error(err),
            })?;
            let snapshot = page.evaluate(SNAPSHOT).await.map_err(cdp_error)?;
            snapshot
                .into_value()
                .map_err(|_| "cannot read Chrome's rendered page".to_string())
        })
        .await
        .map_err(|_| slow())?
    }

    pub async fn close(mut self) -> Result<(), OpenTabError> {
        let closed = self.open.take().expect("open tab").close();
        let slow = || OpenTabError::PageTimeout(self.page_timeout);
        timeout_at(self.deadline, closed)
            .await
            .map_err(|_| slow())?
            .map_err(|_| LOST_CHROME)?
            .map_err(|err| match err {
                CdpError::Timeout => slow(),
                _ => LOST_CHROME.into(),
            })
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        if let Some(open) = self.open.take() {
            open.close();
        }
    }
}

fn page_timeout_error(url: &Url, wait: Duration) -> String {
    let host = url.host_str().unwrap_or("the engine");
    format!("no answer from {host} in {} s", rounded_seconds(wait))
}

fn rounded_seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() != 0)
}

impl Session {
    async fn start(
        settings: &BrowserSettings,
        state: Weak<Mutex<State>>,
        challenges: Arc<SyncMutex<Challenges>>,
        idle: Duration,
        proxy: Option<&Url>,
    ) -> Result<Self, String> {
        let port = settings.cdp_port;
        if port != 0 {
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|err| match err.kind() {
                io::ErrorKind::AddrInUse => format!("127.0.0.1:{port} is in use"),
                _ => format!("cannot bind CDP at 127.0.0.1:{port}: {err}"),
            })?;
        }
        // Locals drop in reverse declaration order if startup fails.
        let display_lock;
        let mut xvfb;
        let run = RunDir::new(&settings.root)?;
        let mut forwarder = None;
        let mut chrome;
        let dir = &run.0;
        let deadline = Instant::now() + XVFB_START;
        let (n, lock) = DisplayLock::reserve()?;
        display_lock = lock;
        let display = format!(":{n}");
        let ready = dir.join("display");
        let cannot_start = |err| format!("cannot start Xvfb: {err}");
        let mut command = Command::new("Xvfb");
        command
            .arg(&display)
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1366x768x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(File::create(&ready).map_err(cannot_start)?)
            .stderr(Stdio::null());
        xvfb = Group::spawn(&mut command, libc::SIGTERM).map_err(cannot_start)?;
        timeout_at(deadline, async {
            loop {
                if let Some(status) = xvfb.0.try_wait().map_err(cannot_start)? {
                    return Err(format!("Xvfb exited with {status}"));
                }
                if fs::read_to_string(&ready).is_ok_and(|text| text.trim().parse() == Ok(n)) {
                    return Ok(());
                }
                sleep(POLL).await;
            }
        })
        .await
        .map_err(|_| format!("Xvfb did not start in {} s", XVFB_START.as_secs()))??;

        let executable = default_executable(DetectionOptions {
            msedge: false,
            unstable: false,
        })
        .map_err(|_| "cannot find Chrome; set CHROME or install chromium")?;
        let proxy_server = match proxy {
            Some(url) => chrome_proxy_server(url),
            None => {
                let started = crate::socks::start()
                    .await
                    .map_err(|err| format!("cannot start the IPv4 forwarder: {err}"))?;
                let server = format!("socks5://127.0.0.1:{}", started.port);
                forwarder = Some(started);
                server
            }
        };
        let resolver = resolver_rules(proxy);
        let deadline = Instant::now() + CHROME_START;
        let mut profile_arg = OsString::from("--user-data-dir=");
        profile_arg.push(dir.join("profile"));
        let mut command = Command::new(executable);
        command
            .env("DISPLAY", display)
            // Chrome's crash dumps, NSS database and font cache must stay in the run directory.
            .env("HOME", dir.join("home"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("TMPDIR", dir.join("tmp"))
            // Either variable moves the crash database outside the run directory.
            .env_remove("CHROME_CONFIG_HOME")
            .env_remove("BREAKPAD_DUMP_LOCATION")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XAUTHORITY")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .arg(format!("--remote-debugging-port={port}"))
            .arg(profile_arg)
            .arg(format!("--proxy-server={proxy_server}"))
            .arg("--proxy-bypass-list=<-loopback>")
            .arg(format!("--host-resolver-rules={resolver}"))
            .args([
                "--no-sandbox",
                "--remote-debugging-address=127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-extensions",
                "--disable-background-networking",
                "--disable-features=AimEnabled,NetworkTimeServiceQuerying,OptimizationHints,PreconnectToSearch,SearchEnginePreconnect2,SafeBrowsingHashPrefixRealTimeLookups",
                "--enable-features=SkipListAccountsWithoutGaiaCookies",
                "--disable-sync",
                "--disable-component-update",
                "--disable-default-apps",
                "--safebrowsing-disable-auto-update",
                "--disable-gpu",
                "--lang=en-US",
                "--window-size=1366,768",
                "--password-store=basic",
                "--use-mock-keychain",
                "--ozone-platform=x11",
                "about:blank",
            ]);
        chrome = Group::spawn(&mut command, libc::SIGKILL)
            .map_err(|err| format!("cannot start Chrome: {err}"))?;
        let (cdp, handler, port) = connect(&mut chrome.0, port, deadline).await?;
        let cdp = Arc::new(cdp);
        let mut supervisor = JoinSet::new();
        supervisor.spawn(supervise(state, Arc::downgrade(&cdp), handler, idle));
        {
            let mut challenges = challenges.lock().expect("browser challenges");
            challenges.session = Arc::downgrade(&cdp);
            challenges.port = port;
        }
        Ok(Self {
            _challenges: ChallengeGuard(challenges),
            _supervisor: supervisor,
            cdp,
            last_used: Instant::now(),
            _chrome: chrome,
            _forwarder: forwarder,
            _dir: run,
            _xvfb: xvfb,
            _display: display_lock,
        })
    }

    fn busy(&self) -> bool {
        // Queries and open challenge tabs hold a clone while they use the browser.
        Arc::strong_count(&self.cdp) > 1
    }

    fn chrome_exited(&mut self) -> bool {
        self._chrome
            .0
            .try_wait()
            .is_ok_and(|status| status.is_some())
    }
}

fn chrome_proxy_server(url: &Url) -> String {
    let address = crate::config::proxy_address(url);
    if url.scheme() == "socks5h" {
        // Chrome rejects socks5h. Its socks5:// sends the host name to the proxy.
        address.replacen("socks5h://", "socks5://", 1)
    } else {
        address
    }
}

fn resolver_rules(proxy: Option<&Url>) -> String {
    let mut rules = String::from("MAP * ~NOTFOUND , EXCLUDE 127.0.0.1");
    if let Some(host) = proxy.map(proxy_host)
        && host != "127.0.0.1"
    {
        rules.push_str(&format!(" , EXCLUDE {host}"));
    }
    rules
}

fn proxy_host(url: &Url) -> String {
    let host = url.host_str().expect("validated proxy host");
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .to_string()
}

fn connect_error(text: &str, host: &str, proxied: bool) -> String {
    if text.contains("ERR_PROXY_CONNECTION_FAILED") {
        if proxied {
            "cannot connect to the proxy".to_string()
        } else {
            format!("cannot connect to {host}")
        }
    } else if text.contains("ERR_SOCKS_CONNECTION_FAILED")
        || (proxied && text.contains("ERR_TUNNEL_CONNECTION_FAILED"))
    {
        if proxied {
            format!("the proxy cannot connect to {host}")
        } else {
            format!("cannot connect to {host} over IPv4")
        }
    } else {
        format!("cannot connect to {host}")
    }
}

async fn supervise(
    state: Weak<Mutex<State>>,
    cdp: Weak<CdpBrowser>,
    mut handler: JoinSet<()>,
    idle: Duration,
) {
    loop {
        let Some(browser) = state.upgrade() else {
            return;
        };
        let deadline = {
            let state = browser.lock().await;
            match &*state {
                State::Running(session) if Weak::ptr_eq(&cdp, &Arc::downgrade(&session.cdp)) => {
                    if session.busy() {
                        Instant::now() + idle
                    } else {
                        session.last_used + idle
                    }
                }
                _ => return,
            }
        };
        tokio::select! {
            _ = handler.join_next() => {
                let Some(browser) = state.upgrade() else {
                    return;
                };
                let guard = browser.lock_owned().await;
                if matches!(&*guard, State::Running(session) if Weak::ptr_eq(&cdp, &Arc::downgrade(&session.cdp)))
                {
                    end(guard, State::Idle).await;
                }
                return;
            }
            _ = sleep_until(deadline) => {
                let Some(browser) = state.upgrade() else {
                    return;
                };
                let guard = browser.lock_owned().await;
                match &*guard {
                    State::Running(session)
                        if Weak::ptr_eq(&cdp, &Arc::downgrade(&session.cdp))
                            && (session.busy()
                                || session.last_used + idle > Instant::now()) =>
                    {
                        drop(guard);
                        continue;
                    }
                    State::Running(session)
                        if Weak::ptr_eq(&cdp, &Arc::downgrade(&session.cdp)) =>
                    {
                        end(guard, State::Idle).await;
                        return;
                    }
                    _ => return,
                }
            }
        }
    }
}

async fn end(mut guard: OwnedMutexGuard<State>, next: State) {
    let old = std::mem::replace(&mut *guard, next);
    if let State::Running(session) = old {
        // Keep the lock until the old session is gone, so a new start never overlaps its teardown.
        let _ = tokio::task::spawn_blocking(move || {
            drop(session);
            drop(guard);
        })
        .await;
    }
}

fn open_root(path: &Path) -> Result<File, String> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(format!(
                "cannot make the browser directory {}: {err}",
                path.display()
            ));
        }
    }
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| match err.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => format!(
                "cannot use {}: it is not a directory of this user",
                path.display()
            ),
            _ => format!("cannot use {}: {err}", path.display()),
        })?;
    let meta = root
        .metadata()
        .map_err(|err| format!("cannot use {}: {err}", path.display()))?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(format!(
            "cannot use {}: it is not a directory of this user",
            path.display()
        ));
    }
    match root.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(format!(
                "{} is in use by another scour daemon",
                path.display()
            ));
        }
        Err(TryLockError::Error(err)) => {
            return Err(format!("cannot lock {}: {err}", path.display()));
        }
    }
    clean_root(&root, path)?;
    Ok(root)
}

fn clean_root(root: &File, path: &Path) -> Result<(), String> {
    // Read and remove through the locked descriptor, so a renamed root path cannot redirect us.
    let opened = PathBuf::from(format!("/proc/self/fd/{}", root.as_raw_fd()));
    let entries =
        fs::read_dir(&opened).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let name = entry.file_name();
        if let Some(pid) = name
            .to_string_lossy()
            .split_once('-')
            .and_then(|(pid, _)| pid.parse::<libc::pid_t>().ok())
            && (pid == std::process::id() as libc::pid_t || !alive(pid))
        {
            remove_x_locks(pid);
        }
        remove_entry(&entry.path(), &path.join(&name))?;
    }
    Ok(())
}

fn alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return true;
    }
    (unsafe { libc::kill(pid, 0) == 0 })
        || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn remove_x_locks(pid: libc::pid_t) {
    let owner = format!("{pid:>10}\n");
    for n in 0..100 {
        let path = format!("/tmp/.X{n}-lock");
        if read_lock(Path::new(&path)).is_some_and(|text| text == owner) {
            let _ = fs::remove_file(path);
        }
    }
}

fn read_lock(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    let mut text = String::new();
    file.take(64).read_to_string(&mut text).ok()?;
    Some(text)
}

fn remove_entry(entry: &Path, path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(entry) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("cannot delete {}: {err}", path.display())),
    };
    let result = if meta.file_type().is_dir() {
        fs::remove_dir_all(entry)
    } else {
        fs::remove_file(entry)
    };
    result.map_err(|err| format!("cannot delete {}: {err}", path.display()))
}

async fn connect(
    chrome: &mut Child,
    port: u16,
    deadline: Instant,
) -> Result<(CdpBrowser, JoinSet<()>, u16), String> {
    let mut stderr = BufReader::new(chrome.stderr.take().expect("Chrome stderr pipe"));
    let (send, receive) = oneshot::channel();
    thread::Builder::new()
        .spawn(move || {
            let url = stderr
                .by_ref()
                .split(b'\n')
                .map_while(Result::ok)
                .find_map(|line| {
                    let line = std::str::from_utf8(&line).ok()?.trim();
                    let (_, url) = line.split_once("DevTools listening on ")?;
                    Some(url.to_owned())
                });
            let _ = send.send(url);
            let _ = io::copy(&mut stderr, &mut io::sink());
        })
        .map_err(|err| format!("cannot read Chrome's CDP address: {err}"))?;
    let url = timeout_at(deadline, async {
        if let Ok(Some(url)) = receive.await {
            return Ok(url);
        }
        loop {
            if let Some(status) = chrome
                .try_wait()
                .map_err(|err| format!("cannot wait for Chrome: {err}"))?
            {
                return Err(format!("Chrome exited with {status} before it opened CDP"));
            }
            sleep(POLL).await;
        }
    })
    .await
    .map_err(|_| format!("Chrome did not open CDP in {} s", CHROME_START.as_secs()))??;

    let invalid = "Chrome returned an invalid CDP URL";
    let (authority, id) = url
        .strip_prefix("ws://")
        .and_then(|url| url.split_once("/devtools/browser/"))
        .ok_or(invalid)?;
    let address: SocketAddr = authority.parse().map_err(|_| invalid)?;
    // Chrome can fall back to [::1] if another process binds the IPv4 port.
    if address.ip() != Ipv4Addr::LOCALHOST {
        return Err(format!("Chrome opened CDP on {address}, not on 127.0.0.1"));
    }
    let valid_id = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if address.port() == 0 || !valid_id {
        return Err(invalid.into());
    }
    if port != 0 && address.port() != port {
        return Err(format!(
            "Chrome opened CDP at {address}, expected 127.0.0.1:{port}"
        ));
    }
    // The default ignores certificate errors; search pages must verify TLS.
    let config = HandlerConfig {
        ignore_https_errors: false,
        ..Default::default()
    };
    let (mut cdp, mut stream) = timeout_at(deadline, CdpBrowser::connect_with_config(url, config))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| format!("cannot connect to Chrome over CDP at {address}"))?;
    let mut handler = JoinSet::new();
    handler.spawn(async move {
        // A fatal handler error closes its channels, so pending calls fail at once.
        while matches!(stream.next().await, Some(Ok(()))) {}
    });
    // CDP-created tabs use the default profile unless we set a query context.
    timeout_at(deadline, cdp.start_incognito_context())
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or("cannot create the query context in Chrome")?;
    Ok((cdp, handler, address.port()))
}

struct Group(Child, libc::c_int);

impl Group {
    fn spawn(command: &mut Command, stop_signal: libc::c_int) -> io::Result<Self> {
        let parent = std::process::id() as libc::pid_t;
        // PDEATHSIG fires when the thread that spawned the child exits. Spawn children only on the
        // runtime thread: `main` keeps the current_thread runtime, and pool threads retire.
        unsafe {
            command.pre_exec(move || {
                let death_signal = libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    stop_signal as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                );
                if death_signal == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let child = command.process_group(0).stdin(Stdio::null()).spawn()?;
        Ok(Self(child, stop_signal))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let group = -(self.0.id() as i32);
        unsafe { libc::kill(group, self.1) };
        let deadline = std::time::Instant::now() + STOP_TIMEOUT;
        while std::time::Instant::now() < deadline {
            let _ = self.0.try_wait();
            if unsafe { libc::kill(group, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            thread::sleep(POLL);
        }
        if self.1 == libc::SIGTERM {
            unsafe { libc::kill(group, libc::SIGKILL) };
        }
        let _ = self.0.wait();
    }
}

struct RunDir(PathBuf);

impl RunDir {
    fn new(root: &Path) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = root.join(format!("{}-{nanos}", std::process::id()));
        let failed = |err| format!("cannot make the browser directory: {err}");
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(failed)?;
        let dir = Self(path);
        let tmp = dir.0.join("tmp");
        // The kernel limit is 108 bytes including the NUL terminator.
        if tmp.as_os_str().len() + CHROME_TMP_SUFFIX.len() > 107 {
            return Err(format!(
                "cannot use the browser directory {}: the path is too long for Chrome",
                dir.0.display()
            ));
        }
        fs::create_dir(&tmp).map_err(failed)?;
        for name in ["home", "config", "cache", "data"] {
            fs::create_dir(dir.0.join(name)).map_err(failed)?;
        }
        Ok(dir)
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DisplayLock(PathBuf);

impl DisplayLock {
    fn reserve() -> Result<(u8, Self), String> {
        let unix = fs::read_to_string("/proc/net/unix")
            .map_err(|err| format!("cannot read X sockets: {err}"))?;
        for n in 0..100 {
            let socket = format!("/tmp/.X11-unix/X{n}");
            let abstract_socket = format!(" @{socket}");
            if unix.lines().any(|line| line.ends_with(&abstract_socket)) {
                continue;
            }
            let failed = |err| format!("cannot lock X display :{n}: {err}");
            match fs::symlink_metadata(&socket) {
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(failed(err)),
            }
            let path = PathBuf::from(format!("/tmp/.X{n}-lock"));
            // Xvfb does not acquire its own lock with -displayfd.
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&path)
            {
                Ok(mut file) => {
                    let lock = Self(path);
                    writeln!(file, "{:>10}", std::process::id()).map_err(failed)?;
                    return Ok((n, lock));
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(failed(err)),
            }
        }
        Err("no free X display from :0 to :99".into())
    }
}

impl Drop for DisplayLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::connect_error;

    #[test]
    fn a_forwarder_error_without_a_proxy_does_not_name_the_proxy() {
        let text = "net::ERR_PROXY_CONNECTION_FAILED";
        assert_eq!(
            connect_error(text, "engine.test", false),
            "cannot connect to engine.test"
        );
        assert_eq!(
            connect_error(text, "engine.test", true),
            "cannot connect to the proxy"
        );
    }
}
