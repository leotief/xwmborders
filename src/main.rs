//! xwmborders — rounded borders around every visible window.
//!
//! A screen-sized, input-transparent, override-redirect ARGB overlay stacked
//! above everything, on which a rounded rectangle is stroked per window. Exists
//! because picom's `corner-radius` clips the square borders a WM draws. Reads
//! only EWMH, so it is not tied to any one WM.

use std::error::Error;

use tiny_skia::{BlendMode, Color, Paint, PathBuilder, Pixmap, Stroke, Transform};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, GetPropertyReply, ImageFormat,
    ImageOrder, MapState, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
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

struct Config {
    width: f32,
    radius: f32,
    active: Color,
    inactive: Color,
    mode: Mode,
    draw_alone: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            width: 2.0,
            radius: 20.0,
            active: Color::from_rgba8(255, 255, 255, 0xCC),
            inactive: Color::from_rgba8(255, 255, 255, 0x33),
            mode: Mode::Inside,
            draw_alone: false,
        }
    }
}

fn parse_color(s: &str) -> Result<Color, String> {
    let h = s.strip_prefix('#').unwrap_or(s);
    let byte = |i: usize| {
        h.get(i..i + 2)
            .and_then(|b| u8::from_str_radix(b, 16).ok())
            .ok_or_else(|| format!("`{s}` is not a hex colour"))
    };
    match h.len() {
        6 => Ok(Color::from_rgba8(byte(0)?, byte(2)?, byte(4)?, 0xFF)),
        8 => Ok(Color::from_rgba8(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
        _ => Err(format!("`{s}` must be #RRGGBB or #RRGGBBAA")),
    }
}

const USAGE: &str = "\
xwmborders — rounded borders around every window

USAGE:
    xwmborders [OPTIONS]

OPTIONS:
    --width <PX>            Border thickness (default 1)
    --radius <PX>           Corner radius; match your compositor's (default 20)
    --active <#RRGGBBAA>    Focused window's colour (default #FFFFFFCC)
    --inactive <#RRGGBBAA>  Every other window's colour (default #FFFFFF33)
    --mode <MODE>           inside | center | outside — where the border sits
                            relative to the window edge (default inside)
    --draw-alone            Also border a window alone on its monitor.
                            Off by default, to match `smart_gaps on`.
    -h, --help              Show this help

Needs a running compositor, which must be told to leave the overlay alone —
in picom.conf, exempt `class_g = 'xwmborders'` from corner-radius and opacity.
";

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--width" => cfg.width = value()?.parse().map_err(|_| "bad --width")?,
            "--radius" => cfg.radius = value()?.parse().map_err(|_| "bad --radius")?,
            "--active" => cfg.active = parse_color(&value()?)?,
            "--inactive" => cfg.inactive = parse_color(&value()?)?,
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

/// A border in root coordinates. These are the *path* coordinates — the stroke
/// straddles them, extending `width / 2` to either side. `radius` is likewise
/// the radius of that centreline, rather than the window's outer-corner radius.
#[derive(Clone, Copy, PartialEq)]
struct Border {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    /// The client's unadjusted rectangle. Higher windows erase lower borders
    /// from this area, even if the client itself is translucent.
    window: Rect,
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
        (x1 > x0 && y1 > y0).then_some(Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }

    fn contains_point(self, x: f32, y: f32) -> bool {
        x >= self.x as f32
            && x < (self.x + self.w) as f32
            && y >= self.y as f32
            && y < (self.y + self.h) as f32
    }

    fn intersection(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        (x1 > x0 && y1 > y0).then_some(Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }
}

/// Every region the stroke of `b` can touch: a thin strip per side plus a square
/// per corner. Repainting these instead of the whole bounding box is what keeps
/// damage — and so the compositor's work — proportional to the border.
///
/// The corner squares are not optional: a rounded corner's arc sweeps diagonally
/// to `0.29 * radius` from the window edge, far outside a strip only as thick as
/// the border.
fn bands(b: &Border, width: f32) -> Vec<Rect> {
    let pad = width / 2.0 + 1.0; // a pixel of slack for antialiasing
    let t = (width + 2.0 * pad).ceil() as i32;
    let x = (b.x - pad).floor() as i32;
    let y = (b.y - pad).floor() as i32;
    let w = (b.w + 2.0 * pad).ceil() as i32;
    let h = (b.h + 2.0 * pad).ceil() as i32;

    let r = b.radius.min(b.w / 2.0).min(b.h / 2.0).max(0.0);
    let c = (r + pad).ceil() as i32 + 1;

    // Too small to be worth splitting up.
    if w <= 2 * c || h <= 2 * c {
        return vec![Rect { x, y, w, h }];
    }
    vec![
        Rect { x, y, w, h: t },
        Rect {
            x,
            y: y + h - t,
            w,
            h: t,
        },
        Rect { x, y, w: t, h },
        Rect {
            x: x + w - t,
            y,
            w: t,
            h,
        },
        Rect { x, y, w: c, h: c },
        Rect {
            x: x + w - c,
            y,
            w: c,
            h: c,
        },
        Rect {
            x,
            y: y + h - c,
            w: c,
            h: c,
        },
        Rect {
            x: x + w - c,
            y: y + h - c,
            w: c,
            h: c,
        },
    ]
}

fn rounded_rect_path(b: &Border) -> Option<tiny_skia::Path> {
    let (x, y, w, h) = (b.x, b.y, b.w, b.h);
    let r = b.radius.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    if r <= 0.0 {
        pb.push_rect(tiny_skia::Rect::from_xywh(x, y, w, h)?);
        return pb.finish();
    }
    let k = r * 0.552_284_8; // circular arcs as cubics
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

/// Build the stroke centreline for a window whose visible outer edge has the
/// supplied rectangle and corner radius.
fn border_for_window(window: Border, mode: Mode, width: f32) -> Border {
    let inset = match mode {
        Mode::Inside => width / 2.0,
        Mode::Center => 0.0,
        Mode::Outside => -width / 2.0,
    };
    Border {
        x: window.x + inset,
        y: window.y + inset,
        w: window.w - 2.0 * inset,
        h: window.h - 2.0 * inset,
        // A rounded stroke grows its radius by half its width on its outside.
        // Therefore the centreline must be moved by the same amount as its box.
        radius: (window.radius - inset).max(0.0),
        window: window.window,
        active: window.active,
    }
}

/// Regions where a lower border lies beneath a higher client. They must be
/// repainted as transparent so the overlay does not show through translucent
/// floating windows.
fn occlusion_damage(borders: &[Border], width: f32) -> Vec<Rect> {
    let mut damage = Vec::new();
    for (index, lower) in borders.iter().enumerate() {
        let lower_bands = bands(lower, width);
        for upper in &borders[index + 1..] {
            damage.extend(
                lower_bands
                    .iter()
                    .filter_map(|band| band.intersection(upper.window)),
            );
        }
    }
    damage
}

// ---------------------------------------------------------------- the overlay

type PropCookie<'a> = x11rb::cookie::Cookie<'a, RustConnection, GetPropertyReply>;

fn atoms_of(cookie: PropCookie<'_>) -> Vec<u32> {
    cookie
        .reply()
        .ok()
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}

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
        let (sw, sh) = (
            screen.width_in_pixels as i32,
            screen.height_in_pixels as i32,
        );
        let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;

        // The 32-bit visual is what makes the overlay translucent, and is why a
        // compositor is a hard requirement.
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
                // Transparent background, so ClearArea erases borders for us.
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap)
                // The WM must not manage, focus, or tile this window.
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE),
        )?;

        // Click-through: an empty input region drops pointer events through.
        conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?;

        // Identification, so compositor rules can single the overlay out.
        let props: [(Atom, Atom, &[u8]); 4] = [
            (
                AtomEnum::WM_CLASS.into(),
                AtomEnum::STRING.into(),
                b"xwmborders\0xwmborders\0",
            ),
            (
                AtomEnum::WM_NAME.into(),
                AtomEnum::STRING.into(),
                b"xwmborders",
            ),
            (atoms._NET_WM_NAME, atoms.UTF8_STRING, b"xwmborders"),
            (atoms.WM_WINDOW_ROLE, AtomEnum::STRING.into(), b"xwmborders"),
        ];
        for (prop, ty, value) in props {
            conn.change_property8(PropMode::REPLACE, win, prop, ty, value)?;
        }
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
        // top-level; property changes cover focus and the client list.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::PROPERTY_CHANGE
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        )?;
        conn.flush()?;

        Ok(App {
            conn,
            root,
            win,
            gc,
            atoms,
            cfg,
            sw,
            sh,
            lsb_first,
            prev: Vec::new(),
        })
    }

    fn prop32(&self, win: Window, prop: Atom) -> Vec<u32> {
        match self
            .conn
            .get_property(false, win, prop, AtomEnum::ANY, 0, u32::MAX)
        {
            Ok(cookie) => atoms_of(cookie),
            Err(_) => Vec::new(),
        }
    }

    /// Monitor rectangles. RandR is optional; one big screen is a fine fallback.
    fn monitors(&self) -> Vec<Rect> {
        self.conn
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
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| {
                vec![Rect {
                    x: 0,
                    y: 0,
                    w: self.sw,
                    h: self.sh,
                }]
            })
    }

    /// Every window that should get a border, from bottom to top of the client
    /// stack, so higher clients can hide borders below them.
    fn collect(&self) -> Vec<Border> {
        let clients = self.prop32(self.root, self.atoms._NET_CLIENT_LIST);
        // EWMH specifies this list from bottom to top. That is the order in
        // which we have to paint so a higher client can mask borders below it.
        let stacking = self.prop32(self.root, self.atoms._NET_CLIENT_LIST_STACKING);
        let active = self
            .prop32(self.root, self.atoms._NET_ACTIVE_WINDOW)
            .first()
            .copied();

        // Send every request for every window before reading any reply, so this
        // costs one round trip rather than one per window. Windows can die in
        // between; those simply drop out.
        let pending: Vec<_> = clients
            .iter()
            .filter_map(|&w| {
                let prop = |atom| {
                    self.conn
                        .get_property(false, w, atom, AtomEnum::ANY, 0, u32::MAX)
                        .ok()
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
            // Fullscreen has no visible edge to trace; hidden (a tabbed or stacked
            // sibling) is not on screen at all.
            let state = atoms_of(state);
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

            out.push((
                win,
                border_for_window(
                    Border {
                        x: coords.dst_x as f32,
                        y: coords.dst_y as f32,
                        w: geom.width as f32,
                        h: geom.height as f32,
                        radius: self.cfg.radius,
                        window: Rect {
                            x: coords.dst_x as i32,
                            y: coords.dst_y as i32,
                            w: geom.width as i32,
                            h: geom.height as i32,
                        },
                        active: Some(win) == active,
                    },
                    self.cfg.mode,
                    self.cfg.width,
                ),
            ));
        }

        // "Alone" is judged per monitor, not per screen: each monitor shows its
        // own workspace, so one window here and one there means both are alone.
        if !self.cfg.draw_alone {
            let monitors = self.monitors();
            // One extra bucket for windows whose centre is off every monitor.
            let bucket = |(_, b): &(Window, Border)| {
                monitors
                    .iter()
                    .position(|m| m.contains_point(b.x + b.w / 2.0, b.y + b.h / 2.0))
                    .unwrap_or(monitors.len())
            };
            let mut counts = vec![0usize; monitors.len() + 1];
            for b in &out {
                counts[bucket(b)] += 1;
            }
            out.retain(|b| counts[bucket(b)] > 1);
        }

        out.sort_by_key(|(win, _)| {
            stacking
                .iter()
                .position(|stacked| stacked == win)
                .unwrap_or(usize::MAX)
        });
        out.into_iter().map(|(_, border)| border).collect()
    }

    /// Repaint `dirty`. Every border is re-stroked into each band, not just the
    /// one that changed: bands are uploaded whole and would otherwise erase an
    /// overlapping neighbour's border.
    fn paint(&mut self, borders: &[Border], dirty: &[Rect]) -> Result<(), Box<dyn Error>> {
        let stroke = Stroke {
            width: self.cfg.width,
            ..Default::default()
        };
        let paint_for = |active: bool| Paint {
            shader: tiny_skia::Shader::SolidColor(if active {
                self.cfg.active
            } else {
                self.cfg.inactive
            }),
            anti_alias: true,
            ..Default::default()
        };
        let (active_paint, inactive_paint) = (paint_for(true), paint_for(false));
        let clear_paint = Paint {
            shader: tiny_skia::Shader::SolidColor(Color::from_rgba8(0, 0, 0, 0)),
            blend_mode: BlendMode::Source,
            anti_alias: false,
            ..Default::default()
        };

        for rect in dirty {
            let Some(rect) = rect.clamp(self.sw, self.sh) else {
                continue;
            };
            let Some(mut pixmap) = Pixmap::new(rect.w as u32, rect.h as u32) else {
                continue;
            };
            let shift = Transform::from_translate(-rect.x as f32, -rect.y as f32);

            for b in borders {
                // The overlay lives above normal windows. Clear any lower
                // border where this client sits before drawing this client's
                // own border, so transparent floating windows cannot reveal
                // borders belonging to tiled windows underneath them.
                if let Some(cover) = b.window.intersection(rect) {
                    if let Some(cover) = tiny_skia::Rect::from_xywh(
                        (cover.x - rect.x) as f32,
                        (cover.y - rect.y) as f32,
                        cover.w as f32,
                        cover.h as f32,
                    ) {
                        pixmap.fill_rect(cover, &clear_paint, Transform::identity(), None);
                    }
                }
                let Some(path) = rounded_rect_path(b) else {
                    continue;
                };
                let paint = if b.active {
                    &active_paint
                } else {
                    &inactive_paint
                };
                pixmap.stroke_path(&path, paint, &stroke, shift, None);
            }

            // tiny-skia gives premultiplied RGBA; X wants the visual's order.
            let mut data = pixmap.take();
            for px in data.chunks_exact_mut(4) {
                px.swap(0, 2); // RGBA -> BGRA
                if !self.lsb_first {
                    px.reverse(); // BGRA -> ARGB, big-endian server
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
            self.conn
                .clear_area(false, self.win, 0, 0, self.sw as u16, self.sh as u16)?;
            let mut dirty: Vec<_> = borders
                .iter()
                .flat_map(|b| bands(b, self.cfg.width))
                .collect();
            dirty.extend(occlusion_damage(&borders, self.cfg.width));
            dirty
        } else {
            // Both sides of the transition: the old position has to be erased,
            // the new one drawn.
            let changed: Vec<Rect> = self
                .prev
                .iter()
                .filter(|b| !borders.contains(b))
                .chain(borders.iter().filter(|b| !self.prev.contains(b)))
                .flat_map(|b| bands(b, self.cfg.width))
                .collect();
            for r in changed.iter().filter_map(|r| r.clamp(self.sw, self.sh)) {
                self.conn.clear_area(
                    false, self.win, r.x as i16, r.y as i16, r.w as u16, r.h as u16,
                )?;
            }
            let mut dirty = changed;
            dirty.extend(occlusion_damage(&self.prev, self.cfg.width));
            dirty.extend(occlusion_damage(&borders, self.cfg.width));
            dirty
        };

        self.paint(&borders, &dirty)?;
        self.conn.flush()?;
        self.prev = borders;
        Ok(())
    }

    /// An override-redirect window is outside the WM's stacking policy, so
    /// anything newly mapped lands on top of it until we raise ourselves back —
    /// except popup overlays (rofi, dunst), which we stack just below so the
    /// borders don't shine through them.
    ///
    /// The whole stack is rechecked each time, not just what is above us: rofi
    /// maps before it is sized, so it looks too small to be a popup at
    /// MapNotify and nothing above us would remain to reconsider.
    fn ensure_on_top(&self) -> Result<(), Box<dyn Error>> {
        let tree = self.conn.query_tree(self.root)?.reply()?;
        // query_tree reports children bottom-to-top.
        let Some(idx) = tree.children.iter().position(|&w| w == self.win) else {
            return Ok(());
        };

        let aux = match self.lowest_popup(&tree.children)? {
            Some(w) => {
                let Some(target) = tree.children.iter().position(|&x| x == w) else {
                    return Ok(());
                };
                // Already directly beneath the popup stack.
                if idx + 1 == target {
                    return Ok(());
                }
                ConfigureWindowAux::new()
                    .sibling(w)
                    .stack_mode(StackMode::BELOW)
            }
            // Nothing to stay under, so the top is where we belong.
            None if idx + 1 == tree.children.len() => return Ok(()),
            None => ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        };
        self.conn.configure_window(self.win, &aux)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Lowest window we should stay under: a viewable, override-redirect
    /// overlay big enough to be a real popup. i3 frames and a second copy of
    /// ourselves are override-redirect too, so they are excluded by class; the
    /// size floor drops the tiny scratch windows toolkits leave around.
    fn lowest_popup(&self, children: &[Window]) -> Result<Option<Window>, Box<dyn Error>> {
        const MIN_POPUP: u16 = 100;

        let pending: Vec<_> = children
            .iter()
            .filter(|&&w| w != self.win)
            .filter_map(|&w| {
                Some((
                    w,
                    self.conn.get_window_attributes(w).ok()?,
                    self.conn.get_geometry(w).ok()?,
                    self.conn
                        .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, u32::MAX)
                        .ok()?,
                ))
            })
            .collect();

        let mut lowest = None;
        for (win, attrs, geom, class) in pending {
            let (Ok(attrs), Ok(geom), Ok(class)) = (attrs.reply(), geom.reply(), class.reply())
            else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE || !attrs.override_redirect {
                continue;
            }
            if geom.width < MIN_POPUP || geom.height < MIN_POPUP {
                continue;
            }
            // WM_CLASS is "instance\0class\0"; either half naming one is enough.
            if class
                .value
                .split(|&b| b == 0)
                .any(|s| s == b"i3-frame" || s == b"xwmborders")
            {
                continue;
            }
            lowest = Some(win);
            break;
        }
        Ok(lowest)
    }

    fn run(&mut self) -> Result<(), Box<dyn Error>> {
        self.frame(true)?;
        loop {
            let mut redraw = false;
            let mut full = false;
            let mut restack = false;

            // Block for one event, then drain the queue. A drag arrives as a burst
            // of ConfigureNotify, and collapsing it into one repaint is most of
            // what keeps this cheap.
            let mut event = Some(self.conn.wait_for_event()?);
            while let Some(ev) = event.take() {
                match ev {
                    Event::Expose(e) if e.window == self.win => {
                        redraw = true;
                        full = true;
                    }
                    // Screen resized — a monitor came or went.
                    Event::ConfigureNotify(e) if e.window == self.root => {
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
                        if e.atom == self.atoms._NET_CLIENT_LIST
                            || e.atom == self.atoms._NET_CLIENT_LIST_STACKING
                        {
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
    if let Err(e) = App::new(cfg).and_then(|mut app| app.run()) {
        eprintln!("xwmborders: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_keeps_the_window_corner_radius_on_the_correct_stroke_edge() {
        // A 4px stroke around a 20px window corner needs a 2px radius shift
        // whenever its centreline is shifted by 2px.
        let window = Border {
            x: 10.0,
            y: 20.0,
            w: 100.0,
            h: 80.0,
            radius: 20.0,
            window: Rect {
                x: 10,
                y: 20,
                w: 100,
                h: 80,
            },
            active: false,
        };
        let inside = border_for_window(window, Mode::Inside, 4.0);
        assert_eq!((inside.x, inside.w, inside.radius), (12.0, 96.0, 18.0));

        let centre = border_for_window(window, Mode::Center, 4.0);
        assert_eq!((centre.x, centre.w, centre.radius), (10.0, 100.0, 20.0));

        let outside = border_for_window(window, Mode::Outside, 4.0);
        assert_eq!((outside.x, outside.w, outside.radius), (8.0, 104.0, 22.0));
    }

    #[test]
    fn higher_client_marks_lower_border_underneath_it_dirty() {
        let lower = Border {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
            radius: 10.0,
            window: Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            active: false,
        };
        let upper = Border {
            window: Rect {
                x: 40,
                y: 0,
                w: 30,
                h: 40,
            },
            ..lower
        };

        let dirty = occlusion_damage(&[lower, upper], 4.0);
        assert!(!dirty.is_empty());
        assert!(dirty
            .iter()
            .all(|rect| upper.window.intersection(*rect) == Some(*rect)));
    }
}
