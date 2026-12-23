//! What is on the overlay right now, advanced once per frame.

use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use futures_channel::mpsc::UnboundedSender;

use crate::{
    compositor::Compositor,
    pointer::{Input, Pointers},
    video::{Camera, Feed, Picture},
    vr::Vr,
};

const APPEAR: Duration = Duration::from_millis(280);
const LEAVE: Duration = Duration::from_millis(180);
/// Takes the card down when Home Assistant never says the visitor left.
const LONGEST: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, PartialEq)]
pub enum Event {
    /// Whether the video is moving.
    Live(bool),
    /// The card finished leaving.
    Gone,
}

pub struct Stage {
    /// `None` in previews.
    vr: Option<Vr>,
    camera: Camera,
    events: UnboundedSender<Event>,
    compositor: Option<Compositor>,
    /// The UI renderer's texture.
    ui: Option<*mut c_void>,
    ui_changed: bool,
    feed: Option<Feed>,
    picture: Option<Picture>,
    live: bool,
    pointers: Pointers,
    shown: bool,
    opened: Instant,
    /// How far the card has appeared, from 0 to 1.
    progress: f32,
    last_tick: Instant,
    failing: bool,
    #[cfg(test)]
    pub test_hands: [crate::pointer::Hand; 2],
    #[cfg(test)]
    pub ui_frames: u32,
}

impl Stage {
    pub fn new(vr: Option<Vr>, camera: Camera, events: UnboundedSender<Event>) -> Self {
        Self {
            vr,
            camera,
            events,
            compositor: None,
            ui: None,
            ui_changed: false,
            feed: None,
            picture: None,
            live: false,
            pointers: Pointers::default(),
            shown: false,
            opened: Instant::now(),
            progress: 0.0,
            last_tick: Instant::now(),
            failing: false,
            #[cfg(test)]
            test_hands: Default::default(),
            #[cfg(test)]
            ui_frames: 0,
        }
    }

    pub fn adapter(&self) -> Option<u32> {
        self.vr.as_ref().and_then(Vr::adapter)
    }

    pub fn vr(&self) -> Option<&Vr> {
        self.vr.as_ref()
    }

    pub fn show(&mut self) {
        self.shown = true;
        self.opened = Instant::now();
        if self.feed.is_none() {
            self.feed = Some(Feed::open(&self.camera, self.adapter()));
        }
    }

    pub fn hide(&mut self) {
        self.shown = false;
    }

    /// The UI renderer drew into `texture`.
    pub fn ui_drawn(&mut self, texture: Option<*mut c_void>) {
        #[cfg(test)]
        {
            self.ui_frames += 1;
        }
        self.ui = texture;
        self.ui_changed = true;
    }

    /// Advances one frame. Returns whether another one is needed and what the pointers did.
    pub fn tick(&mut self) -> (bool, Vec<Input>) {
        let elapsed = self.last_tick.elapsed().min(Duration::from_millis(100));
        self.last_tick = Instant::now();
        if !self.shown && self.progress == 0.0 {
            return (false, Vec::new());
        }
        if self.opened.elapsed() > LONGEST {
            self.shown = false;
        }
        let step = if self.shown {
            elapsed.as_secs_f32() / APPEAR.as_secs_f32()
        } else {
            -elapsed.as_secs_f32() / LEAVE.as_secs_f32()
        };
        self.progress = (self.progress + step).clamp(0.0, 1.0);
        if self.progress == 0.0 && !self.shown {
            return (false, self.leave());
        }
        match self.advance(elapsed) {
            Ok(inputs) => {
                self.failing = false;
                (true, inputs)
            }
            Err(error) => {
                if !std::mem::replace(&mut self.failing, true) {
                    eprintln!("Could not draw the card: {error:#}");
                }
                (true, Vec::new())
            }
        }
    }

    fn leave(&mut self) -> Vec<Input> {
        self.feed = None;
        self.picture = None;
        self.live = false;
        if let Some(compositor) = &mut self.compositor {
            compositor.close_video();
        }
        if let Some(vr) = &mut self.vr
            && let Err(error) = vr.hide()
        {
            eprintln!("Could not hide the card: {error:#}");
        }
        _ = self.events.unbounded_send(Event::Gone);
        self.pointers.update(Default::default())
    }

    fn advance(&mut self, elapsed: Duration) -> Result<Vec<Input>> {
        let presence = 1.0 - (1.0 - self.progress).powi(3);
        let mut hands = match &mut self.vr {
            // The card stands still while it is pointed at, so the button is easy to hit.
            Some(vr) => vr.update(elapsed, presence, self.pointers.hovering())?,
            None => Default::default(),
        };
        #[cfg(test)]
        if self.vr.is_none() {
            hands = self.test_hands;
        }
        if !self.shown {
            hands = Default::default();
        }
        let mut changed = std::mem::take(&mut self.ui_changed) || hands != *self.pointers.hands();
        let inputs = self.pointers.update(hands);

        let picture = self.feed.as_ref().and_then(Feed::picture);
        if self.live != picture.is_some() {
            self.live = picture.is_some();
            _ = self.events.unbounded_send(Event::Live(self.live));
        }
        if picture.is_some() && picture != self.picture {
            self.picture = picture;
            changed = true;
        }
        if changed && let Err(error) = self.draw() {
            self.ui_changed = true;
            return Err(error);
        }
        Ok(inputs)
    }

    fn draw(&mut self) -> Result<()> {
        let ui = self.ui.context("The UI has not drawn yet")?;
        if self
            .compositor
            .as_ref()
            .is_none_or(|compositor| !compositor.matches(ui))
        {
            self.compositor = Some(Compositor::new(ui)?);
        }
        let compositor = self.compositor.as_mut().unwrap();
        let texture = compositor.draw(ui, self.picture.as_ref(), self.pointers.hands())?;
        match &mut self.vr {
            Some(vr) => vr.submit(texture),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    pub fn read_back(&self) -> Result<image::RgbaImage> {
        self.compositor
            .as_ref()
            .context("Nothing was drawn")?
            .read_back()
    }
}
