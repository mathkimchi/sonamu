// `project_host`'s hosts hold `SharedState<UITree>`s, whose `Sync` goes deep into wgpu types
#![recursion_limit = "256"]

pub mod command_hub;
pub mod creatable_applet;
pub mod icons;
pub mod man_page;
pub mod nodular_applet;
pub mod opener;
pub mod project_store;
pub mod session;
pub mod standard_keybinds;
pub mod ui;
pub mod wl_surface_applet;
