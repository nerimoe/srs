//! Built-in `vfs` plugin: the folders that the game takes for the drives of a cabinet. It says where
//! the paths of a cabinet lead here, and the registry values that name its drives, through `srs`
//! (`Srs::set_paths`, `Srs::set_registry`), as any plugin could, and has the functions of amdaemon
//! that name them say the same (`Srs::set_functions`). It makes the folders that are
//! missing, and the `ICF1` that dumps come without.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use srs_plugin::srs::{Answer, RegValue, Srs};
use srs_plugin::{config, Ctx, Error, Plugin, Result, Update};

use crate::icf::{self, IcfStatus, Time};

config! {
    #[name(en = "Game data folders", zh = "游戏数据文件夹", ja = "ゲームデータのフォルダー")]
    #[doc(
        en = "The folders the game uses as the drives of a cabinet. Relative paths start at the game's folder. When turned off, the game accesses the original drive paths of a cabinet and usually cannot find its data.
              Takes effect when the game starts again.",
        zh = "游戏作为机台各磁盘使用的文件夹，相对路径以游戏所在目录为基准。关闭时游戏访问机台原本的磁盘路径，通常找不到数据。
              重新启动游戏后生效。",
        ja = "ゲームが筐体の各ドライブとして使うフォルダー。相対パスはゲームのフォルダーが基準です。オフにするとゲームは筐体本来のドライブのパスにアクセスし、通常はデータが見つかりません。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "amfs", zh = "amfs", ja = "amfs")]
        #[doc(
            en = "System files of the cabinet, such as ICF1. srs creates ICF1 if it is missing.",
            zh = "机台的系统文件，例如 ICF1；缺少时由 srs 生成。",
            ja = "ICF1 などの筐体のシステムファイル。ICF1 がなければ srs が作ります。",
        )]
        amfs: String = "amfs",
        #[name(en = "option", zh = "option", ja = "option")]
        #[doc(
            en = "Updates and events, such as A000 or A001.",
            zh = "更新和活动数据，例如 A000、A001。",
            ja = "A000、A001 などのアップデートやイベントのデータ。",
        )]
        option: String = "option",
        #[name(en = "appdata", zh = "appdata", ja = "appdata")]
        #[doc(
            en = "Where the game stores its save data.",
            zh = "游戏保存数据的位置。",
            ja = "ゲームがデータを保存する場所。",
        )]
        appdata: String = "appdata",
    }
}

/// Where a cabinet has its options.
const OPTION: &str = r"C:\Mount\Option";

/// `raw` as a whole path that ends in `\`, from where srs runs, which is where the game does.
fn folder(raw: &str) -> String {
    let mut path = PathBuf::from(raw.trim());
    if path.is_relative() {
        // As segatools has it.
        if let Some(base) =
            std::env::var_os("SEGATOOLS_VFS_RELATIVE_PATH").filter(|b| !b.is_empty())
        {
            path = PathBuf::from(base).join(path);
        }
        if let Ok(cwd) = std::env::current_dir() {
            path = cwd.join(path);
        }
    }
    let mut text = path.to_string_lossy().replace('/', "\\");
    if !text.ends_with('\\') {
        text.push('\\');
    }
    text
}

impl Settings {
    /// Where the paths of a cabinet lead: `(from, to)`.
    fn paths(&self, home: &str) -> Result<Vec<(&'static str, String)>> {
        let needed = |what: &str, raw: &str| match raw.trim() {
            "" => Err(Error(format!("{what} is not set, so the game would not find its data"))),
            raw => Ok(folder(raw)),
        };
        let (amfs, appdata) = (needed("amfs", &self.amfs)?, needed("appdata", &self.appdata)?);
        let mut paths = vec![
            // The game writes this next to what it saves, not to the system files.
            (r"E:\tmpIcf.icf", format!("{appdata}tmpIcf.icf")),
            ("E:", amfs),
            ("Y:", appdata),
            (r"C:\Documents and Settings\AppUser", home.to_string()),
            (r"C:\Users\AppUser", home.to_string()),
        ];
        if !self.option.trim().is_empty() {
            paths.push((OPTION, folder(&self.option)));
        }
        Ok(paths)
    }
}

/// What to say in `lang` when `amfs_dir` has no readable `ICF1` / `ICF2`, and srs has made none.
fn icf_hint(amfs_dir: &Path, status: IcfStatus, lang: &str) -> Option<String> {
    let dir = amfs_dir.display();
    match (status, lang) {
        (IcfStatus::Ok, _) => None,
        (IcfStatus::Missing, "zh") => Some(format!(
            "⚠ 在 {dir} 中未找到 ICF1 / ICF2，游戏启动时可能会报 4105 错误。\
             请将游戏原本的 ICF1 放入该目录，或在 [vfs] 的 amfs 中指向包含 ICF1 的文件夹。"
        )),
        (IcfStatus::Missing, "ja") => Some(format!(
            "⚠ {dir} に ICF1 / ICF2 が見つかりません。ゲームの起動時にエラー 4105 が出ることがあります。\
             ゲーム本来の ICF1 をこのフォルダーに入れるか、[vfs] の amfs で ICF1 のあるフォルダーを指定してください。"
        )),
        (IcfStatus::Missing, _) => Some(format!(
            "⚠ No ICF1 / ICF2 found in {dir}; the game may fail to start with error 4105. \
             Put the game's ICF1 into this folder, or point amfs in [vfs] to the folder that has it."
        )),
        (IcfStatus::Invalid, "zh") => Some(format!(
            "⚠ {dir} 中的 ICF1 / ICF2 无法读取或已损坏，游戏启动时可能会报 4105 错误。\
             请检查该文件是否完整（需为加密的原生 ICF 文件）。"
        )),
        (IcfStatus::Invalid, "ja") => Some(format!(
            "⚠ {dir} の ICF1 / ICF2 を読み込めないか破損しています。ゲームの起動時にエラー 4105 が出ることがあります。\
             ファイルが壊れていないか（暗号化された本来の ICF か）確認してください。"
        )),
        (IcfStatus::Invalid, _) => Some(format!(
            "⚠ ICF1 / ICF2 in {dir} could not be read or is corrupted; the game may fail to start with error 4105. \
             Check that the file is intact and in the original encrypted ICF format."
        )),
    }
}

/// What the plugin goes by.
#[derive(Clone)]
struct Shared {
    ctx: Ctx,
    srs: Srs,
    /// The folders that the paths of a cabinet lead to, and the path of each.
    folders: Arc<Mutex<Vec<(&'static str, String)>>>,
    /// Whether it has said that there is no ICF: every process of the game connects.
    warned: Arc<AtomicBool>,
}

impl Shared {
    /// Has amdaemon say where the game keeps its own files, as on a cabinet (`Y:\<game ID>\`), and
    /// where the options are. Nothing without folders.
    fn tell_functions(&self) -> Result<()> {
        let folders = self.folders.lock().unwrap();
        let has = |path: &str| folders.iter().any(|(from, _)| *from == path);
        if !has("Y:") {
            return self.srs.set_functions(&[]);
        }
        let options = if has(OPTION) { format!("{OPTION}\\") } else { String::new() };
        let app = format!("Y:\\{}\\", self.srs.game_id()?);
        let dll = "amdaemon_api.dll";
        self.srs.set_functions(&[
            (dll, "System_getAppRootPath", Answer::Path(app)),
            (dll, "AppImage_getOptionMountRootPath", Answer::Path(options)),
        ])
    }

    /// Tells the game where its drives are. With folders that are not set, it is told nothing,
    /// and looks for the drives of a cabinet.
    fn tell(&self, settings: &Settings) -> Result<()> {
        let home = std::env::var("USERPROFILE").map_or_else(|_| folder("."), |home| folder(&home));
        let paths = settings.paths(&home).unwrap_or_else(|Error(why)| {
            self.ctx.log(format!("ERROR: {why}"));
            Vec::new()
        });
        let told: Vec<(&str, &str)> = paths.iter().map(|(from, to)| (*from, to.as_str())).collect();
        self.srs.set_paths(&told)?;
        // The drives of a cabinet, which the paths above lead to the folders.
        let drive = |name, drive: &str| {
            (r"HKLM\SYSTEM\SEGA\SystemProperty\mount", name, RegValue::Text(drive.into()))
        };
        let drives = [drive("AMFS", r"E:\"), drive("APPDATA", r"Y:\")];
        self.srs.set_registry(if paths.is_empty() { &[] } else { &drives })?;
        let mut folders: Vec<_> = paths.into_iter().filter(|(_, to)| to.ends_with('\\')).collect();
        folders.push(("AppUser\\temp", format!("{home}temp\\")));
        *self.folders.lock().unwrap() = folders;
        self.tell_functions()
    }

    /// Makes the folders that are missing, once a game is there to use them: the game fills in
    /// appdata, and an empty option is fine. Without an ICF in amfs, amdaemon does not go on,
    /// so that is made as well.
    fn make_folders(&self) {
        // Held to the end: several processes may connect at once.
        let folders = self.folders.lock().unwrap();
        for (from, to) in folders.iter() {
            if Path::new(to).is_dir() {
                continue;
            }
            match std::fs::create_dir_all(to) {
                Ok(()) => self.ctx.log(format!("made the folder {to} for {from}")),
                Err(e) => {
                    self.ctx.log(format!("ERROR: cannot make the folder {to} for {from}: {e}"))
                }
            }
        }
        if let Some((_, amfs)) = folders.iter().find(|(from, _)| *from == "E:") {
            self.make_icf(Path::new(amfs));
        }
    }

    /// Makes the ICF in `amfs` if there is none. One that is there stays, whatever it is.
    fn make_icf(&self, amfs: &Path) {
        let status = icf::check_dir(amfs);
        if status == IcfStatus::Missing && self.write_icf(&amfs.join("ICF1")) {
            return;
        }
        let lang = crate::config::language(&self.srs.language().unwrap_or_default());
        if let Some(hint) = icf_hint(amfs, status, lang) {
            if !self.warned.swap(true, Ordering::Relaxed) {
                self.ctx.log(hint);
            }
        }
    }

    /// Writes an ICF for the game that runs, if it is known which one that is.
    fn write_icf(&self, path: &Path) -> bool {
        let game = self.srs.game_id().unwrap_or_default();
        let platform = self.srs.platform_id().unwrap_or_default();
        let version = self.srs.game_version().unwrap_or_default();
        let Ok(parsed) = version.parse() else { return false };
        let Some(icf) = icf::make_icf(&game, &platform, parsed, Time::now()) else { return false };
        let part = path.with_extension("tmp");
        match std::fs::write(&part, icf).and_then(|()| std::fs::rename(&part, path)) {
            Ok(()) => {
                self.ctx.log(format!("made {} for {game} {version}", path.display()));
                true
            }
            Err(e) => {
                self.ctx.log(format!("ERROR: cannot make {}: {e}", path.display()));
                false
            }
        }
    }
}

pub struct Vfs(Shared);

impl Plugin for Vfs {
    const NAME: &'static str = "vfs";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.vfs"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let shared = Shared { ctx, srs, folders: Arc::default(), warned: Arc::default() };
        shared.tell(&settings)?;
        let at_start = shared.clone();
        srs.on_handshake(move || at_start.make_folders())?;
        let again = shared.clone();
        srs.interface.state("game_id")?.subscribe(false, move |_| _ = again.tell_functions())?;
        Ok(Self(shared))
    }

    /// Games learn where their drives are as they start; the next one learns these.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        self.0.tell(&settings)?;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winhook::path::{parse_line, redirect};

    /// Where the game finds `path`, as the hook makes of what the plugin says.
    fn find(settings: &Settings, path: &str) -> Option<String> {
        let mut rules = settings.paths(r"C:\Users\me\").unwrap();
        rules.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        rules.iter().find_map(|(from, to)| {
            let line = format!("{} {to}", from.replace(' ', "%20"));
            let (from, to) = parse_line(&line).unwrap();
            redirect(path, &from, &to)
        })
    }

    #[test]
    fn the_paths_of_a_cabinet_lead_to_the_folders() {
        let settings = Settings {
            amfs: r"D:\game\amfs".into(),
            option: r"D:\game\my option\".into(),
            appdata: r"D:\game\appdata".into(),
        };
        let find = |path: &str| find(&settings, path);
        assert_eq!(find(r"E:\ICF1").as_deref(), Some(r"D:\game\amfs\ICF1"));
        assert_eq!(find("e:/sub/file").as_deref(), Some(r"D:\game\amfs\sub\file"));
        assert_eq!(find("E:").as_deref(), Some(r"D:\game\amfs\"));
        assert_eq!(find(r"E:\tmpIcf.icf").as_deref(), Some(r"D:\game\appdata\tmpIcf.icf"));
        assert_eq!(find(r"Y:\SDHD\").as_deref(), Some(r"D:\game\appdata\SDHD\"));
        assert_eq!(find(r"C:\Mount\Option\A001\x").as_deref(), Some(r"D:\game\my option\A001\x"));
        assert_eq!(
            find(r"c:\documents and settings\appuser\temp").as_deref(),
            Some(r"C:\Users\me\temp")
        );
        assert_eq!(find(r"C:\Users\AppUser").as_deref(), Some(r"C:\Users\me\"));
        // Only whole parts of a path, and nothing else.
        assert_eq!(find(r"C:\Users\AppUser2\x"), None);
        assert_eq!(find(r"C:\Mount\Options"), None);
        assert_eq!(find(r"D:\E:\x"), None);

        // Without an option folder, its path leads nowhere else.
        let bare = Settings { option: String::new(), ..settings };
        assert_eq!(super::tests::find(&bare, r"C:\Mount\Option\A001"), None);
        let unset = Settings { amfs: " ".into(), ..bare };
        assert!(unset.paths("").is_err());
    }
}
