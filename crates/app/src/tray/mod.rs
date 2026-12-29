//! The menu bar face of `vitals`.
//!
//! `status_item` is pure and unit-tested; `controller` is the AppKit object
//! that owns the item, and `display` renders what `status_item` produces
//! onto it (digits, or a state-tinted icon). Nothing in this module may be
//! touched off the main thread. `MainThreadMarker` enforces that for callers holding a
//! `&Controller`, but not for the Objective-C runtime, which will happily
//! invoke a registered selector from whatever thread posted the notification;
//! see `controller`'s note on `powerChanged:`.

mod child;
mod controller;
mod display;
pub mod login_item;
pub mod panel;
pub mod status_item;
mod update_ui;

use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::MainThreadMarker;

use crate::update::release::Source;

/// Run the menu bar app. Never returns.
///
/// `source` is where updates are looked up; it is only used when this
/// process runs from a bundle.
pub fn run(source: Source) -> ! {
    let mtm = MainThreadMarker::new().expect("tray must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    // Accessory: menu bar only, no Dock icon, no menu bar menus of its own.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // Held for the lifetime of the run loop: the status item, the menu
    // delegate and the notification centre all reference it unretained.
    let controller = controller::Controller::new(mtm, source);
    // A bundled launch enrols itself as a login item, once; the status item
    // already exists, so a slow ServiceManagement call cannot delay it.
    if update_ui::is_bundled() {
        login_item::register_once();
    }
    // The delegate is what receives the Finder double-click of an already
    // running LSUIElement app; without it that click is silently swallowed.
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    app.run();
    unreachable!("NSApplication::run does not return")
}
