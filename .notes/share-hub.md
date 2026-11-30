# Share Hub

## What

The phone's Share hub mirrored on the PC, both ways: a GTK *Share Hub* tab, the daemon's
`src/share_hub.rs`, and `smartconnect-files get` for fetching.

## How

```mermaid
sequenceDiagram
    participant P as Phone
    participant D as smartconnectd
    participant S as files serve (/ShareHub)
    P->>D: 168 cmd 2005 (connect)
    P->>D: 168 cmd 2001 syncFileItems (its hub)
    D->>P: 168 cmd 102001 fileIds, syncStatus 0
    D->>S: start serve --sharedir share-hub/files --read-only
    D->>P: 168 cmd 2001 (PC items, filePath /ShareHub/name)
    P->>D: 168 cmd 102001 syncStatus 0
    P->>S: NFS read when the user opens a PC item
    Note over D: Save: smartconnect-files get --phone-path /sdcard/... (NFS read of the phone)
```

- Items carry no bytes: names and paths are Android `Base64.DEFAULT` (with line breaks and a
  trailing newline, so file ids are compared trimmed), plus a JPEG thumbnail.
- State: `<state>/share-hub/hub.json` (phone and PC lists) and `share-hub/files/` (copies of the PC
  files, unique names). A daemon-owned `serve` shares only that folder.
- The GTK page polls `hub_list` every 4 s while visible and has its own drop target, so a drop on
  this page adds to the hub while a drop elsewhere sends the file.
- `get` bounds the copy by GETATTR's size: the phone's NFS server pads READ replies past the end and
  doesn't set `eof` (OBSERVED: 1 310 720 bytes came back for a 1 187 469-byte file).

## Why

- Copies instead of sharing the original paths: the phone's export is a single folder, and copies
  keep everything else on the PC invisible to the phone (the symlink checks in `localfs` rule out
  links).
- One `serve` at a time (port 2049, one File Station handshake): the user's folder share and the hub
  can't run together yet. Serving several exports from one server is the fix.
- `2005` → re-announce: the phone re-sends its own hub right after `2005`, so answering in kind is
  the symmetric guess.

## Not verified

Removing items (`2002`) either way; the hub with the user's folder share on.
