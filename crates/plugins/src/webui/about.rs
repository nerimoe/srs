//! Built-in `page.about`: the page of `webui` that says which srs this is, and with which plugins.

use srs_plugin::web::{Http, Page, WebUi};
use srs_plugin::{Ctx, Plugin, Result, State};

pub struct About {
    _page: State,
}

impl Plugin for About {
    const NAME: &'static str = "page.about";
    type Config = ();
    type Uses = (Http, WebUi);

    fn start(_: Ctx, (): (), (http, webui): (Http, WebUi)) -> Result<Self> {
        let page = Page::new("about")
            .order(1000)
            .text("en", "About")
            .text("zh", "关于")
            .text("ja", "情報");
        Ok(Self { _page: webui.page(&http, &page, include_str!("about.html"))? })
    }
}
