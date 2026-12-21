//! 星際牛仔 777 — replay GIF renderer.
//!
//! Pure rendering: takes a settled `SpinOutcome` (the server's truth from
//! the domain event log) plus bet/balances and the web assets directory,
//! and produces an animated GIF re-enacting the frontend performance:
//! shuffle -> reels stop left to right -> payline highlight -> win banner.
//! The shuffle symbols are derived deterministically from the event id, so
//! the same spin always renders the same GIF.

use ab_glyph::{FontArc, PxScale};
use image::{imageops, Rgba, RgbaImage};
use imageproc::drawing::{
    draw_filled_rect_mut, draw_hollow_circle_mut, draw_hollow_rect_mut, draw_line_segment_mut,
    draw_text_mut, text_size,
};
use imageproc::rect::Rect;
use slot_core::{SpinOutcome, SymbolId, PAYLINES, SYMBOLS};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const WIDTH: u32 = 540;
pub const HEIGHT: u32 = 960;
pub const FRAMES: usize = 29;
/// Frame delay in centiseconds (~12 fps).
const DELAY_CS: u16 = 8;
/// Reels stop at these frame indices (~0.8s / 1.1s / 1.4s).
const STOP_FRAMES: [usize; 3] = [10, 13, 17];
/// Payline highlight starts once every reel has stopped.
const HIGHLIGHT_FRAME: usize = 17;
/// Win/surge banner appears here (~1.8s) and holds to the end.
const BANNER_FRAME: usize = 22;

const PINK: Rgba<u8> = Rgba([255, 46, 151, 255]);
const CYAN: Rgba<u8> = Rgba([0, 240, 255, 255]);
const GOLD: Rgba<u8> = Rgba([255, 209, 92, 255]);
const WHITE: Rgba<u8> = Rgba([255, 246, 249, 255]);
const PANEL: Rgba<u8> = Rgba([18, 10, 28, 220]);

pub struct ReplayInput<'a> {
    pub outcome: &'a SpinOutcome,
    pub bet: i64,
    pub balance_before: i64,
    pub balance_after: i64,
    /// Directory containing sprites/, backgrounds/, fonts/ (web/assets).
    pub assets_dir: &'a Path,
    /// Shuffle seed source; same event id -> same shuffle.
    pub event_id: &'a str,
}

fn sprite_file(sym: SymbolId) -> &'static str {
    match sym {
        SymbolId::Seven77 => "sym_777.png",
        SymbolId::Ufo => "sym_ufo.png",
        SymbolId::Raygun => "sym_raygun.png",
        SymbolId::Hat => "sym_hat.png",
        SymbolId::Star => "sym_star.png",
        SymbolId::Cactus => "sym_cactus.png",
        SymbolId::Horseshoe => "sym_horseshoe.png",
        SymbolId::Flask => "sym_flask.png",
    }
}

struct Assets {
    background: RgbaImage,
    sprites: HashMap<&'static str, RgbaImage>,
    font: FontArc,
    font_num: FontArc,
}

fn load_assets(dir: &Path) -> Result<Assets, String> {
    let bg = image::open(dir.join("backgrounds/desert_night.png"))
        .map_err(|e| format!("background: {e}"))?
        .to_rgba8();
    // Cover-crop the background to the canvas aspect, then darken it so the
    // grid and HUD stay readable (and the GIF palette stays small).
    let (bw, bh) = bg.dimensions();
    let scale = (WIDTH as f32 / bw as f32).max(HEIGHT as f32 / bh as f32);
    let (nw, nh) = ((bw as f32 * scale).ceil() as u32, (bh as f32 * scale).ceil() as u32);
    let resized = imageops::resize(&bg, nw, nh, imageops::FilterType::Triangle);
    let mut background = imageops::crop_imm(
        &resized,
        (nw - WIDTH) / 2,
        (nh - HEIGHT) / 2,
        WIDTH,
        HEIGHT,
    )
    .to_image();
    for px in background.pixels_mut() {
        px[0] = (px[0] as u32 * 55 / 100) as u8;
        px[1] = (px[1] as u32 * 55 / 100) as u8;
        px[2] = (px[2] as u32 * 65 / 100) as u8;
        px[3] = 255;
    }

    let mut sprites = HashMap::new();
    for def in SYMBOLS {
        let img = image::open(dir.join("sprites").join(sprite_file(def.id)))
            .map_err(|e| format!("sprite {}: {e}", def.id.as_str()))?
            .to_rgba8();
        let img = imageops::resize(&img, CELL - 16, CELL - 16, imageops::FilterType::Triangle);
        sprites.insert(def.id.as_str(), img);
    }

    let font = FontArc::try_from_vec(
        std::fs::read(dir.join("fonts/ChakraPetch-Bold.ttf"))
            .map_err(|e| format!("font: {e}"))?,
    )
    .map_err(|e| format!("font parse: {e}"))?;
    let font_num = FontArc::try_from_vec(
        std::fs::read(dir.join("fonts/SpaceMono-Bold.ttf"))
            .map_err(|e| format!("font_num: {e}"))?,
    )
    .map_err(|e| format!("font_num parse: {e}"))?;

    Ok(Assets { background, sprites, font, font_num })
}

// Grid geometry: 3x3 cells centered horizontally, panel below the HUD.
const CELL: u32 = 150;
const GRID_X: i32 = (WIDTH as i32 - CELL as i32 * 3) / 2;
const GRID_Y: i32 = 250;

fn cell_center(reel: usize, row: usize) -> (f32, f32) {
    (
        GRID_X as f32 + reel as f32 * CELL as f32 + CELL as f32 / 2.0,
        GRID_Y as f32 + row as f32 * CELL as f32 + CELL as f32 / 2.0,
    )
}

/// Tiny deterministic PRNG (xorshift64*) seeded from the event id.
struct Shuffle(u64);
impl Shuffle {
    fn new(event_id: &str) -> Self {
        // FNV-1a over the event id.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in event_id.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Shuffle(h | 1)
    }
    fn next_symbol(&mut self) -> SymbolId {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        SYMBOLS[(r >> 59) as usize % SYMBOLS.len()].id
    }
}

fn draw_centered(img: &mut RgbaImage, font: &FontArc, scale: f32, y: i32, text: &str, color: Rgba<u8>) {
    let (w, _) = text_size(PxScale::from(scale), font, text);
    let x = (WIDTH as i32 - w as i32) / 2;
    draw_text_mut(img, color, x, y, PxScale::from(scale), font, text);
}

fn pill(img: &mut RgbaImage, font: &FontArc, font_num: &FontArc, x: i32, label: &str, value: &str, border: Rgba<u8>) {
    let w = 160;
    draw_filled_rect_mut(img, Rect::at(x, 36).of_size(w, 64), PANEL);
    draw_hollow_rect_mut(img, Rect::at(x, 36).of_size(w, 64), border);
    draw_text_mut(img, CYAN, x + 12, 44, PxScale::from(15.0), font, label);
    draw_text_mut(img, WHITE, x + 12, 62, PxScale::from(26.0), font_num, value);
}

fn fmt(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// Render the replay GIF. Returns the encoded bytes.
pub fn render_replay_gif(input: &ReplayInput) -> Result<Vec<u8>, String> {
    let assets = load_assets(input.assets_dir)?;
    let outcome = input.outcome;

    // Pre-generate the deterministic shuffle grid for every frame so a reel
    // that has stopped simply switches to the recorded outcome column.
    let mut shuffle = Shuffle::new(input.event_id);
    let mut shuffle_grids: Vec<[[SymbolId; 3]; 3]> = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let mut g = [[SymbolId::Flask; 3]; 3];
        for reel in g.iter_mut() {
            for cell in reel.iter_mut() {
                *cell = shuffle.next_symbol();
            }
        }
        shuffle_grids.push(g);
    }

    let mut gif_bytes: Vec<u8> = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut gif_bytes, WIDTH as u16, HEIGHT as u16, &[])
            .map_err(|e| format!("gif encoder: {e}"))?;
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .map_err(|e| format!("gif repeat: {e}"))?;

        for frame_idx in 0..FRAMES {
            let mut img = assets.background.clone();

            // Title + HUD. Balance flips to balance_after with the banner.
            draw_centered(&mut img, &assets.font, 34.0, 130, "SPACE COWBOY 777", PINK);
            let balance = if frame_idx >= BANNER_FRAME {
                input.balance_after
            } else {
                input.balance_before
            };
            pill(&mut img, &assets.font, &assets.font_num, 24, "CREDITS", &fmt(balance), GOLD);
            pill(&mut img, &assets.font, &assets.font_num, 190, "BET", &fmt(input.bet), CYAN);
            let win = if frame_idx >= BANNER_FRAME { outcome.final_total_win } else { 0 };
            pill(&mut img, &assets.font, &assets.font_num, 356, "WIN", &fmt(win), PINK);

            // Surge meter.
            let surge = if frame_idx >= BANNER_FRAME {
                outcome.surge_charge_after
            } else {
                outcome.surge_charge_before
            }
            .clamp(0, 100);
            draw_filled_rect_mut(&mut img, Rect::at(24, 116).of_size(WIDTH - 48, 10), PANEL);
            if surge > 0 {
                let w = ((WIDTH - 48) as i64 * surge / 100) as u32;
                draw_filled_rect_mut(&mut img, Rect::at(24, 116).of_size(w, 10), PINK);
            }

            // Grid panel + cells.
            draw_filled_rect_mut(
                &mut img,
                Rect::at(GRID_X - 14, GRID_Y - 14).of_size(CELL * 3 + 28, CELL * 3 + 28),
                Rgba([13, 7, 26, 205]),
            );
            draw_hollow_rect_mut(
                &mut img,
                Rect::at(GRID_X - 14, GRID_Y - 14).of_size(CELL * 3 + 28, CELL * 3 + 28),
                PINK,
            );
            for reel in 0..3 {
                for row in 0..3 {
                    let sym = if frame_idx >= STOP_FRAMES[reel] {
                        outcome.grid[reel][row]
                    } else {
                        shuffle_grids[frame_idx][reel][row]
                    };
                    let sprite = &assets.sprites[sym.as_str()];
                    let x = GRID_X + reel as i32 * CELL as i32 + 8;
                    let y = GRID_Y + row as i32 * CELL as i32 + 8;
                    imageops::overlay(&mut img, sprite, x as i64, y as i64);
                }
            }

            // Payline highlight + scatter markers once all reels stopped.
            if frame_idx >= HIGHLIGHT_FRAME {
                for win in &outcome.line_wins {
                    if let Some((_, rows)) = PAYLINES.get(win.line_index) {
                        let pts: Vec<(f32, f32)> =
                            (0..3).map(|reel| cell_center(reel, rows[reel])).collect();
                        for pair in pts.windows(2) {
                            for off in -2..=2 {
                                draw_line_segment_mut(
                                    &mut img,
                                    (pair[0].0, pair[0].1 + off as f32),
                                    (pair[1].0, pair[1].1 + off as f32),
                                    CYAN,
                                );
                            }
                        }
                        for (cx, cy) in pts {
                            for r in [CELL as i32 / 2 - 6, CELL as i32 / 2 - 9] {
                                draw_hollow_circle_mut(&mut img, (cx as i32, cy as i32), r, GOLD);
                            }
                        }
                    }
                }
                if outcome.scatter_win > 0 {
                    for reel in 0..3 {
                        for row in 0..3 {
                            if outcome.grid[reel][row] == SymbolId::Ufo {
                                let (cx, cy) = cell_center(reel, row);
                                for r in [CELL as i32 / 2 - 4, CELL as i32 / 2 - 7] {
                                    draw_hollow_circle_mut(
                                        &mut img,
                                        (cx as i32, cy as i32),
                                        r,
                                        PINK,
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // Status / banner below the grid (never covering the reels).
            let status_y = GRID_Y + CELL as i32 * 3 + 48;
            if frame_idx < STOP_FRAMES[2] {
                draw_centered(&mut img, &assets.font, 28.0, status_y, "SPINNING...", CYAN);
            } else if frame_idx < BANNER_FRAME {
                draw_centered(&mut img, &assets.font, 28.0, status_y, "REELS STOPPED", CYAN);
            } else if outcome.final_total_win > 0 {
                let banner = if outcome.surge_triggered {
                    format!("SURGE x{}  +{}", outcome.surge_multiplier, fmt(outcome.final_total_win))
                } else if outcome.is_jackpot {
                    format!("JACKPOT  +{}", fmt(outcome.final_total_win))
                } else {
                    format!("WIN  +{}", fmt(outcome.final_total_win))
                };
                draw_filled_rect_mut(
                    &mut img,
                    Rect::at(40, status_y - 14).of_size(WIDTH - 80, 76),
                    Rgba([45, 22, 8, 235]),
                );
                draw_hollow_rect_mut(
                    &mut img,
                    Rect::at(40, status_y - 14).of_size(WIDTH - 80, 76),
                    GOLD,
                );
                draw_centered(&mut img, &assets.font, 40.0, status_y + 4, &banner, GOLD);
            } else {
                draw_centered(&mut img, &assets.font, 28.0, status_y, "NO WIN", WHITE);
            }
            draw_centered(
                &mut img,
                &assets.font,
                18.0,
                HEIGHT as i32 - 64,
                "REPLAY - SERVER SETTLED RESULT",
                CYAN,
            );

            let mut rgba = img.into_raw();
            let mut frame =
                gif::Frame::from_rgba_speed(WIDTH as u16, HEIGHT as u16, &mut rgba, 20);
            frame.delay = if frame_idx == FRAMES - 1 { 60 } else { DELAY_CS };
            encoder
                .write_frame(&frame)
                .map_err(|e| format!("gif frame: {e}"))?;
        }
    }
    Ok(gif_bytes)
}

pub fn default_assets_dir(web_dir: &Path) -> PathBuf {
    web_dir.join("assets")
}

#[cfg(test)]
mod tests {
    use super::*;
    use slot_core::{LineWin, SymbolId};

    #[test]
    fn renders_valid_gif() {
        let outcome = SpinOutcome {
            grid: [
                [SymbolId::Seven77, SymbolId::Hat, SymbolId::Cactus],
                [SymbolId::Seven77, SymbolId::Star, SymbolId::Flask],
                [SymbolId::Seven77, SymbolId::Ufo, SymbolId::Ufo],
            ],
            line_wins: vec![LineWin {
                line_index: 1,
                line_name_zh: "上橫線".into(),
                symbol_id: "seven77".into(),
                match_count: 3,
                multiplier: 50,
                payout: 313,
            }],
            scatter_win: 25,
            scatter_ufo_count: 2,
            base_total_win: 338,
            surge_triggered: true,
            surge_multiplier: 5,
            final_total_win: 1690,
            is_jackpot: true,
            has_anticipation: false,
            surge_charge_before: 40,
            surge_charge_after: 70,
        };
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/assets");
        let bytes = render_replay_gif(&ReplayInput {
            outcome: &outcome,
            bet: 25,
            balance_before: 1000,
            balance_after: 2665,
            assets_dir: &assets,
            event_id: "test-event-id",
        })
        .expect("render");
        assert_eq!(&bytes[..6], b"GIF89a");
        assert!(bytes.len() < 5_000_000, "gif too large: {}", bytes.len());

        let mut decoder = gif::DecodeOptions::new();
        decoder.set_color_output(gif::ColorOutput::RGBA);
        let mut reader = decoder.read_info(&bytes[..]).expect("decode");
        assert_eq!(reader.width(), WIDTH as u16);
        assert_eq!(reader.height(), HEIGHT as u16);
        let mut frames = 0;
        while let Some(frame) = reader.read_next_frame().expect("frame") {
            assert_eq!(frame.width, WIDTH as u16);
            assert_eq!(frame.height, HEIGHT as u16);
            frames += 1;
        }
        assert_eq!(frames, FRAMES);
    }
}
