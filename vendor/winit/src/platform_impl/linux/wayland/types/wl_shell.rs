//! Fallback to the old `wl_shell` protocol, for compositors without `xdg_shell`.
//!
//! Sailfish OS's compositor (Lipstick, built on Qt 5.6) only offers `wl_shell` for app windows.
//! [`ShellWindow`] wraps either kind of window with the calls winit makes on it, and
//! [`ShellConfigure`] stands in for SCTK's `WindowConfigure`, which can't be built outside SCTK.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use sctk::reexports::client::globals::GlobalList;
use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_shell::WlShell;
use sctk::reexports::client::protocol::wl_shell_surface::{self, WlShellSurface};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Dispatch, Proxy, QueueHandle};
use sctk::reexports::csd_frame::WindowState as XdgWindowState;
use sctk::reexports::protocols::xdg::shell::client::xdg_toplevel::ResizeEdge as XdgResizeEdge;
use sctk::shell::xdg::window::{DecorationMode, Window as SctkWindow, WindowConfigure};
use sctk::shell::xdg::XdgSurface;
use sctk::shell::WaylandSurface;

use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::types::qt_surface_extension::{
    protocol::qt_extended_surface::QtExtendedSurface, QtSurfaceExtensionState,
};
use crate::platform_impl::wayland::{make_wid, WindowId};

/// A window configure, from either shell.
#[derive(Debug, Clone)]
pub struct ShellConfigure {
    pub new_size: (Option<NonZeroU32>, Option<NonZeroU32>),
    pub suggested_bounds: Option<(u32, u32)>,
    pub decoration_mode: DecorationMode,
    pub state: XdgWindowState,
}

impl ShellConfigure {
    pub fn is_maximized(&self) -> bool {
        self.state.contains(XdgWindowState::MAXIMIZED)
    }

    pub fn is_fullscreen(&self) -> bool {
        self.state.contains(XdgWindowState::FULLSCREEN)
    }

    pub fn is_tiled(&self) -> bool {
        self.state.contains(XdgWindowState::TILED)
    }
}

impl From<WindowConfigure> for ShellConfigure {
    fn from(configure: WindowConfigure) -> Self {
        Self {
            new_size: configure.new_size,
            suggested_bounds: configure.suggested_bounds,
            decoration_mode: configure.decoration_mode,
            state: configure.state,
        }
    }
}

/// The bound `wl_shell` global, with Qt's surface extension when the compositor has it.
#[derive(Debug)]
pub struct WlShellState {
    shell: WlShell,
    qt_extension: Option<QtSurfaceExtensionState>,
}

impl WlShellState {
    pub fn bind(globals: &GlobalList, queue_handle: &QueueHandle<WinitState>) -> Option<Self> {
        let shell = globals.bind::<WlShell, _, _>(queue_handle, 1..=1, ()).ok()?;
        Some(Self { shell, qt_extension: QtSurfaceExtensionState::bind(globals, queue_handle) })
    }

    pub fn create_window(
        &self,
        surface: WlSurface,
        queue_handle: &QueueHandle<WinitState>,
    ) -> WlShellWindow {
        let shell_surface =
            self.shell.get_shell_surface(&surface, queue_handle, make_wid(&surface));
        shell_surface.set_toplevel();
        let extended_surface = self
            .qt_extension
            .as_ref()
            .map(|extension| extension.extend(&surface, make_wid(&surface), queue_handle));
        WlShellWindow(Arc::new(WlShellWindowInner {
            surface,
            shell_surface,
            _extended_surface: extended_surface,
            fullscreen: AtomicBool::new(false),
            maximized: AtomicBool::new(false),
        }))
    }
}

#[derive(Debug)]
struct WlShellWindowInner {
    surface: WlSurface,
    shell_surface: WlShellSurface,
    /// How the compositor asks the window to close, if it can
    _extended_surface: Option<QtExtendedSurface>,
    fullscreen: AtomicBool,
    maximized: AtomicBool,
}

/// A `wl_shell` toplevel window.
#[derive(Debug, Clone)]
pub struct WlShellWindow(Arc<WlShellWindowInner>);

impl WlShellWindow {
    /// The window state that a configure from the compositor should report.
    pub fn state(&self) -> XdgWindowState {
        let mut state = XdgWindowState::ACTIVATED;
        if self.0.fullscreen.load(Ordering::Relaxed) {
            state |= XdgWindowState::FULLSCREEN;
        } else if self.0.maximized.load(Ordering::Relaxed) {
            state |= XdgWindowState::MAXIMIZED;
        }
        state
    }

    /// A configure for the given size (zero means the client picks).
    pub fn configure(&self, width: u32, height: u32) -> ShellConfigure {
        ShellConfigure {
            new_size: (NonZeroU32::new(width), NonZeroU32::new(height)),
            suggested_bounds: None,
            decoration_mode: DecorationMode::Server,
            state: self.state(),
        }
    }
}

/// A window of either shell.
#[derive(Debug, Clone)]
pub enum ShellWindow {
    Xdg(SctkWindow),
    WlShell(WlShellWindow),
}

impl ShellWindow {
    pub fn wl_surface(&self) -> &WlSurface {
        match self {
            Self::Xdg(window) => window.wl_surface(),
            Self::WlShell(window) => &window.0.surface,
        }
    }

    pub fn xdg(&self) -> Option<&SctkWindow> {
        match self {
            Self::Xdg(window) => Some(window),
            Self::WlShell(_) => None,
        }
    }

    pub fn commit(&self) {
        self.wl_surface().commit();
    }

    pub fn set_buffer_scale(&self, scale: u32) -> Result<(), ()> {
        match self {
            Self::Xdg(window) => window.set_buffer_scale(scale).map_err(|_| ()),
            Self::WlShell(window) => {
                if window.0.surface.version() >= 3 {
                    window.0.surface.set_buffer_scale(scale as i32);
                    Ok(())
                } else {
                    Err(())
                }
            },
        }
    }

    pub fn set_title(&self, title: &str) {
        match self {
            Self::Xdg(window) => window.set_title(title),
            Self::WlShell(window) => window.0.shell_surface.set_title(title.to_owned()),
        }
    }

    pub fn set_app_id(&self, app_id: String) {
        match self {
            Self::Xdg(window) => window.set_app_id(app_id),
            Self::WlShell(window) => window.0.shell_surface.set_class(app_id),
        }
    }

    pub fn set_min_size(&self, size: Option<(u32, u32)>) {
        if let Self::Xdg(window) = self {
            window.set_min_size(size);
        }
    }

    pub fn set_max_size(&self, size: Option<(u32, u32)>) {
        if let Self::Xdg(window) = self {
            window.set_max_size(size);
        }
    }

    pub fn set_minimized(&self) {
        if let Self::Xdg(window) = self {
            window.set_minimized();
        }
    }

    pub fn set_maximized(&self) {
        match self {
            Self::Xdg(window) => window.set_maximized(),
            Self::WlShell(window) => {
                window.0.maximized.store(true, Ordering::Relaxed);
                if !window.0.fullscreen.load(Ordering::Relaxed) {
                    window.0.shell_surface.set_maximized(None);
                }
            },
        }
    }

    pub fn unset_maximized(&self) {
        match self {
            Self::Xdg(window) => window.unset_maximized(),
            Self::WlShell(window) => {
                window.0.maximized.store(false, Ordering::Relaxed);
                if !window.0.fullscreen.load(Ordering::Relaxed) {
                    window.0.shell_surface.set_toplevel();
                }
            },
        }
    }

    pub fn set_fullscreen(&self, output: Option<&WlOutput>) {
        match self {
            Self::Xdg(window) => window.set_fullscreen(output),
            Self::WlShell(window) => {
                window.0.fullscreen.store(true, Ordering::Relaxed);
                window.0.shell_surface.set_fullscreen(
                    wl_shell_surface::FullscreenMethod::Default,
                    0,
                    output,
                );
            },
        }
    }

    pub fn unset_fullscreen(&self) {
        match self {
            Self::Xdg(window) => window.unset_fullscreen(),
            Self::WlShell(window) => {
                window.0.fullscreen.store(false, Ordering::Relaxed);
                if window.0.maximized.load(Ordering::Relaxed) {
                    window.0.shell_surface.set_maximized(None);
                } else {
                    window.0.shell_surface.set_toplevel();
                }
            },
        }
    }

    pub fn request_decoration_mode(&self, mode: Option<DecorationMode>) {
        if let Self::Xdg(window) = self {
            window.request_decoration_mode(mode);
        }
    }

    pub fn set_window_geometry(&self, x: i32, y: i32, width: i32, height: i32) {
        if let Self::Xdg(window) = self {
            window.xdg_surface().set_window_geometry(x, y, width, height);
        }
    }

    pub fn show_window_menu(&self, seat: &WlSeat, serial: u32, position: (i32, i32)) {
        if let Self::Xdg(window) = self {
            window.show_window_menu(seat, serial, position);
        }
    }

    pub fn move_(&self, seat: &WlSeat, serial: u32) {
        match self {
            Self::Xdg(window) => window.move_(seat, serial),
            Self::WlShell(window) => window.0.shell_surface._move(seat, serial),
        }
    }

    pub fn resize(&self, seat: &WlSeat, serial: u32, edge: XdgResizeEdge) {
        match self {
            Self::Xdg(window) => window.resize(seat, serial, edge),
            Self::WlShell(window) => {
                let edge = match edge {
                    XdgResizeEdge::Top => wl_shell_surface::Resize::Top,
                    XdgResizeEdge::Bottom => wl_shell_surface::Resize::Bottom,
                    XdgResizeEdge::Left => wl_shell_surface::Resize::Left,
                    XdgResizeEdge::Right => wl_shell_surface::Resize::Right,
                    XdgResizeEdge::TopLeft => wl_shell_surface::Resize::TopLeft,
                    XdgResizeEdge::TopRight => wl_shell_surface::Resize::TopRight,
                    XdgResizeEdge::BottomLeft => wl_shell_surface::Resize::BottomLeft,
                    XdgResizeEdge::BottomRight => wl_shell_surface::Resize::BottomRight,
                    _ => wl_shell_surface::Resize::None,
                };
                window.0.shell_surface.resize(seat, serial, edge);
            },
        }
    }
}

impl Dispatch<WlShell, ()> for WinitState {
    fn event(
        _: &mut Self,
        _: &WlShell,
        _: <WlShell as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShellSurface, WindowId> for WinitState {
    fn event(
        state: &mut Self,
        shell_surface: &WlShellSurface,
        event: wl_shell_surface::Event,
        window_id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_shell_surface::Event::Ping { serial } => shell_surface.pong(serial),
            wl_shell_surface::Event::Configure { width, height, .. } => {
                let configure = state.windows.get_mut().get(window_id).and_then(|window| {
                    match &window.lock().unwrap().window {
                        ShellWindow::WlShell(window) => Some(
                            window.configure(width.max(0) as u32, height.max(0) as u32),
                        ),
                        ShellWindow::Xdg(_) => None,
                    }
                });
                if let Some(configure) = configure {
                    state.configure_window(*window_id, configure);
                }
            },
            wl_shell_surface::Event::PopupDone => (),
            _ => (),
        }
    }
}
