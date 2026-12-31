//! The presentation pointer: a red dot above everything, which clicks pass through.
//!
//! It's a plain X11 window on Wayland desktops too, through XWayland. Wayland
//! itself lets no program place a window or keep it above a slideshow.

use parking_lot::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    Arc, ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, Gcontext, Rectangle, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const SIZE: u16 = 26;
const WHITE: u32 = 0xffffff;
const RED: u32 = 0xff2d2d;
const FULL_CIRCLE: i16 = 360 * 64;

struct Dot {
    connection: RustConnection,
    root: Window,
    window: Window,
    pen: Gcontext,
}

static DOT: Mutex<Option<Dot>> = Mutex::new(None);

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Moves the dot to fractions of the screen, or hides it.
pub fn show(position: Option<(f64, f64)>) {
    let mut dot = DOT.lock();
    let Some(position) = position else {
        // Closing the connection closes the window.
        *dot = None;
        return;
    };
    if dot.is_none() {
        match Dot::new() {
            Ok(new) => *dot = Some(new),
            Err(error) => return crate::log!("[Pointer] Needs X11 or XWayland: {error}"),
        }
    }
    if let Some(Err(error)) = dot.as_ref().map(|d| d.place(position)) {
        crate::log!("[Pointer] {error}");
        *dot = None;
    }
}

impl Dot {
    fn new() -> AnyResult<Self> {
        let (connection, number) = x11rb::connect(None)?;
        let screen = &connection.setup().roots[number];
        let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
        let (window, pen) = (connection.generate_id()?, connection.generate_id()?);
        // Without override_redirect the window manager would place it.
        let look = CreateWindowAux::new().override_redirect(1).background_pixel(RED).border_pixel(0);
        connection.create_window(depth, window, root, 0, 0, SIZE, SIZE, 0, WindowClass::INPUT_OUTPUT, visual, &look)?;
        connection.create_gc(pen, window, &CreateGCAux::new().foreground(WHITE).line_width(3))?;
        // Rows of a circle, so it's round without a compositor.
        let radius = f64::from(SIZE) / 2.0;
        let rows: Vec<Rectangle> = (0..SIZE)
            .map(|y| {
                let half = (radius.powi(2) - (f64::from(y) + 0.5 - radius).powi(2)).max(0.0).sqrt() as u16;
                Rectangle { x: (SIZE / 2 - half) as i16, y: y as i16, width: half * 2, height: 1 }
            })
            .collect();
        connection.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, window, 0, 0, &rows)?;
        // No area takes input, so clicks reach whatever is below.
        connection.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, window, 0, 0, &[])?;
        connection.map_window(window)?;
        connection.sync()?;
        Ok(Self { connection, root, window, pen })
    }

    /// The primary monitor, or all of the screen.
    fn area(&self) -> AnyResult<(f64, f64, f64, f64)> {
        let monitors = self.connection.randr_get_monitors(self.root, true).ok().and_then(|m| m.reply().ok()).map(|m| m.monitors).unwrap_or_default();
        if let Some(m) = monitors.iter().find(|m| m.primary).or(monitors.first()) {
            return Ok((f64::from(m.x), f64::from(m.y), f64::from(m.width), f64::from(m.height)));
        }
        let whole = self.connection.get_geometry(self.root)?.reply()?;
        Ok((0.0, 0.0, f64::from(whole.width), f64::from(whole.height)))
    }

    fn place(&self, (x, y): (f64, f64)) -> AnyResult<()> {
        let (left, top, width, height) = self.area()?;
        let half = f64::from(SIZE) / 2.0;
        let place = ConfigureWindowAux::new().x((left + x * width - half) as i32).y((top + y * height - half) as i32).stack_mode(StackMode::ABOVE);
        self.connection.configure_window(self.window, &place)?;
        let ring = Arc { x: 1, y: 1, width: SIZE - 3, height: SIZE - 3, angle1: 0, angle2: FULL_CIRCLE };
        self.connection.poly_arc(self.window, self.pen, &[ring])?;
        self.connection.sync()?;
        Ok(())
    }
}
