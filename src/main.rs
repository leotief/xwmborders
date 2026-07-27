//! xwmborders — draws rounded borders around every visible window.
//!
//! X11 window managers that leave decoration to a compositor (i3, bspwm, dwm,
//! openbox …) end up with square borders that picom's `corner-radius` clips at
//! the corners. The usual fix is to draw the borders yourself, in an overlay
//! stacked above everything: a screen-sized, input-transparent, override-redirect
//! ARGB window. That is what this is.
//!
//! Unlike xborders it borders *all* windows, the focused one in its own colour,
//! and it repaints only the thin bands the borders actually occupy — a window
//! drag damages a few thousand pixels instead of the whole screen, which keeps
//! the compositor from recompositing everything each frame.
//!
//! Everything it needs comes from EWMH, so it is not tied to any one WM.

use std::error::Error;

use tiny_skia::{Paint, PathBuilder, Pixmap, Stroke, Transform};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, GetPropertyReply, ImageFormat,
    ImageOrder, MapState, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WM_NAME,
        UTF8_STRING,
        WM_WINDOW_ROLE,
    }
}

// ---------------------------------------------------------------- config

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Inside,
    Center,
    Outside,
}

#[derive(Clone, Copy)]
struct Rgba {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

struct Config {
    width: f32,
    radius: f32,
    active: Rgba,
    inactive: Rgba,
    mode: Mode,
    /// Border a window that is the only one on its monitor. Off by default:
    /// with i3's `smart_gaps on` a lone window sits flush against the screen
    /// edge, and a border there is a line pinned to the edge of the display.
    draw_alone: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            width: 1.0,
            radius: 20.0,
            active: Rgba { r: 255, g: 255, b: 255, a: 0xCC },
            inactive: Rgba { r: 255, g: 255, b: 255, a: 0x33 },
            mode: Mode::Inside,
            draw_alone: false,
        }
    }
}

fn parse_rgba(s: &str) -> Result<Rgba, String> {
    let h = s.strip_prefix('#').unwrap_or(s);
    let byte = |i: usize| {
        u8::from_str_radix(&h[i..i + 2], 16).map_err(|_| format!("`{s}` is not a hex colour"))
    };
    match h.len() {
        6 => Ok(Rgba { r: byte(0)?, g: byte(2)?, b: byte(4)?, a: 0xFF }),
        8 => Ok(Rgba { r: byte(0)?, g: byte(2)?, b: byte(4)?, a: byte(6)? }),
        _ => Err(format!("`{s}` must be #RRGGBB or #RRGGBBAA")),
    }
}

const USAGE: &str = "\
xwmborders — rounded borders around every window

USAGE:
    xwmborders [OPTIONS]

OPTIONS:
    --width <PX>          Border thickness (default 1)
    --radius <PX>         Corner radius; match your compositor's (default 20)
    --active <#RRGGBBAA>  Focused window's colour (default #FFFFFFCC)
    --inactive <#RRGGBBAA>  Every other window's colour (default #FFFFFF33)
    --mode <MODE>         inside | center | outside — where the border sits
                          relative to the window edge (default inside)
    --draw-alone          Also border a window that is alone on its monitor.
                          Off by default, to match `smart_gaps on`.
    -h, --help            Show this help
";

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--width" => cfg.width = value()?.parse().map_err(|_| "bad --width")?,
            "--radius" => cfg.radius = value()?.parse().map_err(|_| "bad --radius")?,
            "--active" => cfg.active = parse_rgba(&value()?)?,
            "--inactive" => cfg.inactive = parse_rgba(&value()?)?,
            "--mode" => {
                cfg.mode = match value()?.as_str() {
                    "inside" => Mode::Inside,
                    "center" => Mode::Center,
                    "outside" => Mode::Outside,
                    other => return Err(format!("unknown mode `{other}`")),
                }
            }
            "--draw-alone" => cfg.draw_alone = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    Ok(cfg)
}

// ---------------------------------------------------------------- geometry

/// A border to draw, in root coordinates. These are the *path* coordinates —
/// the stroke straddles them, extending `width / 2` to either side.
#[derive(Clone, Copy, PartialEq)]
struct Border {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    active: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn clamp(self, sw: i32, sh: i32) -> Option<Rect> {
        let x0 = self.x.max(0);
        let y0 = self.y.max(0);
        let x1 = (self.x + self.w).min(sw);
        let y1 = (self.y + self.h).min(sh);
        (x1 > x0 && y1 > y0).then_some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }
}

/// Every region the stroke of `b` can touch: a thin strip along each side, plus
/// a square at each corner. Repainting these instead of the border's whole
/// bounding box is what keeps damage — and so the compositor's work —
/// proportional to the border rather than to the window.
///
/// The corner squares are not optional. A rounded corner's arc sweeps diagonally
/// across a `radius`-sized region, so at 45° the stroke sits `0.29 * radius` away
/// from the window edge — well outside a strip only as thick as the border.
fn bands(b: &Border, width: f32, radius: f32) -> Vec<Rect> {
    // One pixel of slack on each side for antialiasing.
    let pad = width / 2.0 + 1.0;
    let t = (width + 2.0 * pad).ceil() as i32;
    let x = (b.x - pad).floor() as i32;
    let y = (b.y - pad).floor() as i32;
    let w = (b.w + 2.0 * pad).ceil() as i32;
    let h = (b.h + 2.0 * pad).ceil() as i32;

    // How far in from the corner the arc reaches, clamped like the path itself.
    let r = radius.min(b.w / 2.0).min(b.h / 2.0).max(0.0);
    let c = (r + pad).ceil() as i32 + 1;

    // Too small for the strips and squares to be worth separating.
    if w <= 2 * c || h <= 2 * c {
        return vec![Rect { x, y, w, h }];
    }
    vec![
        // Sides.
        Rect { x, y, w, h: t },
        Rect { x, y: y + h - t, w, h: t },
        Rect { x, y, w: t, h },
        Rect { x: x + w - t, y, w: t, h },
        // Corners.
        Rect { x, y, w: c, h: c },
        Rect { x: x + w - c, y, w: c, h: c },
        Rect { x, y: y + h - c, w: c, h: c },
        Rect { x: x + w - c, y: y + h - c, w: c, h: c },
    ]
}

fn rounded_rect_path(b: &Border, radius: f32) -> Option<tiny_skia::Path> {
    let (x, y, w, h) = (b.x, b.y, b.w, b.h);
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    if r <= 0.0 {
        pb.push_rect(tiny_skia::Rect::from_xywh(x, y, w, h)?);
        return pb.finish();
    }
    // Circular arcs as cubics; 0.5523 is the standard control-point ratio.
    let k = r * 0.552_284_75;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

// ---------------------------------------------------------------- the overlay

struct App {
    conn: RustConnection,
    root: Window,
    win: Window,
    gc: u32,
    atoms: Atoms,
    cfg: Config,
    sw: i32,
    sh: i32,
    lsb_first: bool,
    prev: Vec<Border>,
}

impl App {
    fn new(cfg: Config) -> Result<Self, Box<dyn Error>> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let (sw, sh) = (screen.width_in_pixels as i32, screen.height_in_pixels as i32);
        let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;

        // A 32-bit TrueColor visual is what makes the overlay translucent; it is
        // also why the compositor is a hard requirement.
        let visual = screen
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .and_then(|d| d.visuals.first())
            .ok_or("no 32-bit visual — is a compositor running?")?
            .visual_id;

        let atoms = Atoms::new(&conn)?.reply()?;
        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)?;

        let win = conn.generate_id()?;
        conn.create_window(
            32,
            win,
            root,
            0,
            0,
            sw as u16,
            sh as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                // Transparent background: ClearArea then erases borders for us.
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap)
                // The WM must not manage, focus, or tile this window.
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE),
        )?;

        // Click-through: an empty input region means pointer events fall to
        // whatever is underneath.
        conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?;

        // Identification, so compositor rules can single the overlay out.
        conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"xwmborders\0xwmborders\0",
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"xwmborders",
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            b"xwmborders",
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms.WM_WINDOW_ROLE,
            AtomEnum::STRING,
            b"xwmborders",
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[atoms._NET_WM_WINDOW_TYPE_NOTIFICATION],
        )?;

        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &CreateGCAux::new())?;

        conn.map_window(win)?;

        // SubstructureNotify on the root reports map/unmap/move/restack for every
        // top-level, which in a reparenting WM means every frame. Property changes
        // cover focus and the client list.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::PROPERTY_CHANGE
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        )?;
        conn.flush()?;

        Ok(App { conn, root, win, gc, atoms, cfg, sw, sh, lsb_first, prev: Vec::new() })
    }

    fn prop32(&self, win: Window, prop: u32) -> Vec<u32> {
        self.conn
            .get_property(false, win, prop, AtomEnum::ANY, 0, u32::MAX)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// Monitor rectangles, so "alone on a workspace" can be judged per screen —
    /// on a multi-monitor setup each monitor shows its own workspace.
    fn monitors(&self) -> Vec<Rect> {
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .map(|m| Rect {
                        x: m.x as i32,
                        y: m.y as i32,
                        w: m.width as i32,
                        h: m.height as i32,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // RandR is optional; one big screen is a fine fallback.
        if monitors.is_empty() {
            vec![Rect { x: 0, y: 0, w: self.sw, h: self.sh }]
        } else {
            monitors
        }
    }

    /// Every window that should get a border, in draw order (focused last, so it
    /// wins any overlap).
    fn collect(&self) -> Vec<Border> {
        let clients = self.prop32(self.root, self.atoms._NET_CLIENT_LIST);
        let active = self.prop32(self.root, self.atoms._NET_ACTIVE_WINDOW).first().copied();

        // Pipeline every request for every window and gather the replies after,
        // so the cost is one round trip rather than one per request. Windows can
        // die between the client list and the reply; those just drop out.
        let pending: Vec<_> = clients
            .iter()
            .filter_map(|&w| {
                let prop = |atom| {
                    self.conn.get_property(false, w, atom, AtomEnum::ANY, 0, u32::MAX).ok()
                };
                Some((
                    w,
                    self.conn.get_window_attributes(w).ok()?,
                    self.conn.get_geometry(w).ok()?,
                    self.conn.translate_coordinates(w, self.root, 0, 0).ok()?,
                    prop(self.atoms._NET_WM_STATE)?,
                    prop(self.atoms._NET_WM_WINDOW_TYPE)?,
                ))
            })
            .collect();

        let mut out = Vec::new();
        for (win, attrs, geom, coords, state, types) in pending {
            let (Ok(attrs), Ok(geom), Ok(coords)) = (attrs.reply(), geom.reply(), coords.reply())
            else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE || attrs.override_redirect {
                continue;
            }
            let atoms_of = |c: x11rb::cookie::Cookie<'_, RustConnection, GetPropertyReply>| {
                c.reply()
                    .ok()
                    .and_then(|r| r.value32().map(|v| v.collect::<Vec<u32>>()))
                    .unwrap_or_default()
            };
            let state = atoms_of(state);
            // A fullscreen window has no visible edge to trace, and a hidden one
            // (a tabbed/stacked sibling) is not on screen at all.
            if state.contains(&self.atoms._NET_WM_STATE_FULLSCREEN)
                || state.contains(&self.atoms._NET_WM_STATE_HIDDEN)
            {
                continue;
            }
            let types = atoms_of(types);
            if types.contains(&self.atoms._NET_WM_WINDOW_TYPE_DOCK)
                || types.contains(&self.atoms._NET_WM_WINDOW_TYPE_DESKTOP)
            {
                continue;
            }
            if geom.width == 0 || geom.height == 0 {
                continue;
            }

            // Shift the path so the stroke lands where the mode asks: centred on
            // the window edge, or fully inside/outside it.
            let inset = match self.cfg.mode {
                Mode::Inside => self.cfg.width / 2.0,
                Mode::Center => 0.0,
                Mode::Outside => -self.cfg.width / 2.0,
            };
            out.push(Border {
                x: coords.dst_x as f32 + inset,
                y: coords.dst_y as f32 + inset,
                w: geom.width as f32 - 2.0 * inset,
                h: geom.height as f32 - 2.0 * inset,
                active: Some(win) == active,
            });
        }

        // "Alone" is judged per monitor, not per screen: each monitor shows its
        // own workspace, so one window here and one there means both are alone.
        if !self.cfg.draw_alone {
            let monitors = self.monitors();
            let monitor_of = |b: &Border| {
                let (cx, cy) = (b.x + b.w / 2.0, b.y + b.h / 2.0);
                monitors.iter().position(|m| {
                    cx >= m.x as f32
                        && cx < (m.x + m.w) as f32
                        && cy >= m.y as f32
                        && cy < (m.y + m.h) as f32
                })
            };
            // One extra bucket for windows whose centre is off every monitor.
            let mut counts = vec![0usize; monitors.len() + 1];
            let bucket = |b: &Border| monitor_of(b).unwrap_or(monitors.len());
            for b in &out {
                counts[bucket(b)] += 1;
            }
            out.retain(|b| counts[bucket(b)] > 1);
        }

        out.sort_by_key(|b| b.active);
        out
    }

    /// Repaint `dirty`. Every border is re-stroked into each dirty band rather
    /// than only the one that changed, so overlapping borders survive: the band
    /// is uploaded whole and would otherwise erase its neighbours.
    fn paint(&mut self, borders: &[Border], dirty: &[Rect]) -> Result<(), Box<dyn Error>> {
        let stroke = Stroke { width: self.cfg.width, ..Default::default() };
        for rect in dirty {
            let Some(rect) = rect.clamp(self.sw, self.sh) else { continue };
            let Some(mut pixmap) = Pixmap::new(rect.w as u32, rect.h as u32) else { continue };
            let shift = Transform::from_translate(-rect.x as f32, -rect.y as f32);

            for b in borders {
                let Some(path) = rounded_rect_path(b, self.cfg.radius) else { continue };
                let c = if b.active { self.cfg.active } else { self.cfg.inactive };
                let mut paint = Paint::default();
                paint.set_color(tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a));
                paint.anti_alias = true;
                pixmap.stroke_path(&path, &paint, &stroke, shift, None);
            }

            // tiny-skia gives premultiplied RGBA, which is what a compositor
            // wants; X wants the channels in the visual's order.
            let mut data = pixmap.take();
            for px in data.chunks_exact_mut(4) {
                px.swap(0, 2); // RGBA -> BGRA
                if !self.lsb_first {
                    px.reverse(); // BGRA -> ARGB for a big-endian server
                }
            }
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.win,
                self.gc,
                rect.w as u16,
                rect.h as u16,
                rect.x as i16,
                rect.y as i16,
                0,
                32,
                &data,
            )?;
        }
        Ok(())
    }

    fn frame(&mut self, full: bool) -> Result<(), Box<dyn Error>> {
        let borders = self.collect();
        if !full && borders == self.prev {
            return Ok(());
        }

        let dirty: Vec<Rect> = if full {
            self.conn.clear_area(false, self.win, 0, 0, self.sw as u16, self.sh as u16)?;
            borders.iter().flat_map(|b| bands(b, self.cfg.width, self.cfg.radius)).collect()
        } else {
            // Bands of what changed, on both sides of the transition: the old
            // position has to be erased, the new one drawn.
            let changed_old = self.prev.iter().filter(|b| !borders.contains(b));
            let changed_new = borders.iter().filter(|b| !self.prev.contains(b));
            let changed: Vec<Rect> =
                changed_old.chain(changed_new).flat_map(|b| bands(b, self.cfg.width, self.cfg.radius)).collect();
            for r in &changed {
                if let Some(r) = r.clamp(self.sw, self.sh) {
                    self.conn.clear_area(
                        false,
                        self.win,
                        r.x as i16,
                        r.y as i16,
                        r.w as u16,
                        r.h as u16,
                    )?;
                }
            }
            changed
        };

        self.paint(&borders, &dirty)?;
        self.conn.flush()?;
        self.prev = borders;
        Ok(())
    }

    /// Keep the overlay above everything. An override-redirect window is outside
    /// the WM's stacking policy, so anything newly mapped or restacked lands on
    /// top of it until we raise ourselves back.
    fn ensure_on_top(&self) -> Result<(), Box<dyn Error>> {
        let tree = self.conn.query_tree(self.root)?.reply()?;
        if tree.children.last() != Some(&self.win) {
            self.conn
                .configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
            self.conn.flush()?;
        }
        Ok(())
    }

    fn run(&mut self) -> Result<(), Box<dyn Error>> {
        self.frame(true)?;
        loop {
            let mut redraw = false;
            let mut full = false;
            let mut restack = false;

            // Block for one event, then drain whatever else is queued: a window
            // drag arrives as a burst of ConfigureNotify, and collapsing the burst
            // into a single repaint is most of what keeps this cheap.
            let mut event = Some(self.conn.wait_for_event()?);
            while let Some(ev) = event.take() {
                match ev {
                    Event::Expose(e) if e.window == self.win => {
                        redraw = true;
                        full = true;
                    }
                    Event::ConfigureNotify(e) if e.window == self.root => {
                        // Screen resized (a monitor came or went).
                        self.sw = e.width as i32;
                        self.sh = e.height as i32;
                        self.conn.configure_window(
                            self.win,
                            &ConfigureWindowAux::new()
                                .width(e.width as u32)
                                .height(e.height as u32),
                        )?;
                        redraw = true;
                        full = true;
                    }
                    Event::ConfigureNotify(e) if e.window != self.win => {
                        redraw = true;
                        restack = true;
                    }
                    Event::MapNotify(e) if e.window != self.win => {
                        redraw = true;
                        restack = true;
                    }
                    Event::UnmapNotify(e) if e.window != self.win => redraw = true,
                    Event::DestroyNotify(e) if e.window != self.win => redraw = true,
                    Event::PropertyNotify(e) if e.window == self.root => {
                        if e.atom == self.atoms._NET_CLIENT_LIST {
                            redraw = true;
                            restack = true;
                        } else if e.atom == self.atoms._NET_ACTIVE_WINDOW
                            || e.atom == self.atoms._NET_CURRENT_DESKTOP
                        {
                            redraw = true;
                        }
                    }
                    _ => {}
                }
                event = self.conn.poll_for_event()?;
            }

            if restack {
                self.ensure_on_top()?;
            }
            if redraw {
                self.frame(full)?;
            }
        }
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("xwmborders: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    match App::new(cfg).and_then(|mut app| app.run()) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("xwmborders: {e}");
            std::process::exit(1);
        }
    }
}
