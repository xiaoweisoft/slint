// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

use core::cell::RefCell;
use core::num::NonZeroU16;

use alloc::rc::Rc;
use alloc::vec::Vec;
use skrifa::MetadataProvider;

use crate::PhysicalLength;
use crate::fixed::Fixed;
use i_slint_common::sharedfontique::fontique;
use i_slint_core::lengths::PhysicalPx;
use i_slint_core::textlayout::{Glyph, TextShaper};

use super::RenderableVectorGlyph;

// A length in font design space.
struct FontUnit;
type FontLength = euclid::Length<i32, FontUnit>;
type FontScaleFactor = euclid::Scale<f32, FontUnit, PhysicalPx>;

type GlyphCacheKey = (u64, u32, PhysicalLength, core::num::NonZeroU16);

struct RenderableGlyphWeightScale;

impl clru::WeightScale<GlyphCacheKey, RenderableVectorGlyph> for RenderableGlyphWeightScale {
    fn weight(&self, _: &GlyphCacheKey, value: &RenderableVectorGlyph) -> usize {
        value.alpha_map.len()
    }
}

type GlyphCache = clru::CLruCache<
    GlyphCacheKey,
    RenderableVectorGlyph,
    std::collections::hash_map::RandomState,
    RenderableGlyphWeightScale,
>;

const MAX_RETAINED_OUTLINE_COMMANDS: usize = 2048;

struct GlyphRasterScratch {
    commands: Vec<zeno::Command>,
    zeno: zeno::Scratch,
}

impl GlyphRasterScratch {
    fn new() -> Self {
        Self { commands: Vec::new(), zeno: zeno::Scratch::new() }
    }
}

struct ZenoOutlinePen<'a> {
    commands: &'a mut Vec<zeno::Command>,
}

impl skrifa::outline::OutlinePen for ZenoOutlinePen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.commands.push(zeno::Command::MoveTo(zeno::Point::new(x, y)));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.commands.push(zeno::Command::LineTo(zeno::Point::new(x, y)));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.commands
            .push(zeno::Command::QuadTo(zeno::Point::new(cx0, cy0), zeno::Point::new(x, y)));
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.commands.push(zeno::Command::CurveTo(
            zeno::Point::new(cx0, cy0),
            zeno::Point::new(cx1, cy1),
            zeno::Point::new(x, y),
        ));
    }

    fn close(&mut self) {
        self.commands.push(zeno::Command::Close);
    }
}

i_slint_core::thread_local!(static GLYPH_CACHE: RefCell<GlyphCache> =
    RefCell::new(
        clru::CLruCache::with_config(
            clru::CLruCacheConfig::new(core::num::NonZeroUsize::new(1024 * 1024).unwrap())
                .with_scale(RenderableGlyphWeightScale)
        )
    )
);

i_slint_core::thread_local!(static GLYPH_RASTER_SCRATCH: RefCell<GlyphRasterScratch> =
    RefCell::new(GlyphRasterScratch::new())
);

pub struct VectorFont {
    font_index: u32,
    font_blob: fontique::Blob<u8>,
    ascender: PhysicalLength,
    descender: PhysicalLength,
    height: PhysicalLength,
    pixel_size: PhysicalLength,
    x_height: PhysicalLength,
    cap_height: PhysicalLength,
}

impl VectorFont {
    pub fn new(font: fontique::QueryFont, pixel_size: PhysicalLength) -> Self {
        Self::new_from_blob_and_index(font.blob, font.index, pixel_size)
    }

    pub fn new_from_blob_and_index(
        font_blob: fontique::Blob<u8>,
        font_index: u32,
        pixel_size: PhysicalLength,
    ) -> Self {
        let face = skrifa::FontRef::from_index(font_blob.data(), font_index).unwrap();

        let metrics = face
            .metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::new(&[]));

        let ascender = FontLength::new(metrics.ascent as _);
        let descender = FontLength::new(metrics.descent as _);
        let height = FontLength::new((metrics.ascent - metrics.descent) as _);
        let x_height = FontLength::new(metrics.x_height.unwrap_or_default() as _);
        let cap_height = FontLength::new(metrics.cap_height.unwrap_or_default() as _);
        let units_per_em = metrics.units_per_em;
        let scale = FontScaleFactor::new(pixel_size.get() as f32 / units_per_em as f32);
        Self {
            font_index,
            font_blob,
            ascender: (ascender.cast() * scale).cast(),
            descender: (descender.cast() * scale).cast(),
            height: (height.cast() * scale).cast(),
            pixel_size,
            x_height: (x_height.cast() * scale).cast(),
            cap_height: (cap_height.cast() * scale).cast(),
        }
    }

    /// Lazily reads a single glyph outline straight from the font blob via `skrifa`
    /// and rasterizes it with `zeno`. Avoids eager whole-font outline pre-flattening,
    /// which would otherwise allocate hundreds of megabytes on large CJK fonts.
    fn rasterize_vector_glyph(&self, glyph_id: NonZeroU16) -> Option<RenderableVectorGlyph> {
        let px = self.pixel_size.get() as f32;
        if px <= 0.0 {
            return None;
        }
        let face = skrifa::FontRef::from_index(self.font_blob.data(), self.font_index).ok()?;
        let outline = face.outline_glyphs().get(skrifa::GlyphId::from(glyph_id.get()))?;

        GLYPH_RASTER_SCRATCH.with(|scratch_cell| {
            let mut scratch = scratch_cell.borrow_mut();
            let GlyphRasterScratch { commands, zeno: zeno_scratch } = &mut *scratch;
            commands.clear();
            let mut pen = ZenoOutlinePen { commands };
            let settings = skrifa::outline::DrawSettings::unhinted(
                skrifa::instance::Size::new(px),
                skrifa::instance::LocationRef::default(),
            );
            outline.draw(settings, &mut pen).ok()?;
            if commands.is_empty() {
                return None;
            }

            let style = zeno::Style::Fill(zeno::Fill::NonZero);
            let bounds = zeno_scratch.bounds(commands.as_slice(), style, None);
            if !bounds.min.x.is_finite()
                || !bounds.min.y.is_finite()
                || !bounds.max.x.is_finite()
                || !bounds.max.y.is_finite()
            {
                return None;
            }

            let min_x = bounds.min.x.floor() as i32;
            let min_y = bounds.min.y.floor() as i32;
            let max_x = bounds.max.x.ceil() as i32;
            let max_y = bounds.max.y.ceil() as i32;
            let width_u32 = u32::try_from(max_x.checked_sub(min_x)?).ok()?;
            let height_u32 = u32::try_from(max_y.checked_sub(min_y)?).ok()?;
            if width_u32 == 0 || height_u32 == 0 {
                return None;
            }
            let width_i16 = i16::try_from(width_u32).ok()?;
            let height_i16 = i16::try_from(height_u32).ok()?;
            let pixel_stride = u16::try_from(width_u32).ok()?;
            let byte_len = (width_u32 as usize).checked_mul(height_u32 as usize)?;

            let mut alpha_map = alloc::vec![0u8; byte_len];
            zeno::Mask::with_scratch(commands.as_slice(), zeno_scratch)
                .style(style)
                .format(zeno::Format::Alpha)
                .origin(zeno::Origin::BottomLeft)
                .size(width_u32, height_u32)
                .offset(zeno::Vector::new(-(min_x as f32), -(min_y as f32)))
                .render_into(&mut alpha_map, Some(width_u32 as usize));

            if commands.capacity() > MAX_RETAINED_OUTLINE_COMMANDS {
                commands.clear();
                commands.shrink_to(256);
            }

            let alpha_map: Rc<[u8]> = alpha_map.into();
            Some(super::RenderableVectorGlyph {
                x: Fixed::from_integer(min_x),
                y: Fixed::from_integer(min_y),
                width: PhysicalLength::new(width_i16),
                height: PhysicalLength::new(height_i16),
                alpha_map,
                pixel_stride,
            })
        })
    }

    pub fn render_vector_glyph(
        &self,
        glyph_id: core::num::NonZeroU16,
    ) -> Option<RenderableVectorGlyph> {
        let cache_key = (self.font_blob.id(), self.font_index, self.pixel_size, glyph_id);
        if let Some(entry) = GLYPH_CACHE.with(|cache| cache.borrow_mut().get(&cache_key).cloned()) {
            return Some(entry);
        }

        let glyph = self.rasterize_vector_glyph(glyph_id)?;
        GLYPH_CACHE.with(|cache| {
            let _ = cache.borrow_mut().put_with_weight(cache_key, glyph.clone());
        });
        Some(glyph)
    }
}

impl TextShaper for VectorFont {
    type LengthPrimitive = i16;
    type Length = PhysicalLength;
    fn shape_text<GlyphStorage: core::iter::Extend<Glyph<PhysicalLength>>>(
        &self,
        text: &str,
        glyphs: &mut GlyphStorage,
    ) {
        let Ok(face) = skrifa::FontRef::from_index(self.font_blob.data(), self.font_index) else {
            return;
        };
        let charmap = face.charmap();
        let metrics = face.glyph_metrics(
            skrifa::instance::Size::new(self.pixel_size.get() as f32),
            skrifa::instance::LocationRef::default(),
        );
        glyphs.extend(text.char_indices().map(|(byte_offset, ch)| {
            let glyph_id = charmap
                .map(ch)
                .and_then(|gid| u16::try_from(gid.to_u32()).ok())
                .and_then(NonZeroU16::new);
            let x_advance = glyph_id.map_or_else(
                || self.pixel_size.get(),
                |id| {
                    metrics
                        .advance_width(skrifa::GlyphId::from(id.get()))
                        .map(|adv| adv.round() as i16)
                        .unwrap_or_else(|| self.pixel_size.get())
                },
            );

            Glyph {
                glyph_id,
                advance: PhysicalLength::new(x_advance),
                text_byte_offset: byte_offset,
                ..Default::default()
            }
        }));
    }

    fn glyph_for_char(&self, ch: char) -> Option<Glyph<PhysicalLength>> {
        let face = skrifa::FontRef::from_index(self.font_blob.data(), self.font_index).ok()?;
        let gid = face.charmap().map(ch)?;
        let glyph_id = NonZeroU16::new(u16::try_from(gid.to_u32()).ok()?)?;
        let advance = face
            .glyph_metrics(
                skrifa::instance::Size::new(self.pixel_size.get() as f32),
                skrifa::instance::LocationRef::default(),
            )
            .advance_width(gid)
            .map(|adv| adv.round() as i16)
            .unwrap_or_else(|| self.pixel_size.get());
        Some(Glyph {
            glyph_id: Some(glyph_id),
            advance: PhysicalLength::new(advance),
            ..Default::default()
        })
    }

    fn max_lines(&self, max_height: PhysicalLength) -> usize {
        let height = self.height.get();
        if height <= 0 { 0 } else { (max_height / self.height).get() as _ }
    }
}

impl i_slint_core::textlayout::FontMetrics<PhysicalLength> for VectorFont {
    fn ascent(&self) -> PhysicalLength {
        self.ascender
    }

    fn height(&self) -> PhysicalLength {
        self.height
    }

    fn descent(&self) -> PhysicalLength {
        self.descender
    }

    fn x_height(&self) -> PhysicalLength {
        self.x_height
    }

    fn cap_height(&self) -> PhysicalLength {
        self.cap_height
    }
}

impl super::GlyphRenderer for VectorFont {
    fn render_glyph(&self, glyph_id: core::num::NonZeroU16) -> Option<super::RenderableGlyph> {
        self.render_vector_glyph(glyph_id).map(|glyph| super::RenderableGlyph {
            x: glyph.x,
            y: glyph.y,
            width: glyph.width,
            height: glyph.height,
            alpha_map: glyph.alpha_map.into(),
            pixel_stride: glyph.pixel_stride,
            sdf: false,
        })
    }

    fn scale_delta(&self) -> super::Fixed<u16, 8> {
        super::Fixed::from_integer(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;

    fn test_dejavu_font(pixel_size: i16) -> VectorFont {
        static FONT_BYTES: &[u8] = include_bytes!("../../../common/sharedfontique/DejaVuSans.ttf");
        let blob = fontique::Blob::new(Arc::new(FONT_BYTES));
        VectorFont::new_from_blob_and_index(blob, 0, PhysicalLength::new(pixel_size))
    }

    #[test]
    fn lazy_skrifa_zeno_rasterizes_upright_and_baseline_aligned_glyphs() {
        let font = test_dejavu_font(32);

        // 'L' has a horizontal foot at the bottom, so the bottom rows must have
        // substantially more alpha coverage than the top rows (proving Y is upright).
        let l_glyph_id = font.glyph_for_char('L').and_then(|g| g.glyph_id).expect("glyph for 'L'");
        let l = font.render_vector_glyph(l_glyph_id).expect("rasterized 'L'");
        let w = l.width.get() as usize;
        let h = l.height.get() as usize;
        assert!(w > 4 && h > 10, "unexpected 'L' size {w}x{h}");
        assert_eq!(l.alpha_map.len(), w * h);
        let band = (h / 4).max(1);
        let top_sum: u64 = l.alpha_map[..band * w].iter().map(|&v| v as u64).sum();
        let bottom_sum: u64 = l.alpha_map[(h - band) * w..].iter().map(|&v| v as u64).sum();
        assert!(
            bottom_sum > top_sum * 2,
            "expected 'L' bottom foot ({bottom_sum}) to outweigh top stem ({top_sum})"
        );

        // Second render hits GLYPH_CACHE and returns the same Rc<[u8]> allocation.
        let l_cached = font.render_vector_glyph(l_glyph_id).expect("cached 'L'");
        assert!(Rc::ptr_eq(&l.alpha_map, &l_cached.alpha_map));

        // 'H' sits on the baseline while 'g' descends below the baseline.
        let h_id = font.glyph_for_char('H').and_then(|g| g.glyph_id).expect("glyph for 'H'");
        let g_id = font.glyph_for_char('g').and_then(|g| g.glyph_id).expect("glyph for 'g'");
        let h_glyph = font.render_vector_glyph(h_id).expect("rasterized 'H'");
        let g_glyph = font.render_vector_glyph(g_id).expect("rasterized 'g'");
        assert!(h_glyph.y.truncate() >= -1, "unexpected 'H' ymin: {}", h_glyph.y.truncate());
        assert!(
            g_glyph.y.truncate() < 0,
            "expected descender 'g' ymin < 0, got {}",
            g_glyph.y.truncate()
        );

        // Space shapes with positive advance and produces no bitmap.
        let space = font.glyph_for_char(' ').expect("glyph for space");
        assert!(space.advance.get() > 0);
        if let Some(space_id) = space.glyph_id {
            assert!(font.render_vector_glyph(space_id).is_none());
        }

        // Non-positive pixel size returns None without panicking.
        let zero_font = test_dejavu_font(0);
        assert!(zero_font.render_vector_glyph(h_id).is_none());
    }
}
