//! In-memory tray icon rendering (no image decoder / font files needed).
//!
//! The icon is a 32x32 RGBA bitmap: a battery outline, a proportional fill,
//! and pixel-font digits (or `-`, `Z`, `?`, `!` for special states).

use tray_icon::{BadIcon, Icon};

use crate::protocol::BatteryState;

pub const ICON_SIZE: u32 = 32;
const W: i32 = ICON_SIZE as i32;
const H: i32 = ICON_SIZE as i32;

// Battery geometry.
const BODY_X: i32 = 1;
const BODY_Y: i32 = 4;
const BODY_W: i32 = 27;
const BODY_H: i32 = 24;
const INNER_X: i32 = 3;
const INNER_Y: i32 = 6;
const INNER_W: i32 = 23;
const INNER_H: i32 = 20;
const OUTLINE: i32 = 2;

const C_GREEN: [u8; 4] = [52, 199, 89, 255];
const C_AMBER: [u8; 4] = [245, 166, 35, 255];
const C_RED: [u8; 4] = [239, 68, 68, 255];
const C_CYAN: [u8; 4] = [56, 189, 248, 255];
const C_YELLOW: [u8; 4] = [250, 204, 21, 255];
const C_GREY: [u8; 4] = [158, 158, 158, 255];
const C_LIGHT_GREY: [u8; 4] = [214, 214, 214, 255];
const C_WHITE: [u8; 4] = [255, 255, 255, 255];
const C_INNER_BG: [u8; 4] = [18, 22, 30, 235];
const C_SHADOW: [u8; 4] = [0, 0, 0, 230];

/// 3x5 pixel font.
const GLYPHS: &[(char, [&str; 5])] = &[
    ('0', ["111", "101", "101", "101", "111"]),
    ('1', ["010", "110", "010", "010", "111"]),
    ('2', ["111", "001", "111", "100", "111"]),
    ('3', ["111", "001", "111", "001", "111"]),
    ('4', ["101", "101", "111", "001", "001"]),
    ('5', ["111", "100", "111", "001", "111"]),
    ('6', ["111", "100", "111", "101", "111"]),
    ('7', ["111", "001", "010", "010", "010"]),
    ('8', ["111", "101", "111", "101", "111"]),
    ('9', ["111", "101", "111", "001", "111"]),
    ('-', ["000", "000", "111", "000", "000"]),
    ('?', ["111", "001", "011", "000", "010"]),
    ('!', ["010", "010", "010", "000", "010"]),
    ('Z', ["111", "001", "010", "100", "111"]),
];

/// 7x9 lightning bolt.
const BOLT: [&str; 9] = [
    "..###..", ".###...", "###....", "#######", "..###..", ".###...", "###....", "##.....",
    "#......",
];

struct Canvas {
    pixels: Vec<u8>,
}

impl Canvas {
    fn new() -> Self {
        Self {
            pixels: vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize],
        }
    }

    fn put(&mut self, x: i32, y: i32, color: [u8; 4]) {
        if x < 0 || y < 0 || x >= W || y >= H {
            return;
        }
        let idx = ((y as u32 * ICON_SIZE + x as u32) * 4) as usize;
        self.pixels[idx..idx + 4].copy_from_slice(&color);
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
        for yy in y..(y + h) {
            for xx in x..(x + w) {
                self.put(xx, yy, color);
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, t: i32, color: [u8; 4]) {
        self.fill_rect(x, y, w, t, color); // top
        self.fill_rect(x, y + h - t, w, t, color); // bottom
        self.fill_rect(x, y, t, h, color); // left
        self.fill_rect(x + w - t, y, t, h, color); // right
    }

    fn draw_pattern(&mut self, pattern: &[&str], x: i32, y: i32, scale: i32, color: [u8; 4]) {
        for (row, line) in pattern.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                if ch == '#' || ch == '1' {
                    self.fill_rect(
                        x + col as i32 * scale,
                        y + row as i32 * scale,
                        scale,
                        scale,
                        color,
                    );
                }
            }
        }
    }

    fn draw_text_centered(&mut self, text: &str, scale: i32, color: [u8; 4]) {
        let n = text.chars().count() as i32;
        if n == 0 {
            return;
        }
        let text_w = (n * 3 + (n - 1)) * scale;
        let text_h = 5 * scale;
        let start_x = INNER_X + (INNER_W - text_w) / 2;
        let start_y = INNER_Y + (INNER_H - text_h) / 2;
        // Shadow first (offset by 1px), then the actual glyphs.
        for &(ox, oy, c) in &[(1, 1, C_SHADOW), (0, 0, color)] {
            for (i, ch) in text.chars().enumerate() {
                if let Some((_, pattern)) = GLYPHS.iter().find(|(g, _)| *g == ch) {
                    let gx = start_x + (i as i32) * 4 * scale + ox;
                    let gy = start_y + oy;
                    self.draw_pattern(pattern, gx, gy, scale, c);
                }
            }
        }
    }

    fn draw_bolt(&mut self, x: i32, y: i32, scale: i32) {
        // Shadow first, then yellow bolt.
        self.draw_pattern(&BOLT, x + 1, y + 1, scale, C_SHADOW);
        self.draw_pattern(&BOLT, x, y, scale, C_YELLOW);
    }

    fn draw_bolt_centered(&mut self, scale: i32) {
        let bolt_w = 7 * scale;
        let bolt_h = 9 * scale;
        let x = INNER_X + (INNER_W - bolt_w) / 2;
        let y = INNER_Y + (INNER_H - bolt_h) / 2;
        self.draw_bolt(x, y, scale);
    }

    fn clear_corners(&mut self, x: i32, y: i32, w: i32, h: i32) {
        for &(cx, cy) in &[
            (x, y),
            (x + w - 1, y),
            (x, y + h - 1),
            (x + w - 1, y + h - 1),
        ] {
            self.put(cx, cy, [0, 0, 0, 0]);
        }
    }
}

fn level_color(percent: u8) -> [u8; 4] {
    if percent <= 20 {
        C_RED
    } else if percent <= 40 {
        C_AMBER
    } else {
        C_GREEN
    }
}

fn draw_battery_shell(canvas: &mut Canvas, outline: [u8; 4], fill: Option<(u8, [u8; 4])>) {
    // Terminal nub.
    canvas.fill_rect(BODY_X + BODY_W, 11, 3, 10, outline);
    // Shell outline + dark inner background.
    canvas.stroke_rect(BODY_X, BODY_Y, BODY_W, BODY_H, OUTLINE, outline);
    canvas.fill_rect(INNER_X, INNER_Y, INNER_W, INNER_H, C_INNER_BG);
    canvas.clear_corners(BODY_X, BODY_Y, BODY_W, BODY_H);

    if let Some((percent, color)) = fill {
        let fill_w = ((INNER_W as u32 * percent.min(100) as u32 + 50) / 100) as i32;
        if fill_w > 0 {
            canvas.fill_rect(INNER_X, INNER_Y, fill_w, INNER_H, color);
        }
    }
}

/// Render the RGBA bitmap for a state.
pub fn render_rgba(state: &BatteryState) -> Vec<u8> {
    let mut canvas = Canvas::new();

    match state {
        BatteryState::Discharging { percent, .. } => {
            let color = level_color(*percent);
            draw_battery_shell(&mut canvas, color, Some((*percent, color)));
            let text = percent.to_string();
            let scale = if text.len() >= 3 { 2 } else { 3 };
            canvas.draw_text_centered(&text, scale, C_WHITE);
        }
        BatteryState::Charging { percent } => {
            draw_battery_shell(&mut canvas, C_CYAN, percent.map(|p| (p, C_CYAN)));
            match percent {
                Some(p) => {
                    let text = p.to_string();
                    let scale = if text.len() >= 3 { 2 } else { 3 };
                    canvas.draw_text_centered(&text, scale, C_WHITE);
                    // Small lightning badge in the top-right corner.
                    canvas.draw_bolt(24, 0, 1);
                }
                None => {
                    canvas.draw_bolt_centered(2);
                }
            }
        }
        BatteryState::Sleeping { last_percent } => {
            draw_battery_shell(&mut canvas, C_GREY, last_percent.map(|p| (p, C_GREY)));
            match last_percent {
                Some(p) => {
                    let text = p.to_string();
                    let scale = if text.len() >= 3 { 2 } else { 3 };
                    canvas.draw_text_centered(&text, scale, C_LIGHT_GREY);
                }
                None => {
                    canvas.draw_text_centered("Z", 3, C_LIGHT_GREY);
                }
            }
        }
        BatteryState::Offline => {
            draw_battery_shell(&mut canvas, C_GREY, None);
            canvas.draw_text_centered("-", 3, C_LIGHT_GREY);
        }
        BatteryState::Error(_) => {
            draw_battery_shell(&mut canvas, C_RED, None);
            canvas.draw_text_centered("!", 3, C_RED);
        }
    }

    canvas.pixels
}

/// Build a `tray_icon::Icon` for the given state.
pub fn render_icon(state: &BatteryState) -> Result<Icon, BadIcon> {
    Icon::from_rgba(render_rgba(state), ICON_SIZE, ICON_SIZE)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Tooltip text, e.g. `ATK A9 Plus: 78% (星闪)`.
pub fn tooltip_text(device_name: &str, state: &BatteryState) -> String {
    match state {
        BatteryState::Discharging { percent, link } => {
            format!("{}: {}% ({})", device_name, percent, link.label())
        }
        BatteryState::Charging { percent: Some(p) } => {
            format!("{}: 充电中 {}%", device_name, p)
        }
        BatteryState::Charging { percent: None } => format!("{}: 充电中", device_name),
        BatteryState::Sleeping {
            last_percent: Some(p),
        } => format!("{}: 休眠中 (上次 {}%)", device_name, p),
        BatteryState::Sleeping { last_percent: None } => format!("{}: 休眠中", device_name),
        BatteryState::Offline => format!("{}: 离线", device_name),
        BatteryState::Error(e) => format!("{}: 错误 - {}", device_name, truncate_chars(e, 80)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::LinkType;

    fn non_transparent_count(rgba: &[u8]) -> usize {
        rgba.chunks_exact(4).filter(|px| px[3] > 0).count()
    }

    #[test]
    fn renders_valid_rgba_of_expected_size() {
        let states = [
            BatteryState::Discharging {
                percent: 78,
                link: LinkType::NearLink,
            },
            BatteryState::Charging { percent: Some(50) },
            BatteryState::Charging { percent: None },
            BatteryState::Sleeping {
                last_percent: Some(42),
            },
            BatteryState::Sleeping { last_percent: None },
            BatteryState::Offline,
            BatteryState::Error("busy".into()),
        ];
        for state in &states {
            let rgba = render_rgba(state);
            assert_eq!(rgba.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
            assert!(
                non_transparent_count(&rgba) > 100,
                "state {:?} rendered empty",
                state
            );
            assert!(render_icon(state).is_ok());
        }
    }

    #[test]
    fn different_percentages_produce_different_bitmaps() {
        let a = render_rgba(&BatteryState::Discharging {
            percent: 78,
            link: LinkType::NearLink,
        });
        let b = render_rgba(&BatteryState::Discharging {
            percent: 21,
            link: LinkType::Wireless24G,
        });
        assert_ne!(a, b);
    }

    #[test]
    fn different_states_produce_different_bitmaps() {
        let offline = render_rgba(&BatteryState::Offline);
        let error = render_rgba(&BatteryState::Error("x".into()));
        let sleeping = render_rgba(&BatteryState::Sleeping { last_percent: None });
        let charging = render_rgba(&BatteryState::Charging { percent: None });
        assert_ne!(offline, error);
        assert_ne!(offline, sleeping);
        assert_ne!(offline, charging);
    }

    #[test]
    fn tooltip_matches_required_examples() {
        assert_eq!(
            tooltip_text(
                "ATK A9 Plus",
                &BatteryState::Discharging {
                    percent: 78,
                    link: LinkType::NearLink
                }
            ),
            "ATK A9 Plus: 78% (星闪)"
        );
        assert_eq!(
            tooltip_text(
                "ATK A9 Plus",
                &BatteryState::Discharging {
                    percent: 78,
                    link: LinkType::Wireless24G
                }
            ),
            "ATK A9 Plus: 78% (2.4G)"
        );
        assert_eq!(
            tooltip_text("ATK A9 Plus", &BatteryState::Charging { percent: Some(60) }),
            "ATK A9 Plus: 充电中 60%"
        );
        assert_eq!(
            tooltip_text(
                "ATK A9 Plus",
                &BatteryState::Sleeping {
                    last_percent: Some(78)
                }
            ),
            "ATK A9 Plus: 休眠中 (上次 78%)"
        );
        assert_eq!(
            tooltip_text("ATK A9 Plus", &BatteryState::Offline),
            "ATK A9 Plus: 离线"
        );
    }
}
