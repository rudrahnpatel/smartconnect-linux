# Receiving "Send files" from the phone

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

## Next

Share Hub (service 168 cmd 2001/102001, see `docs/protocol/file-exchange.md` §4) in both directions,
then PC → phone direct send.
