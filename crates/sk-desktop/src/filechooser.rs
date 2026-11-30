// SPDX-License-Identifier: Apache-2.0
//! The files that make this program the desktop's file chooser.
//!
//! **[ADR 0048](../../../docs/adr/0048-skerry-answers-the-file-chooser-portal-with-a-window-of-its-own.md).**
//! When an application asks `xdg-desktop-portal` to let somebody pick a file,
//! the portal hands the question to whichever backend its configuration names
//! for `org.freedesktop.impl.portal.FileChooser`. Three files make that us:
//!
//! * **`skerry.portal`**, in `$XDG_DATA_HOME/xdg-desktop-portal/portals/`, which
//!   tells the portal there is a backend called `skerry` and what bus name it
//!   answers on — read from there since `xdg-desktop-portal` 1.17, measured on
//!   1.21 with `--verbose`.
//! * **A D-Bus `.service` file** for that name, so the bus can start
//!   `skerry --portal` the first time it is asked, in the place and for the
//!   reasons [`crate::activation`] gives.
//! * **One line in the portal's configuration**: `FileChooser=skerry` under
//!   `[preferred]`.
//!
//! # Why the configuration is copied, not added to
//!
//! **The portal reads the first configuration it finds and only that one**: a
//! `portals.conf` in `$XDG_CONFIG_HOME` hides `/usr/share/…/hyprland-portals.conf`
//! entirely, `default=hyprland;gtk` and all. So where the person has no file of
//! their own, the one in force is copied to `$XDG_CONFIG_HOME` with the line
//! added — the same choice, made one key different — and where they have one,
//! the line is added to it and nothing else in it moves.

use std::path::{Path, PathBuf};

/// The bus name the backend answers on, which the `.portal` file names.
pub const NAME: &str = "org.freedesktop.impl.portal.desktop.skerry";

/// The interface, which is also the configuration's key.
const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";

/// What the configuration calls this backend: the `.portal` file's basename.
const BACKEND: &str = "skerry";

/// The group every key here lives under.
const PREFERRED: &str = "[preferred]";

/// Why the files were not written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Refused {
    /// There is no `$XDG_DATA_HOME`, no `$XDG_CONFIG_HOME` and no `$HOME`.
    NoHome,
    /// This program's path cannot be an `Exec` value.
    Unnameable,
    /// A write or a removal failed.
    NotWritten,
}

/// The `.portal` file.
fn portal_file() -> Option<PathBuf> {
    crate::data_home().map(|it| it.join("xdg-desktop-portal/portals").join("skerry.portal"))
}

/// The D-Bus service file that starts the backend.
fn service_file() -> Option<PathBuf> {
    crate::data_home().map(|it| it.join("dbus-1/services").join(format!("{NAME}.service")))
}

/// The desktops the portal looks for a configuration of, lower-cased, in the
/// order `$XDG_CURRENT_DESKTOP` names them.
fn desktops() -> Vec<String> {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|it| !it.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Every configuration the portal would read, in the order it looks — the first
/// that exists is the one in force.
///
/// For each directory, each desktop's `<desktop>-portals.conf` and then
/// `portals.conf`; the directories are the config home, the config dirs, and
/// then the data dirs, as `xdg-desktop-portal`'s `portals.conf(5)` gives them.
fn candidates() -> Vec<PathBuf> {
    let desktops = desktops();
    let mut found = Vec::new();
    let roots = crate::config_dirs().into_iter().chain(crate::data_dirs().into_iter().skip(1));
    for root in roots {
        let dir = root.join("xdg-desktop-portal");
        for desktop in &desktops {
            found.push(dir.join(format!("{desktop}-portals.conf")));
        }
        found.push(dir.join("portals.conf"));
    }
    found
}

/// The configuration in force, and its text.
fn in_force() -> Option<(PathBuf, String)> {
    candidates().into_iter().find_map(|path| crate::read(&path).map(|text| (path, text)))
}

/// Where this program writes the configuration when the person has none.
fn own_config() -> Option<PathBuf> {
    let home = crate::config_dirs().into_iter().next()?;
    let name = desktops()
        .first()
        .map_or_else(|| "portals.conf".to_owned(), |it| format!("{it}-portals.conf"));
    Some(home.join("xdg-desktop-portal").join(name))
}

/// Whether the person's configuration file is theirs to edit — under the config
/// home, rather than the distribution's.
fn is_personal(path: &Path) -> bool {
    crate::config_dirs().first().is_some_and(|home| path.starts_with(home))
}

/// Whether all three files say this program picks files.
///
/// **Runs on a job**: a handful of `openat`s and a `readlink`.
#[must_use]
pub fn is_ours() -> bool {
    let (Some(portal), Some(service), Some(program)) =
        (portal_file(), service_file(), crate::activation::this_program())
    else {
        return false;
    };
    let starts_us = crate::read(&service)
        .and_then(|text| crate::activation::exec_of(&text))
        .is_some_and(|exec| Path::new(&exec) == program);
    starts_us
        && portal.is_file()
        && in_force().is_some_and(|(_, text)| chooser_of(&text).as_deref() == Some(BACKEND))
}

/// Writes all three, so the portal asks this program. The configuration
/// written, or why not.
///
/// **Runs on a job.**
pub fn announce() -> Result<PathBuf, Refused> {
    let (portal, service) = portal_file().zip(service_file()).ok_or(Refused::NoHome)?;
    let program = crate::activation::this_program().ok_or(Refused::Unnameable)?;
    let exec = crate::activation::quoted(&program).map_err(|_| Refused::Unnameable)?;
    let portal_text = format!("[portal]\nDBusName={NAME}\nInterfaces={INTERFACE};\n");
    let service_text = format!("[D-BUS Service]\nName={NAME}\nExec={exec} --portal\n");
    let (config, text) = match in_force() {
        Some((path, text)) if is_personal(&path) => (path, text),
        Some((_, text)) => (own_config().ok_or(Refused::NoHome)?, text),
        None => (own_config().ok_or(Refused::NoHome)?, format!("{PREFERRED}\ndefault=*\n")),
    };
    let written = sk_fs::atomically(&portal, &portal_text)
        && sk_fs::atomically(&service, &service_text)
        && sk_fs::atomically(&config, &with_chooser(&text, true));
    if written { Ok(config) } else { Err(Refused::NotWritten) }
}

/// Takes the line and our two files away again. The configuration, or why not.
///
/// **Only our line.** A configuration naming another chooser already says what
/// turning this off asks, and the rest of the file was never ours.
pub fn withdraw() -> Result<PathBuf, Refused> {
    let (portal, service) = portal_file().zip(service_file()).ok_or(Refused::NoHome)?;
    let mut config = own_config().ok_or(Refused::NoHome)?;
    if let Some((path, text)) = in_force()
        && is_personal(&path)
    {
        if chooser_of(&text).as_deref() == Some(BACKEND)
            && !sk_fs::atomically(&path, &with_chooser(&text, false))
        {
            return Err(Refused::NotWritten);
        }
        config = path;
    }
    for path in [portal, service] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Refused::NotWritten),
        }
    }
    Ok(config)
}

/// Asks systemd to start the portal again so it reads what was written, and
/// says whether it did.
///
/// **The portal reads its configuration once, at start-up**, and a backend it
/// did not find then is a backend it never asks. `TryRestartUnit` restarts the
/// portal only where it is already running, and only where systemd runs it —
/// elsewhere the change waits for the next login, and the settings row says so.
///
/// **Runs on a job**: a connect and two calls.
#[must_use]
pub fn restart_the_portal() -> bool {
    let _ = crate::activation::rescan();
    let Some(mut bus) = crate::bus::Bus::session() else { return false };
    let call = crate::bus::Message::call(
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "TryRestartUnit",
        vec![
            crate::bus::Value::Str("xdg-desktop-portal.service".to_owned()),
            crate::bus::Value::Str("replace".to_owned()),
        ],
    );
    bus.call(call).is_some()
}

/// The backend a configuration names for the file chooser, if it names one.
fn chooser_of(text: &str) -> Option<String> {
    let mut group = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            line.clone_into(&mut group);
            continue;
        }
        if group != PREFERRED {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == INTERFACE
        {
            return Some(value.trim().to_owned());
        }
    }
    None
}

/// `text` with the file chooser set to this program, or with our line taken out.
///
/// Every other line stays where it was. A `[preferred]` group is made where
/// there is none, because the key means nothing outside it.
fn with_chooser(text: &str, yes: bool) -> String {
    let ours = format!("{INTERFACE}={BACKEND}");
    let mut out = Vec::new();
    let mut group = String::new();
    let mut placed = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            trimmed.clone_into(&mut group);
            out.push(line.to_owned());
            if yes && group == PREFERRED && !placed {
                out.push(ours.clone());
                placed = true;
            }
            continue;
        }
        let is_the_key = group == PREFERRED
            && trimmed.split_once('=').is_some_and(|(key, _)| key.trim() == INTERFACE);
        // Any earlier answer goes when ours is written, and only ours goes when
        // it is taken back.
        if is_the_key
            && (yes || chooser_of(&format!("{PREFERRED}\n{trimmed}")).as_deref() == Some(BACKEND))
        {
            continue;
        }
        out.push(line.to_owned());
    }
    if yes && !placed {
        out.push(PREFERRED.to_owned());
        out.push(ours);
    }
    let mut joined = out.join("\n");
    joined.push('\n');
    joined
}

#[cfg(test)]
mod tests {
    use super::{BACKEND, chooser_of, with_chooser};

    const HYPRLAND: &str = "[preferred]\ndefault=hyprland;gtk\n";

    /// The system's own choice survives, one key different — which is the
    /// whole reason the configuration is copied rather than started afresh.
    #[test]
    fn the_line_goes_into_preferred_and_nothing_else_moves() {
        let written = with_chooser(HYPRLAND, true);
        assert_eq!(chooser_of(&written).as_deref(), Some(BACKEND));
        assert!(written.contains("default=hyprland;gtk"), "{written}");
        assert_eq!(with_chooser(&written, true), written, "writing twice wrote twice");
    }

    #[test]
    fn taking_it_back_restores_the_file() {
        let written = with_chooser(HYPRLAND, true);
        assert_eq!(with_chooser(&written, false), HYPRLAND);
    }

    /// Somebody else's chooser is replaced when the row is turned on, and left
    /// alone when it is turned off.
    #[test]
    fn another_chooser_is_only_ours_to_replace() {
        let theirs = "[preferred]\ndefault=gtk\norg.freedesktop.impl.portal.FileChooser=kde\n";
        assert_eq!(with_chooser(theirs, false), theirs);
        let ours = with_chooser(theirs, true);
        assert_eq!(chooser_of(&ours).as_deref(), Some(BACKEND));
        assert!(!ours.contains("=kde"), "{ours}");
    }

    #[test]
    fn a_file_with_no_preferred_group_gets_one() {
        let written = with_chooser("# a comment\n", true);
        assert_eq!(chooser_of(&written).as_deref(), Some(BACKEND));
        assert!(written.starts_with("# a comment\n[preferred]\n"), "{written}");
    }

    /// A key under another group is not the preference.
    #[test]
    fn the_key_counts_only_under_preferred() {
        assert_eq!(chooser_of("[other]\norg.freedesktop.impl.portal.FileChooser=skerry\n"), None);
    }
}
