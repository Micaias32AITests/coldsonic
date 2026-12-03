use gpui_kit::{
    AnyElement, Hsla, ObjectFit, Pixels, SharedString, Subscription, div, img, prelude::*,
};

use crate::{
    gui_app::cover::{Cover, CoverCache, SMALL_COVER_PX, decode},
    library::{CoverId, ManagerEvent, ManagerHandle},
    runtime::RT,
};

pub mod album_detail;
pub mod albums;
pub mod artist_detail;
pub mod artists;
pub mod bottom_bar;
pub mod settings;
pub mod sidebar;
pub mod tracks;

#[derive(Default)]
pub enum LoadState<T> {
    #[default]
    Loading,
    Loaded(T),
    Failed(SharedString),
}

impl<T> LoadState<T> {
    pub fn loaded(&self) -> Option<&T> {
        match self {
            Self::Loaded(t) => Some(t),
            _ => None,
        }
    }

    /// text to show if the there is no state loaded yet, or if an error occurred. if `None`, that
    /// means it loaded.
    pub fn state_message(&self) -> Option<SharedString> {
        match self {
            Self::Loading => Some("Loading...".into()),
            Self::Failed(s) => Some(format!("Error: {s}").into()),
            Self::Loaded(_) => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }
}

impl<T, E: std::fmt::Display> From<Result<T, E>> for LoadState<T> {
    fn from(value: Result<T, E>) -> Self {
        match value {
            Ok(t) => Self::Loaded(t),
            Err(e) => Self::Failed(e.to_string().into()),
        }
    }
}

impl<T> LoadState<Vec<T>> {
    pub fn items(&self) -> &[T] {
        match self {
            Self::Loaded(v) => v.as_slice(),
            _ => &[],
        }
    }
}

// insane function signature btw
pub fn spawn_load_on_library<T, V>(
    cx: &mut Context<T>,
    fetch: impl Future<Output = Result<V, crate::library::LibraryError>> + Send + 'static,
    apply: impl FnOnce(&mut T, LoadState<V>) + 'static,
) where
    T: 'static,
    V: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rt = RT::get(cx);

    rt.spawn(async move {
        let _ = tx.send(fetch.await);
    });

    cx.spawn(async move |this, cx| {
        let Ok(res) = rx.await else {
            return;
        };

        this.update(cx, |this, cx| {
            apply(this, LoadState::from(res));
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// Re-fetch a screen's data whenever the manager's committed rows change.
///
/// Held in a `Subscription` field on the screen: dropping it unsubscribes.
/// Reloading unconditionally is fine because manager queries are FIFO — a
/// later reload cannot be overtaken by an earlier in-flight one.
pub fn subscribe_library<T>(
    cx: &mut Context<T>,
    reload: impl Fn(&mut T, &mut Context<T>) + 'static,
) -> Subscription
where
    T: 'static,
{
    let events = ManagerHandle::events(cx);
    cx.subscribe(&events, move |this, _, event: &ManagerEvent, cx| {
        if matches!(
            event,
            ManagerEvent::LibrariesChanged { .. } | ManagerEvent::LibraryUpdated { .. }
        ) {
            reload(this, cx);
            cx.notify();
        }
    })
}

pub fn cover_cell(cover: Option<&Cover>, size: Pixels, placeholder_color: Hsla) -> AnyElement {
    let fallback = move || {
        div()
            .size(size)
            .rounded_md()
            .bg(placeholder_color)
            .into_any_element()
    };

    match cover {
        Some(Cover::Loaded(src)) => img(src.clone())
            .size(size)
            .rounded_md()
            .object_fit(ObjectFit::Cover)
            .with_fallback(fallback)
            .into_any_element(),
        _ => fallback(),
    }
}

pub fn placeholder(message: impl Into<SharedString>) -> AnyElement {
    div()
        .size_full()
        .content_center()
        .child(message.into())
        .into_any_element()
}

pub trait HasCovers {
    fn covers(&mut self) -> &mut CoverCache;
}

pub fn ensure_cover<T: HasCovers + 'static>(
    covers: &mut CoverCache,
    cx: &mut Context<T>,
    id: &CoverId,
) {
    if !covers.start_fetch(id) {
        return;
    }
    let fetch_id = id.clone();

    let cover_id = id.clone();
    cx.spawn(async move |this, cx| {
        let result = ManagerHandle::get_async(cx)
            .cover(fetch_id, SMALL_COVER_PX)
            .await;

        let cover = match result {
            Ok(bytes) => decode(&bytes),
            Err(err) => {
                tracing::debug!(%err, "cover fetch failed");
                Cover::Failed
            }
        };

        this.update(cx, |this, cx| {
            if this.covers().end_fetch(cover_id, cover) {
                cx.notify()
            }
        })
        .ok();
    })
    .detach();
}
