// Microphone icon drawn in code (no image files to ship). Shared with
// build.rs through include!, which embeds it into the exe as icon resource.

/// Lime microphone on a transparent background (tray icon).
#[allow(dead_code)]
pub fn icon_rgba(size: u32) -> Vec<u8> {
    draw_icon(size, false)
}

/// Microphone on a dark rounded tile (window, taskbar, exe).
pub fn app_icon_rgba(size: u32) -> Vec<u8> {
    draw_icon(size, true)
}

fn draw_icon(size: u32, tile: bool) -> Vec<u8> {
    let mut px = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let accent = [0xBD, 0xF4, 0x77];
    let background = [0x1F, 0x2A, 0x23];
    // Coverage of a signed distance (in pixels; negative = inside).
    let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    // The mark is drawn slightly smaller on the tile so it keeps a margin.
    let (scale, offset) = if tile { (0.74, 0.13) } else { (1.0, 0.0) };
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = ((x as f32 + 0.5) / s, (y as f32 + 0.5) / s);
            let mut rgb = [0.0f32; 3];
            let mut alpha = 0.0f32;
            if tile {
                // Rounded square, corner radius 22 %.
                let r = 0.22;
                let qx = ((fx - 0.5).abs() - (0.5 - r)).max(0.0);
                let qy = ((fy - 0.5).abs() - (0.5 - r)).max(0.0);
                let d = ((qx * qx + qy * qy).sqrt() - r) * s;
                alpha = cover(d);
                rgb = background.map(|c| c as f32);
            }
            // Mark coordinates.
            let (mx, my) = ((fx - offset) / scale, (fy - offset) / scale);
            let ms = s * scale;
            let mut mark = 0.0f32;
            // Capsule: rounded rectangle centred at x = 0.5.
            let (cx, half_w, top, bottom) = (0.5, 0.17, 0.12, 0.58);
            let dy = if my < top + half_w { top + half_w - my } else if my > bottom - half_w { my - (bottom - half_w) } else { 0.0 };
            let d = ((mx - cx).powi(2) + dy.powi(2)).sqrt();
            mark = mark.max(cover((d - half_w) * ms));
            // Holder arc.
            let r = ((mx - 0.5).powi(2) + (my - 0.46).powi(2)).sqrt();
            if my > 0.46 {
                mark = mark.max(cover(((r - 0.27).abs() - 0.035) * ms));
            }
            // Stem and base.
            let stem = ((mx - 0.5).abs() - 0.035).max((my - 0.805).abs() - 0.075);
            mark = mark.max(cover(stem * ms));
            let base = ((mx - 0.5).abs() - 0.2).max((my - 0.88).abs() - 0.035);
            mark = mark.max(cover(base * ms));
            // Composite the mark over the tile.
            let out_a = mark + alpha * (1.0 - mark);
            if out_a > 0.0 {
                for c in 0..3 {
                    rgb[c] = (accent[c] as f32 * mark + rgb[c] * alpha * (1.0 - mark)) / out_a;
                }
            }
            let i = ((y * size + x) * 4) as usize;
            px[i] = rgb[0].round() as u8;
            px[i + 1] = rgb[1].round() as u8;
            px[i + 2] = rgb[2].round() as u8;
            px[i + 3] = (out_a * 255.0).round() as u8;
        }
    }
    px
}
