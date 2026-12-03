pub mod cover;
pub mod route;
pub mod screens;

use std::time::Duration;

use gpui_kit::{
    AnyElement, Entity, Subscription, TitlebarOptions, WindowOptions, application,
    assets::{self, IconName},
    base::{Button, h_flex, v_flex},
    component::{
        ActiveTheme, Theme, ThemeRegistry, WindowExt,
        separator::Separator,
        sidebar::{Sidebar, SidebarGroup, SidebarMenuItem},
    },
    div, init, open_window,
    prelude::*,
    px,
};

use crate::{
    APP_NAME,
    config::SettingsHandle,
    engine::EngineHandle,
    gui_app::screens::{bottom_bar::BottomBar, settings::SettingsMenuView, sidebar::RightBar},
    library::{Manager, ManagerHandle},
};
use crate::{
    engine::Engine,
    gui_app::{
        route::RouteView,
        screens::{
            albums::AlbumsView,
            artist_detail::{ArtistDetailEvent, ArtistDetailView},
        },
    },
};
use crate::{
    gui_app::{
        route::Route,
        screens::{
            album_detail::AlbumDetailView,
            albums::AlbumsEvent,
            artists::{ArtistsEvent, ArtistsView},
            tracks::TracksView,
        },
    },
    runtime::RT,
};

struct Coldsonic {
    routes: Vec<StackEntry>,
    bottom_bar: Entity<BottomBar>,
    left_bar_collapsed: bool,
    right_bar: Entity<RightBar>,
    settings: Entity<SettingsMenuView>,
    _runtime: tokio::runtime::Runtime,
}

impl Coldsonic {
    fn new(cx: &mut Context<Self>, rt: tokio::runtime::Runtime) -> Self {
        let bottom_bar = cx.new(BottomBar::new);
        let sidebar = cx.new(RightBar::new);
        let settings = cx.new(|cx| SettingsMenuView::new(cx));
        let mut this = Self {
            routes: Vec::new(),
            right_bar: sidebar,
            bottom_bar,
            settings,
            left_bar_collapsed: false,
            _runtime: rt,
        };

        this.open_root_route(cx, Route::Albums);

        // Libraries open asynchronously so the first frame is not blocked by
        // SQLite; screens re-fetch when `LibrariesChanged` arrives.
        let manager = ManagerHandle::get(cx);
        let libraries = SettingsHandle::get(cx).read(cx).libraries.clone();
        cx.spawn(async move |_this, cx| {
            let _ = cx;
            match manager.open_libraries(libraries).await {
                Ok(failures) => {
                    for failure in failures {
                        tracing::error!(
                            library = %failure.library,
                            error = %failure.error,
                            "library failed to open"
                        );
                    }
                }
                Err(err) => tracing::error!(error = %err, "failed to open libraries"),
            }
        })
        .detach();

        this
    }

    fn show_route(&mut self, _cx: &mut Context<Self>) -> AnyElement {
        match self.routes.last() {
            Some(route) => route.view.clone().into_any_element(),
            None => div()
                .w_full()
                .h_full()
                .content_center()
                .child("Nothing to see here...")
                .into_any_element(),
        }
    }

    fn show_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        Sidebar::new("left_bar")
            .text_size(px(18.))
            .collapsible(true)
            .collapsed(self.left_bar_collapsed)
            .child(
                SidebarGroup::new("Pages")
                    .child(
                        SidebarMenuItem::new("Albums")
                            .text_size(px(18.))
                            .icon(IconName::DiscAlbum)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_root_route(cx, Route::Albums);
                            })),
                    )
                    .child(
                        SidebarMenuItem::new("Artists")
                            .text_size(px(18.))
                            .icon(IconName::UserRound)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_root_route(cx, Route::Artists);
                            })),
                    )
                    .child(
                        SidebarMenuItem::new("Tracks")
                            .text_size(px(18.))
                            .icon(IconName::CirclePlay)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_root_route(cx, Route::Tracks);
                            })),
                    ),
            )
    }

    fn open_root_route(&mut self, cx: &mut Context<Self>, route: Route) {
        self.routes.clear();

        let (view, subscriptions) = self.make_route(cx, route);
        self.routes.push(StackEntry {
            view,
            subscriptions,
        });
        cx.notify();
    }

    fn make_route(
        &mut self,
        cx: &mut Context<Self>,
        route: Route,
    ) -> (Entity<RouteView>, Vec<Subscription>) {
        match route {
            Route::Albums => {
                let albums = cx.new(AlbumsView::new);
                let sub = cx.subscribe(&albums, Self::handle_albums_event);
                (cx.new(|_| RouteView::Albums(albums)), vec![sub])
            }
            Route::Artists => {
                let artists = cx.new(ArtistsView::new);
                let sub = cx.subscribe(&artists, Self::handle_artists_event);
                (cx.new(|_cx| RouteView::Artists(artists)), vec![sub])
            }
            Route::Tracks => {
                let tracks = cx.new(TracksView::new);
                (cx.new(|_cx| RouteView::Tracks(tracks)), Vec::new())
            }
            Route::ArtistDetail(id) => {
                let art_detail = cx.new(|cx| ArtistDetailView::new(cx, id));
                let sub = cx.subscribe(&art_detail, Self::handle_artist_detail_event);
                (cx.new(|_cx| RouteView::ArtistDetail(art_detail)), vec![sub])
            }
            Route::AlbumDetail(id) => {
                let alb_detail = cx.new(|cx| AlbumDetailView::new(cx, id));
                (cx.new(|_cx| RouteView::AlbumDetail(alb_detail)), Vec::new())
            }
        }
    }

    fn handle_albums_event(
        &mut self,
        _albums: Entity<AlbumsView>,
        event: &AlbumsEvent,
        cx: &mut Context<'_, Coldsonic>,
    ) {
        match event {
            AlbumsEvent::Open(id) => {
                self.push_route(cx, Route::AlbumDetail(id.clone()));
            }
        }
    }

    fn handle_artists_event(
        &mut self,
        _artists: Entity<ArtistsView>,
        event: &ArtistsEvent,
        cx: &mut Context<'_, Coldsonic>,
    ) {
        match event {
            ArtistsEvent::Open(id) => {
                self.push_route(cx, Route::ArtistDetail(id.clone()));
            }
        }
    }

    fn handle_artist_detail_event(
        &mut self,
        _albums: Entity<ArtistDetailView>,
        event: &ArtistDetailEvent,
        cx: &mut Context<'_, Coldsonic>,
    ) {
        match event {
            ArtistDetailEvent::Open(id) => {
                self.push_route(cx, Route::AlbumDetail(id.clone()));
            }
        }
    }

    fn pop_route(&mut self, cx: &mut Context<Self>) {
        if !self.routes.is_empty() {
            _ = self.routes.pop();
            cx.notify();
        }
    }

    fn push_route(&mut self, cx: &mut Context<Self>, route: Route) {
        let (view, subscriptions) = self.make_route(cx, route);
        self.routes.push(StackEntry {
            view,
            subscriptions,
        });
        cx.notify();
    }
}

impl Render for Coldsonic {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let top_bar = h_flex()
            .w_full()
            .m_2()
            .gap_4()
            .child(
                Button::new("left_bar_collapse")
                    .text_size(px(18.))
                    .child(if self.left_bar_collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeftClose
                    })
                    .on_click(cx.listener(|this, _event, _window, _cx| {
                        this.left_bar_collapsed = !this.left_bar_collapsed
                    })),
            )
            .child(
                Button::new("settings_menu")
                    .text_size(px(18.))
                    .child(IconName::Settings)
                    .on_click(cx.listener(|this, _event, window, cx| {
                        let settings = this.settings.clone();
                        window.open_dialog(cx, move |dialog, _window, _cx| {
                            dialog.w(px(800.)).h(px(800.)).child(settings.clone())
                        });
                    })),
            )
            .child(
                Button::new("back")
                    .text_size(px(18.))
                    .child(IconName::ChevronLeft)
                    .on_click(cx.listener(|this, _event, _window, cx| this.pop_route(cx))),
            );
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .bg(cx.theme().background)
                    .text_color(cx.theme().foreground)
                    .child(
                        h_flex()
                            .size_full()
                            .child(self.show_sidebar(cx))
                            .child(
                                v_flex()
                                    .size_full()
                                    .child(top_bar)
                                    .child(Separator::horizontal())
                                    .child(self.show_route(cx)),
                            )
                            .child(self.right_bar.clone()),
                    ),
            )
            .child(Separator::horizontal())
            .child(self.bottom_bar.clone())
    }
}

struct StackEntry {
    view: Entity<RouteView>,
    #[expect(unused)]
    subscriptions: Vec<Subscription>,
}

pub fn run() {
    let runtime = tokio::runtime::Runtime::new().expect("create tokio runtime");

    application().with_assets(assets::AllAssets).run(|cx| {
        init(cx);

        cx.set_global(RT(runtime.handle().clone()));
        let engine = cx.new(Engine::real);
        cx.set_global(EngineHandle(engine));

        match Manager::init(cx, runtime.handle().clone()) {
            Ok(()) => (),
            Err(e) => {
                tracing::error!(error = %e, "error starting library manager");
                panic!("could not start");
            }
        }
        match SettingsHandle::init(cx) {
            Ok(()) => (),
            Err(e) => {
                tracing::error!(error = %e, "error loading settings");
                panic!("could not start");
            }
        }

        {
            let _ = ThemeRegistry::global_mut(cx)
                .load_themes_from_str(include_str!("../../all-themes.json"))
                .inspect_err(|e| tracing::error!(error = %e, "Could not load custom themes"));
        }

        for theme in ThemeRegistry::global(cx).sorted_themes() {
            tracing::info!(theme = %theme.name, "found theme");
        }

        let default_theme = ThemeRegistry::global(cx).default_dark_theme().clone();
        let theme = ThemeRegistry::global(cx)
            .sorted_themes()
            .into_iter()
            .find(|t| t.name == "Catppuccin Mocha")
            .cloned()
            .unwrap_or(default_theme);

        Theme::update(cx, |current| current.apply_config(&theme));
        open_window(
            WindowOptions {
                app_id: Some(APP_NAME.to_string()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Coldsonic".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            cx,
            |_, cx| cx.new(|cx| Coldsonic::new(cx, runtime)),
        )
        .expect("failed to open_window");
    })
}

pub fn format_duration(d: Duration) -> String {
    let h = if d.as_secs() / 60 / 60 > 0 {
        Some(d.as_secs() / 60 / 60)
    } else {
        None
    };

    let m = if h.is_some() {
        Some(d.as_secs() / 60 % 60)
    } else if d.as_secs() / 60 > 0 {
        Some(d.as_secs() / 60)
    } else {
        None
    };

    let s = if m.is_some() {
        d.as_secs() % 60
    } else {
        d.as_secs()
    };

    match (h, m) {
        (Some(h), Some(m)) => format!("{h:02}:{m:02}:{s:02} long"),
        (None, Some(m)) => format!("{m:02}:{s:02} long"),
        (None, None) => format!("{s:02} seconds long"),
        _ => "-1 seconds long".to_string(),
    }
}
