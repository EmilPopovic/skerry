// SPDX-License-Identifier: Apache-2.0
//! `skerry --portal`: the desktop's file chooser, answered with a window of ours.
//!
//! **[ADR 0048](../../../docs/adr/0048-skerry-answers-the-file-chooser-portal-with-a-window-of-its-own.md).**
//! `xdg-desktop-portal` asks a backend — whichever its `portals.conf` names for
//! `org.freedesktop.impl.portal.FileChooser` — to let a person pick a file for
//! the application that called it. This process is that backend: the bus starts
//! it from a `.service` file, and each request it is given becomes one `skerry
//! --choose` child, whose window is the dialog and whose `stdout` is the answer.
//!
//! **A process per request**, for the reason [ADR
//! 0044](../../../docs/adr/0044-a-launch-that-names-nothing-is-a-new-window.md)
//! gives a second window one: a chooser is a question somebody else asked, and
//! it should share nothing with a window a person has open — not its session,
//! not its tabs, not its undo stack.
//!
//! **One thread**, waiting on the bus and on a pipe at once, as the
//! accessibility thread does: a call is answered when its child exits, which is
//! whenever the person decides, so the reply cannot be sent from where the call
//! was read.

use std::collections::HashMap;
use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;

use sk_desktop::bus::{Bus, Kind, Message, Named, Value};

/// The name a `.portal` file points `xdg-desktop-portal` at.
pub const NAME: &str = "org.freedesktop.impl.portal.desktop.skerry";

/// The object every backend serves, which the specification fixes.
const OBJECT: &str = "/org/freedesktop/portal/desktop";

const FILE_CHOOSER: &str = "org.freedesktop.impl.portal.FileChooser";

/// The version of the backend interface this answers: `SaveFiles` arrived in 3.
const VERSION: u32 = 3;

/// The portal's three answers: chosen, cancelled, and anything else.
const SUCCESS: u32 = 0;
const CANCELLED: u32 = 1;
const OTHER: u32 = 2;

/// A chooser that is open, and the call it will answer.
struct Running {
    call: Message,
    child: std::process::Child,
    /// The names a `SaveFiles` puts in the folder chosen.
    saving_into: Vec<String>,
    /// Whether the application closed it, which is a Cancel and not a failure.
    closed: bool,
}

/// What a chooser printed, by the request it was started for.
type Printed = (String, String);

/// Serves the portal until the bus goes away.
#[must_use]
pub fn serve_the_portal() -> ExitCode {
    let Some(mut bus) = Bus::session() else {
        eprintln!("skerry: no session bus, so there is no portal to answer");
        return ExitCode::FAILURE;
    };
    if bus.request_name(NAME) != Named::Ours {
        eprintln!("skerry: {NAME} is already answered");
        return ExitCode::SUCCESS;
    }
    let Ok((wake, waker)) = UnixStream::pair() else { return ExitCode::FAILURE };
    let (printed, prints) = mpsc::channel::<Printed>();
    let mut running: HashMap<String, Running> = HashMap::new();
    loop {
        // **What is already off the socket first**: a read lands where the
        // kernel had bytes, so a call can arrive in the read before the wait.
        let Some(messages) = bus.received() else { return ExitCode::SUCCESS };
        for message in messages {
            answer(&mut bus, &message, &mut running, &printed, &waker);
        }
        let Some((readable, woken)) = bus.wait_beside(std::os::fd::AsFd::as_fd(&wake)) else {
            continue;
        };
        if woken {
            let mut drained = [0u8; 64];
            let _ = (&wake).read(&mut drained);
            while let Ok((handle, out)) = prints.try_recv() {
                if let Some(done) = running.remove(&handle) {
                    reply(&mut bus, done, &out);
                }
            }
        }
        if readable {
            let Some(messages) = bus.receive_ready() else { return ExitCode::SUCCESS };
            for message in messages {
                answer(&mut bus, &message, &mut running, &printed, &waker);
            }
        }
    }
}

/// Answers the call a chooser was started for, now that it has exited.
fn reply(bus: &mut Bus, mut done: Running, out: &str) {
    let status = done.child.wait().ok().and_then(|it| it.code());
    // Only the answer's own lines: `F12` prints a state dump to the same place.
    let mut uris: Vec<String> =
        out.lines().filter(|it| it.starts_with("file://")).map(str::to_owned).collect();
    // `SaveFiles` chose a folder, and the answer is the files in it.
    if !done.saving_into.is_empty() {
        let folder = uris.first().and_then(|it| sk_plat::decode_uri(it));
        uris = folder.map_or_else(Vec::new, |folder| {
            done.saving_into.iter().map(|name| sk_desktop::file_uri(&folder.join(name))).collect()
        });
    }
    let response = match status {
        Some(0) if !uris.is_empty() => SUCCESS,
        Some(1) => CANCELLED,
        _ if done.closed => CANCELLED,
        _ => OTHER,
    };
    let results = if response == SUCCESS {
        let uris = uris.into_iter().map(Value::Str).collect();
        Value::Dict(vec![("uris".to_owned(), Value::Array(uris))])
    } else {
        Value::Dict(Vec::new())
    };
    let _ = bus.reply(&done.call, vec![Value::U32(response), results]);
}

/// Answers one message, or starts the chooser that will.
fn answer(
    bus: &mut Bus,
    message: &Message,
    running: &mut HashMap<String, Running>,
    printed: &mpsc::Sender<Printed>,
    waker: &UnixStream,
) {
    if message.kind != Kind::Call {
        return;
    }
    let member = message.member.as_deref().unwrap_or_default();
    match (message.interface.as_deref().unwrap_or_default(), member) {
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            let _ = bus.reply(message, vec![Value::Str(INTROSPECTION.to_owned())]);
        }
        ("org.freedesktop.DBus.Properties", "Get") => {
            let _ = bus.reply(message, vec![Value::Variant(Box::new(Value::U32(VERSION)))]);
        }
        ("org.freedesktop.DBus.Properties", "GetAll") => {
            let version = vec![("version".to_owned(), Value::U32(VERSION))];
            let _ = bus.reply(message, vec![Value::Dict(version)]);
        }
        ("org.freedesktop.impl.portal.Request", "Close") => {
            // The person's own Cancel, said by the application instead: the
            // child is ended, and its exit answers the call it was started for.
            if let Some(open) = message.path.as_ref().and_then(|path| running.get_mut(path)) {
                open.closed = true;
                let _ = open.child.kill();
            }
            let _ = bus.reply(message, Vec::new());
        }
        (FILE_CHOOSER, "OpenFile" | "SaveFile" | "SaveFiles")
            if message.path.as_deref() == Some(OBJECT) =>
        {
            match start(member, &message.body) {
                Some((mut child, saving_into)) => {
                    let handle =
                        message.body.first().and_then(Value::text).unwrap_or_default().to_owned();
                    listen(handle.clone(), child.stdout.take(), printed.clone(), waker);
                    let call = message.clone();
                    running.insert(handle, Running { call, child, saving_into, closed: false });
                }
                None => {
                    let _ = bus.reply(message, vec![Value::U32(OTHER), Value::Dict(Vec::new())]);
                }
            }
        }
        _ => {
            let _ = bus.refuse(
                message,
                "org.freedesktop.DBus.Error.UnknownMethod",
                "this portal backend has no such method",
            );
        }
    }
}

/// Starts the chooser one call asks for, with the names a `SaveFiles` will
/// put in the folder chosen.
///
/// The arguments are the portal's own: a handle, the caller's application id,
/// its window, a title, and the options.
fn start(member: &str, body: &[Value]) -> Option<(std::process::Child, Vec<String>)> {
    let title = body.get(3).and_then(Value::text).unwrap_or_default();
    let options = options_of(body.get(4));
    let text = |key: &str| options.get(key).and_then(|it| it.text()).map(str::to_owned);
    let flag =
        |key: &str| options.get(key).is_some_and(|it| matches!(unwrapped(it), Value::Bool(true)));
    let path = |key: &str| options.get(key).and_then(|it| bytes_path(unwrapped(it)));

    let mut arguments: Vec<String> = Vec::new();
    let mut folder = path("current_folder");
    let mut names = Vec::new();
    match member {
        "OpenFile" => {
            let folders = flag("directory");
            arguments.push(if folders { "--choose-folders" } else { "--choose-open" }.to_owned());
            if flag("multiple") {
                arguments.push("--choose-multiple".to_owned());
            }
        }
        "SaveFile" => {
            // An existing file being saved again is named by its path, which
            // says both the folder and the name.
            let file = path("current_file");
            let name = text("current_name")
                .or_else(|| {
                    file.as_ref()
                        .and_then(|it| it.file_name())
                        .map(|it| it.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            folder =
                folder.or_else(|| file.as_ref().and_then(|it| it.parent()).map(Path::to_path_buf));
            arguments.extend(["--choose-save".to_owned(), name]);
        }
        _ => {
            // `SaveFiles`: a folder, into which every one of `files` goes.
            arguments.push("--choose-folders".to_owned());
            names = options
                .get("files")
                .map(|it| unwrapped(it).items().iter().filter_map(bytes_path).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|it| it.file_name().map(|name| name.to_string_lossy().into_owned()))
                .collect();
        }
    }
    if !title.is_empty() {
        arguments.extend(["--choose-title".to_owned(), title.to_owned()]);
    }
    if let Some(label) = text("accept_label") {
        arguments.extend(["--choose-accept".to_owned(), label]);
    }
    let exe = std::env::current_exe().ok()?;
    let mut command = Command::new(exe);
    command.args(&arguments);
    if let Some(folder) = folder {
        command.arg(folder);
    }
    let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
    Some((child, names))
}

/// Reads what a chooser prints on a thread of its own, and hands it back once
/// the chooser has closed its end.
fn listen(
    handle: String,
    stdout: Option<std::process::ChildStdout>,
    printed: mpsc::Sender<Printed>,
    waker: &UnixStream,
) {
    let Ok(waker) = waker.try_clone() else { return };
    let _ = std::thread::Builder::new().name("skerry-chooser".to_owned()).spawn(move || {
        let mut out = String::new();
        if let Some(mut stdout) = stdout {
            let _ = stdout.read_to_string(&mut out);
        }
        if printed.send((handle, out)).is_ok() {
            let _ = std::io::Write::write_all(&mut &waker, &[1]);
        }
    });
}

/// The options dictionary, by key.
fn options_of(value: Option<&Value>) -> HashMap<String, Value> {
    match value.map(unwrapped) {
        Some(Value::Dict(pairs)) => pairs.iter().cloned().collect(),
        _ => HashMap::new(),
    }
}

/// A value with its variant wrappers taken off.
fn unwrapped(value: &Value) -> &Value {
    match value {
        Value::Variant(inner) => unwrapped(inner),
        other => other,
    }
}

/// A path the portal sends as bytes, with the C string's terminating NUL.
fn bytes_path(value: &Value) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let Value::Bytes(bytes) = unwrapped(value) else { return None };
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// What `busctl introspect` gets.
const INTROSPECTION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.impl.portal.FileChooser">
    <method name="OpenFile">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="SaveFile">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="SaveFiles">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Value, bytes_path, options_of};
    use std::path::PathBuf;

    #[test]
    fn a_portal_path_drops_its_terminating_nul() {
        let value = Value::Variant(Box::new(Value::Bytes(b"/home/x/Downloads\0".to_vec())));
        assert_eq!(bytes_path(&value), Some(PathBuf::from("/home/x/Downloads")));
        assert_eq!(bytes_path(&Value::Bytes(b"\0".to_vec())), None);
    }

    #[test]
    fn options_are_found_through_their_variants() {
        let dict = Value::Dict(vec![
            ("multiple".to_owned(), Value::Variant(Box::new(Value::Bool(true)))),
            ("accept_label".to_owned(), Value::Str("_Upload".to_owned())),
        ]);
        let options = options_of(Some(&dict));
        assert!(matches!(super::unwrapped(&options["multiple"]), Value::Bool(true)));
        assert_eq!(options["accept_label"].text(), Some("_Upload"));
    }
}
