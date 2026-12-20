//! Lets the native macOS menu bar display keyboard shortcuts without acting on them.
//!
//! AppKit offers key presses to the menu bar before the window. That would take Cmd+C/V away from
//! text fields, and single-key shortcuts away from typing. The app does its own shortcut handling
//! (which knows about focus and remapped keys), so the menu bar only answers for a few menus.
//!
//! (`NSMenuDelegate`'s `menuHasKeyEquivalent:...` looks made for this, but AppKit doesn't consult
//! it for menus that are already populated.)

use objc2::runtime::AnyObject;
use objc2::{declare_class, ffi, mutability, ClassType, DeclaredClass};
use objc2_app_kit::{NSApplication, NSEvent, NSMenu};
use objc2_foundation::MainThreadMarker;

/// Menus whose shortcuts AppKit handles: standard commands like Hide, Minimize and Quit.
const NATIVE_SHORTCUT_MENUS: [&str; 2] = ["Lightningbeam", "Window"];

declare_class!(
    struct MenuBar;

    unsafe impl ClassType for MenuBar {
        type Super = NSMenu;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "LightningbeamMenuBar";
    }

    impl DeclaredClass for MenuBar {}

    unsafe impl MenuBar {
        #[method(performKeyEquivalent:)]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            (0..unsafe { self.numberOfItems() })
                .filter_map(|i| unsafe { self.itemAtIndex(i)?.submenu() })
                .filter(|menu| NATIVE_SHORTCUT_MENUS.contains(&unsafe { menu.title() }.to_string().as_str()))
                .any(|menu| unsafe { menu.performKeyEquivalent(event) })
        }
    }
);

/// Apply this to the current menu bar. Call after installing it.
pub fn leave_shortcuts_to_app() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(menu_bar) = (unsafe { NSApplication::sharedApplication(mtm).mainMenu() }) else { return };
    // muda creates the menu bar itself, so change the class of the existing object.
    // SAFETY: it's a plain NSMenu, and MenuBar is a subclass of that which adds no storage.
    if menu_bar.class() == NSMenu::class() {
        let object: *const NSMenu = &*menu_bar;
        unsafe { ffi::object_setClass(object as *mut AnyObject as *mut _, MenuBar::class() as *const _ as *const _) };
    }
}
