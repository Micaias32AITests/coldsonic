use gpui_kit::{
    App, IntoElement, Render,
    assets::IconName,
    component::{
        ActiveTheme, Theme, ThemeRegistry,
        setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings},
    },
};

use crate::config::SettingsHandle;

pub struct SettingsMenuView;

impl SettingsMenuView {
    pub fn new(_cx: &App) -> Self {
        Self
    }
}
impl Render for SettingsMenuView {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::prelude::Context<Self>,
    ) -> impl IntoElement {
        let _settings = SettingsHandle::get(cx).read(cx);

        Settings::new("settings_menu")
            .page(
                SettingPage::new("Libraries")
                    .icon(IconName::BookHeadphones)
                    .group(SettingGroup::new().item(SettingItem::new(
                        "Libraries",
                        SettingField::switch(|_cx| true, |_b, _cx| {}),
                    ))),
            )
            .page(
                SettingPage::new("UI")
                    .icon(IconName::Wrench)
                    .group(SettingGroup::new().item({
                        let options = ThemeRegistry::global(cx)
                            .sorted_themes()
                            .into_iter()
                            .map(|rc| (rc.name.clone(), rc.name.clone()))
                            .collect();

                        SettingItem::new(
                            "Theme",
                            SettingField::scrollable_dropdown(
                                options,
                                |cx| cx.theme().theme_name().clone(),
                                |name, cx| {
                                    let Some(new_theme) =
                                        ThemeRegistry::global(cx).themes().get(&name).cloned()
                                    else {
                                        return;
                                    };

                                    Theme::update(cx, |theme| {
                                        theme.apply_config(&new_theme);
                                    })
                                },
                            ),
                        )
                    })),
            )
    }
}
