//! The controller's menu bar presentation: the display-mode submenu, the
//! persisted choice, and rendering a `DisplayState` onto the status item
//! button — digits in Text mode, a composited SF Symbol in the icon modes.
//!
//! The Objective-C selector lives in `controller.rs` (it must be inside
//! `define_class!`) and calls in here, the `update_ui` pattern. Everything
//! here runs on the main thread.
//!
//! The icon is one fixed-size canvas per (state, badge, appearance),
//! rendered once and cached: the symbol tinted by state, with the update
//! dot composited into the corner the canvas always reserves, so the item
//! width never moves when a badge appears or the state changes. Rendering
//! goes through `imageWithSize:flipped:drawingHandler:` rather than
//! `lockFocus` (deprecated, and it bakes a bitmap at one scale): AppKit
//! re-runs the handler at the backing scale it actually draws at, and the
//! dynamic label colours resolve against the appearance in force then.
//! The appearance is still part of the cache key and the display state, so
//! a light/dark flip swaps in a fresh image on the next sample even if
//! AppKit kept the old handler output.

use std::collections::HashMap;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{sel, DefinedClass};
use objc2_app_kit::{
    NSAccessibility, NSAppearanceCustomization, NSBezierPath, NSCellImagePosition, NSColor,
    NSCompositingOperation, NSControlStateValueOff, NSControlStateValueOn, NSFontWeightRegular,
    NSGraphicsContext, NSImage, NSImageSymbolConfiguration, NSImageSymbolScale, NSMenu, NSMenuItem,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString, NSUserDefaults};

use super::controller::Controller;
use super::status_item::{display_state, DisplayMode, IconState, TitleState, DISPLAY_MODE_KEY};
use super::update_ui;

/// Canvas the icon is composited on, in points. The glyph gets the left
/// 20pt; the right strip is where the badge dot lives, reserved whether
/// or not an update is available, which is what keeps the width fixed.
/// With the button's own padding the item lands around 28–32pt in Icon
/// mode, against ~95pt of digits.
const ICON_WIDTH: f64 = 24.0;
const ICON_HEIGHT: f64 = 18.0;
const GLYPH_WIDTH: f64 = 20.0;
const GLYPH_HEIGHT: f64 = 16.0;
/// Badge dot: centre and radius, unflipped canvas coordinates (origin
/// bottom-left), so the dot sits at the glyph's top-right corner.
const BADGE_CENTRE: (f64, f64) = (20.5, 14.5);
const BADGE_RADIUS: f64 = 3.0;
/// Symbol point size before it is fitted into the glyph box. Menu bar
/// glyphs sit around 15–17pt; the fit below scales whatever natural size
/// the symbol reports into the box, preserving aspect.
const SYMBOL_POINT_SIZE: f64 = 15.0;

/// Cache key for a rendered icon variant.
pub(super) type IconKey = (IconState, bool, bool);
pub(super) type IconCache = HashMap<IconKey, Retained<NSImage>>;

/// The three mode rows, created before `init` so they can live in the
/// ivars; targeted at `self` after (`install_display_items`).
pub(super) struct DisplayItems {
    rows: [Retained<NSMenuItem>; 3],
}

impl DisplayItems {
    pub(super) fn new(mtm: MainThreadMarker) -> DisplayItems {
        let row = |mode: DisplayMode| {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(mode.menu_label()));
            item.setTag(mode.tag());
            item.setEnabled(true);
            item
        };
        DisplayItems {
            rows: [
                row(DisplayMode::Text),
                row(DisplayMode::Icon),
                row(DisplayMode::IconCpu),
            ],
        }
    }
}

/// The persisted mode, or Text when nothing (recognisable) is stored.
pub(super) fn load_mode() -> DisplayMode {
    let stored =
        NSUserDefaults::standardUserDefaults().stringForKey(&NSString::from_str(DISPLAY_MODE_KEY));
    DisplayMode::parse(stored.as_deref().map(|s| s.to_string()).as_deref())
}

fn save_mode(mode: DisplayMode) {
    let value = NSString::from_str(mode.as_str());
    // SAFETY: the value is an NSString, a property-list type, which is
    // what `setObject:forKey:` requires; the cast is a plain upcast.
    unsafe {
        NSUserDefaults::standardUserDefaults().setObject_forKey(
            Some(&*(&*value as *const NSString as *const AnyObject)),
            &NSString::from_str(DISPLAY_MODE_KEY),
        );
    }
}

/// The symbol for a state at menu bar size, or `None` if the running
/// macOS knows none of the names. The fallback chain means a renamed or
/// missing variant degrades to the plain trace (still tinted by state)
/// rather than to a blank item.
fn symbol_image(state: IconState) -> Option<Retained<NSImage>> {
    // SAFETY: `NSFontWeightRegular` is AppKit's own constant.
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight_scale(
        SYMBOL_POINT_SIZE,
        unsafe { NSFontWeightRegular },
        NSImageSymbolScale::Medium,
    );
    let names = [
        state.symbol_name(),
        IconState::Normal.symbol_name(),
        IconState::Failed.symbol_name(),
    ];
    for name in names {
        if let Some(image) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(name),
            Some(&NSString::from_str("Vitals")),
        ) {
            return Some(image.imageWithSymbolConfiguration(&config).unwrap_or(image));
        }
    }
    None
}

/// The colour a state tints its glyph. Normal and Pending use the dynamic
/// label colours, so they follow the menu bar's appearance the way a
/// template image would; Warning, Critical and Failed are the system
/// orange/red the panel headlines already use.
fn glyph_color(state: IconState) -> Retained<NSColor> {
    match state {
        IconState::Pending => NSColor::tertiaryLabelColor(),
        IconState::Normal => NSColor::labelColor(),
        IconState::Warning | IconState::Failed => NSColor::systemOrangeColor(),
        IconState::Critical => NSColor::systemRedColor(),
    }
}

/// Render one icon variant: the state symbol fitted into the glyph box,
/// tinted, with the accent badge dot composited at the top-right when an
/// update is available. No animation, ever — the handler draws the final
/// image and AppKit caches it.
fn render_icon(state: IconState, badge: bool) -> Retained<NSImage> {
    let handler = block2::RcBlock::new(move |rect: NSRect| -> Bool {
        if let Some(symbol) = symbol_image(state) {
            let natural = symbol.size();
            if natural.width > 0.0 && natural.height > 0.0 {
                let scale = (GLYPH_WIDTH / natural.width).min(GLYPH_HEIGHT / natural.height);
                let w = natural.width * scale;
                let h = natural.height * scale;
                let glyph = NSRect::new(
                    NSPoint::new((GLYPH_WIDTH - w) / 2.0, (ICON_HEIGHT - h) / 2.0),
                    NSSize::new(w, h),
                );
                symbol.drawInRect(glyph);
                // Tint the glyph's alpha shape with the state colour.
                // Drawing the (template) symbol leaves black where the
                // glyph is; a SourceIn fill replaces that colour while
                // keeping the alpha, antialiased edges included, and the
                // colour's own alpha is what dims the Pending state.
                if let Some(context) = NSGraphicsContext::currentContext() {
                    context.saveGraphicsState();
                    context.setCompositingOperation(NSCompositingOperation::SourceIn);
                    glyph_color(state).setFill();
                    NSBezierPath::fillRect(rect);
                    context.restoreGraphicsState();
                }
            }
        }
        if badge {
            NSColor::controlAccentColor().setFill();
            NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                NSPoint::new(BADGE_CENTRE.0 - BADGE_RADIUS, BADGE_CENTRE.1 - BADGE_RADIUS),
                NSSize::new(BADGE_RADIUS * 2.0, BADGE_RADIUS * 2.0),
            ))
            .fill();
        }
        Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(
        NSSize::new(ICON_WIDTH, ICON_HEIGHT),
        false,
        &handler,
    );
    // The colours are already chosen; a template image would be re-tinted
    // by the button and lose the state colour and the accent dot alike.
    image.setTemplate(false);
    image.setAccessibilityDescription(Some(&NSString::from_str("Vitals")));
    image
}

impl Controller {
    /// Append the *Menu Bar Display* submenu to `menu` and point its rows
    /// at `self`. Runs after `init`. Present whether or not this is a
    /// bundle: the mode is a tray feature, not an updater one.
    pub(super) fn install_display_items(&self, menu: &NSMenu) {
        let mtm = MainThreadMarker::from(self);
        let submenu = NSMenu::new(mtm);
        submenu.setAutoenablesItems(false);
        for row in &self.ivars().display_items.rows {
            // SAFETY: `self` responds to `selectDisplayMode:`, defined in
            // `controller.rs`, and the row's tag carries the mode.
            unsafe {
                row.setTarget(Some(self));
                row.setAction(Some(sel!(selectDisplayMode:)));
            }
            submenu.addItem(row);
        }
        let parent = NSMenuItem::new(mtm);
        parent.setTitle(&NSString::from_str("Menu Bar Display"));
        parent.setEnabled(true);
        parent.setSubmenu(Some(&submenu));
        menu.addItem(&parent);
        self.refresh_display_items();
    }

    /// Checkmarks from the live mode. Called on install, on selection and
    /// from `menuWillOpen:`, so nothing is touched while the menu is
    /// closed beyond the selection itself.
    pub(super) fn refresh_display_items(&self) {
        let mode = self.ivars().display_mode.get();
        for (row, row_mode) in self.ivars().display_items.rows.iter().zip(DisplayMode::ALL) {
            row.setState(if row_mode == mode {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
        }
    }

    /// A mode row was clicked: persist it and apply it now, from the last
    /// sample already in hand — no waiting for the next tick, and no
    /// sampling just to repaint.
    pub(super) fn select_display_mode(&self, tag: isize) {
        let Some(mode) = DisplayMode::from_tag(tag) else {
            return;
        };
        if mode == self.ivars().display_mode.get() {
            return;
        }
        self.ivars().display_mode.set(mode);
        save_mode(mode);
        self.refresh_display_items();
        self.refresh_display();
    }

    /// Redraw for a badge change alone. The name predates the icon modes;
    /// `update_ui` calls it when update availability moves.
    pub(super) fn refresh_title(&self) {
        self.refresh_display();
    }

    /// Recompute what the status item should show and apply only the
    /// fields that moved. An unchanged state touches no AppKit at all —
    /// the idle budget rule. The one read it always makes in the icon
    /// modes is the button's effective appearance, so a light/dark flip
    /// is picked up on the next sample; Text mode does not even do that.
    pub(super) fn refresh_display(&self) {
        let mtm = MainThreadMarker::from(self);
        let mode = self.ivars().display_mode.get();
        let badge = self.ivars().update.state.borrow().available.is_some();
        let dark = mode != DisplayMode::Text
            && self.ivars().status_item.button(mtm).is_some_and(|button| {
                button
                    .effectiveAppearance()
                    .name()
                    .to_string()
                    .contains("Dark")
            });
        let next = display_state(
            mode,
            self.ivars().icon_state.get(),
            badge,
            dark,
            self.ivars().last_snapshot.borrow().as_ref(),
        );
        let last = self.ivars().last_display.borrow().clone();
        if last.as_ref() == Some(&next) {
            return;
        }
        if let Some(button) = self.ivars().status_item.button(mtm) {
            let image_moved = last.as_ref().is_none_or(|l| {
                (l.mode, l.icon, l.badge, l.dark) != (next.mode, next.icon, next.badge, next.dark)
            });
            if image_moved {
                match next.mode {
                    DisplayMode::Text => {
                        button.setImage(None);
                        button.setImagePosition(NSCellImagePosition::NoImage);
                    }
                    DisplayMode::Icon | DisplayMode::IconCpu => {
                        let image = self.icon_image(next.icon, next.badge, next.dark);
                        button.setImage(Some(&image));
                        button.setImagePosition(if next.mode == DisplayMode::Icon {
                            NSCellImagePosition::ImageOnly
                        } else {
                            NSCellImagePosition::ImageLeading
                        });
                        button.setImageHugsTitle(next.mode == DisplayMode::IconCpu);
                    }
                }
            }
            let title_moved = last.as_ref().is_none_or(|l| {
                (l.mode, &l.title, l.badge) != (next.mode, &next.title, next.badge)
            });
            if title_moved {
                match next.mode {
                    // The digits, with the badge dot after them as before.
                    DisplayMode::Text => {
                        let (text, badge_range) = TitleState {
                            title: next.title.clone(),
                            badge: next.badge,
                        }
                        .render();
                        match (badge_range, button.font()) {
                            (Some(range), Some(font)) => {
                                button.setAttributedTitle(&update_ui::styled(&text, &font, range))
                            }
                            _ => button.setTitle(&NSString::from_str(&text)),
                        }
                    }
                    // The badge is on the icon here; the title is bare.
                    DisplayMode::Icon | DisplayMode::IconCpu => {
                        button.setTitle(&NSString::from_str(&next.title));
                    }
                }
            }
            let tooltip_moved = last.as_ref().is_none_or(|l| l.tooltip != next.tooltip);
            if tooltip_moved {
                button.setToolTip(next.tooltip.as_deref().map(NSString::from_str).as_deref());
                match &next.tooltip {
                    Some(text) => {
                        button.setAccessibilityLabel(Some(&NSString::from_str("Vitals")));
                        let value = NSString::from_str(text);
                        // SAFETY: the value is an NSString, the type an
                        // accessibility value takes for a status item; the
                        // cast is a plain upcast.
                        unsafe {
                            button.setAccessibilityValue(Some(
                                &*(&*value as *const NSString as *const AnyObject),
                            ));
                        }
                    }
                    None => {
                        button.setAccessibilityLabel(None);
                        // SAFETY: clearing the value; no object is passed.
                        unsafe { button.setAccessibilityValue(None) };
                    }
                }
            }
        }
        *self.ivars().last_display.borrow_mut() = Some(next);
    }

    /// The cached icon for a variant, rendering it on first use. At most
    /// twenty exist (five states × badge × appearance) and each is a
    /// 24×18 handler image, so the cache is bounded and tiny; variants
    /// are built lazily rather than all at launch because most trays only
    /// ever show one or two.
    fn icon_image(&self, state: IconState, badge: bool, dark: bool) -> Retained<NSImage> {
        if let Some(image) = self.ivars().icon_cache.borrow().get(&(state, badge, dark)) {
            return image.clone();
        }
        let image = render_icon(state, badge);
        self.ivars()
            .icon_cache
            .borrow_mut()
            .insert((state, badge, dark), image.clone());
        image
    }
}
