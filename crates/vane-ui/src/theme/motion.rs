//! Motion tokens and reduced-motion-aware entrance/transition helpers for `vane-ui`.
//!
//! Respects operating-system and user reduced-motion preferences by collapsing durations to
//! zero and rendering elements immediately at rest with no animation frames scheduled.

use std::time::Duration;

use gpui_kit::{
    Animation, AnimationExt, AnyElement, ElementId, IntoElement, SharedString, Styled,
    ease_out_quint, px,
};

/// Launcher window entrance duration when motion is enabled.
pub const SUMMON: Duration = Duration::from_millis(140);
/// Panel, card, and drawer transition duration when motion is enabled.
pub const TRANSITION: Duration = Duration::from_millis(120);
/// Selection highlight glide duration when motion is enabled.
pub const GLIDE: Duration = Duration::from_millis(80);

const SUMMON_RISE: f32 = 8.0;
const SETTLE_RISE: f32 = 4.0;

/// Resolve the effective duration of an animation, returning `Duration::ZERO` under reduced motion.
#[must_use]
pub const fn effective_duration(base: Duration, reduce_motion: bool) -> Duration {
    if reduce_motion { Duration::ZERO } else { base }
}

fn animation(duration: Duration) -> Animation {
    Animation::new(duration).with_easing(ease_out_quint())
}

/// Fade in while rising 8 px on summon; renders immediately at rest when `reduce_motion` is true.
pub fn summon<E: IntoElement + Styled + 'static>(
    element: E,
    id: u64,
    reduce_motion: bool,
) -> AnyElement {
    if reduce_motion {
        return element.into_any_element();
    }
    element
        .with_animation(("summon", id), animation(SUMMON), |element, delta| {
            element.top(px(SUMMON_RISE * (1.0 - delta))).opacity(delta)
        })
        .into_any_element()
}

/// Fade in while settling 4 px for interior panels; renders at rest when `reduce_motion` is true.
pub fn settle<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<SharedString>,
    reduce_motion: bool,
) -> AnyElement {
    if reduce_motion {
        return element.into_any_element();
    }
    element
        .with_animation(
            ElementId::Name(id.into()),
            animation(TRANSITION),
            |element, delta| element.top(px(SETTLE_RISE * (1.0 - delta))).opacity(delta),
        )
        .into_any_element()
}

/// Slide a selection highlight from `from` to `to` px; jumps immediately when `reduce_motion` is true.
pub fn glide<E: IntoElement + Styled + 'static>(
    element: E,
    id: u64,
    (from, to): (f32, f32),
    reduce_motion: bool,
) -> AnyElement {
    if reduce_motion {
        return element.top(px(to)).into_any_element();
    }
    element
        .with_animation(("glide", id), animation(GLIDE), move |element, delta| {
            element.top(px(from + (to - from) * delta))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{GLIDE, SUMMON, TRANSITION, effective_duration};

    #[test]
    fn reduced_motion_collapses_all_motion_tokens_to_zero() {
        assert_eq!(effective_duration(SUMMON, false), SUMMON);
        assert_eq!(effective_duration(TRANSITION, false), TRANSITION);
        assert_eq!(effective_duration(GLIDE, false), GLIDE);

        assert_eq!(effective_duration(SUMMON, true), Duration::ZERO);
        assert_eq!(effective_duration(TRANSITION, true), Duration::ZERO);
        assert_eq!(effective_duration(GLIDE, true), Duration::ZERO);
    }
}
