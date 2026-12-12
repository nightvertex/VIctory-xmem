"""GNOME Resources & Mission Center-inspired GTK4 + Cairo chart widgets.

All widgets automatically adapt to Libadwaita dark, light, and high-contrast
themes, use crisp half-pixel aligned gridlines, smooth overshoot-clamped
Catmull-Rom curves with vertical gradient fills, and interactive hover
crosshairs with tabular-numeral glass tooltips.
"""

from __future__ import annotations

import math
from collections.abc import Callable, Sequence
from dataclasses import dataclass

import cairo
import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
gi.require_version("Pango", "1.0")
gi.require_version("PangoCairo", "1.0")

from gi.repository import Adw, Gtk, Pango, PangoCairo

RGBA = tuple[float, float, float, float]
RGB = tuple[float, float, float]


# GNOME HIG / Resources / Mission Center palette (dark_rgb, light_rgb)
PALETTE: dict[str, tuple[RGB, RGB]] = {
    "blue": ((0.208, 0.518, 0.894), (0.110, 0.443, 0.847)),      # #3584e4 / #1c71d8
    "emerald": ((0.200, 0.820, 0.478), (0.149, 0.635, 0.412)),   # #33d17a / #26a269
    "orange": ((1.000, 0.471, 0.000), (0.902, 0.380, 0.000)),    # #ff7800 / #e66100
    "purple": ((0.753, 0.380, 0.796), (0.569, 0.255, 0.675)),    # #c061cb / #9141ac
    "cyan": ((0.208, 0.773, 0.898), (0.000, 0.592, 0.698)),      # #35c5e5 / #0097b2
    "yellow": ((0.961, 0.761, 0.067), (0.722, 0.525, 0.043)),    # #f5c211 / #b8860b
    "red": ((0.965, 0.380, 0.318), (0.753, 0.110, 0.157)),       # #f66151 / #c01c28
}


def _is_dark() -> bool:
    return bool(Adw.StyleManager.get_default().get_dark())


def palette_rgb(name: str, *, dark: bool | None = None) -> RGB:
    is_dark = _is_dark() if dark is None else dark
    pair = PALETTE.get(name, PALETTE["blue"])
    return pair[0] if is_dark else pair[1]


def _rounded_rect(cr: cairo.Context, x: float, y: float, w: float, h: float, r: float) -> None:
    r = max(0.0, min(r, w * 0.5, h * 0.5))
    cr.new_sub_path()
    cr.arc(x + w - r, y + r, r, -math.pi / 2.0, 0.0)
    cr.arc(x + w - r, y + h - r, r, 0.0, math.pi / 2.0)
    cr.arc(x + r, y + h - r, r, math.pi / 2.0, math.pi)
    cr.arc(x + r, y + r, r, math.pi, 3.0 * math.pi / 2.0)
    cr.close_path()


def _make_layout(
    cr: cairo.Context,
    text: str,
    *,
    size_pt: float = 9.0,
    bold: bool = False,
    monospace: bool = False,
) -> Pango.Layout:
    layout = PangoCairo.create_layout(cr)
    family = "monospace" if monospace else "sans-serif"
    weight = "Bold" if bold else "Normal"
    desc = Pango.FontDescription.from_string(f"{family} {weight} {size_pt:g}")
    layout.set_font_description(desc)
    attrs = Pango.AttrList()
    attrs.insert(Pango.attr_font_features_new("tnum=1"))
    layout.set_attributes(attrs)
    layout.set_text(text, -1)
    return layout


def _draw_text(
    cr: cairo.Context,
    text: str,
    x: float,
    y: float,
    *,
    rgba: RGBA,
    size_pt: float = 9.0,
    bold: bool = False,
    monospace: bool = False,
    align: str = "left",
    valign: str = "top",
) -> tuple[float, float]:
    layout = _make_layout(cr, text, size_pt=size_pt, bold=bold, monospace=monospace)
    ink_w, ink_h = layout.get_pixel_size()
    dx = x
    if align == "right":
        dx = x - ink_w
    elif align == "center":
        dx = x - ink_w / 2.0
    dy = y
    if valign == "center":
        dy = y - ink_h / 2.0
    elif valign == "bottom":
        dy = y - ink_h
    cr.set_source_rgba(*rgba)
    cr.move_to(dx, dy)
    PangoCairo.show_layout(cr, layout)
    return float(ink_w), float(ink_h)


def _trace_smooth_curve(
    cr: cairo.Context,
    pts: Sequence[tuple[float, float]],
    *,
    y_min_px: float,
    y_max_px: float,
    move_first: bool = True,
) -> None:
    """Trace an overshoot-clamped Catmull-Rom cubic spline through screen points."""
    n = len(pts)
    if n == 0:
        return
    if move_first:
        cr.move_to(pts[0][0], pts[0][1])
    else:
        cr.line_to(pts[0][0], pts[0][1])
    if n == 1:
        return
    if n == 2:
        cr.line_to(pts[1][0], pts[1][1])
        return

    tension = 0.22  # Gentle Resources-like curve smoothing without ringing.
    for i in range(n - 1):
        p0 = pts[i - 1] if i > 0 else pts[i]
        p1 = pts[i]
        p2 = pts[i + 1]
        p3 = pts[i + 2] if i + 2 < n else pts[i + 1]

        # Clamp control Y inside local segment bounds so spikes never create fake dips.
        lo_y = max(y_min_px, min(p1[1], p2[1]) - abs(p2[1] - p1[1]) * 0.12)
        hi_y = min(y_max_px, max(p1[1], p2[1]) + abs(p2[1] - p1[1]) * 0.12)

        c1x = p1[0] + (p2[0] - p0[0]) * tension
        c1y = max(lo_y, min(hi_y, p1[1] + (p2[1] - p0[1]) * tension))
        c2x = p2[0] - (p3[0] - p1[0]) * tension
        c2y = max(lo_y, min(hi_y, p2[1] - (p3[1] - p1[1]) * tension))
        cr.curve_to(c1x, c1y, c2x, c2y, p2[0], p2[1])


def _format_duration_tick(seconds: float) -> str:
    sec = max(0, int(round(seconds)))
    if sec >= 60:
        return f"{sec // 60}:{sec % 60:02d}"
    return f"{sec}s"


@dataclass(frozen=True)
class ChartSeries:
    """One plotted series in a `TimeSeriesChart`."""

    name: str
    points: tuple[tuple[float, float], ...]  # (x, y)
    color_key: str = "blue"
    unit: str = ""
    filled: bool = True
    dashed: bool = False
    line_width: float = 2.2
    spike_above: float | None = None
    spike_below: float | None = None
    extra_lines: tuple[str, ...] = ()  # Per-point extra tooltip strings matching `points`


@dataclass(frozen=True)
class ReferenceLine:
    """Horizontal dashed guide line (e.g. 60 FPS, 30 FPS, 16.6 ms, VRAM budget)."""

    value: float
    label: str
    color_key: str = "emerald"


class TimeSeriesChart(Gtk.DrawingArea):
    """Mission Center / GNOME Resources-style interactive multi-series area chart."""

    def __init__(self, *, height: int = 236) -> None:
        super().__init__(hexpand=True)
        self.set_content_height(height)
        self.set_draw_func(self._on_draw)

        self._series: list[ChartSeries] = []
        self._refs: list[ReferenceLine] = []
        self._x_labels: tuple[str, ...] | None = None
        self._y_unit: str = ""
        self._y_min_override: float | None = None
        self._y_max_override: float | None = None
        self._warmup_end_x: float = 0.0
        self._empty_text: str = "No samples available for this run."
        self._accent_key: str = "blue"
        self._hover_x: float | None = None
        self._hover_y: float | None = None
        self._tooltip_formatter: Callable[[float, list[tuple[ChartSeries, int, float, float]]], list[str]] | None = None

        motion = Gtk.EventControllerMotion()
        motion.connect("motion", self._on_motion)
        motion.connect("leave", self._on_leave)
        self.add_controller(motion)

        Adw.StyleManager.get_default().connect("notify::dark", lambda *_a: self.queue_draw())

    def set_data(
        self,
        series: Sequence[ChartSeries],
        *,
        references: Sequence[ReferenceLine] = (),
        y_unit: str = "",
        y_min: float | None = None,
        y_max: float | None = None,
        x_labels: Sequence[str] | None = None,
        warmup_end_x: float = 0.0,
        accent_key: str = "blue",
        empty_text: str = "No samples available for this run.",
        tooltip_formatter: Callable[[float, list[tuple[ChartSeries, int, float, float]]], list[str]] | None = None,
    ) -> None:
        self._series = list(series)
        self._refs = list(references)
        self._y_unit = y_unit
        self._y_min_override = y_min
        self._y_max_override = y_max
        self._x_labels = tuple(x_labels) if x_labels is not None else None
        self._warmup_end_x = warmup_end_x
        self._accent_key = accent_key
        self._empty_text = empty_text
        self._tooltip_formatter = tooltip_formatter
        self.queue_draw()

    def _on_motion(self, _ctrl: Gtk.EventControllerMotion, x: float, y: float) -> None:
        self._hover_x = x
        self._hover_y = y
        self.queue_draw()

    def _on_leave(self, _ctrl: Gtk.EventControllerMotion) -> None:
        self._hover_x = None
        self._hover_y = None
        self.queue_draw()

    def _compute_bounds(self) -> tuple[float, float, float, float]:
        xs = [x for s in self._series for x, _ in s.points]
        ys = [y for s in self._series for _, y in s.points]
        if not xs:
            return 0.0, 1.0, 0.0, 1.0
        x_min, x_max = min(xs), max(xs)
        if x_max <= x_min:
            x_max = x_min + 1.0

        y_lo = self._y_min_override if self._y_min_override is not None else 0.0
        max_y = max(ys)
        if self._refs:
            # Include nearby reference lines cleanly without dwarfing data.
            for ref in self._refs:
                if ref.value <= max_y * 1.45:
                    max_y = max(max_y, ref.value)
        if self._y_max_override is not None:
            y_hi = max(self._y_max_override, max_y)
        else:
            raw_hi = max(max_y * 1.15, y_lo + 1.0)
            y_hi = _nice_ceiling(raw_hi - y_lo) + y_lo
            if max_y > y_lo + (y_hi - y_lo) * 0.94:
                y_hi = _nice_ceiling((y_hi - y_lo) * 1.18) + y_lo
        if y_hi <= y_lo:
            y_hi = y_lo + 1.0
        return x_min, x_max, y_lo, y_hi

    def _on_draw(self, _area: Gtk.DrawingArea, cr: cairo.Context, width: int, height: int) -> None:
        if width < 40 or height < 40:
            return
        dark = _is_dark()
        fg = (0.94, 0.94, 0.96, 1.0) if dark else (0.14, 0.14, 0.16, 1.0)
        fg_muted = (fg[0], fg[1], fg[2], 0.56)
        grid_rgba = (1.0, 1.0, 1.0, 0.085) if dark else (0.0, 0.0, 0.0, 0.08)
        well_bg = (1.0, 1.0, 1.0, 0.032) if dark else (0.0, 0.0, 0.0, 0.028)
        accent_rgb = palette_rgb(self._accent_key, dark=dark)
        well_border = (accent_rgb[0], accent_rgb[1], accent_rgb[2], 0.30 if dark else 0.36)

        pad_left = 54.0
        pad_right = 14.0
        pad_top = 12.0
        pad_bottom = 26.0
        plot_x = pad_left
        plot_y = pad_top
        plot_w = max(20.0, width - pad_left - pad_right)
        plot_h = max(20.0, height - pad_top - pad_bottom)

        # Rounded Mission Center chart well.
        _rounded_rect(cr, plot_x, plot_y, plot_w, plot_h, 10.0)
        cr.set_source_rgba(*well_bg)
        cr.fill_preserve()
        cr.set_line_width(1.2)
        cr.set_source_rgba(*well_border)
        cr.stroke()

        has_points = any(len(s.points) >= 1 for s in self._series)
        if not has_points:
            _draw_text(
                cr,
                self._empty_text,
                plot_x + plot_w / 2.0,
                plot_y + plot_h / 2.0,
                rgba=fg_muted,
                size_pt=9.5,
                align="center",
                valign="center",
            )
            return

        x_min, x_max, y_min, y_max = self._compute_bounds()

        def to_px(xv: float, yv: float) -> tuple[float, float]:
            tx = (xv - x_min) / (x_max - x_min)
            ty = (yv - y_min) / (y_max - y_min)
            return (
                plot_x + max(0.0, min(1.0, tx)) * plot_w,
                plot_y + (1.0 - max(0.0, min(1.0, ty))) * plot_h,
            )

        # Clip interior contents to the rounded chart well.
        cr.save()
        _rounded_rect(cr, plot_x + 0.5, plot_y + 0.5, plot_w - 1.0, plot_h - 1.0, 9.5)
        cr.clip()

        # Subtle warm-up band shading if present.
        if self._warmup_end_x > x_min and self._warmup_end_x < x_max:
            wx, _ = to_px(self._warmup_end_x, y_min)
            band_w = wx - plot_x
            if band_w > 6.0:
                cr.set_source_rgba(fg[0], fg[1], fg[2], 0.045 if dark else 0.04)
                cr.rectangle(plot_x, plot_y, band_w, plot_h)
                cr.fill()
                cr.set_source_rgba(fg[0], fg[1], fg[2], 0.16)
                cr.set_line_width(1.0)
                cr.set_dash([3.0, 3.0])
                cr.move_to(round(wx) + 0.5, plot_y)
                cr.line_to(round(wx) + 0.5, plot_y + plot_h)
                cr.stroke()
                cr.set_dash([])
                if band_w >= 46.0:
                    _draw_text(
                        cr,
                        "Warm-up",
                        plot_x + band_w / 2.0,
                        plot_y + 6.0,
                        rgba=(fg[0], fg[1], fg[2], 0.42),
                        size_pt=7.5,
                        align="center",
                    )

        # Interior horizontal & vertical dashed gridlines.
        cr.set_line_width(1.0)
        cr.set_dash([3.0, 4.0])
        h_steps = 4
        for i in range(1, h_steps):
            gy = round(plot_y + plot_h * (i / h_steps)) + 0.5
            cr.set_source_rgba(*grid_rgba)
            cr.move_to(plot_x, gy)
            cr.line_to(plot_x + plot_w, gy)
            cr.stroke()

        v_steps = (len(self._x_labels) - 1) if (self._x_labels and len(self._x_labels) > 1) else 5
        for i in range(1, v_steps):
            gx = round(plot_x + plot_w * (i / v_steps)) + 0.5
            cr.set_source_rgba(*grid_rgba)
            cr.move_to(gx, plot_y)
            cr.line_to(gx, plot_y + plot_h)
            cr.stroke()
        cr.set_dash([])

        # Horizontal reference lines (e.g. 60 FPS / 30 FPS / 33.3 ms / VRAM budget).
        ref_badges: list[tuple[ReferenceLine, float, tuple[float, float, float]]] = []
        for ref in self._refs:
            if not (y_min < ref.value < y_max):
                continue
            _, ry = to_px(x_min, ref.value)
            ry = round(ry) + 0.5
            r_rgb = palette_rgb(ref.color_key, dark=dark)
            cr.set_source_rgba(r_rgb[0], r_rgb[1], r_rgb[2], 0.52 if dark else 0.58)
            cr.set_line_width(1.1)
            cr.set_dash([5.0, 4.0])
            cr.move_to(plot_x, ry)
            cr.line_to(plot_x + plot_w, ry)
            cr.stroke()
            cr.set_dash([])
            ref_badges.append((ref, ry, r_rgb))

        # Draw each series: gradient fill first, then stroke, then optional spike dots.
        px_series: list[tuple[ChartSeries, list[tuple[float, float]]]] = []
        for s in self._series:
            if not s.points:
                continue
            pts = [to_px(x, y) for x, y in s.points]
            px_series.append((s, pts))
            rgb = palette_rgb(s.color_key, dark=dark)

            if s.filled and len(pts) >= 2:
                cr.new_path()
                _trace_smooth_curve(cr, pts, y_min_px=plot_y, y_max_px=plot_y + plot_h, move_first=True)
                cr.line_to(pts[-1][0], plot_y + plot_h)
                cr.line_to(pts[0][0], plot_y + plot_h)
                cr.close_path()
                grad = cairo.LinearGradient(0, plot_y, 0, plot_y + plot_h)
                grad.add_color_stop_rgba(0.0, rgb[0], rgb[1], rgb[2], 0.34 if dark else 0.28)
                grad.add_color_stop_rgba(0.75, rgb[0], rgb[1], rgb[2], 0.08 if dark else 0.06)
                grad.add_color_stop_rgba(1.0, rgb[0], rgb[1], rgb[2], 0.01)
                cr.set_source(grad)
                cr.fill()

            cr.new_path()
            _trace_smooth_curve(cr, pts, y_min_px=plot_y, y_max_px=plot_y + plot_h, move_first=True)
            cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.96)
            cr.set_line_width(s.line_width)
            cr.set_line_join(cairo.LINE_JOIN_ROUND)
            cr.set_line_cap(cairo.LINE_CAP_ROUND)
            if s.dashed:
                cr.set_dash([6.0, 4.0])
            cr.stroke()
            cr.set_dash([])

            # Small point nodes for sparse checkpoint curves (<= 10 pts, e.g. VRAM Growth).
            if len(pts) <= 10:
                for px, py in pts:
                    cr.arc(px, py, 3.6, 0, 2.0 * math.pi)
                    cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 1.0)
                    cr.fill()
                    cr.arc(px, py, 1.8, 0, 2.0 * math.pi)
                    cr.set_source_rgba(0.12, 0.12, 0.14, 1.0) if dark else cr.set_source_rgba(1, 1, 1, 1)
                    cr.fill()

            # Spike markers.
            if s.spike_above is not None or s.spike_below is not None:
                warn_rgb = palette_rgb("red", dark=dark)
                for (xv, yv), (px, py) in zip(s.points, pts):
                    hit = (s.spike_above is not None and yv > s.spike_above) or (
                        s.spike_below is not None and yv < s.spike_below
                    )
                    if hit:
                        cr.arc(px, py, 3.4, 0, 2.0 * math.pi)
                        cr.set_source_rgba(warn_rgb[0], warn_rgb[1], warn_rgb[2], 0.95)
                        cr.fill()

        # Draw reference line pill tags cleanly above curves (below line if near top edge).
        badge_bg = (0.14, 0.14, 0.17, 0.80) if dark else (0.97, 0.97, 0.99, 0.88)
        for ref, ry, r_rgb in ref_badges:
            layout = _make_layout(cr, ref.label, size_pt=7.5, bold=True)
            lw, lh = layout.get_pixel_size()
            bx = plot_x + plot_w - lw - 12.0
            if ry - lh - 6.0 < plot_y + 18.0:
                by = min(plot_y + plot_h - lh - 4.0, ry + 5.0)
            else:
                by = ry - lh - 4.0
            _rounded_rect(cr, bx - 5.0, by - 2.0, lw + 10.0, lh + 4.0, 4.5)
            cr.set_source_rgba(*badge_bg)
            cr.fill_preserve()
            cr.set_source_rgba(r_rgb[0], r_rgb[1], r_rgb[2], 0.20 if dark else 0.16)
            cr.fill()
            _draw_text(
                cr,
                ref.label,
                bx,
                by,
                rgba=(r_rgb[0], r_rgb[1], r_rgb[2], 0.95),
                size_pt=7.5,
                bold=True,
            )

        # Hover crosshair & snapped dots inside the clipped well.
        hovered_hits: list[tuple[ChartSeries, int, float, float, float, float]] = []
        if (
            self._hover_x is not None
            and self._hover_y is not None
            and plot_x <= self._hover_x <= plot_x + plot_w
            and plot_y <= self._hover_y <= plot_y + plot_h
            and px_series
        ):
            hx = self._hover_x
            cr.set_source_rgba(fg[0], fg[1], fg[2], 0.30)
            cr.set_line_width(1.0)
            cr.set_dash([3.0, 3.0])
            cr.move_to(round(hx) + 0.5, plot_y)
            cr.line_to(round(hx) + 0.5, plot_y + plot_h)
            cr.stroke()
            cr.set_dash([])

            for s, pts in px_series:
                best_i = min(range(len(pts)), key=lambda idx: abs(pts[idx][0] - hx))
                px, py = pts[best_i]
                xv, yv = s.points[best_i]
                hovered_hits.append((s, best_i, xv, yv, px, py))
                rgb = palette_rgb(s.color_key, dark=dark)
                # Subtle outer halo + crisp inner dot.
                cr.arc(px, py, 7.0, 0, 2.0 * math.pi)
                cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.25)
                cr.fill()
                cr.arc(px, py, 4.0, 0, 2.0 * math.pi)
                cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 1.0)
                cr.fill()
                cr.arc(px, py, 1.8, 0, 2.0 * math.pi)
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.95)
                cr.fill()

        cr.restore()  # End plot well clip.

        # Y-axis scale ticks (left of well).
        for i in range(h_steps + 1):
            frac = i / h_steps
            val = y_max - (y_max - y_min) * frac
            gy = plot_y + plot_h * frac
            lbl = _format_axis_val(val, self._y_unit)
            _draw_text(
                cr,
                lbl,
                plot_x - 8.0,
                gy,
                rgba=fg_muted,
                size_pt=8.2,
                align="right",
                valign="center",
            )

        # X-axis labels (below well).
        if self._x_labels and len(self._x_labels) >= 2:
            n_lbl = len(self._x_labels)
            for i, lbl in enumerate(self._x_labels):
                gx = plot_x + plot_w * (i / (n_lbl - 1))
                align = "left" if i == 0 else ("right" if i == n_lbl - 1 else "center")
                _draw_text(
                    cr,
                    lbl,
                    gx,
                    plot_y + plot_h + 7.0,
                    rgba=fg_muted,
                    size_pt=8.2,
                    align=align,
                )
        else:
            for i in range(v_steps + 1):
                frac = i / v_steps
                xv = x_min + (x_max - x_min) * frac
                gx = plot_x + plot_w * frac
                align = "left" if i == 0 else ("right" if i == v_steps else "center")
                _draw_text(
                    cr,
                    _format_duration_tick(xv),
                    gx,
                    plot_y + plot_h + 7.0,
                    rgba=fg_muted,
                    size_pt=8.2,
                    align=align,
                )

        # Floating glass tooltip on hover.
        if hovered_hits:
            self._draw_tooltip(cr, hovered_hits, plot_x, plot_y, plot_w, plot_h, dark=dark)

    def _draw_tooltip(
        self,
        cr: cairo.Context,
        hits: list[tuple[ChartSeries, int, float, float, float, float]],
        plot_x: float,
        plot_y: float,
        plot_w: float,
        plot_h: float,
        *,
        dark: bool,
    ) -> None:
        anchor_x = hits[0][4]
        anchor_xv = hits[0][2]
        if self._tooltip_formatter is not None:
            lines = self._tooltip_formatter(
                anchor_xv,
                [(s, idx, xv, yv) for s, idx, xv, yv, _, _ in hits],
            )
        else:
            hdr = (
                self._x_labels[hits[0][1]]
                if (self._x_labels and 0 <= hits[0][1] < len(self._x_labels))
                else f"t = {_format_duration_tick(anchor_xv)}"
            )
            lines = [hdr]
            for s, idx, _xv, yv, _, _ in hits:
                u = f" {s.unit}" if s.unit else (f" {self._y_unit}" if self._y_unit else "")
                lines.append(f"{s.name}: {yv:.1f}{u}")
                if 0 <= idx < len(s.extra_lines) and s.extra_lines[idx]:
                    lines.append(s.extra_lines[idx])

        layouts = [
            _make_layout(cr, line, size_pt=8.4 if i > 0 else 8.8, bold=(i == 0))
            for i, line in enumerate(lines)
        ]
        max_w = max((lay.get_pixel_size()[0] for lay in layouts), default=60)
        line_hs = [lay.get_pixel_size()[1] for lay in layouts]
        pad_x, pad_y, gap = 10.0, 8.0, 3.0
        box_w = max_w + pad_x * 2.0
        box_h = sum(line_hs) + gap * max(0, len(layouts) - 1) + pad_y * 2.0

        bx = anchor_x + 12.0
        if bx + box_w > plot_x + plot_w - 6.0:
            bx = anchor_x - box_w - 12.0
        bx = max(plot_x + 6.0, bx)
        by = plot_y + 10.0
        if by + box_h > plot_y + plot_h - 6.0:
            by = max(plot_y + 6.0, plot_y + plot_h - box_h - 6.0)

        # Shadow + frosted card.
        _rounded_rect(cr, bx + 1.0, by + 2.0, box_w, box_h, 8.0)
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.28 if dark else 0.12)
        cr.fill()

        _rounded_rect(cr, bx, by, box_w, box_h, 8.0)
        if dark:
            cr.set_source_rgba(0.13, 0.14, 0.16, 0.94)
        else:
            cr.set_source_rgba(0.99, 0.99, 1.0, 0.96)
        cr.fill_preserve()
        cr.set_line_width(1.0)
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.14) if dark else cr.set_source_rgba(0.0, 0.0, 0.0, 0.12)
        cr.stroke()

        fg = (0.95, 0.95, 0.97, 1.0) if dark else (0.12, 0.12, 0.14, 1.0)
        cy = by + pad_y
        for i, (lay, lh) in enumerate(zip(layouts, line_hs)):
            cr.set_source_rgba(fg[0], fg[1], fg[2], 0.96 if i == 0 else 0.84)
            cr.move_to(bx + pad_x, cy)
            PangoCairo.show_layout(cr, lay)
            cy += lh + gap


def _nice_ceiling(span: float) -> float:
    if span <= 0.0:
        return 1.0
    exp = math.floor(math.log10(span))
    base = 10.0**exp
    frac = span / base
    for nice in (1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0):
        if frac <= nice:
            return nice * base
    return 10.0 * base


def _format_axis_val(val: float, unit: str) -> str:
    if abs(val) >= 100.0 or (abs(val - round(val)) < 0.05):
        num = f"{val:.0f}"
    else:
        num = f"{val:.1f}"
    return f"{num} {unit}".strip() if unit else num


@dataclass(frozen=True)
class BarItem:
    """One bar in `HorizontalBarChart`."""

    label: str
    value: float
    color_key: str
    compare_value: float | None = None
    unit: str = "FPS"


class HorizontalBarChart(Gtk.DrawingArea):
    """Glossy Resources/BuildWatch-style horizontal bar chart with target markers."""

    def __init__(self, *, height: int = 166) -> None:
        super().__init__(hexpand=True)
        self.set_content_height(height)
        self.set_draw_func(self._on_draw)
        self._items: list[BarItem] = []
        self._targets: list[tuple[float, str, str]] = [(30.0, "30 FPS", "yellow"), (60.0, "60 FPS", "emerald")]
        Adw.StyleManager.get_default().connect("notify::dark", lambda *_a: self.queue_draw())

    def set_items(
        self,
        items: Sequence[BarItem],
        *,
        targets: Sequence[tuple[float, str, str]] = ((30.0, "30 FPS", "yellow"), (60.0, "60 FPS", "emerald")),
    ) -> None:
        self._items = list(items)
        self._targets = list(targets)
        self.queue_draw()

    def _on_draw(self, _area: Gtk.DrawingArea, cr: cairo.Context, width: int, height: int) -> None:
        if width < 80 or height < 40 or not self._items:
            return
        dark = _is_dark()
        fg = (0.94, 0.94, 0.96, 1.0) if dark else (0.14, 0.14, 0.16, 1.0)
        fg_muted = (fg[0], fg[1], fg[2], 0.62)
        track_bg = (1.0, 1.0, 1.0, 0.06) if dark else (0.0, 0.0, 0.0, 0.06)

        label_w = 78.0
        value_w = 88.0 if any(it.compare_value is not None for it in self._items) else 66.0
        top_pad = 22.0
        bot_pad = 8.0
        bar_x = label_w
        bar_w = max(40.0, width - label_w - value_w - 8.0)

        all_vals = [it.value for it in self._items] + [
            it.compare_value for it in self._items if it.compare_value is not None
        ]
        max_v = max(all_vals + [35.0])
        scale_max = _nice_ceiling(max_v * 1.12)

        # Target guide lines spanning all bars.
        for t_val, t_lbl, t_color in self._targets:
            if t_val <= 0 or t_val > scale_max * 0.98:
                continue
            tx = round(bar_x + (t_val / scale_max) * bar_w) + 0.5
            rgb = palette_rgb(t_color, dark=dark)
            _draw_text(
                cr,
                t_lbl,
                tx,
                3.0,
                rgba=(rgb[0], rgb[1], rgb[2], 0.88),
                size_pt=7.8,
                bold=True,
                align="center",
            )
            cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.42)
            cr.set_line_width(1.0)
            cr.set_dash([3.0, 3.0])
            cr.move_to(tx, top_pad - 2.0)
            cr.line_to(tx, height - bot_pad)
            cr.stroke()
            cr.set_dash([])

        n = len(self._items)
        row_h = (height - top_pad - bot_pad) / max(1, n)
        has_cmp = any(it.compare_value is not None for it in self._items)
        bar_h = min(14.0 if has_cmp else 18.0, row_h * 0.48)
        cmp_h = 6.0

        for idx, it in enumerate(self._items):
            cy = top_pad + idx * row_h + row_h * 0.5
            primary_y = cy - (bar_h * 0.5 + (3.5 if has_cmp else 0.0))

            _draw_text(
                cr,
                it.label,
                label_w - 10.0,
                cy,
                rgba=fg_muted,
                size_pt=8.8,
                bold=True,
                align="right",
                valign="center",
            )

            # Background track.
            _rounded_rect(cr, bar_x, primary_y, bar_w, bar_h, bar_h * 0.5)
            cr.set_source_rgba(*track_bg)
            cr.fill()

            # Filled primary bar with subtle left-to-right sheen.
            fill_w = max(bar_h, min(bar_w, (it.value / scale_max) * bar_w)) if it.value > 0 else 0.0
            if fill_w > 0:
                rgb = palette_rgb(it.color_key, dark=dark)
                _rounded_rect(cr, bar_x, primary_y, fill_w, bar_h, bar_h * 0.5)
                grad = cairo.LinearGradient(bar_x, 0, bar_x + fill_w, 0)
                grad.add_color_stop_rgba(0.0, rgb[0], rgb[1], rgb[2], 0.78)
                grad.add_color_stop_rgba(1.0, rgb[0], rgb[1], rgb[2], 1.0)
                cr.set_source(grad)
                cr.fill()

            # Paired slim comparison bar directly beneath.
            if it.compare_value is not None and it.compare_value > 0:
                cmp_y = primary_y + bar_h + 3.0
                c_w = max(cmp_h, min(bar_w, (it.compare_value / scale_max) * bar_w))
                c_rgb = palette_rgb("purple", dark=dark)
                _rounded_rect(cr, bar_x, cmp_y, c_w, cmp_h, cmp_h * 0.5)
                cr.set_source_rgba(c_rgb[0], c_rgb[1], c_rgb[2], 0.82)
                cr.fill()

            # Right value (+ optional delta).
            val_x = bar_x + bar_w + 10.0
            if it.compare_value is not None:
                delta = it.value - it.compare_value
                _draw_text(
                    cr,
                    f"{it.value:.1f}",
                    val_x,
                    cy - 5.5,
                    rgba=fg,
                    size_pt=9.0,
                    bold=True,
                    valign="center",
                )
                d_rgb = palette_rgb("emerald" if delta >= 0 else "red", dark=dark)
                _draw_text(
                    cr,
                    f"{delta:+.1f} {it.unit}",
                    val_x,
                    cy + 7.0,
                    rgba=(d_rgb[0], d_rgb[1], d_rgb[2], 0.95),
                    size_pt=7.8,
                    bold=True,
                    valign="center",
                )
            else:
                _draw_text(
                    cr,
                    f"{it.value:.1f} {it.unit}",
                    val_x,
                    cy,
                    rgba=fg,
                    size_pt=9.0,
                    bold=True,
                    valign="center",
                )


class PercentileLadderChart(Gtk.DrawingArea):
    """Frame-time percentile budget ladder (p50, p90, p95, p99, Longest)."""

    def __init__(self, *, height: int = 166) -> None:
        super().__init__(hexpand=True)
        self.set_content_height(height)
        self.set_draw_func(self._on_draw)
        self._rows: list[tuple[str, float, float | None]] = []
        Adw.StyleManager.get_default().connect("notify::dark", lambda *_a: self.queue_draw())

    def set_percentiles(self, rows: Sequence[tuple[str, float, float | None]]) -> None:
        self._rows = list(rows)
        self.queue_draw()

    def _on_draw(self, _area: Gtk.DrawingArea, cr: cairo.Context, width: int, height: int) -> None:
        if width < 80 or height < 40 or not self._rows:
            return
        dark = _is_dark()
        fg = (0.94, 0.94, 0.96, 1.0) if dark else (0.14, 0.14, 0.16, 1.0)
        fg_muted = (fg[0], fg[1], fg[2], 0.62)
        track_bg = (1.0, 1.0, 1.0, 0.06) if dark else (0.0, 0.0, 0.0, 0.06)

        label_w = 68.0
        value_w = 78.0
        top_pad = 22.0
        bot_pad = 6.0
        bar_x = label_w
        bar_w = max(40.0, width - label_w - value_w - 8.0)

        # Cap scale cleanly so a single 100ms spike doesn't crush p50..p99 into slivers.
        p99_ref = max((v for lbl, v, _ in self._rows if lbl != "Longest"), default=33.3)
        max_all = max((v for _, v, _ in self._rows), default=50.0)
        scale_max = _nice_ceiling(max(50.0, min(max_all * 1.08, p99_ref * 3.0)))

        # Budget guide markers (16.6 ms = 60 FPS, 33.3 ms = 30 FPS, 50 ms = hitch).
        for b_ms, b_lbl, b_col in (
            (16.67, "16.7ms", "emerald"),
            (33.33, "33.3ms", "blue"),
            (50.0, "50ms", "orange"),
        ):
            if b_ms > scale_max * 0.98:
                continue
            bx = round(bar_x + (b_ms / scale_max) * bar_w) + 0.5
            rgb = palette_rgb(b_col, dark=dark)
            _draw_text(
                cr,
                b_lbl,
                bx,
                3.0,
                rgba=(rgb[0], rgb[1], rgb[2], 0.86),
                size_pt=7.5,
                bold=True,
                align="center",
            )
            cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.36)
            cr.set_line_width(1.0)
            cr.set_dash([3.0, 3.0])
            cr.move_to(bx, top_pad - 2.0)
            cr.line_to(bx, height - bot_pad)
            cr.stroke()
            cr.set_dash([])

        n = len(self._rows)
        row_h = (height - top_pad - bot_pad) / max(1, n)
        bar_h = min(13.0, row_h * 0.46)

        for idx, (label, val_ms, cmp_ms) in enumerate(self._rows):
            cy = top_pad + idx * row_h + row_h * 0.5
            py = cy - bar_h * 0.5
            _draw_text(
                cr,
                label,
                label_w - 10.0,
                cy,
                rgba=fg_muted,
                size_pt=8.5,
                bold=True,
                align="right",
                valign="center",
            )

            _rounded_rect(cr, bar_x, py, bar_w, bar_h, bar_h * 0.5)
            cr.set_source_rgba(*track_bg)
            cr.fill()

            if val_ms <= 16.7:
                ckey = "emerald"
            elif val_ms <= 33.4:
                ckey = "blue"
            elif val_ms <= 50.0:
                ckey = "orange"
            else:
                ckey = "red"
            rgb = palette_rgb(ckey, dark=dark)
            fw = max(bar_h, min(bar_w, (val_ms / scale_max) * bar_w)) if val_ms > 0 else 0.0
            if fw > 0:
                _rounded_rect(cr, bar_x, py, fw, bar_h, bar_h * 0.5)
                cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.92)
                cr.fill()

            # Comparison tick marker (crisp vertical purple diamond/tick).
            if cmp_ms is not None and cmp_ms > 0:
                cx = bar_x + min(1.0, cmp_ms / scale_max) * bar_w
                c_rgb = palette_rgb("purple", dark=dark)
                cr.set_source_rgba(c_rgb[0], c_rgb[1], c_rgb[2], 0.95)
                cr.set_line_width(2.2)
                cr.move_to(cx, py - 2.5)
                cr.line_to(cx, py + bar_h + 2.5)
                cr.stroke()

            val_x = bar_x + bar_w + 10.0
            suffix = "+" if val_ms > scale_max else ""
            _draw_text(
                cr,
                f"{val_ms:.1f} ms{suffix}",
                val_x,
                cy,
                rgba=fg,
                size_pt=8.8,
                bold=True,
                valign="center",
            )


class SparklineWidget(Gtk.DrawingArea):
    """Compact GNOME Resources-style live mini-sparkline for idle/live telemetry tiles."""

    def __init__(self, *, color_key: str = "blue", height: int = 44, max_points: int = 45) -> None:
        super().__init__(hexpand=True)
        self.set_content_height(height)
        self.set_draw_func(self._on_draw)
        self._color_key = color_key
        self._max_points = max_points
        self._values: list[float] = []
        self._y_max: float = 100.0
        Adw.StyleManager.get_default().connect("notify::dark", lambda *_a: self.queue_draw())

    def push(self, value: float, *, y_max: float | None = None) -> None:
        self._values.append(value)
        if len(self._values) > self._max_points:
            self._values = self._values[-self._max_points :]
        if y_max is not None and y_max > 0:
            self._y_max = y_max
        self.queue_draw()

    def set_values(self, values: Sequence[float], *, y_max: float = 100.0) -> None:
        self._values = list(values[-self._max_points :])
        self._y_max = max(1.0, y_max)
        self.queue_draw()

    def _on_draw(self, _area: Gtk.DrawingArea, cr: cairo.Context, width: int, height: int) -> None:
        if width < 20 or height < 14:
            return
        dark = _is_dark()
        rgb = palette_rgb(self._color_key, dark=dark)
        bg = (rgb[0], rgb[1], rgb[2], 0.07 if dark else 0.06)
        border = (rgb[0], rgb[1], rgb[2], 0.25 if dark else 0.30)

        _rounded_rect(cr, 0.5, 0.5, width - 1.0, height - 1.0, 7.0)
        cr.set_source_rgba(*bg)
        cr.fill_preserve()
        cr.set_line_width(1.0)
        cr.set_source_rgba(*border)
        cr.stroke()

        if len(self._values) < 2:
            return

        cr.save()
        _rounded_rect(cr, 1.0, 1.0, width - 2.0, height - 2.0, 6.5)
        cr.clip()

        # Subtle center gridline.
        mid_y = round(height * 0.5) + 0.5
        cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.14)
        cr.set_line_width(0.8)
        cr.set_dash([2.5, 3.0])
        cr.move_to(2.0, mid_y)
        cr.line_to(width - 2.0, mid_y)
        cr.stroke()
        cr.set_dash([])

        y_hi = max(self._y_max, max(self._values) * 1.08, 1.0)
        pad_x = 3.0
        pad_y = 4.0
        inner_w = max(4.0, width - pad_x * 2.0)
        inner_h = max(4.0, height - pad_y * 2.0)
        n = len(self._values)
        # Right-align growing history like GNOME Resources / Mission Center!
        slots = max(n - 1, self._max_points - 1)
        pts = [
            (
                pad_x + inner_w * ((slots - (n - 1) + i) / slots),
                pad_y + inner_h * (1.0 - max(0.0, min(1.0, v / y_hi))),
            )
            for i, v in enumerate(self._values)
        ]

        cr.new_path()
        _trace_smooth_curve(cr, pts, y_min_px=pad_y, y_max_px=height - 1.0, move_first=True)
        cr.line_to(pts[-1][0], height - 1.0)
        cr.line_to(pts[0][0], height - 1.0)
        cr.close_path()
        grad = cairo.LinearGradient(0, pad_y, 0, height)
        grad.add_color_stop_rgba(0.0, rgb[0], rgb[1], rgb[2], 0.34 if dark else 0.28)
        grad.add_color_stop_rgba(1.0, rgb[0], rgb[1], rgb[2], 0.02)
        cr.set_source(grad)
        cr.fill()

        cr.new_path()
        _trace_smooth_curve(cr, pts, y_min_px=pad_y, y_max_px=height - 1.0, move_first=True)
        cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 0.95)
        cr.set_line_width(1.8)
        cr.set_line_join(cairo.LINE_JOIN_ROUND)
        cr.set_line_cap(cairo.LINE_CAP_ROUND)
        cr.stroke()

        # Live glowing tip dot.
        lx, ly = pts[-1]
        cr.arc(lx, ly, 3.0, 0, 2.0 * math.pi)
        cr.set_source_rgba(rgb[0], rgb[1], rgb[2], 1.0)
        cr.fill()

        cr.restore()
