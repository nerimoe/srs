//! Built-in `page.dashboard`: the first page of `webui`, with the cabinet as the
//! plugin of the game has drawn it. The lights are those that the game sets, a press of a part is an
//! input like any other, and it says which plugins press what.
//!
//! It knows no cabinet: what there is to see comes from plugins, in the state `panels` of `webui`.

use srs_plugin::web::{Http, Page, WebUi};
use srs_plugin::{Ctx, Plugin, Result, State};

pub struct Dashboard {
    _page: State,
}

impl Plugin for Dashboard {
    const NAME: &'static str = "page.dashboard";
    const CATEGORY: srs_plugin::Category = srs_sega::category::SRS;
    type Config = ();
    type Uses = (Http, WebUi);

    fn start(_: Ctx, (): (), (http, webui): (Http, WebUi)) -> Result<Self> {
        let page = Page::new("dashboard")
            .order(0)
            .icon("M3 13h8V3H3v10zm0 8h8v-6H3v6zm10 0h8V11h-8v10zm0-18v6h8V3h-8z")
            .text("en", "Dashboard")
            .text("zh", "仪表板")
            .text("ja", "ダッシュボード");
        Ok(Self { _page: webui.page(&http, &page, include_str!("dashboard.html"))? })
    }
}
