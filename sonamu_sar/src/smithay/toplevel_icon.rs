//! xdg-toplevel-icon (#184): a toplevel's icon, sent to its applet (eg Chromium's page favicon)

use super::{AppletRunner, shm_rgba};
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    wayland::{
        compositor::with_states,
        xdg_toplevel_icon::{ToplevelIconCachedState, XdgToplevelIconHandler},
    },
};
use sonamu_common::sap::packets::{AppIcon, WlSurfaceEvent};
use sonamu_ui::ui_element::Image;

impl XdgToplevelIconHandler for AppletRunner {
    /// Sent now, not on the next commit as the protocol says: Chromium often doesn't commit after setting a
    /// page's favicon, which then never showed (#189). An unregistered toplevel's is sent as it registers
    /// (`register_toplevel`).
    fn set_icon(&mut self, _toplevel: XdgToplevel, wl_surface: WlSurface) {
        let state = &self.smithay_state;
        if let Some(surface_id) = state
            .surface_id_of(&wl_surface)
            .filter(|&id| state.wl_event_queues.contains_key(id))
        {
            let icon = with_states(&wl_surface, |states| {
                icon_of(
                    states
                        .cached_state
                        .get::<ToplevelIconCachedState>()
                        .pending(),
                )
            });
            state.send_wl_event(surface_id, WlSurfaceEvent::Icon(icon));
        }
    }
}

/// The toplevel's committed icon
pub(super) fn icon(surface: &WlSurface) -> Option<AppIcon> {
    with_states(surface, |states| {
        icon_of(
            states
                .cached_state
                .get::<ToplevelIconCachedState>()
                .current(),
        )
    })
}

/// Its largest image, else its name
fn icon_of(icon: &ToplevelIconCachedState) -> Option<AppIcon> {
    (icon.buffers().iter())
        .filter_map(|(buffer, _)| shm_rgba(buffer))
        .max_by_key(|&(width, _, _)| width)
        .and_then(|(width, height, rgba)| Image::new(width.into(), height.into(), rgba))
        .map(AppIcon::Image)
        .or(icon.icon_name().map(|name| AppIcon::Name(name.to_string())))
}
