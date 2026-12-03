//! MPRIS integration (Linux / freedesktop media controls).
//!
//! Two channels connect this module to the engine entity:
//!
//! * [`MprisMsg`] — engine → service: metadata, playback state, position,
//!   volume. The service owns the single [`MediaControls`] handle and pushes
//!   each message to it.
//! * [`MprisEvent`] — service → engine: what the desktop shell asked for
//!   (play/pause/next/seek/…). The entity turns these into [`EngineMsg`]s.
//!
//! souvlaki's event callback runs on its own thread, so it must not touch the
//! engine directly; it forwards into the tokio channel and the entity applies
//! it on the UI thread.

use std::time::Duration;

use gpui_kit::AsyncApp;
use souvlaki::{
    MediaControlEvent as MCE, MediaControls, MediaMetadata, MediaPlayback, MediaPosition,
    PlatformConfig, SeekDirection,
};
use tokio::sync::mpsc;
use tracing::warn;

use crate::{APP_NAME, runtime};

/// `MediaControlEvent::Seek` carries no amount; pick the usual 10-second step.
const DEFAULT_SEEK_STEP: Duration = Duration::from_secs(10);

pub async fn start(
    cx: &AsyncApp,
    mut messages: mpsc::Receiver<MprisMsg>,
    events: mpsc::Sender<MprisEvent>,
) -> anyhow::Result<()> {
    let rt = runtime::RT::get_async(cx);

    #[cfg(not(target_os = "windows"))]
    let hwnd = None;

    // windows will not be supported for now
    // #[cfg(target_os = "windows")]
    // let hwnd = {
    //     use raw_window_handle::windows::WindowsHandle;
    //
    //     let handle: WindowsHandle = unimplemented!();
    //     Some(handle.hwnd)
    // };

    let config = PlatformConfig {
        dbus_name: APP_NAME,
        display_name: "Coldsonic",
        hwnd,
    };

    let mut controls = MediaControls::new(config)?;

    controls.attach(move |event| {
        let tx = events.clone();
        let rt = rt.clone();

        // The callback runs on souvlaki's service thread. Spawning keeps it
        // non-blocking and avoids `Handle::block_on` entirely.
        rt.spawn(async move {
            let event = match event {
                MCE::Play => MprisEvent::Play,
                MCE::Pause => MprisEvent::Pause,
                MCE::Toggle => MprisEvent::Toggle,
                MCE::Next => MprisEvent::Next,
                MCE::Previous => MprisEvent::Previous,
                MCE::Stop => MprisEvent::Stop,
                MCE::Seek(direction) => MprisEvent::SeekBy {
                    forward: direction == SeekDirection::Forward,
                    amount: DEFAULT_SEEK_STEP,
                },
                MCE::SeekBy(direction, amount) => MprisEvent::SeekBy {
                    forward: direction == SeekDirection::Forward,
                    amount,
                },
                MCE::SetPosition(position) => MprisEvent::Seek(position.0),
                MCE::SetVolume(volume) => MprisEvent::SetVolume(volume as f32),
                MCE::SetShuffle(shuffle) => MprisEvent::SetShuffle(shuffle),
                other => {
                    warn!(event = ?other, "MediaControlEvent not supported");
                    return;
                }
            };

            if tx.send(event).await.is_err() {
                tracing::debug!("engine dropped before MPRIS event could be delivered");
            }
        });
    })?;

    // Mirrors what the service thread already knows, so `SetPosition` can keep
    // the playing/paused distinction instead of always reporting Playing.
    let mut playback = MediaPlayback::Stopped;
    let mut volume: Option<f32> = None;

    while let Some(msg) = messages.recv().await {
        match msg {
            MprisMsg::Metadata {
                title,
                artist,
                album,
                duration,
            } => {
                if let Err(err) = controls.set_metadata(MediaMetadata {
                    title: Some(&title),
                    artist: artist.as_deref(),
                    album: album.as_deref(),
                    // Cover art needs a file path, which the library does not
                    // expose yet (it hands the UI encoded bytes).
                    cover_url: None,
                    duration,
                }) {
                    warn!(%err, "failed to update MPRIS metadata");
                }
            }
            MprisMsg::Playback { state, position } => {
                playback = match state {
                    MprisPlayback::Playing => MediaPlayback::Playing {
                        progress: Some(MediaPosition(position)),
                    },
                    MprisPlayback::Paused => MediaPlayback::Paused {
                        progress: Some(MediaPosition(position)),
                    },
                    MprisPlayback::Stopped => MediaPlayback::Stopped,
                };
                if let Err(err) = controls.set_playback(playback.clone()) {
                    warn!(%err, "failed to update MPRIS playback");
                }
            }
            MprisMsg::Position(position) => {
                let next = match &playback {
                    MediaPlayback::Stopped => continue,
                    MediaPlayback::Paused { .. } => MediaPlayback::Paused {
                        progress: Some(MediaPosition(position)),
                    },
                    MediaPlayback::Playing { .. } => MediaPlayback::Playing {
                        progress: Some(MediaPosition(position)),
                    },
                };
                playback = next.clone();
                if let Err(err) = controls.set_playback(next) {
                    warn!(%err, "failed to update MPRIS position");
                }
            }
            MprisMsg::Volume(next) => {
                // The engine emits a snapshot every tick; only touch D-Bus
                // when the value actually changed.
                if volume == Some(next) {
                    continue;
                }
                volume = Some(next);
                if let Err(err) = controls.set_volume(next as f64) {
                    warn!(%err, "failed to update MPRIS volume");
                }
            }
        }
    }

    Ok(())
}

/// Engine → MPRIS service.
#[derive(Debug, Clone)]
pub enum MprisMsg {
    Metadata {
        title: String,
        artist: Option<String>,
        album: Option<String>,
        duration: Option<Duration>,
    },
    Playback {
        state: MprisPlayback,
        position: Duration,
    },
    Position(Duration),
    Volume(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MprisPlayback {
    Playing,
    Paused,
    Stopped,
}

/// MPRIS service → engine.
#[derive(Debug, Clone)]
pub enum MprisEvent {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Stop,
    Seek(Duration),
    SeekBy { forward: bool, amount: Duration },
    SetVolume(f32),
    SetShuffle(bool),
}
