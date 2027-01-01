use std::{
    ops::Range,
    time::{Duration, Instant},
};

use crate::{
    Bounds, GlobalElementId, Hsla, PaintOperation, Pixels, Point, Primitive, Rgba, ScaledPixels,
    Scene, TransformationMatrix,
};

/// Timing for a one-shot paint animation. Geometry and hit testing stay at their final layout.
#[derive(Clone, Copy)]
pub struct PaintTiming {
    /// Time at which the animation started.
    pub started: Instant,
    /// Time taken to reach the final paint.
    pub duration: Duration,
    /// Progress curve in the range zero through one.
    pub easing: fn(f32) -> f32,
}

impl PaintTiming {
    fn progress(self, now: Instant) -> Option<f32> {
        let elapsed = now.saturating_duration_since(self.started);
        (elapsed < self.duration)
            .then(|| (self.easing)(elapsed.as_secs_f32() / self.duration.as_secs_f32()))
    }
}

/// The initial state of a paint transition. The element paints its final state normally.
#[derive(Clone, Copy)]
pub enum PaintTransition {
    /// Animate from this offset to the element's final position.
    Offset(Point<Pixels>),
    /// Fade in while moving from the supplied offset. A zero offset preserves row geometry.
    Appear(Point<Pixels>),
    /// Animate a quad from another rectangle to its final bounds.
    QuadBounds(Bounds<Pixels>),
    /// Rotate an SVG from this difference in turns around its center.
    SvgRotation {
        /// Initial angle relative to the final SVG rotation.
        turns: f32,
        /// Pivot in window coordinates.
        center: Point<Pixels>,
    },
    /// Blend a quad background or border to its final color.
    QuadColor {
        /// Color at the start of the transition.
        from: Rgba,
        /// Whether the affected paint is the border.
        border: bool,
    },
}

#[derive(Clone)]
pub(super) struct ControlMotion {
    pub(super) range: Range<usize>,
    pub(super) timing: PaintTiming,
    pub(super) transition: PaintTransition,
}

#[derive(Clone)]
pub(super) struct SurfaceMotion {
    pub(super) id: GlobalElementId,
    pub(super) range: Range<usize>,
    pub(super) enter: Duration,
    pub(super) exit: Duration,
    pub(super) ease_in: fn(f32) -> f32,
    pub(super) ease_out: fn(f32) -> f32,
    pub(super) shift: Point<Pixels>,
    pub(super) started: Instant,
}

struct FadingSurface {
    motion: SurfaceMotion,
    operations: Vec<PaintOperation>,
    opacity: f32,
}

#[derive(Default)]
pub(super) struct PaintMotion {
    leaving: Vec<FadingSurface>,
    scratch: Scene,
}

impl PaintMotion {
    pub(super) fn retains_image(&self, tile: &crate::AtlasTile) -> bool {
        self.leaving.iter().any(|surface| {
            surface.operations.iter().any(|op| {
                matches!(op, PaintOperation::Primitive(Primitive::PolychromeSprite(sprite)) if sprite.tile == *tile)
            })
        })
    }

    pub(super) fn clear(&mut self) {
        self.leaving.clear();
        self.scratch.clear();
    }

    pub(super) fn finish_frame(
        &mut self,
        previous: &[SurfaceMotion],
        next: &[SurfaceMotion],
        scene: &Scene,
        now: Instant,
    ) {
        self.leaving
            .retain(|ghost| !next.iter().any(|surface| surface.id == ghost.motion.id));
        for old in previous {
            if next.iter().any(|surface| surface.id == old.id) {
                continue;
            }
            let opacity = old.enter_opacity(now);
            if opacity <= 0. {
                continue;
            }
            let mut motion = old.clone();
            motion.started = now;
            self.leaving.push(FadingSurface {
                motion,
                operations: scene.paint_operations[old.range.clone()].to_vec(),
                opacity,
            });
        }
    }

    pub(super) fn present<'a>(
        &'a mut self,
        scene: &'a Scene,
        surfaces: &[SurfaceMotion],
        controls: &[ControlMotion],
        now: Instant,
        scale: f32,
    ) -> (&'a Scene, bool) {
        self.leaving.retain(|ghost| {
            now.saturating_duration_since(ghost.motion.started) < ghost.motion.exit
        });
        let entering: Vec<_> = surfaces
            .iter()
            .filter_map(|surface| {
                let opacity = surface.enter_opacity(now);
                (opacity < 1.).then_some((surface, opacity))
            })
            .collect();
        let controls: Vec<_> = controls
            .iter()
            .filter_map(|control| {
                control
                    .timing
                    .progress(now)
                    .map(|progress| (control, progress))
            })
            .collect();
        if entering.is_empty() && self.leaving.is_empty() && controls.is_empty() {
            self.scratch.clear();
            return (scene, false);
        }
        self.scratch.clear();
        for (index, operation) in scene.paint_operations.iter().enumerate() {
            // Nested floating surfaces compose their opacity and offset.
            let (opacity, shift) = entering
                .iter()
                .filter(|(surface, _)| surface.range.contains(&index))
                .fold((1., Point::default()), |(alpha, offset), (surface, progress)| {
                    (alpha * progress, offset + surface.shift * (1. - progress))
                });
            let effects = controls
                .iter()
                .filter(|(control, _)| control.range.contains(&index))
                .map(|(control, progress)| (control.transition, *progress));
            replay_op(
                &mut self.scratch,
                operation,
                opacity,
                shift.scale(scale),
                effects,
                scale,
            );
        }
        for ghost in &self.leaving {
            let motion = &ghost.motion;
            let elapsed = now.saturating_duration_since(motion.started);
            let progress = (motion.ease_out)(elapsed.as_secs_f32() / motion.exit.as_secs_f32());
            let opacity = ghost.opacity * (1. - progress);
            let offset = (motion.shift * (1. - opacity)).scale(scale);
            for operation in &ghost.operations {
                replay_op(
                    &mut self.scratch,
                    operation,
                    opacity,
                    offset,
                    std::iter::empty(),
                    scale,
                );
            }
        }
        self.scratch.finish();
        (&self.scratch, true)
    }
}

impl SurfaceMotion {
    fn enter_opacity(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed < self.enter {
            (self.ease_in)(elapsed.as_secs_f32() / self.enter.as_secs_f32())
        } else {
            1.
        }
    }
}

fn replay_op(
    scene: &mut Scene,
    operation: &PaintOperation,
    mut opacity: f32,
    mut offset: Point<ScaledPixels>,
    effects: impl Iterator<Item = (PaintTransition, f32)>,
    scale: f32,
) {
    let mut effects = effects.peekable();
    while let Some((effect, progress)) = effects.peek().copied() {
        let translation = match effect {
            PaintTransition::Offset(translation) => translation,
            PaintTransition::Appear(translation) => {
                opacity *= progress;
                translation
            }
            _ => break,
        };
        offset += (translation * (1. - progress)).scale(scale);
        effects.next();
    }
    match operation {
        PaintOperation::StartLayer(bounds) => {
            let mut bounds = *bounds;
            bounds.origin += offset;
            scene.push_layer(bounds);
        }
        PaintOperation::EndLayer => scene.pop_layer(),
        PaintOperation::Primitive(primitive)
            if opacity == 1. && offset == Point::default() && effects.peek().is_none() =>
        {
            scene.insert_primitive(primitive.clone());
        }
        PaintOperation::Primitive(primitive) if opacity > 0. => {
            let mut primitive = primitive.clone();
            for (effect, progress) in effects {
                match (effect, &mut primitive) {
                    (PaintTransition::QuadBounds(from), Primitive::Quad(quad)) => {
                        let from = from.scale(scale);
                        quad.bounds.origin += (from.origin - quad.bounds.origin) * (1. - progress);
                        quad.bounds.size.width +=
                            (from.size.width - quad.bounds.size.width) * (1. - progress);
                        quad.bounds.size.height +=
                            (from.size.height - quad.bounds.size.height) * (1. - progress);
                    }
                    (
                        PaintTransition::SvgRotation { turns, center },
                        Primitive::MonochromeSprite(sprite),
                    ) => {
                        let center = center.scale(scale);
                        let transformation = TransformationMatrix::unit()
                            .translate(center)
                            .rotate(crate::radians(
                                std::f32::consts::TAU * turns * (1. - progress),
                            ))
                            .translate(center * -1.);
                        sprite.transformation = transformation.compose(sprite.transformation);
                    }
                    (PaintTransition::QuadColor { from, border: true }, Primitive::Quad(quad)) => {
                        quad.border_color =
                            interpolate_color(from, quad.border_color.into(), progress).into();
                    }
                    (
                        PaintTransition::QuadColor {
                            from,
                            border: false,
                        },
                        Primitive::Quad(quad),
                    ) => {
                        let color = interpolate_color(from, quad.background.solid.into(), progress);
                        quad.background = Hsla::from(color).into();
                    }
                    (PaintTransition::Offset(translation), _) => {
                        offset += (translation * (1. - progress)).scale(scale);
                    }
                    (PaintTransition::Appear(translation), _) => {
                        opacity *= progress;
                        offset += (translation * (1. - progress)).scale(scale);
                    }
                    _ => {}
                }
            }
            match &mut primitive {
                Primitive::Shadow(shadow) => {
                    shadow.bounds.origin += offset;
                    shadow.color = shadow.color.opacity(opacity);
                }
                Primitive::Quad(quad) => {
                    quad.bounds.origin += offset;
                    quad.background = quad.background.opacity(opacity);
                    quad.border_color = quad.border_color.opacity(opacity);
                }
                Primitive::Path(path) => {
                    path.bounds.origin += offset;
                    for vertex in &mut path.vertices {
                        vertex.xy_position += offset;
                    }
                    path.color = path.color.opacity(opacity);
                }
                Primitive::Underline(underline) => {
                    underline.bounds.origin += offset;
                    underline.color = underline.color.opacity(opacity);
                }
                Primitive::MonochromeSprite(sprite) => {
                    sprite.bounds.origin += offset;
                    let [x, y] = sprite.transformation.translation;
                    // SVG rotation is around the old center. Move its center with the sprite.
                    let [[a, b], [c, d]] = sprite.transformation.rotation_scale;
                    let offset: [f32; 2] = [offset.x.0, offset.y.0];
                    sprite.transformation.translation = [
                        x + offset[0] * (1. - a) - offset[1] * b,
                        y - offset[0] * c + offset[1] * (1. - d),
                    ];
                    sprite.color = sprite.color.opacity(opacity);
                }
                Primitive::PolychromeSprite(sprite) => {
                    sprite.bounds.origin += offset;
                    sprite.opacity *= opacity;
                }
                Primitive::Surface(surface) => {
                    if opacity < 1. {
                        return;
                    }
                    surface.bounds.origin += offset;
                }
            }
            scene.insert_primitive(primitive);
        }
        PaintOperation::Primitive(_) => {}
    }
}

pub(crate) fn interpolate_color(mut from: Rgba, mut to: Rgba, t: f32) -> Rgba {
    if from.a == 0. {
        from = Rgba { a: 0., ..to };
    }
    if to.a == 0. {
        to = Rgba { a: 0., ..from };
    }
    let lerp = |from: f32, to: f32| from + (to - from) * t;
    Rgba {
        r: lerp(from.r, to.r),
        g: lerp(from.g, to.g),
        b: lerp(from.b, to.b),
        a: lerp(from.a, to.a),
    }
}
