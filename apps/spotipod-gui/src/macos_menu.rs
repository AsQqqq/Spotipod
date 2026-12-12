//! macOS menu bar: app menu (About, Hide, Quit), Edit menu for the webview and the
//! SpotiPod status item that opens the Click Wheel popover.

use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAboutPanelOptionApplicationName, NSAboutPanelOptionApplicationVersion,
    NSAboutPanelOptionCredits, NSAboutPanelOptionVersion, NSApplication, NSColor,
    NSControlStateValueOff, NSControlStateValueOn, NSEventMask,
    NSEventModifierFlags, NSEventType, NSFont, NSFontAttributeName, NSForegroundColorAttributeName,
    NSImage, NSMenu, NSMenuItem, NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSScreen,
    NSSquareStatusItemLength, NSStatusBar, NSStatusItem, NSTextAlignment,
};
use objc2_foundation::{NSAttributedString, NSDictionary, NSString, ns_string};
use spotipod_core::settings::{AUTHOR, COMPANY, VERSION};
use tao::event_loop::EventLoopProxy;

const APP_NAME: &str = "SpotiPod";
const REPOSITORY: &str = "github.com/AsQqqq/SpotiPOD";
const COPYRIGHT: &str = "Copyright © 2026 trade-cloud. PolyForm Noncommercial 1.0.0.";
/// User event that runs the normal shutdown path in main.rs.
const QUIT_EVENT: &str = "__quit__";
/// Gap between the menu bar and the Click Wheel popover, points.
const POPOVER_GAP: f64 = 4.0;

static PROXY: OnceLock<Mutex<EventLoopProxy<String>>> = OnceLock::new();

thread_local! {
    /// The status item, its right-click menu and that menu's Launch at Login entry
    /// (main thread only).
    static STATUS_ITEM: RefCell<Option<StatusItem>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SpotiPodMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(showAbout:))]
        fn show_about(&self, _sender: Option<&AnyObject>) {
            show_about_panel(self.mtm());
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            send(QUIT_EVENT.to_string());
        }

        #[unsafe(method(openMain:))]
        fn open_main(&self, _sender: Option<&AnyObject>) {
            send(crate::SHOW_MAIN_EVENT.to_string());
        }

        #[unsafe(method(toggleLaunchAtLogin:))]
        fn toggle_launch_at_login(&self, _sender: Option<&AnyObject>) {
            send(crate::TOGGLE_LAUNCH_AT_LOGIN_EVENT.to_string());
        }

        #[unsafe(method(statusItemClicked:))]
        fn status_item_clicked(&self, _sender: Option<&AnyObject>) {
            status_item_clicked(self.mtm());
        }
    }
);

struct StatusItem {
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    launch_at_login: Retained<NSMenuItem>,
}

fn send(event: String) {
    if let Some(proxy) = PROXY.get() {
        _ = proxy.lock().unwrap().send_event(event);
    }
}

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// Builds the main menu. Call on the main thread before the event loop runs.
pub fn install(proxy: EventLoopProxy<String>) {
    let Some(mtm) = MainThreadMarker::new() else {
        log::error!("could not build the menu outside the main thread");
        return;
    };
    _ = PROXY.set(Mutex::new(proxy));
    // Menu items hold their target weakly; keep it for the app's lifetime.
    let target: &'static MenuTarget = Box::leak(Box::new(MenuTarget::new(mtm)));

    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(APP_NAME));
    app_menu.addItem(&item(mtm, &format!("About {APP_NAME}"), Some(sel!(showAbout:)), "", Some(target)));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&item(mtm, &format!("Hide {APP_NAME}"), Some(sel!(hide:)), "h", None));
    let hide_others = item(mtm, "Hide Others", Some(sel!(hideOtherApplications:)), "h", None);
    hide_others.setKeyEquivalentModifierMask(
        NSEventModifierFlags::Command | NSEventModifierFlags::Option,
    );
    app_menu.addItem(&hide_others);
    app_menu.addItem(&item(mtm, "Show All", Some(sel!(unhideAllApplications:)), "", None));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&item(mtm, &format!("Quit {APP_NAME}"), Some(sel!(quit:)), "q", Some(target)));

    // Standard first-responder actions, so copy/paste work in the login page.
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Edit"));
    edit_menu.addItem(&item(mtm, "Undo", Some(sel!(undo:)), "z", None));
    edit_menu.addItem(&item(mtm, "Redo", Some(sel!(redo:)), "Z", None));
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    edit_menu.addItem(&item(mtm, "Cut", Some(sel!(cut:)), "x", None));
    edit_menu.addItem(&item(mtm, "Copy", Some(sel!(copy:)), "c", None));
    edit_menu.addItem(&item(mtm, "Paste", Some(sel!(paste:)), "v", None));
    edit_menu.addItem(&item(mtm, "Select All", Some(sel!(selectAll:)), "a", None));

    let menubar = NSMenu::new(mtm);
    for submenu in [&app_menu, &edit_menu] {
        let holder = NSMenuItem::new(mtm);
        holder.setSubmenu(Some(submenu));
        menubar.addItem(&holder);
    }
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&menubar));

    install_status_item(mtm, target);
}

/// SpotiPod icon on the right of the menu bar: left click toggles the Click Wheel
/// popover, right click (or Control-click) shows Open / Launch at Login / Quit.
fn install_status_item(mtm: MainThreadMarker, target: &'static MenuTarget) {
    let status_item = NSStatusBar::systemStatusBar().statusItemWithLength(NSSquareStatusItemLength);
    let Some(button) = status_item.button(mtm) else {
        log::error!("could not create the menu bar item");
        return;
    };

    let description = NSString::from_str(APP_NAME);
    let image = ["ipod", "circle.circle"].into_iter().find_map(|symbol| {
        NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            Some(&description),
        )
    });
    match image {
        Some(image) => {
            // Template images follow the menu bar's light / dark appearance.
            image.setTemplate(true);
            button.setImage(Some(&image));
        }
        None => button.setTitle(&NSString::from_str("\u{266b}")),
    }
    unsafe {
        button.setTarget(Some(target));
        button.setAction(Some(sel!(statusItemClicked:)));
    }
    button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);

    let menu = NSMenu::new(mtm);
    menu.addItem(&item(mtm, &format!("Open {APP_NAME}"), Some(sel!(openMain:)), "", Some(target)));
    let launch_at_login = item(mtm, "Launch at Login", Some(sel!(toggleLaunchAtLogin:)), "", Some(target));
    menu.addItem(&launch_at_login);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&item(mtm, &format!("Quit {APP_NAME}"), Some(sel!(quit:)), "", Some(target)));

    STATUS_ITEM.with(|cell| {
        *cell.borrow_mut() = Some(StatusItem {
            item: status_item,
            menu,
            launch_at_login,
        })
    });
}

fn status_item_clicked(mtm: MainThreadMarker) {
    let secondary = NSApplication::sharedApplication(mtm)
        .currentEvent()
        .is_some_and(|event| {
            event.r#type() == NSEventType::RightMouseUp
                || event.modifierFlags().contains(NSEventModifierFlags::Control)
        });

    STATUS_ITEM.with(|cell| {
        let cell = cell.borrow();
        let Some(status) = cell.as_ref() else {
            return;
        };
        if secondary {
            status.launch_at_login.setState(if crate::login_item::is_enabled() {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            #[allow(deprecated)]
            status.item.popUpStatusItemMenu(&status.menu);
        } else if let Some((x, y)) = popover_origin(mtm, &status.item) {
            send(format!("{}:{x}:{y}", crate::TRAY_TOGGLE_EVENT));
        }
    });
}

/// Top-left corner for the popover, centered under the status item, in tao's
/// coordinates (logical points from the top-left of the primary screen).
fn popover_origin(mtm: MainThreadMarker, status_item: &NSStatusItem) -> Option<(f64, f64)> {
    let window = status_item.button(mtm)?.window()?;
    let frame = window.frame();
    let primary = NSScreen::screens(mtm).firstObject()?.frame();
    let bounds = window.screen().map_or(primary, |screen| screen.frame());

    let size = crate::POPOVER_SIZE;
    let min_x = bounds.origin.x + POPOVER_GAP;
    let max_x = (bounds.origin.x + bounds.size.width - size - POPOVER_GAP).max(min_x);
    let x = (frame.origin.x + frame.size.width / 2.0 - size / 2.0).clamp(min_x, max_x);
    // AppKit measures y upwards from the bottom of the primary screen.
    let y = primary.size.height - frame.origin.y + POPOVER_GAP;
    Some((x, y))
}

fn item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<Sel>,
    key: &str,
    target: Option<&MenuTarget>,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    };
    if let Some(target) = target {
        unsafe { item.setTarget(Some(target)) };
    }
    item
}

/// Standard About panel filled with the same data as Settings > About.
fn show_about_panel(mtm: MainThreadMarker) {
    let name = NSString::from_str(APP_NAME);
    let version = NSString::from_str(VERSION);
    let build = NSString::from_str("");
    let credits = credits();
    let copyright = NSString::from_str(COPYRIGHT);

    let keys: [&NSString; 5] = unsafe {
        [
            NSAboutPanelOptionApplicationName,
            NSAboutPanelOptionApplicationVersion,
            NSAboutPanelOptionVersion,
            NSAboutPanelOptionCredits,
            ns_string!("Copyright"),
        ]
    };
    let values: [&AnyObject; 5] = [&name, &version, &build, &credits, &copyright];
    let options = NSDictionary::from_slices(&keys, &values);

    let app = NSApplication::sharedApplication(mtm);
    unsafe { app.orderFrontStandardAboutPanelWithOptions(&options) };
}

fn credits() -> Retained<NSAttributedString> {
    let text = NSString::from_str(&format!(
        "Company: {COMPANY}\nAuthor: {AUTHOR}\n{REPOSITORY}"
    ));
    let font = NSFont::systemFontOfSize(NSFont::smallSystemFontSize());
    let color = NSColor::secondaryLabelColor();
    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setAlignment(NSTextAlignment::Center);

    let keys = unsafe {
        [
            NSFontAttributeName,
            NSForegroundColorAttributeName,
            NSParagraphStyleAttributeName,
        ]
    };
    let values: [&AnyObject; 3] = [&font, &color, &paragraph];
    let attributes = NSDictionary::from_slices(&keys, &values);
    unsafe { NSAttributedString::new_with_attributes(&text, &attributes) }
}
