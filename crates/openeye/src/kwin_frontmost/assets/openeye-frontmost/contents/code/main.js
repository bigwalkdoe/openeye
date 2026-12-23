// Reports the active window's Wayland app id to OpenEye so the
// protected-app guard can refuse to control or read a password manager.
//
// KWin 6.8 no longer exposes activeWindow on the org.kde.KWin D-Bus interface,
// and queryWindowInfo asks the user to confirm every query. This script runs
// inside KWin (which has the window data) and calls OpenEye over the session
// bus on every focus change.

const SERVICE = "org.openeye.Frontmost";
const PATH = "/org/openeye/Frontmost";
const INTERFACE = "org.openeye.Frontmost";

function update() {
    var w = workspace.activeWindow;
    var id = w ? (w.resourceClass || w.resourceName || "") : "";
    try {
        callDBus(SERVICE, PATH, INTERFACE, "Update", id);
    } catch (e) {
        // The app may not be running; ignore until the next focus change.
    }
}

function init() {
    update();
    workspace.activeWindowChanged.connect(update);
}

init();
