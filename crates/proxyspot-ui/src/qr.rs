use egui::{Color32, ColorImage};
use qrcode::{Color, QrCode};

/// Renders a Wi-Fi QR payload (`WIFI:T:WPA;S:...;P:...;;`) into a crisp `egui::ColorImage`.
pub fn generate_qr_image(payload: &str, scale: usize) -> Option<ColorImage> {
    let code = QrCode::new(payload.as_bytes()).ok()?;
    let quiet_zone = 2usize;
    let width = code.width();
    let total = (width + quiet_zone * 2) * scale;

    let mut pixels = vec![Color32::WHITE; total * total];
    for y in 0..width {
        for x in 0..width {
            if code[(x, y)] == Color::Dark {
                let start_x = (x + quiet_zone) * scale;
                let start_y = (y + quiet_zone) * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = start_x + dx;
                        let py = start_y + dy;
                        pixels[py * total + px] = Color32::from_rgb(15, 23, 42);
                    }
                }
            }
        }
    }

    Some(ColorImage {
        size: [total, total],
        pixels,
    })
}
