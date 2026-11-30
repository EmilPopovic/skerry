# 0048 — Skerry answers the file chooser portal with a window of its own

**Status:** Accepted

## Context

A person who has made Skerry the desktop's file manager still meets another one
every time a browser asks where to save a download or which file to upload. That
dialog is not the application's: on a desktop with portals, the application asks
`xdg-desktop-portal`, and the portal asks whichever backend its configuration
names for `org.freedesktop.impl.portal.FileChooser` — GTK's dialog, through
`xdg-desktop-portal-gtk` or `-gnome`, on every desktop measured here. Brave and
the Firefox snap both go through it.

A backend is three things: a `.portal` file naming its bus name, a bus name that
answers `OpenFile`, `SaveFile` and `SaveFiles`, and a line in the portal's
configuration choosing it. `xdg-desktop-portal` 1.21 reads `.portal` files from
`$XDG_DATA_HOME/xdg-desktop-portal/portals`, measured with `--verbose`, so none
of it needs root.

## Options

**Answer in the running window.** No process, and the person's own window
becomes the dialog. It loses twice: a dialog is a question somebody else asked,
and answering it in a window with four tabs, a split and a history means the
answer moves that window and its session; and the reply waits on a person, which
the service thread — a blocking read, [0023](0023-d-bus-is-a-socket-we-speak-ourselves.md)
— cannot do while answering everything else.

**A backend process that is the dialog.** One process owning the name and
drawing every chooser. It would hold a window open for the whole session, or
start and stop a display connection per request inside a process that also
serves the bus.

**A backend that starts a chooser per request.** `skerry --portal` owns the
name and waits on the bus and a pipe; each call becomes one `skerry --choose`
child, a window in a choosing mode, whose `stdout` is the answer.

## Decision

**The third.** `skerry --portal` is started by the bus from a `.service` file,
answers `OpenFile`, `SaveFile` and `SaveFiles` by starting `skerry --choose-open`,
`--choose-folders` or `--choose-save` with the caller's title, accept label and
folder, and replies `(u a{sv})` when the child exits: `0` with `uris` for an
answer, `1` for Cancel, `2` for anything else. `Request.Close` ends the child.

**A chooser is the ordinary window with a strip at its foot**, where the history
strip goes — the question, a name field when saving, Cancel, and the caller's
own accept label. It has no session: it neither restores one nor writes one.
`Enter` and a double click on a file choose it; on a folder they go into it.
Whether a name to save under is taken is answered from the listing, not the disk
— rule 1 — and a taken name is asked about once before it is replaced.

**Registration is a settings row**, *Pick files for other applications*, beside
*Open folders with Skerry*. It writes `skerry.portal`, the D-Bus service file,
and `org.freedesktop.impl.portal.FileChooser=skerry` under `[preferred]`, then
asks systemd to restart the portal, which reads its configuration only at
start-up. **The configuration in force is copied before it is changed**, because
the portal reads the first file it finds and no other: a new
`$XDG_CONFIG_HOME/xdg-desktop-portal/<desktop>-portals.conf` that held only our
line would hide the distribution's `default=hyprland;gtk` and every other portal
with it.

## Consequences

- Filters are not applied: every file is listed and any can be chosen. A filter
  is a hint in GTK's dialog too, and honouring one needs the MIME database the
  window already reads — a later change, not a different design.
- `choices` (the extra checkboxes some callers ask for) are not shown and are
  answered with nothing, which the specification allows.
- The chooser is not made transient for the caller's window: that needs
  `xdg-foreign` on Wayland, which nothing here speaks yet. The compositor places
  it as a new window, and focuses it, which every compositor measured does.
- An application that does not use the portal — GTK 3 without `GTK_USE_PORTAL`,
  Qt without its portal platform theme — still shows its own dialog. That is
  its choice, and there is no hook for a file manager to take it.
