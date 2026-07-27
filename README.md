# xwmborders

Draws rounded borders around **every** visible window on X11 — the focused one
brighter than the rest.

For window managers that leave decoration to a compositor. picom's
`corner-radius` rounds the window geometry, which clips the corners off whatever
square border the WM drew underneath, so you get a border along the flat edges
that vanishes at each corner. The fix is to draw the borders yourself, above
everything, in an input-transparent overlay.

Replaces [xborder](https://github.com/deter0/xborder), which borders only the
focused window and carries GTK + libwnck (~50 MB RSS) to do it. This idles at
~3 MB and 0% CPU.

Nothing here is i3-specific — it reads `_NET_CLIENT_LIST`, `_NET_ACTIVE_WINDOW`
and `_NET_WM_STATE`, so any EWMH-compliant WM works.

## Usage

    xwmborders [--width PX] [--radius PX] [--active #RRGGBBAA]
               [--inactive #RRGGBBAA] [--mode inside|center|outside]
               [--draw-alone]

`--radius` should match your compositor's. `--draw-alone` also borders a window
that is the only one on its monitor; off by default, to match `smart_gaps on`.

Build with `cargo build --release`; the binary is self-contained apart from libc.

Start it from your WM's autostart — in i3:

    exec_always --no-startup-id xwmborders --radius 20 --active "#FFFFFFCC"

## Requirements

A compositor must be running — the overlay needs a 32-bit ARGB visual, and
without one the program exits saying so.

The compositor must also leave the overlay alone. In `picom.conf`:

    {
      match = "class_g = 'xwmborders'";
      corner-radius = 0;
      opacity = 1;
    }

Without this an `opacity` rule matching unfocused windows will dim every border
(the overlay is never focused), and `corner-radius` will round the overlay
itself, clipping the borders of windows near the screen corners.

## How it works

A screen-sized, override-redirect, 32-bit ARGB window sits above everything with
an empty input region, so clicks pass through. On each relevant X event it
re-reads the window list and strokes a rounded rectangle per window.

Two things are worth knowing if you change it:

- **Damage is deliberately small.** Rather than clearing the whole overlay, it
  repaints only the regions a border can occupy: a thin strip along each side
  plus a square at each corner. Dragging a window then damages a few thousand
  pixels instead of the whole screen, so the compositor doesn't recomposite
  everything each frame. The corner squares matter — a rounded corner's arc
  sweeps diagonally across a `radius`-sized region, far outside a strip only as
  thick as the border. Omitting them leaves the corners unpainted.
- **Every border is re-stroked into each dirty region**, not just the one that
  changed. Regions are uploaded whole and would otherwise erase a neighbouring
  window's border where the two overlap.
