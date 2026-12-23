//! Reads an app's interface through AT-SPI on Linux.
//!
//! AT-SPI is the Linux accessibility bus: every app exposes its windows and controls as a
//! tree of objects, with names, roles, text and rectangles. This module turns that tree into
//! the same [`Element`] outline the macOS reader uses, so [`crate::render`] and the
//! macOS reader's renderer work unchanged.
//!
//! The app is chosen by its Wayland app id, which KWin reports as the frontmost app. AT-SPI
//! does not reliably report which window is focused across toolkits, so the window is the
//! app's frame when it has one, the focused frame when AT-SPI reports that state, and
//! otherwise its largest frame. Accessibility has to be enabled for any of this to work; a
//! missing bus or a tree that does not match the app is an error, not an empty reading.

use crate::{Element, Frame, InspectError, Snapshot};
use std::time::{Duration, Instant};

const TIME_BUDGET: Duration = Duration::from_secs(2);
const MAX_ELEMENTS: usize = 1500;
const MAX_DEPTH: usize = 40;
/// `ATSPI_STATE_FOCUSED` in the AT-SPI state bitmask: the 13th state, zero-based.
const ATSPI_STATE_FOCUSED: u32 = 1 << 12;

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";
const ROOT: &str = "/org/a11y/atspi/accessible/root";

/// A connection to the AT-SPI bus, with the small set of calls the reader needs.
struct Session {
    conn: zbus::blocking::Connection,
}

impl Session {
    fn connect() -> Result<Self, InspectError> {
        let session = zbus::blocking::Connection::session()
            .map_err(|error| unavailable(format!("could not open the session bus: {error}")))?;
        let address = match std::env::var("AT_SPI_BUS_ADDRESS") {
            Ok(address) => address,
            Err(_) => {
                let reply = session
                    .call_method(
                        Some("org.a11y.Bus"),
                        "/org/a11y/bus",
                        Some("org.a11y.Bus"),
                        "GetAddress",
                        &(),
                    )
                    .map_err(|error| unavailable(format!("could not ask for the AT-SPI bus: {error}")))?;
                let body = reply.body();
                body.deserialize::<String>().map_err(|error| {
                    unavailable(format!("the AT-SPI bus address was not readable: {error}"))
                })?
            }
        };
        let address: zbus::Address = address
            .parse()
            .map_err(|error| unavailable(format!("the AT-SPI bus address is not valid: {error}")))?;
        let builder = zbus::blocking::connection::Builder::address(address)
            .map_err(|error| unavailable(format!("could not build an AT-SPI connection: {error}")))?;
        let conn = builder
            .build()
            .map_err(|error| unavailable(format!("could not connect to the AT-SPI bus: {error}")))?;
        Ok(Self { conn })
    }

    fn get_string(
        &self,
        connection: &str,
        path: &str,
        interface: &str,
        method: &str,
    ) -> Result<String, InspectError> {
        let reply = self
            .conn
            .call_method(Some(connection), path, Some(interface), method, &())
            .map_err(|error| unavailable(format!("AT-SPI {interface}.{method} failed: {error}")))?;
        let body = reply.body();
        if body.signature().to_string() == "s" {
            body.deserialize::<String>().map_err(|error| {
                unavailable(format!("AT-SPI {interface}.{method} returned an unexpected value: {error}"))
            })
        } else {
            let value: zbus::zvariant::Value<'_> = body.deserialize().map_err(|error| {
                unavailable(format!("AT-SPI {interface}.{method} returned an unexpected value: {error}"))
            })?;
            match value {
                zbus::zvariant::Value::Str(text) => Ok(text.to_string()),
                zbus::zvariant::Value::Value(inner) => match inner.as_ref() {
                    zbus::zvariant::Value::Str(text) => Ok(text.to_string()),
                    _ => Err(unavailable(format!("AT-SPI {interface}.{method} did not return a string"))),
                },
                _ => Err(unavailable(format!("AT-SPI {interface}.{method} did not return a string"))),
            }
        }
    }

    /// Reads a child list as `(connection, path)` pairs. AT-SPI object paths can repeat on
    /// different connections, so each child carries the connection it lives on.
    fn get_children(&self, connection: &str, path: &str) -> Result<Vec<(String, String)>, InspectError> {
        let reply = self
            .conn
            .call_method(Some(connection), path, Some(ACCESSIBLE), "GetChildren", &())
            .map_err(|error| unavailable(format!("AT-SPI GetChildren failed: {error}")))?;
        let owned = {
            let body = reply.body();
            let values: Vec<(String, zbus::zvariant::ObjectPath<'_>)> = body
                .deserialize()
                .map_err(|error| unavailable(format!("AT-SPI children were not readable: {error}")))?;
            values.into_iter().map(|(connection, path)| (connection, path.to_string())).collect()
        };
        Ok(owned)
    }

    /// The element's box in screen coordinates, or `None` when it is not a component or
    /// did not answer.
    fn get_extents(&self, connection: &str, path: &str) -> Result<Option<Frame>, InspectError> {
        let reply =
            match self.conn.call_method(Some(connection), path, Some(COMPONENT), "GetExtents", &(0u32,)) {
                Ok(reply) => reply,
                Err(_) => return Ok(None),
            };
        let body = reply.body();
        let (x, y, width, height): (i32, i32, i32, i32) = body.deserialize().map_err(|error| {
            unavailable(format!("AT-SPI GetExtents returned an unexpected value: {error}"))
        })?;
        Ok(Some(Frame { x: x as f64, y: y as f64, width: width as f64, height: height as f64 }))
    }

    /// The element's state mask, or `None` when it did not answer.
    fn get_state(&self, connection: &str, path: &str) -> Result<Option<Vec<u32>>, InspectError> {
        let reply = match self.conn.call_method(Some(connection), path, Some(ACCESSIBLE), "GetState", &()) {
            Ok(reply) => reply,
            Err(_) => return Ok(None),
        };
        let body = reply.body();
        let states: Vec<u32> = body
            .deserialize()
            .map_err(|error| unavailable(format!("AT-SPI GetState returned an unexpected value: {error}")))?;
        Ok(Some(states))
    }

    /// The text of a text object, or `None` when it has no text or no text interface.
    fn get_text(&self, connection: &str, path: &str) -> Result<Option<String>, InspectError> {
        let reply = match self.conn.call_method(Some(connection), path, Some(TEXT), "GetText", &(0i32, -1i32))
        {
            Ok(reply) => reply,
            Err(_) => return Ok(None),
        };
        let body = reply.body();
        let text = body.deserialize::<String>().map_err(|error| {
            unavailable(format!("AT-SPI Text.GetText returned an unexpected value: {error}"))
        })?;
        Ok(if text.trim().is_empty() { None } else { Some(text) })
    }

    /// The current value of a value-bearing object, or `None` when it has no value
    /// interface or did not answer.
    fn get_value(&self, connection: &str, path: &str) -> Result<Option<String>, InspectError> {
        let reply = match self.conn.call_method(Some(connection), path, Some(VALUE), "GetCurrentValue", &()) {
            Ok(reply) => reply,
            Err(_) => return Ok(None),
        };
        let body = reply.body();
        let value: zbus::zvariant::Value<'_> = body.deserialize().map_err(|error| {
            unavailable(format!("AT-SPI Value.GetCurrentValue returned an unexpected value: {error}"))
        })?;
        Ok(Self::value_to_string(&value))
    }

    fn value_to_string(value: &zbus::zvariant::Value<'_>) -> Option<String> {
        match value {
            zbus::zvariant::Value::Str(text) => Some(text.to_string()),
            zbus::zvariant::Value::Bool(value) => Some(if *value { "1" } else { "0" }.to_owned()),
            zbus::zvariant::Value::I32(value) => Some(value.to_string()),
            zbus::zvariant::Value::I64(value) => Some(value.to_string()),
            zbus::zvariant::Value::U32(value) => Some(value.to_string()),
            zbus::zvariant::Value::Value(inner) => Self::value_to_string(inner),
            _ => None,
        }
    }

    /// The process id behind an AT-SPI connection, when the bus reports it.
    fn connection_pid(&self, connection: &str) -> Option<i32> {
        let reply = self
            .conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(connection.to_string()),
            )
            .ok()?;
        let body = reply.body();
        let pid: u32 = body.deserialize().ok()?;
        i32::try_from(pid).ok()
    }
}

fn unavailable(message: impl Into<String>) -> InspectError {
    InspectError::AtSpiUnavailable(message.into())
}

/// One AT-SPI application and the frames it exposes.
struct AppEntry {
    connection: String,
    name: String,
    frames: Vec<(String, String)>,
}

/// Lists the applications and their frames. A frame is a window the app can show; the
/// application root itself is not a window.
fn app_entries(session: &Session) -> Result<Vec<AppEntry>, InspectError> {
    let apps = session.get_children(REGISTRY, ROOT)?;
    let mut entries = Vec::new();
    for (connection, path) in apps {
        let role = session.get_string(&connection, &path, ACCESSIBLE, "GetRoleName").unwrap_or_default();
        if role != "application" {
            continue;
        }
        let name = session.get_string(&connection, &path, ACCESSIBLE, "GetName").unwrap_or_default();
        let name = if name.trim().is_empty() {
            session.get_string(&connection, &path, ACCESSIBLE, "GetDescription").unwrap_or_default()
        } else {
            name
        };
        let children = session.get_children(&connection, &path).unwrap_or_default();
        let frames = children
            .into_iter()
            .filter(|(connection, path)| {
                session
                    .get_string(connection, path, ACCESSIBLE, "GetRoleName")
                    .map(|role| matches!(role.as_str(), "frame" | "window" | "application"))
                    .unwrap_or(false)
            })
            .collect();
        entries.push(AppEntry { connection, name, frames });
    }
    Ok(entries)
}

/// Reads the window of the app with the given Wayland app id (the id KWin reports as the
/// frontmost app).
///
/// The focused frame wins when AT-SPI reports the focus state, so a second window of the
/// same app is not mistaken for the frontmost one. When nothing is focused, the app's only
/// frame or largest frame is read. The app id still selects the application.
///
/// # Errors
/// Returns an error when AT-SPI cannot be reached, no application matches the id, or the
/// app has no readable window.
pub fn snapshot_for_app(app_id: &str) -> Result<Snapshot, InspectError> {
    let session = Session::connect()?;
    let entries = app_entries(&session)?;

    let focused = entries.iter().find_map(|entry| {
        entry.frames.iter().find_map(|frame| {
            let focused = session
                .get_state(&frame.0, &frame.1)
                .ok()
                .flatten()
                .and_then(|states| states.first().copied())
                .is_some_and(|bits| bits & ATSPI_STATE_FOCUSED != 0);
            focused.then_some((entry, frame))
        })
    });

    if let Some((entry, frame)) = focused
        && app_matches(app_id, &entry.name)
        && let Some(snapshot) = read_snapshot(&session, entry, frame)
    {
        return Ok(snapshot);
    }

    for entry in entries.iter().filter(|entry| app_matches(app_id, &entry.name)) {
        let Ok(frame) = choose_frame(&session, &entry.frames) else {
            continue;
        };
        if let Some(snapshot) = read_snapshot(&session, entry, &frame) {
            return Ok(snapshot);
        }
    }

    Err(match entries.iter().find(|entry| app_matches(app_id, &entry.name)) {
        Some(_) => unavailable("the matched app has no readable window"),
        None => unavailable(format!("no AT-SPI application matches the frontmost app id {app_id:?}")),
    })
}

/// Reads one window into a snapshot.
fn read_snapshot(session: &Session, entry: &AppEntry, frame: &(String, String)) -> Option<Snapshot> {
    let mut budget = Budget::new();
    let root = read_node(session, &frame.0, &frame.1, 0, &mut budget)?;
    let process_id = session.connection_pid(&entry.connection).unwrap_or(0);
    Some(Snapshot { app_name: entry.name.clone(), bundle_id: None, process_id, root })
}

/// Chooses the window to read inside one app: the frame AT-SPI marks focused, or otherwise
/// the largest frame.
fn choose_frame(session: &Session, frames: &[(String, String)]) -> Result<(String, String), InspectError> {
    if frames.is_empty() {
        return Err(InspectError::NoInspectableWindow);
    }
    if frames.len() == 1 {
        return Ok(frames[0].clone());
    }
    for (connection, path) in frames {
        if let Some(state) = session.get_state(connection, path)?
            && state.first().is_some_and(|bits| bits & ATSPI_STATE_FOCUSED != 0)
        {
            return Ok((connection.clone(), path.clone()));
        }
    }
    let mut best: Option<(String, String, f64)> = None;
    for (connection, path) in frames {
        let area = session
            .get_extents(connection, path)
            .ok()
            .flatten()
            .map(|frame| frame.width * frame.height)
            .unwrap_or(0.0);
        if best.as_ref().is_none_or(|(_, _, best_area)| area > *best_area) {
            best = Some((connection.clone(), path.clone(), area));
        }
    }
    Ok(best.map(|(connection, path, _)| (connection, path)).unwrap_or_else(|| frames[0].clone()))
}

/// Keeps a snapshot inside its time and element budget; whatever was read is returned.
struct Budget {
    remaining: usize,
    deadline: Instant,
}

impl Budget {
    fn new() -> Self {
        Self { remaining: MAX_ELEMENTS, deadline: Instant::now() + TIME_BUDGET }
    }

    fn take(&mut self) -> bool {
        if self.remaining == 0 || Instant::now() >= self.deadline {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// Reads one object and its children. A query that fails on one object leaves that object's
/// optional fields empty; the rest of the tree is still useful.
fn read_node(
    session: &Session,
    connection: &str,
    path: &str,
    depth: usize,
    budget: &mut Budget,
) -> Option<Element> {
    if depth > MAX_DEPTH || !budget.take() {
        return None;
    }
    let raw_role = session.get_string(connection, path, ACCESSIBLE, "GetRoleName").unwrap_or_default();
    let role = atspi_role(&raw_role);
    let name = session.get_string(connection, path, ACCESSIBLE, "GetName").unwrap_or_default();
    let description = session.get_string(connection, path, ACCESSIBLE, "GetDescription").unwrap_or_default();
    let raw_title = if !name.trim().is_empty() { name.as_str() } else { description.as_str() };
    let mut title = clean_text(raw_title);
    let value = if role == "SecureTextField" {
        // A password is never read, not even to decide whether it is empty.
        None
    } else {
        read_value(session, connection, path, role)
    };
    let frame = session.get_extents(connection, path).ok().flatten();
    let mut children = Vec::new();
    if let Ok(kids) = session.get_children(connection, path) {
        for (child_connection, child_path) in kids {
            if let Some(child) = read_node(session, &child_connection, &child_path, depth + 1, budget) {
                children.push(child);
            }
        }
    }
    if title.is_empty()
        && is_text_role(role)
        && let Ok(Some(text)) = session.get_text(connection, path)
    {
        title = clean_text(&text);
    }
    let title = if title.is_empty() { None } else { Some(title) };
    Some(Element { role: role.to_owned(), title, value, frame, children })
}

/// Reads the value of a control, normalizing checkbox/radio booleans to the `1`/`0` the
/// reader prints. Password fields never reach this function.
fn read_value(session: &Session, connection: &str, path: &str, role: &str) -> Option<String> {
    let raw = match role {
        "TextField" | "TextArea" | "ComboBox" | "Incrementor" | "Slider" => {
            session.get_value(connection, path).ok().flatten()?
        }
        "CheckBox" | "RadioButton" => {
            let raw = session.get_value(connection, path).ok().flatten()?;
            return Some(normalize_boolean(&raw));
        }
        _ => return None,
    };
    Some(clean_text(&raw))
}

fn normalize_boolean(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "true" | "on" | "1" => "1".to_owned(),
        "false" | "off" | "0" => "0".to_owned(),
        other => other.to_owned(),
    }
}

/// Maps an AT-SPI role name to the role the text reader understands.
///
/// Unknown roles become containers, so their children are still read. Password fields
/// become `SecureTextField` and are never read for their value.
pub fn atspi_role(role: &str) -> &'static str {
    match role.trim().to_lowercase().as_str() {
        "push button" | "toggle button" | "checkmark button" | "button" => "Button",
        "link" => "Link",
        "text" | "label" | "static text" | "paragraph" | "note" | "status" | "list item" | "tree item"
        | "table cell" | "column header" | "row header" | "terminal" => "StaticText",
        "heading" => "Heading",
        "password text" => "SecureTextField",
        "entry" | "editable text" | "text box" | "date edit" | "time edit" | "text area"
        | "scrollable text" => "TextField",
        "combo box" => "ComboBox",
        "spin button" => "Incrementor",
        "slider" => "Slider",
        "check box" => "CheckBox",
        "radio button" => "RadioButton",
        "tab" | "page tab" => "Tab",
        "menu item" => "MenuItem",
        "menu bar item" => "MenuBarItem",
        "image" => "Image",
        _ => "Group",
    }
}

fn is_text_role(role: &str) -> bool {
    matches!(role, "StaticText" | "Heading" | "Link")
}

/// Matches a Wayland app id against an AT-SPI application name, ignoring case and the
/// separators desktop files and ids commonly use.
fn app_matches(app_id: &str, name: &str) -> bool {
    let app_id = app_id.trim();
    let name = normalize_app_text(name);
    if app_id.is_empty() || name.is_empty() {
        return false;
    }
    if normalize_app_text(&app_id.replace('.', " ")) == name {
        return true;
    }
    app_id.split('.').any(|segment| normalize_app_text(segment) == name)
}

fn normalize_app_text(text: &str) -> String {
    text.replace(['-', '_'], " ").split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Replaces control characters and runs of whitespace with single spaces, so a name or
/// value cannot break the one-line outline.
fn clean_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_control() || character == ' ' || character == '\t' {
            pending_space = true;
        } else if pending_space {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push(character);
            pending_space = false;
        } else {
            out.push(character);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atspi_roles_map_to_reader_roles() {
        assert_eq!(atspi_role("push button"), "Button");
        assert_eq!(atspi_role("password text"), "SecureTextField");
        assert_eq!(atspi_role("check box"), "CheckBox");
        assert_eq!(atspi_role("link"), "Link");
        assert_eq!(atspi_role("label"), "StaticText");
        assert_eq!(atspi_role("combo box"), "ComboBox");
        assert_eq!(atspi_role("no such role"), "Group");
    }

    #[test]
    fn app_ids_match_the_app_name() {
        assert!(app_matches("org.kde.konsole", "konsole"));
        assert!(app_matches("konsole", "konsole"));
        assert!(app_matches("google-chrome", "Google Chrome"));
        assert!(!app_matches("org.kde.dolphin", "konsole"));
        assert!(!app_matches("", "konsole"));
    }

    #[test]
    fn whitespace_and_controls_are_collapsed() {
        assert_eq!(clean_text("  a\n\tb  "), "a b");
        assert_eq!(clean_text("plain"), "plain");
    }

    #[test]
    fn a_tree_renders_with_the_reader_roles() {
        let snapshot = Snapshot {
            app_name: "Test".to_owned(),
            bundle_id: None,
            process_id: 0,
            root: Element {
                role: "Group".to_owned(),
                title: Some("Test window".to_owned()),
                value: None,
                frame: Some(Frame { x: 0.0, y: 0.0, width: 200.0, height: 100.0 }),
                children: vec![
                    Element {
                        role: "Button".to_owned(),
                        title: Some("OK".to_owned()),
                        value: None,
                        frame: Some(Frame { x: 10.0, y: 10.0, width: 80.0, height: 30.0 }),
                        children: Vec::new(),
                    },
                    Element {
                        role: "TextField".to_owned(),
                        title: Some("Name".to_owned()),
                        value: Some("Ada".to_owned()),
                        frame: Some(Frame { x: 10.0, y: 50.0, width: 120.0, height: 24.0 }),
                        children: Vec::new(),
                    },
                ],
            },
        };
        let text = crate::render(&snapshot, |_| Some([0, 0, 1000, 1000]), crate::RenderLimits::default());
        assert!(text.contains("OK"), "text was: {text}");
        assert!(text.contains("Name"), "the field was not listed: {text}");
        assert!(text.contains("Ada"), "the field value was not listed: {text}");
    }
}
