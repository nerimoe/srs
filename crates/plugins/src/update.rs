//! Built-in `update` plugin (`provides = ["update"]`, config section `[update]`).
//!
//! In the background after startup, it checks `srs.exe` (manifest at `[update] url`) and each plugin
//! DLL that says where its updates are (`Plugin::UPDATE_URL`, `SRS_PLUGIN_UPDATE_URL`), all the same
//! way: fetches the JSON update manifest, compares versions (plus commit/hash for rolling
//! pre-release manifests), downloads the new file, verifies its SHA-256 digest and x64 PE header,
//! for a plugin also the name it registers with (from a copy that is loaded but not started), and
//! swaps it into place so the next launch uses it. For a
//! plugin that is the DLL in the plugins folder; srs runs a copy of it, which is left alone.
//!
//! A plugin DLL that srs does not load, as it is for another interface of srs, is checked like
//! the others if it says in its file where its updates are: a new version may be one for this srs.
//!
//! Any external plugin declaring `provides = ["update"]` replaces it.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use srs_plugin::settings::{Setting, Table};
use srs_plugin::srs::{Srs, Updatable};
use srs_plugin::web::{Http, Page, Response, WebUi};
use srs_plugin::{
    config, text, Ctx, MergeMode, Plugin, Result, State, Stop, Subscription, Update as PluginUpdate,
};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts, HTTP_STATUS_OK, HTTP_STATUS_PARTIAL_CONTENT,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_CONTENT_RANGE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};
use winhook::dprintf;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::exports::{inspect, Dll};

const CURRENT_TARGET: &str = "x86_64-pc-windows-msvc";
const STARTUP_DELAY: Duration = Duration::from_secs(3);
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_BINARY_BYTES: usize = 64 * 1024 * 1024;
const SELF_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SELF_CHECK_OUTPUT: usize = 8 * 1024;
/// What `[update] skip` calls srs.exe itself. No plugin can have that name.
const SRS: &str = "srs";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static UPDATE_SEQ: AtomicU32 = AtomicU32::new(1);

config! {
    #[name(en = "Updates", zh = "自动更新", ja = "自動更新")]
    #[doc(
        en = "Checks in the background for new versions of srs.exe and of plugins that declare an update address, then downloads and installs them. They take effect at the next start.
              When turned off, srs never connects to check for updates.",
        zh = "启动后在后台检查 srs.exe 和已声明更新地址的插件的新版本，下载并替换，下次启动时生效。
              关闭时不会联网检查更新。",
        ja = "起動後にバックグラウンドで srs.exe と、更新元を宣言しているプラグインの新しいバージョンを確認し、ダウンロードして置き換えます。次回起動時に反映されます。
              オフにすると更新を確認しません。",
    )]
    pub struct Settings {
        #[name(en = "Manifest URL", zh = "更新清单地址", ja = "更新マニフェスト URL")]
        #[doc(
            en = "The address of the update manifest (JSON) of srs.exe, such as update.json of GitHub Releases. Must be an https:// address. Empty: srs.exe is not updated; plugins are unaffected.",
            zh = "srs.exe 更新清单（JSON）的地址，例如 GitHub Releases 中的 update.json，须为 https:// 地址。留空则不更新 srs.exe，插件不受影响。",
            ja = "最新の srs.exe を示す JSON マニフェストの URL（GitHub Releases の update.json など）。https:// のアドレスに限ります。空欄にすると srs.exe は更新せず、プラグインは更新します。",
        )]
        url: String = "https://github.com/nerimoe/srs/releases/latest/download/update.json",
        #[name(en = "Mirror", zh = "镜像", ja = "ミラー")]
        #[doc(
            en = "A prefix added to every download address, such as the GitHub proxy https://ghproxy.net/. Must be an https:// address. Empty: direct download.",
            zh = "加在每个下载地址之前的前缀，例如 GitHub 代理 https://ghproxy.net/，须为 https:// 地址。留空则直接下载。",
            ja = "更新をダウンロードするすべてのアドレスの前に付けます。GitHub のプロキシなら https://ghproxy.net/ など。https:// のアドレスです。空欄なら直接ダウンロードします。",
        )]
        mirror: String = "",
        #[name(en = "Not to update", zh = "不更新", ja = "更新しない")]
        #[doc(
            en = "Items that are not updated: srs for srs.exe, otherwise the name of a plugin.",
            zh = "不更新的项目：srs 代表 srs.exe，其余为插件名。",
            ja = "更新しないもの：srs は srs.exe 自身、それ以外はプラグインの名前です。",
        )]
        skip: Vec<String> = [] as [&str; 0],
        #[name(en = "Manifests of plugins", zh = "插件的更新清单", ja = "プラグインの更新マニフェスト")]
        #[doc(
            en = "The address of the update manifest of each plugin, by the name of the plugin. Every plugin that declares an update address is listed below with that address; set another one to change where its updates come from, for example its beta manifest. Must be an https:// address. The address for srs.exe is set in \"Manifest URL\".",
            zh = "各插件的更新清单地址，键名为插件名。已声明更新地址的插件都列在下面，值是插件自身声明的地址；改成别的地址即可更换该插件的更新来源，例如改用测试版清单。须为 https:// 地址。srs.exe 的地址在“更新清单地址”中设置。",
            ja = "各プラグインの更新マニフェストのアドレス。キーはプラグインの名前です。更新元を宣言しているプラグインは、その宣言したアドレスとともに以下に並びます。別のアドレスにすると、そのプラグインの更新元が変わります（ベータ版のマニフェストなど）。https:// のアドレスに限ります。srs.exe のものは上の url です。",
        )]
        urls: Table<String>,
    }
}

/// What of the settings the updates depend on.
type Key = (String, String, Vec<String>, BTreeMap<String, String>);

impl Settings {
    fn key(&self) -> Key {
        let urls = self.urls.iter().map(|(name, url)| (name.clone(), url.trim().to_string()));
        (
            self.url.trim().to_string(),
            self.mirror.trim().to_string(),
            self.skip.clone(),
            urls.collect(),
        )
    }
}

pub struct Updater {
    settings: Key,
    /// Keeps the settings of `urls` described.
    _described: Subscription,
}

/// The setting of `urls` for the plugin `name`: the address that the plugin declares, until the
/// user sets another. It needs no text of its own: its key is the name, and `urls` says the rest.
fn manifest_setting(name: &str, url: &str) -> Setting {
    Setting::new(format!("urls.{name}"), Some(url.to_string()))
}

/// Tells the user, in the config, of a setting in `urls` for each plugin that says where its
/// updates are, so that its name and its address are there to read and to change.
fn describe(ctx: Ctx, srs: &Srs) -> Result<Subscription> {
    // srs says the same list again whenever plugins have settled, also after this has described.
    let told: Mutex<Option<Vec<(String, String)>>> = Mutex::default();
    srs.on_updatable(move |plugins| {
        let plugins = plugins.into_iter().filter(|p| p.name != SRS);
        let now: Vec<(String, String)> = plugins.map(|p| (p.name, p.url)).collect();
        let mut told = told.lock().unwrap();
        if told.as_ref() != Some(&now) {
            let all: Vec<Setting> =
                now.iter().map(|(name, url)| manifest_setting(name, url)).collect();
            let _ = ctx.describe_settings(&all);
            *told = Some(now);
        }
    })
}

impl Plugin for Updater {
    const NAME: &'static str = "update";
    const CATEGORY: srs_plugin::Category = srs_sega::category::SRS;
    const PROVIDES: &'static [&'static str] = &["update"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("update")?;
        let key = settings.key();
        let described = describe(ctx, &srs)?;
        if srs.describing()? || !allowed("UPDATE") {
            return Ok(Self { settings: key, _described: described });
        }
        let exe = Exe {
            manifest: key.0.clone(),
            version: srs.version().unwrap_or_default(),
            commit: srs.commit().unwrap_or_default(),
        };
        let lang = srs.language().unwrap_or_default();
        let cancel = Arc::new(Cancel::new());
        let worker_cancel = Arc::clone(&cancel);
        let (mirror, skip, urls) = (key.1.clone(), key.2.clone(), key.3.clone());
        let board = Board::new(Some(svc.state("items", MergeMode::Latest)?));
        // Said from the start, if with nothing in it yet: what a plugin sets is there when it
        // runs, not some seconds later.
        board.tell();
        let (wake, woken) = mpsc::channel();

        // Where there are pages, one of them says what is up to date, and has it checked again.
        let asked = wake.clone();
        ctx.when(move |_, (http, webui): (Http, WebUi)| {
            let asked = asked.clone();
            http.on_request(move |request| {
                let check = request.method == "POST" && request.path == "/pages/update/check";
                check.then(|| {
                    let _ = asked.send(Wake::Check);
                    Response::json("{}")
                })
            })?;
            let page = Page::new("update")
                .order(900)
                .icon("M5 20h14v-2H5v2zM19 9h-4V3H9v6H5l7 7 7-7z")
                .text("en", "Updates")
                .text("zh", "更新")
                .text("ja", "更新");
            webui.page(&http, &page, include_str!("update.html"))
        })?;

        ctx.spawn("update", move |stop| {
            if !stop.sleep(STARTUP_DELAY) {
                return;
            }
            // Which to check: all, or those that failed, after a wait that grows.
            let (mut only, mut wait): (Option<Vec<String>>, Duration) = (None, FIRST_RETRY);
            // What was said of each failure, so that it is said once.
            let said: Mutex<BTreeMap<String, String>> = Mutex::default();
            loop {
                let exe = std::env::current_exe().ok().map(|path| (exe.clone(), path));
                let plugins = srs.updatable().unwrap_or_default();
                let all = targets(exe.clone(), plugins.clone(), &[], &urls);
                let wanted = targets(exe, plugins, &skip, &urls);
                if only.is_none() {
                    board.list(&all, &wanted);
                }
                // All at once: one that takes long keeps no other waiting.
                let check = |target: &Target| {
                    board.set(&target.name, "checking", "");
                    let told = |progress: Progress| match progress {
                        Progress::Found(version) => {
                            let name = &target.name;
                            let said = text!(
                                &lang,
                                en = "{name} {version} is there, downloading it",
                                zh = "发现新版 {name} {version}，正在下载",
                                ja = "新しい {name} {version} があります。ダウンロードしています",
                            );
                            dprintf!("Update: {said}\n");
                        }
                        // The page shows how far it is.
                        Progress::Got(got, Some(of)) if of > 0 => {
                            let percent = (got as u64 * 100 / of as u64).min(100);
                            board.set(&target.name, "checking", &format!("{percent}%"));
                        }
                        Progress::Got(got, _) => {
                            board.set(&target.name, "checking", &format!("{} KB", got / 1024));
                        }
                    };
                    match apply_update(target, &mirror, &worker_cancel, Some(&stop), &told) {
                        Ok(Some(version)) => {
                            dprintf!("Update: {}\n", staged_message(&target.name, &version, &lang));
                            board.set(&target.name, "ready", &version);
                        }
                        // No version for this srs is there yet: it is checked again when
                        // srs starts again, or when the user asks.
                        Ok(None) if target.unused => {
                            let said = unused_message(&target.name, &target.version, &lang);
                            dprintf!("Update: {said}\n");
                            board.set(&target.name, "unused", "");
                        }
                        // Said too: no line at all could also mean that nothing looked.
                        Ok(None) => {
                            let said = latest_message(&target.name, &target.version, &lang);
                            dprintf!("Update: {said}\n");
                            board.set(&target.name, "latest", "");
                        }
                        Err(_) if stop.is_set() || worker_cancel.is_aborted() => {}
                        Err(err) => {
                            let why = failure_message(&err, mirror.is_empty(), &lang);
                            let mut said = said.lock().unwrap();
                            if said.get(&target.name) != Some(&why) {
                                dprintf!("Update: {}: {why}\n", target.name);
                            }
                            board.set(&target.name, "failed", &why);
                            said.insert(target.name.clone(), why);
                        }
                    }
                };
                let due = |target: &&Target| {
                    let skipped = only.as_ref().is_some_and(|only| !only.contains(&target.name));
                    !skipped && !board.is(&target.name, "ready")
                };
                std::thread::scope(|scope| {
                    for target in wanted.iter().filter(due) {
                        scope.spawn(|| check(target));
                    }
                });
                if stop.is_set() || worker_cancel.is_aborted() {
                    return;
                }
                // Until somebody asks again, or it is time to try again what failed. What was
                // asked meanwhile is done with this.
                let failed = board.names("failed");
                said.lock().unwrap().retain(|name, _| failed.contains(name));
                let mut next = match failed.is_empty() {
                    true => woken.recv().ok(),
                    false => match woken.recv_timeout(wait) {
                        Ok(wake) => Some(wake),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    },
                };
                while let (Some(Wake::Check), Ok(more)) = (&next, woken.try_recv()) {
                    next = Some(more);
                }
                (only, wait) = match next {
                    _ if stop.is_set() => return,
                    Some(Wake::Check) => (None, FIRST_RETRY),
                    Some(Wake::Stop) => return,
                    None => (Some(failed), later(wait)),
                };
            }
        })?;
        // Register after ctx.spawn so LIFO stop runs abort() first and unblocks active WinHTTP I/O.
        ctx.on_stop(move || {
            cancel.abort();
            let _ = wake.send(Wake::Stop);
        });
        Ok(Self { settings: key, _described: described })
    }

    fn update(&mut self, _: Ctx, settings: Settings) -> Result<PluginUpdate> {
        if settings.key() != self.settings {
            return Ok(PluginUpdate::Restart);
        }
        Ok(PluginUpdate::Applied)
    }
}

/// What ends the wait of the worker.
enum Wake {
    Check,
    Stop,
}

/// What the page shows, as the state `items`: a line `<name>\t<version>\t<state>\t<note>` for
/// each thing that could be updated. The state is `waiting`, `checking`, `latest`, `ready` (the
/// note is the new version, there from the next start), `failed` (the note says why), `unused` (a
/// plugin that is not for this srs, and of which there is no later version) or `off`.
struct Board {
    items: Mutex<Vec<[String; 4]>>,
    /// Not there in tests.
    state: Option<State>,
}

impl Board {
    fn new(state: Option<State>) -> Self {
        Self { items: Mutex::default(), state }
    }

    /// `all` are listed, those not in `wanted` as off. What is ready stays so.
    fn list(&self, all: &[Target], wanted: &[Target]) {
        let mut items = self.items.lock().unwrap();
        let was = std::mem::take(&mut *items);
        *items = all
            .iter()
            .map(|target| {
                let ready = was.iter().find(|item| item[0] == target.name && item[2] == "ready");
                let state = if wanted.contains(target) { "waiting" } else { "off" };
                ready.cloned().unwrap_or_else(|| {
                    [target.name.clone(), target.version.clone(), state.into(), String::new()]
                })
            })
            .collect();
        drop(items);
        self.tell();
    }

    /// The names of those in `state`.
    fn names(&self, state: &str) -> Vec<String> {
        let items = self.items.lock().unwrap();
        items.iter().filter(|item| item[2] == state).map(|item| item[0].clone()).collect()
    }

    fn is(&self, name: &str, state: &str) -> bool {
        self.items.lock().unwrap().iter().any(|item| item[0] == name && item[2] == state)
    }

    fn set(&self, name: &str, state: &str, note: &str) {
        let note = note.replace(['\t', '\n'], " ");
        let mut items = self.items.lock().unwrap();
        let mut changed = false;
        for item in items.iter_mut().filter(|item| item[0] == name) {
            changed |= item[2] != state || item[3] != note;
            item[2] = state.into();
            item[3].clone_from(&note);
        }
        drop(items);
        if changed {
            self.tell();
        }
    }

    fn text(&self) -> String {
        let items = self.items.lock().unwrap();
        let lines: Vec<String> = items.iter().map(|item| item.join("\t")).collect();
        lines.join("\n")
    }

    fn tell(&self) {
        if let Some(state) = &self.state {
            state.set(self.text().as_bytes());
        }
    }
}

fn allowed(name: &str) -> bool {
    std::env::var(format!("SRS_{name}"))
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

fn staged_message(name: &str, version: &str, lang: &str) -> String {
    text!(
        lang,
        en = "{name} {version} is ready and will apply on the next launch",
        zh = "已下载新版 {name} {version}，将在下次启动时生效",
        ja = "新しい {name} {version} を準備しました。次回起動時から有効になります",
    )
}

fn latest_message(name: &str, version: &str, lang: &str) -> String {
    text!(
        lang,
        en = "{name} {version} is the latest version",
        zh = "{name} {version} 已是最新版",
        ja = "{name} {version} は最新版です",
    )
}

fn unused_message(name: &str, version: &str, lang: &str) -> String {
    text!(
        lang,
        en = "{name} {version} is not for this version of srs, and no later version of it is there yet",
        zh = "{name} {version} 不适用于此版本的 srs，目前还没有更新的版本",
        ja = "{name} {version} はこのバージョンの srs では使えず、より新しいバージョンもまだありません",
    )
}

/// What srs knows of itself for an update.
#[derive(Clone)]
struct Exe {
    /// Empty if srs.exe is not to be updated.
    manifest: String,
    version: String,
    commit: String,
}

/// What an update is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// srs.exe.
    Exe,
    /// A plugin DLL, which says what it is when it registers.
    Plugin,
}

impl Kind {
    /// Whether a manifest's `target` is one this kind of file can be built for.
    fn accepts_target(self, target: &str) -> bool {
        match self {
            Self::Exe => target == CURRENT_TARGET,
            // Plugins may be built with any toolchain; it is the machine that matters.
            Self::Plugin => target.starts_with("x86_64-pc-windows-"),
        }
    }
}

/// Something to update.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    /// `srs`, or the name of the plugin.
    name: String,
    kind: Kind,
    /// The file to replace: srs.exe, or the DLL in the plugins folder.
    path: PathBuf,
    manifest: String,
    /// As it says itself.
    version: String,
    /// Empty if not known.
    commit: String,
    /// A plugin that srs does not load as it is, see [`Updatable::unused`].
    unused: bool,
}

/// What to check for updates: srs.exe if it has a manifest, then the plugins, except for those
/// that `skip` names.
fn targets(
    exe: Option<(Exe, PathBuf)>,
    plugins: Vec<Updatable>,
    skip: &[String],
    urls: &BTreeMap<String, String>,
) -> Vec<Target> {
    let skipped = |name: &str| skip.iter().any(|s| s.trim() == name);
    let exe =
        exe.filter(|(exe, _)| !exe.manifest.is_empty() && !skipped(SRS)).map(|(exe, path)| {
            Target {
                name: SRS.into(),
                kind: Kind::Exe,
                path,
                manifest: exe.manifest,
                version: exe.version,
                commit: exe.commit,
                unused: false,
            }
        });
    let plugins =
        plugins.into_iter().filter(|p| p.name != SRS && !skipped(&p.name)).map(|p| Target {
            // What the user says comes before what the plugin says.
            manifest: urls.get(&p.name).unwrap_or(&p.url).trim().to_string(),
            name: p.name,
            kind: Kind::Plugin,
            path: p.path.into(),
            version: p.version,
            commit: String::new(),
            unused: p.unused,
        });
    exe.into_iter().chain(plugins).collect()
}

/// `url` as it is downloaded, through `mirror` if there is one.
fn mirrored(mirror: &str, url: &str) -> String {
    format!("{mirror}{url}")
}

struct CancelState {
    aborted: bool,
    /// Those that are under way: several at once when a file comes in pieces.
    requests: Vec<usize>,
}

pub(crate) struct Cancel {
    state: Mutex<CancelState>,
}

impl Cancel {
    pub(crate) fn new() -> Self {
        Self { state: Mutex::new(CancelState { aborted: false, requests: Vec::new() }) }
    }

    fn is_aborted(&self) -> bool {
        self.state.lock().unwrap().aborted
    }

    fn set_request(&self, handle: *mut c_void) -> std::result::Result<(), ()> {
        let mut state = self.state.lock().unwrap();
        if state.aborted {
            return Err(());
        }
        state.requests.push(handle as usize);
        Ok(())
    }

    /// The request is over. `false` if it has been closed already, as [`Self::abort`] does.
    fn take_request(&self, handle: *mut c_void) -> bool {
        let mut state = self.state.lock().unwrap();
        let at = state.requests.iter().position(|&h| h == handle as usize);
        at.map(|at| state.requests.swap_remove(at)).is_some()
    }

    pub(crate) fn abort(&self) {
        let handles = {
            let mut state = self.state.lock().unwrap();
            state.aborted = true;
            std::mem::take(&mut state.requests)
        };
        for h in handles {
            unsafe { WinHttpCloseHandle(h as *mut c_void) };
        }
    }
}

struct HInternet(*mut c_void);

impl Drop for HInternet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Manifest {
    version: String,
    url: String,
    sha256: String,
    target: Option<String>,
    commit: String,
}

impl Manifest {
    fn parse(raw: &[u8], kind: Kind) -> std::result::Result<Self, String> {
        let json: Value =
            serde_json::from_slice(raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
        let obj = json.as_object().ok_or_else(|| "manifest JSON must be an object".to_string())?;
        let get_str = |key: &str| {
            obj.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        };
        let version =
            get_str("version").ok_or_else(|| "manifest missing 'version'".to_string())?.to_string();
        let url = get_str("url").ok_or_else(|| "manifest missing 'url'".to_string())?.to_string();
        let sha256_raw =
            get_str("sha256").ok_or_else(|| "manifest missing 'sha256'".to_string())?;
        let sha256 = sha256_raw.to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("manifest 'sha256' must be 64 hex characters".to_string());
        }
        let target = get_str("target").map(str::to_string);
        if let Some(t) = &target {
            if !kind.accepts_target(t) {
                return Err(format!("update target mismatch ({t})"));
            }
        }
        let commit = get_str("commit").unwrap_or_default().to_string();
        Ok(Self { version, url, sha256, target, commit })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

impl SemVer {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let no_build = s.split_once('+').map_or(s, |(before, _)| before);
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            Some((_, _)) => return Err(format!("invalid semver '{raw}'")),
            None => (no_build, None),
        };
        let mut parts = core.split('.');
        let major = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("invalid version '{raw}'"))?;
        let minor = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("invalid version '{raw}'"))?;
        let patch = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("invalid version '{raw}'"))?;
        if parts.next().is_some() {
            return Err(format!("invalid version '{raw}'"));
        }
        Ok(Self { major, minor, patch, pre })
    }

    fn base(&self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }
}

fn commits_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    let n = a.len().min(b.len());
    n >= 7
        && a.bytes().all(|c| c.is_ascii_hexdigit())
        && b.bytes().all(|c| c.is_ascii_hexdigit())
        && a[..n].eq_ignore_ascii_case(&b[..n])
}

fn should_update(
    manifest: &Manifest,
    remote_ver: &SemVer,
    current_ver: &SemVer,
    current_commit: &str,
    current_exe: Option<&Path>,
) -> bool {
    if remote_ver.base() > current_ver.base() {
        return true;
    }
    if remote_ver.base() < current_ver.base() || remote_ver.pre.is_none() {
        return false;
    }
    if !manifest.commit.is_empty()
        && !current_commit.is_empty()
        && commits_match(&manifest.commit, current_commit)
    {
        return false;
    }
    if let Some(exe) = current_exe {
        if let Ok(bytes) = std::fs::read(exe) {
            if sha256_hex(&bytes) == manifest.sha256 {
                return false;
            }
        }
    }
    true
}

/// Updates are downloaded over HTTPS only, manifests, files and through a mirror alike: the SHA-256
/// in a manifest comes the same way as the file it vouches for, so over plain HTTP anyone on the
/// way could hand over a file of theirs, with its hash. Only the tests serve plain HTTP, on this PC.
const PLAIN_HTTP: bool = cfg!(test);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        Self::parse_allowing(raw, PLAIN_HTTP)
    }

    /// [`Self::parse`], with or without plain HTTP, see [`PLAIN_HTTP`].
    fn parse_allowing(raw: &str, plain_http: bool) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
        let (https, rest) = if let Some(r) = no_frag.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = no_frag.strip_prefix("http://").filter(|_| plain_http) {
            (false, r)
        } else {
            return Err(format!("updates are only downloaded over https, not from '{trimmed}'"));
        };
        let (authority, path_raw) = match rest.find(['/', '?']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(format!("invalid update URL authority: '{trimmed}'"));
        }
        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                return Err(format!("invalid IPv6 host in URL: '{trimmed}'"));
            };
            let host = &after_open[..close];
            let tail = &after_open[close + 1..];
            let port = parse_optional_port(tail, https)?;
            (host.to_string(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port =
                p.parse::<u16>().map_err(|_| format!("invalid port in update URL: '{trimmed}'"))?;
            (h.to_string(), port)
        } else {
            (authority.to_string(), if https { 443 } else { 80 })
        };
        if host.is_empty() || port == 0 {
            return Err(format!("invalid update URL host/port: '{trimmed}'"));
        }
        let path_and_query =
            if path_raw.starts_with('?') { format!("/{path_raw}") } else { path_raw.to_string() };
        Ok(Self { https, host, port, path_and_query })
    }

    fn scheme(&self) -> &'static str {
        if self.https {
            "https"
        } else {
            "http"
        }
    }

    fn authority(&self) -> String {
        let default = if self.https { 443 } else { 80 };
        let host =
            if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn parse_optional_port(tail: &str, https: bool) -> std::result::Result<u16, String> {
    if tail.is_empty() {
        return Ok(if https { 443 } else { 80 });
    }
    let port_str =
        tail.strip_prefix(':').ok_or_else(|| format!("invalid authority suffix '{tail}'"))?;
    port_str.parse::<u16>().map_err(|_| format!("invalid port '{port_str}'"))
}

fn resolve_url(base: &str, target: &str) -> std::result::Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("empty update target URL".to_string());
    }
    if target.starts_with("https://") || target.starts_with("http://") {
        return Ok(target.to_string());
    }
    if target.contains("://") {
        return Err(format!("unsupported URL scheme: '{target}'"));
    }
    let parsed = ParsedUrl::parse(base)?;
    if target.starts_with("//") {
        return Ok(format!("{}:{target}", parsed.scheme()));
    }
    let origin = format!("{}://{}", parsed.scheme(), parsed.authority());
    if target.starts_with('/') {
        return Ok(format!("{origin}{target}"));
    }
    let base_path = parsed.path_and_query.split('?').next().unwrap_or("/");
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{dir}{target}"))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn winhttp_error(op: &str) -> String {
    let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    format!("{op} failed (win32 error {err})")
}

/// How long after a check in which something failed it is tried again, the first time.
const FIRST_RETRY: Duration = Duration::from_secs(60);
/// And at most: each time it takes twice as long as the last.
const LAST_RETRY: Duration = Duration::from_secs(60 * 60);

/// The wait after `wait`.
fn later(wait: Duration) -> Duration {
    (wait * 2).min(LAST_RETRY)
}

/// What users read when an update fails with `err`: what the network did in their words, with
/// `err` after it, and how to get around a GitHub that cannot be reached if `no_mirror` is set.
fn failure_message(err: &str, no_mirror: bool, lang: &str) -> String {
    // As `winhttp_error` writes it.
    let code = err
        .rsplit_once("(win32 error ")
        .and_then(|(_, code)| code.strip_suffix(')'))
        .and_then(|code| code.parse::<u32>().ok());
    let what = match code {
        Some(12002) => text!(
            lang,
            en = "The update server did not answer in time",
            zh = "连接更新服务器超时",
            ja = "更新サーバーへの接続がタイムアウトしました",
        ),
        Some(12007) => text!(
            lang,
            en = "The address of the update server was not found",
            zh = "找不到更新服务器的地址",
            ja = "更新サーバーのアドレスが見つかりません",
        ),
        Some(12029 | 12030) => text!(
            lang,
            en = "The update server cannot be reached",
            zh = "连不上更新服务器",
            ja = "更新サーバーに接続できません",
        ),
        Some(12175) => text!(
            lang,
            en = "The secure connection to the update server failed",
            zh = "与更新服务器的安全连接失败",
            ja = "更新サーバーとの安全な接続に失敗しました",
        ),
        _ if err == TOO_SLOW => {
            return text!(
                lang,
                en = "The download is too slow; it goes on from where it is at the next try",
                zh = "下载速度太慢，已暂停，下次重试时从断点继续",
                ja = "ダウンロードが遅すぎるため中断しました。次回は続きから再開します",
            )
        }
        _ => return err.to_string(),
    };
    let hint = match no_mirror {
        false => String::new(),
        true => text!(
            lang,
            en = ". If GitHub cannot be reached, set a proxy address as the mirror in [update]",
            zh = "。访问不了 GitHub 时，可在 [update] 的“镜像”中填写代理地址",
            ja = "。GitHub に接続できない場合は、[update] の「ミラー」にプロキシのアドレスを設定してください",
        ),
    };
    format!("{what}{hint} ({err})")
}

fn is_stopped(cancel: &Cancel, stop: Option<&Stop>) -> bool {
    cancel.is_aborted() || stop.is_some_and(Stop::is_set)
}

/// What is read of a file or of a piece of it, and what is there of it already from an earlier
/// try.
struct Download<'a> {
    /// What is there so far. When a try fails, it keeps what it got.
    bytes: Vec<u8>,
    /// Where that is kept as well, to go on after srs has started again.
    file: Option<PathBuf>,
    /// Where in the file the piece begins, and its last byte: `(0, None)` for the whole file.
    piece: (usize, Option<usize>),
    /// How big the whole file is, once the server has said.
    whole: Option<usize>,
    /// Hears of each lot of bytes that comes: how many, and how big the whole file is if known.
    told: &'a (dyn Fn(usize, Option<usize>) + Sync),
}

impl<'a> Download<'a> {
    /// A whole file, with nothing there yet and nobody to tell.
    fn new() -> Self {
        Self { bytes: Vec::new(), file: None, piece: (0, None), whole: None, told: &|_, _| {} }
    }

    /// The piece from `from` to `to` of a file, with what `file` has of it.
    fn piece(
        from: usize,
        to: usize,
        file: PathBuf,
        told: &'a (dyn Fn(usize, Option<usize>) + Sync),
    ) -> Self {
        let mut bytes = std::fs::read(&file).unwrap_or_default();
        // More than the piece is of something else.
        if bytes.len() > to + 1 - from {
            bytes.clear();
            let _ = std::fs::remove_file(&file);
        }
        Self { bytes, file: Some(file), piece: (from, Some(to)), whole: None, told }
    }

    /// Whether all of the piece is there, if it is one with an end.
    fn complete(&self) -> bool {
        self.piece.1.is_some_and(|to| self.piece.0 + self.bytes.len() > to)
    }

    /// What is there is of no use: what comes is all of it.
    fn restart(&mut self) {
        self.bytes.clear();
        if let Some(file) = &self.file {
            let _ = std::fs::remove_file(file);
        }
    }

    fn take(&mut self, chunk: &[u8]) {
        use std::io::Write as _;
        self.bytes.extend_from_slice(chunk);
        if let Some(file) = &self.file {
            let opened = std::fs::OpenOptions::new().create(true).append(true).open(file);
            let _ = opened.and_then(|mut file| file.write_all(chunk));
        }
        (self.told)(chunk.len(), self.whole);
    }
}

/// A download that brings less than this in [`SLOW_FOR`] is given up, to be tried again later
/// from where it is: through some mirrors, bytes come so slowly that it would never end.
const SLOW_BYTES: usize = 32 * 1024;
const SLOW_FOR: Duration = Duration::from_secs(30);

pub(crate) fn http_get(
    url: &str,
    max_bytes: usize,
    cancel: &Cancel,
    stop: Option<&Stop>,
) -> std::result::Result<Vec<u8>, String> {
    let mut download = Download::new();
    http_fetch(url, max_bytes, cancel, stop, &mut download)?;
    Ok(download.bytes)
}

/// A file of at least this much comes in [`PIECES`] pieces at once, if the server gives pieces:
/// some servers and mirrors give each connection only so much.
const PIECES_FROM: usize = 1024 * 1024;
const PIECES: usize = 8;

/// The file of the piece `n` of the download kept at `part`.
fn piece_path(part: &Path, n: usize) -> PathBuf {
    let name = part.to_string_lossy();
    let name = name.strip_suffix(".part").unwrap_or(&name);
    PathBuf::from(format!("{name}.{n}.part"))
}

/// Gets the file at `url`, with what is there of it at `part` from an earlier try: what comes is
/// kept there too, until all of it is there. `told` hears how many bytes are there, of how many.
fn fetch_file(
    url: &str,
    max_bytes: usize,
    cancel: &Cancel,
    stop: Option<&Stop>,
    part: &Path,
    told: &(dyn Fn(usize, Option<usize>) + Sync),
) -> std::result::Result<Vec<u8>, String> {
    // How big it is, and whether the server gives pieces: asked with its first byte.
    let nobody = |_: usize, _: Option<usize>| {};
    let mut first =
        Download { bytes: Vec::new(), file: None, piece: (0, Some(0)), whole: None, told: &nobody };
    let whole = http_fetch(url, max_bytes, cancel, stop, &mut first).ok().and(first.whole);
    let got = AtomicUsize::new(0);
    let hears = |added: usize, of: Option<usize>| {
        told(got.fetch_add(added, Ordering::Relaxed) + added, of);
    };
    let Some(whole) = whole.filter(|&whole| (PIECES_FROM..=max_bytes).contains(&whole)) else {
        // In one go, from where it is.
        let bytes = std::fs::read(part).unwrap_or_default();
        got.store(bytes.len(), Ordering::Relaxed);
        let mut download = Download {
            bytes,
            file: Some(part.into()),
            piece: (0, None),
            whole: None,
            told: &hears,
        };
        http_fetch(url, max_bytes, cancel, stop, &mut download)?;
        let _ = std::fs::remove_file(part);
        return Ok(download.bytes);
    };
    let mut pieces: Vec<Download> = (0..PIECES)
        .map(|n| {
            let (from, to) = (n * whole / PIECES, (n + 1) * whole / PIECES - 1);
            let mut piece = Download::piece(from, to, piece_path(part, n), &hears);
            piece.whole = Some(whole);
            piece
        })
        .collect();
    got.store(pieces.iter().map(|piece| piece.bytes.len()).sum(), Ordering::Relaxed);
    let failed = std::thread::scope(|scope| {
        let running: Vec<_> = pieces
            .iter_mut()
            .map(|piece| scope.spawn(move || http_fetch(url, max_bytes, cancel, stop, piece)))
            .collect();
        let ended = running.into_iter().map(|piece| piece.join());
        // The first that went wrong says why. What the others got stays for the next try.
        let failed: Vec<String> = ended
            .filter_map(|ended| ended.unwrap_or_else(|_| Err("a download panicked".into())).err())
            .collect();
        failed.into_iter().next()
    });
    if let Some(why) = failed {
        return Err(why);
    }
    let bytes: Vec<u8> = pieces.iter().flat_map(|piece| piece.bytes.iter().copied()).collect();
    for n in 0..PIECES {
        let _ = std::fs::remove_file(piece_path(part, n));
    }
    match bytes.len() == whole {
        true => Ok(bytes),
        false => Err(format!("got {} bytes of {whole}", bytes.len())),
    }
}

/// Gets what `url` has into `download`, from where that is.
fn http_fetch(
    url: &str,
    max_bytes: usize,
    cancel: &Cancel,
    stop: Option<&Stop>,
    download: &mut Download,
) -> std::result::Result<(), String> {
    if download.complete() {
        return Ok(());
    }
    if is_stopped(cancel, stop) {
        return Err("update cancelled".to_string());
    }
    let parsed = ParsedUrl::parse(url)?;
    let agent = to_wide("srs-updater/1.0");
    let mut session_raw = unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if session_raw.is_null() {
        session_raw = unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        };
    }
    if session_raw.is_null() {
        return Err(winhttp_error("WinHttpOpen"));
    }
    let session = HInternet(session_raw);
    unsafe { WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000) };
    // Nor does a redirect lead from HTTPS to plain HTTP (WinHTTP's default, said here anyway).
    let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
    let size = std::mem::size_of_val(&policy) as u32;
    let option = WINHTTP_OPTION_REDIRECT_POLICY;
    if unsafe { WinHttpSetOption(session.0, option, (&raw const policy).cast(), size) } == 0 {
        return Err(winhttp_error("WinHttpSetOption"));
    }

    let host_w = to_wide(&parsed.host);
    let connect_raw = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0) };
    if connect_raw.is_null() {
        return Err(winhttp_error("WinHttpConnect"));
    }
    let connect = HInternet(connect_raw);

    let verb_w = to_wide("GET");
    let path_w = to_wide(&parsed.path_and_query);
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { 0 };
    let req_raw = unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        )
    };
    if req_raw.is_null() {
        return Err(winhttp_error("WinHttpOpenRequest"));
    }

    if cancel.set_request(req_raw).is_err() {
        unsafe { WinHttpCloseHandle(req_raw) };
        return Err("update cancelled".to_string());
    }

    let result = read_winhttp_response(req_raw, max_bytes, cancel, stop, download);
    if cancel.take_request(req_raw) {
        unsafe { WinHttpCloseHandle(req_raw) };
    }
    result
}

/// There is no such rest of the file as was asked for.
const HTTP_STATUS_RANGE_NOT_SATISFIABLE: u32 = 416;

/// A number that a header of the response says.
fn header_number(req: *mut c_void, which: u32) -> Option<u32> {
    let (mut number, mut len) = (0u32, std::mem::size_of::<u32>() as u32);
    let queried = unsafe {
        WinHttpQueryHeaders(
            req,
            which | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&raw mut number).cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
        )
    };
    (queried != 0).then_some(number)
}

fn read_winhttp_response(
    req: *mut c_void,
    max_bytes: usize,
    cancel: &Cancel,
    stop: Option<&Stop>,
    download: &mut Download,
) -> std::result::Result<(), String> {
    // From where it is, if there is something already, and to the end of the piece.
    let have = download.bytes.len();
    let (from, to) = download.piece;
    let range = match (from + have, to) {
        (0, None) => Vec::new(),
        (start, None) => to_wide(&format!("Range: bytes={start}-\r\n")),
        (start, Some(to)) => to_wide(&format!("Range: bytes={start}-{to}\r\n")),
    };
    let (headers, len) = match range.is_empty() {
        true => (std::ptr::null(), 0),
        false => (range.as_ptr(), u32::MAX),
    };
    let sent = unsafe { WinHttpSendRequest(req, headers, len, std::ptr::null(), 0, 0, 0) };
    if sent == 0 {
        return Err(winhttp_error("WinHttpSendRequest"));
    }
    let received = unsafe { WinHttpReceiveResponse(req, std::ptr::null_mut()) };
    if received == 0 {
        return Err(winhttp_error("WinHttpReceiveResponse"));
    }

    let Some(status) = header_number(req, WINHTTP_QUERY_STATUS_CODE) else {
        return Err(winhttp_error("WinHttpQueryHeaders"));
    };
    let rest = header_number(req, WINHTTP_QUERY_CONTENT_LENGTH).map(|rest| rest as usize);
    match status {
        // The rest, as asked: the server says of how much.
        HTTP_STATUS_PARTIAL_CONTENT => {
            download.whole = content_range_whole(req).or(download.whole);
        }
        // All of it, where a piece was asked for: this server gives no pieces.
        HTTP_STATUS_OK if (from, to) != (0, None) => return Err(NO_PIECES.to_string()),
        // All of it: the server does not go on from somewhere.
        HTTP_STATUS_OK => {
            download.restart();
            download.whole = rest;
        }
        // There is no such rest: what is there is of another file, or more than there is.
        HTTP_STATUS_RANGE_NOT_SATISFIABLE => {
            download.restart();
            return Err(format!("HTTP status {status}"));
        }
        _ => return Err(format!("HTTP status {status}")),
    }

    let mut buf = [0u8; 16 * 1024];
    let (mut since, mut got) = (Instant::now(), 0usize);
    loop {
        if is_stopped(cancel, stop) {
            return Err("update cancelled".to_string());
        }
        let mut read: u32 = 0;
        let ok =
            unsafe { WinHttpReadData(req, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read) };
        if ok == 0 {
            return Err(winhttp_error("WinHttpReadData"));
        }
        if read == 0 {
            break;
        }
        if download.bytes.len() + read as usize > max_bytes {
            download.restart();
            return Err(format!("response exceeds {max_bytes} byte limit"));
        }
        download.take(&buf[..read as usize]);
        got += read as usize;
        if since.elapsed() >= SLOW_FOR {
            if got < SLOW_BYTES {
                return Err(TOO_SLOW.to_string());
            }
            (since, got) = (Instant::now(), 0);
        }
    }
    Ok(())
}

/// What a piece fails with when the server gives the whole file instead.
const NO_PIECES: &str = "the server gives no pieces of the file";

/// How big the whole file is, as the answer to a request for a piece of it says
/// (`Content-Range: bytes 0-0/4741120`).
fn content_range_whole(req: *mut c_void) -> Option<usize> {
    let mut text = [0u16; 128];
    let mut len = std::mem::size_of_val(&text) as u32;
    let queried = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CONTENT_RANGE,
            std::ptr::null(),
            text.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
        )
    };
    if queried == 0 {
        return None;
    }
    let text = String::from_utf16_lossy(&text[..len as usize / 2]);
    text.rsplit_once('/')?.1.trim().parse().ok()
}

/// What a download that is given up for being slow fails with.
const TOO_SLOW: &str = "the download is too slow";

fn sha256_hex(data: &[u8]) -> String {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (dst, chunk) in w.iter_mut().zip(block.chunks_exact(4)) {
            *dst = u32::from_be_bytes(chunk.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let next = [a, b, c, d, e, f, g, hh];
        for i in 0..8 {
            h[i] = h[i].wrapping_add(next[i]);
        }
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

/// Whether `bytes` are an x64 PE file of `kind`: an executable, or a DLL that is a plugin.
fn verify_pe(bytes: &[u8], kind: Kind) -> std::result::Result<(), String> {
    if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
        return Err("downloaded file is not a Windows executable".to_string());
    }
    let e_lfanew = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
    if e_lfanew < 64 || e_lfanew.checked_add(24).is_none_or(|end| end > bytes.len()) {
        return Err("downloaded executable has an invalid PE header".to_string());
    }
    if &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return Err("downloaded file is not a valid PE binary".to_string());
    }
    let machine = u16::from_le_bytes([bytes[e_lfanew + 4], bytes[e_lfanew + 5]]);
    if machine != 0x8664 {
        return Err(format!("downloaded executable architecture mismatch (0x{machine:04x})"));
    }
    const IMAGE_FILE_DLL: u16 = 0x2000;
    let characteristics = u16::from_le_bytes([bytes[e_lfanew + 22], bytes[e_lfanew + 23]]);
    let dll = characteristics & IMAGE_FILE_DLL != 0;
    match kind {
        Kind::Exe if dll => Err("downloaded file is a DLL, not an executable".to_string()),
        Kind::Exe => Ok(()),
        Kind::Plugin if !dll => Err("downloaded file is not a DLL".to_string()),
        Kind::Plugin => match inspect(bytes) {
            Dll::Exports { names, .. } if names.iter().any(|n| n == crate::loader::REGISTER) => {
                Ok(())
            }
            _ => Err("downloaded DLL is not an srs plugin".to_string()),
        },
    }
}

/// Whether the plugin DLL at `candidate` is a new version of the plugin `name`: it registers with
/// that name and `expected_ver`. A separate srs process loads it to ask, as `--self-check` asks a
/// new srs.exe: code of the download never runs in the srs that runs the game, and nothing of it
/// stays loaded.
fn check_plugin(
    candidate: &Path,
    name: &str,
    expected_ver: &SemVer,
    stop: Option<&Stop>,
) -> std::result::Result<(), String> {
    let srs = std::env::current_exe().map_err(|e| format!("cannot find srs.exe: {e}"))?;
    let text = run_check(&srs, &[CHECK_PLUGIN_ARG.as_ref(), candidate.as_os_str()], stop)?;
    let json: Value = serde_json::from_str(text.trim())
        .map_err(|e| format!("invalid {CHECK_PLUGIN_ARG} JSON: {e}"))?;
    let get = |k: &str| json.get(k).and_then(Value::as_str).unwrap_or("");
    match get("error") {
        "" => verify_registration(get("name"), get("version"), name, expected_ver),
        why => Err(format!("the downloaded DLL cannot be used: {why}")),
    }
}

/// The argument of srs.exe that prints what a plugin DLL registers, see [`describe_plugin`].
pub const CHECK_PLUGIN_ARG: &str = "--check-plugin";

/// What srs.exe prints for [`CHECK_PLUGIN_ARG`], as JSON: the name and version the plugin DLL at
/// `path` registers, from a copy that is loaded but not started, or as `error` why this srs does
/// not load it.
pub fn describe_plugin(path: &Path) -> String {
    match crate::loader::register_copy(path, bus::PluginOrder::external(0, 0)) {
        Ok(spec) => serde_json::json!({ "name": spec.name, "version": spec.version }),
        Err(why) => serde_json::json!({ "error": why }),
    }
    .to_string()
}

fn verify_registration(
    actual_name: &str,
    actual_version: &str,
    name: &str,
    expected_ver: &SemVer,
) -> std::result::Result<(), String> {
    if actual_name != name {
        return Err(format!("downloaded DLL is the plugin '{actual_name}', not '{name}'"));
    }
    let actual_ver = SemVer::parse(actual_version)?;
    if actual_ver.base() != expected_ver.base() {
        return Err(format!(
            "downloaded plugin version {actual_version} does not match manifest {}.{}.{}",
            expected_ver.major, expected_ver.minor, expected_ver.patch,
        ));
    }
    Ok(())
}

/// Runs `program` with `args`, hidden and for at most [`SELF_CHECK_TIMEOUT`], and returns what it
/// printed if it succeeded.
fn run_check(
    program: &Path,
    args: &[&std::ffi::OsStr],
    stop: Option<&Stop>,
) -> std::result::Result<String, String> {
    use std::io::Read as _;

    let what = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|e| format!("{what} spawn failed: {e}"))?;
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || -> Vec<u8> {
        let Some(mut pipe) = stdout else { return Vec::new() };
        let mut buf = Vec::new();
        let _ = pipe.by_ref().take((MAX_SELF_CHECK_OUTPUT + 1) as u64).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + SELF_CHECK_TIMEOUT;
    let status = loop {
        if stop.is_some_and(Stop::is_set) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err("update cancelled".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(format!("{what} timed out"));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("waiting for {what} failed: {e}"));
            }
        }
    };

    let output = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("{what} exited with {status}"));
    }
    if output.len() > MAX_SELF_CHECK_OUTPUT {
        return Err(format!("{what} output too large"));
    }
    String::from_utf8(output).map_err(|_| format!("{what} output is not UTF-8"))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Puts `staged` in place of `exe`, which is renamed. Returns what it is called now.
fn replace_from_staged(exe: &Path, staged: &Path) -> std::io::Result<PathBuf> {
    let primary_old = append_suffix(exe, ".old");
    let _ = std::fs::remove_file(&primary_old);
    let backup = if primary_old.exists() {
        let seq = UPDATE_SEQ.fetch_add(1, Ordering::Relaxed);
        append_suffix(exe, &format!(".old.{}.{seq}", std::process::id()))
    } else {
        primary_old
    };
    std::fs::rename(exe, &backup)?;
    if let Err(e) = std::fs::rename(staged, exe) {
        let _ = std::fs::rename(&backup, exe);
        return Err(e);
    }
    Ok(backup)
}

/// The folder in the plugins folder where downloads of plugin DLLs wait until they are put in
/// place. srs takes plugins only from files directly in the plugins folder, so one that an update
/// left behind when srs ended half-way is never taken for a plugin, nor offered to loaders.
const STAGING: &str = ".srs-update";

/// Where the download for `target` waits until it is put in its place: next to srs.exe, where srs
/// removes what is left when it starts, or for a plugin in [`STAGING`], on the same volume as its
/// DLL.
fn staging_path(target: &Target) -> PathBuf {
    match (target.kind, target.path.file_name()) {
        (Kind::Plugin, Some(file)) => target.path.with_file_name(STAGING).join(file),
        _ => append_suffix(&target.path, ".tmp"),
    }
}

/// Writes the download `bytes` to `staged`.
fn stage(staged: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = staged.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(staged, bytes)
}

/// Removes what is left of `staged`: the file, if it was not put in place, and the folder of a
/// plugin's download, if nothing else waits there.
fn unstage(staged: &Path, kind: Kind) {
    let _ = std::fs::remove_file(staged);
    if let Some(dir) = staged.parent().filter(|_| kind == Kind::Plugin) {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Puts the plugin DLL `staged` in place of `dll` in the plugins folder, for the next start of
/// srs: until then, the plugins from it go on running from their copy of the old one. Nothing has
/// `dll` open, as srs runs a copy of it, so it is replaced at once, with no old file left behind.
fn install_plugin(dll: &Path, staged: &Path) -> std::io::Result<()> {
    crate::loader::defer(dll, crate::loader::stamp(staged));
    std::fs::rename(staged, dll).inspect_err(|_| crate::loader::undefer(dll))
}

/// Updates `target` from its manifest, downloading through `mirror`. Returns the version that has
/// been put in place, if any.
/// How far an update is, see [`apply_update`].
enum Progress<'a> {
    /// There is this new version: it is downloaded now, which may take long.
    Found(&'a str),
    /// So many bytes of the file are there, of so many if the server says.
    Got(usize, Option<usize>),
}

/// Where what is there of a download is kept, so that it goes on from there when it is tried
/// again, also after srs has started again: next to where the file is staged, under the hash that
/// the whole file has to have.
fn part_path(target: &Target, sha256: &str) -> PathBuf {
    append_suffix(&staging_path(target), &format!(".{}.part", &sha256[..sha256.len().min(16)]))
}

/// `told` hears how far it is.
fn apply_update(
    target: &Target,
    mirror: &str,
    cancel: &Cancel,
    stop: Option<&Stop>,
    told: &(dyn Fn(Progress) + Sync),
) -> std::result::Result<Option<String>, String> {
    let current_ver = SemVer::parse(&target.version)?;
    let raw_manifest =
        http_get(&mirrored(mirror, &target.manifest), MAX_MANIFEST_BYTES, cancel, stop)?;
    let manifest = Manifest::parse(&raw_manifest, target.kind)?;
    let remote_ver = SemVer::parse(&manifest.version)?;
    if !should_update(&manifest, &remote_ver, &current_ver, &target.commit, Some(&target.path)) {
        return Ok(None);
    }
    told(Progress::Found(&manifest.version));

    let bin_url = resolve_url(&target.manifest, &manifest.url)?;
    let part = part_path(target, &manifest.sha256);
    if let Some(dir) = part.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // What is left of a download of another version is of no use any more.
    let kept = part.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let (kept, staged) = (kept.strip_suffix("part").unwrap_or(&kept), staging_path(target));
    let staged = staged.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for entry in part.parent().and_then(|dir| std::fs::read_dir(dir).ok()).into_iter().flatten() {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&staged) && name.ends_with(".part") && !name.starts_with(kept) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    // What is there stays when this fails: the next try goes on from it.
    let hears = |got: usize, of: Option<usize>| told(Progress::Got(got, of));
    let url = mirrored(mirror, &bin_url);
    let bytes = fetch_file(&url, MAX_BINARY_BYTES, cancel, stop, &part, &hears)?;
    // The folder it was in goes with it if nothing else is there, as with what is staged.
    unstage(&part, target.kind);
    if sha256_hex(&bytes) != manifest.sha256 {
        return Err("update SHA-256 checksum mismatch".to_string());
    }
    verify_pe(&bytes, target.kind)?;

    let staged = staging_path(target);
    let res = stage(&staged, &bytes).map_err(|e| format!("cannot write staged update: {e}"));
    let res = res.and_then(|()| match target.kind {
        // The hash says that it is the file that was published: nothing more is asked of it.
        // Running it to ask would not work wherever a PC only runs the programs it knows.
        Kind::Exe => replace_from_staged(&target.path, &staged)
            .map(drop)
            .map_err(|e| format!("cannot replace executable: {e}")),
        Kind::Plugin => check_plugin(&staged, &target.name, &remote_ver, stop).and_then(|()| {
            install_plugin(&target.path, &staged).map_err(|e| format!("cannot replace DLL: {e}"))
        }),
    });
    unstage(&staged, target.kind);
    res.map(|()| Some(manifest.version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    fn minimal_pe(machine: u16) -> Vec<u8> {
        pe(machine, 0)
    }

    /// A PE header of `machine` with `characteristics`, and nothing else.
    fn pe(machine: u16, characteristics: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 0x100];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        buf[0x96..0x98].copy_from_slice(&characteristics.to_le_bytes());
        buf
    }

    fn temp_dir(name: &str) -> PathBuf {
        let seq = UPDATE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("srs-{name}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plugin_target(dir: &Path, manifest: String, version: &str) -> Target {
        Target {
            name: "ext".into(),
            kind: Kind::Plugin,
            path: dir.join("ext.dll"),
            manifest,
            version: version.into(),
            commit: String::new(),
            unused: false,
        }
    }

    /// Serves `files` by path over HTTP until it has answered `requests` requests.
    fn serve(files: Vec<(&'static str, Vec<u8>)>, requests: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut sock, _)) = listener.accept() else { return };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path =
                    req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                let head = |status: &str, len: usize, more: &str| {
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {len}\r\n{more}Connection: close\r\n\r\n"
                    )
                };
                // `bytes=<from>-` or `bytes=<from>-<to>`.
                let range = req.lines().find_map(|l| {
                    let l = l.to_ascii_lowercase();
                    let (from, to) = l.strip_prefix("range: bytes=")?.trim().split_once('-')?;
                    Some((from.parse::<usize>().ok()?, to.parse::<usize>().ok()))
                });
                match (files.iter().find(|(p, _)| *p == path), range) {
                    (Some((_, body)), Some((from, _))) if from >= body.len() => {
                        _ = sock.write_all(head("416 Range Not Satisfiable", 0, "").as_bytes());
                    }
                    (Some((_, body)), Some((from, to))) => {
                        let to = to.unwrap_or(body.len() - 1).min(body.len() - 1);
                        let rest = &body[from..=to];
                        let said = format!("Content-Range: bytes {from}-{to}/{}\r\n", body.len());
                        let head = head("206 Partial Content", rest.len(), &said);
                        let _ = sock.write_all(head.as_bytes());
                        let _ = sock.write_all(rest);
                    }
                    (Some((_, body)), None) => {
                        let _ = sock.write_all(head("200 OK", body.len(), "").as_bytes());
                        let _ = sock.write_all(body);
                    }
                    (None, _) => _ = sock.write_all(head("404 Not Found", 0, "").as_bytes()),
                }
            }
        });
        format!("http://{addr}")
    }

    fn manifest_json(version: &str, url: &str, sha256: &str, target: &str) -> Vec<u8> {
        serde_json::json!({ "version": version, "url": url, "sha256": sha256, "target": target })
            .to_string()
            .into_bytes()
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn url_parsing_and_relative_resolution() {
        let p = ParsedUrl::parse("https://example.com:8443/a/b/update.json?v=1#frag").unwrap();
        assert!(p.https);
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 8443);
        assert_eq!(p.path_and_query, "/a/b/update.json?v=1");

        assert!(ParsedUrl::parse("ftp://example.com/a").is_err());
        assert!(ParsedUrl::parse("https://user@example.com/a").is_err());

        // Outside of tests, nothing over plain HTTP: not a manifest, not a file, not a mirror.
        let srs = |url: &str| ParsedUrl::parse_allowing(url, false);
        assert!(srs("https://example.com/u.json").is_ok());
        let err = srs("http://example.com/u.json").unwrap_err();
        assert!(err.contains("https"), "{err}");
        assert!(srs("http://127.0.0.1:8080/ext.dll").is_err());
        assert!(srs(&mirrored("http://ghproxy.example/", "https://example.com/u.json")).is_err());
        let file = resolve_url("https://example.com/a/u.json", "http://example.com/ext.dll");
        assert!(srs(&file.unwrap()).is_err());

        let base = "https://github.com/nerimoe/srs/releases/download/v0.1.0/update.json?x=1";
        assert_eq!(
            resolve_url(base, "srs.exe").unwrap(),
            "https://github.com/nerimoe/srs/releases/download/v0.1.0/srs.exe"
        );
        assert_eq!(
            resolve_url(base, "/nerimoe/srs/releases/download/v0.2.0/srs.exe").unwrap(),
            "https://github.com/nerimoe/srs/releases/download/v0.2.0/srs.exe"
        );
        assert_eq!(
            resolve_url(base, "//cdn.example.com/srs.exe").unwrap(),
            "https://cdn.example.com/srs.exe"
        );
    }

    #[test]
    fn update_decision_handles_stable_and_prerelease_channels() {
        let cur = SemVer::parse("0.1.0").unwrap();
        let make = |version: &str, commit: &str, sha256: &str| Manifest {
            version: version.into(),
            url: "https://example.com/srs.exe".into(),
            sha256: sha256.into(),
            target: Some(CURRENT_TARGET.into()),
            commit: commit.into(),
        };

        assert!(!should_update(
            &make("0.1.0", "aaaaaaa", &"0".repeat(64)),
            &SemVer::parse("0.1.0").unwrap(),
            &cur,
            "bbbbbbb",
            None
        ));
        assert!(should_update(
            &make("0.2.0", "", &"0".repeat(64)),
            &SemVer::parse("0.2.0").unwrap(),
            &cur,
            "aaaaaaa",
            None
        ));
        assert!(!should_update(
            &make("0.0.9", "", &"0".repeat(64)),
            &SemVer::parse("0.0.9").unwrap(),
            &cur,
            "aaaaaaa",
            None
        ));

        // Rolling pre-release: updates when commit differs, skips when commit or file hash matches.
        let pre = make("0.1.0-dev.bbbbbbb", "bbbbbbb123", &"a".repeat(64));
        let pre_ver = SemVer::parse(&pre.version).unwrap();
        assert!(should_update(&pre, &pre_ver, &cur, "aaaaaaa123", None));
        assert!(!should_update(&pre, &pre_ver, &cur, "bbbbbbb123", None));

        let dir = std::env::temp_dir().join(format!("srs-upd-decision-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let exe = dir.join("srs.exe");
        std::fs::write(&exe, b"same-binary").unwrap();
        let same_hash = sha256_hex(b"same-binary");
        let same_pre = make("0.1.0-dev.ccccccc", "ccccccc", &same_hash);
        assert!(!should_update(&same_pre, &pre_ver, &cur, "aaaaaaa", Some(&exe)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_pe_x64_and_manifest_reject_bad_inputs() {
        assert!(verify_pe(&minimal_pe(0x8664), Kind::Exe).is_ok());
        assert!(verify_pe(&minimal_pe(0x014c), Kind::Exe).is_err());
        assert!(verify_pe(b"not-a-pe", Kind::Exe).is_err());

        let good = br#"{"version":"0.2.0","url":"https://example.com/srs.exe","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","target":"x86_64-pc-windows-msvc","commit":"abcdef12"}"#;
        let m = Manifest::parse(good, Kind::Exe).unwrap();
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.commit, "abcdef12");

        let bad_target = br#"{"version":"0.2.0","url":"https://example.com/srs.exe","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","target":"i686-pc-windows-msvc"}"#;
        assert!(Manifest::parse(bad_target, Kind::Exe).is_err());
    }

    #[test]
    fn plugin_manifests_take_any_x64_windows_target() {
        let sha = "0".repeat(64);
        let gnu = manifest_json("1.2.0", "ext.dll", &sha, "x86_64-pc-windows-gnu");
        let m = Manifest::parse(&gnu, Kind::Plugin).unwrap();
        assert_eq!((m.version.as_str(), m.url.as_str()), ("1.2.0", "ext.dll"));
        assert!(Manifest::parse(&gnu, Kind::Exe).is_err());
        let msvc = manifest_json("1.2.0", "ext.dll", &sha, "x86_64-pc-windows-msvc");
        assert!(Manifest::parse(&msvc, Kind::Plugin).is_ok());
        let x86 = manifest_json("1.2.0", "ext.dll", &sha, "i686-pc-windows-msvc");
        assert!(Manifest::parse(&x86, Kind::Plugin).is_err());
        // No target says nothing, as for srs.exe.
        let none = br#"{"version":"1.2.0","url":"ext.dll","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#;
        assert!(Manifest::parse(none, Kind::Plugin).is_ok());
        let short = br#"{"version":"1.2.0","url":"ext.dll","sha256":"abc"}"#;
        assert!(Manifest::parse(short, Kind::Plugin).is_err());
    }

    #[test]
    fn plugins_are_compared_by_the_version_they_report() {
        let make = |version: &str, sha256: &str| Manifest {
            version: version.into(),
            url: "ext.dll".into(),
            sha256: sha256.into(),
            target: None,
            commit: String::new(),
        };
        let current = SemVer::parse("1.2.4").unwrap();
        let check = |m: &Manifest, dll: Option<&Path>| {
            should_update(m, &SemVer::parse(&m.version).unwrap(), &current, "", dll)
        };
        assert!(check(&make("1.2.5", &"0".repeat(64)), None));
        assert!(check(&make("v1.3.0", &"0".repeat(64)), None));
        assert!(!check(&make("1.2.4", &"0".repeat(64)), None));
        assert!(!check(&make("1.2.3", &"0".repeat(64)), None));
        // A rolling pre-release of the same version: only if the DLL is not that one already.
        let dir = temp_dir("upd-plugin-version");
        let dll = dir.join("ext.dll");
        std::fs::write(&dll, b"ext-dll").unwrap();
        assert!(check(&make("1.2.4-dev.abcdef0", &"0".repeat(64)), Some(&dll)));
        assert!(!check(&make("1.2.4-dev.abcdef0", &sha256_hex(b"ext-dll")), Some(&dll)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugin_dlls_must_be_x64_dlls_that_register_as_the_plugin() {
        const DLL: u16 = 0x2000;
        assert!(verify_pe(&pe(0x8664, DLL), Kind::Exe).is_err());
        assert!(verify_pe(&pe(0x8664, 0), Kind::Plugin).unwrap_err().contains("not a DLL"));
        assert!(verify_pe(&pe(0x014c, DLL), Kind::Plugin).unwrap_err().contains("architecture"));
        // A DLL that does not export srs_plugin_register is not even loaded.
        assert!(verify_pe(&pe(0x8664, DLL), Kind::Plugin)
            .unwrap_err()
            .contains("not an srs plugin"));
        let root = std::env::var("SystemRoot").unwrap();
        let version_dll = std::fs::read(format!(r"{root}\System32\version.dll")).unwrap();
        assert!(verify_pe(&version_dll, Kind::Plugin).unwrap_err().contains("not an srs plugin"));

        let ver = SemVer::parse("1.2.5").unwrap();
        assert!(verify_registration("ext", "1.2.5", "ext", &ver).is_ok());
        let wrong = verify_registration("other", "1.2.5", "ext", &ver).unwrap_err();
        assert!(wrong.contains("'other'"), "{wrong}");
        assert!(verify_registration("ext", "1.2.4", "ext", &ver).is_err());
        assert!(verify_registration("ext", "", "ext", &ver).is_err());
    }

    #[test]
    fn plugin_updates_with_a_wrong_hash_or_machine_leave_the_dll_alone() {
        let dir = temp_dir("upd-plugin-reject");
        let dll = dir.join("ext.dll");
        std::fs::write(&dll, b"old-dll").unwrap();
        let x86 = pe(0x014c, 0x2000);
        let x64 = pe(0x8664, 0x2000);
        let base = serve(
            vec![
                ("/hash.json", manifest_json("1.2.5", "x64.dll", &sha256_hex(b"other"), "")),
                ("/x86.json", manifest_json("1.2.5", "x86.dll", &sha256_hex(&x86), "")),
                ("/same.json", manifest_json("1.2.4", "x64.dll", &sha256_hex(&x64), "")),
                ("/x64.dll", x64.clone()),
                ("/x86.dll", x86.clone()),
            ],
            // Each file is asked for twice: how big it is, then for itself.
            7,
        );
        let cancel = Cancel::new();
        let run = |manifest: &str| {
            let target = plugin_target(&dir, format!("{base}/{manifest}"), "1.2.4");
            apply_update(&target, "", &cancel, None, &|_| {})
        };
        let err = run("hash.json").unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        let err = run("x86.json").unwrap_err();
        assert!(err.contains("architecture"), "{err}");
        // Not newer: nothing is downloaded.
        assert_eq!(run("same.json"), Ok(None));
        assert_eq!(std::fs::read(&dll).unwrap(), b"old-dll");
        let left: Vec<_> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["ext.dll"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_go_through_the_mirror() {
        let real = "https://github.com/owner/repo/releases/latest/download/update.json";
        assert_eq!(mirrored("", real), real);
        assert_eq!(mirrored("https://ghproxy.net/", real), format!("https://ghproxy.net/{real}"));
        // Through a local "mirror" that knows the real address by its path.
        let x86 = pe(0x014c, 0x2000);
        let manifest =
            manifest_json("1.2.5", "https://example.invalid/ext.dll", &sha256_hex(&x86), "");
        let base = serve(
            vec![
                ("/https://example.invalid/ext.json", manifest),
                ("/https://example.invalid/ext.dll", x86),
            ],
            3,
        );
        let dir = temp_dir("upd-mirror");
        std::fs::write(dir.join("ext.dll"), b"old-dll").unwrap();
        let target = plugin_target(&dir, "https://example.invalid/ext.json".into(), "1.2.4");
        // It got as far as checking the DLL, which it could only have from the mirror.
        let err =
            apply_update(&target, &format!("{base}/"), &Cancel::new(), None, &|_| {}).unwrap_err();
        assert!(err.contains("architecture"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn describe_plugin_tells_name_and_version_or_why_not() {
        let root = std::env::var("SystemRoot").unwrap();
        let said = describe_plugin(Path::new(&format!(r"{root}\System32\version.dll")));
        let said: Value = serde_json::from_str(&said).unwrap();
        let why = said["error"].as_str().unwrap();
        assert!(why.contains("which interface of srs") && said.get("name").is_none(), "{said}");
    }

    #[test]
    fn a_plugin_dll_is_replaced_while_its_copy_runs_and_restarts_with_srs() {
        let dir = temp_dir("upd-plugin-swap");
        let dll = dir.join("ext.dll");
        let root = std::env::var("SystemRoot").unwrap();
        std::fs::copy(format!(r"{root}\System32\version.dll"), &dll).unwrap();
        // srs runs a copy of it, as it does of every plugin DLL.
        let _running = crate::loader::Library::load_copy(&dll).unwrap();
        let before = crate::loader::stamp(&dll);
        let files = || {
            let entries = std::fs::read_dir(&dir).unwrap().flatten();
            entries.map(|e| e.file_name().into_string().unwrap()).collect::<Vec<_>>()
        };

        let target = plugin_target(&dir, String::new(), "1.0.0");
        let staged = staging_path(&target);
        stage(&staged, b"new-dll").unwrap();
        // Not where srs looks for plugins, should srs end now.
        assert_eq!(staged.parent().unwrap().parent(), Some(dir.as_path()));
        let plugins: Vec<_> = files().into_iter().filter(|f| dir.join(f).is_file()).collect();
        assert_eq!(plugins, ["ext.dll"]);
        install_plugin(&dll, &staged).unwrap();
        unstage(&staged, Kind::Plugin);
        assert_eq!(std::fs::read(&dll).unwrap(), b"new-dll");
        assert_eq!(files(), ["ext.dll"], "the old one is gone, and nothing is staged");
        // srs does not start the new one until it starts again.
        let after = crate::loader::stamp(&dll);
        assert_ne!(after, before);
        assert!(crate::loader::deferred(&dll, after));
        assert!(!crate::loader::deferred(&dll, before));

        // If it cannot be put in place, srs goes on as before.
        let missing = staging_path(&target);
        assert!(install_plugin(&dll, &missing).is_err());
        assert!(!crate::loader::deferred(&dll, after));
        assert_eq!(std::fs::read(&dll).unwrap(), b"new-dll");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_of_the_network_are_said_in_words_and_tried_again_later_and_later() {
        let timeout = "WinHttpReceiveResponse failed (win32 error 12002)";
        assert_eq!(
            failure_message(timeout, true, "zh"),
            format!("连接更新服务器超时。访问不了 GitHub 时，可在 [update] 的“镜像”中填写代理地址 ({timeout})")
        );
        assert_eq!(
            failure_message(timeout, false, "en"),
            format!("The update server did not answer in time ({timeout})")
        );
        // What is no failure of the network is said as it is.
        let other = "update SHA-256 checksum mismatch";
        assert_eq!(failure_message(other, true, "zh"), other);
        assert_eq!(
            failure_message("x failed (win32 error 5)", true, "zh"),
            "x failed (win32 error 5)"
        );

        let mut waits = vec![FIRST_RETRY];
        for _ in 0..7 {
            waits.push(later(*waits.last().unwrap()));
        }
        let minutes: Vec<u64> = waits.iter().map(|wait| wait.as_secs() / 60).collect();
        assert_eq!(minutes, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn a_download_goes_on_from_what_is_there_and_takes_all_when_the_server_gives_all() {
        let whole: Vec<u8> = (0..50_000u32).map(|n| n as u8).collect();
        let base = serve(vec![("/file", whole.clone())], 3);
        let url = format!("{base}/file");
        let cancel = Cancel::new();
        let dir = temp_dir("resume");
        let file = dir.join("file.part");
        let heard = Mutex::new(Vec::new());
        let told = |added: usize, of: Option<usize>| heard.lock().unwrap().push((added, of));

        // The rest of it: the server is asked for it from where it is.
        std::fs::write(&file, &whole[..20_000]).unwrap();
        let mut download = Download {
            bytes: whole[..20_000].to_vec(),
            file: Some(file.clone()),
            told: &told,
            ..Download::new()
        };
        http_fetch(&url, MAX_BINARY_BYTES, &cancel, None, &mut download).unwrap();
        assert_eq!(download.bytes, whole);
        assert_eq!(std::fs::read(&file).unwrap(), whole, "what is kept is what is there");
        let heard = heard.lock().unwrap();
        assert_eq!(heard.iter().map(|(added, _)| added).sum::<usize>(), 30_000);
        assert!(heard.iter().all(|(_, of)| *of == Some(50_000)), "{heard:?}");

        // What is there is of something else, and more than there is: all of it anew next time.
        let mut download = Download { bytes: vec![0; 60_000], ..Download::new() };
        let err = http_fetch(&url, MAX_BINARY_BYTES, &cancel, None, &mut download).unwrap_err();
        assert_eq!((err.as_str(), download.bytes.len()), ("HTTP status 416", 0));
        http_fetch(&url, MAX_BINARY_BYTES, &cancel, None, &mut download).unwrap();
        assert_eq!(download.bytes, whole);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_big_file_comes_in_pieces_at_once_and_each_goes_on_from_where_it_was() {
        let whole: Vec<u8> = (0..PIECES_FROM as u32 + 12_345).map(|n| (n % 251) as u8).collect();
        let small = whole[..5_000].to_vec();
        let base = serve(vec![("/big", whole.clone()), ("/small", small.clone())], 40);
        let cancel = Cancel::new();
        let dir = temp_dir("pieces");
        let part = dir.join("file.0123.part");
        let last = Mutex::new((0, None));
        let told = |got: usize, of: Option<usize>| *last.lock().unwrap() = (got, of);
        let fetch = |path: &str| {
            let url = format!("{base}{path}");
            fetch_file(&url, MAX_BINARY_BYTES, &cancel, None, &part, &told)
        };
        let left = || std::fs::read_dir(&dir).unwrap().count();

        assert_eq!(fetch("/big").unwrap(), whole);
        assert_eq!(*last.lock().unwrap(), (whole.len(), Some(whole.len())));
        assert_eq!(left(), 0, "nothing of it is left behind");

        // Two of the pieces are there from an earlier try, one whole and one half: only the rest
        // is asked for, and what is told counts from what was there.
        let bounds = |n: usize| (n * whole.len() / PIECES, (n + 1) * whole.len() / PIECES);
        let (from, to) = bounds(2);
        std::fs::write(piece_path(&part, 2), &whole[from..to]).unwrap();
        let (from, to) = bounds(5);
        std::fs::write(piece_path(&part, 5), &whole[from..from + (to - from) / 2]).unwrap();
        assert_eq!(fetch("/big").unwrap(), whole);
        assert_eq!(*last.lock().unwrap(), (whole.len(), Some(whole.len())));
        assert_eq!(left(), 0);

        // A small one comes in one go.
        assert_eq!(fetch("/small").unwrap(), small);
        assert_eq!(left(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_page_is_told_of_each_thing_and_what_is_ready_stays_so() {
        let dir = temp_dir("board");
        let target = |name: &str| Target {
            name: name.into(),
            ..plugin_target(&dir, String::new(), "1.0.0")
        };
        let (all, wanted) = ([target("a"), target("b")], [target("a")]);
        let board = Board::new(None);
        board.list(&all, &wanted);
        assert_eq!(board.text(), "a\t1.0.0\twaiting\t\nb\t1.0.0\toff\t");
        board.set("a", "failed", "no\tsuch\nhost");
        assert_eq!(board.text(), "a\t1.0.0\tfailed\tno such host\nb\t1.0.0\toff\t");
        board.set("a", "ready", "1.1.0");
        // Asked again: it is not checked again, as the file is the new one already.
        board.list(&all, &wanted);
        assert!(board.is("a", "ready"));
        assert_eq!(board.text(), "a\t1.0.0\tready\t1.1.0\nb\t1.0.0\toff\t");
    }

    #[test]
    fn updates_can_be_turned_off_for_each_plugin_srs_or_all() {
        let exe = || {
            let exe = Exe {
                manifest: "https://example.com/u.json".into(),
                version: "0.1.0".into(),
                commit: "abc".into(),
            };
            Some((exe, PathBuf::from("srs.exe")))
        };
        let plugin = |name: &str| Updatable {
            name: name.into(),
            version: "1.0.0".into(),
            url: "https://example.com/p.json".into(),
            path: format!("{name}.dll"),
            unused: false,
        };
        let names = |t: Vec<Target>| t.into_iter().map(|t| t.name).collect::<Vec<_>>();
        let plugins = || vec![plugin("a"), plugin("b")];
        let targets = |exe, plugins, skip: &[String]| targets(exe, plugins, skip, &BTreeMap::new());
        assert_eq!(names(targets(exe(), plugins(), &[])), ["srs", "a", "b"]);
        assert_eq!(names(targets(exe(), plugins(), &["b".into()])), ["srs", "a"]);
        assert_eq!(names(targets(exe(), plugins(), &[" srs ".into()])), ["a", "b"]);
        let no_url =
            Exe { manifest: String::new(), version: "0.1.0".into(), commit: String::new() };
        assert_eq!(names(targets(Some((no_url, "srs.exe".into())), plugins(), &[])), ["a", "b"]);
        let a = &targets(None, plugins(), &[])[0];
        assert_eq!(
            (a.kind, a.path.as_path(), a.version.as_str(), a.unused),
            (Kind::Plugin, Path::new("a.dll"), "1.0.0", false)
        );
        // One that srs does not load is checked as the others, and can be left out as they.
        let unused = || vec![plugin("a"), Updatable { unused: true, ..plugin("b") }];
        let all = targets(None, unused(), &[]);
        assert_eq!(all.iter().map(|t| t.unused).collect::<Vec<_>>(), [false, true]);
        assert_eq!(names(targets(None, unused(), &["b".into()])), ["a"]);

        // `[update.urls]` says where a plugin gets its updates from, in place of the plugin.
        let urls = [("b".to_string(), " https://example.com/beta.json ".to_string())].into();
        let manifests: Vec<String> =
            super::targets(None, plugins(), &[], &urls).into_iter().map(|t| t.manifest).collect();
        assert_eq!(manifests, ["https://example.com/p.json", "https://example.com/beta.json"]);
        let doc = winhook::toml::TomlDoc::parse(
            "[update.urls]\nhinata = \"https://example.com/beta.json\"\n[update]\nurl = 5\nurlz = 1\n",
        );
        let spec = crate::loader::builtin_spec(srs_plugin::plugin::register::<Updater>);
        let names = ["update".to_string()].into();
        let (values, complaints) = crate::config::resolve("update", &spec.settings, &doc, &names);
        assert_eq!(
            values.get("urls.hinata").and_then(|v| v.as_str()),
            Some("https://example.com/beta.json")
        );
        assert_eq!(complaints.len(), 2, "{complaints:?}");

        // `[update] enable = false` turns all of it off.
        let spec = crate::loader::builtin_spec(srs_plugin::plugin::register::<Updater>);
        let off = winhook::toml::TomlDoc::parse("[update]\nenable = false\n");
        assert!(crate::loader::objection_by(&spec, &off, "").is_some());
        let on = winhook::toml::TomlDoc::parse("");
        assert!(crate::loader::objection_by(&spec, &on, "").is_none());
    }

    #[test]
    fn http_get_handles_ok_redirect_404_and_size_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let path =
                    req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                let resp = match path {
                    "/redirect" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    "/ok" => {
                        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                            .to_string()
                    }
                    "/big" => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}",
                        "a".repeat(100)
                    ),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = sock.write_all(resp.as_bytes());
            }
        });

        let cancel = Cancel::new();
        let body = http_get(&format!("http://{addr}/redirect"), 64, &cancel, None).unwrap();
        assert_eq!(body, b"hello");

        assert!(http_get(&format!("http://{addr}/big"), 16, &cancel, None).is_err());
        assert!(http_get(&format!("http://{addr}/missing"), 64, &cancel, None).is_err());

        server.join().unwrap();
    }

    #[test]
    fn replace_from_staged_swaps_running_executable() {
        if let Ok(marker) = std::env::var("SRS_UPDATE_TEST_MARKER") {
            std::fs::write(marker, b"ready").unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        let dir = std::env::temp_dir().join(format!("srs-live-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("srs.exe");
        let staged = append_suffix(&exe, ".tmp");
        let marker = dir.join("ready");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();

        let mut child = Command::new(&exe)
            .args(["--exact", "update::tests::replace_from_staged_swaps_running_executable"])
            .env("SRS_UPDATE_TEST_MARKER", &marker)
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(marker.exists());

        std::fs::write(&staged, b"new-srs-exe").unwrap();
        replace_from_staged(&exe, &staged).unwrap();
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();

        assert!(alive);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-srs-exe");
        assert!(append_suffix(&exe, ".old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
