# xwmborders

Rounded borders around **every** window on X11, focused one brighter.

![Two adjacent windows, each with a rounded border following the compositor's
corner radius — the focused one on the right drawn bright, the unfocused one on
the left dim](borders.png)

If your WM draws borders and picom rounds your corners, the two fight: picom
clips the corners off the WM's square border, so you get edges that vanish at
every corner. This draws the borders itself, in an overlay above everything, so
they actually follow the rounding.

Not i3-specific — it just reads EWMH, so any compliant WM works.

## Install

**Download a binary** from the [releases page](https://github.com/leotief/xwmborders/releases).
It's static apart from libc, so there's nothing to install alongside it:

    chmod +x xwmborders
    mv xwmborders ~/.local/bin/

Make sure `~/.local/bin` is on your PATH — if it isn't, your WM won't find the
binary and nothing will happen when you start it.

**Or build it yourself** — needs a Rust toolchain, nothing else:

    git clone https://github.com/leotief/xwmborders
    cd xwmborders
    cargo install --path .

That builds in release mode and puts the binary in `~/.cargo/bin`, which is
already on your PATH if you installed Rust with rustup. Re-run it after pulling
changes — it copies the binary, it doesn't link to it.

## Usage

    xwmborders [OPTIONS]

| Option | Default | What it does |
| --- | --- | --- |
| `--width PX` | `2` | How thick the border is, in pixels. |
| `--radius PX` | `20` | How round the corners are. **Set this to your compositor's `corner-radius`** — if they disagree the border won't sit on the window edge. |
| `--active #RRGGBBAA` | `#FFFFFFCC` | Colour of the focused window's border. |
| `--inactive #RRGGBBAA` | `#FFFFFF33` | Colour of every other window's border. |
| `--mode MODE` | `inside` | Where the border sits relative to the window edge. |
| `--draw-alone` | off | Also border a window that's alone on its monitor. |
| `-h`, `--help` | | Print the options and exit. |

**`--mode`** takes one of three values, which matter more as `--width` grows:

- `inside` — the border sits fully inside the window, covering its outer pixels.
- `center` — the border straddles the window edge, half in and half out.
- `outside` — the border sits fully outside the window, in the gap around it.

Start it from your WM's autostart. In i3:

    exec_always --no-startup-id xwmborders

Append whatever flags you want to that line:

    exec_always --no-startup-id xwmborders --width 2 --radius 20 --active "#FFFFFFCC"

Or write a small wrapper if you prefer that.

## You need a compositor

The overlay needs a 32-bit ARGB visual, so without one it just exits and says
so. Your compositor also has to leave the overlay alone — in `picom.conf`:

    {
      match = "class_g = 'xwmborders'";
      corner-radius = 0;
      opacity = 1;
    }

Skip this and any unfocused-opacity rule dims every border at once (the overlay
is never focused), while `corner-radius` rounds the overlay itself and eats the
borders near your screen corners.

## How it works

There's one invisible window covering your whole screen, sitting on top of
everything else. Clicks pass straight through it, so you never notice it's
there. All the borders get drawn onto that one window.

Whenever something changes — you focus a window, move one, open or close one —
it asks X for the current list of windows and where they are, then draws a
rounded rectangle around each one.

The only clever part is that it doesn't redraw the whole screen each time. It
only repaints the narrow bands where a border actually is, so moving a window
touches a few thousand pixels instead of a few million. That keeps your
compositor from re-blending the entire screen on every frame of a drag.

Two things to know before you change it:

- **The corner patches aren't optional.** A rounded corner curves outward well
  past a thin strip along the edge, so if you only repaint the four sides the
  corners come out blank.
- **Every border is redrawn into every repainted band**, not just the one that
  moved. Bands get uploaded to X as whole rectangles, so a band that only
  contained one window's border would erase a neighbour's where they overlap.
