// Minimal auditable GNOME Shell 45-51 D-Bus bridge for rasklad (MIT License).
// Exposes ONLY layout source IDs, active index, layout switching by index,
// active window WM_CLASS, and whether a Shell password field has focus.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Keyboard from 'resource:///org/gnome/shell/ui/status/keyboard.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const IFACE_XML = `
<node>
  <interface name="io.github.kissabmi.Rasklad">
    <method name="GetState">
      <arg type="as" direction="out" name="sources"/>
      <arg type="u" direction="out" name="currentIndex"/>
      <arg type="s" direction="out" name="wmClass"/>
      <arg type="s" direction="out" name="windowId"/>
      <arg type="b" direction="out" name="isPasswordField"/>
    </method>
    <method name="SetLayout">
      <arg type="u" direction="in" name="index"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
  </interface>
</node>`;

export default class RaskladBridgeExtension extends Extension {
    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE_XML, this);
        this._dbus.export(Gio.DBus.session, '/io/github/kissabmi/Rasklad');
        this._nameId = Gio.bus_own_name_on_connection(
            Gio.DBus.session,
            'io.github.kissabmi.Rasklad',
            Gio.BusNameOwnerFlags.NONE,
            null,
            null,
        );
    }

    disable() {
        if (this._nameId) {
            Gio.bus_unown_name(this._nameId);
            this._nameId = 0;
        }
        if (this._dbus) {
            this._dbus.unexport();
            this._dbus = null;
        }
    }

    _orderedSources() {
        const mgr = Keyboard.getInputSourceManager();
        const sources = mgr.inputSources || {};
        return Object.keys(sources)
            .map(k => Number(k))
            .sort((a, b) => a - b)
            .map(k => sources[k]);
    }

    _isShellPasswordFocused() {
        // System modal dialogs (polkit, lock screen, keyring prompt) — check BEFORE focus
        // so null/unassigned focus while a Shell modal is active stays fail-closed.
        if (Main.modalCount > 0) return true;
        const focus = global.stage.get_key_focus();
        if (!focus) return false;
        // Clutter.Text inside St.PasswordEntry (or any masked Clutter.Text) exposes password_char.
        const pwdChar = typeof focus.get_password_char === 'function'
            ? focus.get_password_char()
            : focus.password_char;
        if (pwdChar && pwdChar !== '\0') return true;
        // St.PasswordEntry delegates keyboard focus to its internal Clutter.Text child; walk ancestors.
        for (let actor = focus; actor; actor = typeof actor.get_parent === 'function' ? actor.get_parent() : null) {
            if (actor instanceof St.PasswordEntry) return true;
        }
        return false;
    }

    GetState() {
        const mgr = Keyboard.getInputSourceManager();
        const ordered = this._orderedSources();
        const ids = ordered.map(s => String(s.id ?? s.shortName ?? ''));
        const current = mgr.currentSource ? Number(mgr.currentSource.index ?? 0) : 0;
        const win = global.display.focus_window;
        const wmClass = win ? String(win.get_wm_class() ?? '') : '';
        const windowId = win ? String(win.get_id() ?? '') : '';
        const isPassword = this._isShellPasswordFocused();
        return [ids, current, wmClass, windowId, isPassword];
    }

    SetLayout(index) {
        const mgr = Keyboard.getInputSourceManager();
        const target = mgr.inputSources?.[index];
        if (!target) return false;
        target.activate(true);
        return true;
    }
}
