//! Sending files to the phone (a file chooser or drag and drop anywhere on the window) and opening
//! the folder the daemon saves received files into (`SmartConnect/` in Downloads).

use std::path::PathBuf;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::daemon;

/// Where the daemon saves files the phone sends (it uses the same XDG download directory).
pub fn received_dir() -> PathBuf {
    glib::user_special_dir(glib::UserDirectory::Downloads)
        .unwrap_or_else(|| glib::home_dir().join("Downloads"))
        .join("SmartConnect")
}

/// Asks the daemon to send `paths` to the phone and reports the outcome as a toast.
pub fn send(toasts: &adw::ToastOverlay, paths: Vec<PathBuf>) {
    let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if files.is_empty() {
        toasts.add_toast(adw::Toast::new("Only files can be sent to the phone, not folders"));
        return;
    }
    let n = files.len();
    let names: Vec<String> = files.iter().filter_map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned())).collect();
    let line = serde_json::json!({ "cmd": "send_files", "paths": files }).to_string();
    toasts.add_toast(adw::Toast::new(&if n == 1 { format!("Sending {}…", names[0]) } else { format!("Sending {n} files…") }));
    let weak = toasts.downgrade();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || daemon::command(&line)).await;
        let Some(toasts) = weak.upgrade() else { return };
        let text = match result {
            Ok(Ok(r)) if r.ok => if n == 1 { format!("Sent {} to the phone", names[0]) } else { format!("Sent {n} files to the phone") },
            Ok(Ok(r)) => format!("Couldn't send: {}", r.message),
            Ok(Err(e)) => format!("Couldn't send: {e}"),
            Err(_) => "Couldn't send: the request failed".to_owned(),
        };
        toasts.add_toast(adw::Toast::new(&text));
    });
}

/// A drop target that sends any files dropped on `widget` to the phone.
pub fn add_drop_target(widget: &impl IsA<gtk::Widget>, toasts: &adw::ToastOverlay) {
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let toasts = toasts.clone();
    target.connect_drop(move |_, value, _, _| {
        let Ok(list) = value.get::<gdk::FileList>() else { return false };
        let paths: Vec<PathBuf> = list.files().iter().filter_map(gio::File::path).collect();
        if paths.is_empty() {
            return false;
        }
        send(&toasts, paths);
        true
    });
    widget.add_controller(target);
}

/// The Files page's "Send and receive" group.
pub fn section(toasts: &adw::ToastOverlay) -> gtk::Widget {
    let send_row = adw::ActionRow::builder()
        .title("Send files to the phone")
        .subtitle("Or drop files anywhere on this window.")
        .build();
    let choose = gtk::Button::builder().label("Choose files…").css_classes(["suggested-action"]).valign(gtk::Align::Center).build();
    send_row.add_suffix(&choose);
    let t = toasts.clone();
    choose.connect_clicked(move |b| {
        let dialog = gtk::FileDialog::builder().title("Send to the phone").accept_label("Send").build();
        let parent = b.root().and_downcast::<gtk::Window>();
        let t = t.clone();
        dialog.open_multiple(parent.as_ref(), gio::Cancellable::NONE, move |res| match res {
            Ok(list) => {
                let paths: Vec<PathBuf> = (0..list.n_items()).filter_map(|i| list.item(i).and_downcast::<gio::File>()).filter_map(|f| f.path()).collect();
                send(&t, paths);
            }
            Err(e) if !e.matches(gtk::DialogError::Dismissed) => t.add_toast(adw::Toast::new(&format!("Could not choose files: {e}"))),
            Err(_) => {}
        });
    });

    let dir = received_dir();
    let recv_row = adw::ActionRow::builder()
        .title("Received files")
        .subtitle(format!("Files the phone sends with Send files are saved to {}", dir.display()))
        .build();
    let open = gtk::Button::builder().label("Open").valign(gtk::Align::Center).build();
    recv_row.add_suffix(&open);
    let t = toasts.clone();
    open.connect_clicked(move |_| {
        let dir = received_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            t.add_toast(adw::Toast::new(&format!("Could not create {}: {e}", dir.display())));
            return;
        }
        let uri = gio::File::for_path(&dir).uri();
        if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE) {
            t.add_toast(adw::Toast::new(&format!("Could not open the folder: {e}")));
        }
    });

    let group = adw::PreferencesGroup::builder().title("Send and receive").build();
    group.add(&send_row);
    group.add(&recv_row);
    group.upcast()
}
