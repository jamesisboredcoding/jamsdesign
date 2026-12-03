//! Blobr's state and everything that changes it. Every document change goes through
//! `jd_vector` ops (`run` / `run_gesture`), so it's undoable and validated; the canvas is a
//! `jd-vector-render` image redrawn whenever the document, camera or window changes.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iced::keyboard::{self, Key, key::Named};
use iced::widget::{image, operation, text_editor};
use iced::{Point, Size, Subscription, Task, Vector, mouse, window};
use iced_runtime::image::Allocation;
use jd_core::Rgba;
use jd_ui::chrome::{self, WindowChrome};
use jd_vector::arrange::{self, Align, Order};
use jd_vector::boolean::{self, BoolOp};
use jd_vector::clip::Clip;
use jd_vector::snap::{self, Edges, Line};
use jd_vector::{
    AutoLayout, Direction, Document, Editor, ExportFormat, NodeId, NodeKind, NodeSpec, Op, Padding, Paint, PaintKind, Patch, PropDef,
    PropValue, Sizing, StyleKind, TextStyle, VarValue, file,
};
use jd_vector_render::{CosmicMeasure, RenderOptions, export_svg, render_png, render_region};
use kurbo::{Affine, Rect, Vec2};

use crate::agent::AgentEvent;
use crate::clipboard::{self, Pasted};
use crate::pen::{self, Part, PenPath, VectorEdit};
use crate::tool::Tool;
use crate::prefs::Prefs;
use crate::view::{self, MENU_COUNT};

/// The canvas camera: the page point at the canvas's top-left corner and the zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    pub origin: kurbo::Point,
    pub zoom: f64,
}

impl Camera {
    pub fn to_page(&self, p: Point) -> kurbo::Point {
        kurbo::Point::new(self.origin.x + p.x as f64 / self.zoom, self.origin.y + p.y as f64 / self.zoom)
    }

    pub fn to_screen(&self, p: kurbo::Point) -> Point {
        Point::new(((p.x - self.origin.x) * self.zoom) as f32, ((p.y - self.origin.y) * self.zoom) as f32)
    }
}

/// Which side or corner of the selection box a resize drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

impl Handle {
    pub const ALL: [Handle; 8] =
        [Handle::TopLeft, Handle::Top, Handle::TopRight, Handle::Right, Handle::BottomRight, Handle::Bottom, Handle::BottomLeft, Handle::Left];

    /// Where on a box (0..1 on each axis).
    pub fn anchor(self) -> (f64, f64) {
        match self {
            Handle::TopLeft => (0.0, 0.0),
            Handle::Top => (0.5, 0.0),
            Handle::TopRight => (1.0, 0.0),
            Handle::Right => (1.0, 0.5),
            Handle::BottomRight => (1.0, 1.0),
            Handle::Bottom => (0.5, 1.0),
            Handle::BottomLeft => (0.0, 1.0),
            Handle::Left => (0.0, 0.5),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Drag {
    Pan { start: Point, origin: kurbo::Point },
    /// Each node with its starting x/y and the map from page to its parent's space.
    /// `started` once the pointer has gone past the drag threshold (a click doesn't move).
    /// `bounds` is the selection's page box at the start, `targets` what it can snap to.
    Move { start: kurbo::Point, items: Vec<(NodeId, f64, f64, Affine)>, started: bool, bounds: Rect, targets: Vec<Rect> },
    Resize { id: NodeId, handle: Handle, start: kurbo::Point, rect: Rect, to_parent: Affine, started: bool, targets: Vec<Rect> },
    Marquee { start: kurbo::Point, now: kurbo::Point },
    /// Turning a layer about its centre: the centre on the page and in the parent, the
    /// pointer's starting angle, the starting rotation and half the layer's size.
    Rotate { id: NodeId, center_page: kurbo::Point, center_parent: kurbo::Point, a0: f64, rot0: f64, half: Vec2 },
    /// A vector point or handle (subpath, anchor, which part).
    Anchor { id: NodeId, sub: usize, idx: usize, part: Part },
    Create { tool: Tool, start: kurbo::Point, now: kurbo::Point },
    /// Resizing a rotated layer along its own axes: page to its own space, its own space to
    /// its parent's, and its size at the start.
    ResizeRotated { id: NodeId, handle: Handle, start: kurbo::Point, to_local: Affine, place: Affine, size: (f64, f64), started: bool },
}

/// Device sizes the Frame tool offers, as in Figma's right panel.
pub const FRAME_PRESETS: &[(&str, f64, f64)] = &[
    ("iPhone 16", 393.0, 852.0),
    ("iPhone 16 Pro Max", 440.0, 956.0),
    ("Android Compact", 412.0, 917.0),
    ("iPad Pro 11\"", 834.0, 1194.0),
    ("Desktop", 1440.0, 1024.0),
    ("MacBook Air", 1280.0, 832.0),
    ("Apple Watch", 198.0, 242.0),
    ("Instagram post", 1080.0, 1350.0),
    ("A4", 595.0, 842.0),
    ("Slide 16:9", 1920.0, 1080.0),
];

/// What a press-and-drag in the Layers panel will do on release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drop {
    Above,
    Below,
    Inside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerDrag {
    pub id: NodeId,
    pub target: Option<(NodeId, Drop)>,
}

/// Another .jdb file whose components can be placed here.
pub struct Library {
    pub path: PathBuf,
    pub name: String,
    pub doc: Document,
    pub thumbnails: HashMap<NodeId, image::Handle>,
    /// The file's modification time when read, to notice when it changes.
    pub modified: Option<std::time::SystemTime>,
}

/// A document to auto-save: its file, a snapshot, and its history version then.
type SaveJob = (PathBuf, Document, u64);
/// An auto-save written to a temporary file (or why not), waiting to be put in place.
pub type Written = (PathBuf, u64, Result<PathBuf, String>);

/// Writes each job to a temporary file next to its target (slow: run it off the UI thread).
fn write_temps(jobs: Vec<SaveJob>) -> Vec<Written> {
    jobs.into_iter()
        .map(|(path, doc, version)| {
            let tmp = jd_core::fs::write_temp(&path, |w| file::write(&doc, w)).map_err(|e| e.to_string());
            (path, version, tmp)
        })
        .collect()
}

/// Writes an exported file without ever leaving a half-written one in its place.
fn write_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    jd_core::fs::write_atomic(path, |mut w| std::io::Write::write_all(&mut w, bytes).map(|()| w))
}

fn modified(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// A frame rendered for presenting: picture, scale it was drawn at, size on the page.
#[derive(Debug, Clone)]
pub struct Shot {
    pub image: image::Handle,
    pub fit: f64,
    pub size: kurbo::Size,
}

/// The prototype being presented.
#[derive(Debug, Clone)]
pub struct Presentation {
    pub frame: NodeId,
    pub shot: Option<Shot>,
    pub overlay: Option<(NodeId, Shot)>,
    /// The frame we came from, sliding or fading out.
    pub leaving: Option<(Shot, jd_vector::Transition, Instant, f32)>,
    pub history: Vec<NodeId>,
    pub entered: Instant,
    pub delay_done: bool,
    pub cursor: Point,
    pub hovered: Option<NodeId>,
    /// How far each scrolling frame has been scrolled (page pixels).
    pub scroll: HashMap<NodeId, Vec2>,
    /// Smart animate in progress: in-between pictures, when it started, how long it takes.
    pub smart: Option<(Vec<Shot>, Instant, f32)>,
    /// The frame's keyframe animation: pictures drawn so far (one per GIF frame, drawn as
    /// they're first needed) and which one is shown.
    pub anim_shots: Vec<Option<Shot>>,
    pub anim_index: Option<usize>,
}

/// A tick every two seconds (from a plain thread), to notice library files changing.
fn library_ticks() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(1, async |mut out: iced::futures::channel::mpsc::Sender<Message>| {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                match out.try_send(Message::CheckLibraries) {
                    Err(e) if e.is_disconnected() => return,
                    _ => {}
                }
            }
        });
        std::future::pending::<()>().await;
    })
}

/// A tick every `secs` seconds (from a plain thread), for auto-save.
fn autosave_ticks(secs: &u32) -> impl iced::futures::Stream<Item = Message> + use<> {
    let secs = *secs;
    iced::stream::channel(1, async move |mut out: iced::futures::channel::mpsc::Sender<Message>| {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(secs.into()));
                match out.try_send(Message::Autosave) {
                    Err(e) if e.is_disconnected() => return,
                    _ => {}
                }
            }
        });
        std::future::pending::<()>().await;
    })
}

fn is_italic(style: &str) -> bool {
    let s = style.to_ascii_lowercase();
    s.contains("italic") || s.contains("oblique")
}

/// A face name with its weight and/or slant changed: ("Semi Bold", bold off) -> "Regular",
/// ("Bold", italic on) -> "Bold Italic", ("Italic", italic off) -> "Regular".
fn restyle(style: &str, bold: Option<bool>, italic: Option<bool>) -> String {
    let italic = italic.unwrap_or_else(|| is_italic(style));
    let base: Vec<&str> = style.split_whitespace().filter(|w| !matches!(w.to_ascii_lowercase().as_str(), "italic" | "oblique")).collect();
    let base = match bold {
        Some(true) => "Bold".to_owned(),
        Some(false) => "Regular".to_owned(),
        None => base.join(" "),
    };
    match (base.is_empty() || base.eq_ignore_ascii_case("regular"), italic) {
        (true, true) => "Italic".into(),
        (true, false) => "Regular".into(),
        (false, true) => format!("{base} Italic"),
        (false, false) => base,
    }
}

/// A typed zoom level: "150", "150%" or "1.5x" (as a factor, 1.0 = 100%).
fn parse_zoom(s: &str) -> Option<f64> {
    let s = s.trim();
    let z = if let Some(x) = s.strip_suffix(['x', 'X']) {
        x.trim().parse::<f64>().ok()?
    } else {
        s.trim_end_matches('%').trim().parse::<f64>().ok()? / 100.0
    };
    (z.is_finite() && z > 0.0).then(|| z.clamp(MIN_ZOOM, MAX_ZOOM))
}

/// Ops that make the local copy `local` of a library component look like `src` in `lib`
/// again, keeping its id (and its variants' ids) so instances here follow. Variants are
/// matched by name; ones only in the library aren't added.
fn refresh_copy(doc: &Document, local: NodeId, lib: &Document, src: NodeId) -> Vec<Op> {
    let (Some(l), Some(s)) = (doc.node(local), lib.node(src)) else { return Vec::new() };
    if let (NodeKind::ComponentSet { .. }, NodeKind::ComponentSet { .. }) = (&l.kind, &s.kind) {
        return doc
            .children(local)
            .iter()
            .filter_map(|&v| {
                let name = &doc.node(v)?.name;
                let sv = lib.children(src).iter().copied().find(|&c| lib.node(c).is_some_and(|n| &n.name == name))?;
                Some(refresh_copy(doc, v, lib, sv))
            })
            .flatten()
            .collect();
    }
    let NodeKind::Component { properties, .. } = &s.kind else { return Vec::new() };
    let p = &s.props;
    let mut ops: Vec<Op> = doc.children(local).iter().map(|&c| Op::Delete { id: c.into() }).collect();
    if let Some(clip) = Clip::copy(lib, lib.children(src)) {
        ops.push(Op::Paste { parent: local.into(), clip, index: None, key: None, offset: [0.0, 0.0] });
    }
    ops.push(Op::set(
        local,
        Patch {
            width: Some(p.width),
            height: Some(p.height),
            fills: Some(p.fills.clone()),
            strokes: Some(p.strokes.clone()),
            stroke: Some(p.stroke.clone()),
            corner: Some(p.corner),
            effects: Some(p.effects.clone()),
            clip: Some(p.clip),
            layout: Some(p.layout.clone()),
            sizing_h: Some(p.sizing_h),
            sizing_v: Some(p.sizing_v),
            opacity: Some(p.opacity),
            properties: Some(properties.clone()),
            ..Patch::default()
        },
    ));
    ops
}

/// Name of the page that holds components copied in from libraries.
pub const LIBRARY_PAGE: &str = "Library components";

/// Placeable components of `doc`: plain components and component sets (not the variants
/// inside a set), with the page each is on.
pub fn placeable_components(doc: &Document) -> Vec<(NodeId, NodeId)> {
    let mut out = Vec::new();
    for &p in doc.pages() {
        for id in doc.descendants(p) {
            let Some(n) = doc.node(id) else { continue };
            let in_set = n.parent.and_then(|q| doc.node(q)).is_some_and(|q| matches!(q.kind, NodeKind::ComponentSet { .. }));
            let placeable = matches!(n.kind, NodeKind::ComponentSet { .. }) || (matches!(n.kind, NodeKind::Component { .. }) && !in_set);
            if placeable && !doc.is_inside_instance(id) {
                out.push((id, p));
            }
        }
    }
    out
}

/// Small pictures of a document's components.
fn thumbnails_of(doc: &Document, scale_factor: f32) -> HashMap<NodeId, image::Handle> {
    let mut out = HashMap::new();
    for (id, _) in placeable_components(doc) {
        let Some(n) = doc.node(id) else { continue };
        let scale = (40.0 / n.props.width.max(n.props.height).max(1.0)).min(2.0) * scale_factor as f64;
        if let Some(pm) = jd_vector_render::render_node(doc, id, RenderOptions { scale, ..RenderOptions::default() }) {
            out.insert(id, image::Handle::from_rgba(pm.width(), pm.height(), clipboard::to_rgba(&pm)));
        }
    }
    out
}

/// How a layer inside a component follows a component property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropLink {
    /// A text property sets the characters.
    Text,
    /// A boolean property shows or hides it.
    Visible,
    /// An instance-swap property picks the component.
    Swap,
}

/// What to do once unsaved changes are dealt with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    Quit,
    /// Close the active tab.
    CloseTab,
}

/// A document open in a tab that isn't showing: what each tab keeps of its own.
pub struct Parked {
    ed: Editor,
    path: Option<PathBuf>,
    page: NodeId,
    selection: Vec<NodeId>,
    expanded: BTreeSet<NodeId>,
    camera: Camera,
    var_collection: Option<NodeId>,
    libraries: Vec<Library>,
    imported: HashMap<(PathBuf, NodeId), NodeId>,
}

impl Parked {
    /// The tab's title: the file name, with `*` when it has unsaved changes.
    pub fn title(&self) -> String {
        title(self.path.as_deref(), self.ed.history.is_dirty())
    }
}

fn title(path: Option<&std::path::Path>, dirty: bool) -> String {
    let name = path.and_then(|p| p.file_name()).map_or("Untitled".into(), |n| n.to_string_lossy().into_owned());
    if dirty { format!("{name} *") } else { name }
}

/// Id of the on-canvas text editor.
pub const TEXT_EDITOR: &str = "canvas-text";

/// Id of the layer-name box in the Layers panel.
pub const RENAME_INPUT: &str = "layer-rename";

/// Id of the comment card's text box.
pub const COMMENT_INPUT: &str = "comment-input";

/// Id of the title bar's layer search box.
pub const SEARCH_INPUT: &str = "layer-search";

/// Id of the status bar's zoom box.
pub const ZOOM_INPUT: &str = "zoom-input";

/// Zoom levels offered in the zoom menu.
pub const ZOOM_STEPS: &[f64] = &[0.25, 0.5, 1.0, 2.0, 4.0, 8.0];

/// A small dropdown under a title-bar or status-bar control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropdown {
    /// Design, Prototype or Inspect (the right panel's tab).
    Mode,
    Zoom,
    /// A side panel's menu (its header's menu icon): the Layers panel's, or the Design one's.
    Panel { layers: bool },
}

/// What Text > Bold, Italic and Underline switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFlag {
    Bold,
    Italic,
    Underline,
}

/// Which side panel's edge is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Radius of a comment pin on the canvas, in screen pixels.
pub const PIN_RADIUS: f32 = 11.0;

/// A Design-panel value box being typed into.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Field {
    Name,
    X,
    Y,
    W,
    H,
    Rotation,
    Radius,
    Opacity,
    Gap,
    PadH,
    PadV,
    Text,
    FontSize,
    FontStyle,
    Fill(usize),
    Stroke(usize),
    StrokeWeight,
    Prop(String),
    /// A component's text property default.
    PropDefault(String),
    VarName(NodeId),
    /// A part of reaction `index`: "delay", "duration" or "url".
    Reaction(usize, &'static str),
    /// A part of effect `index`: "x", "y", "blur", "spread", "color" or "radius".
    Effect(usize, &'static str),
    VarValue(NodeId, String),
    StyleName(NodeId),
    PageBackground,
    /// The selected frame's flow name.
    FlowName,
}

#[derive(Debug, Clone)]
pub enum Message {
    Chrome(chrome::Event),
    /// From an AI agent over MCP (see `agent`).
    Agent(AgentEvent),
    Menu(Box<Message>),
    CloseMenu,
    Noop,
    Quit,
    Key(keyboard::Event),
    ScaleFactor(f32),
    Viewport(Size),
    /// A screen refresh while dragging (see `update`).
    Frame,
    /// A canvas render finished uploading.
    /// A canvas render finished (on its own thread): sequence number, the camera and canvas
    /// size it was drawn for, and the pixels.
    CanvasRendered(u64, Camera, Size, Option<(u32, u32, Vec<u8>)>),
    CanvasReady(u64, Camera, Size, Option<Allocation>),
    Tool(Tool),
    CanvasPress { at: Point, button: mouse::Button },
    CanvasMove(Point),
    CanvasRelease(Point),
    CanvasScroll { delta: Vector, at: Point },
    SelectPage(NodeId),
    AddPage,
    ToggleExpand(NodeId),
    ToggleVisible(NodeId),
    ToggleLock(NodeId),
    FieldInput(Field, String),
    FieldSubmit(Field),
    SetSizing { horizontal: bool, sizing: Sizing },
    ToggleAutoLayout,
    SetDirection(Direction),
    AddFill,
    RemoveFill(usize),
    AddStroke,
    RemoveStroke(usize),
    SetBool(String, bool),
    SetVariant(String, String),
    EditText(NodeId),
    TextAction(text_editor::Action),
    EndTextEdit,
    Copy,
    Cut,
    Paste,
    Pasted(Option<Pasted>),
    CopyAsPng,
    Align(Align),
    Boolean(BoolOp),
    LeftTab(usize),
    /// The right panel's tab: 0 Design, 1 Prototype, 2 Inspect.
    RightTab(usize),
    AddReaction,
    RemoveReaction(usize),
    /// "click", "hover" or "delay".
    SetTrigger(usize, &'static str),
    /// "navigate", "overlay", "back" or "url".
    SetAction(usize, &'static str),
    SetTarget(usize, NodeId),
    SetTransition(usize, jd_vector::Transition),
    /// Present the prototype from a frame (None: the selection's frame, or the first).
    Present(Option<NodeId>),
    /// Present in a window of its own (from this frame, or the selection's, or the first).
    PresentInWindow(Option<NodeId>),
    PresentWindowOpened(window::Id),
    CloseRequested(window::Id),
    WindowResized(window::Id, Size),
    StopPresenting,
    PresentMove(Point),
    PresentClick,
    PresentTick,
    /// Next (+1) or previous (-1) top-level frame while presenting.
    PresentStep(i32),
    CopyText(String),
    /// The Local variables dialog.
    ShowVariables(bool),
    SelectCollection(NodeId),
    AddCollection,
    AddMode,
    /// Add a variable of a type: "color", "number", "text" or "bool".
    AddVariable(&'static str),
    DeleteToken(NodeId),
    SetVarBool(NodeId, String, bool),
    /// Bind fill `index` of the selection to a colour variable (None unbinds).
    BindFill(usize, Option<NodeId>),
    /// Bind a property path (`gap`, `corner`, ...) to a variable (None unbinds).
    Bind(String, Option<NodeId>),
    AddEffect,
    RemoveEffect(usize),
    /// Change an effect's type: "drop", "inner", "blur" or "background".
    SetEffectKind(usize, &'static str),
    UseEffectStyle(Option<NodeId>),
    CreateEffectStyle,
    /// Set a component property on the selected instance.
    SetPropValue(String, PropValue),
    ImportSvg,
    SvgPicked(Option<PathBuf>),
    /// The selection (or every frame on the page) as a PDF, a page each.
    ExportPdf,
    AddLibrary,
    LibraryPicked(Option<PathBuf>),
    RemoveLibrary(usize),
    /// Place an instance of a library's component (copied into this file once).
    InsertLibraryComponent(usize, NodeId),
    /// See whether any library file changed (every couple of seconds while there are some).
    CheckLibraries,
    /// Use a paint style for the fills, or a text style (None detaches).
    UseFillStyle(Option<NodeId>),
    UseTextStyle(Option<NodeId>),
    /// Make a style from the selection's fills or text.
    CreateFillStyle,
    CreateTextStyle,
    /// Pick a frame's mode for a collection (None: inherit).
    SetMode(NodeId, Option<String>),
    AssetFilter(String),
    /// Place an instance of this component.
    InsertComponent(NodeId),
    CombineVariants,
    SwapComponent(NodeId),
    /// Add a component property: "text" or "boolean".
    AddProperty(&'static str),
    RemoveProperty(String),
    SetPropertyDefault(String, PropValue),
    /// Link the selected layer (inside a component) to a property: which link, and the
    /// property's name (None unlinks).
    LinkProperty(PropLink, Option<String>),
    Flatten,
    /// Turn the selected layer's stroke into a filled vector.
    OutlineStroke,
    /// Change the selected boolean groups' operation.
    SetBoolOp(BoolOp),
    /// A device-sized frame from the Frame tool's list (index into [`FRAME_PRESETS`]).
    FramePreset(usize),
    /// Show a comment (or, with `None`, close what's open).
    CommentOpen(Option<NodeId>),
    CommentDraft(String),
    /// Post the new comment, or reply to the open one.
    CommentSubmit,
    CommentResolve(NodeId, bool),
    CommentDelete(NodeId),
    ShowResolved(bool),
    /// Make the selected top-level frame a flow's starting point (or stop).
    SetFlow(bool),
    SetOverflow(jd_vector::Overflow),
    /// Keep the selected layers in place while their frame scrolls (presenting).
    SetScrollFixed(bool),
    /// Scrolling while presenting.
    PresentScroll(Vector),
    Distribute(bool),
    Group,
    FrameSelection,
    Ungroup,
    Reorder(Order),
    LayerPress(NodeId),
    LayerHover(NodeId, f32),
    LayerRelease,
    StartRename(NodeId),
    RenameInput(String),
    RenameSubmit,
    /// The unsaved-changes dialog: save first, discard, or cancel.
    ConfirmSave,
    ConfirmDiscard,
    ConfirmCancel,
    Undo,
    Redo,
    Delete,
    Duplicate,
    SelectAll,
    Deselect,
    CreateComponent,
    Detach,
    ResetOverrides,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    Zoom100,
    ZoomSelection,
    New,
    Open,
    Opened(Option<PathBuf>),
    /// Show the tab at this index.
    TabSelect(usize),
    /// Close the tab at this index (asking first if it has unsaved changes).
    TabClose(usize),
    /// The next (or with `false`, previous) tab.
    TabCycle(bool),
    /// Open the recent file at this index.
    OpenRecent(usize),
    ClearRecent,
    Save,
    SaveAs,
    SavedAs(Option<PathBuf>),
    Export(ExportFormat),
    Exported(Option<PathBuf>, Vec<u8>),
    /// Open (or with `None`, close) a dropdown.
    Dropdown(Option<Dropdown>),
    /// The pointer moved over the mode button, this far into it.
    ModePointer(f32),
    /// Show or hide the layer search box.
    Search(bool),
    SearchInput(String),
    /// Select a layer found by search (switching page if needed) and zoom to it.
    SearchPick(NodeId),
    /// Select every match on the current page.
    SearchSubmit,
    ZoomInput(String),
    ZoomSubmit,
    /// Set the zoom (1.0 is 100%), keeping the view's centre.
    ZoomTo(f64),
    /// Start dragging a side panel's inner edge.
    PanelDrag(Side),
    /// The pointer moved while dragging a panel edge (window x).
    PanelDragMove(f32),
    PanelDragEnd,
    /// Hide or show the toolbar and side panels (Ctrl+\\).
    TogglePanels,
    /// Swap the Layers and Design panels' sides.
    SwapPanels,
    /// The Preferences dialog.
    ShowPrefs(bool),
    /// New preferences from the dialog (saved at once).
    SetPrefs(Prefs),
    /// Save files that have a path, if auto-save is on (a timer tick).
    Autosave,
    /// Auto-saves written to temporary files, to put in place if nothing changed meanwhile.
    Autosaved(Vec<Written>),
    /// The Keyboard Shortcuts dialog.
    ShowShortcuts(bool),
    ShowAbout(bool),
    /// Text > Bold, Italic or Underline on the selected text layers (whole layers).
    ToggleText(TextFlag),
    ShowTextStyles(bool),
    ToggleRulers,
    TogglePixelGrid,
    RunPlugin(PathBuf),
    /// A plugin (by name) finished, or failed with this message.
    PluginDone(String, Result<(), String>),
    OpenPluginsFolder,
    /// The animation timeline (see `timeline.rs`).
    Anim(crate::timeline::Anim),
}

/// The status bar's message.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub text: String,
    pub error: bool,
}

pub struct Blobr {
    pub chrome: WindowChrome,
    pub ed: Editor,
    pub path: Option<PathBuf>,
    pub page: NodeId,
    pub selection: Vec<NodeId>,
    pub hover: Option<NodeId>,
    pub tool: Tool,
    pub camera: Camera,
    pub viewport: Size,
    pub scale_factor: f32,
    /// The canvas image on screen. A new render replaces it only once uploaded to the GPU
    /// (`CanvasReady`), so zooming and panning never show an empty frame.
    pub canvas: Option<Allocation>,
    /// The camera and canvas size the picture on screen was drawn for: while a new one
    /// renders, the old one is moved and scaled to follow panning and zooming.
    pub canvas_camera: Camera,
    pub canvas_size: Size,
    /// A render is running on its own thread (at most one at a time).
    rendering: bool,
    rendered: Option<(u64, Camera, Size, f32, NodeId, f64)>,
    /// Number of the latest render, so a late upload can't replace a newer one.
    render_seq: u64,
    shown_seq: u64,
    pub(crate) version: u64,
    pub drag: Option<Drag>,
    pub space_held: bool,
    pub modifiers: keyboard::Modifiers,
    pub expanded: BTreeSet<NodeId>,
    pub status: Status,
    pub drafts: HashMap<Field, String>,
    /// Lines to draw while a drag snaps.
    pub guides: Vec<Line>,
    pub layer_drag: Option<LayerDrag>,
    pub renaming: Option<(NodeId, String)>,
    /// The unsaved-changes dialog is open for this.
    pub confirm: Option<After>,
    /// Continue with this once the Save As dialog has saved.
    after_save: Option<After>,
    /// The last copy, for when the system clipboard can't be read.
    clip: Option<Clip>,
    /// A text layer being typed into on the canvas.
    pub text_edit: Option<(NodeId, text_editor::Content)>,
    /// A path being drawn with the Pen.
    pub pen: Option<PenPath>,
    /// A vector whose points are being edited.
    pub vector_edit: Option<VectorEdit>,
    /// The left panel's tab: 0 Layers, 1 Assets.
    pub left_tab: usize,
    pub right_tab: usize,
    pub present: Option<Presentation>,
    /// The Local variables dialog is open, showing this collection.
    pub variables_open: bool,
    pub var_collection: Option<NodeId>,
    pub asset_filter: String,
    /// Small pictures of components for the Assets panel, and the version they show.
    pub thumbnails: HashMap<NodeId, image::Handle>,
    thumbs_version: u64,
    pub libraries: Vec<Library>,
    /// Library components already copied in: (library file, its id) to the local id.
    imported: HashMap<(PathBuf, NodeId), NodeId>,
    last_click: Option<(Instant, Point)>,
    fit_pending: bool,
    /// AI agents connected over MCP (shown in the status bar).
    pub agents: usize,
    /// The window presenting is shown in, when it has its own, and that window's size.
    pub present_window: Option<(window::Id, Size)>,
    /// One slot per tab, left to right; the active tab's slot is empty (its document is in
    /// the fields above).
    pub tabs: Vec<Option<Parked>>,
    pub active: usize,
    /// Recently opened or saved files, newest first, with their menu labels.
    pub recent: Vec<PathBuf>,
    pub recent_labels: Vec<(String, String)>,
    /// A comment being written at this page point (Comment tool).
    pub comment_new: Option<kurbo::Point>,
    /// The comment shown in a card next to its pin.
    pub comment_open: Option<NodeId>,
    /// What's typed in the comment card.
    pub comment_draft: String,
    pub show_resolved: bool,
    pub prefs: Prefs,
    pub prefs_open: bool,
    pub shortcuts_open: bool,
    pub about_open: bool,
    pub text_styles_open: bool,
    /// Plugins found in the plugins folder, with their menu names.
    pub plugins: Vec<(PathBuf, String)>,
    /// Animation: the timeline panel and what it's doing (see `timeline.rs`).
    pub anim: crate::timeline::Timeline,
    /// The document posed at the playhead: (version, time, document).
    pub(crate) posed: Option<(u64, f64, Document)>,
    pub dropdown: Option<Dropdown>,
    /// The mode button's left edge in the window (learnt from the pointer, as the title-bar
    /// menus do), and the pointer's x inside it since the last move.
    pub mode_left: Option<f32>,
    mode_pointer: Option<f32>,
    /// What's typed in the layer search box (`None`: closed).
    pub search: Option<String>,
    /// What's typed in the zoom box (`None`: showing the zoom).
    pub zoom_draft: Option<String>,
    /// The side panel whose edge is being dragged.
    pub panel_drag: Option<Side>,
    /// An auto-save is being written (in the background).
    pub autosaving: bool,
}

/// Screen pixels rendered past each edge of the canvas.
const RENDER_MARGIN: f32 = 160.0;
const MIN_ZOOM: f64 = 0.02;
/// Screen pixels the pointer must travel before a press becomes a drag.
const DRAG_THRESHOLD: f64 = 3.0;
/// Screen pixels within which edges snap.
const SNAP: f64 = 6.0;

/// A page-space displacement in a parent's space (`c`: that map's coefficients).
fn local_vec(c: [f64; 6], d: Vec2) -> Vec2 {
    Vec2::new(c[0] * d.x + c[2] * d.y, c[1] * d.x + c[3] * d.y)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
const MAX_ZOOM: f64 = 256.0;

impl Blobr {
    pub fn boot() -> (Self, Task<Message>) {
        // The main window is opened here (a daemon starts with none); its id goes to the
        // chrome instead of the chrome's own "oldest window" lookup.
        let (chrome, _) = WindowChrome::new(MENU_COUNT, Size::new(1600.0, 960.0));
        let task = if cfg!(test) {
            Task::none()
        } else {
            let (_, open) = window::open(crate::main_window());
            open.map(|id| chrome::Event::Opened(Some(id)))
        };
        let doc = Document::new();
        let page = doc.pages()[0];
        let mut app = Self {
            chrome,
            ed: Editor::new(doc),
            path: None,
            page,
            selection: Vec::new(),
            hover: None,
            tool: Tool::Move,
            camera: Camera { origin: kurbo::Point::new(-100.0, -100.0), zoom: 1.0 },
            viewport: Size::ZERO,
            scale_factor: 1.0,
            canvas: None,
            rendered: None,
            canvas_camera: Camera { origin: kurbo::Point::ORIGIN, zoom: 1.0 },
            canvas_size: Size::ZERO,
            rendering: false,
            render_seq: 0,
            shown_seq: 0,
            version: 0,
            drag: None,
            space_held: false,
            modifiers: keyboard::Modifiers::empty(),
            expanded: BTreeSet::new(),
            status: Status { text: "Press F and drag to draw a frame".into(), error: false },
            drafts: HashMap::new(),
            guides: Vec::new(),
            layer_drag: None,
            renaming: None,
            confirm: None,
            after_save: None,
            clip: None,
            text_edit: None,
            pen: None,
            vector_edit: None,
            left_tab: 0,
            right_tab: 0,
            present: None,
            variables_open: false,
            var_collection: None,
            asset_filter: String::new(),
            thumbnails: HashMap::new(),
            thumbs_version: u64::MAX,
            libraries: Vec::new(),
            imported: HashMap::new(),
            last_click: None,
            fit_pending: false,
            agents: 0,
            present_window: None,
            tabs: vec![None],
            active: 0,
            recent: Vec::new(),
            recent_labels: Vec::new(),
            comment_new: None,
            comment_open: None,
            comment_draft: String::new(),
            show_resolved: false,
            prefs: crate::prefs::load(),
            prefs_open: false,
            shortcuts_open: false,
            about_open: false,
            text_styles_open: false,
            plugins: Vec::new(),
            anim: Default::default(),
            posed: None,
            dropdown: None,
            mode_left: None,
            mode_pointer: None,
            search: None,
            zoom_draft: None,
            panel_drag: None,
            autosaving: false,
        };
        app.set_recent(crate::recent::load());
        app.viewport = view::canvas_size(&app, app.chrome.size);
        // Every command-line argument is a file to open, each in a tab (the suite's apps
        // take no flags).
        if !cfg!(test) {
            for path in std::env::args_os().skip(1).map(PathBuf::from) {
                app.open_path(path);
            }
        }
        let render = app.refresh();
        (app, Task::batch([task.map(Message::Chrome), render]))
    }

    /// The document as shown: posed at the playhead while the timeline is open.
    pub fn doc(&self) -> &Document {
        match &self.posed {
            Some((v, t, d)) if *v == self.version && *t == self.anim_time() => d,
            _ => &self.ed.doc,
        }
    }

    pub fn title(&self, id: window::Id) -> String {
        if self.present_window.is_some_and(|(w, _)| w == id) {
            let frame = self.present.as_ref().and_then(|p| self.doc().node(p.frame)).map_or(String::new(), |n| n.name.clone());
            return format!("{frame} - Presenting - {}", crate::APP_NAME);
        }
        format!("{} - {}", self.file_name(), crate::APP_NAME)
    }

    /// The area presenting draws in: its own window, or the main one.
    pub fn present_size(&self) -> Size {
        self.present_window.map_or(self.chrome.size, |(_, s)| s)
    }

    pub fn file_name(&self) -> String {
        title(self.path.as_deref(), self.ed.history.is_dirty())
    }

    /// Every tab's title, left to right.
    pub fn tab_titles(&self) -> Vec<String> {
        self.tabs.iter().map(|t| t.as_ref().map_or_else(|| self.file_name(), Parked::title)).collect()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            keyboard::listen().map(Message::Key),
            WindowChrome::subscription().map(Message::Chrome),
            window::close_requests().map(Message::CloseRequested),
            if self.present_window.is_some() { window::resize_events().map(|(id, size)| Message::WindowResized(id, size)) } else { Subscription::none() },
            if self.drag.is_some() { window::frames().map(|_| Message::Frame) } else { Subscription::none() },
            if self.present_animating() { window::frames().map(|_| Message::PresentTick) } else { Subscription::none() },
            if self.anim.playing.is_some() { window::frames().map(|_| Message::Anim(crate::timeline::Anim::Tick)) } else { Subscription::none() },
            if self.libraries.is_empty() { Subscription::none() } else { Subscription::run(library_ticks) },
            if self.prefs.autosave { Subscription::run_with(self.prefs.autosave_secs, autosave_ticks) } else { Subscription::none() },
            Subscription::run(crate::agent::listen),
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        // Anything but typing (and redraws) finishes the text being typed first.
        if self.text_edit.is_some()
            && !matches!(
                message,
                Message::TextAction(_)
                    | Message::EditText(_)
                    | Message::CanvasPress { .. }
                    | Message::CanvasMove(_)
                    | Message::CanvasRelease(_)
                    | Message::CanvasScroll { .. }
                    | Message::Frame
                    | Message::CanvasReady(..)
                    | Message::Viewport(_)
                    | Message::ScaleFactor(_)
                    | Message::Chrome(_)
                    | Message::Key(_)
                    | Message::Noop
                    | Message::ModePointer(_)
                    | Message::CheckLibraries
                    | Message::Autosave
                    | Message::Autosaved(_)
                    | Message::CanvasRendered(..)
                    | Message::Anim(crate::timeline::Anim::Tick | crate::timeline::Anim::LaneMove(_))
            )
        {
            self.commit_text();
        }
        let before = self.selection.clone();
        let zoom = self.camera.zoom;
        let task = self.handle(message);
        if self.camera.zoom != zoom {
            self.zoom_draft = None;
        }
        // Half-typed values belong to the layer they were typed for.
        if self.selection != before {
            self.drafts.clear();
        }
        // While dragging, mouse moves can outpace the screen: render once per frame instead.
        self.refresh_thumbnails();
        // Presenting stopped (another tab or file came up): its own window goes too.
        let task = match self.present_window.filter(|_| self.present.is_none()) {
            Some((id, _)) => {
                self.present_window = None;
                Task::batch([task, window::close(id)])
            }
            None => task,
        };
        if self.drag.is_none() { Task::batch([task, self.refresh()]) } else { task }
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Chrome(chrome::Event::Opened(id)) => {
                let task = self.chrome.update(chrome::Event::Opened(id)).map(Message::Chrome);
                let scale = id.map_or_else(Task::none, |id| window::scale_factor(id).map(Message::ScaleFactor));
                return Task::batch([task, scale]);
            }
            Message::Chrome(e) => {
                if let (chrome::Event::TitleMoved(p), Some(x)) = (&e, self.mode_pointer.take()) {
                    self.mode_left = Some(p.x - x);
                }
                // The canvas overlay reports its real size (Message::Viewport).
                return self.chrome.update(e).map(Message::Chrome);
            }
            Message::Menu(m) => {
                self.chrome.open_menu = None;
                self.dropdown = None;
                return self.handle(*m);
            }
            Message::CloseMenu => self.chrome.open_menu = None,
            Message::Agent(AgentEvent::Connected(on)) => {
                if on {
                    self.agents += 1;
                    self.info("An agent connected".into());
                } else {
                    self.agents = self.agents.saturating_sub(1);
                }
            }
            Message::Agent(AgentEvent::Call { name, args, reply }) => {
                let read_only = blobr_mcp::tools().iter().any(|t| t.name == name && t.read_only);
                let result = if self.drag.is_some() && !read_only {
                    Err("the user is dragging on the canvas right now; try again in a moment".into())
                } else if self.confirm.is_some() && !read_only {
                    Err("a dialog is open in Blobr; try again once it's closed".into())
                } else {
                    blobr_mcp::call(self, &name, args)
                };
                let _ = reply.send(result);
            }
            Message::Noop => {}
            Message::ModePointer(x) => self.mode_pointer = Some(x),
            Message::Dropdown(d) => {
                self.dropdown = d;
                self.chrome.open_menu = None;
            }
            Message::Search(open) => {
                self.dropdown = None;
                if open {
                    self.search.get_or_insert_with(String::new);
                    return operation::focus(SEARCH_INPUT);
                }
                self.search = None;
            }
            Message::SearchInput(q) => self.search = Some(q),
            Message::SearchPick(id) => {
                self.search = None;
                if let Some(page) = self.page_of(id) {
                    if page != self.page {
                        let _ = self.handle(Message::SelectPage(page));
                    }
                    self.reveal(id);
                    self.selection = vec![id];
                    self.zoom_fit(true);
                }
            }
            Message::SearchSubmit => {
                let found: Vec<NodeId> = self.search_results(usize::MAX).into_iter().filter(|&id| self.page_of(id) == Some(self.page)).collect();
                match found.as_slice() {
                    [] => match self.search_results(1).first() {
                        Some(&id) => return self.handle(Message::SearchPick(id)),
                        None => self.info("No layers match".into()),
                    },
                    _ => {
                        self.search = None;
                        for &id in &found {
                            self.reveal(id);
                        }
                        self.info(format!("{} layer{} found", found.len(), if found.len() == 1 { "" } else { "s" }));
                        self.selection = found;
                        self.zoom_fit(true);
                    }
                }
            }
            Message::ZoomInput(s) => self.zoom_draft = Some(s),
            Message::ZoomSubmit => {
                if let Some(s) = self.zoom_draft.take() {
                    match parse_zoom(&s) {
                        Some(z) => return self.handle(Message::ZoomTo(z)),
                        None => self.error(format!("\"{s}\" isn't a zoom level (try 150 or 150%)")),
                    }
                }
            }
            Message::ZoomTo(z) => {
                self.dropdown = None;
                self.zoom_at(z / self.camera.zoom, None);
            }
            Message::PanelDrag(side) => self.panel_drag = Some(side),
            Message::PanelDragMove(x) => {
                let Some(side) = self.panel_drag else { return Task::none() };
                let width = view::panel_width_at(self, side, x);
                // The left panel is Layers unless the sides are swapped.
                if (side == Side::Left) != self.prefs.swap_panels {
                    self.prefs.layers_width = width;
                } else {
                    self.prefs.design_width = width;
                }
            }
            Message::PanelDragEnd => {
                if self.panel_drag.take().is_some() {
                    crate::prefs::save(&self.prefs);
                }
            }
            Message::TogglePanels => {
                self.prefs.hide_panels = !self.prefs.hide_panels;
                crate::prefs::save(&self.prefs);
            }
            Message::SwapPanels => {
                self.prefs.swap_panels = !self.prefs.swap_panels;
                crate::prefs::save(&self.prefs);
            }
            Message::ShowPrefs(open) => self.prefs_open = open,
            Message::ShowShortcuts(open) => self.shortcuts_open = open,
            Message::ShowAbout(open) => self.about_open = open,
            Message::ToggleText(flag) => self.toggle_text(flag),
            Message::ShowTextStyles(open) => self.text_styles_open = open,
            Message::Anim(m) => return self.anim_update(m),
            Message::ToggleRulers | Message::TogglePixelGrid => {
                let mut p = self.prefs.clone();
                if matches!(message, Message::ToggleRulers) {
                    p.rulers = !p.rulers;
                } else {
                    p.pixel_grid = !p.pixel_grid;
                }
                return self.handle(Message::SetPrefs(p));
            }
            Message::RunPlugin(path) => {
                let name = crate::plugins::name(&path);
                let Some(socket) = blobr_mcp::live::socket_path().filter(|_| crate::agent::listening()) else {
                    self.error(format!("Can't run {name}: another Blobr window has the plugin connection, so run it from there"));
                    return Task::none();
                };
                self.info(format!("Running {name}..."));
                let (tx, rx) = iced::futures::channel::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(crate::plugins::run(&path, &socket));
                });
                return Task::perform(async move { rx.await.unwrap_or_else(|_| Err("it was stopped".into())) }, move |r| Message::PluginDone(name.clone(), r));
            }
            Message::PluginDone(name, result) => match result {
                Ok(()) => self.info(format!("{name} finished")),
                Err(e) => self.error(format!("{name}: {e}")),
            },
            Message::OpenPluginsFolder => {
                if let Some(dir) = crate::plugins::dir() {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
                }
            }
            Message::SetPrefs(p) => {
                self.prefs = p;
                crate::prefs::save(&self.prefs);
            }
            Message::Autosave => return self.autosave(),
            Message::Autosaved(written) => self.autosaved(written),
            Message::Frame => return self.refresh(),
            Message::CanvasRendered(seq, camera, size, pixels) => {
                self.rendering = false;
                let upload = match pixels {
                    Some((w, h, px)) => {
                        // Opaque (the page background covers everything), so premultiplied data is fine.
                        let handle = image::Handle::from_rgba(w, h, px);
                        iced_runtime::image::allocate(handle).map(move |r| Message::CanvasReady(seq, camera, size, r.ok()))
                    }
                    None => Task::none(),
                };
                // The view may have moved on while this one was drawing.
                return Task::batch([upload, self.refresh()]);
            }
            Message::CanvasReady(seq, camera, size, allocation) => {
                if seq > self.shown_seq
                    && let Some(a) = allocation
                {
                    self.shown_seq = seq;
                    self.canvas = Some(a);
                    self.canvas_camera = camera;
                    self.canvas_size = size;
                }
            }
            Message::Quit => return self.guard(After::Quit),
            Message::ConfirmCancel => self.confirm = None,
            Message::ConfirmDiscard => match self.confirm.take() {
                // Drop this tab's changes, then ask about the next one with unsaved changes.
                Some(After::Quit) => {
                    self.drop_tab();
                    return self.guard(After::Quit);
                }
                Some(a) => return self.proceed(a),
                None => {}
            },
            Message::ConfirmSave => {
                let Some(a) = self.confirm.take() else { return Task::none() };
                match self.path.clone() {
                    Some(path) => {
                        self.save_to(path);
                        if !self.ed.history.is_dirty() {
                            return self.proceed(a);
                        }
                    }
                    None => {
                        self.after_save = Some(a);
                        return self.handle(Message::SaveAs);
                    }
                }
            }
            Message::Copy => {
                self.copy();
            }
            Message::Cut => {
                if self.copy() {
                    return self.handle(Message::Delete);
                }
            }
            Message::Paste => return Task::perform(clipboard::read_async(), Message::Pasted),
            Message::Pasted(p) => match p {
                Some(Pasted::Layers(c)) => self.paste(*c),
                Some(Pasted::Image { width, height, png }) => self.paste(Clip::image("Image", width as f64, height as f64, png)),
                Some(Pasted::Text(t)) if !t.trim().is_empty() => self.paste_text(t),
                _ => match self.clip.clone() {
                    Some(c) => self.paste(c),
                    None => self.info("Nothing to paste".into()),
                },
            },
            Message::CopyAsPng => {
                let Some(&id) = self.selection.first() else { return Task::none() };
                match jd_vector_render::render_node(self.doc(), id, RenderOptions { scale: 2.0, ..RenderOptions::default() }) {
                    Some(pm) => {
                        clipboard::put_image(pm.width(), pm.height(), clipboard::to_rgba(&pm));
                        self.info("Copied as PNG (2x)".into());
                    }
                    None => self.error("Nothing to copy: the layer is empty or hidden".into()),
                }
            }
            Message::LeftTab(t) => self.left_tab = t,
            Message::RightTab(t) => self.right_tab = t,
            Message::AddReaction => {
                let doc = self.doc();
                let Some(&id) = self.selection.first() else { return Task::none() };
                // To the next top-level frame after this layer's own, as a start.
                let own = self.top_frame(id);
                let frames = self.top_frames();
                let next = frames.iter().position(|&f| Some(f) == own).map_or(frames.first().copied(), |i| frames.get((i + 1) % frames.len()).copied());
                let action = match next.filter(|&n| Some(n) != own || frames.len() == 1) {
                    Some(to) => jd_vector::Action::Navigate { to },
                    None => jd_vector::Action::Back,
                };
                let _ = doc;
                self.edit_reactions("Add interaction", move |r| {
                    r.push(jd_vector::Reaction { trigger: jd_vector::Trigger::Click, action: action.clone(), transition: jd_vector::Transition::Instant, duration: 0.3 })
                });
            }
            Message::RemoveReaction(i) => self.edit_reactions("Remove interaction", |r| {
                if i < r.len() {
                    r.remove(i);
                }
            }),
            Message::SetTrigger(i, t) => self.edit_reactions("Interaction trigger", |r| {
                if let Some(x) = r.get_mut(i) {
                    x.trigger = match t {
                        "hover" => jd_vector::Trigger::Hover,
                        "delay" => jd_vector::Trigger::AfterDelay { seconds: 1.0 },
                        _ => jd_vector::Trigger::Click,
                    };
                }
            }),
            Message::SetAction(i, a) => {
                let fallback = self.top_frames().first().copied();
                self.edit_reactions("Interaction action", move |r| {
                    let Some(x) = r.get_mut(i) else { return };
                    let target = match &x.action {
                        jd_vector::Action::Navigate { to } | jd_vector::Action::Overlay { to } => Some(*to),
                        _ => fallback,
                    };
                    x.action = match (a, target) {
                        ("navigate", Some(to)) => jd_vector::Action::Navigate { to },
                        ("overlay", Some(to)) => jd_vector::Action::Overlay { to },
                        ("url", _) => jd_vector::Action::OpenUrl { url: "https://".into() },
                        _ => jd_vector::Action::Back,
                    };
                })
            }
            Message::SetTarget(i, to) => self.edit_reactions("Interaction destination", |r| {
                if let Some(x) = r.get_mut(i) {
                    match &mut x.action {
                        jd_vector::Action::Navigate { to: t } | jd_vector::Action::Overlay { to: t } => *t = to,
                        _ => x.action = jd_vector::Action::Navigate { to },
                    }
                }
            }),
            Message::SetTransition(i, t) => self.edit_reactions("Interaction transition", |r| {
                if let Some(x) = r.get_mut(i) {
                    x.transition = t;
                }
            }),
            Message::Present(from) => self.start_presenting(from),
            Message::StopPresenting => {
                self.present = None;
                if let Some((id, _)) = self.present_window.take() {
                    return window::close(id);
                }
            }
            Message::PresentInWindow(from) => {
                if let Some((id, _)) = self.present_window {
                    self.start_presenting(from);
                    return window::gain_focus(id);
                }
                let (id, open) = window::open(crate::present_window());
                self.present_window = Some((id, Size::new(1280.0, 860.0)));
                self.start_presenting(from);
                return open.map(Message::PresentWindowOpened);
            }
            // Draw the pictures for the window's real size.
            Message::PresentWindowOpened(id) => return window::size(id).map(move |s| Message::WindowResized(id, s)),
            Message::WindowResized(id, size) => {
                if let Some((w, s)) = &mut self.present_window
                    && *w == id
                {
                    *s = size;
                    // Redraw the frame shown at the new size.
                    if let Some(p) = &self.present {
                        let (frame, overlay) = (p.frame, p.overlay.as_ref().map(|o| o.0));
                        let shot = self.shoot(frame, false);
                        let over = overlay.and_then(|o| self.shoot(o, true).map(|s| (o, s)));
                        if let Some(p) = &mut self.present {
                            p.shot = shot;
                            p.overlay = over;
                        }
                    }
                }
            }
            Message::CloseRequested(id) => {
                if self.present_window.is_some_and(|(w, _)| w == id) {
                    return self.handle(Message::StopPresenting);
                }
                return self.guard(After::Quit);
            }
            Message::PresentMove(at) => self.present_move(at),
            Message::PresentClick => self.present_click(),
            Message::PresentTick => self.present_tick(),
            Message::PresentStep(d) => {
                let frames = self.top_frames();
                if let Some(p) = &self.present
                    && let Some(i) = frames.iter().position(|&f| f == p.frame)
                {
                    let j = (i as i32 + d).rem_euclid(frames.len() as i32) as usize;
                    self.go_to(frames[j], jd_vector::Transition::Instant, 0.0, true);
                }
            }
            Message::CopyText(t) => {
                clipboard::put_text(t);
                self.info("Copied".into());
            }
            Message::ShowVariables(open) => {
                self.variables_open = open;
                if self.var_collection.is_none_or(|c| !self.doc().tokens().collections.contains_key(&c)) {
                    self.var_collection = self.doc().tokens().collections.keys().next().copied();
                }
            }
            Message::SelectCollection(c) => self.var_collection = Some(c),
            Message::AddCollection => {
                let n = self.doc().tokens().collections.len() + 1;
                let op = Op::CreateCollection { name: format!("Collection {n}"), modes: vec!["Mode 1".into()], key: Some("c".into()) };
                if let Some(done) = self.run("Add collection", &[op]) {
                    self.var_collection = done.id("c");
                }
            }
            Message::AddMode => {
                if let Some(c) = self.var_collection {
                    let n = self.doc().tokens().collections.get(&c).map_or(1, |c| c.modes.len() + 1);
                    self.run("Add mode", &[Op::SetCollection { id: c.into(), name: None, add_mode: Some(format!("Mode {n}")) }]);
                }
            }
            Message::AddVariable(kind) => {
                if self.var_collection.is_none() {
                    let _ = self.handle(Message::AddCollection);
                }
                let Some(c) = self.var_collection else { return Task::none() };
                let Some(col) = self.doc().tokens().collections.get(&c) else { return Task::none() };
                let value = match kind {
                    "color" => VarValue::Color(Rgba::from_hex("#4C8DFF").expect("valid")),
                    "number" => VarValue::Number(8.0),
                    "text" => VarValue::Text("Text".into()),
                    _ => VarValue::Bool(true),
                };
                let label = match kind {
                    "color" => "Color",
                    "number" => "Number",
                    "text" => "Text",
                    _ => "Boolean",
                };
                let n = (1..)
                    .find(|i| !self.doc().tokens().variables.values().any(|v| v.collection == c && v.name == format!("{label} {i}")))
                    .expect("endless");
                let values = [(col.modes[0].clone(), value)].into();
                self.run("Add variable", &[Op::CreateVariable { collection: c.into(), name: format!("{label} {n}"), values, key: None }]);
            }
            Message::DeleteToken(id) => {
                self.run("Delete", &[Op::DeleteToken { id: id.into() }]);
                if self.var_collection == Some(id) {
                    self.var_collection = self.doc().tokens().collections.keys().next().copied();
                }
            }
            Message::SetVarBool(id, mode, b) => {
                self.run("Set variable", &[Op::SetVariable { id: id.into(), name: None, mode: Some(mode), value: Some(VarValue::Bool(b)) }]);
            }
            Message::BindFill(i, var) => {
                let key = format!("fills/{i}");
                self.per_node("Bind variable", |n| {
                    (n.props.fills.len() > i || var.is_none()).then(|| Patch { bind: Some([(key.clone(), var)].into()), ..Patch::default() })
                });
            }
            Message::Bind(path, var) => self.per_node("Bind variable", |_| Some(Patch { bind: Some([(path.clone(), var)].into()), ..Patch::default() })),
            Message::AddEffect => self.edit_effects("Add effect", |e| {
                e.push(jd_vector::Effect::DropShadow(jd_vector::Shadow {
                    color: Rgba::new(0.0, 0.0, 0.0, 0.25),
                    x: 0.0,
                    y: 4.0,
                    blur: 4.0,
                    spread: 0.0,
                    visible: true,
                }))
            }),
            Message::RemoveEffect(i) => self.edit_effects("Remove effect", |e| {
                if i < e.len() {
                    e.remove(i);
                }
            }),
            Message::SetEffectKind(i, kind) => self.edit_effects("Effect type", |e| {
                use jd_vector::Effect as E;
                let Some(cur) = e.get(i).cloned() else { return };
                let shadow = match &cur {
                    E::DropShadow(s) | E::InnerShadow(s) => s.clone(),
                    E::LayerBlur { radius, .. } | E::BackgroundBlur { radius, .. } => {
                        jd_vector::Shadow { color: Rgba::new(0.0, 0.0, 0.0, 0.25), x: 0.0, y: 4.0, blur: *radius, spread: 0.0, visible: true }
                    }
                };
                let radius = match &cur {
                    E::LayerBlur { radius, .. } | E::BackgroundBlur { radius, .. } => *radius,
                    E::DropShadow(s) | E::InnerShadow(s) => s.blur.max(4.0),
                };
                e[i] = match kind {
                    "drop" => E::DropShadow(shadow),
                    "inner" => E::InnerShadow(shadow),
                    "blur" => E::LayerBlur { radius, visible: true },
                    _ => E::BackgroundBlur { radius, visible: true },
                };
            }),
            Message::UseEffectStyle(style) => self.per_node("Effect style", |n| {
                let mut refs = n.props.styles.clone();
                refs.effect = style;
                Some(Patch { styles: Some(refs), ..Patch::default() })
            }),
            Message::CreateEffectStyle => {
                let Some(n) = self.selection.first().and_then(|&id| self.doc().node(id)) else { return Task::none() };
                if n.props.effects.is_empty() {
                    return Task::none();
                }
                let count = self.doc().tokens().styles.len() + 1;
                let op = Op::CreateStyle { name: format!("Effect {count}"), style: StyleKind::Effect { effects: n.props.effects.clone() }, key: Some("s".into()) };
                if let Some(done) = self.run("Create style", &[op])
                    && let Some(sid) = done.id("s")
                {
                    let _ = self.handle(Message::UseEffectStyle(Some(sid)));
                    self.ed.history.merge_last();
                }
            }
            Message::SetPropValue(name, v) => self.patch_selection("Set property", Patch { values: Some([(name, v)].into()), ..Patch::default() }),
            Message::ImportSvg => {
                return Task::perform(
                    rfd::AsyncFileDialog::new().add_filter("SVG", &["svg"]).set_title("Import SVG").pick_file(),
                    |f| Message::SvgPicked(f.map(|f| f.path().to_path_buf())),
                );
            }
            Message::SvgPicked(Some(path)) => match std::fs::read(&path) {
                Ok(data) => {
                    let name = path.file_stem().map_or("SVG".into(), |n| n.to_string_lossy().into_owned());
                    self.import_svg(&data, &name);
                }
                Err(e) => self.error(format!("Couldn't read {}: {e}", path.display())),
            },
            Message::SvgPicked(None) => {}
            Message::ExportPdf => {
                let ids = if self.selection.is_empty() { self.top_frames() } else { self.selection.clone() };
                if ids.is_empty() {
                    self.error("Nothing to export: add a frame".into());
                    return Task::none();
                }
                let bytes = match jd_vector_render::export_pdf(self.doc(), &ids) {
                    Ok(b) => b,
                    Err(e) => {
                        self.error(e);
                        return Task::none();
                    }
                };
                let name = format!("{}.pdf", self.path.as_ref().and_then(|p| p.file_stem()).map_or("Untitled".into(), |n| n.to_string_lossy().into_owned()));
                return Task::perform(rfd::AsyncFileDialog::new().set_file_name(name).save_file(), move |f| Message::Exported(f.map(|f| f.path().to_path_buf()), bytes));
            }
            Message::AddLibrary => {
                return Task::perform(
                    rfd::AsyncFileDialog::new().add_filter("Blobr document", &[file::EXTENSION]).set_title("Add a library").pick_file(),
                    |f| Message::LibraryPicked(f.map(|f| f.path().to_path_buf())),
                );
            }
            Message::LibraryPicked(Some(path)) => {
                // Kept in the document, so it comes back when the file is opened again.
                let p = path.display().to_string();
                if !self.doc().libraries().contains(&p) {
                    let mut list = self.doc().libraries().to_vec();
                    list.push(p);
                    self.run("Add library", &[Op::SetLibraries { paths: list }]);
                }
                self.add_library(path);
            }
            Message::LibraryPicked(None) => {}
            Message::RemoveLibrary(i) => {
                if i < self.libraries.len() {
                    let gone = self.libraries.remove(i).path.display().to_string();
                    let list: Vec<String> = self.doc().libraries().iter().filter(|p| **p != gone).cloned().collect();
                    self.run("Remove library", &[Op::SetLibraries { paths: list }]);
                }
            }
            Message::CheckLibraries => {
                self.check_libraries();
                self.find_plugins();
            }
            Message::InsertLibraryComponent(i, id) => self.insert_library_component(i, id),
            Message::UseFillStyle(style) => self.per_node("Fill style", |n| {
                let mut refs = n.props.styles.clone();
                refs.fill = style;
                Some(Patch { styles: Some(refs), ..Patch::default() })
            }),
            Message::UseTextStyle(style) => self.per_node("Text style", |n| {
                if !matches!(n.kind, NodeKind::Text { .. }) {
                    return None;
                }
                let mut refs = n.props.styles.clone();
                refs.text = style;
                Some(Patch { styles: Some(refs), ..Patch::default() })
            }),
            Message::CreateFillStyle => {
                let Some(n) = self.selection.first().and_then(|&id| self.doc().node(id)) else { return Task::none() };
                let count = self.doc().tokens().styles.len() + 1;
                let op = Op::CreateStyle { name: format!("Color {count}"), style: StyleKind::Paint { paints: n.props.fills.clone() }, key: Some("s".into()) };
                // Styles are referenced by id, known only once created: two batches, one step.
                if let Some(done) = self.run("Create style", &[op])
                    && let Some(sid) = done.id("s")
                {
                    let _ = self.handle(Message::UseFillStyle(Some(sid)));
                    self.ed.history.merge_last();
                }
            }
            Message::CreateTextStyle => {
                let Some(NodeKind::Text { text }) = self.selection.first().and_then(|&id| self.doc().node(id)).map(|n| &n.kind) else { return Task::none() };
                let count = self.doc().tokens().styles.len() + 1;
                let op = Op::CreateStyle { name: format!("Text {count}"), style: StyleKind::Text { text: text.style.clone() }, key: Some("s".into()) };
                if let Some(done) = self.run("Create style", &[op])
                    && let Some(sid) = done.id("s")
                {
                    let _ = self.handle(Message::UseTextStyle(Some(sid)));
                    self.ed.history.merge_last();
                }
            }
            Message::SetMode(collection, mode) => self.per_node("Variable mode", |n| {
                n.kind.is_frame_like().then(|| Patch { modes: Some([(collection, mode.clone())].into()), ..Patch::default() })
            }),
            Message::AssetFilter(f) => self.asset_filter = f,
            Message::InsertComponent(c) => self.insert_component(c),
            Message::CombineVariants => self.combine_variants(),
            Message::SwapComponent(c) => self.patch_selection("Swap instance", Patch { component: Some(c), ..Patch::default() }),
            Message::AddProperty(kind) => self.add_property(kind),
            Message::RemoveProperty(name) => self.edit_properties("Remove property", |props| {
                props.remove(&name);
            }),
            Message::SetPropertyDefault(name, v) => self.edit_properties("Property default", move |props| {
                if let Some(d) = props.get_mut(&name) {
                    match (d, &v) {
                        (PropDef::Text { default }, PropValue::Text(t)) => *default = t.clone(),
                        (PropDef::Boolean { default }, PropValue::Bool(b)) => *default = *b,
                        (PropDef::InstanceSwap { default }, PropValue::Node(n)) => *default = *n,
                        _ => {}
                    }
                }
            }),
            Message::LinkProperty(link, prop) => {
                self.per_node("Link property", |n| {
                    let mut refs = n.props.refs.clone();
                    match link {
                        PropLink::Text => refs.text = prop.clone(),
                        PropLink::Visible => refs.visible = prop.clone(),
                        PropLink::Swap => refs.swap = prop.clone(),
                    }
                    Some(Patch { refs: Some(refs), ..Patch::default() })
                });
            }
            Message::Boolean(op) => {
                // A live boolean group, editable afterwards (Flatten makes it one vector).
                let ops = boolean::boolean_group(self.doc(), &self.selection, op);
                self.replace_with("result", op.name(), ops);
            }
            Message::OutlineStroke => match self.selection[..] {
                [id] => {
                    let ops = boolean::outline_stroke(self.doc(), id);
                    self.replace_with("result", "Outline stroke", ops);
                }
                _ => self.error("Select one layer to outline its stroke".into()),
            },
            Message::SetBoolOp(op) => {
                let ops: Vec<Op> = self
                    .selection
                    .iter()
                    .filter(|&&id| matches!(self.doc().node(id).map(|n| &n.kind), Some(NodeKind::Boolean { .. })))
                    .map(|&id| Op::set(id, Patch { bool_op: Some(op), name: Some(op.name().into()), ..Patch::default() }))
                    .collect();
                self.run(op.name(), &ops);
            }
            Message::FramePreset(i) => {
                let Some(&(name, w, h)) = FRAME_PRESETS.get(i) else { return Task::none() };
                let c = self.camera.to_page(Point::new(self.viewport.width / 2.0, self.viewport.height / 2.0));
                let spec = NodeSpec::frame(name, w, h).at((c.x - w / 2.0).round(), (c.y - h / 2.0).round());
                if let Some(done) = self.run(&format!("Add {name}"), &[Op::create(self.page, spec)]) {
                    self.select(done.created[0], false);
                    self.tool = Tool::Move;
                    self.zoom_fit(true);
                }
            }
            Message::CommentOpen(id) => {
                self.comment_open = id;
                self.comment_new = None;
                self.comment_draft.clear();
            }
            Message::CommentDraft(t) => self.comment_draft = t,
            Message::CommentSubmit => {
                let text = self.comment_draft.trim().to_owned();
                if text.is_empty() {
                    return Task::none();
                }
                if let Some(at) = self.comment_new.take() {
                    let op = Op::AddComment { page: self.page.into(), x: at.x.round(), y: at.y.round(), text, key: None };
                    if let Some(done) = self.run("Add comment", &[op]) {
                        self.comment_open = done.created.first().copied();
                        self.tool = Tool::Move;
                    }
                } else if let Some(id) = self.comment_open {
                    let op = Op::SetComment { id: id.into(), text: None, x: None, y: None, reply: Some(text), resolved: None };
                    self.run("Reply", &[op]);
                }
                self.comment_draft.clear();
            }
            Message::CommentResolve(id, resolved) => {
                let op = Op::SetComment { id: id.into(), text: None, x: None, y: None, reply: None, resolved: Some(resolved) };
                self.run(if resolved { "Resolve comment" } else { "Reopen comment" }, &[op]);
                if resolved && !self.show_resolved {
                    self.comment_open = None;
                }
            }
            Message::CommentDelete(id) => {
                self.run("Delete comment", &[Op::DeleteComment { id: id.into() }]);
                self.comment_open = None;
            }
            Message::ShowResolved(on) => self.show_resolved = on,
            Message::SetFlow(on) => {
                let flow = on.then(|| {
                    let used: Vec<String> = self.top_frames().iter().filter_map(|&f| self.doc().node(f)?.props.flow.clone()).collect();
                    (1..).map(|i| format!("Flow {i}")).find(|n| !used.contains(n)).expect("endless")
                });
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::set(id, Patch { flow: Some(flow.clone()), ..Patch::default() })).collect();
                self.run(if on { "Add flow" } else { "Remove flow" }, &ops);
            }
            Message::SetScrollFixed(on) => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::set(id, Patch { scroll_fixed: Some(on), ..Patch::default() })).collect();
                self.run(if on { "Fix position" } else { "Scroll with frame" }, &ops);
            }
            Message::SetOverflow(o) => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::set(id, Patch { overflow: Some(o), ..Patch::default() })).collect();
                self.run("Overflow scrolling", &ops);
            }
            Message::PresentScroll(delta) => self.present_scroll(delta),
            Message::Flatten => {
                let ops = boolean::flatten(self.doc(), &self.selection);
                self.replace_with("result", "Flatten", ops);
            }
            Message::Align(to) => {
                let ops = arrange::align(self.doc(), &self.selection, to);
                self.run("Align", &ops);
            }
            Message::Distribute(horizontal) => {
                let ops = arrange::distribute(self.doc(), &self.selection, horizontal);
                if ops.is_empty() && self.selection.len() < 3 {
                    self.error("Distribute needs three or more layers".into());
                }
                self.run("Distribute", &ops);
            }
            Message::Group => self.group(false),
            Message::FrameSelection => self.group(true),
            Message::Ungroup => match arrange::ungroup(self.doc(), &self.selection) {
                Ok((ops, freed)) => {
                    if self.run("Ungroup", &ops).is_some() {
                        self.selection = freed;
                    }
                }
                Err(e) => self.error(e),
            },
            Message::Reorder(order) => {
                let ops = arrange::reorder(self.doc(), &self.selection, order);
                self.run("Reorder", &ops);
            }
            Message::LayerPress(id) => {
                if self.renaming.as_ref().is_some_and(|(r, _)| *r != id) {
                    self.commit_rename();
                }
                if self.modifiers.shift() || self.modifiers.command() {
                    self.select(id, true);
                } else if !self.selection.contains(&id) {
                    self.select(id, false);
                }
                self.layer_drag = Some(LayerDrag { id, target: None });
            }
            Message::LayerHover(target, y) => self.layer_hover(target, y),
            Message::LayerRelease => {
                if let Some(LayerDrag { id, target: Some((t, drop)) }) = self.layer_drag.take() {
                    self.drop_layer(id, t, drop);
                } else if let Some(LayerDrag { id, target: None }) = self.layer_drag.take()
                    && !self.modifiers.shift()
                    && !self.modifiers.command()
                {
                    // A plain click on an already-selected layer selects just it.
                    self.select(id, false);
                }
            }
            Message::StartRename(id) => {
                let name = self.doc().node(id).map(|n| n.name.clone()).unwrap_or_default();
                self.layer_drag = None;
                self.renaming = Some((id, name));
                return Task::batch([operation::focus(RENAME_INPUT), operation::select_all(RENAME_INPUT)]);
            }
            Message::RenameInput(s) => {
                if let Some((_, name)) = &mut self.renaming {
                    *name = s;
                }
            }
            Message::RenameSubmit => self.commit_rename(),
            Message::Key(e) => return self.on_key(e),
            Message::ScaleFactor(s) => self.scale_factor = s.max(0.5),
            Message::Viewport(size) => {
                self.viewport = size;
                if std::mem::take(&mut self.fit_pending) {
                    self.zoom_fit(false);
                }
            }
            Message::Tool(t) => {
                if t != Tool::Pen {
                    self.finish_pen(false);
                }
                self.vector_edit = None;
                self.tool = t;
                self.drag = None;
            }
            Message::CanvasPress { at, button } => return self.press(at, button),
            Message::EditText(id) => return self.start_text_edit(id),
            Message::TextAction(action) => {
                if let Some((_, content)) = &mut self.text_edit {
                    content.perform(action);
                }
            }
            Message::EndTextEdit => self.commit_text(),
            Message::CanvasMove(at) => self.drag_to(at),
            Message::CanvasRelease(at) => return self.release(at),
            Message::CanvasScroll { delta, at } => self.scroll(delta, at),
            Message::SelectPage(p) => {
                if p != self.page {
                    self.page = p;
                    self.selection.clear();
                    self.zoom_fit(false);
                }
            }
            Message::AddPage => {
                let n = self.doc().pages().len() + 1;
                let ops = [Op::CreatePage { name: format!("Page {n}"), key: None, index: None }];
                if let Some(done) = self.run("Add page", &ops) {
                    self.page = done.created[0];
                    self.selection.clear();
                }
            }
            Message::ToggleExpand(id) => {
                if !self.expanded.remove(&id) {
                    self.expanded.insert(id);
                }
            }
            Message::ToggleVisible(id) => {
                let v = self.doc().node(id).is_some_and(|n| n.props.visible);
                self.run("Show/hide", &[Op::set(id, Patch { visible: Some(!v), ..Patch::default() })]);
            }
            Message::ToggleLock(id) => {
                let l = self.doc().node(id).is_some_and(|n| n.props.locked);
                self.run("Lock/unlock", &[Op::set(id, Patch { locked: Some(!l), ..Patch::default() })]);
            }
            Message::FieldInput(f, s) => {
                self.drafts.insert(f, s);
            }
            Message::FieldSubmit(f) => self.submit(f),
            Message::SetSizing { horizontal, sizing } => {
                let patch = if horizontal { Patch { sizing_h: Some(sizing), ..Patch::default() } } else { Patch { sizing_v: Some(sizing), ..Patch::default() } };
                self.patch_selection("Change sizing", patch);
            }
            Message::ToggleAutoLayout => self.toggle_auto_layout(),
            Message::SetDirection(d) => {
                let ops: Vec<Op> = self
                    .selection
                    .iter()
                    .filter_map(|&id| {
                        let l = self.doc().node(id)?.props.layout.clone()?;
                        Some(Op::set(id, Patch { layout: Some(Some(AutoLayout { direction: d, ..l })), ..Patch::default() }))
                    })
                    .collect();
                self.run("Auto layout direction", &ops);
            }
            Message::AddFill => self.edit_paints(true, |p| p.push(Paint::hex("#D9D9D9"))),
            Message::RemoveFill(i) => self.edit_paints(true, |p| {
                if i < p.len() {
                    p.remove(i);
                }
            }),
            Message::AddStroke => self.edit_paints(false, |p| p.push(Paint::hex("#000000"))),
            Message::RemoveStroke(i) => self.edit_paints(false, |p| {
                if i < p.len() {
                    p.remove(i);
                }
            }),
            Message::SetBool(name, b) => {
                self.patch_selection("Set property", Patch { values: Some([(name, PropValue::Bool(b))].into()), ..Patch::default() })
            }
            Message::SetVariant(name, v) => {
                self.patch_selection("Switch variant", Patch { values: Some([(name, PropValue::Text(v))].into()), ..Patch::default() })
            }
            Message::Undo => {
                if let Some(label) = self.ed.undo() {
                    self.after_history(format!("Undid {label}"));
                }
            }
            Message::Redo => {
                if let Some(label) = self.ed.redo() {
                    self.after_history(format!("Redid {label}"));
                }
            }
            Message::Delete => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::Delete { id: id.into() }).collect();
                if !ops.is_empty() && self.run("Delete", &ops).is_some() {
                    self.selection.clear();
                }
            }
            Message::Duplicate => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::Duplicate { id: id.into(), key: Some(id.to_string()) }).collect();
                if let Some(done) = self.run("Duplicate", &ops) {
                    self.selection = self.selection.iter().filter_map(|id| done.id(&id.to_string())).collect();
                }
            }
            Message::SelectAll => {
                let scope = self.selection.first().and_then(|&s| self.doc().parent(s)).unwrap_or(self.page);
                self.selection = self.doc().children(scope).to_vec();
            }
            Message::Deselect => self.selection.clear(),
            Message::CreateComponent => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::MakeComponent { id: id.into() }).collect();
                self.run("Create component", &ops);
            }
            Message::Detach => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::Detach { id: id.into() }).collect();
                self.run("Detach instance", &ops);
            }
            Message::ResetOverrides => {
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::ResetOverrides { id: id.into() }).collect();
                self.run("Reset overrides", &ops);
            }
            Message::ZoomIn => self.zoom_at(2.0, None),
            Message::ZoomOut => self.zoom_at(0.5, None),
            Message::ZoomFit => self.zoom_fit(false),
            Message::ZoomSelection => self.zoom_fit(true),
            Message::Zoom100 => self.zoom_at(1.0 / self.camera.zoom, None),
            Message::New => self.open_tab(Document::new(), None),
            Message::Open => {
                return Task::perform(
                    rfd::AsyncFileDialog::new().add_filter("Blobr document", &[file::EXTENSION]).pick_file(),
                    |f| Message::Opened(f.map(|f| f.path().to_path_buf())),
                );
            }
            Message::Opened(Some(path)) => self.open_path(path),
            Message::TabSelect(i) => self.switch_tab(i),
            Message::TabClose(i) => {
                self.switch_tab(i);
                return self.guard(After::CloseTab);
            }
            Message::TabCycle(forward) => {
                let n = self.tabs.len();
                self.switch_tab(if forward { (self.active + 1) % n } else { (self.active + n - 1) % n });
            }
            Message::OpenRecent(i) => {
                if let Some(path) = self.recent.get(i).cloned() {
                    self.open_path(path);
                }
            }
            Message::ClearRecent => {
                self.set_recent(Vec::new());
                crate::recent::save(&self.recent);
            }
            Message::SavedAs(None) => self.after_save = None,
            Message::Opened(None) | Message::Exported(None, _) => {}
            Message::Save => match self.path.clone() {
                Some(path) => self.save_to(path),
                None => return self.handle(Message::SaveAs),
            },
            Message::SaveAs => {
                let name = self.path.as_ref().and_then(|p| p.file_name()).map_or("Untitled.jdb".into(), |n| n.to_string_lossy().into_owned());
                return Task::perform(
                    rfd::AsyncFileDialog::new().add_filter("Blobr document", &[file::EXTENSION]).set_file_name(name).save_file(),
                    |f| Message::SavedAs(f.map(|f| f.path().to_path_buf())),
                );
            }
            Message::SavedAs(Some(mut path)) => {
                if path.extension().is_none() {
                    path.set_extension(file::EXTENSION);
                }
                self.save_to(path);
                if let Some(a) = self.after_save.take()
                    && !self.ed.history.is_dirty()
                {
                    return self.proceed(a);
                }
            }
            Message::Export(format) => {
                let target = self.selection.first().copied().unwrap_or(self.page);
                let bytes = match format {
                    ExportFormat::Png => render_png(self.doc(), target, RenderOptions { scale: 2.0, ..RenderOptions::default() }),
                    ExportFormat::Svg => export_svg(self.doc(), target).map(String::into_bytes).ok_or_else(|| "nothing to export".to_string()),
                };
                let bytes = match bytes {
                    Ok(b) => b,
                    Err(e) => {
                        self.error(e);
                        return Task::none();
                    }
                };
                let name = format!("{}.{}", self.doc().node(target).map_or("Export".into(), |n| n.name.clone()), format.extension());
                return Task::perform(rfd::AsyncFileDialog::new().set_file_name(name).save_file(), move |f| {
                    Message::Exported(f.map(|f| f.path().to_path_buf()), bytes)
                });
            }
            Message::Exported(Some(path), bytes) => match write_file(&path, &bytes) {
                Ok(()) => self.info(format!("Exported {}", path.display())),
                Err(e) => self.error(format!("Couldn't export {}: {e}", path.display())),
            },
        }
        Task::none()
    }

    fn on_key(&mut self, event: keyboard::Event) -> Task<Message> {
        match event {
            keyboard::Event::ModifiersChanged(m) => {
                self.modifiers = m;
                return Task::none();
            }
            keyboard::Event::KeyReleased { key: Key::Named(Named::Space), .. } => {
                self.space_held = false;
                return Task::none();
            }
            keyboard::Event::KeyPressed { .. } => {}
            _ => return Task::none(),
        }
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else { return Task::none() };
        if self.present.is_some() {
            return match key.as_ref() {
                Key::Named(Named::Escape) => self.handle(Message::StopPresenting),
                Key::Named(Named::ArrowRight | Named::Space) => self.handle(Message::PresentStep(1)),
                Key::Named(Named::ArrowLeft) => self.handle(Message::PresentStep(-1)),
                _ => Task::none(),
            };
        }
        if matches!(key.as_ref(), Key::Named(Named::Escape)) && (self.comment_new.is_some() || self.comment_open.is_some()) {
            self.comment_new = None;
            self.comment_open = None;
            return Task::none();
        }
        if matches!(key.as_ref(), Key::Named(Named::Escape | Named::Enter)) {
            if self.pen.is_some() {
                self.finish_pen(false);
                return Task::none();
            }
            if self.vector_edit.take().is_some() {
                return Task::none();
            }
        }
        if let Some(VectorEdit { id, selected: Some((s, i)) }) = self.vector_edit
            && matches!(key.as_ref(), Key::Named(Named::Delete | Named::Backspace))
        {
            let path = match self.doc().node(id).map(|n| &n.kind) {
                Some(NodeKind::Vector { path }) => pen::without(path, s, i),
                _ => return Task::none(),
            };
            self.vector_edit = Some(VectorEdit { id, selected: None });
            match path {
                Some(path) => {
                    let patch = Patch { path: Some(path), ..Patch::default() };
                    let refit = self.doc().node(id).map(|n| {
                        let mut n = n.clone();
                        if let NodeKind::Vector { path } = &mut n.kind {
                            *path = patch.path.clone().expect("set");
                        }
                        pen::refit(&n)
                    });
                    let mut ops = vec![Op::set(id, patch)];
                    ops.extend(refit.flatten().map(|p| Op::set(id, p)));
                    self.run("Delete point", &ops);
                }
                None => {
                    self.vector_edit = None;
                    self.run("Delete", &[Op::Delete { id: id.into() }]);
                }
            }
            return Task::none();
        }
        if matches!(key.as_ref(), Key::Named(Named::Escape)) {
            if self.text_edit.is_some() {
                self.commit_text();
                return Task::none();
            }
            if self.chrome.open_menu.is_some() {
                self.chrome.open_menu = None;
                return Task::none();
            }
            if self.confirm.take().is_some() || self.renaming.take().is_some() {
                return Task::none();
            }
            if self.dropdown.take().is_some() || self.search.take().is_some() {
                return Task::none();
            }
            if std::mem::take(&mut self.prefs_open)
                || std::mem::take(&mut self.shortcuts_open)
                || std::mem::take(&mut self.about_open)
                || std::mem::take(&mut self.text_styles_open)
            {
                return Task::none();
            }
        }
        if self.confirm.is_some() || self.prefs_open || self.shortcuts_open || self.about_open || self.text_styles_open {
            return Task::none();
        }
        let (cmd, shift, alt) = (modifiers.command(), modifiers.shift(), modifiers.alt());
        let plain = !cmd && !alt;
        let nudge = if shift { 10.0 * self.prefs.nudge } else { self.prefs.nudge };
        let message = match key.as_ref() {
            Key::Named(Named::Space) if plain => {
                self.space_held = true;
                None
            }
            Key::Named(Named::F11) => Some(Message::Chrome(chrome::Event::ToggleFullscreen)),
            Key::Named(Named::Tab) if cmd => Some(Message::TabCycle(!self.modifiers.shift())),
            Key::Named(Named::Escape) => {
                // Up one level, like Figma.
                let parent = self.selection.first().and_then(|&s| self.doc().parent(s)).filter(|&p| p != self.page);
                self.selection = parent.into_iter().collect();
                None
            }
            Key::Named(Named::Enter) if cmd && alt && self.modifiers.shift() => Some(Message::PresentInWindow(None)),
            Key::Named(Named::Enter) if cmd && alt => Some(Message::Present(None)),
            Key::Named(Named::Enter) if plain => match self.selection[..] {
                [one] if self.is_text(one) => Some(Message::EditText(one)),
                [one] if self.is_vector(one) => {
                    self.vector_edit = Some(VectorEdit { id: one, selected: None });
                    None
                }
                // Enter goes into a frame, like Figma.
                [one] => {
                    let kids = self.doc().children(one).to_vec();
                    if !kids.is_empty() {
                        self.selection = kids;
                    }
                    None
                }
                _ => None,
            },
            Key::Named(Named::Delete | Named::Backspace) if plain => Some(Message::Delete),
            Key::Named(Named::ArrowLeft) if plain => return self.nudge(-nudge, 0.0),
            Key::Named(Named::ArrowRight) if plain => return self.nudge(nudge, 0.0),
            Key::Named(Named::ArrowUp) if plain => return self.nudge(0.0, -nudge),
            Key::Named(Named::ArrowDown) if plain => return self.nudge(0.0, nudge),
            Key::Character(c) => {
                let c = c.to_lowercase();
                match (c.as_str(), cmd, shift, alt) {
                    ("z", true, false, false) => Some(Message::Undo),
                    ("z", true, true, false) | ("y", true, false, false) => Some(Message::Redo),
                    ("d", true, false, false) => Some(Message::Duplicate),
                    ("c", true, false, false) => Some(Message::Copy),
                    ("x", true, false, false) => Some(Message::Cut),
                    ("v", true, false, false) => Some(Message::Paste),
                    ("c", true, true, false) => Some(Message::CopyAsPng),
                    ("a", false, false, true) => Some(Message::Align(Align::Left)),
                    ("h", false, false, true) => Some(Message::Align(Align::Center)),
                    ("d", false, false, true) => Some(Message::Align(Align::Right)),
                    ("w", false, false, true) => Some(Message::Align(Align::Top)),
                    ("v", false, false, true) => Some(Message::Align(Align::Middle)),
                    ("s", false, false, true) => Some(Message::Align(Align::Bottom)),
                    ("h", false, true, true) => Some(Message::Distribute(true)),
                    ("v", false, true, true) => Some(Message::Distribute(false)),
                    ("e", true, false, false) => Some(Message::Flatten),
                    ("g", true, false, false) => Some(Message::Group),
                    ("g", true, false, true) => Some(Message::FrameSelection),
                    ("g", true, true, false) => Some(Message::Ungroup),
                    ("]", true, false, false) => Some(Message::Reorder(Order::Front)),
                    ("[", true, false, false) => Some(Message::Reorder(Order::Back)),
                    ("]" | "}", true, true, false) => Some(Message::Reorder(Order::Forward)),
                    ("[" | "{", true, true, false) => Some(Message::Reorder(Order::Backward)),
                    ("r", true, false, false) => self.selection.first().map(|&id| Message::StartRename(id)),
                    ("a", true, false, false) => Some(Message::SelectAll),
                    ("a", true, true, false) => Some(Message::Deselect),
                    ("q", true, false, false) => Some(Message::Quit),
                    ("s", true, false, false) => Some(Message::Save),
                    ("s", true, true, false) => Some(Message::SaveAs),
                    ("o", true, false, false) => Some(Message::Open),
                    ("w", true, false, false) => Some(Message::TabClose(self.active)),
                    ("n", true, false, false) => Some(Message::New),
                    ("f", true, false, false) => Some(Message::Search(true)),
                    ("\\", true, false, false) => Some(Message::TogglePanels),
                    (",", true, false, false) => Some(Message::ShowPrefs(true)),
                    ("?" | "/", true, true, false) => Some(Message::ShowShortcuts(true)),
                    ("e", true, true, false) => Some(Message::Export(ExportFormat::Png)),
                    ("o", true, true, false) => Some(Message::OutlineStroke),
                    ("k", true, false, true) => Some(Message::CreateComponent),
                    ("i", false, false, true) => Some(Message::LeftTab(1)),
                    ("l", false, false, true) => Some(Message::LeftTab(0)),
                    ("b", true, false, true) => Some(Message::Detach),
                    ("a", false, true, false) => Some(Message::ToggleAutoLayout),
                    ("b", true, false, false) => Some(Message::ToggleText(TextFlag::Bold)),
                    ("i", true, false, false) => Some(Message::ToggleText(TextFlag::Italic)),
                    ("u", true, false, false) => Some(Message::ToggleText(TextFlag::Underline)),
                    ("r", false, true, false) => Some(Message::ToggleRulers),
                    ("t", false, false, true) => Some(Message::Anim(crate::timeline::Anim::Toggle)),
                    // Shift+' is " on US keyboards.
                    ("'" | "\"", false, true, false) => Some(Message::TogglePixelGrid),
                    ("=" | "+", true, _, false) => Some(Message::ZoomIn),
                    ("-", true, _, false) => Some(Message::ZoomOut),
                    ("0", false, true, false) | (")", false, true, false) => Some(Message::Zoom100),
                    ("1", false, true, false) | ("!", false, true, false) => Some(Message::ZoomFit),
                    ("2", false, true, false) | ("@", false, true, false) => Some(Message::ZoomSelection),
                    (k, false, false, false) => Tool::from_key(k).map(Message::Tool),
                    _ => None,
                }
            }
            _ => None,
        };
        message.map_or_else(Task::none, |m| self.handle(m))
    }

    // ----- Document changes -------------------------------------------------------------

    /// Applies ops as one undo step. Errors go to the status bar.
    pub fn run(&mut self, label: &str, ops: &[Op]) -> Option<jd_vector::Applied> {
        if ops.is_empty() {
            return None;
        }
        let ops = self.autokey(ops);
        match self.ed.apply(label, &ops, &CosmicMeasure) {
            Ok(done) => {
                self.after_change();
                self.status = Status::default();
                Some(done)
            }
            Err(e) => {
                self.error(e.to_string());
                None
            }
        }
    }

    /// Applies ops as part of a drag: the whole drag is one undo step.
    fn run_gesture(&mut self, label: &str, ops: &[Op]) {
        let ops = self.autokey(ops);
        match self.ed.apply_gesture(label, "drag", &ops, &CosmicMeasure) {
            Ok(_) => self.after_change(),
            Err(e) => self.error(e.to_string()),
        }
    }

    fn after_change(&mut self) {
        self.version += 1;
        self.repose();
        let doc = &self.ed.doc;
        self.selection.retain(|&id| doc.contains(id));
        if !doc.contains(self.page) {
            self.page = doc.pages()[0];
        }
        if self.hover.is_some_and(|h| !doc.contains(h)) {
            self.hover = None;
        }
        // An agent (or undo) can remove what these point at.
        if self.vector_edit.as_ref().is_some_and(|v| !doc.contains(v.id)) {
            self.vector_edit = None;
        }
        if self.renaming.as_ref().is_some_and(|(id, _)| !doc.contains(*id)) {
            self.renaming = None;
        }
        if self.text_edit.as_ref().is_some_and(|(id, _)| !doc.contains(*id)) {
            self.text_edit = None;
        }
    }

    fn after_history(&mut self, msg: String) {
        self.after_change();
        if self.libraries.len() != self.doc().libraries().len() {
            self.sync_libraries();
        }
        self.drafts.clear();
        self.info(msg);
    }

    pub(crate) fn info(&mut self, text: String) {
        self.status = Status { text, error: false };
    }

    pub(crate) fn error(&mut self, text: String) {
        self.status = Status { text, error: true };
    }

    fn patch_selection(&mut self, label: &str, patch: Patch) {
        let ops: Vec<Op> = self.selection.iter().map(|&id| Op::set(id, patch.clone())).collect();
        self.run(label, &ops);
    }

    fn edit_paints(&mut self, fills: bool, f: impl Fn(&mut Vec<Paint>)) {
        let ops: Vec<Op> = self
            .selection
            .iter()
            .filter_map(|&id| {
                let p = &self.doc().node(id)?.props;
                let mut list = if fills { p.fills.clone() } else { p.strokes.clone() };
                f(&mut list);
                Some(Op::set(id, if fills { Patch { fills: Some(list), ..Patch::default() } } else { Patch { strokes: Some(list), ..Patch::default() } }))
            })
            .collect();
        self.run(if fills { "Change fill" } else { "Change stroke" }, &ops);
    }

    fn toggle_auto_layout(&mut self) {
        let ops: Vec<Op> = self
            .selection
            .iter()
            .filter_map(|&id| {
                let n = self.doc().node(id)?;
                if !n.kind.is_frame_like() {
                    return None;
                }
                Some(Op::set(
                    id,
                    match n.props.layout {
                        Some(_) => Patch { layout: Some(None), ..Patch::default() },
                        None => Patch {
                            layout: Some(Some(AutoLayout { gap: 10.0, padding: Padding::all(10.0), ..AutoLayout::default() })),
                            sizing_h: Some(Sizing::Hug),
                            sizing_v: Some(Sizing::Hug),
                            ..Patch::default()
                        },
                    },
                ))
            })
            .collect();
        if ops.is_empty() {
            self.error("Auto layout needs a frame, component or instance selected".into());
        } else {
            self.run("Auto layout", &ops);
        }
    }

    fn nudge(&mut self, dx: f64, dy: f64) -> Task<Message> {
        let ops: Vec<Op> = self
            .selection
            .iter()
            .filter_map(|&id| {
                let p = &self.doc().node(id)?.props;
                Some(Op::set(id, Patch { x: Some(p.x + dx), y: Some(p.y + dy), ..Patch::default() }))
            })
            .collect();
        self.run("Nudge", &ops);
        Task::none()
    }

    /// Applies a typed Design-panel value to the selection.
    fn submit(&mut self, f: Field) {
        let Some(input) = self.drafts.remove(&f) else { return };
        let input = input.trim().to_owned();
        let num = || input.trim_end_matches(['%', '°']).parse::<f64>().ok();
        // Variables and styles don't need a selection.
        match &f {
            Field::VarName(id) => {
                if !input.is_empty() {
                    self.run("Rename variable", &[Op::SetVariable { id: (*id).into(), name: Some(input), mode: None, value: None }]);
                }
                return;
            }
            Field::VarValue(id, mode) => {
                let doc = self.doc();
                let Some(var) = doc.tokens().variables.get(id) else { return };
                let current = var.values.values().next().cloned();
                let value = match current {
                    Some(VarValue::Color(_)) => Rgba::from_hex(&input).map(VarValue::Color),
                    Some(VarValue::Number(_)) => num().map(VarValue::Number),
                    Some(VarValue::Bool(_)) => input.parse().ok().map(VarValue::Bool),
                    // An alias can be replaced by a plain value of the same text.
                    _ => Some(VarValue::Text(input.clone())),
                };
                match value {
                    Some(v) => {
                        self.run("Set variable", &[Op::SetVariable { id: (*id).into(), name: None, mode: Some(mode.clone()), value: Some(v) }]);
                    }
                    None => self.error(format!("{input:?} isn't a valid value")),
                }
                return;
            }
            Field::StyleName(id) => {
                if !input.is_empty() {
                    self.run("Rename style", &[Op::SetStyle { id: (*id).into(), name: Some(input), style: None }]);
                }
                return;
            }
            _ => {}
        }
        let Some(&first) = self.selection.first() else {
            if f == Field::PageBackground
                && let Some(c) = Rgba::from_hex(&input)
            {
                self.run("Page background", &[Op::set(self.page, Patch { background: Some(c), ..Patch::default() })]);
            }
            return;
        };
        if !self.doc().contains(first) {
            return;
        }
        let bad = |app: &mut Self| app.error(format!("{input:?} isn't a valid value"));
        let patch = match &f {
            Field::Name => Patch { name: Some(input.clone()), ..Patch::default() },
            Field::X => match num() {
                Some(v) => Patch { x: Some(v), ..Patch::default() },
                None => return bad(self),
            },
            Field::Y => match num() {
                Some(v) => Patch { y: Some(v), ..Patch::default() },
                None => return bad(self),
            },
            Field::W | Field::H => {
                let Some(v) = num().filter(|v| *v >= 0.0) else { return bad(self) };
                let ops: Vec<Op> = self
                    .selection
                    .iter()
                    .filter_map(|&id| {
                        let p = &self.doc().node(id)?.props;
                        let (w, h) = if f == Field::W { (v, p.height) } else { (p.width, v) };
                        Some(Op::Resize { id: id.into(), width: w, height: h })
                    })
                    .collect();
                self.run("Resize", &ops);
                return;
            }
            Field::Rotation => match num() {
                Some(v) => Patch { rotation: Some(v), ..Patch::default() },
                None => return bad(self),
            },
            Field::Radius => match num().filter(|v| *v >= 0.0) {
                Some(v) => Patch { corner: Some(jd_vector::CornerRadii::all(v)), ..Patch::default() },
                None => return bad(self),
            },
            Field::Opacity => match num() {
                Some(v) => Patch { opacity: Some((v / 100.0).clamp(0.0, 1.0) as f32), ..Patch::default() },
                None => return bad(self),
            },
            Field::Gap | Field::PadH | Field::PadV => {
                let Some(v) = num() else { return bad(self) };
                return self.per_node("Auto layout", |n| {
                    let mut l = n.props.layout.clone()?;
                    match f {
                        Field::Gap => l.gap = v,
                        Field::PadH => (l.padding.left, l.padding.right) = (v, v),
                        _ => (l.padding.top, l.padding.bottom) = (v, v),
                    }
                    Some(Patch { layout: Some(Some(l)), ..Patch::default() })
                });
            }
            Field::Text => Patch { text: Some(input.replace("\\n", "\n")), ..Patch::default() },
            Field::FontSize | Field::FontStyle => {
                let size = num().filter(|v| *v > 0.0);
                if f == Field::FontSize && size.is_none() {
                    return bad(self);
                }
                return self.per_node("Text style", |n| {
                    let NodeKind::Text { text } = &n.kind else { return None };
                    let mut style = text.style.clone();
                    match size {
                        Some(v) if f == Field::FontSize => style.size = v as f32,
                        _ => style.style = input.clone(),
                    }
                    Some(Patch { text_style: Some(style), ..Patch::default() })
                });
            }
            Field::Fill(i) | Field::Stroke(i) => {
                let Some(c) = Rgba::from_hex(&input) else { return bad(self) };
                let fills = matches!(f, Field::Fill(_));
                let i = *i;
                self.edit_paints(fills, move |list| {
                    if let Some(p) = list.get_mut(i) {
                        p.kind = PaintKind::Solid { color: c };
                    }
                });
                return;
            }
            Field::FlowName => {
                let name = input.trim().to_owned();
                if name.is_empty() {
                    return bad(self);
                }
                let ops: Vec<Op> = self.selection.iter().map(|&id| Op::set(id, Patch { flow: Some(Some(name.clone())), ..Patch::default() })).collect();
                self.run("Rename flow", &ops);
                return;
            }
            Field::Reaction(i, part) => {
                let (i, part) = (*i, *part);
                let v = num();
                if part != "url" && v.is_none() {
                    return bad(self);
                }
                let url = input.clone();
                return self.edit_reactions("Edit interaction", move |r| {
                    let Some(x) = r.get_mut(i) else { return };
                    match part {
                        "delay" => {
                            if let jd_vector::Trigger::AfterDelay { seconds } = &mut x.trigger {
                                *seconds = v.unwrap_or(1.0).max(0.0) as f32;
                            }
                        }
                        "duration" => x.duration = (v.unwrap_or(300.0) / 1000.0).clamp(0.0, 10.0) as f32,
                        _ => {
                            if let jd_vector::Action::OpenUrl { url: u } = &mut x.action {
                                *u = url.clone();
                            }
                        }
                    }
                });
            }
            Field::Effect(i, part) => {
                let (i, part) = (*i, *part);
                // Shadow colours keep their alpha (#RRGGBBAA).
                let color = jd_vector::color::from_hex(&input);
                let v = num();
                if (part == "color" && color.is_none()) || (part != "color" && v.is_none()) {
                    return bad(self);
                }
                let v = v.unwrap_or(0.0) as f32;
                return self.edit_effects("Edit effect", move |e| {
                    use jd_vector::Effect as E;
                    match e.get_mut(i) {
                        Some(E::DropShadow(s) | E::InnerShadow(s)) => match part {
                            "x" => s.x = v,
                            "y" => s.y = v,
                            "blur" => s.blur = v.max(0.0),
                            "spread" => s.spread = v,
                            "color" => s.color = color.expect("checked"),
                            _ => {}
                        },
                        Some(E::LayerBlur { radius, .. } | E::BackgroundBlur { radius, .. }) if part == "radius" => *radius = v.max(0.0),
                        _ => {}
                    }
                });
            }
            Field::StrokeWeight => match num().filter(|v| *v >= 0.0) {
                Some(v) => {
                    return self.per_node("Stroke weight", |n| {
                        Some(Patch { stroke: Some(jd_vector::StrokeStyle { weight: v as f32, ..n.props.stroke.clone() }), ..Patch::default() })
                    });
                }
                None => return bad(self),
            },
            Field::Prop(name) => Patch { values: Some([(name.clone(), PropValue::Text(input.clone()))].into()), ..Patch::default() },
            Field::PropDefault(name) => return self.handle_default(name.clone(), input.clone()),
            Field::PageBackground | Field::VarName(_) | Field::VarValue(..) | Field::StyleName(_) => return,
        };
        self.patch_selection("Edit", patch);
    }

    /// A patch worked out for each selected layer (None skips it).
    fn per_node(&mut self, label: &str, f: impl Fn(&jd_vector::Node) -> Option<Patch>) {
        let ops: Vec<Op> = self.selection.iter().filter_map(|&id| Some(Op::set(id, f(self.doc().node(id)?)?))).collect();
        self.run(label, &ops);
    }

    // ----- Clipboard ---------------------------------------------------------------------

    /// Copies the selection; false if there was nothing to copy.
    fn copy(&mut self) -> bool {
        let Some(clip) = Clip::copy(self.doc(), &self.selection) else { return false };
        clipboard::put_text(clip.to_text());
        self.info(format!("Copied {} layer{}", clip.len(), if clip.len() == 1 { "" } else { "s" }));
        self.clip = Some(clip);
        true
    }

    /// The visible part of the page.
    fn view_rect(&self) -> Rect {
        let (w, h) = (self.viewport.width as f64 / self.camera.zoom, self.viewport.height as f64 / self.camera.zoom);
        Rect::from_origin_size(self.camera.origin, (w, h))
    }

    /// Where pasted layers go, Figma-style: into a selected frame (unless it's what was
    /// copied), else just above the selected layer, else on the page.
    fn paste_target(&self, sources: &[NodeId]) -> (NodeId, Option<usize>) {
        let doc = self.doc();
        let [one] = self.selection[..] else { return (self.page, None) };
        let Some(n) = doc.node(one) else { return (self.page, None) };
        let open = n.kind.is_container() && !matches!(n.kind, NodeKind::Instance { .. }) && !doc.is_inside_instance(one);
        if open && !sources.contains(&one) {
            return (one, None);
        }
        // Next to it, climbing out of instances (nothing can be added inside them).
        let mut at = one;
        while doc.is_inside_instance(at) || doc.node(doc.parent(at).unwrap_or(self.page)).is_some_and(|p| matches!(p.kind, NodeKind::Instance { .. })) {
            match doc.parent(at) {
                Some(p) if p != self.page => at = p,
                _ => break,
            }
        }
        let parent = doc.parent(at).unwrap_or(self.page);
        let index = doc.children(parent).iter().position(|&c| c == at).map(|i| i + 1);
        (parent, index)
    }

    fn paste(&mut self, clip: Clip) {
        let doc = self.doc();
        let (parent, index) = self.paste_target(&clip.sources());
        // In place when it lands where it came from (and is in view); else centred on the
        // frame it goes into, or on the view.
        let delta = match clip.bounds() {
            Some(b) => {
                let same = !clip.parents().is_empty() && clip.parents().iter().all(|&p| p == parent);
                let target = if parent == self.page { self.view_rect() } else { doc.world_bounds(parent).unwrap_or(b) };
                if same && (parent != self.page || target.intersect(b).area() > 0.0) { Vec2::ZERO } else { target.center() - b.center() }
            }
            None => Vec2::ZERO,
        };
        let to_local = doc.world_transform(parent).inverse();
        let mut ops = vec![Op::Paste { parent: parent.into(), clip: clip.clone(), index, key: Some("p".into()), offset: [0.0, 0.0] }];
        for (i, o) in clip.origins().iter().enumerate() {
            let p = to_local * (kurbo::Point::new(o[0], o[1]) + delta);
            ops.push(Op::set(format!("p{i}").as_str(), Patch { x: Some(round2(p.x)), y: Some(round2(p.y)), ..Patch::default() }));
        }
        if let Some(done) = self.run("Paste", &ops) {
            self.selection = (0..clip.len()).filter_map(|i| done.id(&format!("p{i}"))).collect();
            if let Some(&first) = self.selection.first() {
                let sel = std::mem::take(&mut self.selection);
                self.select(first, false);
                self.selection = sel;
            }
        }
    }

    /// An SVG as a frame of vector layers, in the middle of the view (or selected frame).
    fn import_svg(&mut self, data: &[u8], name: &str) {
        let (parent, index) = self.paste_target(&[]);
        let mut ops = match jd_vector_render::import_svg(data, parent.into(), name, 0.0, 0.0) {
            Ok(ops) => ops,
            Err(e) => return self.error(e),
        };
        let doc = self.doc();
        let center = if parent == self.page { self.view_rect().center() } else { doc.world_bounds(parent).map_or(self.view_rect().center(), |b| b.center()) };
        if let Some(Op::Create { node, index: at, .. }) = ops.first_mut() {
            let local = doc.world_transform(parent).inverse() * (center - kurbo::Vec2::new(node.props.width / 2.0, node.props.height / 2.0));
            node.props.x = local.x.round();
            node.props.y = local.y.round();
            *at = index;
        }
        if let Some(done) = self.run("Import SVG", &ops)
            && let Some(f) = done.id("svg")
        {
            self.select(f, false);
        }
    }

    /// Text from another app becomes a text layer in the middle of the view; SVG markup is
    /// imported as shapes.
    fn paste_text(&mut self, text: String) {
        let t = text.trim_start();
        if t.starts_with("<svg") || (t.starts_with("<?xml") && t.contains("<svg")) {
            return self.import_svg(text.as_bytes(), "SVG");
        }
        let c = self.view_rect().center();
        let spec = NodeSpec::text("Text", text.trim_end(), TextStyle { size: 16.0, ..TextStyle::default() }).at(c.x.round(), c.y.round());
        if let Some(done) = self.run("Paste text", &[Op::create(self.page, spec)]) {
            self.select(done.created[0], false);
        }
    }

    // ----- Components --------------------------------------------------------------------

    /// Every component in the document that can be placed: plain components and component
    /// sets (not the variants inside a set), with the page each is on.
    pub fn components(&self) -> Vec<(NodeId, NodeId)> {
        placeable_components(self.doc())
    }

    /// The component that `id` sits in (or is), not counting instances.
    pub fn owning_component(&self, id: NodeId) -> Option<NodeId> {
        let doc = self.doc();
        let mut cur = Some(id);
        while let Some(c) = cur {
            let n = doc.node(c)?;
            match n.kind {
                NodeKind::Component { .. } => return Some(c),
                NodeKind::Instance { .. } | NodeKind::Page { .. } => return None,
                _ => cur = n.parent,
            }
        }
        None
    }

    /// An instance of `c` (a component set places its first variant) in the middle of the
    /// view, or of the selected frame.
    fn insert_component(&mut self, c: NodeId) {
        let doc = self.doc();
        let component = match doc.node(c).map(|n| &n.kind) {
            Some(NodeKind::ComponentSet { .. }) => match doc.children(c).first() {
                Some(&v) => v,
                None => return self.error("this component set has no variants".into()),
            },
            Some(NodeKind::Component { .. }) => c,
            _ => return,
        };
        let (parent, index) = self.paste_target(&[]);
        let size = doc.node(component).map_or(kurbo::Size::ZERO, |n| kurbo::Size::new(n.props.width, n.props.height));
        let center = if parent == self.page { self.view_rect().center() } else { doc.world_bounds(parent).map_or(self.view_rect().center(), |b| b.center()) };
        let at = doc.world_transform(parent).inverse() * (center - size.to_vec2() / 2.0);
        let op = Op::CreateInstance { parent: parent.into(), component: component.into(), key: Some("i".into()), index, x: at.x.round(), y: at.y.round() };
        if let Some(done) = self.run("Place instance", &[op])
            && let Some(i) = done.id("i")
        {
            self.select(i, false);
        }
    }

    /// Puts the selected components in a component set, naming plain ones as variants.
    fn combine_variants(&mut self) {
        let doc = self.doc();
        let comps: Vec<NodeId> = self.selection.iter().copied().filter(|&id| doc.node(id).is_some_and(|n| matches!(n.kind, NodeKind::Component { .. }))).collect();
        if comps.len() < 2 {
            return self.error("select two or more components to combine".into());
        }
        let mut ops = Vec::new();
        for &c in &comps {
            let name = &doc.node(c).expect("checked").name;
            if jd_vector::component::parse_variant(name).is_empty() {
                ops.push(Op::set(c, Patch { name: Some(format!("Property 1={name}")), ..Patch::default() }));
            }
        }
        let base = doc.node(comps[0]).map(|n| n.name.split('=').next_back().unwrap_or("Component").trim().to_owned()).unwrap_or_default();
        ops.push(Op::CombineAsVariants { ids: comps.iter().map(|&c| c.into()).collect(), name: base, key: Some("set".into()) });
        if let Some(done) = self.run("Combine as variants", &ops)
            && let Some(set) = done.id("set")
        {
            self.select(set, false);
        }
    }

    fn handle_default(&mut self, name: String, value: String) {
        let _ = self.handle(Message::SetPropertyDefault(name, PropValue::Text(value)));
    }

    fn edit_reactions(&mut self, label: &str, f: impl Fn(&mut Vec<jd_vector::Reaction>)) {
        let [id] = self.selection[..] else { return };
        let Some(n) = self.doc().node(id) else { return };
        let mut r = n.props.reactions.clone();
        f(&mut r);
        self.run(label, &[Op::set(id, Patch { reactions: Some(r), ..Patch::default() })]);
    }

    /// The current page's top-level frames, in layer order (bottom first).
    pub fn top_frames(&self) -> Vec<NodeId> {
        let doc = self.doc();
        doc.children(self.page).iter().copied().filter(|&c| doc.node(c).is_some_and(|n| n.kind.is_frame_like())).collect()
    }

    /// The top-level frame a layer is in (or is).
    pub fn top_frame(&self, id: NodeId) -> Option<NodeId> {
        let doc = self.doc();
        let mut cur = id;
        loop {
            let p = doc.parent(cur)?;
            if p == self.page {
                return doc.node(cur).is_some_and(|n| n.kind.is_frame_like()).then_some(cur);
            }
            cur = p;
        }
    }

    // ----- Presenting --------------------------------------------------------------------

    fn shoot(&self, id: NodeId, overlay: bool) -> Option<Shot> {
        // Frames scrolled while presenting are drawn with their content moved.
        let scrolled = self.present.as_ref().filter(|p| !p.scroll.is_empty()).map(|p| self.scrolled_doc(self.doc(), &p.scroll));
        self.shoot_in(scrolled.as_ref().unwrap_or(self.doc()), id, overlay)
    }

    fn shoot_in(&self, doc: &Document, id: NodeId, overlay: bool) -> Option<Shot> {
        let n = doc.node(id)?;
        let size = kurbo::Size::new(n.props.width, n.props.height);
        let area = self.present_size();
        let (w, h) = (area.width as f64, area.height as f64);
        let room = if overlay { 0.9 } else { 1.0 };
        let fit = ((w - 48.0) * room / size.width.max(1.0)).min((h - 48.0) * room / size.height.max(1.0)).max(0.05);
        // Overlays keep the main frame's scale, so they sit at their real size relative to it.
        let fit = if overlay { self.present.as_ref().and_then(|p| p.shot.as_ref()).map_or(fit, |s| s.fit.min(fit)) } else { fit };
        let pm = jd_vector_render::render_node(doc, id, RenderOptions { scale: fit * self.scale_factor as f64, background: None })?;
        Some(Shot { image: image::Handle::from_rgba(pm.width(), pm.height(), clipboard::to_rgba(&pm)), fit, size })
    }

    /// Top-level frames on this page that start a flow, with the flows' names.
    pub fn flows(&self) -> Vec<(NodeId, String)> {
        self.top_frames().into_iter().filter_map(|f| Some((f, self.doc().node(f)?.props.flow.clone()?))).collect()
    }

    fn start_presenting(&mut self, from: Option<NodeId>) {
        let frames = self.top_frames();
        let first_flow = self.flows().first().map(|f| f.0);
        let start = from.or_else(|| self.selection.first().and_then(|&s| self.top_frame(s))).or(first_flow).or_else(|| frames.first().copied());
        let Some(start) = start else { return self.error("Add a frame to present".into()) };
        self.chrome.open_menu = None;
        self.present = Some(Presentation {
            frame: start,
            shot: None,
            overlay: None,
            leaving: None,
            history: Vec::new(),
            entered: Instant::now(),
            delay_done: false,
            cursor: Point::ORIGIN,
            hovered: None,
            scroll: HashMap::new(),
            smart: None,
            anim_shots: Vec::new(),
            anim_index: None,
        });
        let shot = self.shoot(start, false);
        if let Some(p) = &mut self.present {
            p.shot = shot;
        }
    }

    /// Shows `to` (a top-level frame), animating from the current one.
    fn go_to(&mut self, to: NodeId, transition: jd_vector::Transition, duration: f32, remember: bool) {
        if !self.doc().node(to).is_some_and(|n| n.kind.is_frame_like()) {
            return;
        }
        let from = self.present.as_ref().map(|p| p.frame);
        if let Some(p) = &mut self.present {
            // A new frame starts unscrolled.
            p.scroll.retain(|&f, _| f != to && !self.ed.doc.is_ancestor(to, f));
        }
        let shot = self.shoot(to, false);
        let smart = match (transition, from) {
            (jd_vector::Transition::SmartAnimate, Some(from)) => Some((self.smart_frames(from, to), Instant::now(), duration.max(0.05))),
            _ => None,
        };
        let Some(p) = &mut self.present else { return };
        if remember {
            p.history.push(p.frame);
        }
        p.smart = smart;
        let old = p.shot.take();
        if !matches!(transition, jd_vector::Transition::Instant | jd_vector::Transition::SmartAnimate)
            && let Some(old) = old
        {
            p.leaving = Some((old, transition, Instant::now(), duration.max(0.05)));
        }
        p.frame = to;
        p.shot = shot;
        p.overlay = None;
        p.entered = Instant::now();
        p.anim_shots.clear();
        p.anim_index = None;
        p.delay_done = false;
        p.hovered = None;
    }

    fn act(&mut self, r: &jd_vector::Reaction) {
        match &r.action {
            jd_vector::Action::Navigate { to } => self.go_to(*to, r.transition, r.duration, true),
            jd_vector::Action::Overlay { to } => {
                let shot = self.shoot(*to, true);
                if let (Some(p), Some(s)) = (&mut self.present, shot) {
                    p.overlay = Some((*to, s));
                }
            }
            jd_vector::Action::Back => {
                let Some(p) = &mut self.present else { return };
                if p.overlay.take().is_some() {
                    return;
                }
                if let Some(prev) = p.history.pop() {
                    self.go_to(prev, r.transition, r.duration, false);
                }
            }
            jd_vector::Action::OpenUrl { url } => {
                // Only web links, opened by the desktop's browser.
                if url.starts_with("https://") || url.starts_with("http://") {
                    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
                }
            }
        }
    }

    /// Where a frame's picture sits in the window: its top-left and scale.
    pub fn shot_origin(&self, shot: &Shot) -> Point {
        let (w, h) = (self.present_size().width, self.present_size().height);
        let (sw, sh) = ((shot.size.width * shot.fit) as f32, (shot.size.height * shot.fit) as f32);
        Point::new((w - sw) / 2.0, (h - sh) / 2.0)
    }

    /// The topmost layer under the pointer (in `frame`) with a reaction for `trigger`.
    fn reaction_at(&self, frame: NodeId, shot: &Shot, at: Point, trigger: fn(&jd_vector::Trigger) -> bool) -> Option<(NodeId, jd_vector::Reaction)> {
        let doc = self.doc();
        let o = self.shot_origin(shot);
        let local = kurbo::Point::new((at.x - o.x) as f64 / shot.fit, (at.y - o.y) as f64 / shot.fit);
        if local.x < 0.0 || local.y < 0.0 || local.x > shot.size.width || local.y > shot.size.height {
            return None;
        }
        let page_pt = doc.world_transform(frame) * local;
        let page = doc.page_of(frame)?;
        for hit in doc.nodes_at(page, page_pt, 0.0) {
            if hit != frame && !doc.is_ancestor(frame, hit) {
                continue;
            }
            let mut cur = Some(hit);
            while let Some(c) = cur {
                if let Some(r) = doc.node(c).and_then(|n| n.props.reactions.iter().find(|r| trigger(&r.trigger))) {
                    return Some((c, r.clone()));
                }
                if c == frame {
                    break;
                }
                cur = doc.parent(c);
            }
        }
        None
    }

    /// A copy of the document with each scrolled frame's content moved by its offset.
    fn scrolled_doc(&self, base: &Document, scroll: &HashMap<NodeId, Vec2>) -> Document {
        let mut doc = base.clone();
        for (&f, d) in scroll {
            // Fixed layers (headers, tab bars) stay where they are.
            for c in base.children(f).iter().copied().filter(|&c| !base.node(c).is_some_and(|n| n.props.scroll_fixed)).collect::<Vec<_>>() {
                doc.preview_props(c, |p| {
                    p.x -= d.x;
                    p.y -= d.y;
                });
            }
        }
        doc
    }

    /// Scrolls the frame under the pointer that has overflow scrolling, as far as its
    /// content reaches.
    fn present_scroll(&mut self, delta: Vector) {
        let Some(p) = &self.present else { return };
        let (frame, shot) = match (&p.overlay, &p.shot) {
            (Some((o, s)), _) => (*o, s.clone()),
            (None, Some(s)) => (p.frame, s.clone()),
            _ => return,
        };
        let doc = self.doc();
        let o = self.shot_origin(&shot);
        let local = kurbo::Point::new((p.cursor.x - o.x) as f64 / shot.fit, (p.cursor.y - o.y) as f64 / shot.fit);
        let page_pt = doc.world_transform(frame) * local;
        let Some(page) = doc.page_of(frame) else { return };
        // The deepest scrolling frame under the pointer (or the frame shown).
        let target = doc
            .nodes_at(page, page_pt, 0.0)
            .into_iter()
            .flat_map(|hit| std::iter::successors(Some(hit), |&c| if c == frame { None } else { doc.parent(c) }))
            .find(|&c| (c == frame || doc.is_ancestor(frame, c)) && doc.node(c).is_some_and(|n| n.props.overflow != jd_vector::Overflow::None));
        let Some(target) = target else { return };
        let n = doc.node(target).expect("found");
        let content = doc
            .children(target)
            .iter()
            .filter_map(|&c| doc.node(c).filter(|cn| !cn.props.scroll_fixed).map(|cn| jd_vector::Document::local_transform(cn).transform_rect_bbox(Rect::new(0.0, 0.0, cn.props.width, cn.props.height))))
            .reduce(|a, b| a.union(b))
            .unwrap_or_default();
        let max = Vec2::new((content.x1 - n.props.width).max(0.0), (content.y1 - n.props.height).max(0.0));
        let (h, v) = match n.props.overflow {
            jd_vector::Overflow::Vertical => (false, true),
            jd_vector::Overflow::Horizontal => (true, false),
            jd_vector::Overflow::Both => (true, true),
            jd_vector::Overflow::None => (false, false),
        };
        // Wheel lines are about 40 px; Shift turns vertical wheels sideways.
        let (dx, dy) = if self.modifiers.shift() { (delta.y, delta.x) } else { (delta.x, delta.y) };
        let Some(p) = &mut self.present else { return };
        p.anim_shots.clear();
        p.anim_index = None;
        let cur = p.scroll.get(&target).copied().unwrap_or(Vec2::ZERO);
        let next = Vec2::new(
            if h { (cur.x - dx as f64 / shot.fit).clamp(0.0, max.x) } else { 0.0 },
            if v { (cur.y - dy as f64 / shot.fit).clamp(0.0, max.y) } else { 0.0 },
        );
        if next == cur {
            return;
        }
        p.scroll.insert(target, next);
        let overlay = p.overlay.is_some();
        let shot = self.shoot(frame, overlay);
        if let (Some(p), Some(shot)) = (&mut self.present, shot) {
            match &mut p.overlay {
                Some((_, s)) => *s = shot,
                None => p.shot = Some(shot),
            }
        }
    }

    /// In-between pictures for smart animate from `from` to `to`: layers named the same
    /// (by their path of names under the frame) move, resize, turn and fade between the
    /// two; layers only in `to` fade in.
    fn smart_frames(&self, from: NodeId, to: NodeId) -> Vec<Shot> {
        const STEPS: usize = 8;
        let doc = self.doc();
        let paths = |root: NodeId| -> HashMap<String, NodeId> {
            let mut out = HashMap::new();
            for d in doc.descendants(root) {
                let mut names = Vec::new();
                let mut cur = Some(d);
                while let Some(c) = cur.filter(|&c| c != root) {
                    names.push(doc.node(c).map_or(String::new(), |n| n.name.clone()));
                    cur = doc.parent(c);
                }
                names.reverse();
                out.entry(names.join("/")).or_insert(d);
            }
            out
        };
        let (old, new) = (paths(from), paths(to));
        let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
        (1..STEPS)
            .filter_map(|k| {
                let t = k as f64 / STEPS as f64;
                let mut frame_doc = doc.clone();
                for (path, &id) in &new {
                    let Some(end) = doc.node(id).map(|n| n.props.clone()) else { continue };
                    match old.get(path).and_then(|&o| doc.node(o)) {
                        Some(start) => {
                            let s = &start.props;
                            frame_doc.preview_props(id, |p| {
                                p.x = lerp(s.x, end.x, t);
                                p.y = lerp(s.y, end.y, t);
                                p.width = lerp(s.width, end.width, t);
                                p.height = lerp(s.height, end.height, t);
                                p.rotation = lerp(s.rotation, end.rotation, t);
                                p.opacity = lerp(s.opacity as f64, end.opacity as f64, t) as f32;
                            });
                        }
                        None => frame_doc.preview_props(id, |p| p.opacity = (end.opacity as f64 * t) as f32),
                    }
                }
                self.shoot_in(&frame_doc, to, false)
            })
            .collect()
    }

    fn present_move(&mut self, at: Point) {
        let Some(p) = &mut self.present else { return };
        p.cursor = at;
        let (frame, shot) = match (&p.overlay, &p.shot) {
            (Some((o, s)), _) => (*o, s.clone()),
            (None, Some(s)) => (p.frame, s.clone()),
            _ => return,
        };
        let found = self.reaction_at(frame, &shot, at, |t| matches!(t, jd_vector::Trigger::Hover));
        let Some(p) = &mut self.present else { return };
        let was = p.hovered;
        p.hovered = found.as_ref().map(|f| f.0);
        if let Some((id, r)) = found
            && was != Some(id)
        {
            self.act(&r);
        }
    }

    fn present_click(&mut self) {
        let Some(p) = &self.present else { return };
        let at = p.cursor;
        if let Some((o, s)) = &p.overlay {
            match self.reaction_at(*o, s, at, |t| matches!(t, jd_vector::Trigger::Click)) {
                Some((_, r)) => return self.act(&r),
                None => {
                    // Clicking outside an overlay closes it.
                    let org = self.shot_origin(s);
                    let inside = at.x >= org.x && at.y >= org.y && at.x <= org.x + (s.size.width * s.fit) as f32 && at.y <= org.y + (s.size.height * s.fit) as f32;
                    if !inside && let Some(p) = &mut self.present {
                        p.overlay = None;
                    }
                    return;
                }
            }
        }
        let Some(shot) = p.shot.clone() else { return };
        if let Some((_, r)) = self.reaction_at(p.frame, &shot, at, |t| matches!(t, jd_vector::Trigger::Click)) {
            self.act(&r);
        }
    }

    fn present_tick(&mut self) {
        let Some(p) = &mut self.present else { return };
        if let Some((_, _, start, d)) = &p.leaving
            && start.elapsed().as_secs_f32() >= *d
        {
            p.leaving = None;
        }
        if let Some((_, start, d)) = &p.smart
            && start.elapsed().as_secs_f32() >= *d
        {
            p.smart = None;
        }
        self.present_anim();
        let Some(p) = &mut self.present else { return };
        if p.delay_done {
            return;
        }
        let elapsed = p.entered.elapsed().as_secs_f32();
        let frame = p.frame;
        let due = self.doc().node(frame).and_then(|n| {
            n.props.reactions.iter().find(|r| matches!(r.trigger, jd_vector::Trigger::AfterDelay { seconds } if elapsed >= seconds)).cloned()
        });
        if let Some(r) = due {
            if let Some(p) = &mut self.present {
                p.delay_done = true;
            }
            self.act(&r);
        }
    }

    /// Shows the frame's keyframe animation where it is now (it loops from entering the
    /// frame), drawing each picture the first time it's needed.
    fn present_anim(&mut self) {
        let Some(p) = &self.present else { return };
        let length = jd_vector::anim::length(&self.ed.doc, p.frame);
        if length <= 0.0 || p.smart.is_some() {
            return;
        }
        let fps = jd_vector_render::GIF_FPS;
        let i = ((p.entered.elapsed().as_secs_f64() % length) * fps) as usize;
        if p.anim_index == Some(i) {
            return;
        }
        let shot = match p.anim_shots.get(i).cloned().flatten() {
            Some(s) => Some(s),
            None => {
                let doc = self.scrolled_doc(&jd_vector::anim::sample(&self.ed.doc, i as f64 / fps), &p.scroll);
                self.shoot_in(&doc, p.frame, false)
            }
        };
        let Some(p) = &mut self.present else { return };
        if p.anim_shots.len() <= i {
            p.anim_shots.resize(i + 1, None);
        }
        p.anim_shots[i] = shot.clone();
        p.anim_index = Some(i);
        if shot.is_some() {
            p.shot = shot;
        }
    }

    /// Whether presenting needs a tick every frame (a transition or a timer running).
    pub fn present_animating(&self) -> bool {
        self.present.as_ref().is_some_and(|p| {
            p.leaving.is_some()
                || p.smart.is_some()
                || jd_vector::anim::length(&self.ed.doc, p.frame) > 0.0
                || (!p.delay_done && self.doc().node(p.frame).is_some_and(|n| n.props.reactions.iter().any(|r| matches!(r.trigger, jd_vector::Trigger::AfterDelay { .. }))))
        })
    }

    fn edit_effects(&mut self, label: &str, f: impl Fn(&mut Vec<jd_vector::Effect>)) {
        self.per_node(label, |n| {
            let mut e = n.props.effects.clone();
            f(&mut e);
            Some(Patch { effects: Some(e), ..Patch::default() })
        });
    }

    fn add_library(&mut self, path: PathBuf) {
        if self.libraries.iter().any(|l| l.path == path) {
            return;
        }
        match file::load(&path) {
            Ok(mut doc) => {
                jd_vector::layout::run(&mut doc, &CosmicMeasure);
                let name = path.file_stem().map_or("Library".into(), |n| n.to_string_lossy().into_owned());
                let count = placeable_components(&doc).len();
                let thumbnails = thumbnails_of(&doc, self.scale_factor);
                self.info(format!("Added library {name} ({count} components)"));
                let modified = modified(&path);
                self.libraries.push(Library { path, name, doc, thumbnails, modified });
                self.left_tab = 1;
            }
            Err(e) => self.error(format!("Couldn't open {}: {e}", path.display())),
        }
    }

    /// Loads the libraries the document lists (and lets go of ones it no longer does), after
    /// opening it or undoing a change to the list.
    fn sync_libraries(&mut self) {
        let listed: Vec<PathBuf> = self.doc().libraries().iter().map(PathBuf::from).collect();
        self.libraries.retain(|l| listed.contains(&l.path));
        let tab = self.left_tab;
        for p in listed {
            if !self.libraries.iter().any(|l| l.path == p) {
                if p.exists() {
                    self.add_library(p);
                } else {
                    self.error(format!("Library {} is missing", p.display()));
                }
            }
        }
        self.left_tab = tab;
    }

    /// Reloads libraries whose files changed and brings the components copied from them up
    /// to date (one undo step per library).
    /// Looks for plugins (on every library tick, so new ones show up without a restart).
    fn find_plugins(&mut self) {
        if cfg!(test) {
            return;
        }
        let found = crate::plugins::dir().map_or_else(Vec::new, |d| crate::plugins::list(&d));
        if found.len() != self.plugins.len() || found.iter().zip(&self.plugins).any(|(a, (b, _))| a != b) {
            self.plugins = found.into_iter().map(|p| {
                let name = crate::plugins::name(&p);
                (p, name)
            }).collect();
        }
    }

    /// Bold, italic or underline on or off for every selected text layer, following the first.
    /// Bold and italic pick another face of the same family, if it's installed.
    fn toggle_text(&mut self, flag: TextFlag) {
        let doc = self.doc();
        let texts: Vec<(NodeId, jd_vector::TextStyle)> = self
            .selection
            .iter()
            .filter_map(|&id| match &doc.node(id)?.kind {
                NodeKind::Text { text } => Some((id, text.style.clone())),
                _ => None,
            })
            .collect();
        let Some((_, first)) = texts.first() else {
            self.info("Select a text layer first".into());
            return;
        };
        let on = match flag {
            TextFlag::Bold => jd_vector_render::weight_of(&first.style) < 600,
            TextFlag::Italic => !is_italic(&first.style),
            TextFlag::Underline => !first.underline,
        };
        let mut ops = Vec::new();
        for (id, mut st) in texts {
            if flag == TextFlag::Underline {
                st.underline = on;
            } else {
                let name = restyle(&st.style, (flag == TextFlag::Bold).then_some(on), (flag == TextFlag::Italic).then_some(on));
                if !jd_vector_render::has_face(&st.family, jd_vector_render::weight_of(&name), is_italic(&name)) {
                    self.error(format!("{} has no {name} style installed", st.family));
                    return;
                }
                st.style = name;
            }
            ops.push(Op::set(id, Patch { text_style: Some(st), ..Patch::default() }));
        }
        let label = match flag {
            TextFlag::Bold => "Bold",
            TextFlag::Italic => "Italic",
            TextFlag::Underline => "Underline",
        };
        self.run(label, &ops);
    }

    fn check_libraries(&mut self) {
        for i in 0..self.libraries.len() {
            let path = self.libraries[i].path.clone();
            let now = modified(&path);
            if now.is_none() || now == self.libraries[i].modified {
                continue;
            }
            let Ok(mut doc) = file::load(&path) else { continue };
            jd_vector::layout::run(&mut doc, &CosmicMeasure);
            let thumbnails = thumbnails_of(&doc, self.scale_factor);
            let l = &mut self.libraries[i];
            (l.doc, l.thumbnails, l.modified) = (doc, thumbnails, now);
            let name = l.name.clone();
            let mut ops = Vec::new();
            for (src, local) in self.copies_of(i) {
                ops.extend(refresh_copy(self.doc(), local, &self.libraries[i].doc, src));
            }
            if ops.is_empty() {
                self.info(format!("Library {name} changed"));
            } else if self.run(&format!("Update from {name}"), &ops).is_some() {
                self.info(format!("Updated components from {name}"));
            }
        }
    }

    /// Components copied into this file from library `i`: (library id, local id). Found from
    /// this session's imports, or by name on the library page (for files opened again).
    fn copies_of(&self, i: usize) -> Vec<(NodeId, NodeId)> {
        let l = &self.libraries[i];
        let doc = self.doc();
        let page = doc.pages().iter().copied().find(|&p| doc.node(p).is_some_and(|n| n.name == LIBRARY_PAGE));
        placeable_components(&l.doc)
            .into_iter()
            .filter_map(|(src, _)| {
                let local = self.imported.get(&(l.path.clone(), src)).copied().filter(|&id| doc.contains(id)).or_else(|| {
                    let name = &l.doc.node(src)?.name;
                    page.and_then(|p| doc.children(p).iter().copied().find(|&c| doc.node(c).is_some_and(|n| &n.name == name)))
                })?;
                Some((src, local))
            })
            .collect()
    }

    /// Copies a library component into this file (once, onto the library page) and places
    /// an instance of it.
    fn insert_library_component(&mut self, lib: usize, id: NodeId) {
        let Some(l) = self.libraries.get(lib) else { return };
        let key = (l.path.clone(), id);
        if let Some(local) = self.copies_of(lib).into_iter().find(|(src, _)| *src == id).map(|(_, local)| local) {
            return self.insert_component(local);
        }
        let Some(clip) = Clip::copy(&l.doc, &[id]) else { return };
        let doc = self.doc();
        let page = doc.pages().iter().copied().find(|&p| doc.node(p).is_some_and(|n| n.name == LIBRARY_PAGE));
        let right = page.map_or(0.0, |p| doc.children(p).iter().filter_map(|&c| doc.world_bounds(c)).map(|b| b.x1 + 80.0).fold(0.0, f64::max));
        let mut ops = Vec::new();
        let parent: jd_vector::Ref = match page {
            Some(p) => p.into(),
            None => {
                ops.push(Op::CreatePage { name: LIBRARY_PAGE.into(), key: Some("lp".into()), index: None });
                "lp".into()
            }
        };
        ops.push(Op::Paste { parent, clip, index: None, key: Some("c".into()), offset: [0.0, 0.0] });
        ops.push(Op::set("c0", Patch { x: Some(right), y: Some(0.0), ..Patch::default() }));
        let Some(done) = self.run("Import component", &ops) else { return };
        let Some(local) = done.id("c0") else { return };
        self.imported.insert(key, local);
        self.insert_component(local);
        self.ed.history.merge_last();
    }

    /// Changes the selected component's property definitions.
    fn edit_properties(&mut self, label: &str, f: impl Fn(&mut std::collections::BTreeMap<String, PropDef>)) {
        let [id] = self.selection[..] else { return };
        let Some(NodeKind::Component { properties, .. }) = self.doc().node(id).map(|n| &n.kind) else { return };
        let mut props = properties.clone();
        f(&mut props);
        self.run(label, &[Op::set(id, Patch { properties: Some(props), ..Patch::default() })]);
    }

    fn add_property(&mut self, kind: &'static str) {
        let [id] = self.selection[..] else { return };
        let Some(NodeKind::Component { properties, .. }) = self.doc().node(id).map(|n| &n.kind) else { return };
        let base = match kind {
            "text" => "Text",
            "swap" => "Icon",
            _ => "Show",
        };
        let name = (1..).map(|i| if i == 1 { base.to_owned() } else { format!("{base} {i}") }).find(|n| !properties.contains_key(n)).expect("endless");
        let def = match kind {
            "text" => PropDef::Text { default: "Text".into() },
            "swap" => {
                // Defaults to another component: a set's first variant.
                let doc = self.doc();
                let other = placeable_components(doc).into_iter().map(|(c, _)| c).find(|&c| c != id).and_then(|c| match doc.node(c).map(|n| &n.kind) {
                    Some(NodeKind::ComponentSet { .. }) => doc.children(c).first().copied(),
                    _ => Some(c),
                });
                match other {
                    Some(c) => PropDef::InstanceSwap { default: c },
                    None => return self.error("an instance-swap property needs another component to swap to".into()),
                }
            }
            _ => PropDef::Boolean { default: true },
        };
        self.edit_properties("Add property", move |props| {
            props.insert(name.clone(), def.clone());
        });
    }

    /// Re-renders component thumbnails when the document changed and Assets is showing.
    fn refresh_thumbnails(&mut self) {
        if self.left_tab != 1 || self.thumbs_version == self.version {
            return;
        }
        self.thumbs_version = self.version;
        self.thumbnails = thumbnails_of(self.doc(), self.scale_factor);
    }

    // ----- Arranging ---------------------------------------------------------------------

    /// Runs ops that replace the selection with one new layer (known as `key`), and selects it.
    fn replace_with(&mut self, key: &str, label: &str, ops: Result<Vec<Op>, String>) {
        match ops {
            Ok(ops) if ops.is_empty() => {}
            Ok(ops) => {
                if let Some(done) = self.run(label, &ops)
                    && let Some(id) = done.id(key)
                {
                    self.select(id, false);
                }
            }
            Err(e) => self.error(e),
        }
    }

    fn group(&mut self, frame: bool) {
        match arrange::group(self.doc(), &self.selection, frame) {
            Ok(ops) => {
                if let Some(done) = self.run(if frame { "Frame selection" } else { "Group" }, &ops)
                    && let Some(g) = done.id("group")
                {
                    self.select(g, false);
                }
            }
            Err(e) => self.error(e),
        }
    }

    fn commit_rename(&mut self) {
        let Some((id, name)) = self.renaming.take() else { return };
        let name = name.trim().to_owned();
        if !name.is_empty() && self.doc().node(id).is_some_and(|n| n.name != name) {
            self.run("Rename", &[Op::set(id, Patch { name: Some(name), ..Patch::default() })]);
        }
    }

    /// The pointer is `y` px into `target`'s row while a layer is dragged.
    fn layer_hover(&mut self, target: NodeId, y: f32) {
        let Some(drag) = &mut self.layer_drag else { return };
        let doc = &self.ed.doc;
        if target == drag.id || doc.is_ancestor(drag.id, target) {
            drag.target = None;
            return;
        }
        let f = y / crate::view::LAYER_ROW;
        let container = doc.node(target).is_some_and(|n| n.kind.is_container()) && !doc.is_inside_instance(target);
        let drop = if container && (0.3..0.7).contains(&f) {
            Drop::Inside
        } else if f < 0.5 {
            Drop::Above
        } else {
            Drop::Below
        };
        drag.target = Some((target, drop));
    }

    /// Moves `id` next to (or into) `target`, keeping it where it is on the page.
    fn drop_layer(&mut self, id: NodeId, target: NodeId, drop: Drop) {
        let doc = self.doc();
        let (parent, index) = match drop {
            Drop::Inside => (target, None),
            _ => {
                let Some(parent) = doc.parent(target) else { return };
                let kids = doc.children(parent);
                let t = kids.iter().position(|&c| c == target).unwrap_or(0);
                // The list shows the top of the stack first: "above" is a higher index.
                let mut i = if drop == Drop::Above { t + 1 } else { t };
                if let Some(cur) = kids.iter().position(|&c| c == id)
                    && cur < t
                {
                    i -= 1;
                }
                (parent, Some(i))
            }
        };
        let Some(world) = doc.node(id).map(|_| doc.world_transform(id)) else { return };
        let local = doc.world_transform(parent).inverse() * world;
        let [.., x, y] = local.as_coeffs();
        let ops = [Op::Move { id: id.into(), parent: parent.into(), index }, Op::set(id, Patch { x: Some(round2(x)), y: Some(round2(y)), ..Patch::default() })];
        if self.run("Move layer", &ops).is_some() && drop == Drop::Inside {
            self.expanded.insert(target);
        }
    }

    // ----- Unsaved changes --------------------------------------------------------------

    /// Asks about unsaved changes before `after`, or just does it. Quitting asks about each
    /// tab with unsaved changes in turn, showing it first.
    fn guard(&mut self, after: After) -> Task<Message> {
        if after == After::Quit
            && !self.ed.history.is_dirty()
            && let Some(i) = self.tabs.iter().position(|t| t.as_ref().is_some_and(|t| t.ed.history.is_dirty()))
        {
            self.switch_tab(i);
        }
        if self.ed.history.is_dirty() {
            self.chrome.open_menu = None;
            self.confirm = Some(after);
            Task::none()
        } else {
            self.proceed(after)
        }
    }

    fn proceed(&mut self, after: After) -> Task<Message> {
        match after {
            // Saved: there may be more tabs to ask about.
            After::Quit if self.ed.history.is_dirty() || self.tabs.iter().flatten().any(|t| t.ed.history.is_dirty()) => self.guard(After::Quit),
            After::Quit => {
                crate::agent::cleanup();
                iced::exit()
            }
            After::CloseTab => {
                self.drop_tab();
                Task::none()
            }
        }
    }

    // ----- Tabs -------------------------------------------------------------------------

    /// Takes the active document out of the fields, leaving a blank one.
    fn park(&mut self) -> Parked {
        let blank = Document::new();
        Parked {
            page: std::mem::replace(&mut self.page, blank.pages()[0]),
            ed: std::mem::replace(&mut self.ed, Editor::new(blank)),
            path: self.path.take(),
            selection: std::mem::take(&mut self.selection),
            expanded: std::mem::take(&mut self.expanded),
            camera: self.camera,
            var_collection: self.var_collection.take(),
            libraries: std::mem::take(&mut self.libraries),
            imported: std::mem::take(&mut self.imported),
        }
    }

    /// Shows a parked document.
    fn unpark(&mut self, p: Parked) {
        self.ed = p.ed;
        self.path = p.path;
        self.page = p.page;
        self.selection = p.selection;
        self.expanded = p.expanded;
        self.camera = p.camera;
        self.var_collection = p.var_collection;
        self.libraries = p.libraries;
        self.imported = p.imported;
        self.view_changed();
    }

    /// Forgets what belonged to the document shown before: edits in progress, the picture
    /// (a render still running for it is dropped when it arrives), thumbnails.
    fn view_changed(&mut self) {
        self.hover = None;
        self.drag = None;
        self.guides.clear();
        self.layer_drag = None;
        self.renaming = None;
        self.text_edit = None;
        self.pen = None;
        self.vector_edit = None;
        self.present = None;
        self.comment_new = None;
        self.comment_open = None;
        self.drafts.clear();
        self.thumbnails.clear();
        self.thumbs_version = u64::MAX;
        self.version += 1;
        self.anim.stop();
        self.repose();
        self.canvas = None;
        self.rendered = None;
        self.shown_seq = self.render_seq;
    }

    fn switch_tab(&mut self, i: usize) {
        if i == self.active || i >= self.tabs.len() {
            return;
        }
        let Some(next) = self.tabs[i].take() else { return };
        self.tabs[self.active] = Some(self.park());
        self.active = i;
        self.unpark(next);
    }

    /// Whether the active tab is an untouched new document (opening a file reuses it).
    fn pristine(&self) -> bool {
        self.path.is_none() && !self.ed.history.can_undo() && !self.ed.history.is_dirty()
    }

    /// Shows `doc` in a new tab after the active one (or in the active tab, if untouched).
    fn open_tab(&mut self, doc: Document, path: Option<PathBuf>) {
        if !self.pristine() || path.is_none() {
            self.tabs[self.active] = Some(self.park());
            self.active += 1;
            self.tabs.insert(self.active, None);
            self.var_collection = None;
        }
        self.load(doc, path);
    }

    /// Closes the active tab without asking; the last tab becomes a new document.
    fn drop_tab(&mut self) {
        if self.tabs.len() == 1 {
            let _ = self.park();
            self.libraries.clear();
            self.load(Document::new(), None);
            return;
        }
        self.tabs.remove(self.active);
        self.active = self.active.min(self.tabs.len() - 1);
        if let Some(next) = self.tabs[self.active].take() {
            self.unpark(next);
        }
    }

    fn set_recent(&mut self, list: Vec<PathBuf>) {
        self.recent_labels = list.iter().map(|p| crate::recent::label(p)).collect();
        self.recent = list;
    }

    fn remember(&mut self, path: &std::path::Path) {
        let mut list = std::mem::take(&mut self.recent);
        jd_core::fs::remember(&mut list, path, crate::recent::MAX);
        crate::recent::save(&list);
        self.set_recent(list);
    }

    // ----- Files ------------------------------------------------------------------------

    fn open_path(&mut self, path: PathBuf) {
        // Already open: show that tab.
        let same = |p: &Option<PathBuf>| p.as_ref().is_some_and(|p| p == &path);
        if same(&self.path) {
            return;
        }
        if let Some(i) = self.tabs.iter().position(|t| t.as_ref().is_some_and(|t| same(&t.path))) {
            self.switch_tab(i);
            return;
        }
        match file::load(&path) {
            Ok(mut doc) => {
                // Lay out again with the real fonts (files may come from elsewhere).
                jd_vector::layout::run(&mut doc, &CosmicMeasure);
                self.remember(&path);
                self.open_tab(doc, Some(path));
            }
            Err(e) => self.error(format!("Couldn't open {}: {e}", path.display())),
        }
    }

    fn load(&mut self, doc: Document, path: Option<PathBuf>) {
        self.page = doc.pages()[0];
        self.ed = Editor::new(doc);
        self.path = path;
        self.selection.clear();
        self.expanded.clear();
        self.drafts.clear();
        self.view_changed();
        self.libraries.clear();
        self.imported.clear();
        self.sync_libraries();
        self.fit_pending = true;
        self.zoom_fit(false);
        self.info(match &self.path {
            Some(p) => format!("Opened {}", p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())),
            None => "New document".into(),
        });
    }

    fn save_to(&mut self, path: PathBuf) {
        match self.save_doc(&path) {
            Ok(()) => self.info(format!("Saved {}", path.display())),
            Err(e) => self.error(e),
        }
    }

    /// Saves the open document to `path`, which becomes its file (Save, Save As, agents).
    fn save_doc(&mut self, path: &std::path::Path) -> Result<(), String> {
        file::save(&self.ed.doc, path).map_err(|e| format!("Couldn't save {}: {e}", path.display()))?;
        self.ed.history.mark_saved();
        self.remember(path);
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    /// Every tab with a file and unsaved changes, as a snapshot to write. The active tab
    /// waits while something is being typed or dragged on it.
    fn autosave_jobs(&self) -> Vec<SaveJob> {
        let busy = self.text_edit.is_some() || self.drag.is_some() || self.pen.is_some() || self.renaming.is_some();
        let active = (!busy).then_some((&self.path, &self.ed));
        active
            .into_iter()
            .chain(self.tabs.iter().flatten().map(|t| (&t.path, &t.ed)))
            .filter(|(_, ed)| ed.history.is_dirty())
            .filter_map(|(path, ed)| Some((path.clone()?, ed.doc.clone(), ed.history.version())))
            .collect()
    }

    /// Starts auto-saving (a timer tick): files are written off the UI thread, then
    /// [`autosaved`](Self::autosaved) puts them in place.
    fn autosave(&mut self) -> Task<Message> {
        if !self.prefs.autosave || self.autosaving {
            return Task::none();
        }
        let jobs = self.autosave_jobs();
        if jobs.is_empty() {
            return Task::none();
        }
        self.autosaving = true;
        Task::perform(
            async move {
                let (tx, rx) = iced::futures::channel::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(write_temps(jobs));
                });
                rx.await.unwrap_or_default()
            },
            Message::Autosaved,
        )
    }

    /// Puts written auto-saves in place, unless their document changed or was saved since
    /// (that copy is out of date; the next tick tries again).
    fn autosaved(&mut self, written: Vec<Written>) {
        self.autosaving = false;
        let (mut saved, mut failed) = (0, None);
        for (path, version, tmp) in written {
            let history = if self.path.as_ref() == Some(&path) {
                Some(&mut self.ed.history)
            } else {
                self.tabs.iter_mut().flatten().find(|t| t.path.as_ref() == Some(&path)).map(|t| &mut t.ed.history)
            };
            let result = match (tmp, history) {
                (Ok(tmp), Some(h)) if h.version() == version && h.is_dirty() => jd_core::fs::commit(&tmp, &path).map(|()| h.mark_saved()).map_err(|e| e.to_string()),
                (Ok(tmp), _) => {
                    let _ = std::fs::remove_file(tmp);
                    continue;
                }
                (Err(e), _) => Err(e),
            };
            match result {
                Ok(()) => saved += 1,
                Err(e) => failed = Some(format!("Auto-save couldn't save {}: {e}", path.display())),
            }
        }
        if let Some(e) = failed {
            self.error(e);
        } else if saved > 0 {
            self.info(format!("Auto-saved {saved} file{}", if saved == 1 { "" } else { "s" }));
        }
    }

    /// The page a node is on.
    pub fn page_of(&self, id: NodeId) -> Option<NodeId> {
        self.doc().page_of(id)
    }

    /// Opens the Layers panel's rows down to `id`.
    fn reveal(&mut self, id: NodeId) {
        let mut at = id;
        while let Some(parent) = self.doc().parent(at) {
            self.expanded.insert(parent);
            at = parent;
        }
    }

    /// Layers whose name contains what's typed in search (any case), the current page's
    /// first, at most `limit`.
    pub fn search_results(&self, limit: usize) -> Vec<NodeId> {
        let Some(q) = self.search.as_deref().map(str::trim).filter(|q| !q.is_empty()) else { return Vec::new() };
        let q = q.to_lowercase();
        let doc = self.doc();
        let mut pages = doc.pages().to_vec();
        pages.sort_by_key(|&p| p != self.page);
        let mut out = Vec::new();
        for page in pages {
            let mut stack: Vec<NodeId> = doc.children(page).iter().rev().copied().collect();
            while let Some(id) = stack.pop() {
                if out.len() >= limit {
                    return out;
                }
                if doc.node(id).is_some_and(|n| n.name.to_lowercase().contains(&q)) {
                    out.push(id);
                }
                stack.extend(doc.children(id).iter().rev().copied());
            }
        }
        out
    }

    // ----- Camera -----------------------------------------------------------------------

    fn zoom_at(&mut self, factor: f64, at: Option<Point>) {
        let at = at.unwrap_or(Point::new(self.viewport.width / 2.0, self.viewport.height / 2.0));
        let anchor = self.camera.to_page(at);
        let zoom = (self.camera.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.camera = Camera { origin: kurbo::Point::new(anchor.x - at.x as f64 / zoom, anchor.y - at.y as f64 / zoom), zoom };
    }

    /// Fits the page's content (or the selection) in the view.
    fn zoom_fit(&mut self, selection: bool) {
        let doc = &self.ed.doc;
        let ids: Vec<NodeId> = if selection && !self.selection.is_empty() { self.selection.clone() } else { doc.children(self.page).to_vec() };
        let Some(b) = ids.iter().filter_map(|&id| doc.world_bounds(id)).reduce(|a, b| a.union(b)) else {
            self.camera = Camera { origin: kurbo::Point::new(-100.0, -100.0), zoom: 1.0 };
            return;
        };
        self.zoom_to(b, selection);
    }

    /// Fits a page rectangle in the view (zooming in past 100% only when `closer`).
    fn zoom_to(&mut self, b: Rect, closer: bool) {
        let selection = closer;
        let (vw, vh) = (self.viewport.width as f64, self.viewport.height as f64);
        if vw < 10.0 || vh < 10.0 {
            return;
        }
        let zoom = ((vw - 80.0) / b.width().max(1.0)).min((vh - 80.0) / b.height().max(1.0)).clamp(MIN_ZOOM, if selection { MAX_ZOOM } else { 1.0 });
        let c = b.center();
        self.camera = Camera { origin: kurbo::Point::new(c.x - vw / 2.0 / zoom, c.y - vh / 2.0 / zoom), zoom };
    }

    fn scroll(&mut self, delta: Vector, at: Point) {
        if self.modifiers.command() != self.prefs.scroll_zooms {
            self.zoom_at((delta.y as f64 / 300.0).exp(), Some(at));
        } else {
            let (dx, dy) = if self.modifiers.shift() { (delta.y, delta.x) } else { (delta.x, delta.y) };
            let z = self.camera.zoom;
            self.camera.origin = kurbo::Point::new(self.camera.origin.x - dx as f64 / z, self.camera.origin.y - dy as f64 / z);
        }
    }

    /// The page's background colour, which every render is drawn on.
    pub fn page_background(&self) -> Rgba {
        match self.doc().node(self.page).map(|n| &n.kind) {
            Some(NodeKind::Page { background }) => *background,
            _ => Rgba::from_srgb8(0x1E, 0x1E, 0x1E),
        }
    }

    /// What a render covers: the view plus a margin past each edge (so panning and zooming
    /// out uncover page that's already drawn while the next picture renders), as a page
    /// rectangle, the camera that puts its top-left corner at the picture's, and its size.
    fn render_area(&self) -> (Rect, Camera, Size) {
        let z = self.camera.zoom;
        let m = RENDER_MARGIN as f64;
        let size = Size::new(self.viewport.width + 2.0 * RENDER_MARGIN, self.viewport.height + 2.0 * RENDER_MARGIN);
        let origin = kurbo::Point::new(self.camera.origin.x - m / z, self.camera.origin.y - m / z);
        let view = Rect::new(origin.x, origin.y, origin.x + size.width as f64 / z, origin.y + size.height as f64 / z);
        (view, Camera { origin, zoom: z }, size)
    }

    /// Re-renders the canvas image if anything it shows changed.
    fn refresh(&mut self) -> Task<Message> {
        let key = (self.version, self.camera, self.viewport, self.scale_factor, self.page, self.anim_time());
        if self.rendered == Some(key) || self.rendering {
            return Task::none();
        }
        let (w, h) = (self.viewport.width as f64, self.viewport.height as f64);
        if w < 1.0 || h < 1.0 {
            return Task::none();
        }
        let (view, camera, size) = self.render_area();
        let opts = RenderOptions { scale: self.camera.zoom * self.scale_factor as f64, background: Some(self.page_background()) };
        self.rendered = Some(key);
        self.render_seq += 1;
        self.rendering = true;
        let seq = self.render_seq;
        // Off the UI thread, on a snapshot (cheap: nodes are shared), so input never waits.
        let (doc, page) = (self.doc().clone(), self.page);
        Task::perform(
            async move {
                let (tx, rx) = iced::futures::channel::oneshot::channel();
                std::thread::spawn(move || {
                    let pm = render_region(&doc, page, view, opts);
                    let _ = tx.send(pm.map(|pm| (pm.width(), pm.height(), pm.take())));
                });
                rx.await.ok().flatten()
            },
            move |px| Message::CanvasRendered(seq, camera, size, px),
        )
    }

    /// Whether the canvas has been rendered for the current view (for tests).
    #[cfg(test)]
    pub fn rendered(&self) -> bool {
        self.rendered.is_some()
    }

    // ----- Canvas input -----------------------------------------------------------------

    /// The selection box of `id` on screen (axis-aligned page bounds).
    pub fn screen_bounds(&self, id: NodeId) -> Option<iced::Rectangle> {
        let b = self.doc().world_bounds(id)?;
        let a = self.camera.to_screen(kurbo::Point::new(b.x0, b.y0));
        let c = self.camera.to_screen(kurbo::Point::new(b.x1, b.y1));
        Some(iced::Rectangle::new(a, Size::new(c.x - a.x, c.y - a.y)))
    }

    /// The selection's page box.
    pub fn selection_bounds(&self) -> Option<Rect> {
        self.selection.iter().filter_map(|&id| self.doc().world_bounds(id)).reduce(|a, b| a.union(b))
    }

    pub fn handle_at(&self, at: Point) -> Option<(NodeId, Handle)> {
        let [id] = self.selection[..] else { return None };
        self.handle_points(id).into_iter().find_map(|(h, p)| ((p.x - at.x).abs() <= 6.0 && (p.y - at.y).abs() <= 6.0).then_some((id, h)))
    }

    /// Where each resize handle of `id` sits on screen (turned with the layer).
    pub fn handle_points(&self, id: NodeId) -> Vec<(Handle, Point)> {
        let Some(n) = self.doc().node(id) else { return Vec::new() };
        let t = self.doc().world_transform(id);
        let (w, h) = (n.props.width, n.props.height);
        Handle::ALL.into_iter().map(|hd| {
            let (ax, ay) = hd.anchor();
            (hd, self.camera.to_screen(t * kurbo::Point::new(w * ax as f64, h * ay as f64)))
        }).collect()
    }

    /// The comment pin under a screen point, on this page.
    pub fn comment_at(&self, at: Point) -> Option<NodeId> {
        self.visible_comments().into_iter().rev().find_map(|(id, _, p)| (p.distance(at) <= PIN_RADIUS + 2.0).then_some(id))
    }

    /// This page's comments that show (resolved ones only when asked), numbered from 1,
    /// with their pins' screen positions.
    pub fn visible_comments(&self) -> Vec<(NodeId, usize, Point)> {
        self.doc()
            .comments()
            .iter()
            .filter(|(_, c)| c.page == self.page)
            .enumerate()
            .filter(|(_, (_, c))| self.show_resolved || !c.resolved)
            .map(|(i, (&id, c))| (id, i + 1, self.camera.to_screen(kurbo::Point::new(c.x, c.y))))
            .collect()
    }

    /// What a click at `at` selects (see [`pick`]).
    fn pick_at(&self, at: Point, deep: bool, double: bool) -> Option<NodeId> {
        let p = self.camera.to_page(at);
        let hits = self.doc().nodes_at(self.page, p, 4.0 / self.camera.zoom);
        pick(self.doc(), self.page, &hits, &self.selection, deep, double)
    }

    fn select(&mut self, id: NodeId, add: bool) {
        if add {
            if let Some(i) = self.selection.iter().position(|&s| s == id) {
                self.selection.remove(i);
            } else {
                self.selection.push(id);
            }
        } else {
            self.selection = vec![id];
        }
        self.drafts.clear();
        // Show the layer in the Layers panel.
        let mut cur = self.doc().parent(id);
        while let Some(p) = cur.filter(|&p| p != self.page) {
            self.expanded.insert(p);
            cur = self.doc().parent(p);
        }
    }

    fn press(&mut self, at: Point, button: mouse::Button) -> Task<Message> {
        let page = self.camera.to_page(at);
        if button == mouse::Button::Middle || self.space_held || self.tool == Tool::Hand {
            self.drag = Some(Drag::Pan { start: at, origin: self.camera.origin });
            return Task::none();
        }
        if button != mouse::Button::Left {
            return Task::none();
        }
        // Clicking anywhere else on the canvas finishes typing.
        self.commit_text();
        // Comment pins answer any tool; elsewhere a click closes the card.
        if let Some(c) = self.comment_at(at) {
            return self.handle(Message::CommentOpen(Some(c)));
        }
        if self.comment_new.is_some() || self.comment_open.is_some() {
            self.comment_new = None;
            self.comment_open = None;
            if self.tool != Tool::Comment {
                return Task::none();
            }
        }
        if self.tool == Tool::Comment {
            self.comment_new = Some(page);
            self.comment_draft.clear();
            return operation::focus(COMMENT_INPUT);
        }
        if self.tool == Tool::Pen {
            self.pen_press(page, at);
            return Task::none();
        }
        if let Some(ve) = self.vector_edit {
            if let Some((sub, idx, part)) = self.anchor_at(ve.id, at, ve.selected) {
                self.vector_edit = Some(VectorEdit { selected: Some((sub, idx)), ..ve });
                self.drag = Some(Drag::Anchor { id: ve.id, sub, idx, part });
                return Task::none();
            }
            // Clicking a segment adds a point there (and starts dragging it).
            if let Some(NodeKind::Vector { path }) = self.doc().node(ve.id).map(|n| &n.kind)
                && let Some(map) = self.anchors_to_screen(ve.id)
                && let Some((path, (sub, idx))) = pen::insert_at(path, map, kurbo::Point::new(at.x as f64, at.y as f64), 5.0)
            {
                self.run("Add point", &[Op::set(ve.id, Patch { path: Some(path), ..Patch::default() })]);
                self.vector_edit = Some(VectorEdit { selected: Some((sub, idx)), ..ve });
                self.drag = Some(Drag::Anchor { id: ve.id, sub, idx, part: Part::Point });
                return Task::none();
            }
            // Clicking away from the points leaves point editing.
            self.vector_edit = None;
        }
        let now = Instant::now();
        let double = self.last_click.is_some_and(|(t, p)| now - t < Duration::from_millis(400) && (p.x - at.x).abs() < 4.0 && (p.y - at.y).abs() < 4.0);
        self.last_click = Some((now, at));
        if self.tool.creates() {
            self.drag = Some(Drag::Create { tool: self.tool, start: page, now: page });
            return Task::none();
        }
        if let Some((id, handle)) = self.handle_at(at)
            && let Some(n) = self.doc().node(id).filter(|n| n.props.rotation != 0.0)
        {
            let to_local = self.doc().world_transform(id).inverse();
            let place = jd_vector::Document::local_transform(n);
            self.drag = Some(Drag::ResizeRotated { id, handle, start: page, to_local, place, size: (n.props.width, n.props.height), started: false });
            return Task::none();
        }
        if let Some((id, handle)) = self.handle_at(at) {
            let n = self.doc().node(id).expect("selected");
            let to_parent = n.parent.map_or(Affine::IDENTITY, |p| self.doc().world_transform(p).inverse());
            let rect = Rect::new(n.props.x, n.props.y, n.props.x + n.props.width, n.props.y + n.props.height);
            let targets = snap::targets(self.doc(), &[id]);
            self.drag = Some(Drag::Resize { id, handle, start: page, rect, to_parent, started: false, targets });
            return Task::none();
        }
        if let Some(id) = self.rotate_at(at) {
            let n = self.doc().node(id).expect("selected");
            let half = Vec2::new(n.props.width / 2.0, n.props.height / 2.0);
            let center_parent = jd_vector::Document::local_transform(n) * half.to_point();
            let center_page = self.doc().world_transform(id) * half.to_point();
            let a0 = (page - center_page).atan2();
            self.drag = Some(Drag::Rotate { id, center_page, center_parent, a0, rot0: n.props.rotation, half });
            return Task::none();
        }
        let shift = self.modifiers.shift();
        match self.pick_at(at, self.modifiers.command(), double) {
            // Double-clicking a selected text layer types into it.
            Some(id) if double && self.selection == [id] && self.is_text(id) => return self.start_text_edit(id),
            // And a selected vector edits its points.
            Some(id) if double && self.selection == [id] && self.is_vector(id) => {
                self.vector_edit = Some(VectorEdit { id, selected: None });
            }
            Some(id) => {
                if shift {
                    self.select(id, true);
                } else if !self.selection.contains(&id) {
                    self.select(id, false);
                }
                let items = self.movable();
                let ids: Vec<NodeId> = items.iter().map(|i| i.0).collect();
                let bounds = ids.iter().filter_map(|&id| self.doc().world_bounds(id)).reduce(|a, b| a.union(b)).unwrap_or_default();
                let targets = snap::targets(self.doc(), &ids);
                self.drag = Some(Drag::Move { start: page, items, started: false, bounds, targets });
            }
            None => {
                if !shift {
                    self.selection.clear();
                }
                self.drag = Some(Drag::Marquee { start: page, now: page });
            }
        }
        Task::none()
    }

    fn is_vector(&self, id: NodeId) -> bool {
        self.doc().node(id).is_some_and(|n| matches!(n.kind, NodeKind::Vector { .. })) && !self.doc().is_inside_instance(id)
    }

    /// The page corners of a layer, on screen (rotated layers aren't boxes on screen).
    pub fn screen_corners(&self, id: NodeId) -> Option<[Point; 4]> {
        let n = self.doc().node(id)?;
        let t = self.doc().world_transform(id);
        let (w, h) = (n.props.width, n.props.height);
        Some([(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].map(|(x, y)| self.camera.to_screen(t * kurbo::Point::new(x, y))))
    }

    /// Maps a layer's own space to the screen.
    pub fn node_to_screen(&self, id: NodeId) -> Affine {
        let c = self.camera;
        Affine::scale(c.zoom) * Affine::translate(-c.origin.to_vec2()) * self.doc().world_transform(id)
    }

    /// Maps a vector's anchor space to the screen.
    pub fn anchors_to_screen(&self, id: NodeId) -> Option<Affine> {
        let n = self.doc().node(id)?;
        let NodeKind::Vector { path } = &n.kind else { return None };
        Some(self.node_to_screen(id) * pen::base_scale(n, path))
    }

    fn anchor_at(&self, id: NodeId, at: Point, selected: Option<(usize, usize)>) -> Option<(usize, usize, Part)> {
        let NodeKind::Vector { path } = &self.doc().node(id)?.kind else { return None };
        pen::hit(path, self.anchors_to_screen(id)?, kurbo::Point::new(at.x as f64, at.y as f64), selected, 6.0)
    }

    /// The rotate zone just outside a corner of the single selected layer.
    pub fn rotate_at(&self, at: Point) -> Option<NodeId> {
        let [id] = self.selection[..] else { return None };
        let n = self.doc().node(id)?;
        let local = self.doc().world_transform(id).inverse() * self.camera.to_page(at);
        if (0.0..=n.props.width).contains(&local.x) && (0.0..=n.props.height).contains(&local.y) {
            return None;
        }
        let corners = self.screen_corners(id)?;
        corners.iter().any(|c| (7.0..=22.0).contains(&c.distance(at))).then_some(id)
    }

    // ----- Pen ---------------------------------------------------------------------------

    fn pen_press(&mut self, page: kurbo::Point, at: Point) {
        let close = self.pen.as_ref().is_some_and(|p| {
            p.anchors.len() >= 2 && self.camera.to_screen(kurbo::Point::new(p.anchors[0].p[0], p.anchors[0].p[1])).distance(at) <= 8.0
        });
        if close {
            self.finish_pen(true);
            return;
        }
        let pen = self.pen.get_or_insert_with(PenPath::default);
        pen.anchors.push(jd_vector::Anchor::corner(page.x.round(), page.y.round()));
        pen.dragging = true;
    }

    /// Turns the Pen's path into a vector layer (two points or more).
    pub fn finish_pen(&mut self, closed: bool) {
        let Some(pen) = self.pen.take() else { return };
        if pen.anchors.len() < 2 {
            return;
        }
        let first = kurbo::Point::new(pen.anchors[0].p[0], pen.anchors[0].p[1]);
        let parent = self.frame_at(first);
        let to_local = self.doc().world_transform(parent).inverse();
        let (x, y, path) = pen::vector_from(&pen.anchors, closed, to_local);
        let n = self.doc().children(parent).len() + 1;
        let spec = NodeSpec::vector(&format!("Vector {n}"), path).at(round2(x), round2(y));
        if let Some(done) = self.run("Pen", &[Op::create(parent, spec)]) {
            self.select(done.created[0], false);
            self.tool = Tool::Move;
        }
    }

    /// The frame new layers drawn at `p` go into (else the page).
    fn frame_at(&self, p: kurbo::Point) -> NodeId {
        let doc = self.doc();
        doc.nodes_at(self.page, p, 0.0)
            .into_iter()
            .find(|&id| doc.node(id).is_some_and(|n| matches!(n.kind, NodeKind::Frame | NodeKind::Section | NodeKind::Component { .. })) && !doc.is_inside_instance(id))
            .unwrap_or(self.page)
    }

    fn is_text(&self, id: NodeId) -> bool {
        self.doc().node(id).is_some_and(|n| matches!(n.kind, NodeKind::Text { .. }))
    }

    fn start_text_edit(&mut self, id: NodeId) -> Task<Message> {
        self.commit_text();
        let Some(NodeKind::Text { text }) = self.doc().node(id).map(|n| &n.kind) else { return Task::none() };
        let mut content = text_editor::Content::with_text(&text.content);
        content.perform(text_editor::Action::SelectAll);
        self.select(id, false);
        self.text_edit = Some((id, content));
        self.drag = None;
        operation::focus(TEXT_EDITOR)
    }

    /// Writes the typed text to the layer (one undo step); empty text removes the layer.
    pub fn commit_text(&mut self) {
        let Some((id, content)) = self.text_edit.take() else { return };
        let mut typed = content.text();
        if typed.ends_with('\n') {
            typed.pop();
        }
        let Some(NodeKind::Text { text }) = self.doc().node(id).map(|n| &n.kind) else { return };
        if typed.trim().is_empty() {
            if self.run("Delete empty text", &[Op::Delete { id: id.into() }]).is_some() {
                self.selection.retain(|&s| s != id);
            }
        } else if typed != text.content {
            self.run("Edit text", &[Op::set(id, Patch { text: Some(typed), ..Patch::default() })]);
        }
    }

    /// The selected nodes a drag can move (auto layout places the others).
    fn movable(&self) -> Vec<(NodeId, f64, f64, Affine)> {
        let doc = self.doc();
        self.selection
            .iter()
            .filter_map(|&id| {
                let n = doc.node(id)?;
                let parent = n.parent?;
                let p = doc.node(parent)?;
                if p.props.layout.is_some() && !n.props.absolute {
                    return None;
                }
                Some((id, n.props.x, n.props.y, doc.world_transform(parent).inverse()))
            })
            .collect()
    }

    fn drag_to(&mut self, at: Point) {
        let page = self.camera.to_page(at);
        if let Some(Drag::Move { start, started, .. } | Drag::Resize { start, started, .. } | Drag::ResizeRotated { start, started, .. }) = &mut self.drag
            && !*started
        {
            if (page - *start).hypot() * self.camera.zoom < DRAG_THRESHOLD {
                return;
            }
            *started = true;
        }
        if self.tool == Tool::Pen
            && let Some(pen) = &mut self.pen
        {
            if pen.dragging
                && let Some(last) = pen.anchors.last_mut()
            {
                let a = kurbo::Point::new(last.p[0], last.p[1]);
                if (page - a).hypot() * self.camera.zoom > 2.0 {
                    let mirror = a + (a - page);
                    last.handle_out = Some([page.x, page.y]);
                    last.handle_in = Some([mirror.x, mirror.y]);
                }
            }
            pen.cursor = Some(page);
            return;
        }
        let Some(drag) = self.drag.clone() else {
            let hover = if self.tool == Tool::Move { self.pick_at(at, self.modifiers.command(), false) } else { None };
            self.hover = hover;
            return;
        };
        match drag {
            Drag::Pan { start, origin } => {
                let z = self.camera.zoom;
                self.camera.origin = kurbo::Point::new(origin.x - (at.x - start.x) as f64 / z, origin.y - (at.y - start.y) as f64 / z);
            }
            Drag::Move { start, items, bounds, targets, .. } => {
                if items.is_empty() {
                    if !self.selection.is_empty() {
                        self.error("Auto layout places this layer; change its order in the Layers panel".into());
                    }
                    return;
                }
                let mut d = page - start;
                // Shift keeps to one axis.
                if self.modifiers.shift() {
                    if d.x.abs() > d.y.abs() {
                        d.y = 0.0;
                    } else {
                        d.x = 0.0;
                    }
                }
                // Snap to whole pixels first, then to nearby layers (Ctrl turns snapping off).
                d = Vec2::new((bounds.x0 + d.x).round() - bounds.x0, (bounds.y0 + d.y).round() - bounds.y0);
                self.guides.clear();
                if !self.modifiers.command() {
                    let s = snap::snap(bounds + d, Edges::ALL, &targets, SNAP / self.camera.zoom);
                    d += Vec2::new(s.dx, s.dy);
                    self.guides = s.guides;
                }
                let ops: Vec<Op> = items
                    .iter()
                    .map(|(id, x, y, to_parent)| {
                        let ld = to_parent.as_coeffs();
                        // Only the linear part applies to a displacement.
                        let dx = ld[0] * d.x + ld[2] * d.y;
                        let dy = ld[1] * d.x + ld[3] * d.y;
                        Op::set(*id, Patch { x: Some(round2(x + dx)), y: Some(round2(y + dy)), ..Patch::default() })
                    })
                    .collect();
                self.run_gesture("Move", &ops);
            }
            Drag::Resize { id, handle, start, rect, to_parent, targets, .. } => {
                let c = to_parent.as_coeffs();
                let mut d = page - start;
                self.guides.clear();
                // Snap the dragged edges (not with Shift's fixed ratio, or Ctrl).
                if !self.modifiers.shift() && !self.modifiers.command() {
                    let from_parent = to_parent.inverse();
                    let moved = resize_rect(rect, handle, local_vec(c, d), false);
                    let pr = from_parent.transform_rect_bbox(moved);
                    let (ax, ay) = handle.anchor();
                    let edges = Edges { x: [ax == 0.0, false, ax == 1.0], y: [ay == 0.0, false, ay == 1.0] };
                    let s = snap::snap(pr, edges, &targets, SNAP / self.camera.zoom);
                    d += Vec2::new(s.dx, s.dy);
                    self.guides = s.guides;
                }
                let r = resize_rect(rect, handle, local_vec(c, d), self.modifiers.shift());
                let ops = [
                    Op::Resize { id: id.into(), width: r.width().round(), height: r.height().round() },
                    Op::set(id, Patch { x: Some(r.x0.round()), y: Some(r.y0.round()), ..Patch::default() }),
                ];
                self.run_gesture("Resize", &ops);
            }
            Drag::ResizeRotated { id, handle, start, to_local, place, size, .. } => {
                // In the layer's own (unturned) space, then back to where its corner goes.
                let c = to_local.as_coeffs();
                let d = local_vec(c, page - start);
                let r = resize_rect(Rect::new(0.0, 0.0, size.0, size.1), handle, d, self.modifiers.shift());
                let o = place * kurbo::Point::new(r.x0, r.y0);
                let ops = [
                    Op::Resize { id: id.into(), width: r.width().round(), height: r.height().round() },
                    Op::set(id, Patch { x: Some(round2(o.x)), y: Some(round2(o.y)), ..Patch::default() }),
                ];
                self.run_gesture("Resize", &ops);
            }
            Drag::Marquee { start, .. } => self.drag = Some(Drag::Marquee { start, now: page }),
            Drag::Rotate { id, center_page, center_parent, a0, rot0, half } => {
                let a = (page - center_page).atan2();
                let mut rot = rot0 - (a - a0).to_degrees();
                if self.modifiers.shift() {
                    rot = (rot / 15.0).round() * 15.0;
                }
                rot = round2(((rot + 180.0).rem_euclid(360.0)) - 180.0);
                let off = Affine::rotate(-rot.to_radians()) * half.to_point();
                let at = center_parent - off.to_vec2();
                self.run_gesture("Rotate", &[Op::set(id, Patch { rotation: Some(rot), x: Some(round2(at.x)), y: Some(round2(at.y)), ..Patch::default() })]);
            }
            Drag::Anchor { id, sub, idx, part } => {
                let Some(n) = self.doc().node(id) else { return };
                let NodeKind::Vector { path } = &n.kind else { return };
                let to_anchor = (self.doc().world_transform(id) * pen::base_scale(n, path)).inverse();
                let q = to_anchor * page;
                let path = pen::moved(path, sub, idx, part, [round2(q.x), round2(q.y)]);
                self.run_gesture("Edit points", &[Op::set(id, Patch { path: Some(path), ..Patch::default() })]);
            }
            Drag::Create { tool, start, .. } => self.drag = Some(Drag::Create { tool, start, now: page }),
        }
    }

    fn release(&mut self, at: Point) -> Task<Message> {
        let page = self.camera.to_page(at);
        if let Some(pen) = &mut self.pen {
            pen.dragging = false;
        }
        let Some(drag) = self.drag.take() else { return Task::none() };
        match drag {
            Drag::Move { .. } | Drag::Resize { .. } | Drag::ResizeRotated { .. } | Drag::Rotate { .. } => {
                self.ed.end_gesture();
                self.guides.clear();
            }
            Drag::Anchor { id, .. } => {
                // Fit the layer's box to the moved points, in the same undo step.
                if let Some(patch) = self.doc().node(id).and_then(pen::refit) {
                    self.run_gesture("Edit points", &[Op::set(id, patch)]);
                }
                self.ed.end_gesture();
            }
            Drag::Pan { .. } => {}
            Drag::Marquee { start, .. } => {
                let r = Rect::from_points(start, page);
                if r.width() * self.camera.zoom < 3.0 && r.height() * self.camera.zoom < 3.0 {
                    return Task::none();
                }
                // Inside a top-level frame, select its children; otherwise top-level nodes.
                let scope = self
                    .doc()
                    .children(self.page)
                    .iter()
                    .rev()
                    .copied()
                    .find(|&c| self.doc().node(c).is_some_and(|n| n.kind.is_container()) && self.doc().world_bounds(c).is_some_and(|b| b.contains(start)))
                    .unwrap_or(self.page);
                for id in self.doc().children_in_rect(scope, r, false) {
                    if !self.selection.contains(&id) && !self.doc().node(id).is_some_and(|n| n.props.locked) {
                        self.selection.push(id);
                    }
                }
            }
            Drag::Create { tool, start, .. } => return self.create(tool, start, page),
        }
        Task::none()
    }

    /// Where a line being drawn ends: Shift keeps it to 45 degree steps.
    pub fn line_end(&self, start: kurbo::Point, now: kurbo::Point) -> kurbo::Point {
        let d = now - start;
        if !self.modifiers.shift() || d.hypot() == 0.0 {
            return now;
        }
        let step = std::f64::consts::FRAC_PI_4;
        let a = (d.atan2() / step).round() * step;
        start + Vec2::from_angle(a) * d.hypot()
    }

    fn create(&mut self, tool: Tool, start: kurbo::Point, end: kurbo::Point) -> Task<Message> {
        let mut r = Rect::from_points(start, end);
        let clicked = r.width() * self.camera.zoom < 3.0 && r.height() * self.camera.zoom < 3.0;
        if tool == Tool::Zoom {
            if clicked {
                let f = if self.modifiers.alt() { 0.5 } else { 2.0 };
                self.zoom_at(f, Some(self.camera.to_screen(start)));
            } else {
                self.zoom_to(r, true);
            }
            return Task::none();
        }
        if tool == Tool::Line {
            let end = if clicked { start + Vec2::new(100.0, 0.0) } else { self.line_end(start, end) };
            let parent = self.frame_at(start);
            let to_local = self.doc().world_transform(parent).inverse();
            let (a, b) = (to_local * start, to_local * end);
            let d = b - a;
            let n = self.doc().children(parent).len() + 1;
            let mut spec = NodeSpec::new(&format!("Line {n}"), NodeKind::Line).size(round2(d.hypot()), 0.0).at(round2(a.x), round2(a.y));
            spec.props.rotation = round2(-d.atan2().to_degrees());
            if let Some(done) = self.run("Add line", &[Op::create(parent, spec)]) {
                self.select(done.created[0], false);
                self.tool = Tool::Move;
            }
            return Task::none();
        }
        if clicked {
            r = Rect::from_origin_size(start, (100.0, 100.0));
        }
        // Into the frame under the start point, like Figma.
        let parent = self.frame_at(start);
        let doc = self.doc();
        let to_local = doc.world_transform(parent).inverse();
        let at = to_local * kurbo::Point::new(r.x0, r.y0);
        let (w, h) = (r.width().round(), r.height().round());
        let n = doc.children(parent).len() + 1;
        let spec = match tool {
            Tool::Frame => NodeSpec::frame(&format!("Frame {n}"), w, h),
            Tool::Rectangle => NodeSpec::rect(&format!("Rectangle {n}"), w, h),
            Tool::Ellipse => NodeSpec::ellipse(&format!("Ellipse {n}"), w, h),
            Tool::Text => NodeSpec::text("Text", "Text", TextStyle { size: 16.0, ..TextStyle::default() }),
            Tool::Move | Tool::Hand | Tool::Pen | Tool::Line | Tool::Comment | Tool::Zoom => return Task::none(),
        }
        .at(at.x.round(), at.y.round());
        if let Some(done) = self.run(&format!("Add {}", tool.tip().split(' ').next().unwrap_or("layer")), &[Op::create(parent, spec)]) {
            self.select(done.created[0], false);
            self.tool = Tool::Move;
            if tool == Tool::Text {
                return self.start_text_edit(done.created[0]);
            }
        }
        Task::none()
    }

    // ----- For the panels ---------------------------------------------------------------

    /// The current text of a value box: what's being typed, or the value.
    pub fn draft(&self, f: &Field, value: impl FnOnce() -> String) -> String {
        self.drafts.get(f).cloned().unwrap_or_else(value)
    }

    /// Component properties of the selected instance: (name, definition, current value).
    pub fn instance_props(&self, id: NodeId) -> Vec<(String, PropDef, PropValue)> {
        let doc = self.doc();
        let Some(NodeKind::Instance { component, values, .. }) = doc.node(id).map(|n| &n.kind) else { return Vec::new() };
        let Some(NodeKind::Component { properties, .. }) = doc.node(*component).map(|n| &n.kind) else { return Vec::new() };
        properties
            .iter()
            .map(|(k, d)| (k.clone(), d.clone(), values.get(k).cloned().unwrap_or_else(|| d.default_value())))
            .collect()
    }
}

/// What clicking selects, given the hits under the pointer (topmost, deepest first):
/// - with `deep` (Ctrl), the deepest layer;
/// - otherwise a child of a top-level frame (frames act as artboards), or the top-level node;
/// - staying at the level of the current selection: a sibling of a selected layer is picked
///   directly;
/// - a double-click goes one level deeper than the current selection.
pub fn pick(doc: &Document, page: NodeId, hits: &[NodeId], selection: &[NodeId], deep: bool, double: bool) -> Option<NodeId> {
    let &h = hits.first()?;
    if deep {
        return Some(h);
    }
    let mut chain = vec![h];
    let mut cur = doc.parent(h);
    while let Some(c) = cur.filter(|&c| c != page) {
        chain.push(c);
        cur = doc.parent(c);
    }
    // chain: deepest first, top-level last.
    if double && let Some(i) = chain.iter().position(|c| selection.contains(c)) {
        return Some(chain[i.saturating_sub(1)]);
    }
    for (i, &c) in chain.iter().enumerate() {
        let parent = doc.parent(c);
        if selection.iter().any(|&s| s != c && doc.parent(s) == parent) || selection.contains(&c) {
            return Some(chain[i]);
        }
    }
    let top = *chain.last()?;
    let artboard = doc.node(top).is_some_and(|n| n.kind.is_frame_like() || matches!(n.kind, NodeKind::Section));
    if artboard && chain.len() >= 2 { Some(chain[chain.len() - 2]) } else { Some(top) }
}

/// A box after dragging one of its handles by `d` (parent space); `keep_ratio` with Shift.
pub fn resize_rect(r: Rect, h: Handle, d: Vec2, keep_ratio: bool) -> Rect {
    let (ax, ay) = h.anchor();
    let (mut x0, mut y0, mut x1, mut y1) = (r.x0, r.y0, r.x1, r.y1);
    if ax == 0.0 {
        x0 += d.x;
    } else if ax == 1.0 {
        x1 += d.x;
    }
    if ay == 0.0 {
        y0 += d.y;
    } else if ay == 1.0 {
        y1 += d.y;
    }
    let mut out = Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1));
    if keep_ratio && r.height() > 0.0 && ax != 0.5 && ay != 0.5 {
        let ratio = r.width() / r.height();
        let w = out.width().max(out.height() * ratio);
        let h = w / ratio;
        out = Rect::from_origin_size((if ax == 0.0 { out.x1 - w } else { out.x0 }, if ay == 0.0 { out.y1 - h } else { out.y0 }), (w, h));
    }
    out
}

/// The open document, for agents connected over MCP: the same tools as headless mode, with
/// every change an undo step here and visible at once.
impl blobr_mcp::Target for Blobr {
    fn doc(&self) -> &Document {
        &self.ed.doc
    }

    fn apply(&mut self, label: &str, ops: &[Op]) -> Result<jd_vector::Applied, String> {
        if ops.is_empty() {
            return Ok(jd_vector::Applied::default());
        }
        let done = self.ed.apply(label, ops, &CosmicMeasure).map_err(|e| e.to_string())?;
        self.after_change();
        self.info(format!("Agent: {label}"));
        Ok(done)
    }

    fn undo(&mut self) -> Result<String, String> {
        let label = self.ed.undo().ok_or("nothing to undo")?;
        self.after_history(format!("Agent undid {label}"));
        Ok(label)
    }

    fn path(&self) -> Option<PathBuf> {
        self.path.clone()
    }

    fn dirty(&self) -> bool {
        self.ed.history.is_dirty()
    }

    fn new_document(&mut self, _path: Option<PathBuf>) -> Result<(), String> {
        Err("in the app, start new documents there".into())
    }

    fn open(&mut self, _path: &std::path::Path) -> Result<(), String> {
        Err("in the app, open files there".into())
    }

    fn save(&mut self, path: Option<&std::path::Path>) -> Result<PathBuf, String> {
        let path = path.map(|p| p.to_path_buf()).or_else(|| self.path.clone()).ok_or("this document hasn't been saved yet: give save_document a path")?;
        self.save_doc(&path)?;
        self.info(format!("Agent saved {}", path.display()));
        Ok(path)
    }

    fn live(&self) -> bool {
        true
    }

    fn selection(&self) -> Result<Vec<NodeId>, String> {
        Ok(self.selection.clone())
    }

    fn select(&mut self, ids: &[NodeId]) -> Result<(), String> {
        let doc = &self.ed.doc;
        if ids.iter().any(|&id| doc.node(id).is_none_or(|n| n.is_page())) {
            return Err("only layers can be selected (pages can't)".into());
        }
        if let Some(page) = ids.first().and_then(|&id| doc.page_of(id)) {
            self.page = page;
        }
        self.selection = ids.to_vec();
        Ok(())
    }

    fn focus(&mut self, id: NodeId) -> Result<(), String> {
        let doc = &self.ed.doc;
        if doc.node(id).is_some_and(|n| n.is_page()) {
            self.page = id;
            self.zoom_fit(false);
            return Ok(());
        }
        let b = doc.world_bounds(id).ok_or("that node has no size")?;
        self.page = doc.page_of(id).ok_or("that node isn't on a page")?;
        self.zoom_to(b, true);
        Ok(())
    }

    fn view_png(&mut self) -> Result<Vec<u8>, String> {
        let (w, h) = (self.viewport.width as f64, self.viewport.height as f64);
        let view = Rect::new(self.camera.origin.x, self.camera.origin.y, self.camera.origin.x + w / self.camera.zoom, self.camera.origin.y + h / self.camera.zoom);
        let background = match self.doc().node(self.page).map(|n| &n.kind) {
            Some(NodeKind::Page { background }) => *background,
            _ => Rgba::from_srgb8(0x1E, 0x1E, 0x1E),
        };
        let pm = render_region(self.doc(), self.page, view, RenderOptions { scale: self.camera.zoom, background: Some(background) }).ok_or("the canvas has no size yet")?;
        pm.encode_png().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use jd_vector::{ApproxMeasure, NodeSpec};

    use super::*;

    fn app() -> Blobr {
        let (mut app, _) = Blobr::boot();
        app.viewport = Size::new(800.0, 600.0);
        app.camera = Camera { origin: kurbo::Point::new(0.0, 0.0), zoom: 1.0 };
        app
    }

    #[test]
    fn drawing_a_frame_then_a_rectangle_inside_it() {
        let mut app = app();
        let _ = app.update(Message::Tool(Tool::Frame));
        let _ = app.update(Message::CanvasPress { at: Point::new(10.0, 10.0), button: mouse::Button::Left });
        let _ = app.update(Message::CanvasMove(Point::new(210.0, 160.0)));
        let _ = app.update(Message::CanvasRelease(Point::new(210.0, 160.0)));
        let frame = app.selection[0];
        let f = app.doc().node(frame).unwrap();
        assert_eq!((f.props.x, f.props.y, f.props.width, f.props.height), (10.0, 10.0, 200.0, 150.0));
        assert_eq!(app.tool, Tool::Move, "back to Move after drawing");

        let _ = app.update(Message::Tool(Tool::Rectangle));
        let _ = app.update(Message::CanvasPress { at: Point::new(30.0, 30.0), button: mouse::Button::Left });
        let _ = app.update(Message::CanvasRelease(Point::new(30.0, 30.0)));
        let rect = app.selection[0];
        assert_eq!(app.doc().parent(rect), Some(frame), "drawn into the frame under the pointer");
        assert_eq!(app.doc().node(rect).unwrap().props.x, 20.0, "positioned in the frame's space");
        assert!(app.rendered());
    }

    #[test]
    fn a_drag_moves_and_is_one_undo_step() {
        let mut app = app();
        let p = app.page;
        let r = app.run("Add", &[Op::create(p, NodeSpec::rect("R", 50.0, 50.0).at(100.0, 100.0))]).unwrap().created[0];
        let _ = app.update(Message::CanvasPress { at: Point::new(120.0, 120.0), button: mouse::Button::Left });
        assert_eq!(app.selection, vec![r]);
        for i in 1..=10 {
            let _ = app.update(Message::CanvasMove(Point::new(120.0 + i as f32 * 3.0, 120.0)));
        }
        let _ = app.update(Message::CanvasRelease(Point::new(150.0, 120.0)));
        assert_eq!(app.doc().node(r).unwrap().props.x, 130.0);
        let _ = app.update(Message::Undo);
        assert_eq!(app.doc().node(r).unwrap().props.x, 100.0, "the whole drag undid at once");
    }

    #[test]
    fn clicks_pick_artboard_children_and_double_click_goes_deeper() {
        let mut doc = Document::new();
        let page = doc.pages()[0];
        let done = doc
            .apply(
                &[
                    Op::create_as("screen", page, NodeSpec::frame("Screen", 300.0, 300.0)),
                    Op::create_as("card", "screen", NodeSpec::frame("Card", 200.0, 200.0).at(10.0, 10.0)),
                    Op::create_as("dot", "card", NodeSpec::ellipse("Dot", 20.0, 20.0).at(10.0, 10.0)),
                ],
                &ApproxMeasure,
            )
            .unwrap();
        let id = |k| done.id(k).unwrap();
        let hits = doc.nodes_at(page, kurbo::Point::new(25.0, 25.0), 0.0);
        assert_eq!(pick(&doc, page, &hits, &[], false, false), Some(id("card")));
        assert_eq!(pick(&doc, page, &hits, &[], true, false), Some(id("dot")), "Ctrl picks the deepest");
        assert_eq!(pick(&doc, page, &hits, &[id("card")], false, true), Some(id("dot")), "double-click goes in");
        assert_eq!(pick(&doc, page, &hits, &[id("dot")], false, false), Some(id("dot")), "stays at that level");
    }

    #[test]
    fn resize_handles_and_typed_values() {
        let r = resize_rect(Rect::new(0.0, 0.0, 100.0, 50.0), Handle::TopLeft, Vec2::new(10.0, 10.0), false);
        assert_eq!(r, Rect::new(10.0, 10.0, 100.0, 50.0));
        let flipped = resize_rect(Rect::new(0.0, 0.0, 100.0, 50.0), Handle::Right, Vec2::new(-150.0, 0.0), false);
        assert_eq!(flipped, Rect::new(-50.0, 0.0, 0.0, 50.0));

        let mut app = app();
        let p = app.page;
        let r = app.run("Add", &[Op::create(p, NodeSpec::rect("R", 50.0, 50.0))]).unwrap().created[0];
        app.select(r, false);
        let _ = app.update(Message::FieldInput(Field::W, "120".into()));
        let _ = app.update(Message::FieldSubmit(Field::W));
        let _ = app.update(Message::FieldInput(Field::Fill(0), "#4C8DFF".into()));
        let _ = app.update(Message::FieldSubmit(Field::Fill(0)));
        let n = app.doc().node(r).unwrap();
        assert_eq!(n.props.width, 120.0);
        assert_eq!(n.props.fills, vec![Paint::hex("#4C8DFF")]);
        let _ = app.update(Message::FieldInput(Field::X, "abc".into()));
        let _ = app.update(Message::FieldSubmit(Field::X));
        assert!(app.status.error);
    }

    #[test]
    fn half_typed_values_and_click_jitter_dont_leak() {
        let mut app = app();
        let p = app.page;
        let r = app.run("Add", &[Op::create(p, NodeSpec::rect("R", 50.0, 50.0).at(100.0, 100.0))]).unwrap().created[0];
        app.select(r, false);
        let _ = app.update(Message::FieldInput(Field::W, "999".into()));
        let _ = app.update(Message::Deselect);
        assert!(app.drafts.is_empty(), "a draft for one layer must not show on the next");

        // A click with a pixel of jitter selects without moving or adding an undo step.
        let steps = app.ed.history.labels().0.len();
        let _ = app.update(Message::CanvasPress { at: Point::new(120.0, 120.0), button: mouse::Button::Left });
        let _ = app.update(Message::CanvasMove(Point::new(121.0, 120.0)));
        let _ = app.update(Message::CanvasRelease(Point::new(121.0, 120.0)));
        assert_eq!(app.doc().node(r).unwrap().props.x, 100.0);
        assert_eq!(app.ed.history.labels().0.len(), steps);
        assert_eq!(app.selection, vec![r]);
    }

    fn three_rects(app: &mut Blobr) -> Vec<NodeId> {
        let p = app.page;
        app.run(
            "Add",
            &[
                Op::create(p, NodeSpec::rect("A", 50.0, 50.0).at(100.0, 100.0)),
                Op::create(p, NodeSpec::rect("B", 50.0, 50.0).at(300.0, 100.0)),
                Op::create(p, NodeSpec::rect("C", 50.0, 50.0).at(100.0, 300.0)),
            ],
        )
        .unwrap()
        .created
    }

    fn drag(app: &mut Blobr, from: Point, to: Point) {
        let _ = app.update(Message::CanvasPress { at: from, button: mouse::Button::Left });
        let _ = app.update(Message::CanvasMove(to));
        let _ = app.update(Message::CanvasRelease(to));
    }

    #[test]
    fn moving_snaps_to_neighbours_with_guides_unless_ctrl() {
        let mut app = app();
        let ids = three_rects(&mut app);
        // Drag B so its top lands 4px below A's top: snaps back in line.
        let _ = app.update(Message::CanvasPress { at: Point::new(320.0, 120.0), button: mouse::Button::Left });
        let _ = app.update(Message::CanvasMove(Point::new(340.0, 124.0)));
        assert!(!app.guides.is_empty(), "a guide shows while snapped");
        let _ = app.update(Message::CanvasRelease(Point::new(340.0, 124.0)));
        let b = &app.doc().node(ids[1]).unwrap().props;
        assert_eq!((b.x, b.y), (320.0, 100.0));
        assert!(app.guides.is_empty());

        app.modifiers = keyboard::Modifiers::CTRL;
        drag(&mut app, Point::new(330.0, 120.0), Point::new(330.0, 124.0));
        assert_eq!(app.doc().node(ids[1]).unwrap().props.y, 104.0, "Ctrl turns snapping off");
    }

    #[test]
    fn group_frame_ungroup_and_restack_from_the_app() {
        let mut app = app();
        let ids = three_rects(&mut app);
        app.selection = vec![ids[0], ids[1]];
        let _ = app.update(Message::Group);
        let g = app.selection[0];
        assert!(matches!(app.doc().node(g).unwrap().kind, NodeKind::Group));
        assert_eq!(app.doc().children(g), &ids[..2]);
        let _ = app.update(Message::Ungroup);
        assert_eq!(app.selection, ids[..2].to_vec());
        assert!(!app.doc().contains(g));

        app.selection = vec![ids[0]];
        let _ = app.update(Message::Reorder(Order::Front));
        assert_eq!(app.doc().children(app.page).last(), Some(&ids[0]));

        app.selection = vec![ids[2], ids[0]];
        let _ = app.update(Message::FrameSelection);
        let f = app.doc().node(app.selection[0]).unwrap();
        assert_eq!((f.props.x, f.props.y, f.props.width, f.props.height), (100.0, 100.0, 50.0, 250.0));
    }

    #[test]
    fn dragging_layers_in_the_panel_and_renaming() {
        let mut app = app();
        let ids = three_rects(&mut app);
        let p = app.page;
        let f = app.run("Frame", &[Op::create(p, NodeSpec::frame("F", 400.0, 400.0).at(50.0, 50.0))]).unwrap().created[0];
        // A into F (middle of its row): stays where it is on the page.
        let _ = app.update(Message::LayerPress(ids[0]));
        let _ = app.update(Message::LayerHover(f, crate::view::LAYER_ROW / 2.0));
        let _ = app.update(Message::LayerRelease);
        assert_eq!(app.doc().parent(ids[0]), Some(f));
        assert_eq!(app.doc().world_bounds(ids[0]).unwrap().x0, 100.0);
        // C above B (top of B's row): one higher in the stack than B.
        let _ = app.update(Message::LayerPress(ids[2]));
        let _ = app.update(Message::LayerHover(ids[1], 2.0));
        let _ = app.update(Message::LayerRelease);
        let kids = app.doc().children(p);
        assert_eq!(kids.iter().position(|&c| c == ids[2]), Some(kids.iter().position(|&c| c == ids[1]).unwrap() + 1));
        // Can't drop a frame into its own child.
        let _ = app.update(Message::LayerPress(f));
        let _ = app.update(Message::LayerHover(ids[0], 13.0));
        assert_eq!(app.layer_drag.unwrap().target, None);
        let _ = app.update(Message::LayerRelease);

        let _ = app.update(Message::StartRename(ids[1]));
        let _ = app.update(Message::RenameInput("Card".into()));
        let _ = app.update(Message::RenameSubmit);
        assert_eq!(app.doc().node(ids[1]).unwrap().name, "Card");
    }

    #[test]
    fn unsaved_changes_are_asked_about() {
        let mut app = app();
        three_rects(&mut app);
        let _ = app.update(Message::TabClose(0));
        assert_eq!(app.confirm, Some(After::CloseTab), "dirty: ask first");
        let _ = app.update(Message::ConfirmCancel);
        assert_eq!(app.confirm, None);
        assert_eq!(app.doc().children(app.page).len(), 3);
        let _ = app.update(Message::Quit);
        assert_eq!(app.confirm, Some(After::Quit));
        let _ = app.update(Message::ConfirmCancel);
        let _ = app.update(Message::TabClose(0));
        let _ = app.update(Message::ConfirmDiscard);
        assert!(app.doc().children(app.page).is_empty(), "discarded: the last tab becomes a new document");
        assert_eq!(app.tabs.len(), 1);
        let _ = app.update(Message::TabClose(0));
        assert_eq!(app.confirm, None, "clean: no question");
    }

    #[test]
    fn tabs_keep_their_own_document_undo_and_view() {
        let mut app = app();
        three_rects(&mut app);
        let first_camera = app.camera;
        let _ = app.update(Message::New);
        assert_eq!((app.tabs.len(), app.active), (2, 1));
        assert!(app.doc().children(app.page).is_empty());
        assert!(!app.ed.history.can_undo(), "a new tab has its own history");
        let _ = app.update(Message::Tool(Tool::Rectangle));
        drag(&mut app, Point::new(10.0, 10.0), Point::new(60.0, 60.0));
        assert_eq!(app.doc().children(app.page).len(), 1);
        assert_eq!(app.tab_titles(), vec!["Untitled *", "Untitled *"]);

        let _ = app.update(Message::TabSelect(0));
        assert_eq!(app.doc().children(app.page).len(), 3);
        assert_eq!(app.camera, first_camera);
        let undone = app.doc().children(app.page).len();
        let _ = app.update(Message::Undo);
        assert!(app.doc().children(app.page).len() < undone, "undo works on this tab's history");
        let _ = app.update(Message::TabCycle(true));
        assert_eq!((app.active, app.doc().children(app.page).len()), (1, 1));
    }

    #[test]
    fn a_render_for_another_tab_is_dropped() {
        let mut app = app();
        let _ = app.refresh();
        let stale = app.render_seq;
        let _ = app.update(Message::New);
        let _ = app.update(Message::CanvasReady(stale, app.camera, app.viewport, None));
        assert!(app.shown_seq >= stale, "a picture from before the switch can't be shown");
        assert!(app.canvas.is_none());
    }

    #[test]
    fn the_last_picture_keeps_its_size_while_panning_and_zooming() {
        let mut app = app();
        app.canvas_size = Size::new(1000.0, 600.0);
        app.canvas_camera = Camera { origin: kurbo::Point::ORIGIN, zoom: 1.0 };
        // Panned 300 px right: moved, not squashed into the room that's left.
        app.camera = Camera { origin: kurbo::Point::new(-300.0, 0.0), zoom: 1.0 };
        let r = crate::view::canvas::picture_bounds(&app);
        assert_eq!((r.x, r.y, r.width, r.height), (300.0, 0.0, 1000.0, 600.0));
        // Zoomed in 2x: twice the size, even past the edge of the view.
        app.camera = Camera { origin: kurbo::Point::new(100.0, 50.0), zoom: 2.0 };
        let r = crate::view::canvas::picture_bounds(&app);
        assert_eq!((r.x, r.y, r.width, r.height), (-200.0, -100.0, 2000.0, 1200.0));
    }

    #[test]
    fn search_finds_layers_on_any_page_and_picks_them() {
        let mut app = app();
        let ids = three_rects(&mut app);
        let _ = app.update(Message::AddPage);
        let second = app.page;
        assert_ne!(second, app.doc().pages()[0]);
        let _ = app.update(Message::Search(true));
        let _ = app.update(Message::SearchInput("b".into()));
        assert_eq!(app.search_results(10), vec![ids[1]]);
        let _ = app.update(Message::SearchPick(ids[1]));
        assert_eq!((app.page, app.selection.clone(), app.search.clone()), (app.doc().pages()[0], vec![ids[1]], None));
        // Enter selects every match on the page.
        let _ = app.update(Message::Search(true));
        let _ = app.update(Message::SearchInput("  ".into()));
        assert!(app.search_results(10).is_empty());
        let _ = app.update(Message::SearchInput("A".into()));
        let _ = app.update(Message::SearchSubmit);
        assert_eq!(app.selection, vec![ids[0]]);
    }

    #[test]
    fn the_mode_menu_opens_under_its_button() {
        let mut app = app();
        // 30px into the button while the title bar sees the pointer at x=900.
        let _ = app.update(Message::ModePointer(30.0));
        let _ = app.update(Message::Chrome(chrome::Event::TitleMoved(iced::Point::new(900.0, 12.0))));
        assert_eq!(app.mode_left, Some(870.0));
        // Moving over the title bar elsewhere doesn't move it.
        let _ = app.update(Message::Chrome(chrome::Event::TitleMoved(iced::Point::new(400.0, 12.0))));
        assert_eq!(app.mode_left, Some(870.0));
        let _ = app.update(Message::Dropdown(Some(Dropdown::Panel { layers: true })));
        let _ = app.update(Message::Menu(Box::new(Message::SwapPanels)));
        assert!(app.prefs.swap_panels);
        assert_eq!(app.dropdown, None);
    }

    #[test]
    fn bold_italic_and_underline_switch_the_whole_layer() {
        assert_eq!(restyle("Regular", Some(true), None), "Bold");
        assert_eq!(restyle("Bold", None, Some(true)), "Bold Italic");
        assert_eq!(restyle("Semi Bold Italic", Some(false), None), "Italic");
        assert_eq!(restyle("Italic", None, Some(false)), "Regular");
        assert_eq!(restyle("Light", None, Some(true)), "Light Italic");
        let mut app = app();
        // A family that isn't installed: nothing to check faces against.
        let style = jd_vector::TextStyle { family: "No Such Family".into(), ..jd_vector::TextStyle::default() };
        let id = app.run("Add", &[Op::create(app.page, NodeSpec::text("T", "Hello", style))]).unwrap().created[0];
        app.selection = vec![id];
        let st = |app: &Blobr| match &app.doc().node(id).unwrap().kind {
            NodeKind::Text { text } => text.style.clone(),
            _ => unreachable!(),
        };
        let _ = app.update(Message::ToggleText(TextFlag::Bold));
        assert_eq!(st(&app).style, "Bold");
        let _ = app.update(Message::ToggleText(TextFlag::Italic));
        let _ = app.update(Message::ToggleText(TextFlag::Underline));
        assert_eq!(st(&app).style, "Bold Italic");
        assert!(st(&app).underline);
        let _ = app.update(Message::ToggleText(TextFlag::Bold));
        assert_eq!(st(&app).style, "Italic");
        let _ = app.update(Message::Undo);
        assert_eq!(st(&app).style, "Bold Italic");
    }

    #[test]
    fn the_timeline_keys_edits_poses_the_canvas_and_plays_when_presenting() {
        use crate::timeline::Anim;
        use jd_vector::anim::{AnimProp, KeyValue};
        let mut app = app();
        let frame = app.run("Add", &[Op::create(app.page, NodeSpec::frame("Screen", 200.0, 100.0))]).unwrap().created[0];
        let id = app.run("Add", &[Op::create(frame, NodeSpec::rect("Dot", 20.0, 20.0))]).unwrap().created[0];
        app.selection = vec![id];
        let _ = app.update(Message::Anim(Anim::Toggle));
        assert!(app.anim.open);
        // A key for x at 0, then the playhead to 1 s and a move: that makes the key at 1 s.
        let _ = app.update(Message::Anim(Anim::ToggleKey(AnimProp::X)));
        app.anim.playhead = 1.0;
        app.repose();
        app.run("Move", &[Op::set(id, Patch { x: Some(100.0), ..Patch::default() })]);
        let keys = &app.ed.doc.node(id).unwrap().props.keys[&AnimProp::X];
        assert_eq!(keys.iter().map(|k| (k.t, k.v)).collect::<Vec<_>>(), [(0.0, KeyValue::Number(0.0)), (1.0, KeyValue::Number(100.0))]);
        assert_eq!(app.ed.doc.node(id).unwrap().props.x, 0.0, "stored: the first key");
        assert_eq!(app.doc().node(id).unwrap().props.x, 100.0, "shown: posed at the playhead");
        app.anim.playhead = 0.5;
        app.repose();
        assert_eq!(app.doc().node(id).unwrap().props.x, 50.0, "ease in and out is halfway at the middle");
        // Undo takes the key back in one step.
        let _ = app.update(Message::Undo);
        assert_eq!(app.ed.doc.node(id).unwrap().props.keys[&AnimProp::X].len(), 1);
        let _ = app.update(Message::Redo);
        // Files keep the first frame, whatever the playhead shows.
        let file = std::env::temp_dir().join(format!("blobr-anim-{}.jdb", std::process::id()));
        app.save_doc(&file).unwrap();
        assert_eq!(file::load(&file).unwrap().node(id).unwrap().props.x, 0.0);
        let _ = std::fs::remove_file(&file);
        // Clicking a key picks it without moving it.
        app.anim.lane_x = 300.0;
        let _ = app.update(Message::Anim(Anim::PickKey(id, AnimProp::X, 1.0)));
        let _ = app.update(Message::Anim(Anim::Release));
        assert_eq!(app.ed.doc.node(id).unwrap().props.keys[&AnimProp::X][1].t, 1.0);
        // Closing the timeline shows the first frame again.
        let _ = app.update(Message::Anim(Anim::Toggle));
        assert_eq!(app.doc().node(id).unwrap().props.x, 0.0);
        // Presenting the frame plays it.
        let _ = app.update(Message::Present(Some(frame)));
        assert!(app.present_animating());
        let _ = app.update(Message::PresentTick);
        assert!(app.present.as_ref().unwrap().anim_index.is_some(), "a picture of the animation is shown");
    }

    #[test]
    fn typed_zoom_levels() {
        assert_eq!(parse_zoom("150"), Some(1.5));
        assert_eq!(parse_zoom(" 50 % "), Some(0.5));
        assert_eq!(parse_zoom("2x"), Some(2.0));
        assert_eq!(parse_zoom("abc"), None);
        assert_eq!(parse_zoom("-5"), None);
        let mut app = app();
        let _ = app.update(Message::ZoomInput("200%".into()));
        let _ = app.update(Message::ZoomSubmit);
        assert!((app.camera.zoom - 2.0).abs() < 1e-9);
        assert!(app.zoom_draft.is_none());
        let _ = app.update(Message::Menu(Box::new(Message::ZoomTo(0.25))));
        assert!((app.camera.zoom - 0.25).abs() < 1e-9);
    }

    #[test]
    fn dragging_panel_edges_resizes_and_swapping_follows() {
        let mut app = app();
        app.chrome.size = Size::new(1600.0, 900.0);
        let left = view::canvas_left(&app);
        let _ = app.update(Message::PanelDrag(Side::Left));
        let _ = app.update(Message::PanelDragMove(left - view::HANDLE / 2.0 + 52.0));
        let _ = app.update(Message::PanelDragEnd);
        assert!((app.prefs.layers_width - 300.0).abs() < 1.0, "{}", app.prefs.layers_width);
        assert!(app.panel_drag.is_none());
        // Far past the limits: clamped.
        let _ = app.update(Message::PanelDrag(Side::Right));
        let _ = app.update(Message::PanelDragMove(0.0));
        assert_eq!(app.prefs.design_width, crate::prefs::PANEL_MAX);
        // Swapped, the left edge belongs to Design.
        let _ = app.update(Message::PanelDragEnd);
        let _ = app.update(Message::SwapPanels);
        let _ = app.update(Message::PanelDrag(Side::Left));
        let _ = app.update(Message::PanelDragMove(0.0));
        assert_eq!(app.prefs.design_width, crate::prefs::PANEL_MIN);
        assert!((app.prefs.layers_width - 300.0).abs() < 1.0);
        // Hidden panels leave the whole width to the canvas.
        let _ = app.update(Message::TogglePanels);
        assert_eq!(view::canvas_left(&app), view::GUTTER);
        assert_eq!(view::canvas_size(&app, app.chrome.size).width, 1600.0 - 2.0 * view::GUTTER);
    }

    /// One auto-save tick, with the background write run here.
    fn autosave_now(app: &mut Blobr) {
        let _ = app.update(Message::Autosave);
        if app.autosaving {
            let written = write_temps(app.autosave_jobs());
            let _ = app.update(Message::Autosaved(written));
        }
    }

    #[test]
    fn autosave_saves_files_with_a_path_but_not_mid_edit() {
        let dir = std::env::temp_dir().join(format!("blobr-autosave-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.jdb");
        let mut app = app();
        three_rects(&mut app);
        app.save_to(path.clone());
        let ids = three_rects(&mut app);
        assert!(app.ed.history.is_dirty());
        // Off: nothing happens.
        autosave_now(&mut app);
        assert!(app.ed.history.is_dirty());
        app.prefs.autosave = true;
        app.text_edit = Some((ids[0], text_editor::Content::new()));
        autosave_now(&mut app);
        assert!(app.ed.history.is_dirty(), "waits while typing");
        assert!(app.text_edit.is_some(), "the tick doesn't end typing");
        app.text_edit = None;
        // A new untitled tab with changes is left alone; the parked file is saved.
        let _ = app.update(Message::New);
        three_rects(&mut app);
        autosave_now(&mut app);
        assert!(app.ed.history.is_dirty());
        assert!(app.tabs[0].as_ref().is_some_and(|t| !t.ed.history.is_dirty()));
        assert_eq!(file::load(&path).unwrap().children(file::load(&path).unwrap().pages()[0]).len(), 6);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary files left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_autosave_overtaken_by_an_edit_is_thrown_away() {
        let dir = std::env::temp_dir().join(format!("blobr-autosave-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("b.jdb");
        let mut app = app();
        app.save_to(path.clone());
        app.prefs.autosave = true;
        three_rects(&mut app);
        let _ = app.update(Message::Autosave);
        assert!(app.autosaving);
        let written = write_temps(app.autosave_jobs());
        // An edit lands while the file is being written.
        three_rects(&mut app);
        let _ = app.update(Message::Autosaved(written));
        assert!(!app.autosaving);
        assert!(app.ed.history.is_dirty(), "the newest edits aren't on disk");
        assert_eq!(file::load(&path).unwrap().children(file::load(&path).unwrap().pages()[0]).len(), 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "the stale copy was removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renders_reach_past_the_view_edges() {
        let mut app = app();
        app.camera = Camera { origin: kurbo::Point::new(100.0, 50.0), zoom: 2.0 };
        let (view, cam, size) = app.render_area();
        let m = RENDER_MARGIN as f64;
        assert_eq!(size, Size::new(800.0 + 2.0 * RENDER_MARGIN, 600.0 + 2.0 * RENDER_MARGIN));
        assert_eq!(view, Rect::new(100.0 - m / 2.0, 50.0 - m / 2.0, 100.0 + (800.0 + m) / 2.0, 50.0 + (600.0 + m) / 2.0));
        // Shown for the current camera, the picture starts the margin up and left of the canvas.
        app.canvas_camera = cam;
        app.canvas_size = size;
        let r = crate::view::canvas::picture_bounds(&app);
        assert_eq!((r.x, r.y, r.width), (-RENDER_MARGIN, -RENDER_MARGIN, size.width));
    }

    #[test]
    fn quitting_asks_about_each_tab_with_changes() {
        let mut app = app();
        three_rects(&mut app);
        let _ = app.update(Message::New);
        let _ = app.update(Message::New);
        let _ = app.update(Message::Tool(Tool::Rectangle));
        drag(&mut app, Point::new(10.0, 10.0), Point::new(60.0, 60.0));
        // Tabs 0 and 2 have changes; tab 1 doesn't.
        let _ = app.update(Message::Quit);
        assert_eq!((app.confirm, app.active), (Some(After::Quit), 2));
        let _ = app.update(Message::ConfirmDiscard);
        assert_eq!(app.confirm, Some(After::Quit), "then the next one");
        assert_eq!(app.doc().children(app.page).len(), 3, "showing the first tab's changes");
        let _ = app.update(Message::ConfirmCancel);
        assert_eq!(app.tabs.len(), 2, "the discarded tab closed; cancelling keeps the rest");
    }

    #[test]
    fn opening_an_open_file_shows_its_tab_and_untouched_tabs_are_reused() {
        let dir = std::env::temp_dir().join(format!("blobr-tabs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.jdb");
        file::save(&Document::new(), &path).unwrap();
        let mut app = app();
        let _ = app.update(Message::Opened(Some(path.clone())));
        assert_eq!(app.tabs.len(), 1, "the untouched new document's tab is reused");
        assert_eq!(app.recent.first(), Some(&path));
        let _ = app.update(Message::New);
        let _ = app.update(Message::Opened(Some(path.clone())));
        assert_eq!((app.tabs.len(), app.active), (2, 0), "already open: switch to it");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_paste_in_place_into_frames_and_cut() {
        let mut app = app();
        let ids = three_rects(&mut app);
        let p = app.page;
        // In place, on top, selected.
        app.selection = vec![ids[0]];
        let _ = app.update(Message::Copy);
        let _ = app.update(Message::Paste);
        let _ = app.update(Message::Pasted(None));
        let copy = app.selection[0];
        assert_ne!(copy, ids[0]);
        assert_eq!(app.doc().world_bounds(copy), app.doc().world_bounds(ids[0]));
        assert_eq!(app.doc().children(p).iter().position(|&c| c == copy), Some(1), "just above the original");

        // Into a selected frame: centred in it.
        let f = app.run("Frame", &[Op::create(p, NodeSpec::frame("F", 200.0, 200.0).at(500.0, 500.0))]).unwrap().created[0];
        app.selection = vec![f];
        let _ = app.update(Message::Pasted(None));
        let inside = app.selection[0];
        assert_eq!(app.doc().parent(inside), Some(f));
        assert_eq!(app.doc().world_bounds(inside).unwrap().center(), kurbo::Point::new(600.0, 600.0));

        // Cut removes; pasting brings it back where it was.
        app.selection = vec![ids[2]];
        let _ = app.update(Message::Cut);
        assert!(!app.doc().contains(ids[2]));
        app.selection.clear();
        app.camera = Camera { origin: kurbo::Point::new(0.0, 0.0), zoom: 1.0 };
        let _ = app.update(Message::Pasted(None));
        assert_eq!(app.doc().world_bounds(app.selection[0]).unwrap().origin(), kurbo::Point::new(100.0, 300.0));

        // Text from another app.
        app.selection.clear();
        let _ = app.update(Message::Pasted(Some(Pasted::Text("Hello".into()))));
        assert!(matches!(&app.doc().node(app.selection[0]).unwrap().kind, NodeKind::Text { text } if text.content == "Hello"));
    }

    #[test]
    fn align_and_edit_many_layers_at_once() {
        let mut app = app();
        let ids = three_rects(&mut app);
        app.selection = ids.clone();
        let _ = app.update(Message::Align(Align::Left));
        assert!(ids.iter().all(|&id| app.doc().node(id).unwrap().props.x == 100.0));
        let _ = app.update(Message::FieldInput(Field::W, "80".into()));
        let _ = app.update(Message::FieldSubmit(Field::W));
        assert!(ids.iter().all(|&id| app.doc().node(id).unwrap().props.width == 80.0));
        let _ = app.update(Message::FieldInput(Field::Fill(0), "#FF0000".into()));
        let _ = app.update(Message::FieldSubmit(Field::Fill(0)));
        assert!(ids.iter().all(|&id| app.doc().node(id).unwrap().props.fills == vec![Paint::hex("#FF0000")]));
        assert_eq!(app.ed.history.labels().0.len(), 4, "add, align, resize, fill: one step each");
    }

    #[test]
    fn typing_text_on_the_canvas() {
        use std::sync::Arc;
        use text_editor::{Action, Edit};
        let mut app = app();
        let _ = app.update(Message::Tool(Tool::Text));
        drag(&mut app, Point::new(50.0, 50.0), Point::new(50.0, 50.0));
        let t = app.selection[0];
        assert!(app.text_edit.is_some(), "a new text layer is typed into straight away");
        let _ = app.update(Message::TextAction(Action::Edit(Edit::Paste(Arc::new("Hello there".into())))));
        let _ = app.update(Message::EndTextEdit);
        assert!(matches!(&app.doc().node(t).unwrap().kind, NodeKind::Text { text } if text.content == "Hello there"));

        // Double-click to edit again; clearing it removes the layer.
        let _ = app.update(Message::EditText(t));
        let _ = app.update(Message::TextAction(Action::Edit(Edit::Delete)));
        let _ = app.update(Message::CanvasPress { at: Point::new(700.0, 500.0), button: mouse::Button::Left });
        let _ = app.update(Message::CanvasRelease(Point::new(700.0, 500.0)));
        assert!(!app.doc().contains(t));
    }

    fn click(app: &mut Blobr, at: Point) {
        let _ = app.update(Message::CanvasPress { at, button: mouse::Button::Left });
        let _ = app.update(Message::CanvasRelease(at));
    }

    #[test]
    fn the_pen_draws_closed_shapes_and_curves() {
        let mut app = app();
        let _ = app.update(Message::Tool(Tool::Pen));
        click(&mut app, Point::new(100.0, 100.0));
        click(&mut app, Point::new(200.0, 100.0));
        click(&mut app, Point::new(150.0, 180.0));
        click(&mut app, Point::new(101.0, 101.0)); // back on the first point: closes
        let v = app.selection[0];
        let n = app.doc().node(v).unwrap();
        assert_eq!((n.props.x, n.props.y, n.props.width, n.props.height), (100.0, 100.0, 100.0, 80.0));
        assert!(matches!(&n.kind, NodeKind::Vector { path } if path.subpaths[0].closed && path.subpaths[0].anchors.len() == 3));
        assert_eq!(app.tool, Tool::Move);

        // Dragging pulls out handles; Enter leaves the path open.
        let _ = app.update(Message::Tool(Tool::Pen));
        click(&mut app, Point::new(300.0, 300.0));
        let _ = app.update(Message::CanvasPress { at: Point::new(400.0, 300.0), button: mouse::Button::Left });
        let _ = app.update(Message::CanvasMove(Point::new(400.0, 350.0)));
        let _ = app.update(Message::CanvasRelease(Point::new(400.0, 350.0)));
        let _ = app.update(Message::Key(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter),
            modified_key: Key::Named(Named::Enter),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        let curve = app.selection[0];
        let NodeKind::Vector { path } = &app.doc().node(curve).unwrap().kind else { panic!("a vector") };
        assert!(!path.subpaths[0].closed);
        assert!(path.subpaths[0].anchors[1].handle_in.is_some(), "the drag made a smooth point");
        assert!(app.doc().node(curve).unwrap().props.height > 0.0, "the curve bulges, so the box has height");
    }

    #[test]
    fn rotating_turns_about_the_centre() {
        let mut app = app();
        let p = app.page;
        let r = app.run("Add", &[Op::create(p, NodeSpec::rect("R", 100.0, 50.0).at(100.0, 100.0))]).unwrap().created[0];
        app.select(r, false);
        // Just outside the bottom-right corner (200, 150), then round to the right of the centre.
        let start = Point::new(210.0, 160.0);
        assert_eq!(app.rotate_at(start), Some(r));
        let _ = app.update(Message::CanvasPress { at: start, button: mouse::Button::Left });
        // Quarter turn clockwise about the centre (150, 125).
        let (dx, dy) = (start.x - 150.0, start.y - 125.0);
        let to = Point::new(150.0 - dy, 125.0 + dx);
        let _ = app.update(Message::CanvasMove(to));
        let _ = app.update(Message::CanvasRelease(to));
        let n = app.doc().node(r).unwrap();
        assert!((n.props.rotation + 90.0).abs() < 0.01, "clockwise is negative: {}", n.props.rotation);
        let c = app.doc().world_bounds(r).unwrap().center();
        assert!((c.x - 150.0).abs() < 0.02 && (c.y - 125.0).abs() < 0.02, "centre stays: {c:?}");
        let _ = app.update(Message::Undo);
        assert_eq!(app.doc().node(r).unwrap().props.rotation, 0.0, "one undo step");
    }

    #[test]
    fn editing_vector_points_refits_the_layer() {
        let mut app = app();
        let _ = app.update(Message::Tool(Tool::Pen));
        click(&mut app, Point::new(100.0, 100.0));
        click(&mut app, Point::new(200.0, 100.0));
        click(&mut app, Point::new(150.0, 200.0));
        click(&mut app, Point::new(100.0, 100.0));
        let v = app.selection[0];
        let _ = app.update(Message::Key(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter),
            modified_key: Key::Named(Named::Enter),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert_eq!(app.vector_edit.map(|e| e.id), Some(v));
        // Drag the bottom point further down: the box grows to fit.
        let _ = app.update(Message::CanvasPress { at: Point::new(150.0, 200.0), button: mouse::Button::Left });
        assert_eq!(app.vector_edit.unwrap().selected, Some((0, 2)));
        let _ = app.update(Message::CanvasMove(Point::new(150.0, 260.0)));
        let _ = app.update(Message::CanvasRelease(Point::new(150.0, 260.0)));
        let n = app.doc().node(v).unwrap();
        assert_eq!((n.props.y, n.props.height), (100.0, 160.0));
        let _ = app.update(Message::Undo);
        assert_eq!(app.doc().node(v).unwrap().props.height, 100.0, "move and refit are one step");
    }

    #[test]
    fn line_and_zoom_tools() {
        let mut app = app();
        let _ = app.update(Message::Tool(Tool::Line));
        drag(&mut app, Point::new(100.0, 100.0), Point::new(200.0, 0.0));
        let id = app.selection[0];
        let n = app.doc().node(id).unwrap();
        assert!(matches!(n.kind, NodeKind::Line));
        assert_eq!((n.props.x, n.props.y, n.props.width, n.props.rotation), (100.0, 100.0, round2(100.0 * 2f64.sqrt()), 45.0));
        let end = app.doc().world_transform(id) * kurbo::Point::new(n.props.width, 0.0);
        assert!((end.x - 200.0).abs() < 0.1 && end.y.abs() < 0.1, "ends where the drag did: {end:?}");

        let _ = app.update(Message::Tool(Tool::Zoom));
        let z = app.camera.zoom;
        drag(&mut app, Point::new(300.0, 300.0), Point::new(300.0, 300.0));
        assert_eq!(app.camera.zoom, z * 2.0, "a click zooms in");
        assert_eq!(app.tool, Tool::Zoom, "and the tool stays on");
    }

    #[test]
    fn rotated_layers_resize_along_their_own_sides() {
        let mut app = app();
        let id = app.run("Add", &[Op::create(app.page, NodeSpec::rect("R", 100.0, 50.0).at(100.0, 100.0).with(|p| p.rotation = 90.0))]).unwrap().created[0];
        app.selection = vec![id];
        // Turned a quarter, the right handle (its own x axis) points up the screen.
        let (_, right) = app.handle_points(id).into_iter().find(|(h, _)| *h == Handle::Right).unwrap();
        drag(&mut app, right, Point::new(right.x, right.y - 40.0));
        let n = app.doc().node(id).unwrap();
        assert_eq!((n.props.width, n.props.height), (140.0, 50.0));
        assert_eq!((n.props.x, n.props.y), (100.0, 100.0), "the opposite side stays put");
    }

    #[test]
    fn comments_pin_reply_resolve_and_undo() {
        let mut app = app();
        let _ = app.update(Message::Tool(Tool::Comment));
        drag(&mut app, Point::new(50.0, 60.0), Point::new(50.0, 60.0));
        assert_eq!(app.comment_new, Some(kurbo::Point::new(50.0, 60.0)));
        let _ = app.update(Message::CommentDraft("Bigger title?".into()));
        let _ = app.update(Message::CommentSubmit);
        let id = app.comment_open.expect("the new comment shows");
        assert_eq!(app.doc().comments()[&id].text, "Bigger title?");
        assert_eq!(app.comment_at(Point::new(52.0, 58.0)), Some(id));
        let _ = app.update(Message::CommentDraft("Done".into()));
        let _ = app.update(Message::CommentSubmit);
        assert_eq!(app.doc().comments()[&id].replies, vec!["Done".to_string()]);
        let _ = app.update(Message::CommentResolve(id, true));
        assert!(app.visible_comments().is_empty(), "resolved ones hide");
        let _ = app.update(Message::ShowResolved(true));
        assert_eq!(app.visible_comments().len(), 1);
        let _ = app.update(Message::Undo);
        assert!(!app.doc().comments()[&id].resolved, "comment edits are undo steps");
    }

    #[test]
    fn outline_stroke_and_frame_presets() {
        let mut app = app();
        let mut spec = NodeSpec::rect("R", 100.0, 100.0).at(0.0, 0.0);
        spec.props.strokes = vec![jd_vector::Paint::hex("#000000")];
        spec.props.stroke.weight = 4.0;
        let id = app.run("Add", &[Op::create(app.page, spec)]).unwrap().created[0];
        app.selection = vec![id];
        let _ = app.update(Message::OutlineStroke);
        let v = app.selection[0];
        assert!(matches!(app.doc().node(v).unwrap().kind, NodeKind::Vector { .. }));
        assert!(app.doc().node(id).unwrap().props.strokes.is_empty(), "the filled layer keeps its fill, loses the stroke");

        let _ = app.update(Message::Tool(Tool::Frame));
        let _ = app.update(Message::FramePreset(0));
        let f = app.doc().node(app.selection[0]).unwrap();
        assert_eq!((f.name.as_str(), f.props.width, f.props.height), (FRAME_PRESETS[0].0, FRAME_PRESETS[0].1, FRAME_PRESETS[0].2));
    }

    #[test]
    fn libraries_are_remembered_and_follow_their_file() {
        let dir = std::env::temp_dir().join(format!("blobr-libsync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (lib_path, doc_path) = (dir.join("ui.jdb"), dir.join("app.jdb"));
        let mut lib = Document::new();
        let lp = lib.pages()[0];
        let done = lib
            .apply(
                &[
                    Op::create_as("b", lp, NodeSpec::frame("Badge", 30.0, 30.0).fill(jd_vector::Paint::hex("#FF0000"))),
                    Op::create_as("dot", "b", NodeSpec::ellipse("Dot", 10.0, 10.0)),
                    Op::MakeComponent { id: "b".into() },
                ],
                &jd_vector::ApproxMeasure,
            )
            .unwrap();
        let badge = done.id("b").unwrap();
        file::save(&lib, &lib_path).unwrap();

        let mut app = app();
        let _ = app.update(Message::LibraryPicked(Some(lib_path.clone())));
        assert_eq!(app.doc().libraries(), [lib_path.display().to_string()], "kept in the document");
        let _ = app.update(Message::InsertLibraryComponent(0, badge));
        let instance = app.selection[0];
        let _ = app.update(Message::SavedAs(Some(doc_path.clone())));

        // Opened again (in a fresh window), the library comes back with it.
        let mut again = self::app();
        let _ = again.update(Message::Opened(Some(doc_path.clone())));
        assert_eq!(again.libraries.len(), 1);

        // The library changes on disk: the copy here, and its instances, follow.
        let fill = |doc: &Document, id| doc.node(id).unwrap().props.fills.clone();
        lib.apply(&[Op::set(badge, Patch { fills: Some(vec![jd_vector::Paint::hex("#0000FF")]), ..Patch::default() })], &jd_vector::ApproxMeasure).unwrap();
        file::save(&lib, &lib_path).unwrap();
        again.libraries[0].modified = Some(std::time::UNIX_EPOCH);
        let _ = again.update(Message::CheckLibraries);
        assert_eq!(fill(again.doc(), instance), vec![jd_vector::Paint::hex("#0000FF")]);
        assert_eq!(again.doc().children(instance).len(), 1, "the layers inside came across too");
        assert_eq!(again.ed.history.labels().0.last().copied(), Some("Update from ui"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn flows_scrolling_and_smart_animate_when_presenting() {
        let mut app = app();
        app.chrome.size = Size::new(1000.0, 800.0);
        let p = app.page;
        let done = app
            .run(
                "Add",
                &[
                    Op::create_as("a", p, NodeSpec::frame("Home", 400.0, 300.0)),
                    Op::create_as("list", "a", NodeSpec::frame("List", 200.0, 100.0).at(100.0, 100.0)),
                    Op::create_as("item", "list", NodeSpec::rect("Item", 200.0, 400.0)),
                    Op::create_as("card", "a", NodeSpec::rect("Card", 50.0, 50.0).at(10.0, 10.0)),
                    Op::create_as("b", p, NodeSpec::frame("Details", 400.0, 300.0).at(500.0, 0.0)),
                    Op::create_as("card2", "b", NodeSpec::rect("Card", 300.0, 200.0).at(50.0, 50.0)),
                ],
            )
            .unwrap();
        let (a, list, card, b) = (done.id("a").unwrap(), done.id("list").unwrap(), done.id("card").unwrap(), done.id("b").unwrap());

        // Flows: Details starts one, so presenting with nothing selected starts there.
        app.selection = vec![b];
        let _ = app.update(Message::SetFlow(true));
        let _ = app.update(Message::FieldInput(Field::FlowName, "Checkout".into()));
        let _ = app.update(Message::FieldSubmit(Field::FlowName));
        assert_eq!(app.flows(), vec![(b, "Checkout".to_string())]);
        app.selection.clear();
        let _ = app.update(Message::Present(None));
        assert_eq!(app.present.as_ref().unwrap().frame, b);

        // Overflow: the list scrolls as far as its 400 px item reaches.
        app.selection = vec![list];
        let _ = app.update(Message::SetOverflow(jd_vector::Overflow::Vertical));
        let _ = app.update(Message::Present(Some(a)));
        let shot = app.present.as_ref().unwrap().shot.clone().unwrap();
        let o = app.shot_origin(&shot);
        let over_list = Point::new(o.x + (200.0 * shot.fit) as f32, o.y + (150.0 * shot.fit) as f32);
        let _ = app.update(Message::PresentMove(over_list));
        let _ = app.update(Message::PresentScroll(Vector::new(0.0, -10_000.0)));
        assert_eq!(app.present.as_ref().unwrap().scroll[&list], Vec2::new(0.0, 300.0), "clamped to the content");
        assert_eq!(app.doc().node(done.id("item").unwrap()).unwrap().props.y, 0.0, "the document itself doesn't move");
        // A fixed layer in the list stays put while the rest scrolls, and doesn't count
        // towards how far the list scrolls.
        let _ = app.update(Message::StopPresenting);
        let header = app.run("Add", &[Op::create(list, NodeSpec::rect("Header", 200.0, 900.0))]).unwrap().created[0];
        app.selection = vec![header];
        let _ = app.update(Message::SetScrollFixed(true));
        assert!(app.doc().node(header).unwrap().props.scroll_fixed);
        let _ = app.update(Message::Present(Some(a)));
        let _ = app.update(Message::PresentMove(over_list));
        let _ = app.update(Message::PresentScroll(Vector::new(0.0, -10_000.0)));
        let scroll = app.present.as_ref().unwrap().scroll.clone();
        assert_eq!(scroll[&list], Vec2::new(0.0, 300.0), "the 900 px fixed layer isn't content to scroll to");
        let moved = app.scrolled_doc(app.doc(), &scroll);
        assert_eq!((moved.node(header).unwrap().props.y, moved.node(done.id("item").unwrap()).unwrap().props.y), (0.0, -300.0));
        let _ = app.update(Message::StopPresenting);
        app.run("Remove", &[Op::Delete { id: header.into() }]);

        // In a window of its own: the presentation follows that window's size.
        let _ = app.update(Message::PresentInWindow(Some(a)));
        let (w, _) = app.present_window.expect("opened");
        let _ = app.update(Message::WindowResized(w, Size::new(500.0, 400.0)));
        assert_eq!(app.present_size(), Size::new(500.0, 400.0));
        assert_eq!(app.chrome.size, Size::new(1000.0, 800.0), "the main window keeps its own");
        let _ = app.update(Message::CloseRequested(w));
        assert!(app.present.is_none() && app.present_window.is_none());
        // Switching documents while presenting in a window closes that window too.
        let _ = app.update(Message::PresentInWindow(Some(a)));
        let _ = app.update(Message::New);
        assert!(app.present.is_none() && app.present_window.is_none(), "no empty window left behind");
        let _ = app.update(Message::TabSelect(0));

        // Smart animate: Card grows from Home's to Details' over in-between pictures.
        app.selection = vec![card];
        let _ = app.update(Message::AddReaction);
        let _ = app.update(Message::SetTarget(0, b));
        let _ = app.update(Message::SetTransition(0, jd_vector::Transition::SmartAnimate));
        let frames = app.smart_frames(a, b);
        assert_eq!(frames.len(), 7);
        let _ = app.update(Message::Present(Some(a)));
        let shot = app.present.as_ref().unwrap().shot.clone().unwrap();
        let o = app.shot_origin(&shot);
        let _ = app.update(Message::PresentMove(Point::new(o.x + (30.0 * shot.fit) as f32, o.y + (30.0 * shot.fit) as f32)));
        let _ = app.update(Message::PresentClick);
        let pr = app.present.as_ref().unwrap();
        assert_eq!(pr.frame, b);
        assert!(pr.smart.is_some() && pr.leaving.is_none());
    }

    #[test]
    fn booleans_and_flatten_from_the_app() {
        let mut app = app();
        let ids = three_rects(&mut app);
        let p = app.page;
        let big = app.run("Add", &[Op::create(p, NodeSpec::rect("Big", 300.0, 300.0).at(80.0, 80.0))]).unwrap().created[0];
        // Subtract cuts the upper layers out of the bottom one: put Big at the bottom.
        app.selection = vec![big];
        let _ = app.update(Message::Reorder(Order::Back));
        app.selection = vec![big, ids[0]];
        let _ = app.update(Message::Boolean(BoolOp::Subtract));
        let r = app.selection[0];
        // A live group: the layers are still there, inside it, and stay editable.
        assert!(matches!(app.doc().node(r).unwrap().kind, NodeKind::Boolean { op: BoolOp::Subtract, .. }));
        assert_eq!(app.doc().children(r), &[big, ids[0]]);
        let _ = app.update(Message::SetBoolOp(BoolOp::Intersect));
        assert!(matches!(app.doc().node(r).unwrap().kind, NodeKind::Boolean { op: BoolOp::Intersect, .. }));
        // One layer alone can't be combined.
        app.selection = vec![ids[1]];
        let _ = app.update(Message::Boolean(BoolOp::Union));
        assert!(app.status.error);
        // Flatten turns the live group into one vector.
        app.selection = vec![r];
        let _ = app.update(Message::Flatten);
        assert!(matches!(app.doc().node(app.selection[0]).unwrap().kind, NodeKind::Vector { .. }));
        assert!(!app.doc().contains(big));
    }

    #[test]
    fn components_properties_assets_and_variants() {
        let mut app = app();
        let p = app.page;
        let done = app
            .run(
                "Add",
                &[
                    Op::create_as("btn", p, NodeSpec::frame("Button", 120.0, 40.0).at(0.0, 0.0)),
                    Op::create_as("label", "btn", NodeSpec::text("Label", "OK", TextStyle::default()).at(10.0, 10.0)),
                ],
            )
            .unwrap();
        let (btn, label) = (done.id("btn").unwrap(), done.id("label").unwrap());
        app.selection = vec![btn];
        let _ = app.update(Message::CreateComponent);
        let _ = app.update(Message::AddProperty("text"));
        let _ = app.update(Message::FieldInput(Field::PropDefault("Text".into()), "Go".into()));
        let _ = app.update(Message::FieldSubmit(Field::PropDefault("Text".into())));
        app.select(label, false);
        assert_eq!(app.owning_component(label), Some(btn));
        let _ = app.update(Message::LinkProperty(PropLink::Text, Some("Text".into())));

        // Assets lists it; clicking places an instance whose label follows the property.
        let _ = app.update(Message::LeftTab(1));
        assert_eq!(app.components().iter().map(|c| c.0).collect::<Vec<_>>(), vec![btn]);
        assert!(app.thumbnails.contains_key(&btn), "a picture for the Assets panel");
        app.selection.clear();
        let _ = app.update(Message::InsertComponent(btn));
        let inst = app.selection[0];
        let text_in = |app: &Blobr| {
            app.doc().descendants(inst).into_iter().find_map(|d| match &app.doc().node(d)?.kind {
                NodeKind::Text { text } => Some(text.content.clone()),
                _ => None,
            })
        };
        assert_eq!(text_in(&app).as_deref(), Some("Go"));
        let _ = app.update(Message::FieldInput(Field::Prop("Text".into()), "Send".into()));
        let _ = app.update(Message::FieldSubmit(Field::Prop("Text".into())));
        assert_eq!(text_in(&app).as_deref(), Some("Send"));

        // A second component, combined with the first into a set; then swap the instance.
        let other = app.run("Add", &[Op::create(p, NodeSpec::frame("Ghost", 120.0, 40.0).at(0.0, 100.0))]).unwrap().created[0];
        app.selection = vec![other];
        let _ = app.update(Message::CreateComponent);
        app.selection = vec![btn, other];
        let _ = app.update(Message::CombineVariants);
        let set = app.selection[0];
        assert!(matches!(app.doc().node(set).unwrap().kind, NodeKind::ComponentSet { .. }), "{}", app.status.text);
        assert_eq!(app.doc().node(btn).unwrap().name, "Property 1=Button");
        app.selection = vec![inst];
        let _ = app.update(Message::SwapComponent(other));
        assert!(matches!(app.doc().node(inst).unwrap().kind, NodeKind::Instance { component, .. } if component == other));
    }

    #[test]
    fn variables_modes_and_styles() {
        let mut app = app();
        let p = app.page;
        let done = app
            .run(
                "Add",
                &[
                    Op::create_as("f", p, NodeSpec::frame("Screen", 200.0, 200.0)),
                    Op::create_as("r", "f", NodeSpec::rect("Card", 50.0, 50.0)),
                ],
            )
            .unwrap();
        let (f, r) = (done.id("f").unwrap(), done.id("r").unwrap());
        let _ = app.update(Message::ShowVariables(true));
        let _ = app.update(Message::AddVariable("color"));
        let c = app.var_collection.expect("a collection was made");
        let _ = app.update(Message::AddMode);
        let var = *app.doc().tokens().variables.keys().next().unwrap();
        let _ = app.update(Message::FieldInput(Field::VarValue(var, "Mode 2".into()), "#111111".into()));
        let _ = app.update(Message::FieldSubmit(Field::VarValue(var, "Mode 2".into())));
        let _ = app.update(Message::ShowVariables(false));

        let fill = |app: &Blobr| app.doc().node(r).unwrap().props.fills[0].clone();
        app.select(r, false);
        let _ = app.update(Message::BindFill(0, Some(var)));
        assert_eq!(fill(&app), Paint::hex("#4C8DFF"), "the first mode's value");
        app.select(f, false);
        let _ = app.update(Message::SetMode(c, Some("Mode 2".into())));
        assert_eq!(fill(&app), Paint::hex("#111111"), "the frame's mode applies inside it");

        // A style made from a fill, in one undo step; renaming it.
        app.select(r, false);
        let _ = app.update(Message::BindFill(0, None));
        let steps = app.ed.history.labels().0.len();
        let _ = app.update(Message::CreateFillStyle);
        assert_eq!(app.ed.history.labels().0.len(), steps + 1);
        let sid = app.doc().node(r).unwrap().props.styles.fill.expect("uses the new style");
        app.selection.clear();
        let _ = app.update(Message::FieldInput(Field::StyleName(sid), "Brand/Dark".into()));
        let _ = app.update(Message::FieldSubmit(Field::StyleName(sid)));
        assert_eq!(app.doc().tokens().styles[&sid].name, "Brand/Dark");
    }

    #[test]
    fn number_bindings_effects_swap_props_and_libraries() {
        let mut app = app();
        let p = app.page;
        let f = app.run("Add", &[Op::create(p, NodeSpec::frame("Row", 200.0, 50.0))]).unwrap().created[0];
        app.select(f, false);
        let _ = app.update(Message::ToggleAutoLayout);
        let _ = app.update(Message::ShowVariables(true));
        let _ = app.update(Message::AddVariable("number"));
        let _ = app.update(Message::ShowVariables(false));
        let var = *app.doc().tokens().variables.keys().next().unwrap();
        app.select(f, false);
        let _ = app.update(Message::Bind("gap".into(), Some(var)));
        assert_eq!(app.doc().node(f).unwrap().props.layout.as_ref().unwrap().gap, 8.0, "the variable's value");

        // Effects: add, edit, make a style.
        let _ = app.update(Message::AddEffect);
        let _ = app.update(Message::FieldInput(Field::Effect(0, "blur"), "12".into()));
        let _ = app.update(Message::FieldSubmit(Field::Effect(0, "blur")));
        assert!(matches!(&app.doc().node(f).unwrap().props.effects[0], jd_vector::Effect::DropShadow(s) if s.blur == 12.0));
        let _ = app.update(Message::SetEffectKind(0, "blur"));
        assert!(matches!(app.doc().node(f).unwrap().props.effects[0], jd_vector::Effect::LayerBlur { radius, .. } if radius == 12.0));
        let _ = app.update(Message::CreateEffectStyle);
        assert!(app.doc().node(f).unwrap().props.styles.effect.is_some());

        // A library file with a component; placing it twice copies it in once.
        let mut lib = Document::new();
        let lp = lib.pages()[0];
        let done = lib
            .apply(&[Op::create_as("b", lp, NodeSpec::frame("Badge", 30.0, 30.0)), Op::MakeComponent { id: "b".into() }], &jd_vector::ApproxMeasure)
            .unwrap();
        let badge = done.id("b").unwrap();
        let dir = std::env::temp_dir().join(format!("blobr-lib-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.jdb");
        file::save(&lib, &path).unwrap();
        let _ = app.update(Message::LibraryPicked(Some(path)));
        assert_eq!(app.libraries.len(), 1);
        app.selection.clear();
        let _ = app.update(Message::InsertLibraryComponent(0, badge));
        let _ = app.update(Message::InsertLibraryComponent(0, badge));
        let lib_page = *app.doc().pages().iter().find(|&&pg| app.doc().node(pg).unwrap().name == LIBRARY_PAGE).unwrap();
        assert_eq!(app.doc().children(lib_page).len(), 1, "copied in once");
        let local = app.doc().children(lib_page)[0];
        let instances = app.doc().descendants(p).into_iter().filter(|&d| matches!(app.doc().node(d).unwrap().kind, NodeKind::Instance { component, .. } if component == local)).count();
        assert_eq!(instances, 2);
        let _ = std::fs::remove_dir_all(dir);

        // An instance-swap property defaults to another component.
        let host = app.run("Add", &[Op::create(p, NodeSpec::frame("Card", 100.0, 100.0).at(400.0, 0.0))]).unwrap().created[0];
        app.selection = vec![host];
        let _ = app.update(Message::CreateComponent);
        let _ = app.update(Message::AddProperty("swap"));
        assert!(matches!(&app.doc().node(host).unwrap().kind, NodeKind::Component { properties, .. } if matches!(properties.get("Icon"), Some(PropDef::InstanceSwap { default }) if *default == local)));
    }

    #[test]
    fn prototype_links_present_and_inspect() {
        let mut app = app();
        let p = app.page;
        let done = app
            .run(
                "Add",
                &[
                    Op::create_as("a", p, NodeSpec::frame("Home", 400.0, 300.0)),
                    Op::create_as("btn", "a", NodeSpec::rect("Button", 100.0, 40.0).at(150.0, 130.0)),
                    Op::create_as("b", p, NodeSpec::frame("Details", 400.0, 300.0).at(500.0, 0.0)),
                ],
            )
            .unwrap();
        let (a, btn, b) = (done.id("a").unwrap(), done.id("btn").unwrap(), done.id("b").unwrap());
        app.select(btn, false);
        let _ = app.update(Message::RightTab(1));
        let _ = app.update(Message::AddReaction);
        let r = &app.doc().node(btn).unwrap().props.reactions[0];
        assert_eq!(r.action, jd_vector::Action::Navigate { to: b }, "links to the next frame by default");
        let _ = app.update(Message::SetTransition(0, jd_vector::Transition::SlideLeft));
        // Details goes back on its own after half a second.
        app.select(b, false);
        let _ = app.update(Message::AddReaction);
        let _ = app.update(Message::SetTrigger(0, "delay"));
        let _ = app.update(Message::SetAction(0, "back"));
        let _ = app.update(Message::FieldInput(Field::Reaction(0, "delay"), "0".into()));
        let _ = app.update(Message::FieldSubmit(Field::Reaction(0, "delay")));

        app.selection.clear();
        let _ = app.update(Message::Present(Some(a)));
        let shot = app.present.as_ref().unwrap().shot.clone().unwrap();
        let o = app.shot_origin(&shot);
        // The middle of the button, on screen.
        let at = Point::new(o.x + (200.0 * shot.fit) as f32, o.y + (150.0 * shot.fit) as f32);
        let _ = app.update(Message::PresentMove(at));
        let _ = app.update(Message::PresentClick);
        let pr = app.present.as_ref().unwrap();
        assert_eq!(pr.frame, b);
        assert!(pr.leaving.is_some(), "sliding");
        assert!(app.present_animating());
        let _ = app.update(Message::PresentTick);
        assert_eq!(app.present.as_ref().unwrap().frame, a, "the timer went back");
        let _ = app.update(Message::Key(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Escape),
            modified_key: Key::Named(Named::Escape),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert!(app.present.is_none());

        // Copying both frames keeps the link between the copies.
        app.selection = vec![a, b];
        let _ = app.update(Message::Copy);
        app.selection.clear();
        let _ = app.update(Message::Pasted(None));
        let copies = app.selection.clone();
        let btn2 = app.doc().children(copies[0])[0];
        assert_eq!(app.doc().node(btn2).unwrap().props.reactions[0].action, jd_vector::Action::Navigate { to: copies[1] });

        let css = jd_vector::inspect::css(app.doc(), btn);
        assert!(css.contains(&"position: absolute;".to_string()) && css.contains(&"left: 150px;".to_string()), "{css:?}");
    }

    #[test]
    fn agent_edits_are_live_undo_steps() {
        let mut app = app();
        let call = |app: &mut Blobr, name: &str, args: serde_json::Value| {
            let (reply, answer) = std::sync::mpsc::channel();
            let _ = app.update(Message::Agent(AgentEvent::Call { name: name.into(), args, reply }));
            answer.recv().unwrap()
        };
        let _ = app.update(Message::Agent(AgentEvent::Connected(true)));
        assert_eq!(app.agents, 1);
        let ops = serde_json::json!({ "label": "Add card", "ops": [{ "op": "create", "parent": app.page.0, "key": "c", "node": { "type": "frame", "name": "Card", "x": 900, "y": 900 } }] });
        assert!(call(&mut app, "apply_ops", ops).is_ok());
        let card = app.doc().find_by_name("Card").unwrap();
        assert_eq!(app.ed.history.labels().0.last().copied(), Some("Add card"));
        assert!(app.status.text.contains("Add card"));
        assert!(call(&mut app, "select", serde_json::json!({ "ids": [card.0] })).is_ok());
        assert_eq!(app.selection, vec![card]);
        assert!(call(&mut app, "focus_node", serde_json::json!({ "id": card.0 })).is_ok());
        assert!(app.view_rect().contains(kurbo::Point::new(950.0, 950.0)), "the view moved to it: {:?} {:?}", app.view_rect(), app.doc().world_bounds(card));
        assert!(matches!(call(&mut app, "render_view", serde_json::json!({})).unwrap()[0], jd_mcp::Content::Png(_)));
        assert!(call(&mut app, "open_document", serde_json::json!({ "path": "x.jdb" })).is_err(), "files open in the app");
        // The user undoes it like any edit.
        let _ = app.update(Message::Undo);
        assert!(app.doc().find_by_name("Card").is_none());
        assert!(app.selection.is_empty());
        // Edits wait while the user drags.
        app.drag = Some(Drag::Pan { start: Point::ORIGIN, origin: kurbo::Point::ZERO });
        assert!(call(&mut app, "apply_ops", serde_json::json!({ "ops": [] })).unwrap_err().contains("dragging"));
        assert!(call(&mut app, "get_tree", serde_json::json!({})).is_ok(), "reading is fine");
        app.drag = None;
        let _ = app.update(Message::Agent(AgentEvent::Connected(false)));
        assert_eq!(app.agents, 0);
    }

    #[test]
    fn pasting_svg_markup_imports_shapes() {
        let mut app = app();
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" rx="4" fill="#4C8DFF"/></svg>"##;
        let _ = app.update(Message::Pasted(Some(Pasted::Text(svg.into()))));
        let f = app.selection[0];
        let n = app.doc().node(f).unwrap();
        assert_eq!((n.name.as_str(), n.props.width, n.props.height), ("SVG", 40.0, 20.0));
        assert_eq!(app.doc().world_bounds(f).unwrap().center(), app.view_rect().center());
        assert!(matches!(app.doc().node(app.doc().children(f)[0]).unwrap().kind, NodeKind::Vector { .. }));
    }

    #[test]
    fn errors_go_to_the_status_bar_and_save_round_trips() {
        let mut app = app();
        let p = app.page;
        let done = app.run("Add", &[Op::create(p, NodeSpec::rect("R", 10.0, 10.0))]).unwrap();
        // Rectangles can't hold children: the op fails, nothing changes, the status says why.
        assert!(app.run("Bad", &[Op::create(done.created[0], NodeSpec::rect("X", 1.0, 1.0))]).is_none());
        assert!(app.status.error && app.status.text.contains("can't hold"), "{}", app.status.text);

        let dir = std::env::temp_dir().join(format!("blobr-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jdb");
        let _ = app.update(Message::SavedAs(Some(path.clone())));
        assert!(!app.ed.history.is_dirty());
        let mut other = self::app();
        let _ = other.update(Message::Opened(Some(path)));
        assert_eq!(other.doc().len(), app.doc().len());
        let _ = std::fs::remove_dir_all(dir);
    }
}
