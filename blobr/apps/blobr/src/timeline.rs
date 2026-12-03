//! Keyframe animation in the app: the timeline panel's state, playing, and auto-keying (an
//! edit to a property that has keys changes its key at the playhead instead of the property).
//! The document format is `jd_vector::anim`.

use std::time::Instant;

use iced::Task;
use jd_vector::anim::{self, AnimProp, Ease};
use jd_vector::{NodeId, Op, Patch, Ref};

use crate::app::{Blobr, Message};

/// The timeline panel's height.
pub const HEIGHT: f32 = 262.0;
/// The property names' column, left of the lanes.
pub const LABEL_WIDTH: f32 = 168.0;
/// Room at each end of the lanes, so keys at the start and end are easy to grab.
pub const LANE_PAD: f32 = 14.0;
/// Snapping for keys and the playhead: one frame of a 25 fps GIF.
const STEP: f64 = 1.0 / jd_vector_render::GIF_FPS;

#[derive(Debug, Default)]
pub struct Timeline {
    pub open: bool,
    /// Seconds.
    pub playhead: f64,
    /// Playing since then, from that playhead.
    pub playing: Option<(Instant, f64)>,
    /// The key picked (layer, property, time): its easing shows below the lanes.
    pub picked: Option<(NodeId, AnimProp, f64)>,
    /// A key being dragged along its lane, and where the press was (a click alone doesn't
    /// move it).
    pub drag: Option<(NodeId, AnimProp, f64)>,
    pub press_x: f32,
    /// The pointer's x in the lanes, and whether the playhead follows it.
    pub lane_x: f32,
    pub scrubbing: bool,
}

impl Timeline {
    pub fn stop(&mut self) {
        self.playing = None;
        self.drag = None;
        self.scrubbing = false;
        self.picked = None;
    }
}

#[derive(Debug, Clone)]
pub enum Anim {
    Toggle,
    Play,
    Tick,
    /// The pointer moved in the lanes (x from their left edge).
    LaneMove(f32),
    /// Pressed on the lanes: the playhead goes there and follows the pointer.
    Scrub,
    /// Add a key at the playhead for the selected layer, or remove the one there.
    ToggleKey(AnimProp),
    /// Pressed on a key: pick it and start dragging it.
    PickKey(NodeId, AnimProp, f64),
    Release,
    SetEase(Ease),
    DeleteKey,
    ExportGif,
}

impl Blobr {
    /// The time the canvas shows: the playhead while the timeline is open, otherwise the
    /// first frame.
    pub fn anim_time(&self) -> f64 {
        if self.anim.open { self.anim.playhead } else { 0.0 }
    }

    /// Poses the document at the playhead for `doc()`, or forgets the pose.
    pub(crate) fn repose(&mut self) {
        let t = self.anim_time();
        self.posed = (t > 0.0 && anim::any(&self.ed.doc)).then(|| (self.version, t, anim::sample(&self.ed.doc, t)));
    }

    /// How long the page's animation runs.
    pub fn anim_length(&self) -> f64 {
        anim::length(&self.ed.doc, self.page)
    }

    /// The seconds the lanes show.
    pub fn lane_span(&self) -> f64 {
        (self.anim_length() + 1.0).max(3.0).ceil()
    }

    pub fn lane_width(&self) -> f32 {
        (self.viewport.width - LABEL_WIDTH - 2.0 * LANE_PAD - 12.0).max(40.0)
    }

    /// The time at x in the lanes, snapped to a frame.
    pub fn time_at(&self, x: f32) -> f64 {
        let t = ((x - LANE_PAD) / self.lane_width()) as f64 * self.lane_span();
        ((t / STEP).round() * STEP).clamp(0.0, self.lane_span())
    }

    fn set_playhead(&mut self, t: f64) {
        self.anim.playhead = t.max(0.0);
        self.repose();
    }

    /// Edits to properties that have keys go to their key at the playhead (made if there
    /// isn't one) instead: the stored value is always the first key's.
    ///
    /// shortcut: a resize of a node with size keys changes the keys but its children don't
    /// follow their constraints; fine until someone animates frames with pinned children.
    pub(crate) fn autokey(&self, ops: &[Op]) -> Vec<Op> {
        let t = self.anim_time();
        ops.iter()
            .map(|op| {
                let (id, patch) = match op {
                    Op::Set { id: Ref::Id(id), patch } => (*id, patch.clone()),
                    // Only a size with keys becomes keys; otherwise children should still follow.
                    Op::Resize { id: Ref::Id(id), width, height }
                        if self.ed.doc.node(*id).is_some_and(|n| n.props.keys.contains_key(&AnimProp::Width) || n.props.keys.contains_key(&AnimProp::Height)) =>
                    {
                        (*id, Patch { width: Some(*width), height: Some(*height), ..Patch::default() })
                    }
                    _ => return op.clone(),
                };
                let (Some(base), Some(shown)) = (self.ed.doc.node(id), self.doc().node(id)) else { return op.clone() };
                if base.props.keys.is_empty() || patch.keys.is_some() {
                    return op.clone();
                }
                // What the edit asks for, on top of what's shown.
                let mut want = shown.props.clone();
                macro_rules! take {
                    ($($f:ident),*) => { $( if let Some(v) = &patch.$f { want.$f = v.clone(); } )* };
                }
                take!(x, y, width, height, rotation, opacity, corner, fills);
                let mut keys = base.props.keys.clone();
                let (sx, sy) = anim::unturn_corner(&base.props, &want);
                for &prop in base.props.keys.keys() {
                    let v = prop.get(&want);
                    if v != prop.get(&shown.props) {
                        let v = match prop {
                            AnimProp::X => anim::KeyValue::Number(sx),
                            AnimProp::Y => anim::KeyValue::Number(sy),
                            _ => v,
                        };
                        anim::set_key(&mut keys, prop, t, v);
                    }
                }
                let mut patch = patch;
                // A corner set while turned is stored as if unturned (see `anim::pose`).
                if patch.x.is_some() || patch.y.is_some() {
                    (patch.x, patch.y) = (Some(sx), Some(sy));
                }
                if keys != base.props.keys {
                    patch.keys = Some(keys);
                }
                Op::set(id, patch)
            })
            .collect()
    }

    fn set_keys(&mut self, label: &str, id: NodeId, f: impl FnOnce(&mut anim::Keys)) {
        let Some(n) = self.ed.doc.node(id) else { return };
        let mut keys = n.props.keys.clone();
        f(&mut keys);
        self.run(label, &[Op::set(id, Patch { keys: Some(keys), ..Patch::default() })]);
    }

    fn picked_key(&self) -> Option<(NodeId, AnimProp, usize)> {
        let (id, prop, t) = self.anim.picked?;
        let i = self.ed.doc.node(id)?.props.keys.get(&prop)?.iter().position(|k| (k.t - t).abs() < 1e-6)?;
        Some((id, prop, i))
    }

    pub fn picked_ease(&self) -> Option<Ease> {
        let (id, prop, i) = self.picked_key()?;
        Some(self.ed.doc.node(id)?.props.keys[&prop][i].ease)
    }

    pub(crate) fn anim_update(&mut self, m: Anim) -> Task<Message> {
        match m {
            Anim::Toggle => {
                self.anim.open = !self.anim.open;
                self.anim.stop();
                self.repose();
            }
            Anim::Play => {
                if self.anim.playing.take().is_none() {
                    if self.anim_length() <= 0.0 {
                        self.info("Nothing on this page is animated yet: add keys in the timeline".into());
                        return Task::none();
                    }
                    let from = if self.anim.playhead >= self.anim_length() { 0.0 } else { self.anim.playhead };
                    self.anim.playing = Some((Instant::now(), from));
                }
            }
            Anim::Tick => {
                let Some((start, from)) = self.anim.playing else { return Task::none() };
                let length = self.anim_length();
                if length <= 0.0 {
                    self.anim.playing = None;
                    return Task::none();
                }
                self.set_playhead((from + start.elapsed().as_secs_f64()) % length);
            }
            Anim::LaneMove(x) => {
                self.anim.lane_x = x;
                if self.anim.scrubbing {
                    self.anim.playing = None;
                    self.set_playhead(self.time_at(x));
                }
            }
            Anim::Scrub => {
                self.anim.scrubbing = true;
                self.anim.playing = None;
                self.set_playhead(self.time_at(self.anim.lane_x));
            }
            Anim::ToggleKey(prop) => {
                let Some(&id) = self.selection.first() else { return Task::none() };
                let t = self.anim.playhead;
                let Some(shown) = self.doc().node(id).map(|n| n.props.clone()) else { return Task::none() };
                let Some(base) = self.ed.doc.node(id).map(|n| n.props.clone()) else { return Task::none() };
                let has = base.keys.get(&prop).is_some_and(|l| l.iter().any(|k| (k.t - t).abs() < 1e-6));
                if has {
                    self.set_keys("Delete Key", id, |keys| {
                        if let Some(l) = keys.get_mut(&prop) {
                            l.retain(|k| (k.t - t).abs() >= 1e-6);
                        }
                        anim::tidy(keys);
                    });
                } else {
                    let (sx, sy) = anim::unturn_corner(&base, &shown);
                    let v = match prop {
                        AnimProp::X => anim::KeyValue::Number(sx),
                        AnimProp::Y => anim::KeyValue::Number(sy),
                        _ => prop.get(&shown),
                    };
                    self.set_keys("Add Key", id, |keys| anim::set_key(keys, prop, t, v));
                    self.anim.picked = Some((id, prop, t));
                }
            }
            Anim::PickKey(id, prop, t) => {
                self.anim.picked = Some((id, prop, t));
                self.anim.drag = Some((id, prop, t));
                self.anim.press_x = self.anim.lane_x;
                self.anim.playing = None;
                self.set_playhead(t);
            }
            Anim::Release => {
                self.anim.scrubbing = false;
                if let Some((id, prop, from)) = self.anim.drag.take()
                    && (self.anim.lane_x - self.anim.press_x).abs() > 3.0
                {
                    let to = self.time_at(self.anim.lane_x);
                    if (to - from).abs() > 1e-6 {
                        self.set_keys("Move Key", id, |keys| {
                            let Some(l) = keys.get_mut(&prop) else { return };
                            // Dropped on another key: this one replaces it.
                            l.retain(|k| (k.t - to).abs() >= 1e-6 || (k.t - from).abs() < 1e-6);
                            if let Some(k) = l.iter_mut().find(|k| (k.t - from).abs() < 1e-6) {
                                k.t = to;
                            }
                            anim::tidy(keys);
                        });
                        self.anim.picked = Some((id, prop, to));
                        self.set_playhead(to);
                    }
                }
            }
            Anim::SetEase(ease) => {
                if let Some((id, prop, i)) = self.picked_key() {
                    self.set_keys("Easing", id, |keys| {
                        if let Some(k) = keys.get_mut(&prop).and_then(|l| l.get_mut(i)) {
                            k.ease = ease;
                        }
                    });
                }
            }
            Anim::DeleteKey => {
                if let Some((id, prop, i)) = self.picked_key() {
                    self.set_keys("Delete Key", id, |keys| {
                        if let Some(l) = keys.get_mut(&prop) {
                            l.remove(i);
                        }
                        anim::tidy(keys);
                    });
                    self.anim.picked = None;
                }
            }
            Anim::ExportGif => {
                let Some(target) = self.selection.first().copied().or_else(|| self.top_frames().into_iter().find(|&f| anim::length(&self.ed.doc, f) > 0.0)) else {
                    self.error("Nothing to export: select an animated frame".into());
                    return Task::none();
                };
                let bytes = match jd_vector_render::export_gif(&self.ed.doc, target, 1.0) {
                    Ok(b) => b,
                    Err(e) => {
                        self.error(e);
                        return Task::none();
                    }
                };
                let name = format!("{}.gif", self.ed.doc.node(target).map_or("Animation".into(), |n| n.name.clone()));
                return Task::perform(rfd::AsyncFileDialog::new().set_file_name(name).save_file(), move |f| Message::Exported(f.map(|f| f.path().to_path_buf()), bytes));
            }
        }
        Task::none()
    }
}
