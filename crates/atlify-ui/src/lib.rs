#![recursion_limit = "256"]

extern crate gpui_kit as gpui;

pub mod app;
pub mod backend;
pub mod rich_text;
pub mod theme;

pub use app::AtlifyApp;
pub use backend::{UiBackend, UiLaunchConfig};
pub use theme::{BoardPalette, apply_board_theme, load_system_fonts};
