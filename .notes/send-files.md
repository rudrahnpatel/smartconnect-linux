# Send files, both directions

## What

The daemon receives files the phone sends with Smart Connect's **Send files** (direct send) and
saves them to `SmartConnect/` in the XDG download directory, with a desktop notification.

## How

- The phone offers the transfer on service 2 exactly like a clipboard image, but with
  `serviceId 0` (clipboard is 9); seen on a motorola edge 70 max running Smart Connect 09.0.4.
- `src/server.rs` hands every service 2 frame to both `clipboard::on_file_ex` (serviceId 9) and
  `received_files::on_file_ex` (serviceId 0). The latter pulls the offer with
  `smartconnect_fex::client::pull`, unpacks the zip and writes each entry with `create_new`
  (`name (n).ext` on a clash), then calls `Notifier::notify_info`.
- Entry names must be relative paths of normal, non-hidden components; others are skipped.
- An in-flight set keyed by port stops a repeated advert from being pulled twice.

## Why

- The phone's screen sits at 0 % until someone pulls; Windows presumably asks or auto-downloads.
  The user chose to send, so receiving without a prompt matches intent. `autoDownload:false` in the
  advert is ignored for that reason.
- A subfolder of Downloads (the user's choice) keeps phone files together.
- Limits come from the existing client: archive in memory, 256 MB cap, 120 s download timeout.
  Streaming to disk is the follow-up for large videos.

## PC → phone

- `src/send_to_phone.rs` (control command `send_files {paths}`) zips the files into the clipboard's
  fex registry, served on the daemon port by `fex_host`, and sends the clipboard image's service 2
  offer with `serviceId 0`. The phone accepted it on the first try.
- Front ends all call `smartconnectd send` / `send_files`: the GTK `send.rs` (file chooser, a
  window-wide `DropTarget` for `GdkFileList`, Received files → Open), a hidden `.desktop` with
  `MimeType=` for *Open With*, a Nautilus script (Nautilus has no other user-level menu hook without
  nautilus-python) and a Dolphin service menu. `--notify` reports through `notify-send` since file
  managers have no terminal.
- "Sent" is reported when the offer goes out, not when the phone finishes; wiring the fex
  `status` back to the caller is a follow-up.

## Next

Share Hub (service 168 cmd 2001/102001, see `docs/protocol/file-exchange.md` §4) in both directions,
then PC → phone direct send.
