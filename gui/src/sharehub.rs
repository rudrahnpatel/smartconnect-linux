//! Share Hub page: files the phone put in its hub (thumbnail, Save) and files this PC shares there
//! (Add files…, drop files on the page, Remove). The daemon does the work (`hub_*` commands).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use serde::Deserialize;
use serde_json::json;

use crate::daemon;

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct PhoneItem {
    file_id: String,
    name: String,
    size: u64,
    time: i64,
    #[serde(default)]
    device: String,
    #[serde(default)]
    icon: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct PcItem {
    file_id: String,
    name: String,
    size: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct HubList {
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    phone: Vec<PhoneItem>,
    #[serde(default)]
    pc: Vec<PcItem>,
    #[serde(default)]
    problem: Option<String>,
}

pub struct ShareHubPage {
    toasts: adw::ToastOverlay,
    status: gtk::Label,
    phone_group: adw::PreferencesGroup,
    phone_rows: RefCell<Vec<gtk::Widget>>,
    pc_group: adw::PreferencesGroup,
    pc_rows: RefCell<Vec<gtk::Widget>>,
    last: RefCell<Option<HubList>>,
    root: gtk::Widget,
}

impl ShareHubPage {
    pub fn build(toasts: &adw::ToastOverlay) -> (Rc<Self>, gtk::Widget) {
        let title = gtk::Label::builder().label("Share Hub").xalign(0.0).hexpand(true).css_classes(["title-2"]).build();
        let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Refresh").valign(gtk::Align::Center).build();
        let add = gtk::Button::builder().label("Add files…").css_classes(["suggested-action"]).valign(gtk::Align::Center).build();
        let header = gtk::Box::builder().spacing(8).build();
        header.append(&title);
        header.append(&refresh);
        header.append(&add);
        let status = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .label("Files in the phone's Share hub appear here. Add files, or drop them on this page, to put them in the hub for the phone.")
            .build();
        let phone_group = adw::PreferencesGroup::builder().title("From your phone").build();
        let pc_group = adw::PreferencesGroup::builder().title("From this PC").build();
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .build();
        column.append(&header);
        column.append(&status);
        column.append(&phone_group);
        column.append(&pc_group);
        let clamp = adw::Clamp::builder().maximum_size(900).child(&column).build();
        let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&clamp).build();

        let page = Rc::new(Self {
            toasts: toasts.clone(),
            status,
            phone_group,
            phone_rows: RefCell::default(),
            pc_group,
            pc_rows: RefCell::default(),
            last: RefCell::default(),
            root: scroll.clone().upcast(),
        });

        let weak = Rc::downgrade(&page);
        refresh.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.refresh();
            }
        });
        let weak = Rc::downgrade(&page);
        add.connect_clicked(move |b| {
            let Some(p) = weak.upgrade() else { return };
            let dialog = gtk::FileDialog::builder().title("Add to Share Hub").accept_label("Add").build();
            let parent = b.root().and_downcast::<gtk::Window>();
            let weak = Rc::downgrade(&p);
            dialog.open_multiple(parent.as_ref(), gio::Cancellable::NONE, move |res| {
                let Some(p) = weak.upgrade() else { return };
                match res {
                    Ok(list) => {
                        let paths: Vec<PathBuf> = (0..list.n_items()).filter_map(|i| list.item(i).and_downcast::<gio::File>()).filter_map(|f| f.path()).collect();
                        p.add(paths);
                    }
                    Err(e) if !e.matches(gtk::DialogError::Dismissed) => p.toast(&format!("Could not choose files: {e}")),
                    Err(_) => {}
                }
            });
        });

        // Files dropped on this page go into the hub (the window-wide drop target sends instead).
        let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(&page);
        target.connect_drop(move |_, value, _, _| {
            let (Some(p), Ok(list)) = (weak.upgrade(), value.get::<gdk::FileList>()) else { return false };
            let paths: Vec<PathBuf> = list.files().iter().filter_map(gio::File::path).collect();
            if paths.is_empty() {
                return false;
            }
            p.add(paths);
            true
        });
        scroll.add_controller(target);

        // While the page is on screen, follow the phone's hub every few seconds.
        let weak = Rc::downgrade(&page);
        glib::timeout_add_local(Duration::from_secs(4), move || {
            let Some(p) = weak.upgrade() else { return glib::ControlFlow::Break };
            if p.root.is_mapped() {
                p.refresh();
            }
            glib::ControlFlow::Continue
        });

        (page, scroll.upcast())
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// Fetches the hub from the daemon and redraws it if it changed.
    pub fn refresh(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(|| daemon::command(r#"{"cmd":"hub_list"}"#)).await;
            let Some(p) = weak.upgrade() else { return };
            match result {
                Ok(Ok(r)) if r.ok => match serde_json::from_value::<HubList>(r.raw) {
                    Ok(list) => p.show(list),
                    Err(e) => p.status.set_label(&format!("Unexpected reply from smartconnectd: {e}")),
                },
                Ok(Ok(r)) => p.status.set_label(&r.message),
                Ok(Err(e)) => p.status.set_label(&e),
                Err(_) => p.status.set_label("The request failed."),
            }
        });
    }

    fn show(self: &Rc<Self>, list: HubList) {
        if self.last.borrow().as_ref() == Some(&list) {
            return;
        }
        let status = match (&list.problem, list.connected) {
            (Some(problem), _) => problem.clone(),
            (None, false) => "The phone isn't connected. The hub is shown as last seen.".to_owned(),
            (None, true) => "Files in the phone's Share hub appear here. Add files, or drop them on this page, to put them in the hub for the phone.".to_owned(),
        };
        self.status.set_label(&status);

        for row in self.phone_rows.borrow_mut().drain(..) {
            self.phone_group.remove(&row);
        }
        if list.phone.is_empty() {
            let empty = adw::ActionRow::builder().title("Nothing yet").subtitle("On the phone, open Smart Connect → Share hub and add files.").build();
            self.phone_group.add(&empty);
            self.phone_rows.borrow_mut().push(empty.upcast());
        }
        for item in &list.phone {
            let row = self.phone_row(item);
            self.phone_group.add(&row);
            self.phone_rows.borrow_mut().push(row.upcast());
        }

        for row in self.pc_rows.borrow_mut().drain(..) {
            self.pc_group.remove(&row);
        }
        if list.pc.is_empty() {
            let empty = adw::ActionRow::builder().title("Nothing yet").subtitle("Add files… or drop files on this page.").build();
            self.pc_group.add(&empty);
            self.pc_rows.borrow_mut().push(empty.upcast());
        }
        for item in &list.pc {
            let row = self.pc_row(item);
            self.pc_group.add(&row);
            self.pc_rows.borrow_mut().push(row.upcast());
        }
        *self.last.borrow_mut() = Some(list);
    }

    fn phone_row(self: &Rc<Self>, item: &PhoneItem) -> adw::ActionRow {
        let mut detail = glib::format_size(item.size).to_string();
        if let Some(when) = glib::DateTime::from_unix_local(item.time / 1000).ok().and_then(|d| d.format("%e %b, %H:%M").ok()) {
            detail.push_str(&format!(" · {}", when.trim()));
        }
        if !item.device.is_empty() {
            detail.push_str(&format!(" · {}", item.device));
        }
        let row = adw::ActionRow::builder().title(glib::markup_escape_text(&item.name)).subtitle(detail).build();
        row.add_prefix(&thumbnail(&item.icon, &item.name));
        let save = gtk::Button::builder().label("Save").valign(gtk::Align::Center).build();
        let forget = gtk::Button::builder().icon_name("user-trash-symbolic").tooltip_text("Remove from this list").css_classes(["flat"]).valign(gtk::Align::Center).build();
        row.add_suffix(&save);
        row.add_suffix(&forget);
        let (weak, id) = (Rc::downgrade(self), item.file_id.clone());
        save.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.run(json!({ "cmd": "hub_save", "fileId": id }), "Saving to Downloads/SmartConnect…");
            }
        });
        let (weak, id) = (Rc::downgrade(self), item.file_id.clone());
        forget.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.run(json!({ "cmd": "hub_remove", "fileId": id }), "");
            }
        });
        row
    }

    fn pc_row(self: &Rc<Self>, item: &PcItem) -> adw::ActionRow {
        let row = adw::ActionRow::builder().title(glib::markup_escape_text(&item.name)).subtitle(glib::format_size(item.size).to_string()).build();
        row.add_prefix(&thumbnail("", &item.name));
        let remove = gtk::Button::builder().icon_name("user-trash-symbolic").tooltip_text("Remove from Share Hub").css_classes(["flat"]).valign(gtk::Align::Center).build();
        row.add_suffix(&remove);
        let (weak, id) = (Rc::downgrade(self), item.file_id.clone());
        remove.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.run(json!({ "cmd": "hub_remove", "fileId": id }), "");
            }
        });
        row
    }

    fn add(self: &Rc<Self>, paths: Vec<PathBuf>) {
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            self.toast("Only files can be added to Share Hub, not folders");
            return;
        }
        self.run(json!({ "cmd": "hub_add", "paths": files }), "Adding to Share Hub…");
    }

    /// Runs a daemon command off the main thread, toasts its outcome and refreshes the page.
    fn run(self: &Rc<Self>, request: serde_json::Value, pending: &str) {
        if !pending.is_empty() {
            self.toast(pending);
        }
        let line = request.to_string();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || daemon::command(&line)).await;
            let Some(p) = weak.upgrade() else { return };
            match result {
                Ok(Ok(r)) if r.ok => {
                    if r.message != "removed" {
                        p.toast(&upper_first(&r.message));
                    }
                }
                Ok(Ok(r)) => p.toast(&format!("Share Hub: {}", r.message)),
                Ok(Err(e)) => p.toast(&format!("Share Hub: {e}")),
                Err(_) => p.toast("Share Hub: the request failed"),
            }
            *p.last.borrow_mut() = None;
            p.refresh();
        });
    }
}

/// The phone's JPEG thumbnail, else an icon for the file type.
fn thumbnail(icon_b64: &str, name: &str) -> gtk::Widget {
    if !icon_b64.is_empty() {
        let bytes = glib::base64_decode(icon_b64);
        if let Ok(texture) = gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)) {
            let picture = gtk::Picture::builder()
                .paintable(&texture)
                .content_fit(gtk::ContentFit::Cover)
                .width_request(48)
                .height_request(48)
                .css_classes(["card"])
                .valign(gtk::Align::Center)
                .build();
            picture.set_overflow(gtk::Overflow::Hidden);
            return picture.upcast();
        }
    }
    let (ctype, _) = gio::content_type_guess(Some(name), None);
    let icon = gio::content_type_get_symbolic_icon(&ctype);
    gtk::Image::builder().gicon(&icon).pixel_size(32).width_request(48).valign(gtk::Align::Center).build().upcast()
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}
