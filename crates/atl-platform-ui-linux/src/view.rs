// SPDX-License-Identifier: AGPL-3.0-or-later
//! SceneView draws the app scene then a desktop-only overlay. The overlay is part of the GTK window, not an app surface or input target.
//! The one exception is a sideband quad's content (webview plan S2.2 amended): a toolkit widget registered under its stream (`sideband`; WebKit's view), made a child of the view whose scene shows it,
//! allocated at the quad's place and drawn by `snapshot_child` at the quad's depth under its scissor and alpha, so GTK's picking finds it there.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};

use atl_libgui_parcel::state::FloatRect;
use atl_platform_ui_api::Fit;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{gdk, glib, graphene, gsk};

use crate::scene::Piece;
use crate::sideband::resolve;

/// Sideband quads drawn as nothing: a tag other than `SIDEBAND_WEB_VIEW` or a key with no widget (logged on the first of each).
static SIDEBAND_UNRESOLVED: AtomicU64 = AtomicU64::new(0);

/// Sideband show/hide transitions logged with their time, per direction; later ones only counted (`count sideband.shown|hidden`). 16: a dialog opened and closed a few times, not a flapping layer.
const TRANSITIONS_LOGGED: u64 = 16;

fn logical_rect(r: &FloatRect, to_logical: f32) -> graphene::Rect {
    graphene::Rect::new(
        r.left * to_logical,
        r.top * to_logical,
        (r.right - r.left) * to_logical,
        (r.bottom - r.top) * to_logical,
    )
}

/// A content size change in physical pixels ([`SceneView::connect_allocation`]).
type AllocateFn = Box<dyn FnMut(atl_platform_ui_api::PhysSize)>;

/// Logical pixels whose physical size at `scale` is nearest `physical`. Rounded, not ceiled: 1125 at 1.6 is 703.125, and ceil's 704 maps back to 1126.
pub fn logical_px(scale: atl_platform_ui_api::Scale, physical: u32) -> i32 {
    scale.to_logical(f64::from(physical)).round() as i32
}

/// Physical pixels per logical pixel of a window's output. Until the fractional scale arrives GDK's surface scale is the integer one (2 on a 1.6 output), and a content measured at it is too
/// small: a fractional surface scale is final and wins; else the output's monitor; else the surface's integer scale; else the widget's.
pub fn output_scale(surface: Option<f64>, monitor: Option<f64>, widget: f64) -> f64 {
    match (surface, monitor) {
        (Some(s), _) if s.fract() != 0.0 => s,
        (_, Some(m)) => m,
        (Some(s), None) => s,
        (None, None) => widget,
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct SceneView {
        /// The presented scene in physical pixels, bottom first; empty before the first present.
        pub pieces: RefCell<Vec<Piece>>,
        /// Desktop-only rows, empty until enabled; drawn after the scene by GTK only.
        pub overlay: RefCell<Vec<atl_platform_ui_api::OverlayRow>>,
        /// The sideband widgets of the presented scene (children of this view) and where each lands, physical pixels.
        pub placed: RefCell<Vec<(gtk4::Widget, FloatRect)>>,
        /// The app size kept whatever the content's ([`super::SceneView::set_app_size`]); None: they are the same.
        pub app_size: Cell<Option<atl_platform_ui_api::PhysSize>>,
        /// The last fit logged.
        pub logged_fit: Cell<atl_platform_ui_api::Fit>,
        /// The natural size in logical pixels (what the window asked for, converted once), 0 x 0 until set. The minimum is always 0, so the user can shrink the window.
        pub wanted: Cell<(i32, i32)>,
        /// The scale the opening size is expressed in, until the opening is granted ([`super::SceneView::grant_opening`]).
        pub opening: Cell<Option<atl_platform_ui_api::Scale>>,
        /// The last allocation reported to `on_allocate`, logical pixels: the same size is not reported twice.
        pub allocated: Cell<(i32, i32)>,
        /// An opening whose window frame is not measured yet ([`super::SceneView::framed`]): a layout may still lack the header bar's share, so none is reported.
        pub unframed: Cell<bool>,
        /// Receives the content's size in physical pixels when a layout gives it a new one ([`super::SceneView::connect_allocation`]).
        pub on_allocate: RefCell<Option<AllocateFn>>,
        /// Time the last snapshot took (ns), until the window's paint counter takes it.
        pub snapshot_ns: Cell<Option<i64>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SceneView {
        const NAME: &'static str = "AtlSceneView";
        type Type = super::SceneView;
        type ParentType = gtk4::Widget;
    }

    impl ObjectImpl for SceneView {
        fn constructed(&self) {
            self.parent_constructed();
            let widget = self.obj();
            widget.set_hexpand(true);
            widget.set_vexpand(true);
            // quads outside the content area must not paint over the window chrome
            widget.set_overflow(gtk4::Overflow::Hidden);
        }

        fn dispose(&self) {
            // GTK requires a widget's children unparented before it goes
            self.placed.borrow_mut().clear();
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl SceneView {
        pub fn report(&self, width: i32, height: i32) {
            let physical = self.obj().physical_size(width, height);
            if let Some(on_allocate) = self.on_allocate.borrow_mut().as_mut() {
                on_allocate(physical);
            }
        }
    }

    impl WidgetImpl for SceneView {
        fn measure(&self, orientation: gtk4::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let (width, height) = self.wanted.get();
            let natural = match orientation {
                gtk4::Orientation::Horizontal => width,
                _ => height,
            };
            (0, natural, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().allocate_children();
            if width <= 0 || height <= 0 || self.allocated.get() == (width, height) {
                return;
            }
            self.allocated.set((width, height));
            if !self.unframed.get() {
                self.report(width, height);
            }
        }

        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let start = crate::window::monotonic_ns();
            let fit = self.obj().fit();
            if let Some(app) = fit.app() {
                // the bars, then the picture clipped to its own area
                let widget = self.obj();
                let (width, height) = (widget.width() as f32, widget.height() as f32);
                snapshot.append_color(
                    &gdk::RGBA::BLACK,
                    &graphene::Rect::new(0.0, 0.0, width, height),
                );
                let to_logical = (1.0 / widget.scale().get()) as f32;
                let offset = fit.offset();
                let scale = fit.scale() as f32;
                snapshot.push_clip(&graphene::Rect::new(
                    offset.x as f32 * to_logical,
                    offset.y as f32 * to_logical,
                    app.width as f32 * scale * to_logical,
                    app.height as f32 * scale * to_logical,
                ));
                self.snapshot_scene(snapshot, &self.pieces.borrow(), fit);
                snapshot.pop();
            } else {
                self.snapshot_scene(snapshot, &self.pieces.borrow(), fit);
            }
            self.snapshot_overlay(snapshot);
            self.snapshot_ns
                .set(Some(crate::window::monotonic_ns() - start));
        }
    }

    impl SceneView {
        /// Draws `pieces` (app pixels) through `onto`: the view's fit on screen, identity for a capture.
        pub(super) fn snapshot_scene(
            &self,
            snapshot: &gtk4::Snapshot,
            pieces: &[Piece],
            onto: Fit,
        ) {
            // Capture reuses this scene-only path; the desktop overlay belongs in snapshot.
            let widget = self.obj();
            let to_logical = (1.0 / widget.scale().get()) as f32;
            // the children's allocation carries the view's fit (picking follows it): taken off again before drawing through `onto`
            let allocated = widget.fit();
            let offset = |fit: Fit| {
                let at = fit.offset();
                graphene::Point::new(at.x as f32 * to_logical, at.y as f32 * to_logical)
            };
            snapshot.save();
            snapshot.translate(&offset(onto));
            snapshot.scale(onto.scale() as f32, onto.scale() as f32);
            // an Android display shows black where no layer covers it
            let (width, height) =
                onto.app()
                    .map_or((widget.width() as f32, widget.height() as f32), |app| {
                        (
                            app.width as f32 * to_logical,
                            app.height as f32 * to_logical,
                        )
                    });
            snapshot.append_color(
                &gdk::RGBA::BLACK,
                &graphene::Rect::new(0.0, 0.0, width, height),
            );
            let placed = self.placed.borrow();
            for piece in pieces {
                match piece {
                    Piece::Node(node) => {
                        snapshot.save();
                        snapshot.scale(to_logical, to_logical);
                        snapshot.append_node(node);
                        snapshot.restore();
                    }
                    Piece::Sideband {
                        stream,
                        clip,
                        alpha,
                        ..
                    } => {
                        let Some(child) = resolve(stream).filter(|c| {
                            c.parent().as_ref() == Some(widget.upcast_ref())
                                && placed.iter().any(|(p, _)| p == c)
                        }) else {
                            continue;
                        };
                        snapshot.push_clip(&logical_rect(clip, to_logical));
                        if *alpha < 1.0 {
                            snapshot.push_opacity(f64::from(*alpha));
                        }
                        snapshot.save();
                        let back = 1.0 / allocated.scale() as f32;
                        snapshot.scale(back, back);
                        let at = offset(allocated);
                        snapshot.translate(&graphene::Point::new(-at.x(), -at.y()));
                        widget.snapshot_child(&child, snapshot);
                        snapshot.restore();
                        if *alpha < 1.0 {
                            snapshot.pop();
                        }
                        snapshot.pop();
                    }
                }
            }
            snapshot.restore();
        }

        fn snapshot_overlay(&self, snapshot: &gtk4::Snapshot) {
            let rows = self.overlay.borrow();
            if rows.is_empty() {
                return;
            }
            let widget = self.obj();
            if widget.width() <= 0 || widget.height() <= 0 {
                return;
            }

            const MARGIN: f32 = 8.0;
            const PADDING: f32 = 6.0;
            let content = rows
                .iter()
                .map(|row| format!("{}: {}", row.label, row.text))
                .collect::<Vec<_>>()
                .join("\n");
            let layout = widget.create_pango_layout(Some(&content));
            let mut font = gtk4::pango::FontDescription::new();
            font.set_family("monospace");
            layout.set_font_description(Some(&font));
            layout.set_wrap(gtk4::pango::WrapMode::WordChar);
            let available_width = (widget.width() as f32 - 2.0 * (MARGIN + PADDING)).max(1.0);
            let (natural_width, _) = layout.pixel_size();
            if natural_width as f32 > available_width {
                layout.set_width((available_width * gtk4::pango::SCALE as f32) as i32);
            }
            let (text_width, text_height) = layout.pixel_size();
            let panel_width = (text_width as f32 + 2.0 * PADDING)
                .min(widget.width() as f32 - 2.0 * MARGIN)
                .max(0.0);
            let panel_height = (text_height as f32 + 2.0 * PADDING)
                .min(widget.height() as f32 - 2.0 * MARGIN)
                .max(0.0);
            let panel = graphene::Rect::new(MARGIN, MARGIN, panel_width, panel_height);
            snapshot.append_color(&gdk::RGBA::new(0.0, 0.0, 0.0, 0.72), &panel);
            snapshot.push_clip(&panel);
            snapshot.save();
            snapshot.translate(&graphene::Point::new(MARGIN + PADDING, MARGIN + PADDING));
            snapshot.append_layout(&layout, &gdk::RGBA::new(1.0, 1.0, 1.0, 0.96));
            snapshot.restore();
            snapshot.pop();
        }
    }
}

glib::wrapper! {
    /// The content widget of a window.
    pub struct SceneView(ObjectSubclass<imp::SceneView>)
        @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl SceneView {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Replaces the desktop-only rows; an empty list hides the overlay.
    pub fn set_overlay(&self, rows: Vec<atl_platform_ui_api::OverlayRow>) {
        if self.imp().overlay.borrow().as_slice() == rows.as_slice() {
            return;
        }
        *self.imp().overlay.borrow_mut() = rows;
        self.queue_draw();
    }

    /// Replaces the scene shown at the next frame. Each sideband piece naming a registered widget makes it a child of this view (taken from another view first) placed at the piece;
    /// children no piece names stay parented but hidden (`child_visible` false: neither drawn nor picked), so a layer missing for a frame does not unrealize the page.
    pub fn show_pieces(&self, pieces: Vec<Piece>) {
        let mut placed = Vec::new();
        for piece in &pieces {
            let Piece::Sideband { stream, dst, .. } = piece else {
                continue;
            };
            let Some(child) = resolve(stream) else {
                if SIDEBAND_UNRESOLVED.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::warn!(
                        "atl-platform-ui: sideband stream {stream:?} names no widget: drawn as nothing (first of a count)"
                    );
                }
                continue;
            };
            if child.parent().as_ref() != Some(self.upcast_ref()) {
                if child.parent().is_some() {
                    child.unparent();
                }
                child.set_parent(self);
                tracing::info!("atl-platform-ui: sideband widget parented, stream {stream:?}");
            }
            placed.push((child, *dst));
        }
        let mut next = self.first_child();
        while let Some(child) = next {
            let shown = placed.iter().any(|(p, _)| *p == child);
            if child.is_child_visible() != shown {
                // a transition, not a frame: the scene gained or lost the stream's quad (layer hidden, alpha 0, clipped out, removed); the first lines carry the time, then counts only
                let what = if shown {
                    "sideband.shown"
                } else {
                    "sideband.hidden"
                };
                if crate::count::hit(what) <= TRANSITIONS_LOGGED {
                    tracing::info!(
                        "atl-platform-ui: sideband key {:?} {}",
                        crate::sideband::key_of(&child),
                        if shown {
                            "shown"
                        } else {
                            "hidden: no quad names it"
                        }
                    );
                }
            }
            child.set_child_visible(shown);
            next = child.next_sibling();
        }
        let moved = *self.imp().placed.borrow() != placed;
        if moved {
            for piece in &pieces {
                if let Piece::Sideband {
                    stream,
                    dst,
                    clip,
                    alpha,
                } = piece
                {
                    tracing::info!(
                        "atl-platform-ui: sideband {stream:?} placed dst={},{},{},{} clip={},{},{},{} alpha={alpha}",
                        dst.left,
                        dst.top,
                        dst.right,
                        dst.bottom,
                        clip.left,
                        clip.top,
                        clip.right,
                        clip.bottom
                    );
                }
            }
        }
        self.imp().placed.replace(placed);
        self.imp().pieces.replace(pieces);
        if moved {
            self.queue_allocate();
        }
        self.queue_draw();
    }

    /// The time of the snapshot since the last call (ns), None when the view did not snapshot.
    pub fn take_snapshot_ns(&self) -> Option<i64> {
        self.imp().snapshot_ns.take()
    }

    /// A logical extent of the view in physical pixels.
    pub fn physical_size(&self, width: i32, height: i32) -> atl_platform_ui_api::PhysSize {
        let scale = self.scale();
        atl_platform_ui_api::PhysSize {
            width: scale.to_physical(f64::from(width)).round() as u32,
            height: scale.to_physical(f64::from(height)).round() as u32,
        }
    }

    /// Keeps the app's picture at `size` (`Window::set_app_size`).
    pub fn set_app_size(&self, size: Option<atl_platform_ui_api::PhysSize>) {
        if self.imp().app_size.replace(size) == size {
            return;
        }
        self.queue_allocate();
        self.queue_draw();
    }

    /// The app size kept, if any.
    pub fn app_size(&self) -> Option<atl_platform_ui_api::PhysSize> {
        self.imp().app_size.get()
    }

    /// How the app's picture lies in the view now, physical pixels.
    pub fn fit(&self) -> Fit {
        Fit::new(
            self.app_size(),
            self.physical_size(self.width(), self.height()),
        )
    }

    /// Allocates each placed child at its quad, in logical app pixels under the fit's transform: scaled, not resized (GTK picking follows the transform).
    fn allocate_children(&self) {
        let fit = self.fit();
        let to_logical = (1.0 / self.scale().get()) as f32;
        if self.imp().logged_fit.replace(fit) != fit {
            let (at, content) = (
                fit.offset(),
                self.physical_size(self.width(), self.height()),
            );
            match fit.app() {
                Some(app) => tracing::info!(
                    "atl-platform-ui: fit app {}x{} in content {}x{}: scale={} x={} y={}",
                    app.width,
                    app.height,
                    content.width,
                    content.height,
                    fit.scale(),
                    at.x,
                    at.y
                ),
                None => tracing::info!("atl-platform-ui: fit identity"),
            }
        }
        let offset = fit.offset();
        let offset =
            graphene::Point::new(offset.x as f32 * to_logical, offset.y as f32 * to_logical);
        let scale = fit.scale() as f32;
        for (child, dst) in self.imp().placed.borrow().iter() {
            let r = logical_rect(dst, to_logical);
            let transform = gsk::Transform::new()
                .translate(&offset)
                .scale(scale, scale)
                .translate(&graphene::Point::new(r.x(), r.y()));
            child.allocate(
                r.width().round() as i32,
                r.height().round() as i32,
                -1,
                Some(transform),
            );
        }
    }

    /// What the view draws now (its scene and the sideband children), in physical pixels: the picture `Window::capture` reads.
    /// The view's own snapshot of the presented pieces, not `gtk4::WidgetPaintable`: that shows the widget's last painted render node, so a capture right after `present` read the frame before.
    pub fn picture(&self) -> Option<gsk::RenderNode> {
        self.picture_of(&self.imp().pieces.borrow())
    }

    /// `picture` of `pieces` instead of the presented ones: a scene's picture before it is shown. Sideband children are drawn where the view places them now (`show_pieces` is not called).
    pub fn picture_of(&self, pieces: &[Piece]) -> Option<gsk::RenderNode> {
        let scale = self.scale().get() as f32;
        let snapshot = gtk4::Snapshot::new();
        snapshot.scale(scale, scale);
        self.imp().snapshot_scene(&snapshot, pieces, Fit::default());
        snapshot.to_node()
    }

    /// Calls `on_allocate` with the content's size in physical pixels when a layout gives it a new one (not twice for the same size).
    pub fn connect_allocation<F: FnMut(atl_platform_ui_api::PhysSize) + 'static>(
        &self,
        on_allocate: F,
    ) {
        *self.imp().on_allocate.borrow_mut() = Some(Box::new(on_allocate));
    }

    /// Sets the natural size, in physical pixels at the view's scale now ([`SceneView::scale`]), and asks for a new layout.
    pub fn set_wanted(&self, size: atl_platform_ui_api::PhysSize) {
        let scale = self.scale();
        self.imp().wanted.set((
            logical_px(scale, size.width),
            logical_px(scale, size.height),
        ));
        self.queue_resize();
    }

    /// The natural size last set by [`SceneView::set_wanted`], in logical pixels.
    pub fn wanted(&self) -> (i32, i32) {
        self.imp().wanted.get()
    }

    /// Until [`SceneView::grant_opening`] the view is at `scale`, whatever the output's: the scale the opening size was computed at. An output's own cannot be known before the first commit (a compositor may send the preferred fractional scale only once the window is mapped, and GDK guesses an integer until then), and on some compositors the first commit's size is final.
    pub fn open_at(&self, scale: atl_platform_ui_api::Scale) {
        self.imp().opening.set(Some(scale));
        self.imp().unframed.set(true);
    }

    /// The window's frame is measured: layouts are reported from here. `settled`: this one has its final size and is reported now; else another layout follows.
    pub fn framed(&self, settled: bool) {
        if !self.imp().unframed.replace(false) {
            return;
        }
        let (width, height) = self.imp().allocated.get();
        if !settled {
            self.imp().allocated.set((0, 0));
            return;
        }
        self.imp().report(width, height);
    }

    /// The scale of an opening not yet granted.
    pub fn opening(&self) -> Option<atl_platform_ui_api::Scale> {
        self.imp().opening.get()
    }

    /// The opening size is granted: from here the view is at its output's scale, and a content whose scale differs from the opening one is reported in its own physical pixels. False: it was granted before.
    pub fn grant_opening(&self) -> bool {
        let Some(opening) = self.imp().opening.take() else {
            return false;
        };
        if self.scale() != opening {
            self.rescale();
        }
        true
    }

    /// The surface's scale changed: lay out again, so the next allocation is reported in the new physical pixels even at the same logical size.
    pub fn rescale(&self) {
        self.imp().allocated.set((0, 0));
        self.queue_resize();
    }

    /// Physical pixels per logical pixel: the opening's until it is granted, then the output's the window is on ([`output_scale`]).
    pub fn scale(&self) -> atl_platform_ui_api::Scale {
        if let Some(opening) = self.opening() {
            return opening;
        }
        let surface = self.native().and_then(|n| n.surface());
        let display = self.display();
        let monitor = surface.as_ref().and_then(|s| display.monitor_at_surface(s));
        let scale = output_scale(
            surface.as_ref().map(|s| s.scale()),
            monitor.as_ref().map(|m| m.scale()),
            f64::from(self.scale_factor()),
        );
        atl_platform_ui_api::Scale::new(scale).unwrap_or(atl_platform_ui_api::Scale::ONE)
    }
}

#[cfg(test)]
mod tests {
    use super::{logical_px, output_scale};
    use atl_platform_ui_api::Scale;

    /// Derived by hand: 1125 / 1.6 = 703.125 -> 703 (703 x 1.6 = 1124.8 -> 1125); 1350 / 1.6 = 843.75 -> 844 (1350.4 -> 1350). ceil would give 704 -> 1126.
    #[test]
    fn logical_size_maps_back_to_the_nearest_physical() {
        let scale = Scale::new(1.6).unwrap();
        assert_eq!(logical_px(scale, 1125), 703);
        assert_eq!(logical_px(scale, 1350), 844);
        assert_eq!(logical_px(scale, 320), 200);
        assert_eq!(logical_px(scale, 240), 150);
        assert_eq!(logical_px(Scale::ONE, 320), 320);
    }

    #[test]
    fn a_fractional_surface_scale_wins_over_the_monitor() {
        assert_eq!(output_scale(Some(2.0), Some(1.6), 2.0), 1.6);
        // a fractional surface scale is final even against another monitor's scale
        assert_eq!(output_scale(Some(1.6), Some(2.0), 2.0), 1.6);
        // an integer surface scale on an integer output is that scale
        assert_eq!(output_scale(Some(2.0), Some(2.0), 1.0), 2.0);
        assert_eq!(output_scale(Some(2.0), None, 1.0), 2.0);
        // with neither, the widget's
        assert_eq!(output_scale(None, None, 2.0), 2.0);
    }
}
