use std::cell::{Cell, RefCell};

use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained};
use objc2_app_kit::{
    NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSEventMask,
    NSEventModifierFlags, NSEventType, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusBarButton,
    NSStatusItem, NSVariableStatusItemLength, NSView,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};

use crate::{
    Error, Icon, Result,
    backend::BackendEvent,
    menu::{MenuItemId, NativeMenuItem},
    tray::TraySnapshot,
};

struct TargetIvars {
    events: async_channel::Sender<BackendEvent>,
    status_item: Retained<NSStatusItem>,
    /// The menu a secondary click opens while the primary click activates.
    secondary_menu: RefCell<Option<Retained<NSMenu>>>,
    mappings: RefCell<Vec<(isize, u64, MenuItemId)>>,
    next_tag: Cell<isize>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. This object is main
    // thread-only and all of its ivars are initialized before `init` returns.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = TargetIvars]
    struct TrayTarget;

    // SAFETY: NSObjectProtocol has no additional invariants.
    unsafe impl NSObjectProtocol for TrayTarget {}

    impl TrayTarget {
        #[unsafe(method(trayActivated:))]
        fn tray_activated(&self, sender: &NSStatusBarButton) {
            let menu = self.ivars().secondary_menu.borrow().clone();
            if let Some(menu) = menu
                && is_secondary_click(self.mtm())
            {
                // The open menu runs a nested event loop that may rebuild or
                // close the tray, so don't use `self` after `performClick`.
                let status_item = self.ivars().status_item.clone();
                // Attach the menu for this click only, so AppKit positions it
                // and highlights the button.
                status_item.setMenu(Some(&menu));
                // SAFETY: A status bar button accepts a nil sender.
                unsafe { sender.performClick(None) };
                status_item.setMenu(None);
            } else {
                let _ = self.ivars().events.try_send(BackendEvent::Activated { token: None });
            }
        }

        #[unsafe(method(trayMenuItemInvoked:))]
        fn tray_menu_item_invoked(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            if let Some((_, generation, id)) = self
                .ivars()
                .mappings
                .borrow()
                .iter()
                .find(|(candidate, _, _)| *candidate == tag)
            {
                let _ = self
                    .ivars()
                    .events
                    .try_send(BackendEvent::MenuItemClicked {
                        generation: *generation,
                        id: *id,
                    });
            }
        }
    }
);

impl TrayTarget {
    fn new(
        mtm: MainThreadMarker,
        events: async_channel::Sender<BackendEvent>,
        status_item: Retained<NSStatusItem>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetIvars {
            events,
            status_item,
            secondary_menu: RefCell::new(None),
            mappings: RefCell::new(Vec::new()),
            next_tag: Cell::new(1),
        });
        // SAFETY: NSObject's `init` has its declared signature.
        unsafe { msg_send![super(this), init] }
    }

    fn allocate_tag(&self, generation: u64, id: MenuItemId) -> isize {
        let tag = self.ivars().next_tag.get();
        self.ivars().next_tag.set(tag.saturating_add(1).max(1));
        self.ivars()
            .mappings
            .borrow_mut()
            .push((tag, generation, id));
        tag
    }

    fn reset_mappings(&self) {
        self.ivars().mappings.borrow_mut().clear();
    }

    fn set_secondary_menu(&self, menu: Option<Retained<NSMenu>>) {
        *self.ivars().secondary_menu.borrow_mut() = menu;
    }
}

/// Whether the click being handled is a right-click or a Control-click.
fn is_secondary_click(mtm: MainThreadMarker) -> bool {
    NSApplication::sharedApplication(mtm)
        .currentEvent()
        .is_some_and(|event| match event.r#type() {
            NSEventType::RightMouseUp => true,
            NSEventType::LeftMouseUp => event
                .modifierFlags()
                .contains(NSEventModifierFlags::Control),
            _ => false,
        })
}

pub(crate) struct MacTray {
    mtm: MainThreadMarker,
    status_bar: Retained<NSStatusBar>,
    status_item: Retained<NSStatusItem>,
    target: Retained<TrayTarget>,
    menu: Option<Retained<NSMenu>>,
    image: Option<Retained<NSImage>>,
    closed: bool,
}

impl MacTray {
    pub(crate) fn new(
        snapshot: &TraySnapshot,
        events: async_channel::Sender<BackendEvent>,
    ) -> Result<Self> {
        let mtm = MainThreadMarker::new().ok_or(Error::WrongThread)?;
        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
        let target = TrayTarget::new(mtm, events, status_item.clone());
        let mut tray = Self {
            mtm,
            status_bar,
            status_item,
            target,
            menu: None,
            image: None,
            closed: false,
        };
        tray.apply_snapshot(snapshot)?;
        Ok(tray)
    }

    pub(crate) fn apply(&mut self, old: &TraySnapshot, new: &TraySnapshot) -> Result<()> {
        if self.closed {
            return Err(Error::Closed);
        }
        if old.icon_revision != new.icon_revision || old.icon != new.icon {
            self.set_icon(new.icon.as_ref())?;
        }
        if old.title != new.title || old.tooltip != new.tooltip {
            self.set_button_text(new);
        }
        if old.visible != new.visible {
            self.status_item.setVisible(new.visible);
        }
        if old.activatable != new.activatable {
            self.set_activation(new.activatable);
        }
        if old.menu != new.menu || old.activatable != new.activatable {
            self.set_menu(new)?;
        }
        Ok(())
    }

    pub(crate) fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.status_item.setMenu(None);
        self.set_activation(false);
        self.status_bar.removeStatusItem(&self.status_item);
        self.target.reset_mappings();
        self.target.set_secondary_menu(None);
        self.menu = None;
        self.image = None;
        self.closed = true;
        Ok(())
    }

    fn apply_snapshot(&mut self, snapshot: &TraySnapshot) -> Result<()> {
        self.set_icon(snapshot.icon.as_ref())?;
        self.set_button_text(snapshot);
        self.set_activation(snapshot.activatable);
        self.status_item.setVisible(snapshot.visible);
        self.set_menu(snapshot)
    }

    fn set_activation(&self, activatable: bool) {
        let Some(button) = self.status_item.button(self.mtm) else {
            return;
        };
        // SAFETY: `TrayTarget` implements the selected action method and is
        // retained by `MacTray` for at least as long as the status button.
        unsafe {
            if activatable {
                button.setTarget(Some(self.target.as_ref()));
                button.setAction(Some(objc2::sel!(trayActivated:)));
            } else {
                button.setAction(None);
                button.setTarget(None);
            }
        }
    }

    fn set_button_text(&self, snapshot: &TraySnapshot) {
        if let Some(button) = self.status_item.button(self.mtm) {
            button.setTitle(&NSString::from_str(
                snapshot.title.as_deref().unwrap_or_default(),
            ));
            let tooltip = snapshot.tooltip.as_deref().map(NSString::from_str);
            button.setToolTip(tooltip.as_deref());
        }
    }

    fn set_icon(&mut self, icon: Option<&Icon>) -> Result<()> {
        self.image = icon.map(Icon::to_ns_image).transpose()?;
        if let Some(image) = &self.image {
            // Native representations may have been edited in place since the
            // last submission. Repainting alone can reuse stale image caches.
            image.recache();
        }
        if let Some(button) = self.status_item.button(self.mtm) {
            button.setImage(self.image.as_deref());
            // Setting the same native image again must still repaint after
            // callers edit it through the low-level API.
            NSView::setNeedsDisplay(&button, true);
        }
        Ok(())
    }

    fn set_menu(&mut self, snapshot: &TraySnapshot) -> Result<()> {
        self.target.reset_mappings();
        self.menu = snapshot
            .menu
            .as_ref()
            .map(|snapshot| {
                build_menu(
                    "gpui-tray",
                    &snapshot.items,
                    snapshot.generation,
                    &self.target,
                    self.mtm,
                )
            })
            .transpose()?;
        // An attached menu takes every click, so with an activation handler
        // the target opens the menu on a secondary click instead.
        let (attached, secondary) = if snapshot.activatable {
            (None, self.menu.clone())
        } else {
            (self.menu.clone(), None)
        };
        self.status_item.setMenu(attached.as_deref());
        if let Some(button) = self.status_item.button(self.mtm) {
            let mut clicks = NSEventMask::LeftMouseUp;
            if secondary.is_some() {
                clicks |= NSEventMask::RightMouseUp;
            }
            button.sendActionOn(clicks);
        }
        self.target.set_secondary_menu(secondary);
        Ok(())
    }
}

impl Drop for MacTray {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn build_menu(
    title: &str,
    items: &[NativeMenuItem],
    generation: u64,
    target: &TrayTarget,
    mtm: MainThreadMarker,
) -> Result<Retained<NSMenu>> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    // Otherwise AppKit enables every item whose target responds to its action, ignoring setEnabled.
    menu.setAutoenablesItems(false);
    for item in items {
        match item {
            NativeMenuItem::Separator => menu.addItem(&NSMenuItem::separatorItem(mtm)),
            NativeMenuItem::Item {
                id,
                label,
                checked,
                enabled,
            } => {
                // SAFETY: The selector is implemented by TrayTarget and target is retained by MacTray.
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(label),
                        Some(objc2::sel!(trayMenuItemInvoked:)),
                        &NSString::new(),
                    )
                };
                item.setTag(target.allocate_tag(generation, *id));
                item.setEnabled(*enabled);
                item.setState(if *checked {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
                // SAFETY: `target` outlives every menu built here.
                unsafe { item.setTarget(Some(target)) };
                menu.addItem(&item);
            }
            NativeMenuItem::Submenu {
                label,
                enabled,
                items,
            } => {
                // SAFETY: A submenu container has no action selector.
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(label),
                        None,
                        &NSString::new(),
                    )
                };
                item.setEnabled(*enabled);
                let submenu = build_menu(label, items, generation, target, mtm)?;
                item.setSubmenu(Some(&submenu));
                menu.addItem(&item);
            }
        }
    }
    Ok(menu)
}
