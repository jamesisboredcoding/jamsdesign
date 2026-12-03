//! Animated GIF export of a node's keyframe animation (see `jd_vector::anim`).

use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, Frame, RgbaImage};
use jd_vector::{Document, NodeId, NodeKind, anim};

use crate::raster::{RenderOptions, render_region};

/// Frames per second. GIF delays are whole hundredths of a second, so 25 (4 each) is exact.
pub const FPS: f64 = 25.0;
/// Longest animation exported, in seconds.
const MAX_SECONDS: f64 = 30.0;
/// Longest side, in pixels (quantising every frame is slow).
const MAX_SIDE: f64 = 1200.0;

/// One loop of `id`'s animation (and its children's) as a looping GIF at `scale`, on its
/// page's background (GIF has no partial transparency).
pub fn export_gif(doc: &Document, id: NodeId, scale: f64) -> Result<Vec<u8>, String> {
    let length = anim::length(doc, id).min(MAX_SECONDS);
    if length <= 0.0 {
        return Err("nothing in it is animated (give it or its layers keys)".into());
    }
    let page = doc.page_of(id).ok_or_else(|| format!("node {id} doesn't exist"))?;
    let background = match doc.node(page).map(|n| &n.kind) {
        Some(NodeKind::Page { background }) => *background,
        _ => jd_vector::Rgba::new(1.0, 1.0, 1.0, 1.0),
    };
    let count = (length * FPS).round() as usize + 1;
    let docs: Vec<Document> = (0..count).map(|i| anim::sample(doc, i as f64 / FPS)).collect();
    // The area everything covers over the whole animation, so moving layers stay in view.
    let area = docs.iter().filter_map(|d| d.world_bounds(id)).reduce(|a, b| a.union(b)).ok_or("nothing to render")?;
    let scale = scale.min(MAX_SIDE / area.width().max(area.height()).max(1.0));
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new_with_speed(&mut out, 10);
        enc.set_repeat(Repeat::Infinite).map_err(|e| e.to_string())?;
        for d in &docs {
            let pm = render_region(d, page, area, RenderOptions { scale, background: Some(background) }).ok_or("nothing to render")?;
            let img = RgbaImage::from_raw(pm.width(), pm.height(), pm.take()).ok_or("bad frame")?;
            enc.encode_frame(Frame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(1000, FPS as u32))).map_err(|e| e.to_string())?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use jd_vector::anim::{AnimProp, Ease, Key, KeyValue};
    use jd_vector::*;

    #[test]
    fn exports_one_loop_as_a_gif() {
        let mut doc = Document::new();
        let p = doc.pages()[0];
        let done = doc.apply(&[Op::create(p, NodeSpec::rect("Dot", 20.0, 20.0))], &ApproxMeasure).unwrap();
        let id = done.created[0];
        assert!(super::export_gif(&doc, id, 1.0).is_err(), "nothing animated");
        let mut keys = anim::Keys::new();
        let n = |t, v| Key { t, v: KeyValue::Number(v), ease: Ease::Linear };
        keys.insert(AnimProp::X, vec![n(0.0, 0.0), n(1.0, 80.0)]);
        doc.apply(&[Op::Set { id: id.into(), patch: Patch { keys: Some(keys), ..Patch::default() } }], &ApproxMeasure).unwrap();
        let gif = super::export_gif(&doc, id, 1.0).unwrap();
        assert_eq!(&gif[..6], b"GIF89a");
        let frames = image::AnimationDecoder::into_frames(image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&gif)).unwrap()).collect_frames().unwrap();
        assert_eq!(frames.len(), 26);
        // The frame covers the whole path: 20 wide at the start plus 80 travelled.
        assert_eq!(frames[0].buffer().width(), 100);
    }
}
