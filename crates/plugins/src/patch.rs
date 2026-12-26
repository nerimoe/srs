//! Built-in `patch` plugin: changes to the code of the game that the user turns on, made in
//! memory when the game starts (`Srs::set_patches`). The files of the game stay as they are, and
//! srs has no patch of its own: what there is to turn on comes from patch files.
//!
//! A patch file is for one build of one program of the game, and is called after it:
//! `<file name of the program>-<time of its build>.json`, all in lower case, the time being the
//! `TimeDateStamp` of the program in hex, such as `chusanapp.exe-6ad0af0b.json`. That time is the
//! same in every copy of a build, however it was unpacked, which the entry point is not. The
//! files are in the folder `srs_patches` next to that of the plugins. One puts them there by
//! hand, or names an address in `[patch] url`: srs then asks it for `<url>/<file>` for each
//! program that it starts, as `launch` says them (its state `programs`), once each time srs
//! runs, and again when the page of the plugin says so. What comes takes the place of the file
//! that was there; where nothing comes, that file stays. A game does not wait for it: it gets
//! the patches of the files that are there when it starts. The programs are those that srs
//! starts itself: with `launch` turned off, there are none to patch.
//!
//! In a file is a list of patches as spice2x has them (its `patches.json`), of which those of
//! the type `memory` are taken: each has a name, a description, and places, with the name of the
//! module (`dllName`), where in it (`offset`), and the bytes without and with the patch
//! (`dataDisabled`, `dataEnabled`) in hex. Unlike there, `offset` is where in the module as it
//! is loaded, from its start, and not where in its file: copies of a build differ in how their
//! files are laid out, and not in memory.
//!
//! Each patch is a setting of `[patch.set]`, on or off, and without the user saying anything it
//! is as the file of the game has it: a patch that the file comes with stays, and can be turned
//! off as well. A patch whose places have neither the one nor the other in the file is of another
//! build: it is not offered, and the log says where it does not fit. The hook looks at each place
//! again before it writes. A program that is packed is looked at as what it unpacks to, which
//! is what srs runs (`unpack.rs`): its patch file is the same, since the time of its build is.
//!
//! - Setting `url`, and `set.<program>_<patch>` for each patch.
//! - State `items`: what the page shows, one program per line,
//!   `<program>\t<patch file>\t<state>\t<note>`, the state being `none`, `ready`, `fetching` or
//!   `failed`. State `folder`: where the patch files are.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::Value as Json;
use srs_plugin::settings::{Setting, Table};
use srs_plugin::srs::{Patch as Place, Srs};
use srs_plugin::web::{Http, Page, Response, WebUi};
use srs_plugin::{config, text, Ctx, MergeMode, Plugin, Result, State, Subscription, Update, When};
use winhook::dprintf;

use crate::update::{http_get, Cancel};

/// Next to the folder of the plugins.
const FOLDER: &str = "srs_patches";
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

config! {
    #[name(en = "Patches", zh = "补丁", ja = "パッチ")]
    #[doc(
        en = "Changes to the code of the game, made in memory when it starts. The files of the game are not changed. Which patches there are is up to the patch files in the folder srs_patches.",
        zh = "对游戏代码的修改，在游戏启动时写入内存，不改动游戏文件。有哪些补丁取决于 srs_patches 文件夹中的补丁文件。",
        ja = "ゲームのコードへの変更。起動時にメモリ上で行い、ゲームのファイルは変更しません。使えるパッチは srs_patches フォルダーのパッチファイルで決まります。",
    )]
    pub struct Settings {
        #[name(en = "Patch address", zh = "补丁地址", ja = "パッチのアドレス")]
        #[doc(
            en = "The address of a folder of patch files on a server. Must be an https:// address. Each time srs starts, it gets the patch file of each program of the game from it, and the patches that fit are listed below. Empty: only the files that are in srs_patches are used.",
            zh = "服务器上存放补丁文件的目录地址，须为 https:// 地址。srs 每次启动时从该地址取得游戏各程序对应的补丁文件，适用的补丁会列在下方。留空则只使用 srs_patches 中已有的文件。",
            ja = "サーバー上のパッチファイルのフォルダーのアドレス。https:// のアドレスに限ります。srs は起動のたびに、ゲームの各プログラムのパッチファイルをここから取得し、適用できるパッチを以下に並べます。空欄なら srs_patches にあるファイルだけを使います。",
        )]
        url: String = "",
        #[name(en = "Patches", zh = "各补丁的开关", ja = "各パッチの設定")]
        #[doc(
            en = "Each patch of the patch files, on or off. A patch that is not set here stays as the file of the game has it. Takes effect when the game starts again.",
            zh = "补丁文件中各补丁的开关。未在此设置的补丁保持游戏文件中的原状。重新启动游戏后生效。",
            ja = "パッチファイルの各パッチのオン・オフ。ここで設定しないパッチは、ゲームのファイルのままです。ゲームの再起動後に反映されます。",
        )]
        set: Table<bool>,
    }
}

/// A program or DLL of the game as it is on disk.
struct Image {
    timestamp: u32,
    /// Where each part is in memory, how much of it is in the file, and where.
    sections: Vec<(u32, u32, u32)>,
    bytes: Vec<u8>,
}

impl Image {
    fn of(bytes: Vec<u8>) -> Option<Self> {
        let u16_at = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
        let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        let pe = u32_at(0x3c)? as usize;
        if bytes.get(..2)? != b"MZ" || bytes.get(pe..pe + 4)? != b"PE\0\0" {
            return None;
        }
        let (count, optional) = (u16_at(pe + 6)? as usize, u16_at(pe + 20)? as usize);
        let timestamp = u32_at(pe + 8)?;
        let first = pe + 24 + optional;
        let section = |n: usize| {
            let at = first + n * 40;
            Some((u32_at(at + 12)?, u32_at(at + 16)?, u32_at(at + 20)?))
        };
        let sections = (0..count).map(section).collect::<Option<Vec<_>>>()?;
        Some(Self { timestamp, sections, bytes })
    }

    /// The program at `path` as it runs: one that is packed, as what it unpacks to, which is
    /// what the game has in memory and what patches are for.
    fn read(path: &Path) -> std::result::Result<Self, String> {
        let file = std::fs::read(path).map_err(|e| e.to_string())?;
        let (program, _) = crate::unpack::program(file)?;
        Self::of(program).ok_or_else(|| "it is no program".to_string())
    }

    /// What the file has for `len` bytes at `at` of the program as it is loaded.
    fn at(&self, at: u32, len: usize) -> Option<&[u8]> {
        let (start, _, raw) = self.sections.iter().find(|(start, size, _)| {
            *start <= at && u64::from(at) + len as u64 <= u64::from(*start) + u64::from(*size)
        })?;
        let from = (*raw + (at - *start)) as usize;
        self.bytes.get(from..from + len)
    }
}

/// One place of a patch.
#[derive(Clone, Debug, PartialEq)]
struct Spot {
    module: String,
    at: u32,
    off: Vec<u8>,
    on: Vec<u8>,
}

/// A patch as a file has it.
#[derive(Clone, Debug, PartialEq)]
struct Definition {
    name: String,
    about: String,
    spots: Vec<Spot>,
}

fn hex(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if digits.is_empty() || digits.len() % 2 != 0 {
        return None;
    }
    let pairs = digits.chunks(2).map(|pair| std::str::from_utf8(pair).ok());
    pairs.map(|pair| u8::from_str_radix(pair?, 16).ok()).collect()
}

fn spot(place: &Json) -> std::result::Result<Spot, String> {
    let text = |key: &str| place.get(key).and_then(Json::as_str).ok_or(format!("no {key}"));
    let at = place.get("offset").and_then(Json::as_u64).ok_or("no offset")?;
    let at = u32::try_from(at).map_err(|_| "an offset that is in no module")?;
    let off = hex(text("dataDisabled")?).ok_or("dataDisabled is not in hex")?;
    let on = hex(text("dataEnabled")?).ok_or("dataEnabled is not in hex")?;
    if off.len() != on.len() {
        return Err("dataDisabled and dataEnabled are not of one length".to_string());
    }
    Ok(Spot { module: text("dllName")?.to_string(), at, off, on })
}

/// The patches of a file, and what it has that is not taken, each with why.
fn definitions(json: &str) -> std::result::Result<(Vec<Definition>, Vec<String>), String> {
    let json: Json =
        serde_json::from_str(json.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    let list = json.as_array().ok_or("it is not a list of patches")?;
    let (mut taken, mut left) = (Vec::new(), Vec::new());
    for patch in list {
        let text = |key: &str| patch.get(key).and_then(Json::as_str).unwrap_or_default().trim();
        // One without a name says something of the file, and a group is none.
        let (name, kind) = (text("name"), text("type"));
        if name.is_empty() || kind == "group" {
            continue;
        }
        if kind != "memory" {
            left.push(format!("'{name}': patches of the type '{kind}' are not taken yet"));
            continue;
        }
        let places = patch.get("patches").and_then(Json::as_array);
        let spots: std::result::Result<Vec<Spot>, String> =
            places.into_iter().flatten().map(spot).collect();
        match spots {
            Ok(spots) if !spots.is_empty() => {
                let about = [text("description"), text("caution")];
                let about: Vec<&str> = about.into_iter().filter(|part| !part.is_empty()).collect();
                taken.push(Definition { name: name.to_string(), about: about.join(" "), spots });
            }
            Ok(_) => left.push(format!("'{name}': it has no places")),
            Err(why) => left.push(format!("'{name}': {why}")),
        }
    }
    Ok((taken, left))
}

/// Whether the file of the game has a patch, by what `read` finds at each of its places. `Err`
/// says where it has neither, or both: the patch is of another build then.
fn on_disk(
    patch: &Definition,
    read: impl Fn(&Spot) -> Option<Vec<u8>>,
) -> std::result::Result<bool, String> {
    let mut found: Option<bool> = None;
    for spot in &patch.spots {
        let at = format!("{}+{:x}", spot.module, spot.at);
        let bytes = read(spot).ok_or(format!("{at} is not in the file"))?;
        let on = match bytes {
            bytes if bytes == spot.on => true,
            bytes if bytes == spot.off => false,
            bytes => {
                let has: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                return Err(format!("{at} has {has}"));
            }
        };
        if found.is_some_and(|before| before != on) {
            return Err(format!(
                "{at} is {}, and other places are not",
                if on { "on" } else { "off" }
            ));
        }
        found = Some(on);
    }
    found.ok_or_else(|| "it has no places".to_string())
}

/// A name as a key of the config has it: lower case letters, digits and `_`.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        match c.is_ascii_alphanumeric() {
            true => out.push(c.to_ascii_lowercase()),
            false if !out.ends_with('_') && !out.is_empty() => out.push('_'),
            false => {}
        }
    }
    let out = out.trim_end_matches('_');
    if out.is_empty() {
        "patch".to_string()
    } else {
        out.to_string()
    }
}

/// The program that a command line starts.
fn program_of(command: &str) -> Option<PathBuf> {
    let command = command.trim();
    let path = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => {
            let end = command.to_ascii_lowercase().find(".exe").map(|at| at + 4);
            &command[..end.unwrap_or(command.find(char::is_whitespace).unwrap_or(command.len()))]
        }
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The patch file of a program: its file name and the time of its build, in lower case.
fn file_of(name: &str, timestamp: u32) -> String {
    format!("{}-{timestamp:08x}.json", name.to_ascii_lowercase())
}

/// A patch that fits the game, with whether its file has it.
struct Offer {
    /// `<program>_<patch>`, as `[patch.set]` and the hook have it.
    key: String,
    program: String,
    patch: Definition,
    on_disk: bool,
}

impl Offer {
    /// The places to change for the patch to be on or off, none if the file has it so.
    fn places(&self, on: bool) -> Vec<Place> {
        let place = |spot: &Spot| {
            let (bytes, before) = if on { (&spot.on, &spot.off) } else { (&spot.off, &spot.on) };
            Place {
                module: spot.module.clone(),
                at: spot.at,
                patch: self.key.clone(),
                bytes: bytes.clone(),
                before: vec![before.clone()],
            }
        };
        match on == self.on_disk {
            true => Vec::new(),
            false => self.patch.spots.iter().map(place).collect(),
        }
    }

    fn setting(&self) -> Setting {
        let name = format!("{}: {}", self.program, self.patch.name);
        let mut setting = Setting::new(format!("set.{}", self.key), Some(self.on_disk));
        for lang in ["en", "zh", "ja"] {
            setting = setting.text(lang, &name, &self.patch.about);
        }
        setting
    }
}

/// What a patch file gives for the program at `path`: the patches that fit, and what to say of
/// the others.
fn offers(
    path: &Path,
    image: &Image,
    json: &str,
) -> std::result::Result<(Vec<Offer>, Vec<String>), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let (patches, mut said) = definitions(json)?;
    // A patch may have places in DLLs next to the program.
    let others: Mutex<BTreeMap<String, Option<Arc<Image>>>> = Mutex::default();
    let read = |spot: &Spot| {
        if spot.module.eq_ignore_ascii_case(&name) {
            return image.at(spot.at, spot.off.len()).map(<[u8]>::to_vec);
        }
        let mut others = others.lock().unwrap();
        let other = others
            .entry(spot.module.to_ascii_lowercase())
            .or_insert_with(|| Image::read(&path.with_file_name(&spot.module)).ok().map(Arc::new));
        other.as_ref()?.at(spot.at, spot.off.len()).map(<[u8]>::to_vec)
    };
    let mut all: Vec<Offer> = Vec::new();
    for patch in patches {
        match on_disk(&patch, read) {
            Ok(on_disk) => {
                let base = format!("{}_{}", slug(&stem), slug(&patch.name));
                let taken = |key: &str| all.iter().any(|offer| offer.key == key);
                let key = match taken(&base) {
                    false => base,
                    true => (2..).map(|n| format!("{base}_{n}")).find(|key| !taken(key)).unwrap(),
                };
                all.push(Offer { key, program: name.clone(), patch, on_disk });
            }
            Err(why) => said.push(format!("'{}' is not for this {name}: {why}", patch.name)),
        }
    }
    Ok((all, said))
}

/// Gets the patch file `file` from the address `base` and keeps it in `folder`, in place of the
/// one that is there. What is no list of patches is not kept: a server may answer with a page of
/// its own.
fn fetch_file(
    base: &str,
    file: &str,
    folder: &Path,
    cancel: &Cancel,
) -> std::result::Result<(), String> {
    let base = base.trim().trim_end_matches('/');
    let bytes = http_get(&format!("{base}/{file}"), MAX_FILE_BYTES, cancel, None)?;
    let json = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    definitions(&json)?;
    let temp = folder.join(format!("{file}.tmp"));
    let write = std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(&temp, json))
        .and_then(|()| std::fs::rename(&temp, folder.join(file)));
    write.map_err(|e| e.to_string())
}

/// A state of another plugin, with whoever hears of its changes.
#[derive(Clone)]
struct Heard(State, #[allow(dead_code)] Arc<Subscription>);

/// A program as it was read, with when its file was written and how long it is.
type Read = (Option<std::time::SystemTime>, u64, Arc<Image>);

enum Wake {
    /// Something that the patches depend on is another.
    Look,
    /// A process of the game is about to learn of the patches, and waits to hear that they are
    /// as the files are now.
    Asked(mpsc::Sender<()>),
    /// The patch files are to be asked for again.
    Fetch,
    /// A patch file has come, or has not.
    Fetched(String, std::result::Result<(), String>),
    Stop,
}

struct Patcher {
    ctx: Ctx,
    srs: Srs,
    lang: String,
    folder: PathBuf,
    items: State,
    /// `programs` of `launch`, while that is there.
    programs: When<Heard>,
    wanted: Arc<Mutex<(String, BTreeMap<String, bool>)>>,
    /// What the last fetch said of each patch file.
    fetched: Mutex<BTreeMap<String, (&'static str, String)>>,
    /// What was said of each program, so that it is said once.
    said: Mutex<BTreeMap<String, Vec<String>>>,
    /// The programs as they were read, each until its file is another.
    read: Mutex<BTreeMap<PathBuf, Read>>,
    /// The patch files that were asked for since srs runs.
    asked: Mutex<std::collections::BTreeSet<String>>,
    /// To the thread that fetches: an address and a patch file.
    fetch: mpsc::Sender<(String, String)>,
}

impl Patcher {
    /// The programs that srs starts, as plugins say, with their patch files.
    fn image(&self, path: &Path) -> Option<Arc<Image>> {
        let file = std::fs::metadata(path).ok()?;
        let now = (file.modified().ok(), file.len());
        let mut read = self.read.lock().unwrap();
        if let Some((modified, len, image)) = read.get(path) {
            if (*modified, *len) == now {
                return Some(image.clone());
            }
        }
        let image = Arc::new(Image::read(path).ok()?);
        read.insert(path.to_path_buf(), (now.0, now.1, image.clone()));
        Some(image)
    }

    fn programs(&self) -> Vec<(PathBuf, Arc<Image>, String)> {
        let mut all: Vec<(PathBuf, Arc<Image>, String)> = Vec::new();
        let said = self.programs.get().map(|heard| {
            heard.0.value(|v| String::from_utf8_lossy(v.unwrap_or_default()).into_owned())
        });
        // A line each: what the program is to srs, and its command line.
        let commands =
            said.iter().flat_map(|said| said.lines()).filter_map(|line| line.split_once('\t'));
        for (_, command) in commands {
            let Some(path) = program_of(command) else { continue };
            let Some(image) = self.image(&path) else { continue };
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let file = file_of(&name, image.timestamp);
            if !all.iter().any(|(.., other)| *other == file) {
                all.push((path, image, file));
            }
        }
        all
    }

    /// Reads the patch files of the programs, and tells the user, the page and the game.
    fn look(&self) {
        let (mut settings, mut places, mut items) = (Vec::new(), Vec::new(), Vec::new());
        let wanted = self.wanted.lock().unwrap().1.clone();
        for (path, image, file) in self.programs() {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let fetched = self.fetched.lock().unwrap().get(&file).cloned();
            let json = std::fs::read_to_string(self.folder.join(&file));
            let (state, note, said) = match json
                .map_err(|e| e.to_string())
                .and_then(|json| offers(&path, &image, &json))
            {
                Ok((offers, said)) => {
                    let mut on = Vec::new();
                    for offer in &offers {
                        let key = offer.key.as_str();
                        let turned = wanted.get(key).copied().unwrap_or(offer.on_disk);
                        let changed = offer.places(turned);
                        if !changed.is_empty() {
                            on.push(format!(
                                "{} {}",
                                offer.patch.name,
                                if turned { "on" } else { "off" }
                            ));
                        }
                        places.extend(changed);
                        settings.push(offer.setting());
                    }
                    let mut said = said;
                    if !on.is_empty() {
                        said.push(format!("{name}: {}", on.join(", ")));
                    }
                    let count = offers.len();
                    let note = text!(
                        &self.lang,
                        en = "{count} patches",
                        zh = "{count} 个补丁",
                        ja = "{count} 個のパッチ",
                    );
                    ("ready", note, said)
                }
                // No file is nothing to say, unless one was asked for and did not come.
                Err(_) if !self.folder.join(&file).exists() => match fetched {
                    Some((state, note)) => (state, note, Vec::new()),
                    None => ("none", String::new(), Vec::new()),
                },
                Err(why) => ("failed", why.clone(), vec![format!("{file} cannot be used: {why}")]),
            };
            let mut before = self.said.lock().unwrap();
            if before.get(&file) != Some(&said) {
                for line in &said {
                    dprintf!("Patch: {line}\n");
                }
                before.insert(file.clone(), said);
            }
            items.push(format!("{name}\t{file}\t{state}\t{note}"));
        }
        let _ = self.ctx.describe_settings(&settings);
        let _ = self.srs.set_patches(&places);
        self.items.set(items.join("\n").as_bytes());
    }

    /// Asks the address of the settings for the patch file of each program that was not asked
    /// for yet. The files come on another thread: no game waits for a server.
    fn ask(&self) {
        let base = self.wanted.lock().unwrap().0.trim().to_string();
        if base.is_empty() {
            return;
        }
        let mut new = false;
        for (_, _, file) in self.programs() {
            if self.asked.lock().unwrap().insert(file.clone()) {
                self.fetched.lock().unwrap().insert(file.clone(), ("fetching", String::new()));
                new |= self.fetch.send((base.clone(), file)).is_ok();
            }
        }
        if new {
            self.look();
        }
    }

    /// Takes note of what came of asking for `file`.
    fn fetched(&self, file: String, got: std::result::Result<(), String>) {
        let mut fetched = self.fetched.lock().unwrap();
        match got {
            Ok(()) => {
                dprintf!("Patch: {file} is fetched\n");
                fetched.remove(&file);
            }
            // The server has no patches for this build, which is nothing gone wrong.
            Err(why) if why == "HTTP status 404" => {
                dprintf!("Patch: the server has no {file}\n");
                fetched.remove(&file);
            }
            Err(why) => {
                dprintf!("Patch: {file} is not fetched: {why}\n");
                fetched.insert(file, ("failed", why));
            }
        }
        drop(fetched);
        self.look();
    }
}

pub struct Patch {
    wanted: Arc<Mutex<(String, BTreeMap<String, bool>)>>,
    wake: mpsc::Sender<Wake>,
}

fn wanted(settings: &Settings) -> (String, BTreeMap<String, bool>) {
    (settings.url.clone(), settings.set.0.clone())
}

impl Plugin for Patch {
    const NAME: &'static str = "patch";
    const CATEGORY: srs_plugin::Category = srs_sega::category::GAME;
    const PROVIDES: &'static [&'static str] = &["patch"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("patch")?;
        let (wake, woken) = mpsc::channel();
        let wanted = Arc::new(Mutex::new(wanted(&settings)));
        if srs.describing()? {
            return Ok(Self { wanted, wake });
        }
        let plugins = PathBuf::from(srs.plugins()?);
        let folder = plugins.parent().unwrap_or(Path::new("")).join(FOLDER);
        svc.state("folder", MergeMode::Latest)?.set(folder.to_string_lossy().as_bytes());

        // What srs starts is what `launch` says.
        let look = wake.clone();
        let programs = ctx.when_service("launch", move |_, launch| {
            let said = launch.state("programs")?;
            let wake = look.clone();
            let heard = said.subscribe(true, move |_| _ = wake.send(Wake::Look))?;
            Ok(Heard(said, Arc::new(heard)))
        })?;
        let (fetch, jobs) = mpsc::channel::<(String, String)>();
        let patcher = Patcher {
            ctx,
            srs,
            lang: srs.language().unwrap_or_default(),
            folder,
            items: svc.state("items", MergeMode::Latest)?,
            programs,
            wanted: wanted.clone(),
            fetched: Mutex::default(),
            said: Mutex::default(),
            read: Mutex::default(),
            asked: Mutex::default(),
            fetch,
        };
        // A game gets the patches as the files are when it starts, whatever was read before.
        let asked = wake.clone();
        srs.on_handshake(move || {
            let (done, told) = mpsc::channel();
            if asked.send(Wake::Asked(done)).is_ok() {
                let _ = told.recv_timeout(Duration::from_secs(10));
            }
        })?;

        // Where there are pages, one of them says which patch files there are, and fetches them.
        let asked = wake.clone();
        ctx.when(move |_, (http, webui): (Http, WebUi)| {
            let asked = asked.clone();
            http.on_request(move |request| {
                let fetch = request.method == "POST" && request.path == "/pages/patch/fetch";
                fetch.then(|| {
                    let _ = asked.send(Wake::Fetch);
                    Response::json("{}")
                })
            })?;
            let page = Page::new("patch")
                .order(850)
                .icon("M20.5 11H19V7a2 2 0 0 0-2-2h-4V3.5a2.5 2.5 0 0 0-5 0V5H4a2 2 0 0 0-2 2v3.8h1.5a2.7 2.7 0 0 1 0 5.4H2V20a2 2 0 0 0 2 2h3.8v-1.5a2.7 2.7 0 0 1 5.4 0V22H17a2 2 0 0 0 2-2v-4h1.5a2.5 2.5 0 0 0 0-5z")
                .text("en", "Patches")
                .text("zh", "补丁")
                .text("ja", "パッチ");
            webui.page(&http, &page, include_str!("patch.html"))
        })?;

        // Files are read on a thread of the plugin, whoever asks, and fetched on another, so
        // that a server that takes long keeps no game waiting.
        let cancel = Arc::new(Cancel::new());
        let (fetching, came, to) = (cancel.clone(), wake.clone(), patcher.folder.clone());
        ctx.spawn("patch", move |_| {
            patcher.look();
            patcher.ask();
            loop {
                match woken.recv() {
                    Ok(Wake::Look) => {
                        patcher.look();
                        patcher.ask();
                    }
                    Ok(Wake::Asked(done)) => {
                        patcher.look();
                        let _ = done.send(());
                    }
                    Ok(Wake::Fetch) => {
                        patcher.asked.lock().unwrap().clear();
                        patcher.ask();
                    }
                    Ok(Wake::Fetched(file, got)) => patcher.fetched(file, got),
                    Ok(Wake::Stop) | Err(_) => return,
                }
            }
        })?;
        // It ends when the thread above does, which has the other end.
        ctx.spawn("patch-fetch", move |_| {
            while let Ok((base, file)) = jobs.recv() {
                let got = fetch_file(&base, &file, &to, &fetching);
                let _ = came.send(Wake::Fetched(file, got));
            }
        })?;
        // After the thread, so that this runs before it is waited for: the last one added runs
        // first.
        let told = wake.clone();
        ctx.on_stop(move || {
            cancel.abort();
            let _ = told.send(Wake::Stop);
        });
        Ok(Self { wanted, wake })
    }

    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        let now = wanted(&settings);
        // Another address is asked at once.
        let another = now.0.trim() != self.wanted.lock().unwrap().0.trim();
        *self.wanted.lock().unwrap() = now;
        let _ = self.wake.send(if another { Wake::Fetch } else { Wake::Look });
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program of two parts: 0x1000 in memory is 0x200 in the file, and 0x3000 is 0x400.
    fn program(timestamp: u32) -> Vec<u8> {
        let mut file = vec![0u8; 0x600];
        file[..2].copy_from_slice(b"MZ");
        file[0x3c] = 0x40;
        file[0x40..0x44].copy_from_slice(b"PE\0\0");
        file[0x46] = 2;
        file[0x48..0x4c].copy_from_slice(&timestamp.to_le_bytes());
        file[0x54] = 0xe0;
        for (n, (at, raw)) in [(0x1000u32, 0x200u32), (0x3000, 0x400)].into_iter().enumerate() {
            let section = 0x40 + 24 + 0xe0 + n * 40;
            file[section + 12..section + 16].copy_from_slice(&at.to_le_bytes());
            file[section + 16..section + 20].copy_from_slice(&0x200u32.to_le_bytes());
            file[section + 20..section + 24].copy_from_slice(&raw.to_le_bytes());
        }
        file[0x210..0x212].copy_from_slice(&[0x75, 0x3f]);
        file[0x420] = 0x01;
        file
    }

    #[test]
    fn a_patch_file_is_called_after_the_program_and_the_time_of_its_build() {
        let image = Image::of(program(0x6ad0af0b)).unwrap();
        assert_eq!(file_of("chusanApp.exe", image.timestamp), "chusanapp.exe-6ad0af0b.json");
        assert!(Image::of(b"MZ no program".to_vec()).is_none());
        // Places are where the program is in memory, wherever that is in the file.
        assert_eq!(image.at(0x1010, 2), Some(&[0x75, 0x3f][..]));
        assert_eq!(image.at(0x3020, 1), Some(&[0x01][..]));
        assert_eq!(image.at(0x210, 2), None);
        assert_eq!(image.at(0x11ff, 2), None);
    }

    #[test]
    fn the_program_of_a_command_line() {
        let of = |command| program_of(command).map(|path| path.to_string_lossy().into_owned());
        assert_eq!(of(r"bin\chusanApp.exe"), Some(r"bin\chusanApp.exe".into()));
        assert_eq!(
            of(r"my game\Sinmai.exe -screen-fullscreen 0"),
            Some(r"my game\Sinmai.exe".into())
        );
        assert_eq!(of(r#""a b\x.exe" -f"#), Some(r"a b\x.exe".into()));
        assert_eq!(of("  "), None);
    }

    const FILE: &str = r#"[
        {"version": "of a server"},
        {"type": "group", "id": "g", "name": "Sound", "description": ""},
        {"name": "Two channels", "description": "For speakers.", "caution": "May be silent.",
         "type": "memory", "group": "g",
         "patches": [{"dllName": "game.exe", "offset": 4112, "dataDisabled": "753F", "dataEnabled": "90 90"}]},
        {"name": "Shared sound", "description": "", "type": "memory",
         "patches": [{"dllName": "game.exe", "offset": 12320, "dataDisabled": "01", "dataEnabled": "00"},
                     {"dllName": "game.exe", "offset": 4112, "dataDisabled": "eb3f", "dataEnabled": "753f"}]},
        {"name": "Of another build", "description": "", "type": "memory",
         "patches": [{"dllName": "game.exe", "offset": 4113, "dataDisabled": "aa", "dataEnabled": "bb"}]},
        {"name": "Shared sound", "description": "again", "type": "memory",
         "patches": [{"dllName": "game.exe", "offset": 12320, "dataDisabled": "00", "dataEnabled": "01"}]},
        {"name": "A number", "description": "", "type": "number",
         "patch": {"dllName": "game.exe", "offset": 1, "size": 4, "min": 0, "max": 9}}
    ]"#;

    #[test]
    fn the_patches_of_a_file_that_fit_the_program_are_offered_as_its_file_has_them() {
        let (patches, left) = definitions(FILE).unwrap();
        assert_eq!(patches.len(), 4);
        assert_eq!(patches[0].about, "For speakers. May be silent.");
        assert_eq!(patches[0].spots[0].on, [0x90, 0x90]);
        assert_eq!(left, ["'A number': patches of the type 'number' are not taken yet"]);
        assert!(definitions("<html>").is_err() && definitions("{}").is_err());

        let image = Image::of(program(1)).unwrap();
        let (offers, said) = offers(Path::new(r"bin\Game.exe"), &image, FILE).unwrap();
        let keys: Vec<(&str, bool)> = offers.iter().map(|o| (o.key.as_str(), o.on_disk)).collect();
        // The second has one place off and one on; the last is on in the file.
        assert_eq!(keys, [("game_two_channels", false), ("game_shared_sound", true)]);
        assert_eq!(
            said,
            [
                "'A number': patches of the type 'number' are not taken yet",
                "'Shared sound' is not for this Game.exe: game.exe+1010 is on, and other places are not",
                "'Of another build' is not for this Game.exe: game.exe+1011 has 3f",
            ]
        );

        // As the file has it, there is nothing to change; the other way, each place is.
        assert_eq!(offers[0].places(false), []);
        assert_eq!(
            offers[0].places(true),
            [Place {
                module: "game.exe".into(),
                at: 0x1010,
                patch: "game_two_channels".into(),
                bytes: vec![0x90, 0x90],
                before: vec![vec![0x75, 0x3f]],
            }]
        );
        // One that the file comes with can be turned off.
        assert_eq!(offers[1].places(true), []);
        assert_eq!(offers[1].places(false)[0].bytes, [0x00]);
        let setting = offers[1].setting();
        assert_eq!(setting.key, "set.game_shared_sound");
    }

    /// Answers `requests` requests for files by their path, with 404 for any other.
    fn serve(files: Vec<(&'static str, &'static str)>, requests: usize) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/patches/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().take(requests).flatten() {
                let mut request = [0u8; 2048];
                let n = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let found = files.iter().find(|(name, _)| path == format!("/patches/{name}"));
                let answer = match found {
                    Some((_, body)) => {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    }
                    None => {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    }
                };
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        base
    }

    #[test]
    fn a_patch_file_of_the_address_takes_the_place_of_the_one_that_is_there() {
        let folder = std::env::temp_dir().join(format!("srs_patch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let base =
            serve(vec![("a.exe-00000001.json", FILE), ("page.exe-00000001.json", "<html>")], 4);
        let cancel = Cancel::new();
        let kept = |file: &str| std::fs::read_to_string(folder.join(file)).ok();

        assert_eq!(fetch_file(&base, "a.exe-00000001.json", &folder, &cancel), Ok(()));
        assert_eq!(kept("a.exe-00000001.json").as_deref(), Some(FILE));
        // Without the `/` at its end, the address is the same.
        std::fs::write(folder.join("a.exe-00000001.json"), "[]").unwrap();
        let bare = base.trim_end_matches('/');
        assert_eq!(fetch_file(bare, "a.exe-00000001.json", &folder, &cancel), Ok(()));
        assert_eq!(kept("a.exe-00000001.json").as_deref(), Some(FILE));

        // A build that the server has nothing for, and an answer that is no list of patches:
        // what is there stays.
        std::fs::write(folder.join("none.exe-00000002.json"), "[]").unwrap();
        let none = fetch_file(&base, "none.exe-00000002.json", &folder, &cancel);
        assert_eq!(none, Err("HTTP status 404".to_string()));
        assert_eq!(kept("none.exe-00000002.json").as_deref(), Some("[]"));
        assert!(fetch_file(&base, "page.exe-00000001.json", &folder, &cancel).is_err());
        assert_eq!(kept("page.exe-00000001.json"), None);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn names_are_keys_of_the_config() {
        assert_eq!(slug("Force 2 channel audio output"), "force_2_channel_audio_output");
        assert_eq!(slug("  Bypass 1080P Check!! "), "bypass_1080p_check");
        assert_eq!(slug("补丁"), "patch");
    }
}
