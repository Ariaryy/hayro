use crate::Renderer;
use ab_glyph_rasterizer::{Rasterizer, point};
use kurbo::{Affine, BezPath, PathEl, Point, Rect, Shape};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vello_cpu::color::palette::css::BLACK;
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::peniko::{self, ImageAlphaType, ImageQuality, ImageSampler};
use vello_cpu::{Image, ImageSource, PixelMetadata, Pixmap, Tint, TintMode};

const SUBPIXEL_STEPS: f64 = 4.0;
const MAX_CACHED_SIZE: f64 = 128.0;

/// Insertion-ordered, byte-bounded bitmap cache. Entries referenced by an
/// in-flight render remain alive through Arc after cache eviction.
pub(crate) struct GlyphCache {
    entries: FxHashMap<GlyphKey, Option<Arc<CachedGlyph>>>,
    order: std::collections::VecDeque<(GlyphKey, usize)>,
    bytes: usize,
    budget: usize,
}
impl Default for GlyphCache {
    fn default() -> Self {
        Self {
            entries: FxHashMap::default(),
            order: Default::default(),
            bytes: 0,
            budget: 8 * 1024 * 1024,
        }
    }
}
impl GlyphCache {
    fn get(&self, key: &GlyphKey) -> Option<&Option<Arc<CachedGlyph>>> {
        self.entries.get(key)
    }
    fn insert(&mut self, key: GlyphKey, glyph: Option<Arc<CachedGlyph>>) {
        // Include an allowance for keys, hash slots, Arc and queue metadata,
        // including empty glyphs; the budget measures estimated retained bytes.
        let weight = 192
            + glyph
                .as_ref()
                .map_or(0, |g| g.pixmap.data_as_u8_slice().len());
        if weight > self.budget || self.entries.contains_key(&key) {
            return;
        }
        while self.bytes + weight > self.budget {
            let Some((old, bytes)) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&old);
            self.bytes -= bytes;
        }
        self.entries.insert(key, glyph);
        self.order.push_back((key, weight));
        self.bytes += weight;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct GlyphKey {
    glyph: u128,
    hinted: bool,
    linear: [u64; 4],
    subpixel: u8,
}

pub(crate) struct CachedGlyph {
    pixmap: Arc<Pixmap>,
    x: i32,
    y: i32,
}

impl Renderer<'_> {
    pub(crate) fn fill_cached_glyph(
        &mut self,
        glyph: u128,
        hinted: bool,
        outline: &BezPath,
        transform: Affine,
        color: AlphaColor<Srgb>,
    ) -> bool {
        let [a, b, c, d, e, f] = transform.as_coeffs();
        let steps = (e * SUBPIXEL_STEPS).round() as i64;
        let x = steps.div_euclid(SUBPIXEL_STEPS as i64) as i32;
        let subpixel = steps.rem_euclid(SUBPIXEL_STEPS as i64) as u8;
        let y = f.round() as i32;
        let key = GlyphKey {
            glyph,
            hinted,
            linear: [a.to_bits(), b.to_bits(), c.to_bits(), d.to_bits()],
            subpixel,
        };

        let cached = self.global.glyph_cache.borrow().get(&key).cloned();
        let cached = match cached {
            Some(cached) => cached,
            None => {
                let offset = f64::from(subpixel) / SUBPIXEL_STEPS;
                let Some(rasterized) = rasterize(outline, Affine::new([a, b, c, d, offset, 0.0]))
                else {
                    return false;
                };
                let rasterized = rasterized.map(Arc::new);
                self.global
                    .glyph_cache
                    .borrow_mut()
                    .insert(key, rasterized.clone());
                rasterized
            }
        };

        let Some(cached) = cached else {
            return true;
        };

        let (width, height) = (cached.pixmap.width(), cached.pixmap.height());
        self.ctx.set_transform(Affine::translate((
            f64::from(x + cached.x),
            f64::from(y + cached.y),
        )));
        self.ctx.set_paint_transform(Affine::IDENTITY);
        self.ctx.set_paint(Image {
            image: ImageSource::Pixmap(cached.pixmap.clone()),
            sampler: ImageSampler {
                x_extend: peniko::Extend::Pad,
                y_extend: peniko::Extend::Pad,
                quality: ImageQuality::Low,
                alpha: 1.0,
            },
        });
        let tint = color != BLACK;
        if tint {
            self.ctx.set_tint(Some(Tint {
                color,
                mode: TintMode::AlphaMask,
            }));
        }
        self.ctx
            .fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
        if tint {
            self.ctx.set_tint(None);
        }

        true
    }
}

fn rasterize(outline: &BezPath, transform: Affine) -> Option<Option<CachedGlyph>> {
    let path = transform * outline.clone();
    let bbox = path.bounding_box();

    if bbox.width() > MAX_CACHED_SIZE || bbox.height() > MAX_CACHED_SIZE {
        return None;
    }

    if bbox.is_zero_area() {
        return Some(None);
    }

    let x0 = bbox.x0.floor();
    let y0 = bbox.y0.floor();
    let width = (bbox.x1.ceil() - x0) as u16;
    let height = (bbox.y1.ceil() - y0) as u16;

    let mut rasterizer = Rasterizer::new(usize::from(width), usize::from(height));
    let to_point = |p: Point| point((p.x - x0) as f32, (p.y - y0) as f32);
    let mut start = Point::ZERO;
    let mut last = Point::ZERO;

    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                if last != start {
                    rasterizer.draw_line(to_point(last), to_point(start));
                }
                start = p;
                last = p;
            }
            PathEl::LineTo(p) => {
                rasterizer.draw_line(to_point(last), to_point(p));
                last = p;
            }
            PathEl::QuadTo(p1, p2) => {
                rasterizer.draw_quad(to_point(last), to_point(p1), to_point(p2));
                last = p2;
            }
            PathEl::CurveTo(p1, p2, p3) => {
                rasterizer.draw_cubic(to_point(last), to_point(p1), to_point(p2), to_point(p3));
                last = p3;
            }
            PathEl::ClosePath => {
                if last != start {
                    rasterizer.draw_line(to_point(last), to_point(start));
                }
                last = start;
            }
        }
    }

    if last != start {
        rasterizer.draw_line(to_point(last), to_point(start));
    }

    // TODO: Store a single coverage channel once vello supports one-channel images.
    let mut data = vec![0; usize::from(width) * usize::from(height) * 4];
    rasterizer.for_each_pixel(|idx, coverage| {
        data[idx * 4 + 3] = (coverage.min(1.0) * 255.0).round() as u8;
    });

    let pixmap = Pixmap::from_parts(
        data,
        width,
        height,
        PixelMetadata {
            may_have_transparency: true,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
        },
    );

    Some(Some(CachedGlyph {
        pixmap: Arc::new(pixmap),
        x: x0 as i32,
        y: y0 as i32,
    }))
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    fn key(glyph: u128) -> GlyphKey {
        GlyphKey {
            glyph,
            hinted: false,
            linear: [0; 4],
            subpixel: 0,
        }
    }
    #[test]
    fn zoom_variants_and_empty_glyphs_remain_bounded() {
        let mut cache = GlyphCache {
            budget: 1024,
            ..Default::default()
        };
        let glyph = Arc::new(CachedGlyph {
            pixmap: Arc::new(Pixmap::new(8, 8)),
            x: 0,
            y: 0,
        });
        let weak = Arc::downgrade(&glyph);
        cache.insert(key(0), Some(glyph.clone()));
        for id in 1..1000 {
            cache.insert(key(id), None);
        }
        assert!(cache.bytes <= cache.budget);
        assert!(cache.get(&key(0)).is_none());
        assert!(weak.upgrade().is_some(), "in-flight render owns its glyph");
        drop(glyph);
        assert!(weak.upgrade().is_none());
        assert!(cache.get(&key(999)).is_some());
    }
}
