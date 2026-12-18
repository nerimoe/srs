//! Built-in `vfs` plugin: the folders that the game takes for the drives of a cabinet. It says where
//! the paths of a cabinet lead here, and the registry values that name its drives, through `srs`
//! (`Srs::set_paths`, `Srs::set_registry`), as any plugin could.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use srs_plugin::srs::{RegValue, Srs};
use srs_plugin::{config, Ctx, Error, Plugin, Result, Update};

config! {
    #[name(en = "Game data folders", zh = "游戏数据文件夹", ja = "ゲームデータのフォルダー")]
    #[doc(
        en = "The folders that the game takes for the drives of a cabinet, next to the game. With enable = false, the game looks for the drives of a cabinet, and usually does not find its data.
              Takes effect when the game starts again.",
        zh = "游戏当作机台各个盘使用的文件夹，相对于游戏所在的位置。enable = false 时游戏会去找机台上的盘，通常就找不到数据了。
              重新启动游戏后生效。",
        ja = "ゲームが筐体のドライブとして使うフォルダー。ゲームのある場所からの相対パスです。enable = false にするとゲームは筐体のドライブを探し、たいていデータが見つからなくなります。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "amfs", zh = "amfs", ja = "amfs")]
        #[doc(
            en = "System files of the cabinet, such as ICF1.",
            zh = "机台的系统文件，例如 ICF1。",
            ja = "ICF1 などの筐体のシステムファイル。",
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
            en = "Where the game keeps what it saves.",
            zh = "游戏保存数据的地方。",
            ja = "ゲームが保存するデータの置き場所。",
        )]
        appdata: String = "appdata",
    }
}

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
            paths.push((r"C:\Mount\Option", folder(&self.option)));
        }
        Ok(paths)
    }
}

/// What the plugin goes by.
#[derive(Clone)]
struct Shared {
    ctx: Ctx,
    srs: Srs,
    /// The folders that the paths of a cabinet lead to, and the path of each.
    folders: Arc<Mutex<Vec<(&'static str, String)>>>,
}

impl Shared {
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
        Ok(())
    }

    /// Makes the folders that are missing, once a game is there to use them: the game fills in
    /// appdata, and an empty option is fine. Without an ICF in amfs, amdaemon says so itself
    /// (error 4105).
    fn make_folders(&self) {
        for (from, to) in self.folders.lock().unwrap().iter() {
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
    }
}

pub struct Vfs(Shared);

impl Plugin for Vfs {
    const NAME: &'static str = "vfs";
    const FORMERLY: &'static [&'static str] = &["srs.vfs"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let shared = Shared { ctx, srs, folders: Arc::default() };
        shared.tell(&settings)?;
        let at_start = shared.clone();
        srs.on_handshake(move || at_start.make_folders())?;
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
