pub mod config;
pub mod engine;
pub mod gui_app;
pub mod library;
pub mod prelude;
pub mod runtime;

pub const APP_NAME: &str = if cfg!(debug_assertions) {
    concat!(env!("CARGO_PKG_NAME"), "-dev")
} else {
    env!("CARGO_PKG_NAME")
};
