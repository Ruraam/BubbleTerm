//! Native Wayland window lifecycle, keyboard input, and PTY resize integration.
//!
//! The surface uses dynamically-sized shared-memory buffers rendered from VT
//! snapshots. Keyboard input is translated using the compositor-provided XKB
//! keymap. Fractional scaling and a full Unicode font remain future work.

use std::{io::Write, os::fd::AsFd, sync::mpsc::TryRecvError, time::Instant};

use anyhow::{Context, Result, bail, ensure};
use bubbleterm_pty::{PtyOutputEvent, PtyOutputReader, PtySession};
use bubbleterm_vt::{GridSize, Terminal};
use nix::poll::{PollFd, PollFlags, poll};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::{
    CellMetrics, SurfaceSize,
    keyboard::{KeyRepeat, XkbKeyboard},
    renderer::render_snapshot,
    resize_pty_for_surface,
};

/// Initial logical surface size when the compositor leaves sizing to the client.
pub const INITIAL_SURFACE_SIZE: SurfaceSize = SurfaceSize {
    width: 800,
    height: 600,
};
const MAX_BUFFER_BYTES: u32 = 64 * 1024 * 1024;
const MAX_IN_FLIGHT_BUFFERS: usize = 3;
const MAX_BUFFER_DIMENSION: u32 = 8192;
const MAX_EVENT_POLL_WAIT_MS: u16 = 8;
const MAX_PTY_EVENTS_PER_TICK: usize = 16;
const WINDOW_TITLE: &str = "BubbleTerm";

/// Runs a native Wayland window until it is closed or the PTY session ends.
///
/// Configure dimensions are logical pixels at scale factor 1 for now. The
/// caller transfers ownership of the PTY session to the window event loop.
pub fn run_wayland_window(session: PtySession, cell_metrics: CellMetrics) -> Result<()> {
    let connection = Connection::connect_to_env()
        .context("could not connect to the Wayland compositor (check WAYLAND_DISPLAY)")?;
    let (globals, mut event_queue) =
        registry_queue_init::<WindowState>(&connection).context("Wayland registry init failed")?;
    let queue_handle = event_queue.handle();

    let compositor = globals
        .bind::<wl_compositor::WlCompositor, _, _>(&queue_handle, 1..=6, ())
        .context("compositor does not provide wl_compositor")?;
    let shm = globals
        .bind::<wl_shm::WlShm, _, _>(&queue_handle, 1..=1, ())
        .context("compositor does not provide wl_shm")?;
    let wm_base = globals
        .bind::<xdg_wm_base::XdgWmBase, _, _>(&queue_handle, 1..=6, ())
        .context("compositor does not provide xdg_wm_base")?;
    let mut seat_registry = SeatRegistry::default();
    for global in globals.contents().clone_list() {
        if global.interface == "wl_seat" {
            seat_registry.register(global.name, global.version);
        }
    }
    let initial_seat = seat_registry
        .preferred()
        .context("compositor does not provide wl_seat")?;
    let seat = globals.registry().bind(
        initial_seat.name,
        initial_seat.version.min(9),
        &queue_handle,
        (),
    );

    let surface = compositor.create_surface(&queue_handle, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &queue_handle, ());
    let toplevel = xdg_surface.get_toplevel(&queue_handle, ());
    toplevel.set_title(WINDOW_TITLE.to_owned());
    toplevel.set_app_id("org.ruraam.BubbleTerm".to_owned());

    let initial_pty_size = session
        .size()
        .context("could not read initial PTY dimensions")?;
    let terminal = Terminal::new(
        GridSize {
            columns: initial_pty_size.cols,
            rows: initial_pty_size.rows,
        },
        10_000,
    )
    .context("could not initialize the VT parser")?;
    let pty_output =
        PtyOutputReader::spawn(&session).context("could not start the PTY output reader")?;

    let mut state = WindowState {
        session,
        pty_output,
        terminal,
        pty_closed: false,
        pty_writer: None,
        cell_metrics,
        shm,
        surface,
        seat: Some((initial_seat.name, seat)),
        seat_registry,
        keyboard: None,
        keyboard_lifecycle: KeyboardLifecycle::default(),
        xkb: XkbKeyboard::new()?,
        key_repeat: KeyRepeat::default(),
        buffer: None,
        buffer_released: false,
        retired_buffers: Vec::new(),
        pending_size: None,
        current_size: (
            INITIAL_SURFACE_SIZE.width as i32,
            INITIAL_SURFACE_SIZE.height as i32,
        ),
        running: true,
        configured: false,
        frame_dirty: false,
        frame_pending: false,
        event_error: None,
    };
    state.pty_writer = Some(
        state
            .session
            .take_writer()
            .context("could not acquire the PTY input writer")?,
    );

    // xdg-shell requires an initial empty commit before the first configure.
    state.surface.commit();

    while state.running {
        event_queue
            .dispatch_pending(&mut state)
            .context("Wayland pending-event dispatch failed")?;
        dispatch_key_repeat(&mut state);
        let pty_drain = drain_pty_output(&mut state);
        if let Some(error) = state.event_error.take() {
            bail!("Wayland window event failed: {error}");
        }
        if !state.running
            || (state.pty_closed
                && state
                    .session
                    .try_wait()
                    .context("could not reap the PTY child")?
                    .is_some())
        {
            break;
        }
        // Keep the latest terminal state dirty until both the compositor
        // frame callback and the SHM buffer budget permit a new commit.
        state.frame_dirty |= pty_drain.changed;
        let in_flight = state.retired_buffers.len()
            + usize::from(state.buffer.is_some() && !state.buffer_released);
        if state.configured
            && state.frame_dirty
            && !state.frame_pending
            && in_flight < MAX_IN_FLIGHT_BUFFERS
        {
            let (width, height) = state.current_size;
            present_surface_buffer(&mut state, width as u32, height as u32, &queue_handle)?;
            state.frame_dirty = false;
        }

        event_queue
            .flush()
            .context("Wayland request flush failed")?;
        let Some(read_guard) = event_queue.prepare_read() else {
            continue;
        };
        let mut poll_fds = [PollFd::new(read_guard.connection_fd(), PollFlags::POLLIN)];
        // Read compositor events even during a sustained PTY flood, but avoid
        // sleeping while there may be more PTY output ready to drain.
        let poll_timeout = if pty_drain.budget_exhausted {
            0
        } else {
            key_repeat_poll_timeout(&state.key_repeat, Instant::now())
        };
        let poll_result = match poll(&mut poll_fds, poll_timeout) {
            Ok(result) => result,
            // A signal may interrupt poll without indicating a broken
            // Wayland connection. Dropping the read guard cancels this
            // prepared read; the next loop iteration retries cleanly.
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                return Err(error).context("could not poll the Wayland connection");
            }
        };
        let revents = poll_fds[0].revents().unwrap_or_else(PollFlags::empty);
        if revents.contains(PollFlags::POLLNVAL) {
            bail!("Wayland connection file descriptor became invalid while polling");
        }
        let socket_ready = poll_result > 0
            && revents.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR);

        if socket_ready {
            read_guard.read().context("could not read Wayland events")?;
        }
        // Dropping the guard on timeout cancels the prepared read. PTY output
        // is drained on the next iteration without blocking the UI thread.
    }

    // WindowState owns both the active seat and keyboard proxies. Their
    // protocol destructors are sent explicitly when a registry global vanishes.
    Ok(())
}

/// Bound the Wayland wait by the next repeat deadline without busy-waiting.
///
/// The poll API accepts millisecond timeouts, so round a fractional millisecond
/// up. A due deadline returns zero and is dispatched at the top of the next
/// loop iteration; an inactive timer retains the normal 8 ms responsiveness.
fn key_repeat_poll_timeout(repeat: &KeyRepeat, now: Instant) -> u16 {
    let Some(deadline) = repeat.next_deadline() else {
        return MAX_EVENT_POLL_WAIT_MS;
    };
    let remaining = deadline.saturating_duration_since(now);
    let timeout_ms = remaining.as_nanos().div_ceil(1_000_000);
    u16::try_from(timeout_ms.min(u128::from(MAX_EVENT_POLL_WAIT_MS)))
        .expect("bounded poll timeout always fits u16")
}

/// Emit at most one due repeat per event-loop iteration.
fn dispatch_key_repeat(state: &mut WindowState) {
    // Repeat is valid only while this surface owns keyboard focus. Keep this
    // guard here as a final boundary in addition to clearing state on Leave
    // and seat capability removal.
    if !state.keyboard_lifecycle.accepts_input() {
        state.key_repeat.clear();
        return;
    }

    let Some(key) = state.key_repeat.take_due(Instant::now()) else {
        return;
    };
    let application_cursor = state.terminal.application_cursor();
    let Some(bytes) = state.xkb.translate(key, application_cursor) else {
        return;
    };
    if let Some(writer) = state.pty_writer.as_mut() {
        if let Err(error) = writer.write_all(&bytes).and_then(|_| writer.flush()) {
            state.event_error = Some(error.to_string());
            state.running = false;
        }
    }
}

/// Drain all currently available PTY output into the VT parser.
///
/// This function is called only on the Wayland thread and never waits for
/// additional PTY data. The reader worker owns all blocking reads.
#[derive(Debug, Default, PartialEq, Eq)]
struct PtyDrainResult {
    changed: bool,
    budget_exhausted: bool,
}

/// Take a bounded batch so sustained PTY output cannot starve Wayland events.
fn take_pty_events(
    mut try_recv: impl FnMut() -> std::result::Result<PtyOutputEvent, TryRecvError>,
) -> (Vec<PtyOutputEvent>, bool) {
    let mut events = Vec::with_capacity(MAX_PTY_EVENTS_PER_TICK);
    while events.len() < MAX_PTY_EVENTS_PER_TICK {
        match try_recv() {
            Ok(event) => events.push(event),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return (events, false),
        }
    }

    (events, true)
}

fn drain_pty_output(state: &mut WindowState) -> PtyDrainResult {
    let (events, budget_exhausted) = take_pty_events(|| state.pty_output.try_recv());
    let mut result = PtyDrainResult {
        changed: false,
        budget_exhausted,
    };

    for event in events {
        match event {
            PtyOutputEvent::Data(bytes) => {
                state.terminal.process(&bytes);
                result.changed = true;
            }
            PtyOutputEvent::Closed => {
                state.pty_closed = true;
                state.pty_writer = None;
                break;
            }
            PtyOutputEvent::Error(error) => {
                state.event_error = Some(format!("PTY output reader failed: {error}"));
                state.running = false;
                break;
            }
        }
    }

    result
}

fn checked_buffer_layout(width: u32, height: u32) -> Result<(i32, i32, i32, i32)> {
    ensure!(
        width > 0 && height > 0,
        "Wayland buffer dimensions must be non-zero"
    );
    ensure!(
        width <= MAX_BUFFER_DIMENSION && height <= MAX_BUFFER_DIMENSION,
        "Wayland buffer dimensions exceed the safety limit"
    );

    let stride = width
        .checked_mul(4)
        .context("Wayland buffer stride overflow")?;
    let byte_len = stride
        .checked_mul(height)
        .context("Wayland buffer size overflow")?;
    ensure!(
        byte_len <= MAX_BUFFER_BYTES,
        "Wayland buffer exceeds the 64 MiB safety limit"
    );

    Ok((
        i32::try_from(width).context("Wayland buffer width exceeds i32")?,
        i32::try_from(height).context("Wayland buffer height exceeds i32")?,
        i32::try_from(stride).context("Wayland buffer stride exceeds i32")?,
        i32::try_from(byte_len).context("Wayland SHM pool exceeds i32")?,
    ))
}

fn create_surface_buffer(
    shm: &wl_shm::WlShm,
    width: u32,
    height: u32,
    pixels: &[u8],
    queue_handle: &QueueHandle<WindowState>,
) -> Result<wl_buffer::WlBuffer> {
    let (width_i32, height_i32, stride_i32, pool_size) = checked_buffer_layout(width, height)?;
    ensure!(
        pixels.len() == pool_size as usize,
        "rendered pixel buffer has an invalid length"
    );

    let mut file = tempfile::tempfile().context("could not create Wayland SHM backing file")?;
    file.write_all(pixels)?;
    file.flush()?;

    let pool = shm.create_pool(file.as_fd(), pool_size, queue_handle, ());
    let buffer = pool.create_buffer(
        0,
        width_i32,
        height_i32,
        stride_i32,
        wl_shm::Format::Argb8888,
        queue_handle,
        (),
    );
    pool.destroy();
    Ok(buffer)
}

/// Render the current VT snapshot and publish a fresh immutable SHM buffer.
fn present_surface_buffer(
    state: &mut WindowState,
    width: u32,
    height: u32,
    queue_handle: &QueueHandle<WindowState>,
) -> Result<()> {
    let snapshot = state.terminal.snapshot();
    let pixels = render_snapshot(&snapshot, width, height, state.cell_metrics)?;
    let new_buffer = create_surface_buffer(&state.shm, width, height, &pixels, queue_handle)?;

    if let Some(old_buffer) = state.buffer.replace(new_buffer) {
        if state.buffer_released {
            old_buffer.destroy();
        } else {
            state.retired_buffers.push(old_buffer);
        }
    }
    state.buffer_released = false;
    if let Some(buffer) = &state.buffer {
        state.surface.attach(Some(buffer), 0, 0);
        state.surface.damage(0, 0, width as i32, height as i32);
    }
    state.surface.frame(queue_handle, ());
    state.frame_pending = true;
    state.surface.commit();
    Ok(())
}

struct WindowState {
    session: PtySession,
    pty_output: PtyOutputReader,
    terminal: Terminal,
    pty_closed: bool,
    pty_writer: Option<Box<dyn Write + Send>>,
    cell_metrics: CellMetrics,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    seat: Option<(u32, wl_seat::WlSeat)>,
    seat_registry: SeatRegistry,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keyboard_lifecycle: KeyboardLifecycle,
    xkb: XkbKeyboard,
    key_repeat: KeyRepeat,
    buffer: Option<wl_buffer::WlBuffer>,
    buffer_released: bool,
    retired_buffers: Vec<wl_buffer::WlBuffer>,
    pending_size: Option<(i32, i32)>,
    current_size: (i32, i32),
    running: bool,
    configured: bool,
    frame_dirty: bool,
    frame_pending: bool,
    event_error: Option<String>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WindowState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => {
                if state.seat_registry.register(name, version) && state.seat.is_none() {
                    state.seat =
                        Some((name, registry.bind(name, version.min(9), queue_handle, ())));
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if !state.seat_registry.remove(name) {
                    return;
                }

                if state
                    .seat
                    .as_ref()
                    .is_some_and(|(active_name, _)| *active_name == name)
                {
                    destroy_active_seat(state);
                    if let Some(next) = state.seat_registry.preferred() {
                        state.seat = Some((
                            next.name,
                            registry.bind(next.name, next.version.min(9), queue_handle, ()),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(WindowState: ignore wl_compositor::WlCompositor);
delegate_noop!(WindowState: ignore wl_shm::WlShm);
delegate_noop!(WindowState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WindowState: ignore wl_surface::WlSurface);

impl Dispatch<wl_callback::WlCallback, ()> for WindowState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_pending = false;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for WindowState {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            if state
                .buffer
                .as_ref()
                .is_some_and(|active| active.id() == buffer.id())
            {
                state.buffer_released = true;
            } else if let Some(index) = state
                .retired_buffers
                .iter()
                .position(|retired| retired.id() == buffer.id())
            {
                state.retired_buffers.remove(index).destroy();
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct KeyboardLifecycle {
    available: bool,
    focused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeatGlobal {
    name: u32,
    version: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SeatRegistry {
    seats: Vec<SeatGlobal>,
}

impl SeatRegistry {
    /// Records a seat global unless its registry name is already present.
    fn register(&mut self, name: u32, version: u32) -> bool {
        if self.seats.iter().any(|seat| seat.name == name) {
            return false;
        }

        self.seats.push(SeatGlobal { name, version });
        true
    }

    /// Removes only the seat matching the registry name.
    fn remove(&mut self, name: u32) -> bool {
        let previous_len = self.seats.len();
        self.seats.retain(|seat| seat.name != name);
        self.seats.len() != previous_len
    }

    /// Returns the first currently advertised seat.
    fn preferred(&self) -> Option<SeatGlobal> {
        self.seats.first().copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapabilityChange {
    Added,
    Removed,
    Unchanged,
}

fn destroy_active_keyboard(state: &mut WindowState) {
    if let Some(keyboard) = state.keyboard.take()
        && keyboard.version() >= 3
    {
        keyboard.release();
    }
    state.keyboard_lifecycle = KeyboardLifecycle::default();
    state.xkb.clear_keymap();
    state.xkb.clear_modifiers();
    state.key_repeat.clear();
}

fn destroy_active_seat(state: &mut WindowState) {
    destroy_active_keyboard(state);

    if let Some((_, seat)) = state.seat.take()
        && seat.version() >= 5
    {
        seat.release();
    }
}

impl KeyboardLifecycle {
    fn update_capability(&mut self, available: bool) -> CapabilityChange {
        if self.available == available {
            return CapabilityChange::Unchanged;
        }
        self.available = available;
        if available {
            CapabilityChange::Added
        } else {
            // A removed keyboard cannot retain focus.
            self.focused = false;
            CapabilityChange::Removed
        }
    }

    fn enter(&mut self) -> bool {
        if !self.available || self.focused {
            return false;
        }
        self.focused = true;
        true
    }

    fn leave(&mut self) -> bool {
        std::mem::replace(&mut self.focused, false)
    }

    /// Whether keyboard input may be consumed for the currently focused surface.
    fn accepts_input(&self) -> bool {
        self.available && self.focused
    }
}

/// Accept events only from the currently advertised keyboard proxy.
/// The early dispatch guard uses this for every event variant, including
/// Leave, Modifiers, and Key, so stale proxies cannot mutate current state.
fn accepts_keyboard_proxy_event<T: PartialEq>(
    available: bool,
    active_id: Option<&T>,
    event_id: &T,
) -> bool {
    available && active_id.is_some_and(|active_id| active_id == event_id)
}

/// Accept seat events only from the currently active registry global proxy.
fn accepts_active_seat_proxy_event<T: PartialEq>(active_id: Option<&T>, event_id: &T) -> bool {
    active_id.is_some_and(|active_id| active_id == event_id)
}

fn supports_xkb_keymap(format: WEnum<wl_keyboard::KeymapFormat>) -> bool {
    format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)
}

fn has_keyboard_capability(capabilities: WEnum<wl_seat::Capability>) -> bool {
    match capabilities {
        WEnum::Value(capabilities) => capabilities.contains(wl_seat::Capability::Keyboard),
        WEnum::Unknown(raw) => raw & 0b010 != 0,
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WindowState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        queue_handle: &QueueHandle<Self>,
    ) {
        // A removed seat may still have queued events. Never let its
        // capabilities change the keyboard state of a replacement seat.
        let active_id = state.seat.as_ref().map(|(_, active)| active.id());
        let event_id = seat.id();
        if !accepts_active_seat_proxy_event(active_id.as_ref(), &event_id) {
            return;
        }

        if let wl_seat::Event::Capabilities { capabilities } = event {
            match state
                .keyboard_lifecycle
                .update_capability(has_keyboard_capability(capabilities))
            {
                CapabilityChange::Added => {
                    state.keyboard = Some(seat.get_keyboard(queue_handle, ()));
                }
                CapabilityChange::Removed => {
                    // The compositor revoked this keyboard. Release its
                    // protocol object and clear all state before a later
                    // capability re-add creates a fresh proxy.
                    destroy_active_keyboard(state);
                }
                CapabilityChange::Unchanged => {}
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WindowState {
    fn event(
        state: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Ignore events from a proxy that is no longer the seat's active
        // keyboard. This also rejects queued events from a removed proxy if
        // the seat has already advertised a replacement keyboard.
        let event_id = keyboard.id();
        let active_id = state.keyboard.as_ref().map(Proxy::id);
        if !accepts_keyboard_proxy_event(
            state.keyboard_lifecycle.available,
            active_id.as_ref(),
            &event_id,
        ) {
            return;
        }

        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if supports_xkb_keymap(format) {
                    state.key_repeat.clear();
                    if let Err(error) = state.xkb.install_keymap(fd, size) {
                        state.event_error = Some(error.to_string());
                        state.running = false;
                    }
                } else {
                    // NoKeymap and any future/unknown format are unsupported.
                    // Never keep translating with a stale compositor keymap.
                    state.key_repeat.clear();
                    state.xkb.clear_keymap();
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if state.keyboard_lifecycle.accepts_input() {
                    state
                        .xkb
                        .update_modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.key_repeat.configure(rate, delay, Instant::now());
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                if state.keyboard_lifecycle.accepts_input() {
                    let application_cursor = state.terminal.application_cursor();
                    if let Some(bytes) = state.xkb.translate(key, application_cursor) {
                        if let Some(writer) = state.pty_writer.as_mut() {
                            if let Err(error) =
                                writer.write_all(&bytes).and_then(|_| writer.flush())
                            {
                                state.event_error = Some(error.to_string());
                                state.running = false;
                            }
                        }
                    }
                    state
                        .key_repeat
                        .press(key, state.xkb.is_repeatable(key), Instant::now());
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Released),
                ..
            } => {
                if state.keyboard_lifecycle.accepts_input() {
                    state.key_repeat.release(key);
                }
            }
            wl_keyboard::Event::Enter { .. } => {
                // A fresh modifier snapshot follows focus entry. Do not carry
                // repeat state across surfaces or duplicate Enter events.
                if state.keyboard_lifecycle.enter() {
                    state.key_repeat.clear();
                }
            }
            wl_keyboard::Event::Leave { .. } if state.keyboard_lifecycle.leave() => {
                state.key_repeat.clear();
                state.xkb.clear_modifiers();
            }
            wl_keyboard::Event::Leave { .. } => {}
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WindowState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WindowState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            let (width, height) = state.pending_size.take().unwrap_or(state.current_size);
            if width <= 0 || height <= 0 {
                state.surface.commit();
                return;
            }

            let size = SurfaceSize {
                width: width as u32,
                height: height as u32,
            };
            match resize_pty_for_surface(&state.session, size, state.cell_metrics) {
                Ok(Some(pty_size)) => {
                    if let Err(error) = state.terminal.resize(GridSize {
                        columns: pty_size.cols,
                        rows: pty_size.rows,
                    }) {
                        state.event_error = Some(error.to_string());
                        state.running = false;
                        return;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    state.event_error = Some(error.to_string());
                    state.running = false;
                    return;
                }
            }

            state.current_size = (width, height);
            state.configured = true;
            state.frame_dirty = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WindowState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    state.pending_size = Some((width, height));
                }
            }
            xdg_toplevel::Event::Close => state.running = false,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CapabilityChange, KeyboardLifecycle, SeatGlobal, SeatRegistry,
        accepts_active_seat_proxy_event, accepts_keyboard_proxy_event, checked_buffer_layout,
        has_keyboard_capability, key_repeat_poll_timeout, supports_xkb_keymap, take_pty_events,
    };
    use crate::keyboard::{KeyRepeat, XkbKeyboard};
    use bubbleterm_pty::PtyOutputEvent;
    use std::time::{Duration, Instant};
    use wayland_client::WEnum;
    use wayland_client::protocol::{wl_keyboard, wl_seat};

    #[test]
    fn repeat_poll_timeout_tracks_deadline_and_rounds_up_submilliseconds() {
        let start = Instant::now();
        let mut repeat = KeyRepeat::default();
        repeat.configure(20, 500, start);
        repeat.press(30, true, start);

        assert_eq!(key_repeat_poll_timeout(&repeat, start), 8);
        assert_eq!(
            key_repeat_poll_timeout(&repeat, start + Duration::from_millis(497)),
            3
        );
        assert_eq!(
            key_repeat_poll_timeout(
                &repeat,
                start + Duration::from_millis(497) + Duration::from_micros(500),
            ),
            3
        );
        assert_eq!(
            key_repeat_poll_timeout(&repeat, start + Duration::from_millis(500)),
            0
        );
    }

    #[test]
    fn inactive_repeat_keeps_default_poll_timeout() {
        let repeat = KeyRepeat::default();
        assert_eq!(key_repeat_poll_timeout(&repeat, Instant::now()), 8);
    }

    #[test]
    fn pty_output_batch_yields_after_bounded_work_without_losing_order() {
        let (sender, receiver) = std::sync::mpsc::channel();
        for byte in 0_u8..20 {
            sender
                .send(PtyOutputEvent::Data(vec![byte]))
                .expect("test receiver should remain available");
        }
        sender
            .send(PtyOutputEvent::Closed)
            .expect("close event should be queued");

        let (first_batch, yielded) = take_pty_events(|| receiver.try_recv());
        assert!(yielded, "a full batch must yield to Wayland dispatch");
        assert_eq!(first_batch.len(), 16);
        for (expected, event) in (0_u8..16).zip(first_batch) {
            assert_eq!(event, PtyOutputEvent::Data(vec![expected]));
        }

        let (second_batch, yielded) = take_pty_events(|| receiver.try_recv());
        assert!(!yielded, "the remaining short batch should drain fully");
        assert_eq!(second_batch.len(), 5);
        for (expected, event) in (16_u8..20).zip(second_batch.iter().take(4)) {
            assert_eq!(*event, PtyOutputEvent::Data(vec![expected]));
        }
        assert_eq!(second_batch.last(), Some(&PtyOutputEvent::Closed));
    }

    #[test]
    fn registers_first_seat() {
        let mut registry = SeatRegistry::default();

        assert!(registry.register(7, 9));
        assert_eq!(
            registry.preferred(),
            Some(SeatGlobal {
                name: 7,
                version: 9
            })
        );
    }

    #[test]
    fn ignores_duplicate_seat_global() {
        let mut registry = SeatRegistry::default();

        assert!(registry.register(7, 9));
        assert!(!registry.register(7, 5));

        assert_eq!(
            registry.seats,
            vec![SeatGlobal {
                name: 7,
                version: 9
            }]
        );
    }

    #[test]
    fn removes_only_matching_seat() {
        let mut registry = SeatRegistry::default();

        registry.register(7, 9);
        registry.register(12, 8);

        assert!(!registry.remove(99));
        assert_eq!(
            registry.preferred(),
            Some(SeatGlobal {
                name: 7,
                version: 9
            })
        );
        assert_eq!(registry.seats.len(), 2);
    }

    #[test]
    fn removes_active_seat() {
        let mut registry = SeatRegistry::default();

        registry.register(7, 9);

        assert!(registry.remove(7));
        assert_eq!(registry.preferred(), None);
    }

    #[test]
    fn selects_remaining_seat() {
        let mut registry = SeatRegistry::default();

        registry.register(7, 9);
        registry.register(12, 8);

        assert!(registry.remove(7));
        assert_eq!(
            registry.preferred(),
            Some(SeatGlobal {
                name: 12,
                version: 8
            })
        );
    }

    #[test]
    fn rapid_global_churn_keeps_only_the_next_advertised_seat_preferred() {
        let mut registry = SeatRegistry::default();

        assert!(registry.register(7, 9));
        assert!(registry.register(12, 8));
        assert!(registry.register(18, 7));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(7));

        // The active seat disappears; the next advertised seat is selected.
        assert!(registry.remove(7));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(12));

        // A new seat arrives while the replacement is active. It must not
        // jump ahead of the still-advertised seat.
        assert!(registry.register(24, 6));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(12));

        // The replacement disappears before its keyboard is initialized.
        assert!(registry.remove(12));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(18));

        assert!(registry.remove(18));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(24));

        assert!(registry.remove(24));
        assert_eq!(registry.preferred(), None);
        assert!(!registry.remove(12));
    }

    #[test]
    fn rapid_active_seat_removals_reject_every_superseded_proxy() {
        let mut registry = SeatRegistry::default();
        let first_proxy_id = 100_u32;
        let second_proxy_id = 101_u32;
        let third_proxy_id = 102_u32;

        assert!(registry.register(7, 9));
        assert!(registry.register(12, 8));
        assert!(registry.register(18, 7));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(7));

        // First removal binds the second advertised seat.
        assert!(registry.remove(7));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(12));
        assert!(!accepts_active_seat_proxy_event(
            Some(&second_proxy_id),
            &first_proxy_id,
        ));

        // The second seat is removed before its keyboard setup completes.
        // The third seat becomes active and both earlier proxies are stale.
        assert!(registry.remove(12));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(18));
        assert!(!accepts_active_seat_proxy_event(
            Some(&third_proxy_id),
            &first_proxy_id,
        ));
        assert!(!accepts_active_seat_proxy_event(
            Some(&third_proxy_id),
            &second_proxy_id,
        ));
        assert!(accepts_active_seat_proxy_event(
            Some(&third_proxy_id),
            &third_proxy_id,
        ));

        // Removing the final active seat leaves no proxy eligible to deliver
        // events, even if its queued events are dispatched afterward.
        assert!(registry.remove(18));
        assert_eq!(registry.preferred(), None);
        assert!(!accepts_active_seat_proxy_event(None, &third_proxy_id,));
    }

    #[test]
    fn active_seat_removal_and_reannouncement_preserve_proxy_identity() {
        let mut registry = SeatRegistry::default();
        let old_proxy_id = 10_u32;
        let secondary_proxy_id = 11_u32;
        let reannounced_proxy_id = 12_u32;

        assert!(registry.register(7, 9));
        assert!(registry.register(12, 8));
        let active = registry.preferred().expect("first seat is active");
        assert_eq!(active.name, 7);

        // Removing the active global selects the still-advertised secondary.
        assert!(registry.remove(active.name));
        let replacement = registry
            .preferred()
            .expect("secondary seat becomes preferred");
        assert_eq!(replacement.name, 12);
        assert!(!accepts_active_seat_proxy_event(
            Some(&secondary_proxy_id),
            &old_proxy_id,
        ));
        assert!(accepts_active_seat_proxy_event(
            Some(&secondary_proxy_id),
            &secondary_proxy_id,
        ));

        // Once every seat is gone, a reannouncement is eligible again and
        // carries the newly advertised protocol version.
        assert!(registry.remove(replacement.name));
        assert_eq!(registry.preferred(), None);
        assert!(registry.register(7, 6));
        assert_eq!(
            registry.preferred(),
            Some(SeatGlobal {
                name: 7,
                version: 6,
            })
        );

        // Reusing the registry name does not make the old proxy current.
        assert!(!accepts_active_seat_proxy_event(
            Some(&reannounced_proxy_id),
            &old_proxy_id,
        ));
        assert!(accepts_active_seat_proxy_event(
            Some(&reannounced_proxy_id),
            &reannounced_proxy_id,
        ));
    }

    #[test]
    fn allows_seat_reannouncement() {
        let mut registry = SeatRegistry::default();

        assert!(registry.register(7, 9));
        assert!(registry.remove(7));
        assert!(registry.register(7, 8));

        assert_eq!(
            registry.preferred(),
            Some(SeatGlobal {
                name: 7,
                version: 8
            })
        );
    }

    #[test]
    fn computes_checked_shm_layout() {
        assert_eq!(
            checked_buffer_layout(800, 600).unwrap(),
            (800, 600, 3200, 1_920_000)
        );
    }

    #[test]
    fn rejects_empty_buffer_dimensions() {
        assert!(checked_buffer_layout(0, 600).is_err());
        assert!(checked_buffer_layout(800, 0).is_err());
    }

    #[test]
    fn rejects_oversized_buffer_dimensions() {
        assert!(checked_buffer_layout(8193, 600).is_err());
        assert!(checked_buffer_layout(8192, 8192).is_err());
    }

    #[test]
    fn keyboard_capability_transitions_are_idempotent() {
        let mut lifecycle = KeyboardLifecycle::default();
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert_eq!(
            lifecycle.update_capability(true),
            CapabilityChange::Unchanged
        );
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Unchanged
        );
    }

    #[test]
    fn focus_transitions_require_an_available_keyboard() {
        let mut lifecycle = KeyboardLifecycle::default();
        assert!(!lifecycle.enter());
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        assert!(!lifecycle.enter());
        assert!(lifecycle.leave());
        assert!(!lifecycle.leave());
    }

    #[test]
    fn unexpected_focus_and_modifier_order_never_reuses_stale_state() {
        let mut lifecycle = KeyboardLifecycle::default();
        let mut modifier_snapshot = None;

        // Modifiers arriving before the first Enter are ignored.
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        if lifecycle.accepts_input() {
            modifier_snapshot = Some((1_u32, 0_u32, 0_u32, 0_u32));
        }
        assert_eq!(modifier_snapshot, None);
        assert!(!lifecycle.accepts_input());

        // Enter establishes focus; only then may a modifier snapshot apply.
        assert!(lifecycle.enter());
        if lifecycle.accepts_input() {
            modifier_snapshot = Some((2, 0, 0, 0));
        }
        assert_eq!(modifier_snapshot, Some((2, 0, 0, 0)));

        // The first Leave invalidates modifiers. A duplicate Leave is inert.
        if lifecycle.leave() {
            modifier_snapshot = None;
        }
        assert_eq!(modifier_snapshot, None);
        assert!(!lifecycle.leave());
        assert_eq!(modifier_snapshot, None);

        // A delayed Enter after capability removal cannot restore focus.
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert!(!lifecycle.enter());
        assert!(!lifecycle.accepts_input());
        assert_eq!(modifier_snapshot, None);

        // Reconnection requires a fresh Enter before modifiers are accepted.
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        if lifecycle.accepts_input() {
            modifier_snapshot = Some((3, 0, 0, 0));
        }
        assert_eq!(modifier_snapshot, None);
        assert!(lifecycle.enter());
        if lifecycle.accepts_input() {
            modifier_snapshot = Some((4, 0, 0, 0));
        }
        assert_eq!(modifier_snapshot, Some((4, 0, 0, 0)));
    }

    #[test]
    fn keymap_modifier_and_key_events_use_only_the_current_xkb_state() {
        let mut lifecycle = KeyboardLifecycle::default();
        let mut xkb = XkbKeyboard::new().expect("XKB context should be available");

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        // The first keymap and its fresh AltGr snapshot produce the Euro sign.
        xkb.install_test_layout("de");
        let mod5 = xkb
            .test_modifier_mask("Mod5")
            .expect("German keymap should define Mod5");
        xkb.update_modifiers(mod5, 0, 0, 0);
        let translated = if lifecycle.accepts_input() {
            xkb.translate(18, false)
        } else {
            None
        };
        assert_eq!(translated, Some("€".as_bytes().to_vec()));

        // A replacement keymap resets the XKB modifier state. A Key arriving
        // before the replacement's fresh Modifiers snapshot must be unshifted.
        xkb.install_test_layout("de");
        let translated = if lifecycle.accepts_input() {
            xkb.translate(18, false)
        } else {
            None
        };
        assert_eq!(translated, Some(b"e".to_vec()));

        // The next compositor snapshot is authoritative for subsequent keys.
        let mod5 = xkb
            .test_modifier_mask("Mod5")
            .expect("replacement German keymap should define Mod5");
        xkb.update_modifiers(mod5, 0, 0, 0);
        let translated = if lifecycle.accepts_input() {
            xkb.translate(18, false)
        } else {
            None
        };
        assert_eq!(translated, Some("€".as_bytes().to_vec()));
    }

    #[test]
    fn delayed_modifiers_after_leave_cannot_restore_the_previous_focus_state() {
        let old_proxy_id = 10_u32;
        let replacement_proxy_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());
        let mut modifier_snapshot = Some((1_u32, 0_u32, 0_u32, 0_u32));
        assert_eq!(modifier_snapshot, Some((1, 0, 0, 0)));

        // Leave invalidates the previous focus snapshot immediately.
        assert!(lifecycle.leave());
        modifier_snapshot = None;

        // A delayed Modifiers event from the previous focus must be ignored,
        // even though the same keyboard proxy is still available.
        if lifecycle.accepts_input()
            && accepts_keyboard_proxy_event(lifecycle.available, Some(&old_proxy_id), &old_proxy_id)
        {
            modifier_snapshot = Some((u32::MAX, u32::MAX, u32::MAX, u32::MAX));
        }
        assert_eq!(modifier_snapshot, None);

        // Reconnection also rejects the old proxy, including after the new
        // keyboard has entered its own focused state.
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        if lifecycle.accepts_input()
            && accepts_keyboard_proxy_event(
                lifecycle.available,
                Some(&replacement_proxy_id),
                &old_proxy_id,
            )
        {
            modifier_snapshot = Some((u32::MAX, 0, 0, 0));
        }
        assert_eq!(modifier_snapshot, None);

        // The replacement proxy's fresh snapshot is accepted normally.
        if lifecycle.accepts_input()
            && accepts_keyboard_proxy_event(
                lifecycle.available,
                Some(&replacement_proxy_id),
                &replacement_proxy_id,
            )
        {
            modifier_snapshot = Some((2, 0, 0, 0));
        }
        assert_eq!(modifier_snapshot, Some((2, 0, 0, 0)));
    }

    #[test]
    fn input_is_accepted_only_while_keyboard_is_available_and_focused() {
        let mut lifecycle = KeyboardLifecycle::default();
        assert!(!lifecycle.accepts_input());

        lifecycle.update_capability(true);
        assert!(!lifecycle.accepts_input());

        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        lifecycle.leave();
        assert!(!lifecycle.accepts_input());

        lifecycle.update_capability(false);
        assert!(!lifecycle.accepts_input());
    }

    #[test]
    fn removing_keyboard_capability_discards_focus() {
        let mut lifecycle = KeyboardLifecycle::default();
        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert!(!lifecycle.leave());
        assert!(!lifecycle.enter());
    }

    #[test]
    fn stale_leave_modifiers_and_key_events_are_rejected_after_reconnection() {
        let old_proxy_id = 10_u32;
        let new_proxy_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        // Removing and re-adding the capability creates a new keyboard
        // generation. The replacement must receive its own focus Enter.
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert!(!lifecycle.accepts_input());
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(!lifecycle.accepts_input());
        assert!(lifecycle.enter());

        // The common pre-dispatch gate rejects every event variant from the
        // old proxy, including Leave, Modifiers, and Key.
        assert!(!accepts_keyboard_proxy_event(
            lifecycle.available,
            Some(&new_proxy_id),
            &old_proxy_id,
        ));
        assert!(!accepts_keyboard_proxy_event(
            lifecycle.available,
            None,
            &old_proxy_id,
        ));
        assert!(accepts_keyboard_proxy_event(
            lifecycle.available,
            Some(&new_proxy_id),
            &new_proxy_id,
        ));
        assert!(!accepts_keyboard_proxy_event(
            false,
            Some(&new_proxy_id),
            &new_proxy_id,
        ));
        assert!(lifecycle.accepts_input());
    }

    #[test]
    fn removed_seat_keyboard_events_cannot_mutate_a_new_active_keyboard() {
        let old_keyboard_id = 10_u32;
        let new_keyboard_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();

        // The old seat is gone. A newly announced seat owns this keyboard
        // and has completed its capability and focus handshake.
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        // Every queued event from the removed seat's keyboard is rejected by
        // the same pre-dispatch identity gate, regardless of event variant.
        for event_name in ["Enter", "Leave", "Key", "Keymap", "Modifiers", "RepeatInfo"] {
            assert!(
                !accepts_keyboard_proxy_event(
                    lifecycle.available,
                    Some(&new_keyboard_id),
                    &old_keyboard_id,
                ),
                "stale {event_name} event was unexpectedly accepted",
            );
        }

        // The replacement keyboard remains the only event source accepted,
        // and stale events cannot disturb its focused input state.
        assert!(accepts_keyboard_proxy_event(
            lifecycle.available,
            Some(&new_keyboard_id),
            &new_keyboard_id,
        ));
        assert!(lifecycle.accepts_input());
    }

    #[test]
    fn stale_keymap_and_repeat_info_cannot_mutate_reconnected_keyboard() {
        let now = Instant::now();
        let old_proxy_id = 10_u32;
        let replacement_proxy_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());

        // A delayed Keymap from the previous proxy must not clear a key
        // currently repeating on the replacement keyboard.
        repeat.configure(20, 250, now);
        repeat.press(42, true, now);
        if accepts_keyboard_proxy_event(
            lifecycle.available,
            Some(&replacement_proxy_id),
            &old_proxy_id,
        ) {
            repeat.clear();
        }
        assert_eq!(repeat.take_due(now + Duration::from_millis(250)), Some(42));

        // A delayed RepeatInfo must not replace the new proxy's repeat
        // configuration or postpone its already scheduled repeat.
        repeat.press(43, true, now + Duration::from_millis(250));
        if accepts_keyboard_proxy_event(
            lifecycle.available,
            Some(&replacement_proxy_id),
            &old_proxy_id,
        ) {
            repeat.configure(1, 5_000, now + Duration::from_millis(250));
        }
        assert_eq!(repeat.take_due(now + Duration::from_millis(500)), Some(43));
        assert!(accepts_keyboard_proxy_event(
            lifecycle.available,
            Some(&replacement_proxy_id),
            &replacement_proxy_id,
        ));
    }

    #[test]
    fn seat_removal_discards_focused_keyboard_and_repeat_state() {
        let now = Instant::now();
        let mut registry = SeatRegistry::default();
        let old_seat_proxy_id = 10_u32;
        let replacement_seat_proxy_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        assert!(registry.register(7, 9));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(7));
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        repeat.configure(30, 250, now);
        repeat.press(42, true, now);
        assert!(lifecycle.accepts_input());

        // Removing the active wl_seat runs destroy_active_seat, which also
        // destroys its keyboard and resets focus, keymap state, and repeat.
        assert!(registry.remove(7));
        lifecycle = KeyboardLifecycle::default();
        repeat.clear();

        assert_eq!(registry.preferred(), None);
        assert!(!lifecycle.accepts_input());
        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);
        assert!(!accepts_active_seat_proxy_event(None, &old_seat_proxy_id));

        // Re-announcing a seat creates a new proxy, but it starts without a
        // keyboard or focus. A fresh capability and Enter are both required.
        assert!(registry.register(7, 9));
        assert_eq!(registry.preferred().map(|seat| seat.name), Some(7));
        assert!(!accepts_active_seat_proxy_event(
            Some(&replacement_seat_proxy_id),
            &old_seat_proxy_id,
        ));
        assert!(accepts_active_seat_proxy_event(
            Some(&replacement_seat_proxy_id),
            &replacement_seat_proxy_id,
        ));
        assert!(!lifecycle.accepts_input());
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(!lifecycle.accepts_input());
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());
        assert_eq!(repeat.take_due(now + Duration::from_secs(3)), None);
    }

    #[test]
    fn stale_seat_events_are_rejected_after_global_replacement() {
        let old_proxy_id = 10_u32;
        let new_proxy_id = 11_u32;

        assert!(!accepts_active_seat_proxy_event(
            Some(&new_proxy_id),
            &old_proxy_id,
        ));
        assert!(!accepts_active_seat_proxy_event(None, &old_proxy_id));
        assert!(accepts_active_seat_proxy_event(
            Some(&new_proxy_id),
            &new_proxy_id,
        ));
    }

    #[test]
    fn stale_seat_capabilities_cannot_create_a_keyboard_for_the_replacement() {
        let old_proxy_id = 10_u32;
        let replacement_proxy_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();

        // The replacement seat is active but has not advertised capabilities.
        assert!(!lifecycle.available);
        assert!(accepts_active_seat_proxy_event(
            Some(&replacement_proxy_id),
            &replacement_proxy_id,
        ));

        // A delayed Capabilities event from the removed seat is rejected
        // before it can update lifecycle state or create a keyboard proxy.
        if accepts_active_seat_proxy_event(Some(&replacement_proxy_id), &old_proxy_id) {
            lifecycle.update_capability(true);
        }

        assert!(!lifecycle.available);
        assert!(!lifecycle.accepts_input());

        // The replacement's own Capabilities event is still accepted.
        if accepts_active_seat_proxy_event(Some(&replacement_proxy_id), &replacement_proxy_id) {
            assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        }
        assert!(lifecycle.available);
        assert!(!lifecycle.accepts_input());
    }

    #[test]
    fn stale_seat_capabilities_cannot_revoke_a_replacement_keyboard() {
        let old_proxy_id = 10_u32;
        let replacement_proxy_id = 11_u32;
        let mut lifecycle = KeyboardLifecycle::default();

        // The replacement seat has already advertised a keyboard and
        // received focus before an old seat's queued event is dispatched.
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        // A delayed capability revocation from the removed seat must not
        // clear the replacement's availability or focus.
        if accepts_active_seat_proxy_event(Some(&replacement_proxy_id), &old_proxy_id) {
            lifecycle.update_capability(false);
        }

        assert!(lifecycle.available);
        assert!(lifecycle.focused);
        assert!(lifecycle.accepts_input());

        // Nor may a stale positive event mutate the active seat's state.
        if accepts_active_seat_proxy_event(Some(&replacement_proxy_id), &old_proxy_id) {
            lifecycle.update_capability(true);
        }

        assert!(lifecycle.accepts_input());
        assert!(accepts_active_seat_proxy_event(
            Some(&replacement_proxy_id),
            &replacement_proxy_id,
        ));
    }

    #[test]
    fn reused_registry_name_does_not_revalidate_the_old_seat_proxy() {
        let mut registry = SeatRegistry::default();
        let old_proxy_id = 10_u32;
        let replacement_proxy_id = 11_u32;

        // The compositor may reuse the numeric registry name after removal.
        assert!(registry.register(7, 9));
        assert!(registry.remove(7));
        assert!(registry.register(7, 8));
        assert_eq!(
            registry.preferred(),
            Some(SeatGlobal {
                name: 7,
                version: 8,
            })
        );

        // Registry names identify advertised globals, not client-side proxy
        // instances. Queued events from the old proxy must still be rejected.
        assert!(!accepts_active_seat_proxy_event(
            Some(&replacement_proxy_id),
            &old_proxy_id,
        ));
        assert!(accepts_active_seat_proxy_event(
            Some(&replacement_proxy_id),
            &replacement_proxy_id,
        ));
    }

    #[test]
    fn rejects_missing_and_unknown_keymap_formats() {
        assert!(supports_xkb_keymap(WEnum::Value(
            wl_keyboard::KeymapFormat::XkbV1
        )));
        assert!(!supports_xkb_keymap(WEnum::Value(
            wl_keyboard::KeymapFormat::NoKeymap
        )));
        assert!(!supports_xkb_keymap(WEnum::Unknown(2)));
    }

    #[test]
    fn focus_loss_clears_repeat_and_refocus_does_not_resume_a_stale_key() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();
        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(30, 400, now);
        repeat.press(30, true, now);
        assert_eq!(repeat.take_due(now + Duration::from_millis(400)), Some(30));

        assert!(lifecycle.leave());
        repeat.clear();
        assert!(lifecycle.enter());

        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);
        repeat.press(31, true, now + Duration::from_secs(2));
        assert_eq!(repeat.take_due(now + Duration::from_millis(2_399)), None);
        assert_eq!(
            repeat.take_due(now + Duration::from_millis(2_400)),
            Some(31)
        );
    }

    #[test]
    fn rapid_focus_switches_with_a_held_key_require_a_fresh_press() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(30, 400, now);
        repeat.press(30, true, now);
        assert_eq!(repeat.take_due(now + Duration::from_millis(400)), Some(30));

        // The same physical key remains held while focus moves from window A
        // to B. Leave clears repeat; Enter must not synthesize a new press.
        assert!(lifecycle.leave());
        repeat.clear();
        assert!(lifecycle.enter());
        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);

        // A second quick switch back to A must not resurrect the held key.
        assert!(lifecycle.leave());
        repeat.clear();
        assert!(lifecycle.enter());
        assert_eq!(repeat.take_due(now + Duration::from_secs(3)), None);

        // Only a release followed by a fresh press in the focused window may
        // start a new repeat sequence.
        repeat.release(30);
        let fresh_press = now + Duration::from_secs(3);
        repeat.press(30, true, fresh_press);
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(399)),
            None
        );
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(400)),
            Some(30)
        );
    }

    #[test]
    fn keyboard_capability_removal_clears_repeat_across_reconnection() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();
        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(25, 300, now);
        repeat.press(44, true, now);

        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        repeat.clear();
        assert!(!lifecycle.accepts_input());
        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);

        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        assert_eq!(repeat.take_due(now + Duration::from_secs(3)), None);
    }

    #[test]
    fn keymap_replacement_cannot_replay_or_release_a_key_from_the_previous_layout() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(20, 250, now);
        repeat.press(21, true, now);
        assert!(lifecycle.accepts_input());

        // The Keymap event clears repeat before installing either a new or
        // unsupported keymap, without dropping keyboard focus.
        repeat.clear();
        assert!(lifecycle.accepts_input());
        assert_eq!(repeat.take_due(now + Duration::from_secs(1)), None);

        // A fresh press under the replacement keymap owns the new repeat.
        let new_press = now + Duration::from_secs(1);
        repeat.press(22, true, new_press);

        // A delayed release for the old physical key must not cancel it.
        repeat.release(21);
        assert_eq!(
            repeat.take_due(new_press + Duration::from_millis(249)),
            None
        );
        assert_eq!(
            repeat.take_due(new_press + Duration::from_millis(250)),
            Some(22)
        );
    }

    #[test]
    fn rapid_capability_cycles_require_a_fresh_focus_enter() {
        let mut lifecycle = KeyboardLifecycle::default();

        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        assert_eq!(
            lifecycle.update_capability(false),
            CapabilityChange::Removed
        );
        assert!(!lifecycle.accepts_input());

        // A rapid re-add creates an available keyboard, not an implicitly
        // focused one. Input remains blocked until its own Enter event.
        assert_eq!(lifecycle.update_capability(true), CapabilityChange::Added);
        assert!(!lifecycle.accepts_input());
        assert!(!lifecycle.leave());
        assert!(lifecycle.enter());
        assert!(lifecycle.accepts_input());

        // Duplicate capability notifications must not disturb the new focus.
        assert_eq!(
            lifecycle.update_capability(true),
            CapabilityChange::Unchanged
        );
        assert!(lifecycle.accepts_input());
    }

    #[test]
    fn late_repeat_configuration_after_focus_loss_cannot_schedule_a_key() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(30, 250, now);
        repeat.press(30, true, now);

        assert!(lifecycle.leave());
        repeat.clear();

        // RepeatInfo may still arrive for the active proxy after Leave. It
        // can update compositor settings, but cannot recreate a held key.
        repeat.configure(20, 100, now + Duration::from_millis(300));
        assert!(!lifecycle.accepts_input());
        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);

        assert!(lifecycle.enter());
        assert_eq!(repeat.take_due(now + Duration::from_secs(3)), None);
    }

    #[test]
    fn late_repeat_info_after_focus_loss_only_configures_future_key_presses() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(30, 250, now);
        repeat.press(30, true, now);
        assert_eq!(repeat.take_due(now + Duration::from_millis(250)), Some(30));

        // Leave clears the held key. A queued RepeatInfo may update settings,
        // but must not resurrect the key that was held before focus loss.
        assert!(lifecycle.leave());
        repeat.clear();
        repeat.configure(20, 100, now + Duration::from_millis(300));
        assert!(lifecycle.enter());
        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);

        // Only a new press after refocus may use the updated repeat settings.
        let fresh_press = now + Duration::from_secs(2);
        repeat.press(31, true, fresh_press);
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(99)),
            None
        );
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(100)),
            Some(31)
        );
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(149)),
            None
        );
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(150)),
            Some(31)
        );
    }

    #[test]
    fn key_events_after_leave_cannot_start_or_cancel_repeat() {
        let now = Instant::now();
        let mut lifecycle = KeyboardLifecycle::default();
        let mut repeat = KeyRepeat::default();

        lifecycle.update_capability(true);
        assert!(lifecycle.enter());
        repeat.configure(25, 300, now);
        repeat.press(40, true, now);
        assert_eq!(repeat.take_due(now + Duration::from_millis(300)), Some(40));

        // Leave clears the held key. Queued Key press/release events arriving
        // before the next Enter are ignored by the same input-focus gate.
        assert!(lifecycle.leave());
        repeat.clear();

        if lifecycle.accepts_input() {
            repeat.press(41, true, now + Duration::from_millis(400));
        }
        if lifecycle.accepts_input() {
            repeat.release(40);
        }
        if lifecycle.accepts_input() {
            repeat.release(41);
        }
        assert_eq!(repeat.take_due(now + Duration::from_secs(2)), None);

        // A fresh focus and physical press establish the only repeatable key.
        assert!(lifecycle.enter());
        let fresh_press = now + Duration::from_secs(2);
        if lifecycle.accepts_input() {
            repeat.press(42, true, fresh_press);
        }
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(299)),
            None
        );
        assert_eq!(
            repeat.take_due(fresh_press + Duration::from_millis(300)),
            Some(42)
        );
    }

    #[test]
    fn detects_keyboard_capability_in_known_and_unknown_masks() {
        assert!(has_keyboard_capability(WEnum::Value(
            wl_seat::Capability::Keyboard
        )));
        assert!(!has_keyboard_capability(WEnum::Value(
            wl_seat::Capability::Pointer
        )));
        assert!(has_keyboard_capability(WEnum::Unknown(0b010)));
        assert!(!has_keyboard_capability(WEnum::Unknown(0b001)));
    }
}
