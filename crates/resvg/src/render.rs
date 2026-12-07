// Copyright 2018 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use crate::OptionLog;

pub struct Context {
    pub max_bbox: tiny_skia::IntRect,
    /// The part of the pixmap being drawn on whose pixels can still be
    /// seen: a layer is only ever as large as its overlap with it (and,
    /// for a filter, what the filter reads to draw that). `None` to keep
    /// layers as large as `max_bbox` allows.
    pub visible: Option<tiny_skia::IntRect>,
    #[cfg_attr(not(feature = "raster-images"), allow(dead_code))]
    pub images: std::rc::Rc<crate::image::DecodedImages>,
}

impl Context {
    pub fn new(max_bbox: tiny_skia::IntRect) -> Self {
        Context {
            max_bbox,
            visible: None,
            images: Default::default(),
        }
    }
}

pub fn render_nodes(
    parent: &usvg::Group,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
) {
    for node in parent.children() {
        render_node(node, ctx, transform, pixmap);
    }
}

pub fn render_node(
    node: &usvg::Node,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
) {
    match node {
        usvg::Node::Group(group) => {
            render_group(group, ctx, transform, pixmap);
        }
        usvg::Node::Path(path) => {
            crate::path::render(
                path,
                tiny_skia::BlendMode::SourceOver,
                ctx,
                transform,
                pixmap,
            );
        }
        usvg::Node::Image(image) => {
            crate::image::render(image, ctx, transform, pixmap);
        }
        usvg::Node::Text(text) => {
            render_group(text.flattened(), ctx, transform, pixmap);
        }
    }
}

fn render_group(
    group: &usvg::Group,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
) -> Option<()> {
    let transform = transform.pre_concat(group.transform());

    if !group.should_isolate() {
        render_nodes(group, ctx, transform, pixmap);
        return Some(());
    }

    let rest = if group.filters().is_empty() {
        tiny_skia::Transform::identity()
    } else {
        let sx = transform.sx.hypot(transform.ky);
        let sy = transform.kx.hypot(transform.sy);
        tiny_skia::Transform::from_row(
            transform.sx / sx,
            transform.ky / sx,
            transform.kx / sy,
            transform.sy / sy,
            0.0,
            0.0,
        )
    };
    let inv_rest = rest.invert()?;

    let max_bbox = ctx.max_bbox.to_rect().transform(inv_rest)?.round_out()?;
    let (layer, ibbox) = render_layer(
        group,
        &Context {
            max_bbox,
            visible: ctx
                .visible
                .and_then(|v| v.to_rect().transform(inv_rest)?.round_out()),
            images: ctx.images.clone(),
        },
        inv_rest.pre_concat(transform),
    )?;

    let paint = tiny_skia::Paint {
        shader: tiny_skia::Pattern::new(
            layer.as_ref(),
            tiny_skia::SpreadMode::Pad,
            tiny_skia::FilterQuality::Bilinear,
            group.opacity().get(),
            tiny_skia::Transform::from_translate(ibbox.x() as f32, ibbox.y() as f32),
        ),
        blend_mode: convert_blend_mode(group.blend_mode()),
        anti_alias: true,
        ..tiny_skia::Paint::default()
    };
    let path = tiny_skia::PathBuilder::from_rect(ibbox.to_rect());
    pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, rest, None);

    Some(())
}

/// How far from a pixel the pixels a filter draws it from can be.
struct Reach {
    /// In user units, across and down.
    x: f32,
    y: f32,
    /// And this many more pixels, for rounding.
    pixels: i32,
}

/// How far the pixels `filters` draw can come from: the sum of what each
/// primitive reads around a pixel. `None` when a primitive reads further,
/// or depends on where its region is.
fn filters_reach(filters: &[std::sync::Arc<usvg::filter::Filter>]) -> Option<Reach> {
    use usvg::filter::Kind;
    let mut reach = Reach {
        x: 0.0,
        y: 0.0,
        pixels: 2,
    };
    // resvg blurs with five box blurs (`box_blur`), together about 3.9
    // sigma wide and a few pixels more, each rounded; a small sigma with
    // an IIR filter whose tail past that is well under a level.
    const BLUR: f32 = 4.0;
    const BLUR_PIXELS: i32 = 6;
    for primitive in filters.iter().flat_map(|f| f.primitives()) {
        let (dx, dy, px) = match primitive.kind() {
            Kind::GaussianBlur(b) => (
                BLUR * b.std_dev_x().get(),
                BLUR * b.std_dev_y().get(),
                BLUR_PIXELS,
            ),
            Kind::Offset(o) => (o.dx().abs(), o.dy().abs(), 1),
            Kind::DropShadow(d) => (
                d.dx().abs() + BLUR * d.std_dev_x().get(),
                d.dy().abs() + BLUR * d.std_dev_y().get(),
                BLUR_PIXELS + 1,
            ),
            Kind::Morphology(m) => (m.radius_x().get(), m.radius_y().get(), 1),
            Kind::Blend(_)
            | Kind::ColorMatrix(_)
            | Kind::ComponentTransfer(_)
            | Kind::Composite(_)
            | Kind::Flood(_)
            | Kind::Merge(_) => (0.0, 0.0, 0),
            _ => return None,
        };
        reach.x += dx;
        reach.y += dy;
        reach.pixels += px;
    }
    Some(reach)
}

/// Renders an isolated group into a new layer, returning it and its position.
fn render_layer(
    group: &usvg::Group,
    ctx: &Context,
    transform: tiny_skia::Transform,
) -> Option<(tiny_skia::Pixmap, tiny_skia::IntRect)> {
    let bbox = group.layer_bounding_box()?.transform(transform)?;

    let mut ibbox = if group.filters().is_empty() {
        // Convert group bbox into an integer one, expanding each side outwards by 2px
        // to make sure that anti-aliased pixels would not be clipped.
        tiny_skia::IntRect::from_xywh(
            (bbox.x().floor() as i32).checked_sub(2)?,
            (bbox.y().floor() as i32).checked_sub(2)?,
            (bbox.width().ceil() as u32).checked_add(4)?,
            (bbox.height().ceil() as u32).checked_add(4)?,
        )?
    } else {
        // The bounding box for groups with filters is special and should not be expanded by 2px,
        // because it's already acting as a clipping region.
        let bbox = tiny_skia::IntRect::from_xywh(
            bbox.x().floor() as i32,
            bbox.y().floor() as i32,
            bbox.width().ceil().max(1.0) as u32,
            bbox.height().ceil().max(1.0) as u32,
        )?;
        // Make sure our filter region is not bigger than 4x the canvas size.
        // This is required mainly to prevent huge filter regions that would tank the performance.
        // It should not affect the final result in any way.
        let bbox = crate::geom::fit_to_rect(bbox, ctx.max_bbox)?;
        // Nor bigger than what can be seen, and what the filters read to
        // draw that, when how far they read is known. Zoomed in on part of
        // a large shadow, only that part is blurred.
        match (ctx.visible, filters_reach(group.filters())) {
            (Some(visible), Some(reach)) => {
                let ex = (reach.x * transform.sx.hypot(transform.ky)).ceil() as i32 + reach.pixels;
                let ey = (reach.y * transform.kx.hypot(transform.sy)).ceil() as i32 + reach.pixels;
                let needed = tiny_skia::IntRect::from_ltrb(
                    visible.left().saturating_sub(ex),
                    visible.top().saturating_sub(ey),
                    visible.right().saturating_add(ex),
                    visible.bottom().saturating_add(ey),
                )?;
                crate::geom::fit_to_rect(bbox, needed)?
            }
            _ => bbox,
        }
    };

    // Make sure our layer is not bigger than 4x the canvas size.
    // This is required to prevent huge layers.
    if group.filters().is_empty() {
        ibbox = crate::geom::fit_to_rect(ibbox, ctx.max_bbox)?;
        // Nor bigger than what can be seen of it: no filter reads the
        // pixels outside, so they would only be drawn to be dropped. A
        // group out of sight is not drawn at all. The layer still starts
        // on a whole pixel, so what is drawn is the same.
        if let Some(visible) = ctx.visible {
            ibbox = crate::geom::fit_to_rect(ibbox, visible)?;
        }
    }

    let shift_ts = {
        // Original shift.
        let mut dx = bbox.x();
        let mut dy = bbox.y();

        // Account for subpixel positioned layers.
        dx -= bbox.x() - ibbox.x() as f32;
        dy -= bbox.y() - ibbox.y() as f32;

        tiny_skia::Transform::from_translate(-dx, -dy)
    };

    let transform = shift_ts.pre_concat(transform);

    let mut sub_pixmap = tiny_skia::Pixmap::new(ibbox.width(), ibbox.height())
        .log_none(|| log::warn!("Failed to allocate a group layer for: {:?}.", ibbox))?;

    // Seen through this layer: all of it (a filter reads no further).
    let ctx = Context {
        max_bbox: ctx.max_bbox,
        visible: ctx
            .visible
            .and_then(|_| tiny_skia::IntRect::from_xywh(0, 0, ibbox.width(), ibbox.height())),
        images: ctx.images.clone(),
    };
    let ctx = &ctx;
    render_nodes(group, ctx, transform, &mut sub_pixmap.as_mut());

    if !group.filters().is_empty() {
        for filter in group.filters() {
            crate::filter::apply(filter, transform, &mut sub_pixmap);
        }
    }

    if let Some(clip_path) = group.clip_path() {
        crate::clip::apply(clip_path, transform, &mut sub_pixmap);
    }

    if let Some(mask) = group.mask() {
        crate::mask::apply(mask, ctx, transform, &mut sub_pixmap);
    }

    Some((sub_pixmap, ibbox))
}

pub fn convert_blend_mode(mode: usvg::BlendMode) -> tiny_skia::BlendMode {
    match mode {
        usvg::BlendMode::Normal => tiny_skia::BlendMode::SourceOver,
        usvg::BlendMode::Multiply => tiny_skia::BlendMode::Multiply,
        usvg::BlendMode::Screen => tiny_skia::BlendMode::Screen,
        usvg::BlendMode::Overlay => tiny_skia::BlendMode::Overlay,
        usvg::BlendMode::Darken => tiny_skia::BlendMode::Darken,
        usvg::BlendMode::Lighten => tiny_skia::BlendMode::Lighten,
        usvg::BlendMode::ColorDodge => tiny_skia::BlendMode::ColorDodge,
        usvg::BlendMode::ColorBurn => tiny_skia::BlendMode::ColorBurn,
        usvg::BlendMode::HardLight => tiny_skia::BlendMode::HardLight,
        usvg::BlendMode::SoftLight => tiny_skia::BlendMode::SoftLight,
        usvg::BlendMode::Difference => tiny_skia::BlendMode::Difference,
        usvg::BlendMode::Exclusion => tiny_skia::BlendMode::Exclusion,
        usvg::BlendMode::Hue => tiny_skia::BlendMode::Hue,
        usvg::BlendMode::Saturation => tiny_skia::BlendMode::Saturation,
        usvg::BlendMode::Color => tiny_skia::BlendMode::Color,
        usvg::BlendMode::Luminosity => tiny_skia::BlendMode::Luminosity,
        usvg::BlendMode::PlusLighter => tiny_skia::BlendMode::Plus,
    }
}

#[cfg(test)]
mod tests {

    // Derived from https://github.com/servo/servo/issues/42258.
    #[test]
    fn filter_bbox_outside_int_rect() {
        let svg = r#"<svg filter="url(#f)"><filter id="f" x="2em"><feFlood/></filter><path d="M0 0H1e8V1"/></svg>"#;
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
        let mut pixmap = tiny_skia::Pixmap::new(1, 1).unwrap();

        // Just make sure we don't panic.
        crate::render(
            &tree,
            tiny_skia::Transform::identity(),
            &mut pixmap.as_mut(),
        );
    }
}
