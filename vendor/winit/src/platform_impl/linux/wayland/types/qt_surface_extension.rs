//! Qt's `qt_surface_extension`, which Sailfish OS's compositor uses to ask a `wl_shell` window to
//! close. Without it, closing the app's window hides it and leaves the app running.

use sctk::reexports::client::globals::GlobalList;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Dispatch, Proxy, QueueHandle};

use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::WindowId;

#[allow(dead_code, non_camel_case_types, non_upper_case_globals, clippy::all)]
pub mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("wayland-protocols/qt-surface-extension.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("wayland-protocols/qt-surface-extension.xml");
}

use protocol::qt_extended_surface::{self, QtExtendedSurface};
use protocol::qt_surface_extension::QtSurfaceExtension;

/// The bound `qt_surface_extension` global.
#[derive(Debug)]
pub struct QtSurfaceExtensionState {
    extension: QtSurfaceExtension,
}

impl QtSurfaceExtensionState {
    pub fn bind(globals: &GlobalList, queue_handle: &QueueHandle<WinitState>) -> Option<Self> {
        globals
            .bind::<QtSurfaceExtension, _, _>(queue_handle, 1..=1, ())
            .ok()
            .map(|extension| Self { extension })
    }

    /// Listen for the compositor's requests about the window with this surface.
    pub fn extend(
        &self,
        surface: &WlSurface,
        window_id: WindowId,
        queue_handle: &QueueHandle<WinitState>,
    ) -> QtExtendedSurface {
        self.extension.get_extended_surface(surface, queue_handle, window_id)
    }
}

impl Dispatch<QtSurfaceExtension, ()> for WinitState {
    fn event(
        _: &mut Self,
        _: &QtSurfaceExtension,
        _: <QtSurfaceExtension as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<QtExtendedSurface, WindowId> for WinitState {
    fn event(
        state: &mut Self,
        _: &QtExtendedSurface,
        event: qt_extended_surface::Event,
        window_id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let qt_extended_surface::Event::Close = event {
            WinitState::queue_close(&mut state.window_compositor_updates, *window_id);
        }
    }
}
