//! xdg-toplevel-icon (#184): a toplevel's icon, sent to its applet (eg Chromium's page favicon)

use super::{AppletRunner, shm_rgba};
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    wayland::{
        compositor::with_states,
        xdg_toplevel_icon::{ToplevelIconCachedState, XdgToplevelIconHandler},
    },
};
use sonamu_common::sap::packets::{AppIcon, WlSurfaceEvent};
use sonamu_ui::ui_element::Image;

impl XdgToplevelIconHandler for AppletRunner {
    fn set_icon(&mut self, _toplevel: XdgToplevel, wl_surface: WlSurface) {
        self.smithay_state.pending_icons.push(wl_surface);
    }
}

impl AppletRunner {
    /// Sends a registered toplevel's icon if it was set since its last commit
    /// (an unregistered one's is sent as it registers, `register_toplevel`)
    pub(super) fn icon_committed(&mut self, surface: &WlSurface) {
        let state = &mut self.smithay_state;
        state.pending_icons.retain(Resource::is_alive);
        let Some(index) = state
            .pending_icons
            .iter()
            .position(|pending| pending == surface)
        else {
            return;
        };
        state.pending_icons.swap_remove(index);
        if let Some(surface_id) = state
            .surface_id_of(surface)
            .filter(|&id| state.wl_event_queues.contains_key(id))
        {
            state.send_wl_event(surface_id, WlSurfaceEvent::Icon(icon(surface)));
        }
    }
}

/// The toplevel's icon: its largest image, else its name
pub(super) fn icon(surface: &WlSurface) -> Option<AppIcon> {
    let (name, buffers) = with_states(surface, |states| {
        let mut cached = states.cached_state.get::<ToplevelIconCachedState>();
        let icon = cached.current();
        let buffers: Vec<_> = icon
            .buffers()
            .iter()
            .map(|(buffer, _)| buffer.clone())
            .collect();
        (icon.icon_name().map(str::to_string), buffers)
    });
    buffers
        .iter()
        .filter_map(shm_rgba)
        .max_by_key(|&(width, _, _)| width)
        .and_then(|(width, height, rgba)| Image::new(width.into(), height.into(), rgba))
        .map(AppIcon::Image)
        .or(name.map(AppIcon::Name))
}
