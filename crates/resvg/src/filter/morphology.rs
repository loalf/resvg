// Copyright 2020 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use super::ImageRefMut;
use rgb::RGBA8;
use usvg::filter::MorphologyOperator;

/// Applies a morphology filter.
///
/// `src` pixels should have a **premultiplied alpha**.
///
/// Each output pixel is the per-channel minimum (erode) or maximum (dilate)
/// of the pixels in a `(2 * rx + 1) x (2 * ry + 1)` window around it,
/// clipped to the image. The window is a rectangle, so this is done as a
/// pass along the rows and then one along the columns, each with the van
/// Herk/Gil-Werman algorithm: about three comparisons per pixel and channel
/// whatever the radius, where trying the whole window costs `rx * ry`.
///
/// # Allocations
///
/// This method will allocate buffers of the image's longest side.
pub fn apply(operator: MorphologyOperator, rx: f32, ry: f32, src: ImageRefMut) {
    let width_max = src.width - 1;
    let height_max = src.height - 1;
    let rx = (rx.round() as u32).min(width_max) as usize;
    let ry = (ry.round() as u32).min(height_max) as usize;

    let (pick, none): (fn(u8, u8) -> u8, u8) = match operator {
        MorphologyOperator::Erode => (u8::min, 255),
        MorphologyOperator::Dilate => (u8::max, 0),
    };
    let pick4 = |a: RGBA8, b: RGBA8| RGBA8 {
        r: pick(a.r, b.r),
        g: pick(a.g, b.g),
        b: pick(a.b, b.b),
        a: pick(a.a, b.a),
    };
    let none = RGBA8::new(none, none, none, none);

    let width = src.width as usize;
    let height = src.height as usize;
    let longest = width.max(height);
    let mut window = Window::new(longest, rx.max(ry), none);

    // Along the rows.
    if rx > 0 {
        let mut line = vec![none; width];
        for row in src.data.chunks_exact_mut(width) {
            line.copy_from_slice(row);
            window.run(&line, rx, pick4, row);
        }
    }

    // Along the columns.
    if ry > 0 {
        let mut line = vec![none; height];
        let mut out = vec![none; height];
        for x in 0..width {
            for (y, p) in line.iter_mut().enumerate() {
                *p = src.data[y * width + x];
            }
            window.run(&line, ry, pick4, &mut out);
            for (y, p) in out.iter().enumerate() {
                src.data[y * width + x] = *p;
            }
        }
    }
}

/// The buffers of a running minimum or maximum over a sliding window.
struct Window {
    /// The line, with `none` for `r` pixels on each side.
    padded: Vec<RGBA8>,
    /// From the start of each block of `2r + 1` to each pixel.
    ahead: Vec<RGBA8>,
    /// From each pixel to the end of its block.
    behind: Vec<RGBA8>,
    none: RGBA8,
}

impl Window {
    fn new(longest: usize, radius: usize, none: RGBA8) -> Self {
        let n = longest + 2 * radius;
        Window {
            padded: vec![none; n],
            ahead: vec![none; n],
            behind: vec![none; n],
            none,
        }
    }

    /// `out[i]` = `pick` over `line[i - r ..= i + r]`, clipped to the line.
    fn run(
        &mut self,
        line: &[RGBA8],
        r: usize,
        pick: impl Fn(RGBA8, RGBA8) -> RGBA8,
        out: &mut [RGBA8],
    ) {
        let k = 2 * r + 1;
        let n = line.len() + 2 * r;
        let padded = &mut self.padded[..n];
        padded[..r].fill(self.none);
        padded[r..r + line.len()].copy_from_slice(line);
        padded[r + line.len()..].fill(self.none);

        let ahead = &mut self.ahead[..n];
        let behind = &mut self.behind[..n];
        for start in (0..n).step_by(k) {
            let end = (start + k).min(n);
            ahead[start] = padded[start];
            for i in start + 1..end {
                ahead[i] = pick(ahead[i - 1], padded[i]);
            }
            behind[end - 1] = padded[end - 1];
            for i in (start..end - 1).rev() {
                behind[i] = pick(behind[i + 1], padded[i]);
            }
        }
        // The window padded[i ..= i + 2r] spans at most two blocks: the end
        // of the one i is in, and the start of the next.
        for (i, o) in out.iter_mut().enumerate() {
            *o = pick(behind[i], ahead[i + k - 1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The definition: every pixel of the window, tried one by one.
    fn brute(operator: MorphologyOperator, rx: u32, ry: u32, w: u32, h: u32, data: &[RGBA8]) -> Vec<RGBA8> {
        let mut out = Vec::with_capacity(data.len());
        for y in 0..h {
            for x in 0..w {
                let init = if operator == MorphologyOperator::Erode { 255 } else { 0 };
                let mut p = RGBA8::new(init, init, init, init);
                for ty in y.saturating_sub(ry)..=(y + ry).min(h - 1) {
                    for tx in x.saturating_sub(rx)..=(x + rx).min(w - 1) {
                        let q = data[(ty * w + tx) as usize];
                        let f = if operator == MorphologyOperator::Erode { u8::min } else { u8::max };
                        p = RGBA8::new(f(p.r, q.r), f(p.g, q.g), f(p.b, q.b), f(p.a, q.a));
                    }
                }
                out.push(p);
            }
        }
        out
    }

    #[test]
    fn matches_the_whole_window() {
        // A fixed pseudo-random image, so that every channel differs.
        let mut seed = 0x2545F491u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 24) as u8
        };
        for (w, h) in [(1, 1), (1, 9), (9, 1), (7, 5), (23, 17), (64, 3)] {
            let data: Vec<RGBA8> = (0..w * h).map(|_| RGBA8::new(next(), next(), next(), next())).collect();
            for operator in [MorphologyOperator::Erode, MorphologyOperator::Dilate] {
                for (rx, ry) in [(0.0, 0.0), (1.0, 0.0), (0.0, 2.0), (1.0, 1.0), (3.0, 2.0), (6.4, 9.0), (40.0, 40.0)] {
                    let mut fast = data.clone();
                    apply(operator, rx, ry, ImageRefMut::new(w, h, &mut fast));
                    let rxi = (rx.round() as u32).min(w - 1);
                    let ryi = (ry.round() as u32).min(h - 1);
                    assert_eq!(fast, brute(operator, rxi, ryi, w, h, &data), "{operator:?} {rx}x{ry} on {w}x{h}");
                }
            }
        }
    }
}
