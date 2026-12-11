// SPDX-FileCopyrightText: 2025-2026 Lasse Heitgres
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! On-screen keyboard for outside apps (a browser, say) shown over the LIVI UI.
//! LIVI's own text fields have their own keyboard; this one is drawn by the
//! compositor and types into whichever outside window has keyboard focus, so
//! it works for any Wayland app without an input-method protocol.

use std::collections::HashMap;

use ab_glyph::{Font, FontVec, ScaleFont};
use smithay::backend::input::KeyState;
use smithay::backend::renderer::element::Kind as ElementKind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::input::keyboard::{FilterResult, Keycode, xkb};
use smithay::utils::{Point, SERIAL_COUNTER};
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::render::LiviElement;
use crate::state::{Kind, LiviState};

const EVDEV_TO_XKB: u32 = 8;
const KEY_BACKSPACE: u32 = 14;
const KEY_ENTER: u32 = 28;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_SPACE: u32 = 57;

const BTN_W: i32 = 60;
const BTN_H: i32 = 44;
const MARGIN: i32 = 8;
const MOUSE: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Char(char),
    Shift,
    Back,
    Layer,
    Space,
    Enter,
    Hide,
    Gap,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Show {
    Bar,
    Keys,
}

#[derive(Clone, PartialEq)]
struct Look {
    show: Show,
    w: i32,
    h: i32,
    symbols: bool,
    shift: bool,
    held: Option<usize>,
}

#[derive(Default)]
pub struct Osk {
    open: bool,
    symbols: bool,
    shift: bool,
    held: Option<(u32, usize)>,
    owned: Vec<u32>,
    image: Option<(Look, MemoryRenderBuffer)>,
    font: Option<Option<FontVec>>,
    chars: Option<HashMap<char, (u32, bool)>>,
}

fn rows(symbols: bool) -> Vec<Vec<(Key, f32)>> {
    let chars = |s: &str| s.chars().map(|c| (Key::Char(c), 1.0)).collect::<Vec<_>>();
    let mut out = Vec::new();
    if symbols {
        out.push(chars("1234567890"));
        out.push(chars("-/:;()$&@\""));
        let mut r = chars("_!?'#%*+=");
        r.push((Key::Back, 1.0));
        out.push(r);
        out.push(vec![
            (Key::Layer, 1.5),
            (Key::Char(','), 1.0),
            (Key::Space, 4.0),
            (Key::Char('.'), 1.0),
            (Key::Enter, 1.5),
            (Key::Hide, 1.0),
        ]);
    } else {
        out.push(chars("qwertyuiop"));
        let mut r = vec![(Key::Gap, 0.5)];
        r.extend(chars("asdfghjkl"));
        r.push((Key::Gap, 0.5));
        out.push(r);
        let mut r = vec![(Key::Shift, 1.5)];
        r.extend(chars("zxcvbnm"));
        r.push((Key::Back, 1.5));
        out.push(r);
        out.push(vec![
            (Key::Layer, 1.5),
            (Key::Char('@'), 1.0),
            (Key::Space, 4.0),
            (Key::Char('.'), 1.0),
            (Key::Enter, 1.5),
            (Key::Hide, 1.0),
        ]);
    }
    out
}

/// Every key's rectangle inside a keyboard of `w` x `h`, in reading order.
pub fn layout(symbols: bool, w: i32, h: i32) -> Vec<(Key, [f32; 4])> {
    let pad = 6.0;
    let rows = rows(symbols);
    let row_h = (h as f32 - pad) / rows.len() as f32;
    let unit = (w as f32 - pad) / 10.0;
    let mut out = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let mut x = pad / 2.0;
        let y = pad / 2.0 + ri as f32 * row_h;
        for &(key, units) in row {
            let kw = units * unit;
            out.push((key, [x + pad / 2.0, y + pad / 2.0, kw - pad, row_h - pad]));
            x += kw;
        }
    }
    out
}

pub fn keyboard_height(screen_h: i32) -> i32 {
    ((screen_h as f32 * 0.42) as i32)
        .clamp(150, 320)
        .min(screen_h)
}

fn screen(state: &LiviState) -> Option<(i32, i32, i32)> {
    let s = state.screens.first()?;
    (s.width > 0 && s.height > 0).then_some((s.x, s.width, s.height))
}

/// The outside app window that has the keyboard, if any.
pub fn focused_app(state: &LiviState) -> Option<usize> {
    let focus = state.seat.get_keyboard()?.current_focus()?;
    state.toplevels.iter().position(|t| {
        t.kind == Kind::Dialog && t.screen_idx == 0 && t.toplevel.wl_surface() == &focus
    })
}

fn show(state: &LiviState) -> Option<Show> {
    focused_app(state)?;
    Some(if state.osk.open {
        Show::Keys
    } else {
        Show::Bar
    })
}

/// Height left for window `idx` above the keyboard.
pub fn room(state: &LiviState, idx: usize) -> i32 {
    let h = state.screens[state.toplevels[idx].screen_idx].height;
    if show(state) == Some(Show::Keys) && focused_app(state) == Some(idx) {
        h - keyboard_height(h)
    } else {
        h
    }
}

/// Size full-screen app windows to the space above the keyboard and
/// re-centre the others.
pub fn fit(state: &mut LiviState) {
    let apps: Vec<usize> = state
        .toplevels
        .iter()
        .enumerate()
        .filter(|(_, t)| t.kind == Kind::Dialog)
        .map(|(i, _)| i)
        .collect();
    for idx in apps {
        let t = &state.toplevels[idx];
        if t.fill {
            let s = &state.screens[t.screen_idx];
            let size = (s.width, room(state, idx));
            if size.0 > 0 && size.1 > 0 {
                t.toplevel.with_pending_state(|st| {
                    st.size = Some(size.into());
                    st.states.set(
                        smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen,
                    );
                });
                if t.toplevel.is_initial_configure_sent() {
                    t.toplevel.send_pending_configure();
                }
            }
        }
        crate::shell::center_dialog(state, idx);
    }
    crate::host::damage_all(state);
}

fn bar_rect(sw: i32, sh: i32) -> (i32, i32, i32, i32) {
    let w = 2 * BTN_W + MARGIN;
    (sw - MARGIN - w, sh - MARGIN - BTN_H, w, BTN_H)
}

/// The keyboard or button bar to draw on top of everything, if one shows.
pub fn element(state: &mut LiviState, screen_idx: usize) -> Option<LiviElement> {
    if screen_idx != 0 {
        return None;
    }
    let show = show(state)?;
    let (sx, sw, sh) = screen(state)?;
    let (at, w, h) = match show {
        Show::Bar => {
            let (x, y, w, h) = bar_rect(sw, sh);
            ((x, y), w, h)
        }
        Show::Keys => {
            let kh = keyboard_height(sh);
            ((0, sh - kh), sw, kh)
        }
    };
    let look = Look {
        show,
        w,
        h,
        symbols: state.osk.symbols,
        shift: state.osk.shift,
        held: state.osk.held.map(|(_, k)| k),
    };
    let buffer = match &state.osk.image {
        Some((l, b)) if *l == look => b.clone(),
        _ => {
            let font = state.osk.font.get_or_insert_with(crate::deco::load_font);
            let pixmap = match show {
                Show::Bar => draw_bar(w, h),
                Show::Keys => draw_keys(&look, font.as_ref()),
            };
            let b = crate::deco::to_buffer(&pixmap);
            state.osk.image = Some((look, b.clone()));
            b
        }
    };
    let _ = sx;
    let renderer = state.renderer.as_mut()?;
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        Point::<f64, smithay::utils::Physical>::from((f64::from(at.0), f64::from(at.1))),
        &buffer,
        None,
        None,
        None,
        ElementKind::Unspecified,
    )
    .ok()
    .map(LiviElement::Deco)
}

fn paint(r: f32, g: f32, b: f32, a: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba(r, g, b, a).unwrap());
    p.anti_alias = true;
    p
}

fn rounded(pm: &mut Pixmap, [x, y, w, h]: [f32; 4], radius: f32, p: &Paint) {
    let r = radius.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        pm.fill_path(
            &path,
            p,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn text(pm: &mut Pixmap, font: &FontVec, s: &str, cx: f32, cy: f32, size: f32) {
    let scaled = font.as_scaled(size);
    let width: f32 = s
        .chars()
        .map(|c| scaled.h_advance(scaled.scaled_glyph(c).id))
        .sum();
    let baseline = cy + (scaled.ascent() + scaled.descent()) / 2.0;
    let mut x = cx - width / 2.0;
    let (pw, ph) = (pm.width() as i32, pm.height() as i32);
    let stride = pw as usize * 4;
    for c in s.chars() {
        let glyph = scaled.scaled_glyph(c);
        let advance = scaled.h_advance(glyph.id);
        let glyph = ab_glyph::Glyph {
            position: ab_glyph::point(x, baseline),
            ..glyph
        };
        if let Some(outline) = scaled.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            let data = pm.data_mut();
            outline.draw(|gx, gy, cov| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= pw || py >= ph {
                    return;
                }
                let a = cov.clamp(0.0, 1.0);
                let off = py as usize * stride + px as usize * 4;
                for ch in &mut data[off..off + 4] {
                    *ch = (f32::from(*ch) * (1.0 - a) + 255.0 * a) as u8;
                }
            });
        }
        x += advance;
    }
}

fn label(key: Key, look: &Look) -> String {
    match key {
        Key::Char(c) if look.shift && !look.symbols => c.to_ascii_uppercase().to_string(),
        Key::Char(c) => c.to_string(),
        Key::Shift => "Shift".into(),
        Key::Back => "Del".into(),
        Key::Layer if look.symbols => "ABC".into(),
        Key::Layer => "123".into(),
        Key::Space => "space".into(),
        Key::Enter => "Enter".into(),
        Key::Hide => "Hide".into(),
        Key::Gap => String::new(),
    }
}

fn draw_keys(look: &Look, font: Option<&FontVec>) -> Pixmap {
    let mut pm = Pixmap::new(look.w.max(1) as u32, look.h.max(1) as u32).unwrap();
    pm.fill(Color::from_rgba(0.08, 0.08, 0.10, 0.97).unwrap());
    let keys = layout(look.symbols, look.w, look.h);
    let row_h = keys.first().map_or(40.0, |(_, r)| r[3]);
    for (i, (key, rect)) in keys.iter().enumerate() {
        if *key == Key::Gap {
            continue;
        }
        let held = look.held == Some(i);
        let fill = match key {
            _ if held => paint(0.45, 0.45, 0.52, 1.0),
            Key::Enter => paint(0.16, 0.42, 0.85, 1.0),
            Key::Shift if look.shift => paint(0.16, 0.42, 0.85, 1.0),
            Key::Char(_) | Key::Space => paint(0.26, 0.26, 0.30, 1.0),
            _ => paint(0.17, 0.17, 0.20, 1.0),
        };
        rounded(&mut pm, *rect, 6.0, &fill);
        if let Some(font) = font {
            let size = match key {
                Key::Char(_) => (row_h * 0.5).min(28.0),
                _ => (row_h * 0.34).min(18.0),
            };
            text(
                &mut pm,
                font,
                &label(*key, look),
                rect[0] + rect[2] / 2.0,
                rect[1] + rect[3] / 2.0,
                size,
            );
        }
    }
    pm
}

fn draw_bar(w: i32, h: i32) -> Pixmap {
    let mut pm = Pixmap::new(w.max(1) as u32, h.max(1) as u32).unwrap();
    let bw = BTN_W as f32;
    let bh = h as f32;
    let back = paint(0.0, 0.0, 0.0, 0.62);
    let line = paint(1.0, 1.0, 1.0, 0.92);
    let stroke = Stroke {
        width: 2.0,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    // Keyboard button: a key outline with three rows of dots.
    rounded(&mut pm, [0.0, 0.0, bw, bh], 10.0, &back);
    let (kx, ky, kw, kh) = (bw * 0.2, bh * 0.25, bw * 0.6, bh * 0.5);
    let mut pb = PathBuilder::new();
    pb.push_rect(Rect::from_xywh(kx, ky, kw, kh).unwrap());
    if let Some(path) = pb.finish() {
        pm.stroke_path(&path, &line, &stroke, Transform::identity(), None);
    }
    for row in 0..2 {
        for col in 0..5 {
            let x = kx + kw * (0.14 + col as f32 * 0.18);
            let y = ky + kh * (0.3 + row as f32 * 0.3);
            rounded(&mut pm, [x - 1.5, y - 1.5, 3.0, 3.0], 1.0, &line);
        }
    }
    let space_y = ky + kh * 0.82;
    rounded(
        &mut pm,
        [kx + kw * 0.3, space_y - 1.0, kw * 0.4, 2.0],
        1.0,
        &line,
    );
    // Close button: an X.
    let x0 = bw + MARGIN as f32;
    rounded(&mut pm, [x0, 0.0, bw, bh], 10.0, &back);
    let (cx, cy, g) = (x0 + bw / 2.0, bh / 2.0, bh * 0.2);
    let mut pb = PathBuilder::new();
    pb.move_to(cx - g, cy - g);
    pb.line_to(cx + g, cy + g);
    pb.move_to(cx + g, cy - g);
    pb.line_to(cx - g, cy + g);
    if let Some(path) = pb.finish() {
        pm.stroke_path(&path, &line, &stroke, Transform::identity(), None);
    }
    pm
}

/// Which character each keycode of the live keymap types, on its first two
/// levels, so the keyboard types the right thing whatever layout is set.
fn char_map(state: &mut LiviState) -> HashMap<char, (u32, bool)> {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return HashMap::new();
    };
    keyboard.with_xkb_state(state, |ctx| {
        let xkb = ctx.xkb().lock().unwrap();
        // SAFETY: the keymap is only borrowed inside this call, under the lock.
        let keymap = unsafe { xkb.keymap() };
        chars_of(keymap, xkb.active_layout().0)
    })
}

fn chars_of(keymap: &xkb::Keymap, layout: u32) -> HashMap<char, (u32, bool)> {
    let mut map = HashMap::new();
    for code in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        for level in 0..2 {
            for sym in keymap.key_get_syms_by_level(Keycode::new(code), layout, level) {
                if let Some(c) = sym.key_char() {
                    map.entry(c).or_insert((code, level == 1));
                }
            }
        }
    }
    map
}

fn send(state: &mut LiviState, code: u32, shift: bool, time: u32) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let key = |state: &mut LiviState, code: u32, pressed: KeyState| {
        keyboard.input::<(), _>(
            state,
            Keycode::new(code),
            pressed,
            SERIAL_COUNTER.next_serial(),
            time,
            |_, _, _| FilterResult::Forward,
        );
    };
    let shift_code = KEY_LEFTSHIFT + EVDEV_TO_XKB;
    if shift {
        key(state, shift_code, KeyState::Pressed);
    }
    key(state, code, KeyState::Pressed);
    key(state, code, KeyState::Released);
    if shift {
        key(state, shift_code, KeyState::Released);
    }
}

fn type_char(state: &mut LiviState, c: char, time: u32) {
    if state.osk.chars.is_none() {
        state.osk.chars = Some(char_map(state));
    }
    match state.osk.chars.as_ref().and_then(|m| m.get(&c)).copied() {
        Some((code, shift)) => send(state, code, shift, time),
        None => log::warn!("on-screen keyboard: the keymap has no key for {c:?}"),
    }
}

fn press(state: &mut LiviState, key: Key, time: u32) {
    match key {
        Key::Char(c) => {
            let c = if state.osk.shift && !state.osk.symbols {
                c.to_ascii_uppercase()
            } else {
                c
            };
            type_char(state, c, time);
            state.osk.shift = false;
        }
        Key::Shift => state.osk.shift = !state.osk.shift,
        Key::Back => send(state, KEY_BACKSPACE + EVDEV_TO_XKB, false, time),
        Key::Space => send(state, KEY_SPACE + EVDEV_TO_XKB, false, time),
        Key::Enter => send(state, KEY_ENTER + EVDEV_TO_XKB, false, time),
        Key::Layer => {
            state.osk.symbols = !state.osk.symbols;
            state.osk.shift = false;
        }
        Key::Hide => {
            state.osk.open = false;
            fit(state);
        }
        Key::Gap => {}
    }
}

fn inside(r: [f32; 4], x: f32, y: f32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

/// A touch or click at global (`lx`, `ly`). True when the keyboard took it.
pub fn touch_down(state: &mut LiviState, id: u32, lx: f64, ly: f64, time: u32) -> bool {
    let Some(show) = show(state) else {
        return false;
    };
    let Some((sx, sw, sh)) = screen(state) else {
        return false;
    };
    let (x, y) = ((lx - f64::from(sx)) as f32, ly as f32);
    if x < 0.0 || x >= sw as f32 {
        return false;
    }
    match show {
        Show::Bar => {
            let (bx, by, _, bh) = bar_rect(sw, sh);
            let (bx, by, bh) = (bx as f32, by as f32, bh as f32);
            let bw = BTN_W as f32;
            if inside([bx, by, bw, bh], x, y) {
                state.osk.open = true;
                state.osk.owned.push(id);
                fit(state);
                return true;
            }
            if inside([bx + bw + MARGIN as f32, by, bw, bh], x, y) {
                state.osk.owned.push(id);
                if let Some(app) = focused_app(state) {
                    log::info!("on-screen bar: closing the app window");
                    state.toplevels[app].toplevel.send_close();
                }
                return true;
            }
            false
        }
        Show::Keys => {
            let kh = keyboard_height(sh);
            let top = (sh - kh) as f32;
            if y < top {
                return false;
            }
            state.osk.owned.push(id);
            let keys = layout(state.osk.symbols, sw, kh);
            if let Some(i) = keys.iter().position(|(_, r)| inside(*r, x, y - top)) {
                state.osk.held = Some((id, i));
                press(state, keys[i].0, time);
            }
            crate::host::damage_all(state);
            true
        }
    }
}

/// True when the touch `id` belongs to the keyboard.
pub fn owns(state: &LiviState, id: u32) -> bool {
    state.osk.owned.contains(&id)
}

pub fn touch_up(state: &mut LiviState, id: u32) -> bool {
    if !owns(state, id) {
        return false;
    }
    state.osk.owned.retain(|&t| t != id);
    if state.osk.held.is_some_and(|(t, _)| t == id) {
        state.osk.held = None;
        crate::host::damage_all(state);
    }
    true
}

pub fn cancel(state: &mut LiviState) {
    state.osk.owned.retain(|&t| t == MOUSE);
    if state.osk.held.is_some_and(|(t, _)| t != MOUSE) {
        state.osk.held = None;
        crate::host::damage_all(state);
    }
}

/// A mouse button at the pointer. True when the keyboard took it.
pub fn click(state: &mut LiviState, pressed: bool, time: u32) -> bool {
    if pressed {
        let (lx, ly) = state.host.pointer_pos;
        touch_down(state, MOUSE, lx, ly, time)
    } else {
        touch_up(state, MOUSE)
    }
}

/// An app window went away: put the keyboard away with it.
pub fn app_gone(state: &mut LiviState) {
    state.osk.open = false;
    state.osk.shift = false;
    state.osk.held = None;
    state.osk.owned.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_fills_the_width_and_keys_stay_inside() {
        for symbols in [false, true] {
            for row in rows(symbols) {
                let units: f32 = row.iter().map(|(_, u)| u).sum();
                assert!((units - 10.0).abs() < 1e-4, "{row:?}");
            }
            let (w, h) = (800, keyboard_height(480));
            for (key, [x, y, kw, kh]) in layout(symbols, w, h) {
                assert!(x >= 0.0 && y >= 0.0, "{key:?}");
                assert!(
                    x + kw <= w as f32 + 0.01 && y + kh <= h as f32 + 0.01,
                    "{key:?}"
                );
                assert!(kw > 20.0 && kh > 20.0, "{key:?} too small");
            }
        }
    }

    #[test]
    fn a_tap_finds_one_key() {
        let keys = layout(false, 800, 200);
        let (_, q) = keys[0];
        let hits: Vec<_> = keys
            .iter()
            .filter(|(_, r)| inside(*r, q[0] + 2.0, q[1] + 2.0))
            .collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, Key::Char('q'));
    }

    #[test]
    fn the_keyboard_keeps_room_above_it() {
        assert_eq!(keyboard_height(480), 201);
        assert_eq!(keyboard_height(300), 150);
        assert_eq!(keyboard_height(1080), 320);
    }

    fn keymap(layout: &str) -> xkb::Keymap {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(
            &ctx,
            "",
            "pc105",
            layout,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("keymap")
    }

    #[test]
    fn every_key_types_its_character_on_us_and_uk_layouts() {
        for layout in ["us", "gb"] {
            let map = chars_of(&keymap(layout), 0);
            for symbols in [false, true] {
                for row in rows(symbols) {
                    for (key, _) in row {
                        if let Key::Char(c) = key {
                            assert!(map.contains_key(&c), "{layout}: no key for {c:?}");
                            assert!(map.contains_key(&c.to_ascii_uppercase()), "{layout}: {c:?}");
                        }
                    }
                }
            }
            assert_eq!(map[&'q'], (16 + EVDEV_TO_XKB, false), "{layout}");
            assert_eq!(map[&'Q'], (16 + EVDEV_TO_XKB, true), "{layout}");
        }
        // The two layouts put @ and " on different keys.
        let (us, gb) = (chars_of(&keymap("us"), 0), chars_of(&keymap("gb"), 0));
        assert_eq!(us[&'@'], (3 + EVDEV_TO_XKB, true));
        assert_eq!(gb[&'@'], (40 + EVDEV_TO_XKB, true));
        assert_eq!(gb[&'"'], (3 + EVDEV_TO_XKB, true));
    }

    #[test]
    fn draws_the_keyboard_and_the_bar() {
        let font = crate::deco::load_font();
        for symbols in [false, true] {
            let look = Look {
                show: Show::Keys,
                w: 800,
                h: keyboard_height(480),
                symbols,
                shift: !symbols,
                held: Some(4),
            };
            let pm = draw_keys(&look, font.as_ref());
            assert_eq!((pm.width(), pm.height()), (800, 201));
            if let Ok(dir) = std::env::var("LIVI_OSK_PNG") {
                pm.save_png(format!("{dir}/osk-{symbols}.png")).unwrap();
            }
        }
        let bar = draw_bar(2 * BTN_W + MARGIN, BTN_H);
        if let Ok(dir) = std::env::var("LIVI_OSK_PNG") {
            bar.save_png(format!("{dir}/osk-bar.png")).unwrap();
        }
    }
}
