//! The GTK4 browse UI (Phase 3b; plain GTK4 since Phase 26). Programmatic
//! widgets (no `.ui`
//! templates); all data logic lives in `conservatory-core`.

pub mod accent;
#[cfg(feature = "audiobooks")]
pub mod audiobooks;
pub mod coalescing;
pub mod covers;
pub mod facet_pane;
pub mod fields;
pub mod inspector;
pub mod now_bar;
pub mod now_playing_full;
pub mod now_playing_panel;
pub mod objects;
#[cfg(feature = "podcasts")]
pub mod podcasts;
pub mod queue_panel;
pub mod rows;
pub mod shortcuts;
pub mod sound;
pub mod spectrum;
pub mod status_page;
pub mod track_list;
pub mod waveform;
pub mod window;

/// Close `window` on Escape; re-exported from vir-gtk's widget kit (1.4.0),
/// whose capture-phase shape supersedes the local default-phase copy.
pub use vir_gtk::widgets::close_on_escape;

#[cfg(any(feature = "podcasts", feature = "audiobooks"))]
pub(crate) type TabContextMenu = std::rc::Rc<std::cell::RefCell<Option<gtk4::PopoverMenu>>>;

/// Tie the manually parented menu to the view's attachment to a window.
/// Tab callbacks can retain the view after it leaves the window, so detach
/// and release the menu on unroot even if the view itself is still alive.
#[cfg(any(feature = "podcasts", feature = "audiobooks"))]
pub(crate) fn tab_context_menu(
    view: &impl gtk4::prelude::IsA<gtk4::Widget>,
    model: gtk4::gio::Menu,
) -> TabContextMenu {
    use gtk4::prelude::*;

    let menu = TabContextMenu::default();
    view.connect_root_notify({
        let menu = menu.clone();
        move |view| {
            if view.root().is_some() {
                if menu.borrow().is_none() {
                    let popover = gtk4::PopoverMenu::from_model(Some(&model));
                    popover.set_has_arrow(false);
                    popover.set_halign(gtk4::Align::Start);
                    popover.set_parent(view);
                    *menu.borrow_mut() = Some(popover);
                }
            } else {
                let popover = menu.borrow_mut().take();
                if let Some(popover) = popover {
                    popover.unparent();
                }
            }
        }
    });
    menu
}

/// A failed worker command must never vanish silently. A wedged worker used
/// to make queue / playlist / preference edits disappear behind `let _ =`
/// with no trace (38 call sites); the short `block_on` commands route their
/// result through here instead, so a failure logs at error level and reaches
/// stderr under any filter. `#[track_caller]` points the log line at the
/// call site, not this helper.
#[track_caller]
pub(crate) fn log_worker_err<T>(result: conservatory_core::errors::Result<T>) {
    if let Err(e) = result {
        tracing::error!(
            caller = %std::panic::Location::caller(),
            error = %e,
            "worker command failed; the change did not land"
        );
    }
}

#[cfg(all(test, any(feature = "podcasts", feature = "audiobooks")))]
mod context_menu_tests {
    use super::tab_context_menu;
    use gtk4::prelude::*;

    #[test]
    #[ignore = "requires a graphical display"]
    fn leaving_the_window_releases_the_menu_while_the_view_is_still_owned() {
        gtk4::init().unwrap();
        let window = gtk4::Window::new();
        let view = gtk4::ColumnView::new(None::<gtk4::SelectionModel>);
        let menu = tab_context_menu(&view, gtk4::gio::Menu::new());

        window.set_child(Some(&view));
        let first_popup = menu.borrow().as_ref().unwrap().downgrade();
        window.set_child(gtk4::Widget::NONE);
        assert!(menu.borrow().is_none());
        assert!(first_popup.upgrade().is_none());

        window.set_child(Some(&view));
        assert!(menu.borrow().is_some());
        window.set_child(gtk4::Widget::NONE);
        assert!(menu.borrow().is_none());
    }
}
