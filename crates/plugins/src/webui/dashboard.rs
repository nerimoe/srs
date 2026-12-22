//! Built-in `page.dashboard` (service `dashboard`): the first page of `webui`, with the cabinet as the
//! plugin of the game has drawn it. The lights are those that the game sets, a press of a part is an
//! input like any other, and it says which plugins press what.
//!
//! It knows no cabinet: what there is to see comes from plugins.
//!
//! - `State`: `panels` (`MergeMode::Keyed`), one drawing per line, `<id> <JSON>`. See "Drawings" in
//!   `docs/plugins.md`

use srs_plugin::web::{Http, Page, WebUi};
use srs_plugin::{Ctx, MergeMode, Plugin, Result, State};

pub struct Dashboard {
    _states: [State; 2],
}

impl Plugin for Dashboard {
    const NAME: &'static str = "page.dashboard";
    const PROVIDES: &'static [&'static str] = &["dashboard"];
    type Config = ();
    type Uses = (Http, WebUi);

    fn start(ctx: Ctx, (): (), (http, webui): (Http, WebUi)) -> Result<Self> {
        let panels = ctx.provide("dashboard")?.state("panels", MergeMode::Keyed)?;
        let page = Page::new("dashboard")
            .order(0)
            .text("en", "Dashboard")
            .text("zh", "仪表板")
            .text("ja", "ダッシュボード");
        let page = webui.page(&http, &page, include_str!("dashboard.html"))?;
        Ok(Self { _states: [panels, page] })
    }
}
