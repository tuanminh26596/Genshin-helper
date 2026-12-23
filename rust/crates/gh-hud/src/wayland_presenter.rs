//! Wayland layer-shell presenter for the Linux HUD host: one click-through overlay surface per
//! HUD window, placed in compositor (layout) coordinates on the monitor that holds it.
//!
//! shortcut: screen positions are assumed to equal Wayland layout coordinates, which holds for
//! XWayland monitors at non-negative positions with scale 1; map through XWayland's output
//! layout if HUDs show up shifted on other setups.
//! Overlay surfaces are click-through except while their owner is in edit mode.

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, EventQueue, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::reexports::protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use smithay_client_toolkit::seat::{
    Capability, SeatHandler, SeatState,
    pointer::{AxisScroll, BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler},
    relative_pointer::{RelativeMotionEvent, RelativePointerHandler, RelativePointerState},
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};

/// One frame to show: premultiplied RGBA rows, top-left screen position and global alpha.
pub(crate) struct FrameRef<'a> {
    pub width: i32,
    pub height: i32,
    pub pm_rgba: &'a [u8],
    pub position: (i32, i32),
    pub alpha: u8,
    pub edit_mode: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PointerInput {
    Press { position: (f64, f64) },
    Motion { position: (f64, f64) },
    Delta { dx: f64, dy: f64 },
    Wheel { delta: i16 },
    Release,
}

struct Placed {
    layer: LayerSurface,
    output: wl_output::WlOutput,
    size: (i32, i32),
    margin: (i32, i32),
    edit_mode: bool,
    // Kept alive until replaced so the compositor can finish reading it.
    _buffer: Option<Buffer>,
}

struct State {
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    seat_state: SeatState,
    relative_pointer_state: RelativePointerState,
    pointer_seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    relative_pointer: Option<ZwpRelativePointerV1>,
    has_pointer_focus: bool,
    left_button_down: bool,
    pointer_events: Vec<PointerInput>,
    placed: Option<Placed>,
    configured: bool,
}

impl State {
    fn cancel_pointer_drag(&mut self) {
        self.has_pointer_focus = false;
        if std::mem::take(&mut self.left_button_down) {
            self.pointer_events.push(PointerInput::Release);
        }
    }

    fn release_pointer(&mut self) {
        if let Some(rel) = self.relative_pointer.take() {
            rel.destroy();
        }
        if let Some(pointer) = self.pointer.take() {
            pointer.release();
        }
        self.pointer_seat = None;
        self.cancel_pointer_drag();
    }
}

pub(crate) struct Presenter {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    namespace: String,
}

impl Presenter {
    /// `None` without a Wayland session or layer-shell support; the host then keeps frames in memory.
    pub fn connect(namespace: &str) -> Option<Self> {
        let conn = Connection::connect_to_env().ok()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
        let qh = queue.handle();
        let shm = Shm::bind(&globals, &qh).ok()?;
        let mut state = State {
            registry: RegistryState::new(&globals),
            outputs: OutputState::new(&globals, &qh),
            compositor: CompositorState::bind(&globals, &qh).ok()?,
            layer_shell: LayerShell::bind(&globals, &qh).ok()?,
            pool: SlotPool::new(256 * 256 * 4, &shm).ok()?,
            shm,
            seat_state: SeatState::new(&globals, &qh),
            relative_pointer_state: RelativePointerState::bind(&globals, &qh),
            pointer_seat: None,
            pointer: None,
            relative_pointer: None,
            has_pointer_focus: false,
            left_button_down: false,
            pointer_events: Vec::new(),
            placed: None,
            configured: false,
        };
        // Learn the monitors' layout before the first frame is placed.
        queue.roundtrip(&mut state).ok()?;
        Some(Self { conn, queue, qh, state, namespace: namespace.to_owned() })
    }

    /// Handles events that already arrived (configures, buffer releases) without blocking.
    pub fn dispatch(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        let _ = self.queue.dispatch_pending(&mut self.state);
    }

    pub fn take_pointer_events(&mut self) -> Vec<PointerInput> {
        std::mem::take(&mut self.state.pointer_events)
    }

    pub fn hide(&mut self) {
        self.state.cancel_pointer_drag();
        if self.state.placed.take().is_some() {
            self.state.configured = false;
            let _ = self.conn.flush();
        }
    }

    /// Shows `frame`; a frame outside every monitor (tests park HUDs offscreen) is hidden instead.
    pub fn show(&mut self, frame: &FrameRef<'_>) {
        self.dispatch();
        let Some((output, origin)) = self.output_at(frame.position) else {
            self.hide();
            return;
        };
        let size = (frame.width, frame.height);
        let margin = (frame.position.0 - origin.0, frame.position.1 - origin.1);
        if self.state.placed.as_ref().is_some_and(|p| p.output != output) {
            self.hide();
        }
        if self.state.placed.is_none()
            && !self.create_surface(&output, size, margin, frame.edit_mode)
        {
            return;
        }
        let Some(placed) = self.state.placed.as_mut() else { return };
        if placed.size != size {
            placed.layer.set_size(size.0 as u32, size.1 as u32);
            placed.size = size;
        }
        if placed.edit_mode != frame.edit_mode {
            if !frame.edit_mode {
                self.state.cancel_pointer_drag();
            }
            let Some(placed) = self.state.placed.as_mut() else {
                return;
            };
            if !Self::set_input_region(&self.state.compositor, &placed.layer, frame.edit_mode) {
                self.hide();
                return;
            }
            placed.edit_mode = frame.edit_mode;
        }
        let Some(placed) = self.state.placed.as_mut() else {
            return;
        };
        if placed.margin != margin {
            placed.layer.set_margin(margin.1, 0, 0, margin.0);
            placed.margin = margin;
        }
        let stride = frame.width * 4;
        let Ok((buffer, canvas)) =
            self.state.pool.create_buffer(frame.width, frame.height, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };
        write_argb8888(frame.pm_rgba, frame.alpha, canvas);
        let surface = placed.layer.wl_surface();
        if buffer.attach_to(surface).is_err() {
            return;
        }
        surface.damage_buffer(0, 0, frame.width, frame.height);
        placed.layer.commit();
        placed._buffer = Some(buffer);
        let _ = self.conn.flush();
    }

    fn create_surface(&mut self, output: &wl_output::WlOutput, size: (i32, i32), margin: (i32, i32), edit_mode: bool) -> bool {
        let surface = self.state.compositor.create_surface(&self.qh);
        let layer = self.state.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some(self.namespace.clone()),
            Some(output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        // -1: position from the monitor edge, ignoring bars' exclusive zones.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(size.0 as u32, size.1 as u32);
        layer.set_margin(margin.1, 0, 0, margin.0);
        if !Self::set_input_region(&self.state.compositor, &layer, edit_mode) {
            return false;
        }
        layer.commit();
        self.state.configured = false;
        self.state.placed = Some(Placed { layer, output: output.clone(), size, margin, edit_mode, _buffer: None });
        // The first buffer may only be attached after the compositor's first configure.
        while !self.state.configured {
            if self.queue.blocking_dispatch(&mut self.state).is_err() || self.state.placed.is_none() {
                self.state.placed = None;
                return false;
            }
        }
        true
    }

    fn set_input_region(
        compositor: &CompositorState,
        layer: &LayerSurface,
        interactive: bool,
    ) -> bool {
        if interactive {
            layer.set_input_region(None);
            true
        } else if let Ok(region) = Region::new(compositor) {
            // An empty input region keeps normal HUD rendering click-through.
            layer.set_input_region(Some(region.wl_region()));
            true
        } else {
            eprintln!("Could not create an empty Wayland input region; keeping the overlay hidden");
            false
        }
    }

    /// The monitor whose layout rect contains `point`, and that monitor's top-left corner.
    /// The output showing `point` and its origin. Frame positions are XWayland coordinates
    /// (from the game window), so the XWayland monitor under the point is matched to the Wayland
    /// output of the same name; the compositor's own layout can differ (rotated or negative
    /// positions). Without XWayland monitors, falls back to Wayland positions.
    fn output_at(&self, point: (i32, i32)) -> Option<(wl_output::WlOutput, (i32, i32))> {
        let x_monitors = gh_win32::capture::monitors();
        if !x_monitors.is_empty() {
            let m = x_monitors.iter().find(|m| {
                let (l, t, r, b) = m.bounds;
                rect_contains((l, t, r - l, b - t), point)
            })?;
            let named = self.state.outputs.outputs().find(|o| {
                self.state.outputs.info(o).and_then(|i| i.name).as_deref() == Some(m.name.as_str())
            });
            // Compositors without wl_output names fall through to the position match below.
            if let Some(output) = named {
                return Some((output, (m.bounds.0, m.bounds.1)));
            }
        }
        self.state.outputs.outputs().find_map(|output| {
            let info = self.state.outputs.info(&output)?;
            let (x, y) = info.logical_position.unwrap_or(info.location);
            let (w, h) = info.logical_size.or_else(|| {
                info.modes.iter().find(|m| m.current).map(|m| m.dimensions)
            })?;
            rect_contains((x, y, w, h), point).then_some((output, (x, y)))
        })
    }
}

fn rect_contains((x, y, w, h): (i32, i32, i32, i32), (px, py): (i32, i32)) -> bool {
    px >= x && py >= y && px < x + w && py < y + h
}

/// Premultiplied RGBA -> Wayland ARGB8888 (premultiplied, little-endian B,G,R,A), scaled by `alpha`.
fn write_argb8888(pm_rgba: &[u8], alpha: u8, out: &mut [u8]) {
    let (src, dst) = (pm_rgba.as_chunks::<4>().0, out.as_chunks_mut::<4>().0);
    if alpha == 255 {
        for (s, d) in src.iter().zip(dst) {
            *d = [s[2], s[1], s[0], s[3]];
        }
    } else {
        let a = u16::from(alpha);
        let mul = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
        for (s, d) in src.iter().zip(dst) {
            *d = [mul(s[2]), mul(s[1]), mul(s[0]), mul(s[3])];
        }
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.placed.as_ref().is_some_and(|p| p.output == output) {
            self.placed = None;
            self.configured = false;
            self.cancel_pointer_drag();
        }
    }
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        // The compositor removed the surface (e.g. its monitor went away); recreate on next frame.
        self.placed = None;
        self.configured = false;
        self.cancel_pointer_drag();
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        // sctk acks the configure; the size is ours (set_size), so nothing else to apply.
        self.configured = true;
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat_state.get_pointer(qh, &seat) {
                Ok(pointer) => {
                    self.relative_pointer = self
                        .relative_pointer_state
                        .get_relative_pointer(&pointer, qh)
                        .ok();
                    self.pointer_seat = Some(seat);
                    self.pointer = Some(pointer);
                }
                Err(error) => eprintln!("Could not enable Wayland pointer input: {error}"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer_seat.as_ref() == Some(&seat) {
            self.release_pointer();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.pointer_seat.as_ref() == Some(&seat) {
            self.release_pointer();
        }
    }
}

impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let Some(target) = self
            .placed
            .as_ref()
            .filter(|placed| placed.edit_mode)
            .map(|placed| placed.layer.wl_surface().clone())
        else {
            self.cancel_pointer_drag();
            return;
        };
        let use_relative = self.relative_pointer.is_some();
        for event in events.iter().filter(|event| event.surface == target) {
            match &event.kind {
                PointerEventKind::Enter { .. } => {
                    self.has_pointer_focus = true;
                }
                PointerEventKind::Leave { .. } => {
                    self.cancel_pointer_drag();
                }
                PointerEventKind::Press { button, .. } if *button == BTN_LEFT => {
                    self.has_pointer_focus = true;
                    self.left_button_down = true;
                    self.pointer_events.push(PointerInput::Press {
                        position: event.position,
                    });
                }
                PointerEventKind::Motion { .. } if !use_relative => {
                    self.pointer_events.push(PointerInput::Motion {
                        position: event.position,
                    });
                }
                PointerEventKind::Release { button, .. } if *button == BTN_LEFT => {
                    if std::mem::take(&mut self.left_button_down) {
                        self.pointer_events.push(PointerInput::Release);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = axis_vertical_to_wheel_delta(vertical);
                    if delta != 0 {
                        self.pointer_events.push(PointerInput::Wheel { delta });
                    }
                }
                _ => {}
            }
        }
    }
}

impl RelativePointerHandler for State {
    fn relative_pointer_motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpRelativePointerV1,
        pointer: &wl_pointer::WlPointer,
        event: RelativeMotionEvent,
    ) {
        if self.pointer.as_ref() != Some(pointer)
            || !self.left_button_down
            || !self.has_pointer_focus
            || !self.placed.as_ref().is_some_and(|p| p.edit_mode)
        {
            return;
        }
        let (dx, dy) = event.delta;
        if dx.is_finite() && dy.is_finite() && (dx != 0.0 || dy != 0.0) {
            self.pointer_events.push(PointerInput::Delta { dx, dy });
        }
    }
}

/// Converts a merged Wayland vertical scroll event into Win32 `WM_MOUSEWHEEL` delta units
/// (`+120` = one notch up / zoom in, `-120` = one notch down / zoom out).
fn axis_vertical_to_wheel_delta(vertical: &AxisScroll) -> i16 {
    if vertical.value120 != 0 {
        (-i64::from(vertical.value120)).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
    } else if vertical.discrete != 0 {
        (-i64::from(vertical.discrete).saturating_mul(120))
            .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
    } else if vertical.absolute != 0.0 && vertical.absolute.is_finite() {
        (-vertical.absolute * 8.0)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
    } else {
        0
    }
}

delegate_registry!(State);

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(State);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_premultiplied_rgba_to_argb8888_with_global_alpha() {
        let src = [10, 20, 30, 255, 0, 0, 0, 0];
        let mut out = [0u8; 8];
        write_argb8888(&src, 255, &mut out);
        assert_eq!(out, [30, 20, 10, 255, 0, 0, 0, 0]);
        write_argb8888(&src, 128, &mut out);
        assert_eq!(out, [15, 10, 5, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn offscreen_test_position_is_on_no_monitor() {
        let monitor = (0, 0, 1920, 1080);
        assert!(rect_contains(monitor, (0, 0)));
        assert!(rect_contains(monitor, (1919, 1079)));
        assert!(!rect_contains(monitor, (1920, 0)));
        assert!(!rect_contains(monitor, crate::layered::OFFSCREEN_TEST_OFFSET));
    }

    #[test]
    fn converts_wayland_vertical_axis_to_win32_wheel_delta() {
        // Scroll up is negative on Wayland and positive (+120) on Win32.
        let hi_res = AxisScroll {
            absolute: -15.0,
            discrete: -1,
            value120: -120,
            ..AxisScroll::default()
        };
        assert_eq!(axis_vertical_to_wheel_delta(&hi_res), 120);

        let discrete_only = AxisScroll {
            absolute: 15.0,
            discrete: 2,
            ..AxisScroll::default()
        };
        assert_eq!(axis_vertical_to_wheel_delta(&discrete_only), -240);

        let touchpad = AxisScroll {
            absolute: -3.75,
            ..AxisScroll::default()
        };
        assert_eq!(axis_vertical_to_wheel_delta(&touchpad), 30);

        assert_eq!(axis_vertical_to_wheel_delta(&AxisScroll::default()), 0);
        assert_eq!(
            axis_vertical_to_wheel_delta(&AxisScroll {
                absolute: f64::NAN,
                ..AxisScroll::default()
            }),
            0
        );
    }

    /// Live Wayland/KWin check (run against a real compositor or `kwin_wayland --virtual`):
    /// `cargo test --manifest-path rust/Cargo.toml -p gh-hud live_wayland_presenter -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_wayland_presenter_binds_and_presents_on_compositor() {
        let mut presenter = Presenter::connect("genshin-helper-smoke")
            .expect("must connect to Wayland session with wlr-layer-shell");
        println!(
            "connected: outputs={} pointer={} relative_pointer={}",
            presenter.state.outputs.outputs().count(),
            presenter.state.pointer.is_some(),
            presenter.state.relative_pointer.is_some(),
        );
        if presenter.state.pointer.is_some() {
            assert!(
                presenter.state.relative_pointer.is_some(),
                "compositor with pointer must bind zwp_relative_pointer_manager_v1"
            );
        }

        let frame_buf = vec![128u8; 320 * 200 * 4];
        // Click-through initial show (tests initial configure + empty input region + shm attach).
        presenter.show(&FrameRef {
            width: 320,
            height: 200,
            pm_rgba: &frame_buf,
            position: (100, 100),
            alpha: 255,
            edit_mode: false,
        });
        assert!(presenter.state.placed.is_some(), "surface must be placed");
        assert!(presenter.state.configured, "surface must receive configure");

        // Switch to edit mode (clears input region).
        presenter.show(&FrameRef {
            width: 320,
            height: 200,
            pm_rgba: &frame_buf,
            position: (100, 100),
            alpha: 220,
            edit_mode: true,
        });

        // Simulate an in-flight drag, then move + resize + exit edit mode.
        presenter.state.left_button_down = true;
        presenter.state.has_pointer_focus = true;
        let resized = vec![200u8; 400 * 240 * 4];
        presenter.show(&FrameRef {
            width: 400,
            height: 240,
            pm_rgba: &resized,
            position: (180, 140),
            alpha: 220,
            edit_mode: true,
        });
        assert!(presenter.state.placed.is_some());

        // Exiting edit mode must cancel the in-flight drag and emit Release.
        presenter.show(&FrameRef {
            width: 400,
            height: 240,
            pm_rgba: &resized,
            position: (180, 140),
            alpha: 255,
            edit_mode: false,
        });
        assert_eq!(presenter.take_pointer_events(), vec![PointerInput::Release]);
        assert!(!presenter.state.left_button_down);

        // Hiding while a drag is active must also emit Release.
        presenter.show(&FrameRef {
            width: 400,
            height: 240,
            pm_rgba: &resized,
            position: (180, 140),
            alpha: 255,
            edit_mode: true,
        });
        presenter.state.left_button_down = true;
        presenter.state.has_pointer_focus = true;
        presenter.hide();
        assert_eq!(presenter.take_pointer_events(), vec![PointerInput::Release]);
        assert!(presenter.state.placed.is_none());

        // Roundtrip confirms KWin raised zero protocol errors on any request above.
        presenter
            .queue
            .roundtrip(&mut presenter.state)
            .expect("Wayland roundtrip must succeed without protocol errors");
    }

    /// Connect-only check against the real Wayland seat (never creates or shows any surface):
    /// `cargo test --manifest-path rust/Cargo.toml -p gh-hud live_wayland_seat_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_wayland_seat_probe_binds_relative_pointer() {
        let mut presenter = Presenter::connect("genshin-helper-probe")
            .expect("must connect to Wayland session with wlr-layer-shell");
        println!(
            "real seat probe: outputs={} pointer={} relative_pointer={}",
            presenter.state.outputs.outputs().count(),
            presenter.state.pointer.is_some(),
            presenter.state.relative_pointer.is_some(),
        );
        assert!(
            presenter.state.pointer.is_some(),
            "real KWin session must expose wl_pointer"
        );
        assert!(
            presenter.state.relative_pointer.is_some(),
            "real KWin session must bind zwp_relative_pointer_v1"
        );
        presenter
            .queue
            .roundtrip(&mut presenter.state)
            .expect("Wayland roundtrip must succeed without protocol errors");
    }
}
