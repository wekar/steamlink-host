//! Picture geometry: which part of the source to take (crop) and how big the
//! streamed picture is.
//!
//! * `height` 0 keeps the source's own size; 720/1080/... scales it to fit a
//!   16:9 frame of that height, keeping its shape (a 4:3 monitor at 1080 becomes
//!   1440x1080; the box shows it with bars at the sides).
//! * `fill` first cuts the source to 16:9 (equal amounts from both edges), so
//!   the picture fills the TV.
//! * The result never exceeds `max` (what the box asked for) and has even sides.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Pixels cut from the source: left, top, right, bottom.
    pub crop: (u32, u32, u32, u32),
    /// Size of the picture sent to the box.
    pub size: (u32, u32),
}

impl Geometry {
    pub fn cropped(&self) -> bool {
        self.crop != (0, 0, 0, 0)
    }
}

pub fn geometry(src: (u32, u32), height: u32, fill: bool, max: (u32, u32)) -> Geometry {
    let (sw, sh) = (src.0.max(2), src.1.max(2));
    // 1. Crop to 16:9.
    let (mut cw, mut ch) = (sw, sh);
    let mut crop = (0, 0, 0, 0);
    if fill {
        if sw as u64 * 9 > sh as u64 * 16 {
            cw = (sh as u64 * 16 / 9) as u32;
            let cut = sw - cw;
            crop = (cut / 2, 0, cut - cut / 2, 0);
        } else if (sw as u64) * 9 < sh as u64 * 16 {
            ch = (sw as u64 * 9 / 16) as u32;
            let cut = sh - ch;
            crop = (0, cut / 2, 0, cut - cut / 2);
        }
    }
    // 2. Fit into the chosen frame.
    let (bw, bh) = if height == 0 { (cw, ch) } else { ((height as u64 * 16 / 9) as u32, height) };
    let scale = (bw as f64 / cw as f64).min(bh as f64 / ch as f64);
    // 3. Never above what the box takes.
    let cap = (max.0 as f64 / (cw as f64 * scale)).min(max.1 as f64 / (ch as f64 * scale)).min(1.0);
    let s = scale * cap;
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    Geometry { crop, size: (even(cw as f64 * s), even(ch as f64 * s)) }
}

#[cfg(test)]
mod tests {
    use super::geometry;

    const BOX: (u32, u32) = (1920, 1080);

    #[test]
    fn native_stays_native() {
        let g = geometry((1920, 1080), 0, false, BOX);
        assert_eq!((g.crop, g.size), ((0, 0, 0, 0), (1920, 1080)));
        assert_eq!(geometry((1280, 1024), 0, false, BOX).size, (1280, 1024));
    }

    #[test]
    fn upscales_keeping_shape() {
        // 5:4 monitor to 1080p: 1350x1080.
        assert_eq!(geometry((1280, 1024), 1080, false, BOX).size, (1350, 1080));
        // A small window to 720p.
        assert_eq!(geometry((800, 600), 720, false, BOX).size, (960, 720));
        assert_eq!(geometry((1366, 768), 1080, false, BOX).size, (1920, 1078)); // not quite 16:9
    }

    #[test]
    fn caps_at_the_box() {
        assert_eq!(geometry((2560, 1440), 0, false, BOX).size, (1920, 1080));
        assert_eq!(geometry((3840, 2160), 2160, false, BOX).size, (1920, 1080));
        assert_eq!(geometry((3440, 1440), 0, false, BOX).size, (1920, 804));
    }

    #[test]
    fn fill_crops_to_16_9() {
        let g = geometry((1280, 1024), 1080, true, BOX);
        assert_eq!(g.crop, (0, 152, 0, 152)); // 1280x720 middle band
        assert_eq!(g.size, (1920, 1080));
        let g = geometry((3440, 1440), 1080, true, BOX);
        assert_eq!(g.crop, (440, 0, 440, 0));
        assert_eq!(g.size, (1920, 1080));
        assert!(!geometry((1920, 1080), 1080, true, BOX).cropped());
    }
}
