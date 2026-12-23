//! Built-in `display` plugin: how the game shows, in a window or on the whole screen, and how big
//! (`Srs::set_display`). It knows no game: the hook goes by it where the game leaves that to
//! Windows, and the plugin of a game that takes it as arguments passes it on.

use srs_plugin::srs::Display;
use srs_plugin::{config, Ctx, Plugin, Result, Srs};

config! {
    #[name(en = "Display", zh = "画面", ja = "画面表示")]
    #[doc(
        en = "How the game shows: in a window or on the whole screen, and how big. Cabinets show it in a window without a border.
              When turned off, the game shows as it does by itself.
              Takes effect when the game starts again.",
        zh = "游戏画面的显示方式：窗口或全屏，以及大小。机台上是无边框窗口。
              关闭时游戏按自身的方式显示。
              重新启动游戏后生效。",
        ja = "ゲーム画面の表示方法：ウィンドウかフルスクリーンか、および大きさ。筐体では枠なしウィンドウです。
              オフにすると、ゲーム本来の方法で表示します。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Windowed", zh = "窗口化", ja = "ウィンドウモード")]
        #[doc(
            en = "Shows the game in a window. Off: on the whole screen.",
            zh = "以窗口显示游戏。关闭时为全屏。",
            ja = "ゲームをウィンドウで表示します。オフならフルスクリーンです。",
        )]
        windowed: bool = true,
        #[name(en = "Window border", zh = "窗口边框", ja = "ウィンドウ枠")]
        #[doc(
            en = "Gives the window a title bar and a border.",
            zh = "窗口带标题栏和边框。",
            ja = "ウィンドウにタイトルバーと枠を付けます。",
        )]
        framed: bool = false,
        #[name(en = "Width", zh = "宽度", ja = "幅")]
        #[doc(
            en = "The width of the picture in pixels. 0: as the game has it. Not every game can be sized.",
            zh = "画面宽度，单位为像素。0 表示使用游戏自身的大小。部分游戏不支持调整。",
            ja = "画面の幅（ピクセル）。0 ならゲーム本来の大きさ。変更できないゲームもあります。",
        )]
        width: u32 = 0,
        #[name(en = "Height", zh = "高度", ja = "高さ")]
        #[doc(
            en = "The height of the picture in pixels. 0: as the game has it.",
            zh = "画面高度，单位为像素。0 表示使用游戏自身的大小。",
            ja = "画面の高さ（ピクセル）。0 ならゲーム本来の大きさ。",
        )]
        height: u32 = 0,
        #[name(en = "Monitor", zh = "显示器", ja = "モニター")]
        #[doc(
            en = "The monitor that the game shows on. 0 is the primary one.",
            zh = "游戏使用的显示器，0 为主显示器。",
            ja = "ゲームを表示するモニター。0 はメインモニターです。",
        )]
        monitor: u32 = 0,
        #[name(en = "DPI aware", zh = "DPI 感知", ja = "DPI スケーリング無効化")]
        #[doc(
            en = "Shows the game pixel for pixel, so that the scaling of the Windows desktop neither stretches nor blurs it.",
            zh = "按 1:1 物理像素显示，避免 Windows 桌面缩放把画面拉大或变糊。",
            ja = "Windows のデスクトップ倍率で引き伸ばされたりぼやけたりしないよう、等倍で表示します。",
        )]
        #[advanced]
        dpi_aware: bool = true,
    }
}

pub struct DisplayPlugin;

impl Plugin for DisplayPlugin {
    const NAME: &'static str = "display";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.gfx"];
    type Config = Settings;
    type Uses = Srs;

    fn start(_ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let size = (settings.width > 0 && settings.height > 0)
            .then_some((settings.width, settings.height));
        srs.set_display(&Display {
            windowed: settings.windowed,
            framed: settings.framed,
            size,
            monitor: settings.monitor,
            dpi_aware: settings.dpi_aware,
        })?;
        Ok(Self)
    }
}
