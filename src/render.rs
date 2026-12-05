use std::{borrow::Cow, cell::RefCell, collections::HashMap, sync::Arc};

use image::{imageops, RgbaImage};
use parley::{
    fontique::SourceCache, Alignment, AlignmentOptions, FontContext, FontFamily, FontFamilyName,
    Layout, LayoutContext, LineHeight, OverflowWrap, PositionedLayoutItem, StyleProperty,
    TextWrapMode, WordBreak,
};
use serde_json::{Map, Value};
use swash::{
    scale::{image::Content, image::Image as GlyphImage, Render, ScaleContext, Source, StrikeWith},
    zeno::{Format, Vector},
    FontRef,
};
use thread_local::ThreadLocal;

use crate::{
    paint, template::TemplateString, Align, Assets, BoxNode, Color, CustomNode, Element,
    ElementContext, Error, Fit, Fonts, ImageFit, ImageNode, Length, Node, NodeKind, Overflow, Rect,
    Result, Style, Template, TextNode, VAlign, Vars, Wrap,
};

/// Defaults for text that sets no style, and rendering behaviour.
#[derive(Clone, Debug)]
pub struct Options {
    pub font_size: Length,
    pub color: Color,
    pub line_height: f32,
    /// Return [`Error::Overflow`] instead of reporting it when text does not fit.
    pub strict: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            font_size: Length::Px(16.0),
            color: Color::BLACK,
            line_height: 1.25,
            strict: false,
        }
    }
}

/// Non-fatal problems found while rendering.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Text nodes whose text did not fit their box.
    pub overflows: Vec<Overflow>,
}

/// Renders templates onto images.
///
/// A `Renderer` is `Send + Sync`: share one across threads. Each thread keeps its own font and
/// glyph caches, which stay warm between renders.
pub struct Renderer {
    fonts: Fonts,
    options: Options,
    elements: HashMap<String, Box<dyn Element>>,
    caches: ThreadLocal<RefCell<Cache>>,
}

struct Cache {
    fonts: FontContext,
    layout: LayoutContext<Brush>,
    scaler: ScaleContext,
    glyphs: HashMap<GlyphKey, Option<GlyphImage>>,
    scaled: HashMap<ScaledKey, Arc<RgbaImage>>,
}

/// Text color, as straight-alpha RGBA. parley carries it through layout for each glyph run.
type Brush = [u8; 4];

/// (font data id, face index, glyph id, size bits, horizontal subpixel bin, variation coords)
type GlyphKey = (u64, u32, u32, u32, u8, Vec<i16>);
const GLYPH_CACHE_LIMIT: usize = 4096;
/// Glyphs are rasterized at this many horizontal offsets within a pixel.
const SUBPIXEL_BINS: f32 = 4.0;

/// (source image address, crop x, y, w, h, output w, h)
type ScaledKey = (usize, [u32; 6]);
const SCALED_CACHE_LIMIT: usize = 64;

impl Renderer {
    pub fn new(fonts: Fonts) -> Self {
        Self {
            fonts,
            options: Options::default(),
            elements: HashMap::new(),
            caches: ThreadLocal::new(),
        }
    }

    pub fn with_options(mut self, options: Options) -> Self {
        self.options = options;
        self
    }

    /// Draws nodes with `type: kind` using `element`.
    pub fn register(
        &mut self,
        kind: impl Into<String>,
        element: impl Element + 'static,
    ) -> &mut Self {
        self.elements.insert(kind.into(), Box::new(element));
        self
    }

    pub fn fonts(&self) -> &Fonts {
        &self.fonts
    }

    pub fn options(&self) -> &Options {
        &self.options
    }

    /// Draws `template` onto `canvas`, filling `{{placeholders}}` from `vars`.
    pub fn render(
        &self,
        template: &Template,
        canvas: &mut RgbaImage,
        vars: &dyn Vars,
        assets: &Assets,
    ) -> Result<Report> {
        let cache = self.caches.get_or(|| {
            RefCell::new(Cache {
                fonts: FontContext {
                    collection: self.fonts.collection.clone(),
                    source_cache: SourceCache::default(),
                },
                layout: LayoutContext::new(),
                scaler: ScaleContext::new(),
                glyphs: HashMap::new(),
                scaled: HashMap::new(),
            })
        });
        let mut cache = cache.borrow_mut();
        let canvas_size = (canvas.width() as f32, canvas.height() as f32);
        let root = Rect::new(0.0, 0.0, canvas_size.0, canvas_size.1);
        let mut cx = Ctx {
            canvas,
            canvas_size,
            vars,
            assets,
            cache: &mut cache,
            report: Report::default(),
        };
        self.draw_nodes(&mut cx, &template.nodes, root, &Style::default(), "nodes")?;
        Ok(cx.report)
    }

    fn draw_nodes(
        &self,
        cx: &mut Ctx,
        nodes: &[Node],
        parent: Rect,
        style: &Style,
        path: &str,
    ) -> Result<()> {
        for (i, node) in nodes.iter().enumerate() {
            let path = format!("{path}[{i}]");
            let f = &node.frame;
            let rect = Rect::new(
                parent.x + f.x.resolve(parent.width, cx.canvas_size),
                parent.y + f.y.resolve(parent.height, cx.canvas_size),
                f.width.resolve(parent.width, cx.canvas_size),
                f.height.resolve(parent.height, cx.canvas_size),
            );
            let content = rect.inset(&f.padding, cx.canvas_size);
            match &node.kind {
                NodeKind::Box(b) => self.draw_box(cx, b, rect, content, style, &path)?,
                NodeKind::Text(t) => self.draw_text(cx, t, content, style, &path)?,
                NodeKind::Image(img) => self.draw_image(cx, img, content, &path)?,
                NodeKind::Custom(c) => self.draw_custom(cx, c, content, &path)?,
            }
        }
        Ok(())
    }

    fn draw_box(
        &self,
        cx: &mut Ctx,
        b: &BoxNode,
        rect: Rect,
        content: Rect,
        style: &Style,
        path: &str,
    ) -> Result<()> {
        let border = b.border.as_ref().map(|border| {
            (
                border
                    .width
                    .resolve(rect.width.min(rect.height), cx.canvas_size),
                border.color,
            )
        });
        let radius = b.radius.map_or(0.0, |r| {
            r.resolve(rect.width.min(rect.height), cx.canvas_size)
        });
        paint::fill_box(cx.canvas, rect, b.fill, border, radius);
        let style = b.style.merged_over(style);
        self.draw_nodes(
            cx,
            &b.children,
            content,
            &style,
            &format!("{path}.children"),
        )
    }

    fn draw_text(
        &self,
        cx: &mut Ctx,
        t: &TextNode,
        rect: Rect,
        parent: &Style,
        path: &str,
    ) -> Result<()> {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return Ok(());
        }
        let base = t.style.merged_over(parent);
        let base_size = self.font_size(&base, cx.canvas_size);

        // Resolve spans: (text, family, size, color, line height)
        let plain = t
            .text
            .iter()
            .map(|text| (text, Style::default(), path.to_string()));
        let spans = t
            .spans
            .iter()
            .enumerate()
            .map(|(i, s)| (&s.text, s.style.clone(), format!("{path}.spans[{i}]")));
        let mut runs: Vec<Run> = Vec::new();
        for (text, style, path) in plain.chain(spans) {
            let style = style.merged_over(&base);
            runs.push(Run {
                text: render_str(text, cx.vars, &path)?,
                family: self.family(&style, &path)?,
                size: self.font_size(&style, cx.canvas_size),
                color: style.color.unwrap_or(self.options.color).to_array(),
                line_height: style.line_height.unwrap_or(self.options.line_height),
            });
        }

        let fallback = self.fonts.families();
        let mut shape = |scale: f32| {
            let cache = &mut *cx.cache;
            TextLayout::new(
                &mut cache.fonts,
                &mut cache.layout,
                &runs,
                fallback,
                scale,
                rect.width,
                t.wrap,
                t.align,
            )
        };
        let mut layout = shape(1.0);
        let fits = |l: &TextLayout| l.width <= rect.width + 0.5 && l.height <= rect.height + 0.5;
        if !fits(&layout) && t.fit == Fit::Shrink {
            // Binary search the largest scale (down to min_size) at which the text fits
            let min_size = t
                .min_size
                .map_or(base_size * 0.25, |m| m.resolve(0.0, cx.canvas_size));
            let (mut lo, mut hi) = ((min_size / base_size).min(1.0), 1.0_f32);
            layout = shape(lo);
            if fits(&layout) {
                for _ in 0..8 {
                    let mid = (lo + hi) / 2.0;
                    let candidate = shape(mid);
                    if fits(&candidate) {
                        (lo, layout) = (mid, candidate);
                    } else {
                        hi = mid;
                    }
                }
            }
        }
        if !fits(&layout) {
            let overflow = Overflow {
                path: path.to_string(),
                needed: (layout.width, layout.height),
                available: (rect.width, rect.height),
            };
            if self.options.strict {
                return Err(Error::Overflow(overflow));
            }
            cx.report.overflows.push(overflow);
        }

        let offset = match t.valign {
            VAlign::Top => 0.0,
            VAlign::Middle => (rect.height - layout.height) / 2.0,
            VAlign::Bottom => rect.height - layout.height,
        };
        let origin = (rect.x.round(), (rect.y + offset).round());
        draw_layout(cx.canvas, &mut *cx.cache, &layout.layout, origin);
        Ok(())
    }

    fn draw_image(&self, cx: &mut Ctx, node: &ImageNode, rect: Rect, path: &str) -> Result<()> {
        let name = render_str(&node.src, cx.vars, path)?;
        let src = cx.assets.get(&name).ok_or_else(|| Error::MissingAsset {
            path: path.to_string(),
            name: name.to_string(),
        })?;
        let (iw, ih) = (src.width() as f32, src.height() as f32);
        if iw == 0.0 || ih == 0.0 || rect.width < 0.5 || rect.height < 0.5 {
            return Ok(());
        }
        // crop: source region; dest: output rect
        let (crop, dest) = match node.fit {
            ImageFit::Fill => ((0.0, 0.0, iw, ih), rect),
            ImageFit::Contain => {
                let s = (rect.width / iw).min(rect.height / ih);
                let (w, h) = (iw * s, ih * s);
                let dest = Rect::new(
                    rect.x + (rect.width - w) / 2.0,
                    rect.y + (rect.height - h) / 2.0,
                    w,
                    h,
                );
                ((0.0, 0.0, iw, ih), dest)
            }
            ImageFit::Cover => {
                let s = (rect.width / iw).max(rect.height / ih);
                let (cw, ch) = (rect.width / s, rect.height / s);
                (((iw - cw) / 2.0, (ih - ch) / 2.0, cw, ch), rect)
            }
        };
        let crop = [
            crop.0.round(),
            crop.1.round(),
            crop.2.round().max(1.0),
            crop.3.round().max(1.0),
        ]
        .map(|v| v as u32);
        let (dw, dh) = (
            dest.width.round().max(1.0) as u32,
            dest.height.round().max(1.0) as u32,
        );
        let key: ScaledKey = (
            Arc::as_ptr(src) as usize,
            [crop[0], crop[1], crop[2], crop[3], dw, dh],
        );
        let scaled = match cx.cache.scaled.get(&key) {
            Some(img) => img.clone(),
            None => {
                let view = imageops::crop_imm(src.as_ref(), crop[0], crop[1], crop[2], crop[3]);
                let img = Arc::new(imageops::resize(
                    &*view,
                    dw,
                    dh,
                    imageops::FilterType::Triangle,
                ));
                if cx.cache.scaled.len() >= SCALED_CACHE_LIMIT {
                    cx.cache.scaled.clear();
                }
                cx.cache.scaled.insert(key, img.clone());
                img
            }
        };
        paint::draw_image(
            cx.canvas,
            &scaled,
            dest.x.round() as i64,
            dest.y.round() as i64,
        );
        Ok(())
    }

    fn draw_custom(&self, cx: &mut Ctx, node: &CustomNode, rect: Rect, path: &str) -> Result<()> {
        let element = self
            .elements
            .get(&node.kind)
            .ok_or_else(|| Error::UnknownElement {
                path: path.to_string(),
                kind: node.kind.clone(),
            })?;
        let props = fill_props(&node.props, cx.vars, path)?;
        let mut ecx = ElementContext {
            canvas: cx.canvas,
            rect,
            props: &props,
        };
        element.draw(&mut ecx).map_err(|source| Error::Element {
            path: path.to_string(),
            kind: node.kind.clone(),
            source,
        })
    }

    fn family(&self, style: &Style, path: &str) -> Result<String> {
        let alias = match style.font.as_deref() {
            Some(alias) => alias,
            None => self.fonts.default_alias().ok_or(Error::NoFonts)?,
        };
        self.fonts
            .family(alias)
            .map(str::to_string)
            .ok_or_else(|| Error::UnknownFont {
                path: path.to_string(),
                font: alias.to_string(),
            })
    }

    fn font_size(&self, style: &Style, canvas: (f32, f32)) -> f32 {
        style
            .size
            .unwrap_or(self.options.font_size)
            .resolve(0.0, canvas)
            .max(0.1)
    }
}

struct Ctx<'a> {
    canvas: &'a mut RgbaImage,
    canvas_size: (f32, f32),
    vars: &'a dyn Vars,
    assets: &'a Assets,
    cache: &'a mut Cache,
    report: Report,
}

struct Run<'a> {
    text: Cow<'a, str>,
    family: String,
    size: f32,
    color: Brush,
    line_height: f32,
}

struct TextLayout {
    layout: Layout<Brush>,
    width: f32,
    height: f32,
}

impl TextLayout {
    /// Shapes `runs` at `scale` times their size and breaks them into lines `width` wide.
    ///
    /// Characters missing from a run's font are drawn with the first of `fallback` that has them.
    #[allow(clippy::too_many_arguments)]
    fn new(
        fonts: &mut FontContext,
        layout_cx: &mut LayoutContext<Brush>,
        runs: &[Run],
        fallback: &[String],
        scale: f32,
        width: f32,
        wrap: Wrap,
        align: Align,
    ) -> Self {
        let text: String = runs.iter().map(|r| r.text.as_ref()).collect();
        let mut builder = layout_cx.ranged_builder(fonts, &text, 1.0, true);
        match wrap {
            // Break between words; break inside a word only when it does not fit on a line
            Wrap::Word => builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere)),
            Wrap::Glyph => builder.push_default(StyleProperty::WordBreak(WordBreak::BreakAll)),
            Wrap::None => builder.push_default(StyleProperty::TextWrapMode(TextWrapMode::NoWrap)),
        }
        let mut start = 0;
        for r in runs {
            let range = start..start + r.text.len();
            start = range.end;
            let families = std::iter::once(&r.family)
                .chain(fallback.iter().filter(|f| **f != r.family))
                .map(|f| FontFamilyName::Named(Cow::Owned(f.clone())))
                .collect::<Vec<_>>();
            let style = [
                StyleProperty::FontFamily(FontFamily::List(Cow::Owned(families))),
                StyleProperty::FontSize(r.size * scale),
                StyleProperty::LineHeight(LineHeight::FontSizeRelative(r.line_height)),
                StyleProperty::Brush(r.color),
            ];
            for property in style {
                builder.push(property, range.clone());
            }
        }
        let mut layout = builder.build(&text);
        // Alignment is applied while breaking lines, so it is set first
        let alignment = match align {
            Align::Left => Alignment::Left,
            Align::Center => Alignment::Center,
            Align::Right => Alignment::Right,
            Align::Justify => Alignment::Justify,
        };
        layout.set_alignment(
            alignment,
            AlignmentOptions {
                align_when_overflowing: true,
                ..AlignmentOptions::default()
            },
        );
        layout.break_all_lines(Some(width));
        Self {
            width: layout.width(),
            height: layout.height(),
            layout,
        }
    }
}

/// Draws every glyph of `layout` with its top-left corner at `origin`.
fn draw_layout(
    canvas: &mut RgbaImage,
    cache: &mut Cache,
    layout: &Layout<Brush>,
    origin: (f32, f32),
) {
    for line in layout.lines() {
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let run = glyph_run.run();
            let font = run.font();
            let Some(font_ref) = FontRef::from_index(font.data.data(), font.index as usize) else {
                continue;
            };
            let coords: Vec<i16> = run
                .normalized_coords()
                .iter()
                .map(|c| c.to_bits())
                .collect();
            let size = run.font_size();
            let color = glyph_run.style().brush;
            for glyph in glyph_run.positioned_glyphs() {
                let x = origin.0 + glyph.x;
                let y = (origin.1 + glyph.y).round();
                let px = x.floor();
                let bin = ((x - px) * SUBPIXEL_BINS).floor().min(SUBPIXEL_BINS - 1.0) as u8;
                let key: GlyphKey = (
                    font.data.id(),
                    font.index,
                    glyph.id,
                    size.to_bits(),
                    bin,
                    coords.clone(),
                );
                if !cache.glyphs.contains_key(&key) {
                    if cache.glyphs.len() >= GLYPH_CACHE_LIMIT {
                        cache.glyphs.clear();
                    }
                    let mut scaler = cache
                        .scaler
                        .builder(font_ref)
                        .size(size)
                        .normalized_coords(&coords)
                        .build();
                    let image = Render::new(&[
                        Source::ColorOutline(0),
                        Source::ColorBitmap(StrikeWith::BestFit),
                        Source::Outline,
                    ])
                    .format(Format::Alpha)
                    .offset(Vector::new(f32::from(bin) / SUBPIXEL_BINS, 0.0))
                    .render(&mut scaler, glyph.id as u16);
                    cache.glyphs.insert(key.clone(), image);
                }
                if let Some(image) = &cache.glyphs[&key] {
                    blit_glyph(canvas, image, px as i64, y as i64, color);
                }
            }
        }
    }
}

/// Blends a rasterized glyph whose origin (on the baseline) is at `(x, y)`.
fn blit_glyph(canvas: &mut RgbaImage, image: &GlyphImage, x: i64, y: i64, color: Brush) {
    let p = image.placement;
    let (x0, y0) = (x + i64::from(p.left), y - i64::from(p.top));
    let (w, h) = (p.width as usize, p.height as usize);
    for row in 0..h {
        for col in 0..w {
            let i = row * w + col;
            let rgba = match image.content {
                Content::Mask => {
                    let alpha = u16::from(image.data[i]) * u16::from(color[3]) / 255;
                    [color[0], color[1], color[2], alpha as u8]
                }
                Content::Color => {
                    let d = &image.data[i * 4..i * 4 + 4];
                    [d[0], d[1], d[2], d[3]]
                }
                Content::SubpixelMask => continue,
            };
            if rgba[3] > 0 {
                paint::blend_pixel(canvas, x0 + col as i64, y0 + row as i64, rgba);
            }
        }
    }
}

fn render_str<'a>(s: &'a TemplateString, vars: &dyn Vars, path: &str) -> Result<Cow<'a, str>> {
    s.render(vars).map_err(|name| Error::MissingVar {
        path: path.to_string(),
        name,
    })
}

fn fill_props(
    props: &Map<String, Value>,
    vars: &dyn Vars,
    path: &str,
) -> Result<Map<String, Value>> {
    fn fill(v: &Value, vars: &dyn Vars, path: &str) -> Result<Value> {
        Ok(match v {
            Value::String(s) => {
                Value::String(render_str(&TemplateString::parse(s), vars, path)?.into_owned())
            }
            Value::Array(a) => Value::Array(
                a.iter()
                    .map(|v| fill(v, vars, path))
                    .collect::<Result<_>>()?,
            ),
            Value::Object(m) => Value::Object(fill_props(m, vars, path)?),
            other => other.clone(),
        })
    }
    props
        .iter()
        .map(|(k, v)| Ok((k.clone(), fill(v, vars, path)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays out `text` in the font file `font` at 20px, `width` px wide.
    pub(super) fn lay_out(font: &str, text: &str, width: f32, align: Align) -> TextLayout {
        let mut fonts = Fonts::new();
        fonts
            .add("f", std::fs::read(format!("fonts/{font}")).unwrap())
            .unwrap();
        let mut font_cx = FontContext {
            collection: fonts.collection.clone(),
            source_cache: SourceCache::default(),
        };
        let run = Run {
            text: text.into(),
            family: fonts.family("f").unwrap().to_string(),
            size: 20.0,
            color: [0, 0, 0, 255],
            line_height: 1.25,
        };
        TextLayout::new(
            &mut font_cx,
            &mut LayoutContext::new(),
            &[run],
            fonts.families(),
            1.0,
            width,
            Wrap::Word,
            align,
        )
    }

    /// For each line: its text, whether its runs are right-to-left, and the x range its glyph
    /// runs cover (including justification space).
    fn lines(layout: &TextLayout, text: &str) -> Vec<(String, bool, f32, f32)> {
        layout
            .layout
            .lines()
            .map(|line| {
                let (mut x0, mut x1, mut rtl) = (f32::MAX, f32::MIN, false);
                for item in line.items() {
                    if let PositionedLayoutItem::GlyphRun(run) = item {
                        x0 = x0.min(run.offset());
                        x1 = x1.max(run.offset() + run.advance());
                        rtl |= run.run().is_rtl();
                    }
                }
                (text[line.text_range()].to_string(), rtl, x0, x1)
            })
            .collect()
    }

    const ARABIC: &str = "مرحبا بالعالم هذا نص عربي طويل يجب أن ينقسم إلى عدة أسطر داخل المربع";
    const ARABIC_FONT: &str = "noto-sans-arabic-v28-arabic-regular.ttf";
    const THAI_FONT: &str = "noto-sans-thai-v25-thai-regular.ttf";

    #[test]
    fn arabic_wraps_right_to_left() {
        let layout = lay_out(ARABIC_FONT, ARABIC, 150.0, Align::Right);
        let lines = lines(&layout, ARABIC);
        assert!(lines.len() >= 3, "{lines:#?}");
        // Lines keep the text in logical order and every run is right-to-left
        let joined: String = lines.iter().map(|l| l.0.as_str()).collect();
        assert_eq!(joined, ARABIC);
        for (text, rtl, _, x1) in &lines {
            assert!(rtl, "{text:?} is not right-to-left");
            assert!(
                (x1 - 150.0).abs() < 0.5,
                "{text:?} ends at {x1}, not the right edge"
            );
        }
        assert!(layout.width <= 150.0, "width {}", layout.width);
    }

    #[test]
    fn arabic_justify_fills_lines_and_starts_last_line_on_the_right() {
        let layout = lay_out(ARABIC_FONT, ARABIC, 150.0, Align::Justify);
        let lines = lines(&layout, ARABIC);
        let (last, full) = lines.split_last().unwrap();
        for (text, _, x0, x1) in full {
            // A trailing space hangs past the left edge, so x0 can be negative
            assert!(
                *x0 <= 0.5 && (x1 - 150.0).abs() < 0.5,
                "{text:?}: {x0}..{x1}"
            );
        }
        assert!(
            last.2 > 1.0 && (last.3 - 150.0).abs() < 0.5,
            "last line {last:?}"
        );
    }

    #[test]
    fn thai_justify_stretches_only_lines_with_spaces() {
        // Thai uses spaces between phrases, not words: justify can only widen those spaces
        let text = "วันนี้อากาศดีมาก เราจะไปเที่ยวทะเลกัน ที่จังหวัดชลบุรี กับเพื่อนๆ หลายคน";
        let layout = lay_out(THAI_FONT, text, 150.0, Align::Justify);
        let lines = lines(&layout, text);
        assert!(lines.len() >= 3, "{lines:#?}");
        let (_, full) = lines.split_last().unwrap();
        let mut stretched = 0;
        for (line, _, x0, x1) in full {
            assert!(x0.abs() < 0.5, "{line:?} starts at {x0}");
            if line.trim_end().contains(' ') {
                // The trailing space hangs past the right edge, so the run can end after 150
                assert!(*x1 >= 149.5, "{line:?} not stretched: ends at {x1}");
                stretched += 1;
            } else {
                assert!(*x1 <= 150.5, "{line:?} ends at {x1}");
            }
        }
        assert!(stretched > 0, "no line was stretched: {lines:#?}");

        // Without spaces nothing can be stretched: lines stay left-aligned inside the box
        let text: String = text.split(' ').collect();
        let layout = lay_out(THAI_FONT, &text, 150.0, Align::Justify);
        for (line, _, x0, x1) in self::lines(&layout, &text) {
            assert!(x0.abs() < 0.5 && x1 <= 150.5, "{line:?}: {x0}..{x1}");
        }
    }
}

#[cfg(all(test, feature = "complex-scripts"))]
mod thai_tests {
    use super::tests::lay_out;
    use crate::Align;

    /// The text of each line when `text` is laid out `width` px wide in Noto Sans Thai at 20px.
    fn thai_lines(text: &str, width: f32) -> Vec<String> {
        let layout = lay_out(
            "noto-sans-thai-v25-thai-regular.ttf",
            text,
            width,
            Align::Left,
        );
        layout
            .layout
            .lines()
            .map(|line| text[line.text_range()].to_string())
            .collect()
    }

    #[test]
    fn thai_breaks_between_words() {
        let lines = thai_lines("วันนี้อากาศดีมากเราจะไปเที่ยวทะเลกันที่จังหวัดชลบุรี", 120.0);
        assert!(lines.len() > 2, "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("จังหวัด")), "{lines:?}");
    }
}
