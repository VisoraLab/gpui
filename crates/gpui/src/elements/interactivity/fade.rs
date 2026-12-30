//! Fades between an element's style and that of its hover or press state.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use refineable::Refineable as _;

use crate::{Background, Fill, Hsla, Interpolate, Rgba, Style, StyleRefinement};

/// How long the styles that follow the pointer take to change: those of
/// `hover`, `group_hover`, `active` and `group_active`. Only colors and opacity
/// fade; the rest of these styles changes at once. Zero, the default, changes
/// them at once, and [`App::reduce_motion`](crate::App::reduce_motion) too.
/// Only elements with an id fade, as they keep state between frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateTransitions {
    /// For a hover style to show and to go.
    pub hover: Duration,
    /// For a press style to show.
    pub press: Duration,
    /// For a press style to go once released, which shows a quick tap.
    pub release: Duration,
}

impl StateTransitions {
    /// Every style changes at once.
    pub const INSTANT: Self = Self {
        hover: Duration::ZERO,
        press: Duration::ZERO,
        release: Duration::ZERO,
    };

    fn toward(&self, state: State, on: bool) -> Duration {
        match (state, on) {
            (State::Hover, _) => self.hover,
            (State::Press, true) => self.press,
            (State::Press, false) => self.release,
        }
    }
}

/// What a style follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Hover,
    Press,
}

/// The fade of each style of an element that follows the pointer.
#[derive(Default)]
pub(crate) struct StateFades {
    pub(crate) hover: Fade,
    pub(crate) group_hover: Fade,
    pub(crate) active: Fade,
    pub(crate) group_active: Fade,
}

/// How much of a style is shown, from 0 to 1, on its way to `on`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Fade {
    on: bool,
    /// How much was shown at the last change.
    from: f32,
    /// When it last changed and how long it takes. `None` once it does not move.
    moving: Option<(Instant, Duration)>,
}

impl Fade {
    /// How much is shown at `now`.
    fn amount(&self, now: Instant) -> f32 {
        let end = if self.on { 1.0 } else { 0.0 };
        let Some((changed, lasts)) = self.moving else {
            return end;
        };
        let time = now.saturating_duration_since(changed).as_secs_f32() / lasts.as_secs_f32();
        self.from + (end - self.from) * ease_out(time.min(1.0))
    }

    /// Moves toward `on`, from where it is, in `lasts` for a whole change.
    fn follow(&mut self, on: bool, now: Instant, lasts: Duration) -> f32 {
        if on != self.on {
            let from = self.amount(now);
            let end = if on { 1.0 } else { 0.0 };
            // Only the rest of the way, when it turns back on its way.
            let lasts = lasts.mul_f32((end - from).abs());
            *self = Self {
                on,
                from,
                moving: (!lasts.is_zero()).then_some((now, lasts)),
            };
        }
        if let Some((changed, lasts)) = self.moving
            && now.saturating_duration_since(changed) >= lasts
        {
            self.moving = None;
        }
        self.amount(now)
    }
}

/// The fades of one element while its style is computed.
pub(crate) struct FadeFrame<'a> {
    pub(crate) fades: Option<&'a RefCell<StateFades>>,
    /// Only painting moves them, which sees the pointer where it is: layout and
    /// prepaint read them as painted last.
    pub(crate) advance: bool,
    pub(crate) now: Instant,
    pub(crate) transitions: StateTransitions,
    /// Whether one of them is still on its way, to ask for the next frame.
    pub(crate) moving: Cell<bool>,
}

impl FadeFrame<'_> {
    /// Refines `style` by `refinement` as far as its fade reached toward `on`.
    pub(crate) fn refine(
        &self,
        style: &mut Style,
        refinement: &StyleRefinement,
        on: bool,
        state: State,
        fade: fn(&mut StateFades) -> &mut Fade,
    ) {
        let Some(fades) = self.fades else {
            if on {
                style.refine(refinement);
            }
            return;
        };
        let mut fades = fades.borrow_mut();
        let fade = fade(&mut fades);
        let lasts = self.transitions.toward(state, on);
        let amount = if self.advance {
            fade.follow(on, self.now, lasts)
        } else if lasts.is_zero() {
            // Without a fade, as the state is now, which painting will follow.
            if on { 1.0 } else { 0.0 }
        } else {
            fade.amount(self.now)
        };
        if fade.moving.is_some() {
            self.moving.set(true);
        }
        refine_partly(style, refinement, on, amount);
    }
}

/// Fast at first, to answer the pointer at once.
fn ease_out(time: f32) -> f32 {
    1.0 - (1.0 - time).powi(3)
}

/// Refines `style` by `refinement`, its colors and opacity only `amount` of the
/// way, and the rest of it as `on` says.
fn refine_partly(style: &mut Style, refinement: &StyleRefinement, on: bool, amount: f32) {
    // Where it rests, as without a fade.
    if on && amount >= 1.0 {
        return style.refine(refinement);
    }
    if !on && amount <= 0.0 {
        return;
    }
    let before = style.clone();
    let mut after = before.clone();
    after.refine(refinement);
    if on {
        *style = after.clone();
    }
    style.background = mix_fill(before.background, after.background, on, amount);
    style.border_color = mix_color(before.border_color, after.border_color, amount);
    // Without a color of its own, text has that of its parent, unknown here.
    style.text.color = match (before.text.color, after.text.color) {
        (Some(from), Some(to)) => Some(mix(from, to, amount)),
        (from, to) => {
            if on {
                to
            } else {
                from
            }
        }
    };
    style.opacity = match (before.opacity, after.opacity) {
        (None, None) => None,
        (from, to) => Some(f32::interpolate(
            from.unwrap_or(1.0),
            to.unwrap_or(1.0),
            amount,
        )),
    };
}

/// Mixes solid fills, from none at all as from their color made transparent.
/// Gradients and patterns change at once.
fn mix_fill(from: Option<Fill>, to: Option<Fill>, on: bool, amount: f32) -> Option<Fill> {
    let solid = |fill: &Option<Fill>| match fill {
        None => Some(None),
        Some(Fill::Color(background)) => background.as_solid().map(Some),
    };
    let (Some(from_color), Some(to_color)) = (solid(&from), solid(&to)) else {
        return if on { to } else { from };
    };
    let color = mix_color(from_color, to_color, amount)?;
    Some(Fill::Color(Background::from(color)))
}

/// Mixes colors, from none at all as from the other made transparent.
fn mix_color(from: Option<Hsla>, to: Option<Hsla>, amount: f32) -> Option<Hsla> {
    match (from, to) {
        (None, None) => None,
        (Some(from), None) => Some(mix(from, from.opacity(0.0), amount)),
        (None, Some(to)) => Some(mix(to.opacity(0.0), to, amount)),
        (Some(from), Some(to)) => Some(mix(from, to, amount)),
    }
}

/// Mixes two colors in sRGB, as CSS does, which never goes through other hues.
fn mix(from: Hsla, to: Hsla, amount: f32) -> Hsla {
    // Exactly the colors at the ends, which the conversion would change a little.
    if amount <= 0.0 {
        return from;
    }
    if amount >= 1.0 {
        return to;
    }
    Rgba::interpolate(Rgba::from(from), Rgba::from(to), amount).into()
}
