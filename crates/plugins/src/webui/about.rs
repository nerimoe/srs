//! Built-in `page.about`: the page of `webui` that says which srs this is, and with which plugins.

use srs_plugin::web::{Http, Page, WebUi};
use srs_plugin::{Ctx, Plugin, Result, State};

pub struct About {
    _page: State,
}

impl Plugin for About {
    const NAME: &'static str = "page.about";
    const CATEGORY: srs_plugin::Category = srs_sega::category::SRS;
    type Config = ();
    type Uses = (Http, WebUi);

    fn start(_: Ctx, (): (), (http, webui): (Http, WebUi)) -> Result<Self> {
        let page = Page::new("about")
            .order(1000)
            .icon("M11 7h2v2h-2V7zm0 4h2v6h-2v-6zm1-9a10 10 0 100 20 10 10 0 000-20zm0 18a8 8 0 110-16 8 8 0 010 16z")
            .text("en", "About")
            .text("zh", "关于")
            .text("ja", "情報");
        Ok(Self { _page: webui.page(&http, &page, include_str!("about.html"))? })
    }
}
