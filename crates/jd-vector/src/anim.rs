//! Keyframe animation. A node's `keys` give some of its properties values at times (seconds);
//! between two keys the value moves with the first key's easing, and before the first or
//! after the last it holds. Animations loop over [`length`].
//!
//! A property with keys takes its value from them: after every batch the stored property is
//! the value at time 0 (see [`sync`]), so exports and everything else that doesn't play
//! animations show the first frame. [`sample`] gives the document at any other time.

use std::collections::BTreeMap;

use jd_core::Rgba;
use kurbo::{Affine, Vec2};
use serde::{Deserialize, Serialize};

use crate::Document;
use crate::color;
use crate::node::{NodeId, Paint, PaintKind, Props};

/// The properties that can be animated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimProp {
    X,
    Y,
    Width,
    Height,
    /// Turns about the centre, so a spin stays in place.
    Rotation,
    Opacity,
    /// All four corner radii.
    Corner,
    /// The colour of the first solid fill (one is added if there's none).
    Fill,
}

impl AnimProp {
    pub const ALL: [AnimProp; 8] = [Self::X, Self::Y, Self::Width, Self::Height, Self::Rotation, Self::Opacity, Self::Corner, Self::Fill];

    pub fn label(self) -> &'static str {
        match self {
            Self::X => "X",
            Self::Y => "Y",
            Self::Width => "Width",
            Self::Height => "Height",
            Self::Rotation => "Rotation",
            Self::Opacity => "Opacity",
            Self::Corner => "Corner radius",
            Self::Fill => "Fill",
        }
    }

    /// The property's value in `p`.
    pub fn get(self, p: &Props) -> KeyValue {
        let n = KeyValue::Number;
        match self {
            Self::X => n(p.x),
            Self::Y => n(p.y),
            Self::Width => n(p.width),
            Self::Height => n(p.height),
            Self::Rotation => n(p.rotation),
            Self::Opacity => n(p.opacity as f64),
            Self::Corner => n(p.corner.top_left),
            Self::Fill => KeyValue::Color(
                p.fills.iter().find_map(|f| if let PaintKind::Solid { color } = f.kind { Some(color) } else { None }).unwrap_or(Rgba::new(0.0, 0.0, 0.0, 0.0)),
            ),
        }
    }

    fn set(self, p: &mut Props, v: KeyValue) {
        match (self, v) {
            (Self::X, KeyValue::Number(v)) => p.x = v,
            (Self::Y, KeyValue::Number(v)) => p.y = v,
            (Self::Width, KeyValue::Number(v)) => p.width = v.max(0.0),
            (Self::Height, KeyValue::Number(v)) => p.height = v.max(0.0),
            (Self::Rotation, KeyValue::Number(v)) => p.rotation = v,
            (Self::Opacity, KeyValue::Number(v)) => p.opacity = v.clamp(0.0, 1.0) as f32,
            (Self::Corner, KeyValue::Number(v)) => p.corner = crate::node::CornerRadii::all(v.max(0.0)),
            (Self::Fill, KeyValue::Color(c)) => match p.fills.iter_mut().find(|f| matches!(f.kind, PaintKind::Solid { .. })) {
                Some(f) => f.kind = PaintKind::Solid { color: c },
                None => p.fills.push(Paint::solid(c)),
            },
            _ => {}
        }
    }
}

/// How a value moves from one key to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ease {
    Linear,
    EaseIn,
    EaseOut,
    #[default]
    EaseInOut,
    /// Stays at this key's value until the next key, then jumps.
    Hold,
}

impl Ease {
    pub const ALL: [Ease; 5] = [Self::Linear, Self::EaseIn, Self::EaseOut, Self::EaseInOut, Self::Hold];

    pub fn label(self) -> &'static str {
        match self {
            Self::Linear => "Linear",
            Self::EaseIn => "Ease in",
            Self::EaseOut => "Ease out",
            Self::EaseInOut => "Ease in and out",
            Self::Hold => "Hold",
        }
    }

    /// Progress 0..1 through a segment, eased.
    pub fn apply(self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseIn => t * t * t,
            Self::EaseOut => 1.0 - (1.0 - t).powi(3),
            Self::EaseInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
            Self::Hold => 0.0,
        }
    }
}

/// A number, or a `#RRGGBB(AA)` colour for `fill`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyValue {
    Number(f64),
    Color(#[serde(with = "color::hex")] Rgba),
}

impl KeyValue {
    fn lerp(self, to: KeyValue, t: f64) -> KeyValue {
        let l = |a: f64, b: f64| a + (b - a) * t;
        match (self, to) {
            (KeyValue::Number(a), KeyValue::Number(b)) => KeyValue::Number(l(a, b)),
            (KeyValue::Color(a), KeyValue::Color(b)) => {
                let c = |a: f32, b: f32| l(a as f64, b as f64) as f32;
                KeyValue::Color(Rgba::new(c(a.r, b.r), c(a.g, b.g), c(a.b, b.b), c(a.a, b.a)))
            }
            _ => self,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Key {
    /// Seconds from the start.
    pub t: f64,
    pub v: KeyValue,
    /// How it moves from this key to the next.
    #[serde(default, skip_serializing_if = "crate::node::is_default")]
    pub ease: Ease,
}

/// A node's keys, by property. Each list is kept sorted by time.
pub type Keys = BTreeMap<AnimProp, Vec<Key>>;

/// The value of a sorted key list at `t`.
pub fn value_at(keys: &[Key], t: f64) -> Option<KeyValue> {
    let first = keys.first()?;
    if t <= first.t {
        return Some(first.v);
    }
    for w in keys.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        if t < b.t {
            let span = (b.t - a.t).max(1e-9);
            return Some(a.v.lerp(b.v, a.ease.apply((t - a.t) / span)));
        }
    }
    keys.last().map(|k| k.v)
}

/// Sorts each list by time, drops empty lists and keys that don't fit their property.
pub fn tidy(keys: &mut Keys) {
    keys.retain(|prop, list| {
        list.retain(|k| k.t.is_finite() && matches!(k.v, KeyValue::Color(_)) == (*prop == AnimProp::Fill));
        list.sort_by(|a, b| a.t.total_cmp(&b.t));
        list.dedup_by(|b, a| (a.t - b.t).abs() < 1e-6);
        !list.is_empty()
    });
}

/// Sets or replaces the key at `t`.
pub fn set_key(keys: &mut Keys, prop: AnimProp, t: f64, v: KeyValue) {
    let list = keys.entry(prop).or_default();
    match list.iter_mut().find(|k| (k.t - t).abs() < 1e-6) {
        Some(k) => k.v = v,
        None => {
            let ease = list.iter().rev().find(|k| k.t < t).map_or_else(Ease::default, |k| k.ease);
            list.push(Key { t, v, ease });
            list.sort_by(|a, b| a.t.total_cmp(&b.t));
        }
    }
}

/// `p` posed at `t`. `p` must be the stored properties (posed at time 0).
pub fn pose(p: &Props, t: f64) -> Props {
    let mut out = p.clone();
    for (&prop, keys) in &p.keys {
        if let Some(v) = value_at(keys, t) {
            prop.set(&mut out, v);
        }
    }
    // x/y place the corner as if unturned from the time-0 rotation, so turning spins about
    // the centre instead of swinging around the corner.
    if out.rotation != p.rotation {
        let half = Vec2::new(out.width / 2.0, out.height / 2.0);
        let turn = |r: f64| Affine::rotate(-r.to_radians()) * half.to_point();
        let centre = kurbo::Point::new(out.x, out.y) + turn(p.rotation).to_vec2();
        let corner = centre - turn(out.rotation).to_vec2();
        (out.x, out.y) = (corner.x, corner.y);
    }
    out
}

/// Where to store the corner `at` (x, y) set while the node is turned to `rotation`, so it
/// poses there: the inverse of the centre correction in [`pose`].
pub fn unturn_corner(p: &Props, posed: &Props) -> (f64, f64) {
    if posed.rotation == p.rotation {
        return (posed.x, posed.y);
    }
    let half = Vec2::new(posed.width / 2.0, posed.height / 2.0);
    let turn = |r: f64| Affine::rotate(-r.to_radians()) * half.to_point();
    let centre = kurbo::Point::new(posed.x, posed.y) + turn(posed.rotation).to_vec2();
    let corner = centre - turn(p.rotation).to_vec2();
    (corner.x, corner.y)
}

/// Makes the stored properties the values at time 0. Runs after every patch.
pub fn sync(p: &mut Props) {
    tidy(&mut p.keys);
    let firsts: Vec<(AnimProp, KeyValue)> = p.keys.iter().filter_map(|(&prop, l)| Some((prop, l.first()?.v))).collect();
    for (prop, v) in firsts {
        prop.set(p, v);
    }
}

/// [`sync`] on every animated node; runs after every batch.
pub(crate) fn sync_all(doc: &mut Document) {
    let animated: Vec<NodeId> = doc.nodes.iter().filter(|(_, n)| !n.props.keys.is_empty()).map(|(&id, _)| id).collect();
    for id in animated {
        let Some(old) = doc.node(id).map(|n| n.props.clone()) else { continue };
        let mut p = old.clone();
        sync(&mut p);
        if p != old {
            doc.preview_props(id, |q| *q = p);
        }
    }
}

/// How long the animations under `root` (and on it) run: the last key's time.
pub fn length(doc: &Document, root: NodeId) -> f64 {
    std::iter::once(root)
        .chain(doc.descendants(root))
        .filter_map(|id| doc.node(id))
        .flat_map(|n| n.props.keys.values().filter_map(|l| l.last().map(|k| k.t)))
        .fold(0.0, f64::max)
}

/// The document at `t` seconds: every animated node posed. Only for showing (a throwaway
/// copy, like smart animate's frames).
///
/// shortcut: posing doesn't rerun auto layout, group fitting or boolean paths, so animating
/// a hug frame's child or a boolean's operand shows the parent unchanged; run layout on the
/// copy if that's needed.
pub fn sample(doc: &Document, t: f64) -> Document {
    let mut out = doc.clone();
    let animated: Vec<NodeId> = doc.nodes.iter().filter(|(_, n)| !n.props.keys.is_empty()).map(|(&id, _)| id).collect();
    for id in animated {
        out.preview_props(id, |p| *p = pose(p, t));
    }
    out
}

/// Whether anything in the document is animated.
pub fn any(doc: &Document) -> bool {
    doc.nodes.values().any(|n| !n.props.keys.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(t: f64, v: f64, ease: Ease) -> Key {
        Key { t, v: KeyValue::Number(v), ease }
    }

    #[test]
    fn values_hold_ease_and_interpolate() {
        let keys = [k(0.0, 0.0, Ease::Linear), k(1.0, 100.0, Ease::Hold), k(2.0, 50.0, Ease::Linear)];
        assert_eq!(value_at(&keys, -1.0), Some(KeyValue::Number(0.0)));
        assert_eq!(value_at(&keys, 0.25), Some(KeyValue::Number(25.0)));
        assert_eq!(value_at(&keys, 1.5), Some(KeyValue::Number(100.0)), "hold");
        assert_eq!(value_at(&keys, 9.0), Some(KeyValue::Number(50.0)));
        assert!((Ease::EaseInOut.apply(0.5) - 0.5).abs() < 1e-9 && Ease::EaseIn.apply(0.5) < 0.5 && Ease::EaseOut.apply(0.5) > 0.5);
    }

    #[test]
    fn a_spin_keeps_its_centre() {
        let mut p = Props { x: 10.0, y: 20.0, width: 100.0, height: 100.0, ..Props::default() };
        p.keys.insert(AnimProp::Rotation, vec![k(0.0, 0.0, Ease::Linear), k(1.0, 360.0, Ease::Linear)]);
        sync(&mut p);
        for t in [0.25, 0.5, 0.75] {
            let q = pose(&p, t);
            let c = Document::local_transform(&crate::Node { id: NodeId(1), name: String::new(), parent: None, children: Vec::new(), kind: crate::NodeKind::Rectangle, props: q })
                * kurbo::Point::new(50.0, 50.0);
            assert!((c.x - 60.0).abs() < 1e-6 && (c.y - 70.0).abs() < 1e-6, "t={t}: {c:?}");
        }
        let posed = pose(&p, 0.25);
        assert_eq!(unturn_corner(&p, &posed), (10.0, 20.0));
    }

    #[test]
    fn colours_blend_and_sync_sets_time_zero() {
        let red = Rgba::from_hex("#FF0000").unwrap();
        let blue = Rgba::from_hex("#0000FF").unwrap();
        let mut p = Props { opacity: 0.3, ..Props::default() };
        p.keys.insert(AnimProp::Fill, vec![Key { t: 1.0, v: KeyValue::Color(blue), ease: Ease::Linear }, Key { t: 0.0, v: KeyValue::Color(red), ease: Ease::Linear }]);
        p.keys.insert(AnimProp::Opacity, vec![k(0.0, 1.0, Ease::Linear), Key { t: 1.0, v: KeyValue::Color(red), ease: Ease::Linear }]);
        sync(&mut p);
        assert_eq!(p.keys[&AnimProp::Fill][0].t, 0.0, "sorted");
        assert_eq!(p.keys[&AnimProp::Opacity].len(), 1, "a colour on opacity is dropped");
        assert_eq!(p.opacity, 1.0);
        assert_eq!(AnimProp::Fill.get(&p), KeyValue::Color(red));
        let KeyValue::Color(mid) = AnimProp::Fill.get(&pose(&p, 0.5)) else { panic!() };
        assert!((mid.r - 0.5 * red.r).abs() < 1e-6 && (mid.b - 0.5 * blue.b).abs() < 1e-6);
    }
}
