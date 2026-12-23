//! Where things are on the overlay texture, in pixels. `ui/App.tsx` draws to the same numbers.

use crate::{pointer::Position, video};

pub const WIDTH: f32 = 1120.0;
pub const HEIGHT: f32 = 1000.0;
/// The space around the card, for its shadow.
pub const MARGIN: f32 = 48.0;
pub const CARD_HEIGHT: f32 = 900.0;
pub const CARD_RADIUS: f32 = 36.0;
pub const VIDEO_WIDTH: f32 = video::WIDTH as f32;
pub const VIDEO_HEIGHT: f32 = video::HEIGHT as f32;

pub fn on_card((x, y): Position) -> bool {
    (MARGIN..=MARGIN + VIDEO_WIDTH).contains(&x) && (MARGIN..=MARGIN + CARD_HEIGHT).contains(&y)
}
