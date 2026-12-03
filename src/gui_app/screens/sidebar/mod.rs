use gpui_kit::prelude::*;

pub mod now_playing;
pub mod queue;

pub struct RightBar {}

impl RightBar {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {}
    }
}

impl Render for RightBar {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        _cx: &mut Context<Self>,
    ) -> impl IntoElement {
        "Sidebar"
    }
}
