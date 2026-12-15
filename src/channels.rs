//! Built-in live animated Leonida Broadcast Channels (100% no_std, always available with zero
//! external dependencies, plus SMPTE test card for TV screen alignment).

use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BroadcastChannel {
    Synthwave,
    Smpte,
    LeonidaNews,
}

impl BroadcastChannel {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Synthwave => "Vice City Synthwave",
            Self::Smpte => "SMPTE HD Test Card",
            Self::LeonidaNews => "Leonida 24/7 News & Weather",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Synthwave => "synthwave",
            Self::Smpte => "smpte",
            Self::LeonidaNews => "news",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "smpte" | "bars" | "test" => Self::Smpte,
            "news" | "weather" | "leonida" => Self::LeonidaNews,
            _ => Self::Synthwave,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Synthwave => Self::Smpte,
            Self::Smpte => Self::LeonidaNews,
            Self::LeonidaNews => Self::Synthwave,
        }
    }
}

/// Renders one animated broadcast frame (`w × h` RGBA8) into `buf`.
pub fn render_channel(
    ch: BroadcastChannel,
    w: u32,
    h: u32,
    tick: u32,
    game_hour: u8,
    game_min: u8,
    buf: &mut Vec<u8>,
) {
    let need = (w as usize) * (h as usize) * 4;
    if buf.len() != need {
        buf.resize(need, 255);
    }
    match ch {
        BroadcastChannel::Smpte => render_smpte(w, h, tick, buf),
        BroadcastChannel::Synthwave => render_synthwave(w, h, tick, buf),
        BroadcastChannel::LeonidaNews => render_news(w, h, tick, game_hour, game_min, buf),
    }
}

fn render_smpte(w: u32, h: u32, tick: u32, buf: &mut [u8]) {
    const TOP_BARS: [[u8; 3]; 7] = [
        [192, 192, 192], // Gray
        [192, 192, 0],   // Yellow
        [0, 192, 192],   // Cyan
        [0, 192, 0],     // Green
        [192, 0, 192],   // Magenta
        [192, 0, 0],     // Red
        [0, 0, 192],     // Blue
    ];
    const MID_BARS: [[u8; 3]; 7] = [
        [0, 0, 192],
        [19, 19, 19],
        [192, 0, 192],
        [19, 19, 19],
        [0, 192, 192],
        [19, 19, 19],
        [192, 192, 192],
    ];
    let split1 = (h * 67) / 100;
    let split2 = (h * 75) / 100;
    let pulse_x = ((tick as u32 * 5) % w.max(1)) as usize;

    for y in 0..h as usize {
        let row = &mut buf[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        for x in 0..w as usize {
            let mut rgb = if (y as u32) < split1 {
                TOP_BARS[(x * 7) / (w as usize).max(1)]
            } else if (y as u32) < split2 {
                MID_BARS[(x * 7) / (w as usize).max(1)]
            } else {
                let seg = (x * 6) / (w as usize).max(1);
                match seg {
                    0 => [0, 33, 76],
                    1 => [255, 255, 255],
                    2 => [50, 0, 106],
                    3 => [19, 19, 19],
                    4 => [9, 9, 9],
                    _ => [29, 29, 29],
                }
            };
            // Subtle white border frame + moving sync bar so user sees live motion immediately.
            if x < 4 || x + 4 >= w as usize || y < 4 || y + 4 >= h as usize {
                rgb = [240, 240, 255];
            } else if y > split2 as usize + 6 && y < split2 as usize + 14 && x.abs_diff(pulse_x) < 18 {
                rgb = [56, 232, 255];
            }
            let o = x * 4;
            row[o] = rgb[0];
            row[o + 1] = rgb[1];
            row[o + 2] = rgb[2];
            row[o + 3] = 255;
        }
    }
}

fn render_synthwave(w: u32, h: u32, tick: u32, buf: &mut [u8]) {
    let horizon = (h * 56) / 100;
    let cx = (w as i32) / 2;
    let sun_cy = (horizon as i32) - (h as i32) / 9;
    let sun_r = (h as i32) / 5;
    let sun_r2 = sun_r * sun_r;
    let scroll = (tick % 64) as i32;

    for y in 0..h as usize {
        let row = &mut buf[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        let yi = y as i32;
        if (y as u32) < horizon {
            // Vice City neon sunset sky gradient (deep violet -> magenta -> warm coral).
            let t = (y * 255) / (horizon as usize).max(1);
            let sky_r = (24 + (t * 210) / 255).min(255) as u8;
            let sky_g = (10 + (t * 62) / 255).min(255) as u8;
            let sky_b = (68 + ((255 - t) * 120) / 255).min(255) as u8;
            let dy = yi - sun_cy;
            let dy2 = dy * dy;
            for x in 0..w as usize {
                let mut rgb = [sky_r, sky_g, sky_b];
                let dx = x as i32 - cx;
                if dx * dx + dy2 <= sun_r2 {
                    // Striped retro sun disc.
                    let stripe = yi > sun_cy && ((yi - sun_cy + (tick as i32 / 4)) % 10) < 3;
                    if !stripe {
                        let st = ((yi - (sun_cy - sun_r)).clamp(0, sun_r * 2) * 255) / (sun_r * 2).max(1);
                        rgb = [255, (230 - (st * 155) / 255).max(50) as u8, (90 + (st * 90) / 255).min(220) as u8];
                    }
                } else if y < (horizon as usize * 2 / 3) && ((x * 37 + y * 97) % 193 == 0) {
                    // Twinkling stars
                    let b = if ((x + tick as usize / 6) & 3) == 0 { 255 } else { 150 };
                    rgb = [b, b, 255];
                }
                let o = x * 4;
                row[o] = rgb[0];
                row[o + 1] = rgb[1];
                row[o + 2] = rgb[2];
                row[o + 3] = 255;
            }
        } else {
            // Scrolling neon cyan/magenta perspective grid.
            let gy = (yi - horizon as i32).max(1);
            let z_band = ((1800 / (gy + 6)) + scroll) % 24;
            let horiz_line = z_band < 2 || gy <= 2;
            for x in 0..w as usize {
                let dx = x as i32 - cx;
                let gx = (dx * 160) / (gy + 12);
                let vert_line = (gx.rem_euclid(36)) < 2;
                let rgb = if gy <= 2 {
                    [255, 80, 220]
                } else if horiz_line || vert_line {
                    let fade = (80 + (gy * 175) / ((h - horizon).max(1) as i32)).min(255) as u8;
                    [fade / 3, fade, 255]
                } else {
                    [14, 8, 28]
                };
                let o = x * 4;
                row[o] = rgb[0];
                row[o + 1] = rgb[1];
                row[o + 2] = rgb[2];
                row[o + 3] = 255;
            }
        }
    }
}

fn render_news(w: u32, h: u32, tick: u32, game_hour: u8, game_min: u8, buf: &mut [u8]) {
    let header_h = (h * 16) / 100;
    let ticker_y = (h * 82) / 100;
    let sweep = ((tick * 4) % w.max(1)) as i32;
    let is_night = game_hour >= 20 || game_hour < 6;
    let bg_top = if is_night { [12u8, 22, 48] } else { [18u8, 52, 98] };
    let bg_bot = if is_night { [6u8, 12, 28] } else { [12u8, 28, 62] };

    for y in 0..h as usize {
        let row = &mut buf[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        let yu = y as u32;
        for x in 0..w as usize {
            let rgb = if yu < header_h {
                // Red/navy Leonida Breaking News banner
                if x < (w as usize / 4) {
                    [196, 24, 38]
                } else {
                    [16, 28, 56]
                }
            } else if yu >= ticker_y {
                // Animated scrolling ticker bar
                let stripe = ((x as u32 + tick * 3) / 28) % 2 == 0;
                if yu < ticker_y + 4 {
                    [255, 196, 0]
                } else if stripe {
                    [22, 34, 64]
                } else {
                    [30, 46, 84]
                }
            } else {
                // Weather radar & time-of-day backdrop
                let t = ((y as u32 - header_h) * 255) / (ticker_y - header_h).max(1);
                let mut c = [
                    ((bg_top[0] as u32 * (255 - t) + bg_bot[0] as u32 * t) / 255) as u8,
                    ((bg_top[1] as u32 * (255 - t) + bg_bot[1] as u32 * t) / 255) as u8,
                    ((bg_top[2] as u32 * (255 - t) + bg_bot[2] as u32 * t) / 255) as u8,
                ];
                // Subtle radar grid + live sweep line
                if x % 32 == 0 || y % 32 == 0 {
                    c[1] = c[1].saturating_add(28);
                    c[2] = c[2].saturating_add(36);
                }
                if (x as i32 - sweep).abs() < 3 {
                    c = [64, 240, 190];
                }
                // Live clock progress bar in upper-right panel
                let mins_of_day = (game_hour as u32) * 60 + (game_min as u32);
                let bar_y = header_h + 24;
                if yu >= bar_y && yu < bar_y + 10 && x >= (w as usize * 60 / 100) && x < (w as usize * 92 / 100) {
                    let frac = (x - w as usize * 60 / 100) * 1440 / (w as usize * 32 / 100).max(1);
                    c = if (frac as u32) <= mins_of_day { [255, 200, 48] } else { [40, 56, 88] };
                }
                c
            };
            let o = x * 4;
            row[o] = rgb[0];
            row[o + 1] = rgb[1];
            row[o + 2] = rgb[2];
            row[o + 3] = 255;
        }
    }
}
