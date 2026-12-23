//! Turns two controllers into one mouse.

/// A position on the overlay texture, in pixels.
pub type Position = (f32, f32);

/// Pulling the trigger moves the aim. A press stays where it began until the hand is this far from
/// it, which is about 4 cm in VR.
const PRESS_REACH: f32 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    Move(Position),
    Press(Position),
    Release(Position),
    /// The mouse left the card or the place it pressed. A press that was held is cancelled.
    Leave {
        pressed: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Hand {
    /// Where the hand points on the card.
    pub at: Option<Position>,
    pub trigger: bool,
}

/// One hand owns the mouse. The first hand on the card takes it, and a press by the other hand
/// takes it over. The mouse does not move during a press.
#[derive(Default)]
pub struct Pointers {
    hands: [Hand; 2],
    owner: Option<usize>,
    pressed: Option<Position>,
}

impl Pointers {
    pub fn hands(&self) -> &[Hand; 2] {
        &self.hands
    }

    pub fn hovering(&self) -> bool {
        self.owner.is_some()
    }

    pub fn update(&mut self, hands: [Hand; 2]) -> Vec<Input> {
        let before = std::mem::replace(&mut self.hands, hands);
        let mut inputs = Vec::new();
        if let Some(owner) = self.owner
            && hands[owner].at.is_none()
        {
            inputs.push(Input::Leave {
                pressed: self.pressed.take().is_some(),
            });
            self.owner = None;
        }
        // A trigger that was already down when the hand reached the card is not a click.
        let clicked =
            |hand: usize| hands[hand].trigger && !before[hand].trigger && before[hand].at.is_some();
        if self.pressed.is_none()
            && let Some(hand) = (0..2).find(|&hand| hands[hand].at.is_some() && clicked(hand))
        {
            self.owner = Some(hand);
        }
        self.owner = self
            .owner
            .or_else(|| (0..2).find(|&hand| hands[hand].at.is_some()));
        let Some(owner) = self.owner else {
            return inputs;
        };
        let Some(at) = hands[owner].at else {
            return inputs;
        };
        if let Some(start) = self.pressed {
            if (at.0 - start.0).hypot(at.1 - start.1) > PRESS_REACH {
                self.pressed = None;
                inputs.push(Input::Leave { pressed: true });
            } else if !hands[owner].trigger {
                self.pressed = None;
                inputs.push(Input::Release(start));
            }
            return inputs;
        }
        inputs.push(Input::Move(at));
        if clicked(owner) {
            self.pressed = Some(at);
            inputs.push(Input::Press(at));
        }
        inputs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AWAY: Hand = Hand {
        at: None,
        trigger: false,
    };

    fn on(x: f32, trigger: bool) -> Hand {
        Hand {
            at: Some((x, 0.0)),
            trigger,
        }
    }

    #[test]
    fn clicks_with_either_hand() {
        for hand in 0..2 {
            let both = |state: Hand| {
                let mut hands = [AWAY; 2];
                hands[hand] = state;
                hands
            };
            let mut pointers = Pointers::default();
            assert_eq!(
                pointers.update(both(on(1.0, false))),
                [Input::Move((1.0, 0.0))]
            );
            assert_eq!(
                pointers.update(both(on(2.0, true))),
                [Input::Move((2.0, 0.0)), Input::Press((2.0, 0.0))]
            );
            assert_eq!(
                pointers.update(both(on(2.0, false))),
                [Input::Release((2.0, 0.0))]
            );
        }
    }

    #[test]
    fn a_press_stays_put_while_the_aim_drifts() {
        let mut pointers = Pointers::default();
        pointers.update([on(200.0, false), AWAY]);
        pointers.update([on(200.0, true), AWAY]);
        assert_eq!(pointers.update([on(260.0, true), AWAY]), []);
        assert_eq!(
            pointers.update([on(290.0, false), AWAY]),
            [Input::Release((200.0, 0.0))]
        );
    }

    #[test]
    fn moving_far_away_cancels_the_press() {
        let mut pointers = Pointers::default();
        pointers.update([on(200.0, false), AWAY]);
        pointers.update([on(200.0, true), AWAY]);
        assert_eq!(
            pointers.update([on(320.0, true), AWAY]),
            [Input::Leave { pressed: true }]
        );
        assert_eq!(
            pointers.update([on(320.0, false), AWAY]),
            [Input::Move((320.0, 0.0))]
        );
    }

    #[test]
    fn a_trigger_held_before_reaching_the_card_does_not_click() {
        let mut pointers = Pointers::default();
        let held = Hand {
            at: None,
            trigger: true,
        };
        assert_eq!(pointers.update([held, AWAY]), []);
        assert_eq!(
            pointers.update([on(1.0, true), AWAY]),
            [Input::Move((1.0, 0.0))]
        );
        assert_eq!(
            pointers.update([on(1.0, true), AWAY]),
            [Input::Move((1.0, 0.0))]
        );
    }

    #[test]
    fn leaving_cancels_the_press() {
        let mut pointers = Pointers::default();
        pointers.update([on(1.0, false), AWAY]);
        pointers.update([on(1.0, true), AWAY]);
        assert_eq!(
            pointers.update([AWAY, AWAY]),
            [Input::Leave { pressed: true }]
        );
        assert!(!pointers.hovering());
    }

    #[test]
    fn a_press_takes_the_mouse_from_the_other_hand() {
        let mut pointers = Pointers::default();
        pointers.update([on(1.0, false), AWAY]);
        assert_eq!(
            pointers.update([on(1.0, false), on(5.0, false)]),
            [Input::Move((1.0, 0.0))]
        );
        assert_eq!(
            pointers.update([on(1.0, false), on(5.0, true)]),
            [Input::Move((5.0, 0.0)), Input::Press((5.0, 0.0))]
        );
    }
}
