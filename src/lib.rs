//! niriscreen core, shared by the CLI/tray binary and the GTK settings window.
//! Nothing here links GTK: only `niriscreen-settings` does.

pub mod annotate;
pub mod capture;
pub mod config;
pub mod desktop;
pub mod encode;
pub mod geometry;
pub mod i18n;
pub mod icon;
pub mod niri;
pub mod overlay;
pub mod paths;
pub mod pipeline;
pub mod standby;
pub mod text;
pub mod theme;
pub mod tray;
