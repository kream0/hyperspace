//! Draws the menu's scene (`crate::menu`) over the video: Core Animation
//! layers on the window's view, above its Metal layer. Everything the menu
//! decides is in `crate::menu`; this only turns its items into layers.

use crate::menu::{Align, Item, Rect, Rgba, Scene};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_core_foundation::{CFType, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSArray, NSString};
use objc2_quartz_core::{
    kCAAlignmentCenter, kCAAlignmentLeft, kCAAlignmentRight, kCATruncationEnd, kCATruncationNone, CALayer, CATextLayer,
    CATransaction,
};

/// A line of the system font is about this many times its size high.
const LINE_HEIGHT: f64 = 1.2;

pub struct Overlay {
    /// The window's view: its coordinates are the menu's (points, from the
    /// top-left corner).
    view: Retained<AnyObject>,
    /// The view's own layer, which holds the Metal layer.
    root: Retained<CALayer>,
    /// The menu's layers, over the video.
    container: Retained<CALayer>,
    font: Retained<AnyObject>,
    /// What is drawn now, and for what view size and scale.
    last: (Scene, CGRect, f64),
    /// The layers of `last`'s items, in the same order.
    layers: Vec<Retained<CALayer>>,
}

impl Overlay {
    /// # Safety
    /// `ns_view` is the window's NSView, already backed by a layer (the
    /// Metal layer was set up on it). Main thread only, as every use after.
    pub unsafe fn new(ns_view: *mut AnyObject) -> Option<Overlay> {
        let view = Retained::retain(ns_view)?;
        let root: Option<Retained<CALayer>> = msg_send![&*view, layer];
        let root = root?;
        let font: Option<Retained<AnyObject>> = msg_send![class!(NSFont), systemFontOfSize: 13.0 as CGFloat];
        let container = CALayer::new();
        container.setZPosition(1000.0);
        container.setHidden(true);
        root.addSublayer(&container);
        let last = (Scene::default(), CGRect::default(), 0.0);
        Some(Overlay { view, root, container, font: font?, last, layers: Vec::new() })
    }

    /// Shows the scene; `scale` is the window's pixels per point. Does
    /// nothing when neither it nor the view changed.
    pub fn draw(&mut self, scene: &Scene, scale: f64) {
        let bounds = self.root.bounds();
        let (was, was_bounds, was_scale) = &self.last;
        if was == scene && *was_bounds == bounds && *was_scale == scale {
            return;
        }
        CATransaction::begin();
        // No fades: the menu follows the pointer at once.
        CATransaction::setDisableActions(true);
        if scene.items.is_empty() {
            // Nothing over the video, so the system can show it directly.
            self.container.setHidden(true);
            unsafe { self.container.setSublayers(None) };
            self.layers.clear();
        } else if *was_bounds == bounds && *was_scale == scale && was.items.len() == scene.items.len() {
            // The same view and as many items (the level bar moving, the
            // pointer over another row): only the items that changed get
            // new layers, the others stay as they are.
            for (i, (old, item)) in was.items.iter().zip(&scene.items).enumerate() {
                if old != item {
                    let layer = self.layer(item, bounds.origin, scale);
                    unsafe { self.container.replaceSublayer_with(&self.layers[i], &layer) };
                    self.layers[i] = layer;
                }
            }
            self.container.setOpacity(scene.opacity as f32);
        } else {
            self.container.setFrame(bounds);
            self.layers = scene.items.iter().map(|item| self.layer(item, bounds.origin, scale)).collect();
            unsafe { self.container.setSublayers(Some(&NSArray::from_retained_slice(&self.layers))) };
            self.container.setOpacity(scene.opacity as f32);
            self.container.setHidden(false);
        }
        self.last = (scene.clone(), bounds, scale);
        CATransaction::commit();
    }

    /// A rectangle of the view in the container's coordinates. The view
    /// converts it, so whether the layers are flipped does not matter.
    fn frame(&self, r: Rect, origin: CGPoint) -> CGRect {
        let rect = CGRect::new(CGPoint::new(r.x, r.y), CGSize::new(r.w, r.h));
        let out: CGRect = unsafe { msg_send![&*self.view, convertRectToLayer: rect] };
        CGRect::new(CGPoint::new(out.origin.x - origin.x, out.origin.y - origin.y), out.size)
    }

    fn layer(&self, item: &Item, origin: CGPoint, scale: f64) -> Retained<CALayer> {
        match item {
            Item::Fill { rect, color, radius } => {
                let layer = CALayer::new();
                layer.setFrame(self.frame(*rect, origin));
                layer.setBackgroundColor(Some(&cg_color(*color)));
                layer.setCornerRadius(*radius);
                layer
            }
            Item::Text { rect, text, size, color, align, wrap } => {
                let layer = CATextLayer::new();
                // The layer draws its text from the top: one line goes down
                // to the middle of its rectangle.
                let rect = if *wrap {
                    *rect
                } else {
                    let h = (size * LINE_HEIGHT).min(rect.h);
                    Rect { y: rect.y + (rect.h - h) / 2.0, h, ..*rect }
                };
                layer.setFrame(self.frame(rect, origin));
                let string = NSString::from_str(text);
                let string: &AnyObject = &string;
                // NSFont is toll-free bridged with CTFont, which the layer takes.
                let font: &CFType = unsafe { &*(Retained::as_ptr(&self.font) as *const CFType) };
                unsafe {
                    layer.setString(Some(string));
                    layer.setFont(Some(font));
                    layer.setAlignmentMode(match align {
                        Align::Left => kCAAlignmentLeft,
                        Align::Center => kCAAlignmentCenter,
                        Align::Right => kCAAlignmentRight,
                    });
                    layer.setTruncationMode(if *wrap { kCATruncationNone } else { kCATruncationEnd });
                }
                layer.setFontSize(*size);
                layer.setForegroundColor(Some(&cg_color(*color)));
                layer.setWrapped(*wrap);
                layer.setContentsScale(scale);
                layer.into_super()
            }
        }
    }
}

fn cg_color(Rgba(r, g, b, a): Rgba) -> objc2_core_foundation::CFRetained<CGColor> {
    CGColor::new_srgb(r, g, b, a)
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.container.removeFromSuperlayer();
    }
}
