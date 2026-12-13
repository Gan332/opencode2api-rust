extern crate gpui_kit as gpui;

use gpui_kit::component::button::*;
use gpui_kit::component::label::Label;
use gpui_kit::component::*;
use gpui_kit::*;

struct DesktopApp;

impl Render for DesktopApp {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .child(Label::new("OpenCode2API"))
            .child(
                Button::new("start")
                    .primary()
                    .label("Start Gateway")
                    .on_click(|_, _, _| println!("start gateway")),
            )
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);

            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| DesktopApp))
                .detach_and_log_err(cx);
        });
}
