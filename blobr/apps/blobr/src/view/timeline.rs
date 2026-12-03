//! The timeline panel under the canvas: play, scrub, and the selected layer's keys, one lane
//! per property.

use iced::alignment::Vertical;
use iced::widget::{button, column, container, mouse_area, pin, row, scrollable, space, stack, text};
use iced::{Border, Color, Element, Fill, Padding};
use jd_ui::widget::hline;
use jd_ui::{Icon, icon, style, tokens::*};
use jd_vector::anim::{AnimProp, Ease};

use crate::app::{Blobr, Message};
use crate::timeline::{Anim, HEIGHT, LABEL_WIDTH, LANE_PAD};

const ROW: f32 = 22.0;
const RULER: f32 = 18.0;

fn msg(m: Anim) -> Message {
    Message::Anim(m)
}

/// A key's mark: a small square, filled when picked.
fn mark<'a>(picked: bool, color: Color) -> Element<'a, Message> {
    container(space()).width(9).height(9).style(move |_| container::Style {
        background: Some(if picked { color } else { BG_PANEL }.into()),
        border: Border { radius: 2.0.into(), width: 1.5, color },
        ..Default::default()
    })
    .into()
}

/// A lane: the pointer and presses report where they are.
fn lane<'a>(content: Element<'a, Message>, height: f32) -> Element<'a, Message> {
    mouse_area(container(content).width(Fill).height(height))
        .on_move(|p| msg(Anim::LaneMove(p.x)))
        .on_press(msg(Anim::Scrub))
        .into()
}

pub fn view(app: &Blobr) -> Element<'_, Message> {
    let a = &app.anim;
    let (span, width) = (app.lane_span(), app.lane_width());
    let x_of = |t: f64| LANE_PAD + (t / span) as f32 * width;

    let playing = a.playing.is_some();
    let header = row![
        button(icon(if playing { Icon::Pause } else { Icon::Play }, 12.0, TEXT_PRIMARY)).padding(4).style(style::ghost(playing)).on_press(msg(Anim::Play)),
        text(format!("{:.2} s", a.playhead)).size(TEXT_SIZE_SMALL).color(TEXT_PRIMARY).width(64),
        text(format!("Loops every {:.2} s", app.anim_length())).size(TEXT_SIZE_SMALL).color(TEXT_MUTED),
        space::horizontal(),
        button(text("Export GIF...").size(TEXT_SIZE_SMALL)).padding(Padding::from([3, 8])).style(style::ghost(false)).on_press(msg(Anim::ExportGif)),
        button(icon(Icon::Close, 10.0, ICON)).padding(4).style(style::ghost(false)).on_press(msg(Anim::Toggle)),
    ]
    .spacing(8)
    .align_y(Vertical::Center)
    .padding(Padding::from([4, 8]));

    // Seconds along the top; pressing it moves the playhead.
    let mut ticks = stack![space().width(Fill).height(RULER)];
    let mut s = 0.0;
    while s <= span + 1e-9 {
        let whole = (s - s.round()).abs() < 1e-9;
        let tick: Element<'_, Message> = if whole {
            text(format!("{s:.0}s")).size(10.0).color(TEXT_MUTED).into()
        } else {
            container(space()).width(1).height(5).style(style::fill(BORDER_SUBTLE)).into()
        };
        ticks = ticks.push(pin(tick).x(x_of(s) + if whole { 2.0 } else { 0.0 }).y(if whole { 2.0 } else { RULER - 5.0 }));
        s += 0.5;
    }
    let ruler = row![space().width(LABEL_WIDTH), lane(ticks.into(), RULER)];

    let base = app.ed.doc.node(app.selection.first().copied().unwrap_or(app.page));
    let rows: Element<'_, Message> = match (app.selection.as_slice(), base) {
        ([id], Some(node)) => {
            let id = *id;
            let mut list = column![].spacing(0);
            for prop in AnimProp::ALL {
                let keys = node.props.keys.get(&prop).map_or(&[][..], |l| l.as_slice());
                let here = keys.iter().any(|k| (k.t - a.playhead).abs() < 1e-6);
                let color = if keys.is_empty() { TEXT_MUTED } else { ACCENT_PRIMARY };
                let toggle = button(mark(here, color)).padding(Padding::from([5, 4])).style(style::ghost(false)).on_press(msg(Anim::ToggleKey(prop)));
                let mut marks = stack![space().width(Fill).height(ROW)];
                for k in keys {
                    let dragging = a.drag.is_some_and(|(d, p, t)| d == id && p == prop && (t - k.t).abs() < 1e-6);
                    let picked = a.picked.is_some_and(|(d, p, t)| d == id && p == prop && (t - k.t).abs() < 1e-6);
                    let moved = (a.lane_x - a.press_x).abs() > 3.0;
                    let x = if dragging && moved { x_of(app.time_at(a.lane_x)) } else { x_of(k.t) };
                    let m = mouse_area(mark(picked, ACCENT_PRIMARY)).on_press(msg(Anim::PickKey(id, prop, k.t))).interaction(iced::mouse::Interaction::Grab);
                    marks = marks.push(pin(m).x(x - 4.5).y((ROW - 9.0) / 2.0));
                }
                let label = row![text(prop.label()).size(TEXT_SIZE_SMALL).color(if keys.is_empty() { TEXT_SECONDARY } else { TEXT_PRIMARY }).width(Fill), toggle]
                    .align_y(Vertical::Center)
                    .padding(Padding::ZERO.left(8).right(6))
                    .width(LABEL_WIDTH);
                list = list.push(row![label, lane(marks.into(), ROW)].align_y(Vertical::Center));
            }
            scrollable(list).height(Fill).into()
        }
        ([], _) | (_, None) => hint("Select a layer to animate it. Press a square to add a key at the playhead, then move the playhead and change the layer."),
        _ => hint("Select one layer to see its keys."),
    };

    // The picked key's easing.
    let footer: Element<'_, Message> = match app.picked_ease() {
        Some(current) => {
            let mut r = row![text("Easing to the next key").size(TEXT_SIZE_SMALL).color(TEXT_SECONDARY)].spacing(4).align_y(Vertical::Center);
            for e in Ease::ALL {
                r = r.push(button(text(e.label()).size(TEXT_SIZE_SMALL)).padding(Padding::from([2, 8])).style(style::tab(e == current)).on_press(msg(Anim::SetEase(e))));
            }
            r.push(space::horizontal())
                .push(button(text("Delete Key").size(TEXT_SIZE_SMALL)).padding(Padding::from([2, 8])).style(style::ghost(false)).on_press(msg(Anim::DeleteKey)))
                .padding(Padding::from([4, 8]))
                .into()
        }
        None => space().height(0).into(),
    };

    // The playhead, over the ruler and the lanes.
    let line = container(space()).width(1).height(Fill).style(style::fill(ACCENT_PRIMARY));
    let body = stack![column![ruler, rows], pin(line).x((LABEL_WIDTH + x_of(a.playhead)).round())];
    let panel = column![hline(BORDER_SUBTLE), header, hline(BORDER_SUBTLE), body.height(Fill), footer];
    mouse_area(container(panel).width(Fill).height(HEIGHT).style(style::fill(BG_PANEL)))
        .on_release(msg(Anim::Release))
        .into()
}

fn hint(s: &str) -> Element<'_, Message> {
    container(text(s).size(TEXT_SIZE_SMALL).color(TEXT_MUTED)).padding(12).height(Fill).into()
}
